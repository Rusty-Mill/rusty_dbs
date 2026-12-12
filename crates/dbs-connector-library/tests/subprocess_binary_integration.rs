//! Real-binary test (ADR-0001): spawns `dbs-connector-library` against a
//! synthetic Library SQLite file and checks the items land in storage.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use dbs_core::{
    run_connector_subprocess, ConnectorCandidate, ConnectorRegistry, Cursor, SqliteStorage,
    Storage, WireRunContext,
};

fn candidate() -> ConnectorCandidate {
    ConnectorCandidate {
        dist_name: "rusty_dbs".to_string(),
        is_builtin: true,
        command: PathBuf::from(env!("CARGO_BIN_EXE_dbs-connector-library")),
        args: Vec::new(),
    }
}

#[test]
fn handshake_is_valid_and_matches_the_connector() {
    let mut registry = ConnectorRegistry::new();
    let report = registry.discover(&[candidate()], &HashMap::new(), Duration::from_secs(5));
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let rc = &report.loaded[0];
    assert_eq!(rc.type_, "library");
    assert!(rc.handshake.item_kinds.contains(&"book".to_string()));
    assert!(rc.handshake.capabilities.supports_full_enumeration);
}

#[test]
fn a_full_run_over_synthetic_sqlite_data_commits_books() {
    let db = std::env::temp_dir().join(format!("dbs-library-it-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE books (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, \
         normalized_title TEXT NOT NULL, authors TEXT, isbn TEXT, source TEXT NOT NULL, \
         source_id TEXT, formats TEXT, acquired_at TEXT, raw_json TEXT, cover_url TEXT, \
         created_at TEXT NOT NULL); \
         INSERT INTO books (title, normalized_title, source, source_id, created_at) VALUES \
         ('One', 'one', 'packt', 'p1', 'now'), ('Two', 'two', 'manning', 'm1', 'now');",
    )
    .unwrap();
    drop(conn);

    let mut registry = ConnectorRegistry::new();
    registry.discover(&[candidate()], &HashMap::new(), Duration::from_secs(5));
    let rc = registry.get("library").unwrap().clone();
    let mut storage = SqliteStorage::open(":memory:").unwrap();
    storage.migrate().unwrap();
    let source = storage
        .upsert_source("lib", "library", &rc.plugin_id, "{}", 1)
        .unwrap();
    let run_id = storage
        .begin_run(source.id, &rc.plugin_id, "full", None)
        .unwrap();
    let wire_ctx = WireRunContext {
        source_id: source.id,
        source_name: "lib".to_string(),
        cursor: Some(Cursor {
            value: serde_json::json!(null),
        }),
        since: None,
        secrets: HashMap::new(),
        run_id,
        mode: "full".to_string(),
        full_refresh: true,
        limit: None,
        store_media: false,
        max_media_bytes: 0,
        download_dir: None,
        config: HashMap::from([(
            "db_path".to_string(),
            serde_json::json!(db.to_str().unwrap()),
        )]),
        http_timeout: 30.0,
        http_rate_limit_per_min: 0,
    };
    let outcome = run_connector_subprocess(&mut storage, &rc, wire_ctx, 0.5, 500, None).unwrap();
    let _ = std::fs::remove_file(&db);

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.items_seen, 2);
    let live = storage.live_external_ids(source.id, None).unwrap();
    assert!(live.contains("packt:p1") && live.contains("manning:m1"));
}
