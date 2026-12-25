//! Free-function write helpers used by `upsert_in_tx`/`commit_batch`.

use super::*;

pub(super) fn track_watermark(res: &mut BatchResult, updated_at: Option<&str>) {
    let Some(updated_at) = updated_at else {
        return;
    };
    let advance = match &res.max_updated_at {
        Some(current) => updated_at > current.as_str(),
        None => true,
    };
    if advance {
        res.max_updated_at = Some(updated_at.to_string());
    }
}

fn canonical_of(it: &PreparedItem) -> Option<String> {
    it.url
        .as_deref()
        .and_then(crate::canonical_url::canonical_url)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_item(
    tx: &rusqlite::Transaction<'_>,
    source_id: i64,
    run_id: i64,
    it: &PreparedItem,
    now: &str,
    res: &mut BatchResult,
    store_media: bool,
    max_media_bytes: u64,
) -> Result<ExistingRow, DbsError> {
    let deleted = it.deleted;
    let change_kind = if deleted { "deleted" } else { "created" };
    let tags_json = serde_json::to_string(&it.tags)
        .map_err(|e| DbsError::Storage(format!("failed to encode tags: {e}")))?;
    tx.execute(
        "INSERT INTO items(
             source_id, external_id, item_kind, title, url, body, tags_json,
             item_created_at, item_updated_at, content_hash, raw_json, revision,
             first_seen_at, last_seen_at, last_changed_at, observed_run_id,
             deleted, deleted_at, canonical_url)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,1,?12,?12,?12,?13,?14,?15,?16)",
        params![
            source_id,
            it.external_id,
            it.item_kind,
            it.title,
            it.url,
            it.body,
            tags_json,
            it.item_created_at,
            it.item_updated_at,
            it.content_hash,
            it.raw_json,
            now,
            run_id,
            deleted as i64,
            if deleted { Some(now) } else { None },
            canonical_of(it),
        ],
    )
    .map_err(|e| storage_err("failed to insert item", e))?;
    let item_id = tx.last_insert_rowid();
    insert_revision(tx, item_id, 1, it, now, run_id, change_kind)?;
    replace_media(tx, item_id, it, now, store_media, max_media_bytes)?;
    res.revisions += 1;
    if deleted {
        res.deleted += 1;
    } else {
        res.created += 1;
    }
    Ok(ExistingRow {
        id: item_id,
        content_hash: it.content_hash.clone(),
        revision: 1,
        deleted,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_item(
    tx: &rusqlite::Transaction<'_>,
    run_id: i64,
    ex: &ExistingRow,
    it: &PreparedItem,
    now: &str,
    res: &mut BatchResult,
    store_media: bool,
    max_media_bytes: u64,
) -> Result<ExistingRow, DbsError> {
    let was_deleted = ex.deleted;
    let hash_changed = ex.content_hash != it.content_hash;
    let mut new_rev = ex.revision;
    let mut deleted = was_deleted;
    let mut content_hash = ex.content_hash.clone();

    if it.deleted && !was_deleted {
        new_rev += 1;
        write_full_update(tx, ex.id, new_rev, it, now, run_id, true)?;
        insert_revision(tx, ex.id, new_rev, it, now, run_id, "deleted")?;
        replace_media(tx, ex.id, it, now, store_media, max_media_bytes)?;
        res.deleted += 1;
        res.revisions += 1;
        deleted = true;
        content_hash = it.content_hash.clone();
    } else if was_deleted && !it.deleted {
        new_rev += 1;
        write_full_update(tx, ex.id, new_rev, it, now, run_id, false)?;
        insert_revision(tx, ex.id, new_rev, it, now, run_id, "undeleted")?;
        replace_media(tx, ex.id, it, now, store_media, max_media_bytes)?;
        res.undeleted += 1;
        res.revisions += 1;
        deleted = false;
        content_hash = it.content_hash.clone();
    } else if hash_changed {
        // A still-deleted item whose payload changed stays deleted — a
        // native-deletes source may re-emit trash items with mutated
        // payloads, and an update must never resurrect them.
        new_rev += 1;
        write_full_update(tx, ex.id, new_rev, it, now, run_id, it.deleted)?;
        insert_revision(tx, ex.id, new_rev, it, now, run_id, "updated")?;
        replace_media(tx, ex.id, it, now, store_media, max_media_bytes)?;
        res.updated += 1;
        res.revisions += 1;
        deleted = it.deleted;
        content_hash = it.content_hash.clone();
    } else {
        tx.execute(
            "UPDATE items SET last_seen_at=?1, observed_run_id=?2 WHERE id=?3",
            params![now, run_id, ex.id],
        )
        .map_err(|e| storage_err("failed to bump item last_seen_at", e))?;
        // The content hash excludes media, so bytes that arrive later
        // (`store_media` turned on, a download retried) land here.
        if store_media && brings_new_media(tx, ex.id, it, max_media_bytes)? {
            replace_media(tx, ex.id, it, now, store_media, max_media_bytes)?;
            // New archived bytes are a change an incremental export must see.
            tx.execute(
                "UPDATE items SET last_changed_at=?1 WHERE id=?2",
                params![now, ex.id],
            )
            .map_err(|e| storage_err("failed to bump item last_changed_at", e))?;
        }
        res.unchanged += 1;
    }
    Ok(ExistingRow {
        id: ex.id,
        content_hash,
        revision: new_rev,
        deleted,
    })
}

pub(super) fn write_full_update(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    new_rev: i64,
    it: &PreparedItem,
    now: &str,
    run_id: i64,
    deleted: bool,
) -> Result<(), DbsError> {
    let tags_json = serde_json::to_string(&it.tags)
        .map_err(|e| DbsError::Storage(format!("failed to encode tags: {e}")))?;
    tx.execute(
        "UPDATE items SET
             item_kind=?1, title=?2, url=?3, body=?4, tags_json=?5,
             item_created_at=?6, item_updated_at=?7, content_hash=?8, raw_json=?9,
             revision=?10, last_seen_at=?11, last_changed_at=?11, observed_run_id=?12,
             deleted=?13,
             deleted_at=CASE WHEN ?13 THEN COALESCE(deleted_at, ?11) ELSE NULL END,
             canonical_url=?15
         WHERE id=?14",
        params![
            it.item_kind,
            it.title,
            it.url,
            it.body,
            tags_json,
            it.item_created_at,
            it.item_updated_at,
            it.content_hash,
            it.raw_json,
            new_rev,
            now,
            run_id,
            deleted as i64,
            item_id,
            canonical_of(it),
        ],
    )
    .map_err(|e| storage_err("failed to write item update", e))?;
    Ok(())
}

pub(super) fn insert_revision(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    revision: i64,
    it: &PreparedItem,
    now: &str,
    run_id: i64,
    kind: &str,
) -> Result<(), DbsError> {
    tx.execute(
        "INSERT INTO item_revisions(
             item_id, revision, content_hash, raw_json, title,
             captured_at, captured_run_id, change_kind)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            item_id,
            revision,
            it.content_hash,
            it.raw_json,
            it.title,
            now,
            run_id,
            kind,
        ],
    )
    .map_err(|e| storage_err("failed to insert item revision", e))?;
    Ok(())
}

