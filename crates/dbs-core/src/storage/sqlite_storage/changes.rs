//! Read-only change-feed query (see [`crate::changefeed`]).

use super::*;
use crate::changefeed::{RawChange, RunChanges};

impl SqliteStorage {
    /// For each source (or just `source`), the revisions written by its
    /// most recent finished run. A source without a finished run is
    /// omitted.
    pub fn latest_run_changes(&self, source: Option<&str>) -> Result<Vec<RunChanges>, DbsError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.name, r.id, r.finished_at \
                 FROM sources s JOIN sync_runs r ON r.id = \
                   (SELECT id FROM sync_runs WHERE source_id = s.id \
                    AND finished_at IS NOT NULL AND status != 'running' \
                    ORDER BY started_at DESC, id DESC LIMIT 1) \
                 WHERE (?1 IS NULL OR s.name = ?1) ORDER BY s.name",
            )
            .map_err(|e| storage_err("failed to prepare latest runs", e))?;
        let runs = stmt
            .query_map(params![source], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| storage_err("failed to read latest runs", e))?;
        runs.into_iter()
            .map(|(sid, name, run_id, finished_at)| {
                let changes = self.run_revisions(run_id)?;
                let total: i64 = self
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM items WHERE source_id = ?1",
                        params![sid],
                        |r| r.get(0),
                    )
                    .map_err(|e| storage_err("failed to count items", e))?;
                let created = changes.iter().filter(|c| c.kind == "created").count() as u64;
                Ok(RunChanges {
                    source: name,
                    run_id,
                    finished_at,
                    known_before: (total.max(0) as u64).saturating_sub(created),
                    changes,
                })
            })
            .collect()
    }

    fn run_revisions(&self, run_id: i64) -> Result<Vec<RawChange>, DbsError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.external_id, i.url, rv.change_kind, rv.title, rv.raw_json, \
                        pv.title, pv.raw_json \
                 FROM item_revisions rv JOIN items i ON i.id = rv.item_id \
                 LEFT JOIN item_revisions pv \
                   ON pv.item_id = rv.item_id AND pv.revision = rv.revision - 1 \
                 WHERE rv.captured_run_id = ?1 ORDER BY rv.id",
            )
            .map_err(|e| storage_err("failed to prepare run revisions", e))?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok(RawChange {
                    external_id: r.get(0)?,
                    url: r.get(1)?,
                    kind: r.get(2)?,
                    title: r.get(3)?,
                    raw_json: r.get(4)?,
                    prev_title: r.get(5)?,
                    prev_raw_json: r.get(6)?,
                })
            })
            .map_err(|e| storage_err("failed to read run revisions", e))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| storage_err("failed to read run revision row", e))
    }
}
