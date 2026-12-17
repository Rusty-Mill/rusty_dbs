//! Real-binary test (ADR-0001): spawns `dbs-connector-humble` against a mock
//! Humble API and checks the books land in storage.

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
        command: PathBuf::from(env!("CARGO_BIN_EXE_dbs-connector-humble")),
        args: Vec::new(),
    }
}

#[test]
fn handshake_declares_cookie_capture_and_its_secret() {
    let mut registry = ConnectorRegistry::new();
    let report = registry.discover(&[candidate()], &HashMap::new(), Duration::from_secs(5));
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let rc = &report.loaded[0];
    assert_eq!(rc.type_, "humble");
    assert_eq!(rc.handshake.secret_keys, ["HUMBLE_COOKIES_FILE"]);
    let capture = rc.handshake.auth_capture.as_ref().unwrap();
    assert_eq!(capture.kind, "browser_cookies");
}

#[test]
fn a_full_run_against_a_mock_api_commits_books() {
    let mut server = mockito::Server::new();
    let chunk = |value: &str| {
        let payload = serde_json::json!(format!(r#"{{"logged_in":true,{value}}}"#));
        format!("<script>self.__next_f.push([1,{payload}])</script>")
    };
    let _list = server
        .mock("GET", "/home/library")
        .match_header("cookie", "ory_session_stoiccohens510ht9xek=tok")
        .with_body(chunk(r#""bundleItems":[{"id":"k1"}]"#))
        .create();
    let _order = server
        .mock("GET", "/home/library/k1")
        .with_body(chunk(
            r#""userLibraryItem":{"title":"B","entitlements":{"keys":[],"downloads":[{"title":"One",
              "downloads":[{"key":"one_ebook","platform":"ebook",
              "downloadStruct":[{"name":"epub"}]}]}]}}"#,
        ))
        .create();
    let jar = std::env::temp_dir().join(format!("dbs-humble-it-{}.txt", std::process::id()));
    std::fs::write(
        &jar,
        "# Netscape HTTP Cookie File\n.humblebundle.com\tTRUE\t/\tTRUE\t0\tory_session_stoiccohens510ht9xek\ttok\n",
    )
    .unwrap();

    // The spawned binary inherits this process's environment.
    std::env::set_var("DBS_HUMBLE_TEST_BASE_URL", server.url());
    let mut registry = ConnectorRegistry::new();
    registry.discover(&[candidate()], &HashMap::new(), Duration::from_secs(5));
    let rc = registry.get("humble").unwrap().clone();
    let mut storage = SqliteStorage::open(":memory:").unwrap();
    storage.migrate().unwrap();
    let source = storage
        .upsert_source("hb", "humble", &rc.plugin_id, "{}", 1)
        .unwrap();
    let run_id = storage
        .begin_run(source.id, &rc.plugin_id, "full", None)
        .unwrap();
    let wire_ctx = WireRunContext {
        source_id: source.id,
        source_name: "hb".to_string(),
        cursor: Some(Cursor {
            value: serde_json::json!(null),
        }),
        since: None,
        secrets: HashMap::from([(
            "HUMBLE_COOKIES_FILE".to_string(),
            jar.to_string_lossy().to_string(),
        )]),
        run_id,
        mode: "full".to_string(),
        full_refresh: true,
        limit: None,
        store_media: false,
        max_media_bytes: 0,
        download_dir: None,
        config: HashMap::new(),
        http_timeout: 30.0,
        http_rate_limit_per_min: 0,
    };
    let outcome = run_connector_subprocess(&mut storage, &rc, wire_ctx, 0.5, 500, None).unwrap();
    let _ = std::fs::remove_file(&jar);

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.items_seen, 1);
    assert!(storage
        .live_external_ids(source.id, None)
        .unwrap()
        .contains("one"));
}
