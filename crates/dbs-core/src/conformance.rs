//! Connector conformance checks (`dbs connectors check`): does a
//! `dbs-connector-*` binary speak ADR-0001's JSON-line protocol?
//!
//! The checks are pure functions over text ([`check_handshake`],
//! [`check_stream`]) so golden transcripts can be replayed without a
//! process; [`check_binary`] is the thin spawning layer on top. The
//! versioning policy lives in `docs/protocol.md`.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::models::FetchEvent;
use crate::registry::validate_contract;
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

/// Longest accepted line, most accepted lines and most accepted bytes of a
/// checked connector's stdout: past any of them the check fails and the
/// child is killed, so a runaway connector cannot exhaust memory.
const MAX_LINE_BYTES: u64 = 1 << 20;
const MAX_LINES: usize = 10_000;
const MAX_TOTAL_BYTES: usize = 16 << 20;

/// Environment variables a checked connector may see. Everything else
/// (tokens, `.env` leftovers) is dropped: an empty `secrets` map alone
/// would not keep a third-party binary from reading the caller's env.
const ENV_ALLOWLIST: [&str; 4] = ["PATH", "SystemRoot", "TMPDIR", "TEMP"];

/// Spawns `command`, checks its handshake and, when `run`, a small
/// `limit`ed incremental run with empty secrets and config, all in ONE
/// process (the first line is the handshake, the rest the stream). A run
/// may legitimately end in a `done` error (no credentials); only the
/// stream's shape is judged. `run` can touch the network, so it is opt-in.
pub fn check_binary(command: &Path, args: &[String], run: bool, timeout: Duration) -> Report {
    let mut report = Report::default();
    let lines = match collect_lines(command, args, run.then(run_context), timeout) {
        Ok(lines) => lines,
        Err(e) => {
            report.record("spawn", Err(e));
            return report;
        }
    };
    let Some((first, rest)) = lines.split_first() else {
        report.record(
            "handshake.json",
            Err("connector closed stdout before writing a handshake".into()),
        );
        return report;
    };
    let (hs_report, handshake) = check_handshake(first);
    report.checks.extend(hs_report.checks);
    if let Some(h) = handshake.filter(|_| run && report.passed()) {
        report.checks.extend(check_stream(&h, rest).checks);
    }
    report
}

fn run_context() -> WireRunContext {
    WireRunContext {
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
    }
}

/// Reads one bounded line; `Ok(None)` at EOF.
fn read_bounded_line(reader: &mut impl BufRead) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let n = reader
        .take(MAX_LINE_BYTES + 1)
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("read stdout: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() as u64 > MAX_LINE_BYTES {
        return Err(format!("line longer than {MAX_LINE_BYTES} bytes"));
    }
    let line = String::from_utf8(buf).map_err(|_| "output is not valid UTF-8".to_string())?;
    Ok(Some(line.trim_end().to_string()))
}

/// Spawns the connector with a scrubbed environment, optionally writes a
/// run context, and collects stdout lines (just the first without a
/// context) within `timeout` overall and the size caps above.
fn collect_lines(
    command: &Path,
    args: &[String],
    ctx: Option<WireRunContext>,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let mut cmd = Command::new(command);
    cmd.args(args).env_clear();
    for key in ENV_ALLOWLIST {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    let mut child = crate::process::no_console_window(&mut cmd)
        .stdin(if ctx.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn: {e}"))?;
    let result = drive(&mut child, ctx, timeout);
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn drive(
    child: &mut std::process::Child,
    ctx: Option<WireRunContext>,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let stdout = child
        .stdout
        .take()
        .ok_or("subprocess stdout was not piped")?;
    if let (Some(ctx), Some(mut stdin)) = (&ctx, child.stdin.take()) {
        let line = serde_json::to_string(ctx).map_err(|e| e.to_string())?;
        writeln!(stdin, "{line}").map_err(|e| format!("write context: {e}"))?;
    }
    let want_all = ctx.is_some();
    let (tx, rx) = mpsc::sync_channel(64);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let item = read_bounded_line(&mut reader);
            let stop = !matches!(item, Ok(Some(_)));
            if tx.send(item).is_err() || stop {
                break;
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let (mut lines, mut total) = (Vec::new(), 0usize);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("timed out after {:.1}s", timeout.as_secs_f64()));
        }
        match rx.recv_timeout(left) {
            Ok(Ok(Some(l))) => {
                total += l.len();
                lines.push(l);
                if lines.len() > MAX_LINES || total > MAX_TOTAL_BYTES {
                    return Err(format!(
                        "output exceeds {MAX_LINES} lines / {MAX_TOTAL_BYTES} bytes"
                    ));
                }
                if !want_all {
                    return Ok(lines);
                }
            }
            Ok(Ok(None)) => return Ok(lines),
            Ok(Err(e)) => return Err(e),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!("timed out after {:.1}s", timeout.as_secs_f64()))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(lines),
        }
    }
}
