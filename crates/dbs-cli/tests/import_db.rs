//! `dbs import-db` end to end, with disposable databases only.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;

fn temp_dir(label: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("dbs-cli-import-db-{label}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path) -> PathBuf {
    let path = dir.join("dbs.toml");
    std::fs::write(&path, "[dbs]\ndatabase = \"data/dbs.sqlite3\"\n").unwrap();
    path
}

/// A schema-v1-only database with one source and two items.
fn v1_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
         CREATE TABLE sources (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE,
            type TEXT NOT NULL, plugin_id TEXT NOT NULL, config_json TEXT NOT NULL DEFAULT '{}',
            schema_version INTEGER NOT NULL DEFAULT 1, enabled INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL);
         CREATE TABLE sync_runs (id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            plugin_id TEXT NOT NULL, status TEXT NOT NULL, mode TEXT NOT NULL,
            started_at TEXT NOT NULL, finished_at TEXT,
            items_seen INTEGER NOT NULL DEFAULT 0, items_created INTEGER NOT NULL DEFAULT 0,
            items_updated INTEGER NOT NULL DEFAULT 0, items_unchanged INTEGER NOT NULL DEFAULT 0,
            items_deleted INTEGER NOT NULL DEFAULT 0, items_undeleted INTEGER NOT NULL DEFAULT 0,
            revisions INTEGER NOT NULL DEFAULT 0, cursor_before TEXT, cursor_after TEXT, error TEXT);
         CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            external_id TEXT NOT NULL, item_kind TEXT NOT NULL, title TEXT, url TEXT, body TEXT,
            tags_json TEXT NOT NULL DEFAULT '[]', item_created_at TEXT, item_updated_at TEXT,
            content_hash TEXT NOT NULL, raw_json TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 1,
            first_seen_at TEXT NOT NULL, last_seen_at TEXT NOT NULL, last_changed_at TEXT NOT NULL,
            observed_run_id INTEGER NOT NULL REFERENCES sync_runs(id) ON DELETE CASCADE,
            deleted INTEGER NOT NULL DEFAULT 0, deleted_at TEXT, UNIQUE(source_id, external_id));
         CREATE TABLE item_revisions (id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            revision INTEGER NOT NULL, content_hash TEXT NOT NULL, raw_json TEXT NOT NULL,
            title TEXT, captured_at TEXT NOT NULL,
            captured_run_id INTEGER NOT NULL REFERENCES sync_runs(id) ON DELETE CASCADE,
            change_kind TEXT NOT NULL, UNIQUE(item_id, revision));
         CREATE TABLE media (id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            url TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'image', filename TEXT, mime TEXT,
            local_path TEXT, sha256 TEXT, fetched_at TEXT, UNIQUE(item_id, url));
         INSERT INTO schema_migrations VALUES (1, 'x');
         INSERT INTO sources(name,type,plugin_id,created_at) VALUES ('s','raindrop','raindrop','c');
         INSERT INTO sync_runs(source_id,plugin_id,status,mode,started_at)
            VALUES (1,'raindrop','success','full','2020-01-01');
         INSERT INTO items(source_id,external_id,item_kind,title,content_hash,raw_json,
            first_seen_at,last_seen_at,last_changed_at,observed_run_id)
            VALUES (1,'a','bookmark','A','h','{}','t','t','t',1),
                   (1,'b','bookmark','B','h','{}','t','t','t',1);",
    )
    .unwrap();
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dbs"))
        .current_dir(dir)
        .arg("--config")
        .arg(dir.join("dbs.toml"))
        .arg("import-db")
        .args(args)
        .output()
        .unwrap()
}

/// Every file under `dir` with its bytes, to prove nothing changed.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn items_in(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap()
}

