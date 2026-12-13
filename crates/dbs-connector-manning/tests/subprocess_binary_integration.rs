//! Real-binary test (ADR-0001): spawns `dbs-connector-manning` against a mock
//! Manning API and checks the books land in storage.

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
        command: PathBuf::from(env!("CARGO_BIN_EXE_dbs-connector-manning")),
        args: Vec::new(),
    }
}

#[test]
fn handshake_declares_cookie_capture_and_its_secret() {
    let mut registry = ConnectorRegistry::new();
    let report = registry.discover(&[candidate()], &HashMap::new(), Duration::from_secs(5));
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let rc = &report.loaded[0];
    assert_eq!(rc.type_, "manning");
    assert_eq!(rc.handshake.secret_keys, ["MANNING_COOKIES_FILE"]);
    let capture = rc.handshake.auth_capture.as_ref().unwrap();
    assert_eq!(capture.kind, "browser_cookies");
}

#[test]
fn a_full_run_against_a_mock_api_commits_books() {
    let mut server = mockito::Server::new();
    let _page = server
        .mock("GET", mockito::Matcher::Any)
        .match_header("cookie", "sess=abc")
        .with_body(
            r#"<table id="productTable"><tbody><tr class="license-row">
               <td class="product-title">One</td>
               <td><form class="download-form" name="downloadForm-one"></form></td>
               </tr></tbody></table>"#,
        )
        .create();
    let jar = std::env::temp_dir().join(format!("dbs-manning-it-{}.txt", std::process::id()));
    std::fs::write(
        &jar,
        "# Netscape HTTP Cookie File\n.manning.com\tTRUE\t/\tTRUE\t0\tsess\tabc\n",
    )
    .unwrap();

    // The spawned binary inherits this process's environment.
    std::env::set_var("DBS_MANNING_TEST_BASE_URL", server.url());
    let mut registry = ConnectorRegistry::new();
    registry.discover(&[candidate()], &HashMap::new(), Duration::from_secs(5));
    let rc = registry.get("manning").unwrap().clone();
    let mut storage = SqliteStorage::open(":memory:").unwrap();
    storage.migrate().unwrap();
    let source = storage
        .upsert_source("mn", "manning", &rc.plugin_id, "{}", 1)
        .unwrap();
    let run_id = storage
        .begin_run(source.id, &rc.plugin_id, "full", None)
        .unwrap();
    let wire_ctx = WireRunContext {
        source_id: source.id,
        source_name: "mn".to_string(),
        cursor: Some(Cursor {
            value: serde_json::json!(null),
        }),
        since: None,
        secrets: HashMap::from([(
            "MANNING_COOKIES_FILE".to_string(),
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