/// Whether `it` carries media bytes (supplied, or a local file) that the
/// stored rows lack. A remote URL never qualifies, so a failed download
/// cannot replace bytes stored earlier. A file over the cap counts until
/// its path is recorded.
fn brings_new_media(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    it: &PreparedItem,
    max_media_bytes: u64,
) -> Result<bool, DbsError> {
    let fits = |len: u64| max_media_bytes == 0 || len <= max_media_bytes;
    for raw in &it.media {
        let m: MediaRef = serde_json::from_value(raw.clone())
            .map_err(|e| DbsError::Storage(format!("invalid media entry: {e}")))?;
        let (within_cap, is_file) = match &m.data {
            Some(data) if fits(data.len() as u64) => (true, false),
            Some(_) => continue,
            None => match std::fs::metadata(crate::storage::sqlite::shellexpand_home(&m.url)) {
                Ok(meta) if meta.is_file() => (fits(meta.len()), true),
                _ => continue,
            },
        };
        let stored: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM media WHERE item_id=?1 AND url=?2
                     AND (data IS NOT NULL OR (?3 AND local_path IS NOT NULL)))",
                params![item_id, m.url, is_file && !within_cap],
                |r| r.get(0),
            )
            .map_err(|e| storage_err("failed to check stored media", e))?;
        if !stored {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Stored columns of an already-archived media blob.
#[derive(Clone)]
struct KeptBlob {
    local_path: Option<String>,
    sha: Option<String>,
    fetched_at: Option<String>,
    data: Option<Vec<u8>>,
    byte_size: Option<i64>,
}

/// Deletes then re-inserts every media row for `item_id` — a no-op when
/// `it.media` is empty, matching the reference (items that never declare
/// media never touch the `media` table). `OR REPLACE` (not `OR IGNORE`):
/// the same item listing the same URL twice with differing metadata keeps
/// the latest rather than dropping it.
pub(super) fn replace_media(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    it: &PreparedItem,
    now: &str,
    store_media: bool,
    max_media_bytes: u64,
) -> Result<(), DbsError> {
    if it.media.is_empty() {
        return Ok(());
    }
    // Bytes already archived survive a refresh in which this entry's
    // download failed (no new bytes): carry the stored columns over.
    let mut kept: HashMap<String, KeptBlob> = HashMap::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT url, local_path, sha256, fetched_at, data, byte_size
                 FROM media WHERE item_id=?1 AND data IS NOT NULL",
            )
            .map_err(|e| storage_err("failed to read existing media", e))?;
        let rows = stmt
            .query_map(params![item_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    KeptBlob {
                        local_path: r.get(1)?,
                        sha: r.get(2)?,
                        fetched_at: r.get(3)?,
                        data: r.get(4)?,
                        byte_size: r.get(5)?,
                    },
                ))
            })
            .map_err(|e| storage_err("failed to read existing media", e))?;
        for row in rows {
            let (url, blob) = row.map_err(|e| storage_err("failed to read media row", e))?;
            kept.insert(url, blob);
        }
    }
    tx.execute("DELETE FROM media WHERE item_id=?1", params![item_id])
        .map_err(|e| storage_err("failed to clear existing media", e))?;
    let mut seen: HashSet<String> = HashSet::new();
    for raw in &it.media {
        let m: MediaRef = serde_json::from_value(raw.clone())
            .map_err(|e| DbsError::Storage(format!("invalid media entry: {e}")))?;
        let (data, byte_size, sha, local_path) = if store_media {
            if let Some(supplied) = &m.data {
                let (d, size, s) = resolve_supplied_media(supplied, max_media_bytes);
                (d, size, s, None)
            } else {
                resolve_local_media(&m.url, max_media_bytes)
            }
        } else {
            (None, None, None, None)
        };
        let mut fetched_at = data.as_ref().map(|_| now.to_string());
        let (mut data, mut byte_size, mut sha, mut local_path) = (data, byte_size, sha, local_path);
        // A duplicate URL with no bytes of its own must not overwrite the
        // row an earlier entry just wrote (`INSERT OR REPLACE` on url).
        if data.is_none() && !seen.insert(m.url.clone()) {
            continue;
        }
        seen.insert(m.url.clone());
        if data.is_none() {
            if let Some(k) = kept.get(&m.url).cloned() {
                (data, byte_size, sha, local_path, fetched_at) =
                    (k.data, k.byte_size, k.sha, k.local_path, k.fetched_at);
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO media
                 (item_id, url, kind, filename, mime, local_path, sha256, fetched_at, data, byte_size)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                item_id,
                m.url,
                m.kind,
                m.filename,
                m.mime,
                local_path,
                sha,
                fetched_at,
                data,
                byte_size,
            ],
        )
        .map_err(|e| storage_err("failed to insert media row", e))?;
    }
    Ok(())
}

