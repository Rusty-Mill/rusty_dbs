//! Real-binary test (ADR-0001): spawns `dbs-connector-manning` against a mock
//! Manning API and checks the books land in storage.

use std::collections::{HashMap, HashSet};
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
fn only_complete_full_runs_can_sweep_a_stored_slug() {
    let mut server = mockito::Server::new();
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
        run_id: 0,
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
    let _dashboard = server
        .mock("GET", "/dashboard/index")
        .match_header("cookie", "sess=abc")
        .with_status(303)
        .with_header("set-cookie", "sess=fresh; Path=/; HttpOnly")
        .with_header("location", "/dashboard/renewed")
        .create();
    let _renewed = server
        .mock("GET", "/dashboard/renewed")
        .match_header("cookie", "sess=fresh")
        .create();
    let mut run = |html: &str, seen, expected: &[&str]| {
        let page = server
            .mock(
                "GET",
                "/dashboard/getLicensesAjax?order=lastUpdated&sort=desc&filter=book",
            )
            .match_header("cookie", "sess=fresh")
            .with_body(html)
            .create();
        let mut ctx = wire_ctx.clone();
        ctx.run_id = storage
            .begin_run(source.id, &rc.plugin_id, "full", None)
            .unwrap();
        let outcome = run_connector_subprocess(&mut storage, &rc, ctx, 1.0, 500, None).unwrap();
        page.assert();
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.items_seen, seen);
        assert_eq!(
            storage.live_external_ids(source.id, None).unwrap(),
            expected
                .iter()
                .map(|id| id.to_string())
                .collect::<HashSet<_>>()
        );
    };

    let old = r#"<tr class="license-row"><td class="product-title"><a href="/books/old">Old</a></td></tr>"#;
    let new = r#"<tr class="license-row"><td class="product-title"><a href="/books/new">New</a>
        <a href="/books/new/?view=cover#image"></a></td></tr>"#;
    for broken in [
        r#"<tr class="license-row"><td class="product-title">Old</td></tr>"#,
        r#"<tr class="license-row"><td class="product-title"><a href="/books/#old">Old</a></td></tr>"#,
        r#"<tr class="license-row"><td class="product-title"><a href="/books/../old">Old</a></td></tr>"#,
        r#"<tr class="license-row"><td class="product-title"><a href="/books/#old">Old</a><a href="/books/alternate"></a></td></tr>"#,
    ] {
        run(old, 1, &["old"]);
        run(&format!("{new}{broken}"), 2, &["old", "new", "title:old"]);
    }
    run(old, 1, &["old"]);
    let conflicting = r#"<tr class="license-row"><td class="product-title"><a href="/books/first">Old</a>
        <a href="/books/alternate"></a></td></tr>"#;
    run(&format!("{new}{conflicting}"), 2, &["old", "new", "first"]);
    run(old, 1, &["old"]);
    let changed = old.replace("license-row", "changed-row");
    run(&format!("{new}{changed}"), 1, &["old", "new"]);
    run(old, 1, &["old"]);
    run(
        &format!(r#"{new}<div class="product-title">Old</div>"#),
        1,
        &["old", "new"],
    );
    run(new, 1, &["new"]);
    std::fs::remove_file(jar).unwrap();
}
