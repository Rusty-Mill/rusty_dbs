use super::*;
use dbs_core::Secrets;
use std::collections::HashMap;
use std::path::PathBuf;

fn no_sleep_client() -> ManagedHttpClient {
    ManagedHttpClient::with_sleep(reqwest::blocking::Client::new(), |_| {})
}

fn jar_file(tag: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("dbs-humble-{}-{tag}.txt", std::process::id()));
    std::fs::write(&path, contents).unwrap();
    path
}

const GOOD_JAR: &str = "# Netscape HTTP Cookie File\n\
    #HttpOnly_.humblebundle.com\tTRUE\t/\tTRUE\t0\tory_session_stoiccohens510ht9xek\ttok-1\n\
    .humblebundle.com\tTRUE\t/\tFALSE\t0\tcsrf\tc2\n";

fn ctx(jar: Option<&PathBuf>) -> RunContext {
    let mut store = HashMap::new();
    if let Some(p) = jar {
        store.insert(SECRET_KEY.to_string(), p.to_string_lossy().to_string());
    }
    RunContext {
        source_id: 1,
        source_name: "humble".to_string(),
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
        http: Some(RefCell::new(no_sleep_client())),
    }
}

type Books<'a> = &'a [(&'a str, &'a str, &'a [&'a str])];

/// A page as Humble serves it: the payload inside a JSON string chunk.
fn page(logged_in: bool, key: &str, value: &Value) -> String {
    let payload = format!(
        "1:{{\"logged_in\":{logged_in},{}:{value}}}",
        Value::from(key)
    );
    format!(
        "<html><script>self.__next_f.push([1,{}])</script></html>",
        Value::from(payload)
    )
}

fn purchase_page(bundle: &str, books: Books) -> String {
    let entitlements: Vec<Value> = books
        .iter()
        .map(|(title, key, formats)| {
            let files: Vec<Value> = formats.iter().map(|f| json!({"name": f})).collect();
            json!({"title": title, "downloads":
                [{"key": key, "platform": "ebook", "downloadStruct": files}]})
        })
        .collect();
    page(
        true,
        "userLibraryItem",
        &json!({"title": bundle, "entitlements": {"keys": [], "downloads": entitlements}}),
    )
}

fn run(server: &mockito::ServerGuard, ctx: &RunContext) -> Vec<Result<FetchEvent, ConnectorError>> {
    let mut c = HumbleConnector::new().with_base_url(server.url());
    c.fetch(ctx).collect()
}

fn items(events: &[Result<FetchEvent, ConnectorError>]) -> Vec<&BackupItem> {
    events
        .iter()
        .filter_map(|e| match e {
            Ok(FetchEvent::Item(i)) => Some(i),
            _ => None,
        })
        .collect()
}

fn has_marker(events: &[Result<FetchEvent, ConnectorError>]) -> bool {
    events
        .iter()
        .any(|e| matches!(e, Ok(FetchEvent::ReconcileMarker(_))))
}

fn mock_list(server: &mut mockito::ServerGuard, ids: &[&str]) -> mockito::Mock {
    let items: Vec<Value> = ids.iter().map(|id| json!({"id": id})).collect();
    server
        .mock("GET", "/home/library")
        .match_header("cookie", "ory_session_stoiccohens510ht9xek=tok-1; csrf=c2")
        .with_body(page(true, "bundleItems", &Value::Array(items)))
        .create()
}

fn mock_order(server: &mut mockito::ServerGuard, id: &str, body: &str) -> mockito::Mock {
    server
        .mock("GET", format!("/home/library/{id}").as_str())
        .with_body(body)
        .create()
}

