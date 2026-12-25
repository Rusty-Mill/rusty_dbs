//! Import another dbs database file into the live one (`dbs import-db`).
//!
//! The source file is never modified: it is opened read-only and
//! snapshotted (`VACUUM INTO`, WAL-safe) into a private temp directory;
//! only that copy is migrated to the current schema, so any dbs database
//! from v1 onward is accepted. The copy is then `ATTACH`ed to the live
//! connection and merged in a single transaction (rolled back for a dry
//! run, so its counts are exactly what a real import would do):
//!
//! * sources match on `name` (a same-name source of a different `type`
//!   aborts the import); existing ones are kept as-is;
//! * runs match on `(source, started_at, mode)`;
//! * items match on `(source, external_id)`; an item the live database
//!   already has is skipped (live wins), a new one is copied together
//!   with its revisions and media.
//!
//! Re-running is therefore a no-op. Secrets, `.env` files, sync cursors
//! and locks are deliberately not imported.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::errors::DbsError;
use crate::storage::migrations;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// What an import added and skipped (already present in the live database).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    pub dry_run: bool,
    /// Highest schema version the source file had before migration.
    pub source_schema_version: i64,
    pub sources_added: usize,
    pub sources_skipped: usize,
    pub runs_added: usize,
    pub runs_skipped: usize,
    pub items_added: usize,
    pub items_skipped: usize,
    pub revisions_added: usize,
    pub media_added: usize,
}

fn cfg_err(msg: String) -> DbsError {
    DbsError::Config(msg)
}

fn sql_err(what: &str, e: rusqlite::Error) -> DbsError {
    DbsError::Storage(format!("import-db: {what}: {e}"))
}

/// Cheap input validation: an existing regular file with an SQLite header
/// that is not the live database (`live`, when it is a file path).
pub fn check_source(path: &Path, live: Option<&str>) -> Result<(), DbsError> {
    use std::io::Read;
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| cfg_err(format!("cannot read {shown}: {e}")))?;
    if !meta.is_file() {
        return Err(cfg_err(format!("{shown} is not a regular file")));
    }
    let mut head = [0u8; 16];
    let mut file =
        std::fs::File::open(path).map_err(|e| cfg_err(format!("cannot read {shown}: {e}")))?;
    if file.read_exact(&mut head).is_err() || &head != SQLITE_MAGIC {
        return Err(cfg_err(format!("{shown} is not a SQLite database file")));
    }
    if let Some(live) = live {
        if is_live_database(live, path)? {
            return Err(cfg_err(format!("{shown} is the live database itself")));
        }
    }
    Ok(())
}

/// Private temp directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, DbsError> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("dbs-import-{}-{nanos}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .map_err(|e| DbsError::Storage(format!("import-db: cannot create temp dir: {e}")))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Snapshots `src` (read-only) to `dest`, verifies it and migrates the copy
/// to the current schema. Returns the source's pre-migration version.
fn prepare_copy(src: &Path, dest: &Path) -> Result<i64, DbsError> {
    let shown = src.display();
    let bad = |e: rusqlite::Error| cfg_err(format!("{shown} is not a readable dbs database: {e}"));
    let ro = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(bad)?;
    let dest_str = dest
        .to_str()
        .ok_or_else(|| DbsError::Storage("import-db: non-UTF-8 temp path".into()))?;
    ro.execute("VACUUM INTO ?1", [dest_str]).map_err(bad)?;
    drop(ro);

    let mut copy = Connection::open(dest).map_err(|e| sql_err("open temp copy", e))?;
    let check: String = copy
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(bad)?;
    if check != "ok" {
        return Err(cfg_err(format!("{shown} failed integrity check: {check}")));
    }
    let (version, _) = migrations::pending(&copy)?;
    if version < 1 {
        return Err(cfg_err(format!(
            "{shown} has no dbs schema_migrations records — not a dbs database"
        )));
    }
    if version > migrations::SCHEMA_VERSION {
        return Err(cfg_err(format!(
            "{shown} has schema v{version}, newer than this build (v{}); upgrade dbs first",
            migrations::SCHEMA_VERSION
        )));
    }
    migrations::migrate(&mut copy)?;
    // quick_check ignores foreign keys; a dangling reference would make the
    // merge silently drop rows, so reject it up front.
    let dangling = copy
        .prepare("PRAGMA foreign_key_check")
        .and_then(|mut s| s.exists([]))
        .map_err(bad)?;
    if dangling {
        return Err(cfg_err(format!(
            "{shown} has rows with dangling references (foreign_key_check failed); refusing a partial import"
        )));
    }
    Ok(version)
}

