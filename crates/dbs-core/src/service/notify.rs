//! Webhook notification of run results (`BackupService::notify_results`).
use std::time::Duration;

use super::BackupService;
use crate::config::NotifyOn;
use crate::models::{RunResult, RunStatus};

pub(super) fn notify_status_label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Success => "success",
        RunStatus::Partial => "partial",
        RunStatus::Failed => "failed",
        RunStatus::Skipped => "skipped",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Suspect => "suspect",
    }
}

impl<'a> BackupService<'a> {
    /// POST the batch outcome to `[dbs] notify_url` when `notify_on`
    /// matches. Best-effort by contract: a webhook failure is swallowed,
    /// never propagated — alerting must not break a backup run. Returns
    /// `true` when a notification was actually sent. Mirrors the
    /// reference's `BackupService.notify_results`.
    ///
    /// The JSON body carries the summary under both `text` (Slack) and
    /// `content` (Discord) plus the full per-run results, so common
    /// webhook receivers render it with zero configuration.
    pub fn notify_results(&self, results: &[RunResult]) -> bool {
        let Some(url) = self.config.notify_url.as_deref() else {
            return false;
        };
        if url.is_empty() || results.is_empty() {
            return false;
        }
        let bad: Vec<&RunResult> = results
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    RunStatus::Failed | RunStatus::Partial | RunStatus::Suspect
                )
            })
            .collect();
        let warned: Vec<&RunResult> = results
            .iter()
            .filter(|r| !r.warnings.is_empty() && !bad.iter().any(|b| std::ptr::eq(*b, *r)))
            .collect();
        match self.config.notify_on {
            NotifyOn::Failure if bad.is_empty() => return false,
            NotifyOn::Warning if bad.is_empty() && warned.is_empty() => return false,
            _ => {}
        }

        let ok = results.len() - bad.len() - warned.len();
        let mut lines = vec![format!(
            "dbs backup: {ok} ok, {} failed/partial, {} with warnings",
            bad.len(),
            warned.len()
        )];
        for r in &bad {
            lines.push(format!(
                "\u{2022} {}: {} \u{2014} {}",
                r.source,
                notify_status_label(r.status),
                r.error
                    .as_deref()
                    .or_else(|| r.warnings.first().map(String::as_str))
                    .unwrap_or("no error detail")
            ));
        }
        for r in &warned {
            lines.push(format!(
                "\u{2022} {}: success with warnings \u{2014} {}",
                r.source,
                r.warnings.join("; ")
            ));
        }
        let text = lines.join("\n");
        let payload = serde_json::json!({
            "text": text,
            "content": text,
            "results": results,
        });
        self.deliver(&text, Some(&payload), BACKOFF)
    }

    /// Alert that a whole run errored (`backup_all` returned `Err`, so no
    /// per-source results exist). Fires once `streak` consecutive errors
    /// reach `notify_fail_streak`; honours `notify_url`/`notify_ntfy_url`
    /// but not `notify_on` (a run error is always a failure).
    pub fn notify_run_error(&self, error: &str, streak: u32) -> bool {
        if streak < self.config.notify_tuning.fail_streak {
            return false;
        }
        let text = format!("dbs backup: run failed ({streak} in a row) \u{2014} {error}");
        let payload = serde_json::json!({"text": text, "content": text, "results": []});
        self.deliver(&text, Some(&payload), BACKOFF)
    }

    /// Send to the webhook (JSON) and the optional ntfy topic (plain text),
    /// each with retries. True when at least one channel accepted it.
    fn deliver(&self, text: &str, json: Option<&serde_json::Value>, backoff: Duration) -> bool {
        let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
        else {
            return false;
        };
        let t = &self.config.notify_tuning;
        let hook = match (self.config.notify_url.as_deref(), json) {
            (Some(url), Some(j)) if !url.is_empty() => post_retry(
                || {
                    client
                        .post(url)
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(j.to_string())
                },
                t.retries,
                backoff,
            ),
            _ => false,
        };
        let ntfy = t.ntfy_url.as_deref().is_some_and(|url| {
            post_retry(
                || {
                    client
                        .post(url)
                        .header("Title", "dbs backup")
                        .body(text.to_string())
                },
                t.retries,
                backoff,
            )
        });
        hook || ntfy
    }
}

