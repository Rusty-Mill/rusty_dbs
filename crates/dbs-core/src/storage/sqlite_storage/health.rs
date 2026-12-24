//! `item_health` persistence for the link-rot sentinel.

use super::*;
use crate::linkcheck::{DueLink, HealthStore, LinkProbe, LinkState};

impl HealthStore for SqliteStorage {
    fn links_due(&self, stale_before: &str, limit: u32) -> Result<Vec<DueLink>, DbsError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.id, i.url, \
                        CASE WHEN h.url = i.url THEN h.fail_count ELSE 0 END, \
                        CASE WHEN h.url = i.url THEN h.snapshot_path END \
                 FROM items i LEFT JOIN item_health h ON h.item_id = i.id \
                 WHERE i.deleted = 0 AND (i.url LIKE 'http://%' OR i.url LIKE 'https://%') \
                   AND (h.item_id IS NULL OR h.url <> i.url OR h.checked_at < ?1) \
                 ORDER BY h.checked_at IS NOT NULL, h.checked_at, i.id LIMIT ?2",
            )
            .map_err(|e| storage_err("failed to prepare links_due", e))?;
        let rows = stmt
            .query_map(params![stale_before, limit], |r| {
                Ok(DueLink {
                    item_id: r.get(0)?,
                    url: r.get(1)?,
                    fail_count: r.get(2)?,
                    snapshot_path: r.get(3)?,
                })
            })
            .map_err(|e| storage_err("failed to query links_due", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| storage_err("failed to read links_due", e))
    }

    fn record_link_check(
        &mut self,
        item_id: i64,
        url: &str,
        probe: &LinkProbe,
        now: &str,
    ) -> Result<i64, DbsError> {
        let state = probe.state.as_str();
        let dead = probe.state == LinkState::Dead;
        let ok = probe.state == LinkState::Ok;
        // The streak, last-ok time and snapshot only carry over while the URL is unchanged.
        self.conn
            .execute(
                "INSERT INTO item_health(item_id, url, state, http_status, fail_count, \
                                         checked_at, ok_at, error) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, CASE WHEN ?7 THEN ?6 END, ?8) \
                 ON CONFLICT(item_id) DO UPDATE SET \
                   fail_count = CASE WHEN ?7 THEN 0 ELSE \
                       (CASE WHEN url = ?2 THEN fail_count ELSE 0 END) + ?5 END, \
                   ok_at = CASE WHEN ?7 THEN ?6 WHEN url = ?2 THEN ok_at END, \
                   snapshot_path = CASE WHEN url = ?2 THEN snapshot_path END, \
                   url = ?2, state = ?3, http_status = ?4, checked_at = ?6, error = ?8",
                params![
                    item_id,
                    url,
                    state,
                    probe.status,
                    i64::from(dead),
                    now,
                    ok,
                    probe.error
                ],
            )
            .map_err(|e| storage_err("failed to record link check", e))?;
        self.conn
            .query_row(
                "SELECT fail_count FROM item_health WHERE item_id = ?1",
                params![item_id],
                |r| r.get(0),
            )
            .map_err(|e| storage_err("failed to read link health", e))
    }

    fn record_snapshot(&mut self, item_id: i64, path: &str) -> Result<(), DbsError> {
        self.conn
            .execute(
                "UPDATE item_health SET snapshot_path = ?2 WHERE item_id = ?1",
                params![item_id, path],
            )
            .map(|_| ())
            .map_err(|e| storage_err("failed to record snapshot", e))
    }
}