/// Dry-run entry point: runs the import against a throwaway snapshot of the
/// live database (or a fresh one if it doesn't exist yet), opened the same
/// way the real import opens it, so nothing at `live` is created, migrated,
/// backed up or otherwise touched.
pub fn preview(live: &str, source: &Path) -> Result<ImportReport, DbsError> {
    check_source(source, Some(live))?;
    let tmp = TempDir::new()?;
    let snap = tmp.0.join("live.sqlite3");
    let snap_str = snap
        .to_str()
        .ok_or_else(|| DbsError::Storage("import-db: non-UTF-8 temp path".into()))?;
    let in_memory = live.is_empty() || live.starts_with(':') || live.starts_with("file:");
    if !in_memory && Path::new(live).exists() {
        let bad = |e: rusqlite::Error| sql_err("snapshot live database", e);
        let ro =
            Connection::open_with_flags(live, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(bad)?;
        ro.execute("VACUUM INTO ?1", [snap_str]).map_err(bad)?;
    }
    crate::storage::sqlite_storage::SqliteStorage::open(snap_str)?.import_db(source, true)
}

/// Whether `source` is the file the live database opens, by file identity
/// (device + inode on Unix, so hard links and symlinks count) of the same
/// resolved path the normal opener uses. A destination that does not exist
/// yet cannot be the source; any other failure to inspect it fails closed.
/// Off Unix std has no stable file id, so a file destination is refused
/// outright (existing or not: opening a new one would make it "existing"
/// for the re-check), i.e. import-db is Unix-only.
fn is_live_database(live: &str, source: &Path) -> Result<bool, DbsError> {
    if live.is_empty() || live.starts_with(':') || live.starts_with("file:") {
        return Ok(false);
    }
    let live = PathBuf::from(crate::storage::sqlite::shellexpand_home(live));
    #[cfg(not(unix))]
    return Err(cfg_err(format!(
        "import-db is only supported on Unix: cannot establish whether {} is the live database ({})",
        source.display(),
        live.display()
    )));
    #[cfg(unix)]
    let live_meta = match std::fs::metadata(&live) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(cfg_err(format!(
                "cannot establish whether {} is the live database ({}): {e}",
                source.display(),
                live.display()
            )))
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let src_meta = std::fs::metadata(source)
            .map_err(|e| cfg_err(format!("cannot read {}: {e}", source.display())))?;
        Ok((live_meta.dev(), live_meta.ino()) == (src_meta.dev(), src_meta.ino()))
    }
}

/// Imports `source` into `live`. With `dry_run` nothing is written.
pub fn import_db(
    live: &mut Connection,
    source: &Path,
    dry_run: bool,
) -> Result<ImportReport, DbsError> {
    check_source(source, live.path())?;
    let tmp = TempDir::new()?;
    let copy = tmp.0.join("old.sqlite3");
    let version = prepare_copy(source, &copy)?;

    let copy_str = copy
        .to_str()
        .ok_or_else(|| DbsError::Storage("import-db: non-UTF-8 temp path".into()))?;
    live.execute("ATTACH DATABASE ?1 AS old", [copy_str])
        .map_err(|e| sql_err("attach copy", e))?;
    let merged = merge(live, dry_run, version);
    let detached = live.execute_batch("DETACH DATABASE old");
    let report = merged?;
    detached.map_err(|e| sql_err("detach copy", e))?;
    Ok(report)
}

/// Finds the live run id for each old run by `(source, started_at, mode)`.
const MAP_RUNS: &str = "UPDATE imp_run SET new_id = (
    SELECT MIN(x.id) FROM main.sync_runs x
    JOIN old.sync_runs r ON r.id = imp_run.old_id
    JOIN imp_src m ON m.old_id = r.source_id
    WHERE x.source_id = m.new_id AND x.started_at = r.started_at AND x.mode = r.mode)
    WHERE new_id IS NULL";

