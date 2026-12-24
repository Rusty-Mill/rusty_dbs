//! Dead-man freshness check (`BackupService::check_freshness`): flags enabled
//! sources with no successful run inside a max age, for runs that never fire.
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::BackupService;
use crate::errors::DbsError;
use crate::timeutil::{iso_z, parse_iso};

/// How many recent runs to scan for a success per source.
const SCAN_RUNS: u32 = 200;
/// Upper bound when widening the scan past retries.
const MAX_SCAN: u32 = 1_000_000;

/// Freshness of one enabled source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Stale,
    NeverRun,
}

/// One source's verdict plus its last success (ISO-8601 UTC), if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceFreshness {
    pub source: String,
    pub state: Freshness,
    pub last_success: Option<String>,
}

impl SourceFreshness {
    pub fn is_bad(&self) -> bool {
        self.state != Freshness::Fresh
    }

    /// One-line human summary.
    pub fn describe(&self) -> String {
        match (&self.state, &self.last_success) {
            (Freshness::Fresh, Some(t)) => format!("{}: fresh (last success {t})", self.source),
            (Freshness::Stale, Some(t)) => format!("{}: STALE (last success {t})", self.source),
            _ => format!("{}: NEVER RUN (no successful backup)", self.source),
        }
    }
}

/// Pure verdict for one source.
pub(super) fn classify(
    last_success: Option<Timestamp>,
    now: Timestamp,
    max_age: SignedDuration,
) -> Freshness {
    match last_success {
        None => Freshness::NeverRun,
        Some(t) if now - t > max_age => Freshness::Stale,
        Some(_) => Freshness::Fresh,
    }
}

impl<'a> BackupService<'a> {
    /// Verdict per enabled source (sorted by name): fresh when its newest
    /// success started within `max_age` of `now`. Read-only. Successes dated
    /// after `now` (clock skew, bad imports) are ignored. A storage error is
    /// an error, never a verdict.
    pub fn check_freshness(
        &self,
        max_age: SignedDuration,
        now: Timestamp,
    ) -> Result<Vec<SourceFreshness>, DbsError> {
        let mut names: Vec<&String> = self
            .config
            .sources
            .iter()
            .filter(|(_, sc)| sc.enabled)
            .map(|(n, _)| n)
            .collect();
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let last = self.last_success(name, now)?;
                Ok(SourceFreshness {
                    source: name.clone(),
                    state: classify(last, now, max_age),
                    last_success: last.map(iso_z),
                })
            })
            .collect()
    }

    /// Newest success started at or before `now`. Widens the scan until one
    /// is found or history is exhausted, so retries never hide a success.
    fn last_success(&self, name: &str, now: Timestamp) -> Result<Option<Timestamp>, DbsError> {
        let Some(source) = self.storage.get_source(name)? else {
            return Ok(None);
        };
        let mut limit = SCAN_RUNS;
        loop {
            let runs = self.storage.recent_runs(Some(source.id), limit)?;
            let found = runs
                .iter()
                .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("success"))
                .filter_map(|r| parse_iso(r.get("started_at").and_then(|v| v.as_str())))
                .filter(|t| *t <= now)
                .max();
            if found.is_some() || runs.len() < limit as usize || limit >= MAX_SCAN {
                return Ok(found);
            }
            limit = limit.saturating_mul(8).min(MAX_SCAN);
        }
    }
}

fn client() -> Option<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()
}

/// POST a stale/never-run alert (Slack `text` + Discord `content` + the
/// verdicts) to `url`. Best-effort: `true` only on a 2xx.
pub fn post_stale_alert(url: &str, bad: &[SourceFreshness]) -> bool {
    let lines: Vec<String> = bad.iter().map(SourceFreshness::describe).collect();
    let text = format!(
        "dbs freshness: {} source(s) need attention\n{}",
        bad.len(),
        lines.join("\n")
    );
    let body = serde_json::json!({ "text": text, "content": text, "sources": bad });
    client()
        .is_some_and(|c| matches!(c.post(url).header(reqwest::header::CONTENT_TYPE, "application/json").body(body.to_string()).send(), Ok(r) if r.status().is_success()))
}