/// Loads a local-file media reference for inline storage. Only **local
/// files** are ingested — a bare URL is left as a reference (v1). A file
/// larger than `max_bytes` (when `>0`) is recorded by path + size, but
/// its bytes are not stored, so an opt-in archive can't be ballooned by
/// one huge asset. Returns `(data, byte_size, sha256, local_path)`.
pub(super) fn resolve_local_media(
    url: &str,
    max_bytes: u64,
) -> (Option<Vec<u8>>, Option<i64>, Option<String>, Option<String>) {
    let expanded = crate::storage::sqlite::shellexpand_home(url);
    let path = std::path::Path::new(&expanded);
    let metadata = match std::fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => return (None, None, None, None),
    };
    let size = metadata.len() as i64;
    let local_path = path.to_string_lossy().into_owned();
    if max_bytes > 0 && metadata.len() > max_bytes {
        return (None, Some(size), None, Some(local_path));
    }
    match std::fs::read(path) {
        Ok(data) => {
            let mut hasher = Sha256::new();
            hasher.update(&data);
            let sha = format!("{:x}", hasher.finalize());
            let len = data.len() as i64;
            (Some(data), Some(len), Some(sha), Some(local_path))
        }
        Err(_) => (None, Some(size), None, Some(local_path)),
    }
}