const SETUP: &str = "
CREATE TEMP TABLE imp_src AS
    SELECT o.id AS old_id, s.id AS new_id
    FROM old.sources o JOIN main.sources s ON s.name = o.name;
CREATE TEMP TABLE imp_run (old_id INTEGER PRIMARY KEY, new_id INTEGER);
INSERT INTO imp_run(old_id)
    SELECT r.id FROM old.sync_runs r JOIN imp_src m ON m.old_id = r.source_id;
";

const INSERT_RUNS: &str = "
INSERT INTO main.sync_runs(source_id, plugin_id, status, mode, started_at, finished_at,
    items_seen, items_created, items_updated, items_unchanged, items_deleted,
    items_undeleted, revisions, cursor_before, cursor_after, error, warnings,
    duration_ms, items_failed)
SELECT m.new_id, r.plugin_id, r.status, r.mode, r.started_at, r.finished_at,
    r.items_seen, r.items_created, r.items_updated, r.items_unchanged, r.items_deleted,
    r.items_undeleted, r.revisions, r.cursor_before, r.cursor_after, r.error, r.warnings,
    r.duration_ms, r.items_failed
FROM old.sync_runs r
JOIN imp_src m ON m.old_id = r.source_id
JOIN imp_run p ON p.old_id = r.id AND p.new_id IS NULL
ORDER BY r.id";

const SELECT_NEW_ITEMS: &str = "
CREATE TEMP TABLE imp_new AS
SELECT i.id AS old_id FROM old.items i JOIN imp_src m ON m.old_id = i.source_id
WHERE NOT EXISTS (SELECT 1 FROM main.items x
    WHERE x.source_id = m.new_id AND x.external_id = i.external_id)";

const INSERT_ITEMS: &str = "
INSERT INTO main.items(source_id, external_id, item_kind, title, url, body, tags_json,
    item_created_at, item_updated_at, content_hash, raw_json, revision, first_seen_at,
    last_seen_at, last_changed_at, observed_run_id, deleted, deleted_at)
SELECT m.new_id, i.external_id, i.item_kind, i.title, i.url, i.body, i.tags_json,
    i.item_created_at, i.item_updated_at, i.content_hash, i.raw_json, i.revision,
    i.first_seen_at, i.last_seen_at, i.last_changed_at, r.new_id, i.deleted, i.deleted_at
FROM old.items i
JOIN imp_new n ON n.old_id = i.id
JOIN imp_src m ON m.old_id = i.source_id
JOIN imp_run r ON r.old_id = i.observed_run_id";

const MAP_ITEMS: &str = "
CREATE TEMP TABLE imp_item AS
SELECT n.old_id AS old_id, x.id AS new_id
FROM imp_new n
JOIN old.items i ON i.id = n.old_id
JOIN imp_src m ON m.old_id = i.source_id
JOIN main.items x ON x.source_id = m.new_id AND x.external_id = i.external_id";

const INSERT_REVISIONS: &str = "
INSERT INTO main.item_revisions(item_id, revision, content_hash, raw_json, title,
    captured_at, captured_run_id, change_kind)
SELECT t.new_id, v.revision, v.content_hash, v.raw_json, v.title, v.captured_at,
    r.new_id, v.change_kind
FROM old.item_revisions v
JOIN imp_item t ON t.old_id = v.item_id
JOIN imp_run r ON r.old_id = v.captured_run_id";

const INSERT_MEDIA: &str = "
INSERT INTO main.media(item_id, url, kind, filename, mime, local_path, sha256,
    fetched_at, data, byte_size)
SELECT t.new_id, d.url, d.kind, d.filename, d.mime, d.local_path, d.sha256,
    d.fetched_at, d.data, d.byte_size
FROM old.media d JOIN imp_item t ON t.old_id = d.item_id";

const CLEANUP: &str = "
DROP TABLE imp_src; DROP TABLE imp_run; DROP TABLE imp_new; DROP TABLE imp_item;";

fn count(conn: &Connection, sql: &str) -> Result<usize, DbsError> {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .map(|n| usize::try_from(n).unwrap_or(0))
        .map_err(|e| sql_err("count", e))
}