#[cfg(unix)]
#[test]
fn imports_into_a_fresh_database_then_rerun_adds_nothing() {
    let dir = temp_dir("fresh");
    config(&dir);
    let old = dir.join("old.db");
    v1_db(&old);
    let before = std::fs::read(&old).unwrap();

    let out = run(&dir, &[old.to_str().unwrap(), "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["items_added"], 2);
    assert_eq!(items_in(&dir.join("data/dbs.sqlite3")), 2);

    let again = run(&dir, &[old.to_str().unwrap(), "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(
        (json["items_added"].clone(), json["items_skipped"].clone()),
        (0.into(), 2.into())
    );
    assert_eq!(std::fs::read(&old).unwrap(), before, "source modified");
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn dry_run_leaves_a_missing_destination_missing() {
    let dir = temp_dir("dry-missing");
    config(&dir);
    let old = dir.join("old.db");
    v1_db(&old);
    let before = tree(&dir);

    let out = run(&dir, &[old.to_str().unwrap(), "--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (json["dry_run"].clone(), json["items_added"].clone()),
        (true.into(), 2.into())
    );
    assert!(
        !dir.join("data").exists(),
        "dry run created the destination"
    );
    assert_eq!(tree(&dir), before);
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn dry_run_leaves_an_older_destination_byte_identical_with_no_backup_or_sidecars() {
    let dir = temp_dir("dry-older");
    config(&dir);
    let old = dir.join("old.db");
    v1_db(&old);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    v1_db(&dir.join("data/dbs.sqlite3"));
    let before = tree(&dir);

    let out = run(&dir, &[old.to_str().unwrap(), "--dry-run"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .starts_with("Would add"));
    assert_eq!(
        tree(&dir),
        before,
        "dry run changed files (db, -wal/-shm or .bak)"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn importing_the_configured_database_itself_is_refused_and_leaves_it_untouched() {
    let dir = temp_dir("self");
    config(&dir);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let live = dir.join("data/dbs.sqlite3");
    v1_db(&live);
    let before = tree(&dir);
    for args in [
        vec![live.to_str().unwrap()],
        vec![live.to_str().unwrap(), "--dry-run"],
    ] {
        let out = run(&dir, &args);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("live database itself"));
    }
    assert_eq!(tree(&dir), before);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn missing_or_corrupt_source_is_a_config_error_and_creates_nothing() {
    let dir = temp_dir("bad");
    config(&dir);
    let corrupt = dir.join("corrupt.db");
    std::fs::write(&corrupt, b"not sqlite at all").unwrap();
    let before = tree(&dir);
    for path in [dir.join("missing.db"), corrupt] {
        let out = run(&dir, &[path.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
    }
    assert!(!dir.join("data").exists());
    assert_eq!(tree(&dir), before);
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn a_hard_link_to_the_configured_database_is_refused_and_leaves_it_untouched() {
    let dir = temp_dir("hardlink");
    config(&dir);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    v1_db(&dir.join("data/dbs.sqlite3"));
    let alias = dir.join("alias.db");
    std::fs::hard_link(dir.join("data/dbs.sqlite3"), &alias).unwrap();
    let before = tree(&dir);
    for extra in [None, Some("--dry-run")] {
        let mut args = vec![alias.to_str().unwrap()];
        args.extend(extra);
        let out = run(&dir, &args);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("live database itself"));
    }
    assert_eq!(tree(&dir), before);
    std::fs::remove_dir_all(&dir).ok();
}

/// Off Unix import-db is refused before any write (file identity cannot be
/// established), including for a not-yet-existing destination. Only compiled on non-Unix
/// targets; CI is Linux-only, so this has not been executed by CI.
#[cfg(not(unix))]
#[test]
fn existing_destination_is_refused_before_writes_off_unix() {
    let dir = temp_dir("non-unix");
    config(&dir);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    v1_db(&dir.join("data/dbs.sqlite3"));
    let old = dir.join("old.db");
    v1_db(&old);
    let before = tree(&dir);
    for extra in [None, Some("--dry-run")] {
        let mut args = vec![old.to_str().unwrap()];
        args.extend(extra);
        let out = run(&dir, &args);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("only supported on Unix"));
    }
    assert_eq!(tree(&dir), before, "bytes, backups or sidecars changed");
    std::fs::remove_dir_all(&dir).ok();

    // A fresh (missing) destination is refused too and stays missing.
    let dir = temp_dir("non-unix-fresh");
    config(&dir);
    let old = dir.join("old.db");
    v1_db(&old);
    let out = run(&dir, &[old.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert!(!dir.join("data").exists());
    std::fs::remove_dir_all(&dir).ok();
}