/// Accepts bytes a connector already fetched over HTTP (`MediaRef::data`).
/// Size-capped identically to [`resolve_local_media`] — over-cap bytes
/// are dropped but the size is still reported. Returns `(data,
/// byte_size, sha256)`.
pub(super) fn resolve_supplied_media(
    data: &[u8],
    max_bytes: u64,
) -> (Option<Vec<u8>>, Option<i64>, Option<String>) {
    let size = data.len() as i64;
    if max_bytes > 0 && (data.len() as u64) > max_bytes {
        return (None, Some(size), None);
    }
    let mut hasher = Sha256::new();
    hasher.update(data);
    let sha = format!("{:x}", hasher.finalize());
    (Some(data.to_vec()), Some(size), Some(sha))
}

/// Upserts `sync_state` (cursor + monotonic watermark) on `conn`, which may
/// be an open transaction.
pub(super) fn save_cursor_on(
    conn: &Connection,
    now: &str,
    source_id: i64,
    cursor: Option<&Cursor>,
    watermark: Option<&str>,
    run_id: i64,
) -> Result<(), DbsError> {
    let cursor_json = cursor
        .map(|c| serde_json::to_string(&c.value))
        .transpose()
        .map_err(|e| DbsError::Storage(format!("failed to encode cursor: {e}")))?;
    conn.execute(
        "INSERT INTO sync_state(source_id, cursor_json, watermark, run_count, updated_at, updated_run_id)
         VALUES (?1, ?2, ?3, COALESCE((SELECT run_count FROM sync_state WHERE source_id=?1), 0), ?4, ?5)
         ON CONFLICT(source_id) DO UPDATE SET
             cursor_json=excluded.cursor_json,
             watermark=CASE
                 WHEN excluded.watermark IS NULL THEN sync_state.watermark
                 WHEN sync_state.watermark IS NULL THEN excluded.watermark
                 WHEN excluded.watermark > sync_state.watermark THEN excluded.watermark
                 ELSE sync_state.watermark END,
             updated_at=excluded.updated_at,
             updated_run_id=excluded.updated_run_id",
        params![source_id, cursor_json, watermark, now, run_id],
    )
    .map_err(|e| storage_err("failed to save cursor", e))?;
    Ok(())
}

/// SQLite integers are signed 64-bit; rusqlite no longer binds `u64`.
/// Counters never approach `i64::MAX`, so saturate rather than fail.
pub(super) fn sql_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}