fn run(conn: &Connection, what: &str, sql: &str) -> Result<usize, DbsError> {
    conn.execute(sql, []).map_err(|e| sql_err(what, e))
}

fn batch(conn: &Connection, what: &str, sql: &str) -> Result<(), DbsError> {
    conn.execute_batch(sql).map_err(|e| sql_err(what, e))
}

/// Derives `canonical_url` for the just-imported items (the column is not
/// copied: it is rebuilt from `url` with the live build's rules).
fn set_canonical_urls(conn: &Connection) -> Result<(), DbsError> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT x.id, x.url FROM imp_item t JOIN main.items x ON x.id = t.new_id \
                 WHERE x.url IS NOT NULL",
            )
            .map_err(|e| sql_err("select imported urls", e))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| sql_err("query imported urls", e))?;
        rows.collect::<Result<_, _>>()
            .map_err(|e| sql_err("read imported urls", e))?
    };
    for (id, url) in rows {
        let Some(canonical) = crate::canonical_url::canonical_url(&url) else {
            continue;
        };
        conn.execute(
            "UPDATE main.items SET canonical_url = ?1 WHERE id = ?2",
            rusqlite::params![canonical, id],
        )
        .map_err(|e| sql_err("write canonical_url", e))?;
    }
    Ok(())
}

