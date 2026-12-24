//! Connector conformance checks (`dbs connectors check`): does a
//! `dbs-connector-*` binary speak ADR-0001's JSON-line protocol?
//!
//! The checks are pure functions over text ([`check_handshake`],
//! [`check_stream`]) so golden transcripts can be replayed without a
//! process; [`check_binary`] is the thin spawning layer on top. The
//! versioning policy lives in `docs/protocol.md`.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::models::FetchEvent;
use crate::registry::{spawn_and_read_handshake_line, validate_contract, ConnectorCandidate};
use crate::run_stream::{WireLine, WireRunContext};
use crate::Handshake;

/// One named check and its outcome (`None` = passed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub failure: Option<String>,
}

/// All checks of one conformance run, in execution order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    fn record(&mut self, name: &'static str, result: Result<(), String>) -> bool {
        let ok = result.is_ok();
        self.checks.push(Check {
            name,
            failure: result.err(),
        });
        ok
    }

    /// True when every recorded check passed.
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|c| c.failure.is_none())
    }
}

/// Checks a handshake line. Returns the parsed handshake when it parses,
/// so a stream check can follow.
pub fn check_handshake(line: &str) -> (Report, Option<Handshake>) {
    let mut report = Report::default();
    let parsed = serde_json::from_str::<Handshake>(line.trim())
        .map_err(|e| format!("malformed handshake JSON: {e}"));
    let Some(h) = parsed.as_ref().ok() else {
        report.record("handshake.json", parsed.map(|_| ()));
        return (report, None);
    };
    report.record("handshake.json", Ok(()));
    report.record("handshake.contract", validate_contract(h));
    report.record("handshake.config_schema", check_config_schema(h));
    report.record("handshake.unique_names", check_unique(h));
    (report, parsed.ok())
}

fn check_config_schema(h: &Handshake) -> Result<(), String> {
    match &h.config_schema {
        serde_json::Value::Null => Ok(()),
        serde_json::Value::Object(o)
            if o.get("type").and_then(|t| t.as_str()) == Some("object") =>
        {
            Ok(())
        }
        _ => Err("config_schema must be null or a JSON-Schema object with type \"object\"".into()),
    }
}

fn check_unique(h: &Handshake) -> Result<(), String> {
    for (what, names) in [
        ("secret_keys", &h.secret_keys),
        ("item_kinds", &h.item_kinds),
    ] {
        let mut seen = HashSet::new();
        if let Some(dup) = names.iter().find(|n| !seen.insert(n.as_str())) {
            return Err(format!("duplicate {what} entry {dup:?}"));
        }
    }
    Ok(())
}

/// Checks a run's output lines (everything after the handshake line):
/// each line is a wire line, items use declared kinds and non-empty ids,
/// and exactly one `done` line ends the stream.
pub fn check_stream(h: &Handshake, lines: &[String]) -> Report {
    let mut report = Report::default();
    let mut parsed = Vec::new();
    let mut bad_json = Ok(());
    for (n, line) in lines.iter().filter(|l| !l.trim().is_empty()).enumerate() {
        match serde_json::from_str::<WireLine>(line) {
            Ok(w) => parsed.push(w),
            Err(e) => {
                bad_json = Err(format!("line {}: not a wire line: {e}", n + 1));
                break;
            }
        }
    }
    if !report.record("stream.json", bad_json) {
        return report;
    }
    let dones = parsed
        .iter()
        .filter(|w| matches!(w, WireLine::Done(_)))
        .count();
    let terminal = match (dones, parsed.last()) {
        (1, Some(WireLine::Done(_))) => Ok(()),
        (0, _) => Err("stream ended without a done line".to_string()),
        (1, _) => Err("lines follow the done line".to_string()),
        (n, _) => Err(format!("{n} done lines; exactly one is required")),
    };
    report.record("stream.terminal", terminal);
    report.record("stream.items", check_items(h, &parsed));
    report
}

fn check_items(h: &Handshake, lines: &[WireLine]) -> Result<(), String> {
    for line in lines {
        let WireLine::Event(event) = line else {
            continue;
        };
        let FetchEvent::Item(item) = &**event else {
            continue;
        };
        if item.external_id().trim().is_empty() {
            return Err("item with empty external_id".into());
        }
        if !h.item_kinds.contains(&item.item_kind) {
            return Err(format!(
                "item {:?} has undeclared item_kind {:?}",
                item.external_id(),
                item.item_kind
            ));
        }
    }
    Ok(())
}

/// Spawns `command`, checks its handshake and, when `run`, a small
/// `limit`ed incremental run with empty secrets and config. A run may
/// legitimately end in a `done` error (no credentials); only the stream's
/// shape is judged. `run` can touch the network, so it is opt-in.
pub fn check_binary(command: &Path, args: &[String], run: bool, timeout: Duration) -> Report {
    let candidate = ConnectorCandidate {
        dist_name: "check".into(),
        is_builtin: false,
        command: command.to_path_buf(),
        args: args.to_vec(),
    };
    let line = match spawn_and_read_handshake_line(&candidate, timeout) {
        Ok(l) => l,
        Err(e) => {
            let mut r = Report::default();
            r.record("handshake.spawn", Err(e));
            return r;
        }
    };
    let (mut report, handshake) = check_handshake(&line);
    let Some(h) = handshake.filter(|_| run && report.passed()) else {
        return report;
    };
    match run_lines(command, args, timeout) {
        Ok(lines) => report.checks.extend(check_stream(&h, &lines).checks),
        Err(e) => {
            report.record("stream.run", Err(e));
        }
    }
    report
}

/// Spawns the connector for a run and collects its stdout lines after the
/// handshake, within `timeout` overall.
fn run_lines(command: &Path, args: &[String], timeout: Duration) -> Result<Vec<String>, String> {
    let mut child = crate::process::no_console_window(&mut Command::new(command))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn: {e}"))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("subprocess pipes were not available".into());
    };
    let ctx = WireRunContext {
        source_id: 0,
        source_name: "conformance".into(),
        cursor: None,
        since: None,
        secrets: Default::default(),
        run_id: 0,
        mode: "incremental".into(),
        full_refresh: false,
        limit: Some(5),
        store_media: false,
        max_media_bytes: 0,
        download_dir: None,
        config: Default::default(),
        http_timeout: 10.0,
        http_rate_limit_per_min: 0,
    };
    let sent = serde_json::to_string(&ctx)
        .map_err(|e| e.to_string())
        .and_then(|l| writeln!(stdin, "{l}").map_err(|e| format!("write context: {e}")));
    drop(stdin);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let mut lines = Vec::new();
    let outcome = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Ok(l)) => lines.push(l),
            Ok(Err(e)) => break Err(format!("read stdout: {e}")),
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                break Err(format!("run timed out after {:.1}s", timeout.as_secs_f64()))
            }
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    sent?;
    outcome?;
    // The first line is the handshake the run spawn writes again.
    Ok(lines.into_iter().skip(1).collect())
}
