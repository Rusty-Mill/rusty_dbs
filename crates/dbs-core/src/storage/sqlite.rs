//! SQLite connection setup.
//!
//! Mirrors the connection-configuration half of `src/dbs/storage/sqlite.py`
//! in baileyrd/Daily-Backup-System (pinned `@6cc6491`) — `SqliteStorage.
//! __init__`/`_configure`. The `Storage` trait implementation itself
//! (upsert/query methods) is out of scope for this issue; that's the
//! engine issues (#16/#17/#19/#20) building on top of this connection and
//! [`crate::storage::migrations`].

use std::path::Path;

use rusqlite::Connection;

use crate::errors::DbsError;
use crate::storage::migrations;

/// Opens a SQLite connection at `path` (or a private in-memory database
/// for `":memory:"`/`""`/any `file::memory:` prefix — this simplified
/// port doesn't honor URI query params like `?cache=shared`, unlike the
/// reference's plain `sqlite3.connect(path)`), applies the reference's
/// pragmas, and runs pending migrations.
///
/// Pragmas, matching `SqliteStorage._configure` exactly: `journal_mode
/// = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout =
/// 30000` (generous — under `--parallel N`, several worker connections
/// share the single WAL writer slot, and one worker's flush must not time
/// out another's commit).
pub fn open_connection(path: &str) -> Result<Connection, DbsError> {
    open_with_clock(path, std::time::SystemTime::now)
}

fn open_with_clock(
    path: &str,
    now: impl FnOnce() -> std::time::SystemTime,
) -> Result<Connection, DbsError> {
    let is_memory = path.is_empty() || path == ":memory:" || path.starts_with("file::memory:");

    let mut backup_target = None;
    let mut conn = if is_memory {
        Connection::open_in_memory()
            .map_err(|e| DbsError::Storage(format!("failed to open in-memory database: {e}")))?
    } else {
        let expanded = shellexpand_home(path);
        if let Some(parent) = Path::new(&expanded).parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                DbsError::Storage(format!(
                    "failed to create parent directory for {expanded:?}: {e}"
                ))
            })?;
        }
        let conn = Connection::open(&expanded)
            .map_err(|e| DbsError::Storage(format!("failed to open database {expanded:?}: {e}")))?;
        backup_target = Some(expanded);
        conn
    };

    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| DbsError::Storage(format!("failed to set journal_mode: {e}")))?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| DbsError::Storage(format!("failed to set synchronous: {e}")))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| DbsError::Storage(format!("failed to set foreign_keys: {e}")))?;
    conn.pragma_update(None, "busy_timeout", 30_000i64)
        .map_err(|e| DbsError::Storage(format!("failed to set busy_timeout: {e}")))?;

    if let Some(path) = backup_target {
        backup_before_migrate(&conn, &path, now)?;
    }
    migrations::migrate(&mut conn)?;
    Ok(conn)
}

/// Snapshots an existing database (`VACUUM INTO`) beside itself as
/// `<path>.pre-migrate-v<from>-<unix_ms>.bak` when migrations are pending.
/// Brand-new (schema-less) databases and up-to-date ones are left alone; an
/// existing database with no migration records is backed up as `v0`. Fails closed: an error here aborts before any migration runs.
fn backup_before_migrate(
    conn: &Connection,
    path: &str,
    now: impl FnOnce() -> std::time::SystemTime,
) -> Result<Option<String>, DbsError> {
    let (current, todo) = migrations::pending(conn)?;
    if todo == 0 || migrations::is_empty(conn)? {
        return Ok(None);
    }
    let ms = now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let dest = format!("{path}.pre-migrate-v{current}-{ms}.bak");
    conn.execute("VACUUM INTO ?1", [&dest]).map_err(|e| {
        DbsError::Storage(format!(
            "refusing to migrate: backup to {dest:?} failed: {e}"
        ))
    })?;
    Ok(Some(dest))
}