fn merge(live: &mut Connection, dry_run: bool, version: i64) -> Result<ImportReport, DbsError> {
    let tx = live
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| sql_err("begin", e))?;

    let conflicts: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT o.name FROM old.sources o JOIN main.sources s ON s.name = o.name \
                 WHERE s.type != o.type",
            )
            .map_err(|e| sql_err("check sources", e))?;
        let rows = stmt
            .query_map([], |r| r.get(0))
            .map_err(|e| sql_err("check sources", e))?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(|e| sql_err("check sources", e))?
    };
    if !conflicts.is_empty() {
        return Err(cfg_err(format!(
            "source(s) {} exist in the live database with a different type; nothing imported",
            conflicts.join(", ")
        )));
    }

    let old_sources = count(&tx, "SELECT COUNT(*) FROM old.sources")?;
    let sources_added = run(
        &tx,
        "insert sources",
        "INSERT INTO main.sources(name, type, plugin_id, config_json, schema_version, enabled, created_at) \
         SELECT name, type, plugin_id, config_json, schema_version, enabled, created_at \
         FROM old.sources WHERE name NOT IN (SELECT name FROM main.sources)",
    )?;

    batch(&tx, "map sources/runs", SETUP)?;
    let old_runs = count(&tx, "SELECT COUNT(*) FROM imp_run")?;
    // Map runs the live db already has, insert the rest, then map those.
    run(&tx, "map runs", MAP_RUNS)?;
    let runs_added = run(&tx, "insert runs", INSERT_RUNS)?;
    run(&tx, "map runs", MAP_RUNS)?;
    if count(&tx, "SELECT COUNT(*) FROM imp_run WHERE new_id IS NULL")? > 0 {
        return Err(DbsError::Storage("import-db: failed to map runs".into()));
    }

    let old_items = count(&tx, "SELECT COUNT(*) FROM old.items")?;
    batch(&tx, "select new items", SELECT_NEW_ITEMS)?;
    let to_add = count(&tx, "SELECT COUNT(*) FROM imp_new")?;
    let items_added = run(&tx, "insert items", INSERT_ITEMS)?;
    if items_added != to_add {
        return Err(DbsError::Storage(format!(
            "import-db: copied {items_added} of {to_add} items (dangling run reference?); nothing imported"
        )));
    }
    batch(&tx, "map items", MAP_ITEMS)?;
    set_canonical_urls(&tx)?;
    let revisions_added = run(&tx, "insert revisions", INSERT_REVISIONS)?;
    let media_added = run(&tx, "insert media", INSERT_MEDIA)?;
    batch(&tx, "cleanup", CLEANUP)?;

    if dry_run {
        tx.rollback().map_err(|e| sql_err("rollback", e))?;
    } else {
        tx.commit().map_err(|e| sql_err("commit", e))?;
    }
    Ok(ImportReport {
        dry_run,
        source_schema_version: version,
        sources_added,
        sources_skipped: old_sources - sources_added,
        runs_added,
        runs_skipped: old_runs - runs_added,
        items_added,
        items_skipped: old_items.saturating_sub(items_added),
        revisions_added,
        media_added,
    })
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::storage::sqlite::open_connection;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dbs_import_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A database holding only migration 1 (the v1 schema), or fully migrated.
    fn fixture(path: &Path, v1_only: bool) -> Connection {
        let mut conn = Connection::open(path).unwrap();
        if v1_only {
            let (v, sql) = migrations::MIGRATIONS[0];
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, 'x')",
                [v],
            )
            .unwrap();
        } else {
            migrations::migrate(&mut conn).unwrap();
        }
        conn
    }

    /// One source `s` (type `t`) with a run and items `ids`, each with a
    /// revision and a media row.
    fn seed(conn: &Connection, ty: &str, ids: &[&str]) {
        conn.execute_batch(&format!(
            "INSERT INTO sources(name,type,plugin_id,created_at) VALUES ('s','{ty}','p','c');
             INSERT INTO sync_runs(source_id,plugin_id,status,mode,started_at)
                VALUES (1,'p','success','full','2020-01-01');"
        ))
        .unwrap();
        for id in ids {
            conn.execute_batch(&format!(
                "INSERT INTO items(source_id,external_id,item_kind,title,url,content_hash,raw_json,
                    first_seen_at,last_seen_at,last_changed_at,observed_run_id)
                 VALUES (1,'{id}','link','old {id}','https://www.example.com/{id}/?utm_source=x',
                    'h','{{}}','a','b','c',1);
                 INSERT INTO item_revisions(item_id,revision,content_hash,raw_json,captured_at,
                    captured_run_id,change_kind)
                 VALUES ((SELECT id FROM items WHERE external_id='{id}'),1,'h','{{}}','a',1,'created');
                 INSERT INTO media(item_id,url) VALUES
                    ((SELECT id FROM items WHERE external_id='{id}'),'http://x/{id}');"
            ))
            .unwrap();
        }
    }

    fn n(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn live_db(dir: &Path) -> Connection {
        open_connection(dir.join("live.sqlite3").to_str().unwrap()).unwrap()
    }

    #[test]
    fn imports_v1_and_latest_schema_and_leaves_source_untouched() {
        for v1 in [true, false] {
            let dir = tmp(&format!("happy{v1}"));
            let old = dir.join("old.db");
            seed(&fixture(&old, v1), "rss", &["a", "b"]);
            let before = std::fs::read(&old).unwrap();
            let mut live = live_db(&dir);
            let r = import_db(&mut live, &old, false).unwrap();
            assert_eq!(r.source_schema_version, if v1 { 1 } else { 8 });
            assert_eq!(
                (
                    r.sources_added,
                    r.runs_added,
                    r.items_added,
                    r.revisions_added,
                    r.media_added
                ),
                (1, 1, 2, 2, 2)
            );
            assert_eq!(n(&live, "items"), 2);
            let canon: i64 = live
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE canonical_url = 'https://example.com/' || external_id",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(canon, 2, "imported items get canonical_url");
            let run_ok: i64 = live
                .query_row(
                    "SELECT COUNT(*) FROM items i JOIN sync_runs r ON r.id=i.observed_run_id",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(run_ok, 2);
            assert_eq!(std::fs::read(&old).unwrap(), before, "source modified");
            let files = std::fs::read_dir(&dir).unwrap().count();
            assert_eq!(files, 2 + 2, "unexpected files (old + live + wal/shm)");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn rerun_is_idempotent() {
        let dir = tmp("rerun");
        let old = dir.join("old.db");
        seed(&fixture(&old, true), "rss", &["a", "b"]);
        let mut live = live_db(&dir);
        import_db(&mut live, &old, false).unwrap();
        let r = import_db(&mut live, &old, false).unwrap();
        assert_eq!(
            (
                r.sources_added,
                r.runs_added,
                r.items_added,
                r.revisions_added,
                r.media_added
            ),
            (0, 0, 0, 0, 0)
        );
        assert_eq!(
            (r.sources_skipped, r.runs_skipped, r.items_skipped),
            (1, 1, 2)
        );
        assert_eq!(
            (n(&live, "items"), n(&live, "sync_runs"), n(&live, "media")),
            (2, 1, 2)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn existing_live_items_win_and_only_new_ones_are_added() {
        let dir = tmp("merge");
        let old = dir.join("old.db");
        seed(&fixture(&old, false), "rss", &["a", "b"]);
        let mut live = live_db(&dir);
        seed(&live, "rss", &["a"]);
        live.execute("UPDATE items SET title='live a' WHERE external_id='a'", [])
            .unwrap();
        let r = import_db(&mut live, &old, false).unwrap();
        assert_eq!((r.sources_added, r.items_added, r.items_skipped), (0, 1, 1));
        let title: String = live
            .query_row("SELECT title FROM items WHERE external_id='a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(title, "live a");
        assert_eq!(n(&live, "items"), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dry_run_reports_the_same_counts_and_writes_nothing() {
        let dir = tmp("dry");
        let old = dir.join("old.db");
        seed(&fixture(&old, true), "rss", &["a", "b"]);
        let mut live = live_db(&dir);
        let dry = import_db(&mut live, &old, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(
            (
                n(&live, "sources"),
                n(&live, "items"),
                n(&live, "sync_runs")
            ),
            (0, 0, 0)
        );
        let real = import_db(&mut live, &old, false).unwrap();
        assert_eq!(
            ImportReport {
                dry_run: false,
                ..dry
            },
            real
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preview_leaves_missing_and_older_destinations_untouched() {
        let dir = tmp("preview");
        let old = dir.join("old.db");
        seed(&fixture(&old, true), "rss", &["a", "b"]);
        let snapshot = |d: &Path| {
            let mut v: Vec<_> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| {
                    let p = e.unwrap().path();
                    (p.clone(), std::fs::read(&p).unwrap())
                })
                .collect();
            v.sort();
            v
        };
        // Missing destination (and missing parent): nothing may be created.
        let missing = dir.join("nested").join("live.sqlite3");
        let r = preview(missing.to_str().unwrap(), &old).unwrap();
        assert_eq!((r.dry_run, r.items_added), (true, 2));
        assert!(!dir.join("nested").exists());
        // Older (v1) destination: bytes, sidecars and backups all unchanged.
        let live = dir.join("live.sqlite3");
        drop(fixture(&live, true));
        let before = snapshot(&dir);
        let r = preview(live.to_str().unwrap(), &old).unwrap();
        assert_eq!(r.items_added, 2);
        assert_eq!(snapshot(&dir), before);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bad_inputs_fail_closed_and_leave_live_untouched() {
        let dir = tmp("bad");
        let mut live = live_db(&dir);
        seed(&live, "rss", &["a"]);
        let garbage = dir.join("garbage.db");
        std::fs::write(&garbage, b"definitely not sqlite").unwrap();
        let corrupt = dir.join("corrupt.db");
        let mut bytes = SQLITE_MAGIC.to_vec();
        bytes.extend(vec![0xABu8; 8192]);
        std::fs::write(&corrupt, bytes).unwrap();
        let plain = dir.join("plain.db"); // valid SQLite, not dbs
        Connection::open(&plain)
            .unwrap()
            .execute("CREATE TABLE t(x)", [])
            .unwrap();
        let newer = dir.join("newer.db");
        let nc = fixture(&newer, false);
        nc.execute("INSERT INTO schema_migrations VALUES (99,'x')", [])
            .unwrap();
        drop(nc);
        let live_path = dir.join("live.sqlite3");
        for (path, needle) in [
            (dir.join("missing.db"), "cannot read"),
            (dir.clone(), "not a regular file"),
            (garbage, "not a SQLite"),
            (corrupt, "dbs database"),
            (plain, "not a dbs database"),
            (newer, "newer than this build"),
            (live_path, "live database itself"),
        ] {
            let err = import_db(&mut live, &path, false).unwrap_err().to_string();
            assert!(err.contains(needle), "{path:?}: {err}");
        }
        assert_eq!(n(&live, "items"), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dangling_references_are_rejected_not_silently_dropped() {
        let dir = tmp("fk");
        let old = dir.join("old.db");
        let conn = fixture(&old, true);
        seed(&conn, "rss", &["a"]);
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute("UPDATE item_revisions SET captured_run_id = 99", [])
            .unwrap();
        drop(conn);
        let mut live = live_db(&dir);
        let err = import_db(&mut live, &old, false).unwrap_err().to_string();
        assert!(err.contains("dangling"), "{err}");
        assert_eq!(n(&live, "items"), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn hard_links_and_symlinks_to_the_live_database_are_refused() {
        let dir = tmp("identity");
        let mut live = live_db(&dir);
        let live_path = dir.join("live.sqlite3");
        let hard = dir.join("hard.db");
        std::fs::hard_link(&live_path, &hard).unwrap();
        let sym = dir.join("sym.db");
        std::os::unix::fs::symlink(&live_path, &sym).unwrap();
        let live_str = live_path.to_str().unwrap();
        let tree = |d: &Path| {
            let mut v: Vec<_> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| {
                    let p = e.unwrap().path();
                    (p.clone(), std::fs::read(&p).unwrap())
                })
                .collect();
            v.sort();
            v
        };
        let before = tree(&dir);
        for alias in [&hard, &sym] {
            for err in [
                import_db(&mut live, alias, false).unwrap_err(),
                preview(live_str, alias).unwrap_err(),
                check_source(alias, Some(live_str)).unwrap_err(),
            ] {
                assert!(err.to_string().contains("live database itself"), "{err}");
            }
        }
        assert_eq!(tree(&dir), before, "db, sidecars or backups changed");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn uninspectable_destination_fails_closed() {
        let dir = tmp("failclosed");
        let old = dir.join("old.db");
        seed(&fixture(&old, true), "rss", &["a"]);
        // `<file>/live.db`: stat fails with ENOTDIR, not NotFound.
        let bogus = old.join("live.db");
        let err = check_source(&old, Some(bogus.to_str().unwrap())).unwrap_err();
        assert!(err.to_string().contains("cannot establish"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn same_name_source_of_another_type_aborts_everything() {
        let dir = tmp("conflict");
        let old = dir.join("old.db");
        seed(&fixture(&old, true), "rss", &["a"]);
        let mut live = live_db(&dir);
        seed(&live, "reddit", &["z"]);
        let err = import_db(&mut live, &old, false).unwrap_err().to_string();
        assert!(err.contains("different type"), "{err}");
        assert_eq!((n(&live, "items"), n(&live, "sync_runs")), (1, 1));
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Off Unix import-db is refused outright (see `is_live_database`).
/// Compiled and run only on non-Unix targets; CI is Linux-only, so these
/// have not been executed by CI.
#[cfg(test)]
#[cfg(not(unix))]
mod tests_non_unix {
    use super::*;
    use crate::storage::sqlite::open_connection;

    #[test]
    fn import_is_refused_before_any_write_even_for_a_missing_destination() {
        let dir = std::env::temp_dir().join(format!("dbs_import_nonunix2_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.sqlite3");
        drop(open_connection(src.to_str().unwrap()).unwrap());
        let missing = dir.join("nested").join("live.sqlite3");
        let err = preview(missing.to_str().unwrap(), &src)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only supported on Unix"), "{err}");
        assert!(!dir.join("nested").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn existing_destination_is_refused_before_any_write() {
        let dir = std::env::temp_dir().join(format!("dbs_import_nonunix_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.sqlite3");
        drop(open_connection(live.to_str().unwrap()).unwrap());
        let src = dir.join("src.sqlite3");
        std::fs::copy(&live, &src).unwrap();
        let snapshot = || {
            let mut v: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| {
                    let p = e.unwrap().path();
                    (p.clone(), std::fs::read(&p).unwrap())
                })
                .collect();
            v.sort();
            v
        };
        let before = snapshot();
        let err = preview(live.to_str().unwrap(), &src)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only supported on Unix"), "{err}");
        let mut conn = Connection::open(&live).unwrap();
        let err = import_db(&mut conn, &src, false).unwrap_err().to_string();
        assert!(err.contains("only supported on Unix"), "{err}");
        drop(conn);
        assert_eq!(snapshot(), before, "db, sidecars or backups changed");
        std::fs::remove_dir_all(&dir).ok();
    }
}