/// GET `url` (a healthchecks.io-style success ping). `true` only on a 2xx.
pub fn ping_url(url: &str) -> bool {
    client().is_some_and(|c| matches!(c.get(url).send(), Ok(r) if r.status().is_success()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::test_support::*;
    use crate::storage::{BatchResult, Storage};
    use std::collections::HashMap;

    const T0: &str = "2026-01-01T00:00:00Z";

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn classify_covers_fresh_stale_never_and_boundary() {
        let max = SignedDuration::from_hours(36);
        let now = at(T0);
        assert_eq!(classify(None, now, max), Freshness::NeverRun);
        assert_eq!(classify(Some(now), now, max), Freshness::Fresh);
        let edge = now - max;
        assert_eq!(classify(Some(edge), now, max), Freshness::Fresh);
        let past = edge - SignedDuration::from_secs(1);
        assert_eq!(classify(Some(past), now, max), Freshness::Stale);
    }

    #[test]
    fn service_reports_fresh_stale_never_and_skips_disabled() {
        let mut sources = HashMap::new();
        for n in ["fresh", "stale", "never"] {
            sources.insert(n.to_string(), test_source_config(n, "raindrop"));
        }
        let mut off = test_source_config("off", "raindrop");
        off.enabled = false;
        sources.insert("off".to_string(), off);
        let mut storage = FakeStorage {
            integrity: "ok".to_string(),
            ..Default::default()
        };
        // FakeStorage stamps every run at a fixed instant; compare against a moving `now`.
        for n in ["fresh", "stale"] {
            let s = storage
                .upsert_source(n, "raindrop", "t:r", "{}", 1)
                .unwrap();
            let id = storage.begin_run(s.id, "t", "incremental", None).unwrap();
            let done = BatchResult::default();
            storage
                .finish_run(id, "success", &done, 0, None, None, &[])
                .unwrap();
        }
        let config = test_config(sources);
        let registry = crate::registry::ConnectorRegistry::from_resolved([fake_connector(
            "raindrop", true, true,
        )]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        let max = SignedDuration::from_hours(36);

        let run_at = service
            .last_success("fresh", at("2100-01-01T00:00:00Z"))
            .unwrap()
            .unwrap();
        let soon = service
            .check_freshness(max, run_at + SignedDuration::from_hours(1))
            .unwrap();
        let by = |v: &[SourceFreshness], n: &str| v.iter().find(|f| f.source == n).cloned();
        assert_eq!(
            soon.iter().map(|f| f.source.as_str()).collect::<Vec<_>>(),
            ["fresh", "never", "stale"]
        );
        assert_eq!(by(&soon, "fresh").unwrap().state, Freshness::Fresh);
        assert_eq!(by(&soon, "never").unwrap().state, Freshness::NeverRun);
        let later = service
            .check_freshness(max, run_at + SignedDuration::from_hours(100))
            .unwrap();
        assert_eq!(by(&later, "stale").unwrap().state, Freshness::Stale);
        assert!(by(&later, "stale").unwrap().is_bad());
    }

    #[test]
    fn future_dated_success_is_ignored() {
        let mut sources = HashMap::new();
        sources.insert("a".to_string(), test_source_config("a", "raindrop"));
        let mut storage = FakeStorage {
            integrity: "ok".to_string(),
            ..Default::default()
        };
        let s = storage
            .upsert_source("a", "raindrop", "t:r", "{}", 1)
            .unwrap();
        let id = storage.begin_run(s.id, "t", "incremental", None).unwrap();
        storage
            .finish_run(id, "success", &BatchResult::default(), 0, None, None, &[])
            .unwrap();
        let config = test_config(sources);
        let registry = crate::registry::ConnectorRegistry::from_resolved([fake_connector(
            "raindrop", true, true,
        )]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        // "now" before the recorded run: that success is in the future.
        let v = service
            .check_freshness(SignedDuration::from_hours(36), at("2000-01-01T00:00:00Z"))
            .unwrap();
        assert_eq!(v[0].state, Freshness::NeverRun);
    }
}
