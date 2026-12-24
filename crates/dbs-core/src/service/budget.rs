//! Per-run time budget and in-run retry around one connector run.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::ConnectorRunOutcome;
use crate::cancel::CancelToken;
use crate::config::RunBudget;
use crate::errors::{is_retryable_message, DbsError};
use crate::models::RunStatus;

const POLL: Duration = Duration::from_millis(50);
const MAX_BACKOFF_SECS: u64 = 300;

/// Backoff before retry number `retry` (0-based): `base * 2^retry`, capped.
fn backoff(base_secs: u32, retry: u32) -> Duration {
    let secs = (base_secs as u64).saturating_mul(1u64 << retry.min(16));
    Duration::from_secs(secs.min(MAX_BACKOFF_SECS))
}

/// Sleeps `d` in short slices; returns false if `token` fired meanwhile.
fn sleep_unless_cancelled(d: Duration, token: &CancelToken) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if token.cancelled() {
            return false;
        }
        std::thread::sleep(POLL.min(end - Instant::now()));
    }
    !token.cancelled()
}

/// Runs `attempt(cancel, n, items_so_far)` until it succeeds, fails non-retryably, runs
/// out of retries, or the budget/`cancel` fires. Attempt `n > 0` must
/// re-read the cursor (earlier attempts may have committed checkpoints).
/// Stats, items and warnings accumulate across attempts; the last
/// attempt's error and the newest cursor win. A budget stop is `Partial`
/// with an explanatory warning, never an error: the cursor is preserved.
pub(super) fn run_budgeted(
    budget: &RunBudget,
    limit: Option<u32>,
    cancel: Option<&CancelToken>,
    mut attempt: impl FnMut(Option<&CancelToken>, u32, u64) -> Result<ConnectorRunOutcome, DbsError>,
) -> ConnectorRunOutcome {
    let token = CancelToken::new();
    let timed_out = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = (budget.max_run_seconds > 0 || cancel.is_some()).then(|| {
        let (token, timed_out, stop) = (token.clone(), timed_out.clone(), stop.clone());
        let outer = cancel.cloned();
        let deadline = (budget.max_run_seconds > 0)
            .then(|| Instant::now() + Duration::from_secs(budget.max_run_seconds as u64));
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if outer.as_ref().is_some_and(CancelToken::cancelled) {
                    token.cancel();
                } else if deadline.is_some_and(|d| Instant::now() >= d) {
                    timed_out.store(true, Ordering::Relaxed);
                    token.cancel();
                }
                std::thread::sleep(POLL);
            }
        })
    });

    // Propagate an already-cancelled caller token without waiting for the
    // watcher thread's next poll.
    let sync = || {
        if cancel.is_some_and(CancelToken::cancelled) {
            token.cancel();
        }
    };
    let mut cut_in_backoff = false;
    let mut committed = false;
    let mut total = ConnectorRunOutcome::default();
    for n in 0..=budget.max_retries {
        sync();
        let out =
            attempt(Some(&token), n, total.items_seen).unwrap_or_else(|e| ConnectorRunOutcome {
                status: RunStatus::Failed,
                error: Some(e.to_string()),
                ..ConnectorRunOutcome::default()
            });
        total.stats.merge(&out.stats);
        total.items_seen += out.items_seen;
        total.cursor_after = out.cursor_after.or(total.cursor_after.take());
        total.warnings.extend(out.warnings);
        committed |= out.status == RunStatus::Partial;
        total.status = out.status;
        total.error = out.error;
        let retryable = matches!(total.status, RunStatus::Failed | RunStatus::Partial)
            && total.error.as_deref().is_some_and(is_retryable_message);
        sync();
        let limit_spent = limit.is_some_and(|l| total.items_seen >= l as u64);
        if !retryable || limit_spent || n == budget.max_retries {
            break;
        }
        if token.cancelled() {
            cut_in_backoff = true;
            break;
        }
        total.warnings.push(format!(
            "attempt {} failed ({}); retrying",
            n + 1,
            total.error.as_deref().unwrap_or_default()
        ));
        if !sleep_unless_cancelled(backoff(budget.retry_backoff_seconds, n), &token) {
            cut_in_backoff = true;
            break;
        }
    }

    stop.store(true, Ordering::Relaxed);
    if let Some(w) = watcher {
        let _ = w.join();
    }
    // An earlier attempt kept committed data: a later bare failure is
    // still a partial run (the runner's own partial/failed distinction).
    if committed && total.status == RunStatus::Failed {
        total.status = RunStatus::Partial;
    }
    let expired = timed_out.load(Ordering::Relaxed);
    if cut_in_backoff && !expired {
        if let Some(e) = total.error.take() {
            total.warnings.push(format!("last attempt failed: {e}"));
        }
        total.status = RunStatus::Interrupted;
        total
            .warnings
            .push("manually stopped before completion — committed data and the cursor are preserved; the next run resumes from the last checkpoint".to_string());
    }
    if expired && (total.status == RunStatus::Interrupted || cut_in_backoff) {
        if let Some(e) = total.error.take() {
            total.warnings.push(format!("last attempt failed: {e}"));
        }
        total.status = RunStatus::Partial;
        total
            .warnings
            .retain(|w| !w.starts_with("manually stopped"));
        total.warnings.push(format!(
            "run time budget of {}s exhausted — committed data and the cursor are \
             preserved; the next run resumes from the last checkpoint",
            budget.max_run_seconds
        ));
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn out(status: RunStatus, error: Option<&str>, items: u64) -> ConnectorRunOutcome {
        ConnectorRunOutcome {
            status,
            items_seen: items,
            error: error.map(String::from),
            ..ConnectorRunOutcome::default()
        }
    }

    fn budget(retries: u32) -> RunBudget {
        RunBudget {
            max_retries: retries,
            retry_backoff_seconds: 0,
            ..RunBudget::default()
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(5, 0), Duration::from_secs(5));
        assert_eq!(backoff(5, 2), Duration::from_secs(20));
        assert_eq!(backoff(5, 30), Duration::from_secs(MAX_BACKOFF_SECS));
        assert_eq!(backoff(0, 3), Duration::ZERO);
    }

    #[test]
    fn transient_failure_is_retried_and_totals_accumulate() {
        let calls = Cell::new(0);
        let r = run_budgeted(&budget(2), None, None, |_, n, _| {
            calls.set(calls.get() + 1);
            Ok(if n < 2 {
                out(RunStatus::Partial, Some("transient fetch error: 503"), 3)
            } else {
                out(RunStatus::Success, None, 4)
            })
        });
        assert_eq!(calls.get(), 3);
        assert_eq!(r.status, RunStatus::Success);
        assert_eq!(r.items_seen, 10);
        assert_eq!(r.error, None);
        assert_eq!(r.warnings.len(), 2);
    }

    #[test]
    fn retries_are_bounded() {
        let calls = Cell::new(0);
        let r = run_budgeted(&budget(1), None, None, |_, _, _| {
            calls.set(calls.get() + 1);
            Ok(out(RunStatus::Failed, Some("rate limited: 429"), 0))
        });
        assert_eq!(calls.get(), 2);
        assert_eq!(r.status, RunStatus::Failed);
        assert!(r.error.unwrap().starts_with("rate limited"));
    }

    #[test]
    fn non_retryable_errors_and_zero_retries_run_once() {
        let calls = Cell::new(0);
        let r = run_budgeted(&budget(3), None, None, |_, _, _| {
            calls.set(calls.get() + 1);
            Ok(out(
                RunStatus::Failed,
                Some("connector auth error: nope"),
                0,
            ))
        });
        assert_eq!((calls.get(), r.status), (1, RunStatus::Failed));
        run_budgeted(&budget(0), None, None, |_, _, _| {
            calls.set(calls.get() + 1);
            Ok(out(RunStatus::Failed, Some("transient fetch error: x"), 0))
        });
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn runner_error_becomes_failed_and_retryable() {
        let calls = Cell::new(0);
        let r = run_budgeted(&budget(1), None, None, |_, _, _| {
            calls.set(calls.get() + 1);
            Err(DbsError::Connector(
                crate::errors::ConnectorError::Transient("boom".into()),
            ))
        });
        assert_eq!((calls.get(), r.status), (2, RunStatus::Failed));
    }

    #[test]
    fn budget_expiry_cancels_the_run_and_reports_partial_without_error() {
        let b = RunBudget {
            max_run_seconds: 1,
            ..RunBudget::default()
        };
        let r = run_budgeted(&b, None, None, |tok, _, _| {
            let tok = tok.unwrap();
            while !tok.cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            let mut o = out(RunStatus::Interrupted, None, 7);
            o.warnings.push("manually stopped before completion".into());
            Ok(o)
        });
        assert_eq!(r.status, RunStatus::Partial);
        assert_eq!(r.error, None);
        assert_eq!(r.items_seen, 7);
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("budget of 1s"));
    }

    #[test]
    fn outer_cancel_propagates_and_stops_retries() {
        let outer = CancelToken::new();
        outer.cancel();
        let calls = Cell::new(0);
        let r = run_budgeted(&budget(5), None, Some(&outer), |tok, _, _| {
            calls.set(calls.get() + 1);
            while !tok.unwrap().cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(out(RunStatus::Partial, Some("transient fetch error: x"), 0))
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(r.status, RunStatus::Interrupted);
        assert!(r.warnings.iter().all(|w| !w.contains("budget")));
    }

    #[test]
    #[test]
    fn retries_stop_once_the_item_limit_is_spent() {
        let calls = Cell::new(0);
        run_budgeted(&budget(3), Some(10), None, |_, _, _| {
            calls.set(calls.get() + 1);
            Ok(out(
                RunStatus::Partial,
                Some("transient fetch error: x"),
                10,
            ))
        });
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn items_so_far_is_passed_to_each_attempt() {
        let seen = std::cell::RefCell::new(Vec::new());
        run_budgeted(&budget(1), None, None, |_, n, so_far| {
            seen.borrow_mut().push(so_far);
            Ok(if n == 0 {
                out(RunStatus::Partial, Some("transient fetch error: x"), 80)
            } else {
                out(RunStatus::Success, None, 5)
            })
        });
        assert_eq!(*seen.borrow(), vec![0, 80]);
    }

    #[test]
    fn precancelled_caller_token_is_seen_by_the_first_attempt() {
        let outer = CancelToken::new();
        outer.cancel();
        run_budgeted(&budget(0), None, Some(&outer), |tok, _, _| {
            assert!(tok.unwrap().cancelled());
            Ok(out(RunStatus::Success, None, 0))
        });
    }

    #[test]
    fn deadline_during_backoff_reports_partial_with_budget_warning() {
        let b = RunBudget {
            max_run_seconds: 1,
            max_retries: 1,
            retry_backoff_seconds: 30,
            ..RunBudget::default()
        };
        let r = run_budgeted(&b, None, None, |_, _, _| {
            Ok(out(RunStatus::Failed, Some("transient fetch error: x"), 0))
        });
        assert_eq!(r.status, RunStatus::Partial);
        assert_eq!(r.error, None);
        assert!(r.warnings.iter().any(|w| w.contains("budget of 1s")));
    }

    #[test]
    fn failed_final_attempt_after_partial_stays_partial() {
        let r = run_budgeted(&budget(1), None, None, |_, n, _| {
            Ok(if n == 0 {
                out(RunStatus::Partial, Some("transient fetch error: a"), 5)
            } else {
                out(RunStatus::Failed, Some("transient fetch error: b"), 0)
            })
        });
        assert_eq!(r.status, RunStatus::Partial);
        assert_eq!(r.items_seen, 5);
    }

    #[test]
    fn caller_cancel_during_backoff_is_interrupted_not_failed() {
        let outer = CancelToken::new();
        let b = RunBudget {
            max_retries: 1,
            retry_backoff_seconds: 30,
            ..RunBudget::default()
        };
        let o = outer.clone();
        let r = run_budgeted(&b, None, Some(&outer), move |_, _, _| {
            o.cancel();
            Ok(out(RunStatus::Failed, Some("transient fetch error: x"), 0))
        });
        assert_eq!(r.status, RunStatus::Interrupted);
        assert_eq!(r.error, None);
    }
}