#[test]
fn merges_a_book_owned_through_two_orders_into_one_item() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1", "k2"]);
    let _a = mock_order(
        &mut server,
        "k1",
        &purchase_page(
            "Rust Bundle",
            &[
                (
                    "Programming Rust",
                    "programming_rust",
                    &["epub", "PDF (HD)"],
                ),
                ("Only Rust", "only_rust", &["mobi"]),
            ],
        ),
    );
    let _b = mock_order(
        &mut server,
        "k2",
        &purchase_page(
            "Reissue",
            &[("Programming Rust", "programming_rust", &["pdf"])],
        ),
    );
    let jar = jar_file("merge", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    let items = items(&events);
    assert_eq!(items.len(), 2);
    let pr = items
        .iter()
        .find(|i| i.external_id() == "programming_rust")
        .unwrap();
    assert_eq!(pr.raw["formats"], json!(["epub", "pdf"]));
    assert_eq!(pr.raw["orders"].as_array().unwrap().len(), 2);
    assert_eq!(pr.item_kind, "book");
    assert!(has_marker(&events));
}

#[test]
fn skips_keys_and_products_with_no_ebook_download() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1"]);
    let body = page(
        true,
        "userLibraryItem",
        &json!({"title": "B", "entitlements": {"keys": [], "downloads": [
            {"title": "Voucher", "downloads": "$undefined"},
            {"title": "Game", "downloads": [{"key": "game_windows", "platform": "windows",
                "downloadStruct": [{"name": "exe"}]}]}]}}),
    );
    let _o = mock_order(&mut server, "k1", &body);
    let jar = jar_file("skip", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert!(items(&events).is_empty());
    assert!(has_marker(&events));
}

#[test]
fn a_purchase_with_only_keys_is_one_bundle_item_without_the_key() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1"]);
    let body = page(
        true,
        "userLibraryItem",
        &json!({"title": "AI Bundle", "entitlements": {"downloads": [], "keys": [
            {"title": "AI Bundle - $25 Tier",
             "redemptionData": {"keyFormatted": "SECRET-KEY"}}]}}),
    );
    let _o = mock_order(&mut server, "k1", &body);
    let jar = jar_file("keys", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    let items = items(&events);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].external_id(), "bundle:k1");
    assert_eq!(items[0].item_kind, "key_bundle");
    assert_eq!(items[0].raw["tiers"], json!(["AI Bundle - $25 Tier"]));
    assert!(!items[0].raw.to_string().contains("SECRET-KEY"));
    assert!(has_marker(&events));
}

#[test]
fn one_book_with_a_key_per_format_is_one_item() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1"]);
    let body = page(
        true,
        "userLibraryItem",
        &json!({"title": "B", "entitlements": {"keys": [], "downloads": [{"title": "$$Money", "downloads": [
            {"key": "money_pdf", "platform": "ebook", "downloadStruct": [{"name": "PDF"}]},
            {"key": "money_epub", "platform": "ebook", "downloadStruct": [{"name": "EPUB"}]}]}]}}),
    );
    let _o = mock_order(&mut server, "k1", &body);
    let jar = jar_file("formats", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    let items = items(&events);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].external_id(), "money");
    assert_eq!(items[0].title.as_deref(), Some("$Money"));
    assert_eq!(items[0].raw["formats"], json!(["epub", "pdf"]));
}

#[test]
fn a_failed_order_keeps_the_rest_but_withholds_the_marker() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["ok", "bad"]);
    let _a = mock_order(
        &mut server,
        "ok",
        &purchase_page("B", &[("One", "one", &["epub"])]),
    );
    let _b = mock_order(
        &mut server,
        "bad",
        &page(true, "userLibraryItem", &json!({"success": false})),
    );
    let jar = jar_file("partial", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert_eq!(items(&events).len(), 1);
    assert!(!has_marker(&events));
}

#[test]
fn an_empty_order_list_withholds_the_marker() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &[]);
    let jar = jar_file("empty", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert!(items(&events).is_empty());
    assert!(!has_marker(&events));
}

