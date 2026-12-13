use super::*;
use dbs_core::Secrets;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

const GOOD_JAR: &str = "# Netscape HTTP Cookie File\n\
    #HttpOnly_.packtpub.com\tTRUE\t/\tTRUE\t0\tpackt_session\tsess\n\
    .packtpub.com\tTRUE\t/\tFALSE\t0\tXSRF-TOKEN\txs\n";

fn jar_file(tag: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("dbs-packt-{}-{tag}.txt", std::process::id()));
    std::fs::write(&path, contents).unwrap();
    path
}

fn ctx(jar: Option<&PathBuf>) -> RunContext {
    let mut store = HashMap::new();
    if let Some(p) = jar {
        store.insert(SECRET_KEY.to_string(), p.to_string_lossy().to_string());
    }
    RunContext {
        source_id: 1,
        source_name: "packt".to_string(),
        cursor: None,
        since: None,
        secrets: Secrets::new(store, vec![SECRET_KEY.to_string()]),
        run_id: 1,
        mode: "full".to_string(),
        full_refresh: true,
        limit: None,
        store_media: false,
        max_media_bytes: 0,
        download_dir: None,
        items_failed: 0,
        cancel: None,
        http: Some(RefCell::new(ManagedHttpClient::with_sleep(
            reqwest::blocking::Client::new(),
            |_| {},
        ))),
    }
}

fn run(server: &mockito::ServerGuard, ctx: &RunContext) -> Vec<Result<FetchEvent, ConnectorError>> {
    let mut c = PacktConnector::new()
        .with_base_url(server.url())
        .with_page_delay(Duration::ZERO);
    c.fetch(ctx).collect()
}

fn items(ev: &[Result<FetchEvent, ConnectorError>]) -> Vec<&BackupItem> {
    ev.iter()
        .filter_map(|e| match e {
            Ok(FetchEvent::Item(i)) => Some(i),
            _ => None,
        })
        .collect()
}

fn has_marker(ev: &[Result<FetchEvent, ConnectorError>]) -> bool {
    ev.iter()
        .any(|e| matches!(e, Ok(FetchEvent::ReconcileMarker(_))))
}

fn entry(id: &str, name: &str) -> Value {
    json!({"id": 4242, "productId": id, "productName": name,
           "simplifiedProduct": {"isbn13": id, "smallImage": "s.jpg", "coverImage": "c.jpg"}})
}

fn page_mock(
    server: &mut mockito::ServerGuard,
    offset: usize,
    entries: Vec<Value>,
    count: Option<usize>,
) -> mockito::Mock {
    server
        .mock(
            "GET",
            format!(
                "/api/entitlements/users/me/owned?sort=createdAt:desc&search=&offset={offset}&limit=100"
            )
            .as_str(),
        )
        .match_header("cookie", "packt_session=sess; XSRF-TOKEN=xs")
        .match_header("x-xsrf-token", "xs")
        .with_body(json!({"count": count, "data": entries}).to_string())
        .create()
}

#[test]
fn emits_one_book_per_entry_with_cover_preference_and_marker() {
    let mut server = mockito::Server::new();
    let _p = page_mock(
        &mut server,
        0,
        vec![entry("9781", "Rust"), entry("9782", "Go")],
        Some(2),
    );
    let jar = jar_file("ok", GOOD_JAR);
    let ev = run(&server, &ctx(Some(&jar)));
    let items = items(&ev);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].external_id(), "9781");
    assert_eq!(items[0].raw["isbn"], "9781");
    assert_eq!(items[0].raw["cover_url"], "c.jpg");
    assert!(has_marker(&ev));
}

#[test]
fn follows_pages_until_a_short_page() {
    let mut server = mockito::Server::new();
    let full: Vec<Value> = (0..100).map(|i| entry(&format!("id{i:03}"), "T")).collect();
    let _a = page_mock(&mut server, 0, full, None);
    let _b = page_mock(&mut server, 100, vec![entry("last", "Last")], None);
    let jar = jar_file("pages", GOOD_JAR);
    let ev = run(&server, &ctx(Some(&jar)));
    assert_eq!(items(&ev).len(), 101);
}

#[test]
fn falls_back_to_isbn_then_title_identity() {
    let e1 =
        serde_json::from_value(json!({"productName": "A", "simplifiedProduct": {"isbn13": "978"}}))
            .unwrap();
    let e2 = serde_json::from_value(json!({"productName": "  Some  Title "})).unwrap();
    assert_eq!(to_item(e1).unwrap().0, "isbn:978");
    assert_eq!(to_item(e2).unwrap().0, "title:some title");
}