/// Minimal `~` expansion (home directory only, at the start of the path)
/// — avoids pulling in a dedicated crate for a single-purpose need this
/// small; not a general shell-expansion implementation.
pub(crate) fn shellexpand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return Path::new(&home).join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_connection_memory_variants_all_work() {
        for path in [":memory:", "", "file::memory:?cache=shared"] {
            let conn = open_connection(path).unwrap();
            let version: i64 = conn
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(version, migrations::SCHEMA_VERSION);
        }
    }

    #[test]
    fn open_connection_sets_expected_pragmas() {
        let conn = open_connection(":memory:").unwrap();
        let foreign_keys: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);
        let busy_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 30_000);
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rusty_dbs_bk_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn baks(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains(".pre-migrate-"))
            .collect()
    }

    /// Creates a DB with only migration 1 applied.
    fn old_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        let (v, sql) = migrations::MIGRATIONS[0];
        for s in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            conn.execute(s, []).unwrap();
        }
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, 'x')",
            [v],
        )
        .unwrap();
    }

    #[test]
    fn pending_migrations_trigger_a_backup() {
        let dir = tmp("pending");
        let db = dir.join("a.sqlite3");
        old_db(&db);
        drop(open_connection(db.to_str().unwrap()).unwrap());
        let b = baks(&dir);
        assert_eq!(b.len(), 1);
        let name = b[0].file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.contains("pre-migrate-v1-"), "{name}");
        let bk = Connection::open(&b[0]).unwrap();
        assert_eq!(
            migrations::pending(&bk).unwrap().0,
            1,
            "pre-migration schema"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn no_backup_for_fresh_or_current_databases() {
        let dir = tmp("none");
        let db = dir.join("a.sqlite3");
        drop(open_connection(db.to_str().unwrap()).unwrap()); // fresh
        drop(open_connection(db.to_str().unwrap()).unwrap()); // current
        assert!(baks(&dir).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_failure_aborts_open_connection_before_migrating() {
        let dir = tmp("fail");
        let db = dir.join("a.db");
        old_db(&db);
        // VACUUM INTO must refuse a nonempty destination. Fix the timestamp
        // so we can force that collision without relying on OS path limits.
        let existing = dir.join("a.db.pre-migrate-v1-0.bak");
        std::fs::write(&existing, b"original").unwrap();
        let err = open_with_clock(db.to_str().unwrap(), || std::time::UNIX_EPOCH).unwrap_err();
        assert!(err.to_string().contains("refusing to migrate"), "{err}");
        let conn = Connection::open(&db).unwrap();
        assert_eq!(migrations::pending(&conn).unwrap().0, 1, "nothing migrated");
        drop(conn);
        assert_eq!(baks(&dir), [existing.clone()]);
        assert_eq!(std::fs::read(existing).unwrap(), b"original");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unversioned_nonempty_database_is_backed_up_as_v0() {
        let dir = tmp("v0");
        let db = dir.join("a.sqlite3");
        Connection::open(&db)
            .unwrap()
            .execute("CREATE TABLE legacy(x)", [])
            .unwrap();
        drop(open_connection(db.to_str().unwrap()).unwrap());
        let b = baks(&dir);
        assert_eq!(b.len(), 1);
        assert!(b[0].to_string_lossy().contains("pre-migrate-v0-"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn table_named_like_the_sqlite_prefix_still_counts_as_existing_data() {
        let dir = tmp("prefix");
        let db = dir.join("a.sqlite3");
        Connection::open(&db)
            .unwrap()
            .execute("CREATE TABLE sqliteData(x)", [])
            .unwrap();
        drop(open_connection(db.to_str().unwrap()).unwrap());
        assert_eq!(baks(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn schema_read_failure_is_propagated_not_treated_as_empty() {
        let dir = tmp("corrupt");
        let db = dir.join("a.sqlite3");
        std::fs::write(&db, vec![0xABu8; 8192]).unwrap();
        assert!(open_connection(db.to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_connection_creates_parent_directories_for_a_file_path() {
        let dir = std::env::temp_dir().join(format!("rusty_dbs_test_{}", std::process::id()));
        let db_path = dir.join("nested").join("dir").join("test.sqlite3");
        let conn = open_connection(db_path.to_str().unwrap()).unwrap();
        drop(conn);
        assert!(db_path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shellexpand_home_expands_leading_tilde() {
        if let Some(home) = std::env::var_os("HOME") {
            let expanded = shellexpand_home("~/dbs.sqlite3");
            assert_eq!(
                expanded,
                Path::new(&home).join("dbs.sqlite3").to_string_lossy()
            );
        }
    }

    #[test]
    fn shellexpand_home_leaves_absolute_paths_unchanged() {
        assert_eq!(shellexpand_home("/tmp/dbs.sqlite3"), "/tmp/dbs.sqlite3");
    }
}