#[test]
fn a_signed_out_page_or_401_is_an_auth_error() {
    let mut server = mockito::Server::new();
    let _l = server
        .mock("GET", "/home/library")
        .with_body(page(false, "bundleItems", &json!([])))
        .create();
    let jar = jar_file("guest", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert!(matches!(events.as_slice(), [Err(ConnectorError::Auth(_))]));

    let mut server = mockito::Server::new();
    let _l = server
        .mock("GET", "/home/library")
        .with_status(401)
        .create();
    let events = run(&server, &ctx(Some(&jar)));
    assert!(matches!(events.as_slice(), [Err(ConnectorError::Auth(_))]));
}

#[test]
fn a_signed_in_page_without_the_list_reports_a_changed_site() {
    let mut server = mockito::Server::new();
    let _l = server
        .mock("GET", "/home/library")
        .with_body(page(true, "other", &json!([])))
        .create();
    let jar = jar_file("changed", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert!(matches!(
        events.as_slice(),
        [Err(ConnectorError::Transient(_))]
    ));
}

#[test]
fn missing_secret_missing_file_and_no_session_cookie_are_auth_errors() {
    let server = mockito::Server::new();
    let events = run(&server, &ctx(None));
    assert!(matches!(events.as_slice(), [Err(ConnectorError::Auth(_))]));

    let gone = std::env::temp_dir().join("dbs-humble-does-not-exist.txt");
    let events = run(&server, &ctx(Some(&gone)));
    assert!(matches!(events.as_slice(), [Err(ConnectorError::Auth(_))]));

    let other = jar_file("other", ".example.com\tTRUE\t/\tFALSE\t0\tsid\tv\n");
    let events = run(&server, &ctx(Some(&other)));
    assert!(matches!(events.as_slice(), [Err(ConnectorError::Auth(_))]));
}

#[test]
fn fetch_without_managed_http_is_a_config_error() {
    let server = mockito::Server::new();
    let jar = jar_file("nohttp", GOOD_JAR);
    let mut c = ctx(Some(&jar));
    c.http = None;
    let events = run(&server, &c);
    assert!(matches!(
        events.as_slice(),
        [Err(ConnectorError::Config(_))]
    ));
}

#[test]
fn declares_cookie_capture_for_its_own_secret() {
    let c = HumbleConnector::new();
    let cap = c.auth_capture().unwrap();
    assert_eq!(cap.kind, "browser_cookies");
    assert_eq!(cap.secret_key, SECRET_KEY);
    assert_eq!(cap.login_cookie, SESSION_COOKIE);
    assert_eq!(c.secret_keys(), [SECRET_KEY.to_string()]);
}

#[test]
fn format_names_are_normalised() {
    assert_eq!(normalize_format("PDF (HD)"), "pdf");
    assert_eq!(normalize_format(" EPUB "), "epub");
}

#[test]
fn enrich_fills_authors_and_remembers_lookups_in_a_checkpoint() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1"]);
    let _o = mock_order(
        &mut server,
        "k1",
        &purchase_page("B", &[("Programming Rust", "programming_rust", &["epub"])]),
    );
    let _s = server
        .mock("GET", mockito::Matcher::Regex("^/search.json".into()))
        .with_body(
            json!({"docs": [{"title": "Programming Rust", "author_name": ["Jim Blandy"]}]})
                .to_string(),
        )
        .create();
    let jar = jar_file("enrich", GOOD_JAR);
    let mut c = HumbleConnector::new().with_base_url(server.url());
    c.enrich.enabled = true;
    c.enrich.search_base = server.url();
    c.enrich.delay = std::time::Duration::ZERO;
    let events: Vec<_> = c.fetch(&ctx(Some(&jar))).collect();
    let items = items(&events);
    assert_eq!(items[0].raw["authors"], json!(["Jim Blandy"]));
    let cp = events
        .iter()
        .find_map(|e| match e {
            Ok(FetchEvent::Checkpoint(cp)) => Some(cp),
            _ => None,
        })
        .expect("a checkpoint carrying the lookup memory");
    assert!(cp.cursor.value["book_enrich"]["programming_rust"].is_object());
    assert!(has_marker(&events));
}

#[test]
fn without_enrich_there_is_no_checkpoint_and_no_outside_request() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1"]);
    let _o = mock_order(
        &mut server,
        "k1",
        &purchase_page("B", &[("One", "one", &["epub"])]),
    );
    let jar = jar_file("noenrich", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert!(!events
        .iter()
        .any(|e| matches!(e, Ok(FetchEvent::Checkpoint(_)))));
}

#[test]
fn a_book_with_a_blank_identity_is_skipped_and_withholds_the_marker() {
    let mut server = mockito::Server::new();
    let _l = mock_list(&mut server, &["k1"]);
    let _o = mock_order(
        &mut server,
        "k1",
        &purchase_page(
            "B",
            &[("Good", "good", &["epub"]), ("Blank", "  ", &["epub"])],
        ),
    );
    let jar = jar_file("blank", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert_eq!(items(&events).len(), 1);
    assert!(!has_marker(&events));
}

#[test]
fn redirected_purchase_does_not_allow_reconciliation() {
    let mut server = mockito::Server::new();
    let _list = mock_list(&mut server, &["k1", "k2"]);
    let good = server
        .mock("GET", "/home/library/k1")
        .with_body(purchase_page("Valid", &[("One", "one", &["pdf"])]))
        .expect(2)
        .create();
    let redirect = server
        .mock("GET", "/home/library/k2")
        .with_status(302)
        .with_header("location", "/home/library/k1")
        .create();
    let jar = jar_file("redirected-purchase", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    redirect.assert();
    good.assert();
    assert_eq!(items(&events).len(), 1);
    assert!(!has_marker(&events));
}

/// A purchase page as Humble serves it: the item has its own `id`, and the
/// URL's id arrives beside it as `productEntitlementId`.
fn entitlement_page(entitlement_id: &str) -> String {
    let item = json!({"id": "item-own-id", "title": "B",
        "entitlements": {"keys": [{"title": "Tier"}], "downloads": []}});
    page(true, "userLibraryItem", &item)
        + &page(true, "productEntitlementId", &json!(entitlement_id))
}

#[test]
fn the_items_own_id_need_not_be_the_purchase_id() {
    let mut server = mockito::Server::new();
    let _list = mock_list(&mut server, &["k1"]);
    let _order = mock_order(&mut server, "k1", &entitlement_page("k1"));
    let jar = jar_file("own-id", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert_eq!(items(&events).len(), 1);
    assert!(has_marker(&events));
}

#[test]
fn mismatched_purchase_id_does_not_allow_reconciliation() {
    let mut server = mockito::Server::new();
    let _list = mock_list(&mut server, &["k1"]);
    let _order = mock_order(&mut server, "k1", &entitlement_page("k2"));
    let jar = jar_file("mismatched-purchase", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    // Every purchase failed, so the run fails rather than succeeding empty.
    assert!(matches!(
        events.as_slice(),
        [Err(ConnectorError::Transient(_))]
    ));
}

#[test]
fn missing_keys_does_not_allow_reconciliation() {
    let mut server = mockito::Server::new();
    let _list = mock_list(&mut server, &["k1", "k2"]);
    let _valid = mock_order(
        &mut server,
        "k1",
        &purchase_page("Valid", &[("One", "one", &["pdf"])]),
    );
    let incomplete = page(
        true,
        "userLibraryItem",
        &json!({"id": "k2", "entitlements": {"downloads": []}}),
    );
    let _order = mock_order(&mut server, "k2", &incomplete);
    let jar = jar_file("missing-purchase-keys", GOOD_JAR);
    let events = run(&server, &ctx(Some(&jar)));
    assert_eq!(items(&events).len(), 1);
    assert!(!has_marker(&events));
}