#[test]
fn empty_account_withholds_the_marker() {
    let mut server = mockito::Server::new();
    let _p = page_mock(&mut server, 0, vec![], Some(0));
    let jar = jar_file("empty", GOOD_JAR);
    let ev = run(&server, &ctx(Some(&jar)));
    assert!(items(&ev).is_empty() && !has_marker(&ev));
}

#[test]
fn rejected_session_and_garbage_pages_are_errors_with_nothing_emitted() {
    let jar = jar_file("err", GOOD_JAR);
    let mut server = mockito::Server::new();
    let _p = server
        .mock("GET", mockito::Matcher::Any)
        .with_status(403)
        .create();
    let ev = run(&server, &ctx(Some(&jar)));
    assert!(matches!(ev.as_slice(), [Err(ConnectorError::Auth(_))]));

    let mut server = mockito::Server::new();
    let _p = server
        .mock("GET", mockito::Matcher::Any)
        .with_body("<html>Just a moment")
        .create();
    let ev = run(&server, &ctx(Some(&jar)));
    assert!(matches!(ev.as_slice(), [Err(ConnectorError::Transient(_))]));
}

#[test]
fn missing_secret_file_or_xsrf_cookie_are_auth_errors() {
    let server = mockito::Server::new();
    let ev = run(&server, &ctx(None));
    assert!(matches!(ev.as_slice(), [Err(ConnectorError::Auth(_))]));

    let gone = std::env::temp_dir().join("dbs-packt-nope.txt");
    assert!(matches!(
        run(&server, &ctx(Some(&gone))).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));

    let no_xsrf = jar_file(
        "noxsrf",
        ".packtpub.com\tTRUE\t/\tFALSE\t0\tpackt_session\ts\n",
    );
    assert!(matches!(
        run(&server, &ctx(Some(&no_xsrf))).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));
}

#[test]
fn fetch_without_managed_http_is_a_config_error() {
    let server = mockito::Server::new();
    let jar = jar_file("nohttp", GOOD_JAR);
    let mut c = ctx(Some(&jar));
    c.http = None;
    assert!(matches!(
        run(&server, &c).as_slice(),
        [Err(ConnectorError::Config(_))]
    ));
}

#[test]
fn declares_cookie_capture_for_its_own_secret() {
    let c = PacktConnector::new();
    let cap = c.auth_capture().unwrap();
    assert_eq!(
        (cap.kind.as_str(), cap.secret_key.as_str()),
        ("browser_cookies", SECRET_KEY)
    );
}

#[test]
fn distinct_entries_sharing_a_fallback_identity_fail_closed() {
    let mut server = mockito::Server::new();
    let same = |cover: &str| json!({"productName": "Same Title", "simplifiedProduct": {"coverImage": cover}});
    let _p = page_mock(&mut server, 0, vec![same("a.jpg"), same("b.jpg")], Some(2));
    let jar = jar_file("collide", GOOD_JAR);
    let ev = run(&server, &ctx(Some(&jar)));
    assert!(matches!(ev.as_slice(), [Err(ConnectorError::Contract(_))]));
}

#[test]
fn the_same_entry_repeated_is_not_a_collision() {
    let mut server = mockito::Server::new();
    let _p = page_mock(
        &mut server,
        0,
        vec![entry("9781", "Rust"), entry("9781", "Rust")],
        Some(2),
    );
    let jar = jar_file("repeat", GOOD_JAR);
    assert_eq!(items(&run(&server, &ctx(Some(&jar)))).len(), 1);
}

#[test]
fn host_only_and_other_path_cookies_are_not_sent() {
    let mut server = mockito::Server::new();
    let _p = page_mock(&mut server, 0, vec![entry("9781", "Rust")], Some(1));
    let jar = jar_file(
        "scope",
        &format!(
            "{GOOD_JAR}packtpub.com\tFALSE\t/\tTRUE\t0\tpackt_session\troot\n\
             .packtpub.com\tTRUE\t/login\tTRUE\t0\tXSRF-TOKEN\tlogin-only\n"
        ),
    );
    // The page mock only matches `packt_session=sess; XSRF-TOKEN=xs`.
    assert_eq!(items(&run(&server, &ctx(Some(&jar)))).len(), 1);
}
