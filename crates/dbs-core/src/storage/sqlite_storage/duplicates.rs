//! `items.canonical_url` backfill and cross-source duplicate grouping.

use super::*;
use crate::canonical_url::canonical_url;
use serde::Serialize;

/// Outcome of [`SqliteStorage::backfill_canonical_urls`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BackfillReport {
    pub scanned: u64,
    pub updated: u64,
}

/// One saved copy of a link inside a [`DuplicateGroup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateItem {
    pub id: i64,
    pub source: String,
    pub title: Option<String>,
    pub url: String,
}

/// Live items from two or more sources that share one canonical URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateGroup {
    pub canonical_url: String,
    pub items: Vec<DuplicateItem>,
}

impl SqliteStorage {
    /// Recomputes `canonical_url` for every item from its `url`, writing only
    /// rows whose value changed. Idempotent; safe to re-run after the
    /// normalizer's rules change. Leaves revisions and `last_changed_at` alone.
    pub fn backfill_canonical_urls(&mut self) -> Result<BackfillReport, DbsError> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| storage_err("failed to begin canonical backfill", e))?;
        let rows: Vec<(i64, Option<String>, Option<String>)> = {
            let mut stmt = tx
                .prepare("SELECT id, url, canonical_url FROM items")
                .map_err(|e| storage_err("failed to prepare canonical backfill", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| storage_err("failed to query canonical backfill", e))?;
            rows.collect::<Result<_, _>>()
                .map_err(|e| storage_err("failed to read canonical backfill", e))?
        };
        let mut report = BackfillReport::default();
        for (id, url, current) in rows {
            report.scanned += 1;
            let want = url.as_deref().and_then(canonical_url);
            if want == current {
                continue;
            }
            tx.execute(
                "UPDATE items SET canonical_url = ?1 WHERE id = ?2",
                params![want, id],
            )
            .map_err(|e| storage_err("failed to write canonical_url", e))?;
            report.updated += 1;
        }
        tx.commit()
            .map_err(|e| storage_err("failed to commit canonical backfill", e))?;
        Ok(report)
    }

    /// Groups of live items saved from at least two different sources under
    /// one canonical URL, largest group first. At most `limit` groups.
    pub fn cross_source_duplicates(&self, limit: u32) -> Result<Vec<DuplicateGroup>, DbsError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.canonical_url, i.id, s.name, i.title, i.url \
                 FROM items i JOIN sources s ON s.id = i.source_id \
                 WHERE i.deleted = 0 AND i.canonical_url IN ( \
                     SELECT canonical_url FROM items \
                     WHERE deleted = 0 AND canonical_url IS NOT NULL \
                     GROUP BY canonical_url HAVING COUNT(DISTINCT source_id) > 1 \
                     ORDER BY COUNT(*) DESC, canonical_url LIMIT ?1) \
                 ORDER BY i.canonical_url, s.name, i.id",
            )
            .map_err(|e| storage_err("failed to prepare duplicates", e))?;
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    DuplicateItem {
                        id: r.get(1)?,
                        source: r.get(2)?,
                        title: r.get(3)?,
                        url: r.get(4)?,
                    },
                ))
            })
            .map_err(|e| storage_err("failed to query duplicates", e))?;
        let mut groups: Vec<DuplicateGroup> = Vec::new();
        for row in rows {
            let (key, item) = row.map_err(|e| storage_err("failed to read duplicates", e))?;
            match groups.last_mut() {
                Some(g) if g.canonical_url == key => g.items.push(item),
                _ => groups.push(DuplicateGroup {
                    canonical_url: key,
                    items: vec![item],
                }),
            }
        }
        groups.sort_by(|a, b| {
            b.items
                .len()
                .cmp(&a.items.len())
                .then_with(|| a.canonical_url.cmp(&b.canonical_url))
        });
        Ok(groups)
    }
}