const BACKOFF: Duration = Duration::from_millis(500);

/// POST with up to `retries` extra attempts, doubling `backoff` between
/// them. Retries transport errors, 5xx and 429; other statuses are final.
fn post_retry(
    build: impl Fn() -> reqwest::blocking::RequestBuilder,
    retries: u32,
    backoff: Duration,
) -> bool {
    for attempt in 0..=retries {
        if attempt > 0 {
            std::thread::sleep(backoff * 2u32.pow(attempt - 1));
        }
        match build().send() {
            Ok(r) if r.status().is_success() => return true,
            Ok(r) if !(r.status().is_server_error() || r.status().as_u16() == 429) => return false,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use std::collections::HashMap;

    use crate::config::{Config, NotifyOn, NotifyTuning};

    use crate::models::{RunResult, RunStatus};

    use crate::registry::ConnectorRegistry;

    use crate::service::test_support::*;
    use crate::service::BackupService;

    use crate::storage::BatchResult;

    fn test_run_result(source: &str, status: RunStatus) -> RunResult {
        let now = Timestamp::now();
        RunResult {
            source: source.to_string(),
            status,
            started_at: now,
            finished_at: now,
            mode: "incremental".to_string(),
            run_id: None,
            fetched: 0,
            created: 0,
            updated: 0,
            unchanged: 0,
            deleted: 0,
            undeleted: 0,
            revisions: 0,
            items_failed: 0,
            error: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn notify_results_is_a_noop_when_notify_url_is_unset() {
        let config = test_config(HashMap::new());
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        let results = vec![test_run_result("a", RunStatus::Failed)];
        assert!(!service.notify_results(&results));
    }

    #[test]
    fn notify_results_is_a_noop_when_results_is_empty() {
        let config = Config {
            notify_url: Some("http://127.0.0.1:1/unreachable".to_string()),
            ..test_config(HashMap::new())
        };
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        assert!(!service.notify_results(&[]));
    }

    #[test]
    fn notify_results_skips_the_webhook_when_notify_on_failure_and_all_succeeded() {
        let config = Config {
            notify_url: Some("http://127.0.0.1:1/unreachable".to_string()),
            notify_on: NotifyOn::Failure,
            ..test_config(HashMap::new())
        };
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        let results = vec![test_run_result("a", RunStatus::Success)];
        // notify_on defaults to "failure" and nothing failed, so this must
        // return false *without* ever attempting the (unreachable) POST.
        assert!(!service.notify_results(&results));
    }

    #[test]
    fn notify_results_posts_a_summary_when_a_source_failed() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/hook")
            .match_header("content-type", "application/json")
            .with_status(200)
            .create();
        let config = Config {
            notify_url: Some(format!("{}/hook", server.url())),
            notify_on: NotifyOn::Failure,
            ..test_config(HashMap::new())
        };
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        let mut failed = test_run_result("a", RunStatus::Failed);
        failed.error = Some("boom".to_string());
        let results = vec![failed, test_run_result("b", RunStatus::Success)];
        assert!(service.notify_results(&results));
        mock.assert();
    }

    #[test]
    fn notify_results_names_the_capture_command_for_an_expired_login() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/hook")
            .match_body(mockito::Matcher::Regex("dbs capture my-reddit".to_string()))
            .with_status(200)
            .create();
        let config = Config {
            notify_url: Some(format!("{}/hook", server.url())),
            notify_on: NotifyOn::Failure,
            ..test_config(HashMap::new())
        };
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        let mut failed = test_run_result("my-reddit", RunStatus::Failed);
        failed.error = Some(crate::errors::needs_reauth_message("my-reddit", "expired"));
        assert!(service.notify_results(&[failed]));
        mock.assert();
    }

    #[test]
    fn notify_results_sends_on_a_warning_when_notify_on_is_warning() {
        let mut server = mockito::Server::new();
        let mock = server.mock("POST", "/hook").with_status(200).create();
        let config = Config {
            notify_url: Some(format!("{}/hook", server.url())),
            notify_on: NotifyOn::Warning,
            ..test_config(HashMap::new())
        };
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        let mut warned = test_run_result("a", RunStatus::Success);
        warned.warnings = vec!["retrying media".to_string()];
        assert!(service.notify_results(&[warned]));
        mock.assert();
    }

    #[test]
    fn notify_results_returns_false_when_the_webhook_endpoint_errors() {
        let mut server = mockito::Server::new();
        let mock = server.mock("POST", "/hook").with_status(500).create();
        let config = Config {
            notify_url: Some(format!("{}/hook", server.url())),
            notify_on: NotifyOn::Always,
            notify_tuning: NotifyTuning {
                retries: 0,
                ..Default::default()
            },
            ..test_config(HashMap::new())
        };
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);

        let results = vec![test_run_result("a", RunStatus::Success)];
        assert!(!service.notify_results(&results));
        mock.assert();
    }

    fn svc_config(url: String, tuning: NotifyTuning) -> Config {
        Config {
            notify_url: Some(url),
            notify_on: NotifyOn::Always,
            notify_tuning: tuning,
            ..test_config(HashMap::new())
        }
    }

    #[test]
    fn webhook_retries_5xx_then_succeeds() {
        let mut server = mockito::Server::new();
        let fail = server
            .mock("POST", "/h")
            .with_status(503)
            .expect(1)
            .create();
        let ok = server
            .mock("POST", "/h")
            .with_status(200)
            .expect(1)
            .create();
        let config = svc_config(format!("{}/h", server.url()), NotifyTuning::default());
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        assert!(service.notify_results(&[test_run_result("a", RunStatus::Failed)]));
        fail.assert();
        ok.assert();
    }

    #[test]
    fn webhook_does_not_retry_4xx() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("POST", "/h")
            .with_status(404)
            .expect(1)
            .create();
        let config = svc_config(format!("{}/h", server.url()), NotifyTuning::default());
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        assert!(!service.notify_results(&[test_run_result("a", RunStatus::Failed)]));
        m.assert();
    }

    #[test]
    fn ntfy_channel_receives_plain_text_even_if_webhook_is_down() {
        let mut server = mockito::Server::new();
        let hook = server.mock("POST", "/h").with_status(400).create();
        let ntfy = server
            .mock("POST", "/t")
            .match_body(mockito::Matcher::Regex("run failed".into()))
            .with_status(200)
            .create();
        let tuning = NotifyTuning {
            ntfy_url: Some(format!("{}/t", server.url())),
            ..Default::default()
        };
        let config = svc_config(format!("{}/h", server.url()), tuning);
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        assert!(service.notify_run_error("db locked", 1));
        hook.assert();
        ntfy.assert();
    }

    #[test]
    fn run_error_alert_waits_for_the_failure_streak() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("POST", "/h")
            .with_status(200)
            .expect(1)
            .create();
        let tuning = NotifyTuning {
            fail_streak: 3,
            ..Default::default()
        };
        let config = svc_config(format!("{}/h", server.url()), tuning);
        let mut storage = FakeStorage::default();
        let registry = ConnectorRegistry::from_resolved([]);
        let runner = ScriptedRunner::success(BatchResult::default(), 0);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        assert!(!service.notify_run_error("x", 1));
        assert!(!service.notify_run_error("x", 2));
        assert!(service.notify_run_error("x", 3));
        m.assert();
    }
}
