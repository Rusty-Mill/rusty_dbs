use super::*;
use dbs_core::Secrets;
use std::collections::HashMap;
use std::path::PathBuf;

const JAR: &str = "# Netscape HTTP Cookie File\n\
    #HttpOnly_.manning.com\tTRUE\t/\tTRUE\t0\tsess\tabc\n\
    .login.manning.com\tTRUE\t/\tTRUE\t0\tother\tzzz\n";

const VALID_LICENSES: &str = r#"
  <tr class="license-row" is-meap="false"><td><a href="/books/rust-in-action"><img></a>
    <div class="product-title">Rust in Action</div>
    <div class="product-authorship">Tim McNamara Foreword by Someone</div></td></tr>
  <tr class="license-row" is-meap="true"><td><a href="/books/zero-to-production?a=b"></a>
    <div class="product-title"> Zero To Production </div></td></tr>"#;
const FALLBACK: &str =
    r#"<tr class="license-row"><td><div class="product-title">No  Link</div></td></tr>"#;

fn jar_file(tag: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("dbs-manning-{}-{tag}.txt", std::process::id()));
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
        source_name: "manning".to_string(),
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
    let mut c = ManningConnector::new().with_base_url(server.url());
    c.fetch(ctx).collect()
}

fn mock_list(server: &mut mockito::ServerGuard, body: &str) -> mockito::Mock {
    server
        .mock("GET", LICENSES_PATH)
        .match_header("cookie", "sess=abc")
        .with_body(body)
        .create()
}

#[test]
fn parses_books_meaps_and_slug_fallback() {
    let mut server = mockito::Server::new();
    let _d = mock_list(&mut server, &format!("{VALID_LICENSES}{FALLBACK}"));
    let jar = jar_file("ok", JAR);
    let ev = run(&server, &ctx(Some(&jar)));
    let items: Vec<&BackupItem> = ev
        .iter()
        .filter_map(|e| match e {
            Ok(FetchEvent::Item(i)) => Some(i),
            _ => None,
        })
        .collect();
    let ids: Vec<&str> = items.iter().map(|i| i.external_id()).collect();
    assert_eq!(
        ids,
        ["rust-in-action", "title:no link", "zero-to-production"]
    );
    let meap = items
        .iter()
        .find(|i| i.external_id() == "zero-to-production")
        .unwrap();
    assert_eq!(meap.title.as_deref(), Some("Zero To Production"));
    assert_eq!(meap.tags, ["manning", "meap"]);
    assert_eq!(meap.raw["is_meap"], true);
    let rust = items
        .iter()
        .find(|i| i.external_id() == "rust-in-action")
        .unwrap();
    assert_eq!(rust.raw["authors"], json!(["Tim McNamara"]));
    assert_eq!(ev.len(), items.len());
}

#[test]
fn an_empty_list_yields_no_items_and_no_marker() {
    assert!(run_html("empty", "\n  \n").is_empty());
}

#[test]
fn a_fragment_without_rows_is_an_error_not_an_empty_library() {
    assert!(matches!(
        run_html("changed", "<div>new layout</div>").as_slice(),
        [Err(ConnectorError::Transient(_))]
    ));
}

#[test]
fn a_redirect_to_login_or_a_403_is_an_auth_error() {
    let jar = jar_file("loggedout", JAR);
    let mut server = mockito::Server::new();
    let _d = server
        .mock("GET", LICENSES_PATH)
        .with_status(303)
        .with_header("location", "/login")
        .create();
    let _login = server
        .mock("GET", "/login")
        .with_body("Please log in")
        .create();
    assert!(matches!(
        run(&server, &ctx(Some(&jar))).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));

    let mut server = mockito::Server::new();
    let _d = server
        .mock("GET", mockito::Matcher::Any)
        .with_status(403)
        .create();
    assert!(matches!(
        run(&server, &ctx(Some(&jar))).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));
}

#[test]
fn author_lines_split_into_names() {
    assert_eq!(
        authors("A One, B Two Jr., Ph.D., and C Three Foreword by D"),
        ["A One", "B Two Jr., Ph.D.", "C Three"]
    );
    assert_eq!(authors("With chapters selected by E and F"), ["E", "F"]);
}

#[test]
fn missing_secret_file_or_cookies_are_auth_errors() {
    let server = mockito::Server::new();
    assert!(matches!(
        run(&server, &ctx(None)).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));
    let gone = std::env::temp_dir().join("dbs-manning-nope.txt");
    assert!(matches!(
        run(&server, &ctx(Some(&gone))).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));
    let other = jar_file("other", ".example.com\tTRUE\t/\tFALSE\t0\tsid\tv\n");
    assert!(matches!(
        run(&server, &ctx(Some(&other))).as_slice(),
        [Err(ConnectorError::Auth(_))]
    ));
}

#[test]
fn fetch_without_managed_http_is_a_config_error() {
    let server = mockito::Server::new();
    let jar = jar_file("nohttp", JAR);
    let mut c = ctx(Some(&jar));
    c.http = None;
    assert!(matches!(
        run(&server, &c).as_slice(),
        [Err(ConnectorError::Config(_))]
    ));
}

#[test]
fn declares_cookie_capture_for_its_own_secret() {
    let c = ManningConnector::new();
    let cap = c.auth_capture().unwrap();
    assert_eq!(
        (cap.kind.as_str(), cap.secret_key.as_str()),
        ("browser_cookies", SECRET_KEY)
    );
}

fn run_html(tag: &str, html: &str) -> Vec<Result<FetchEvent, ConnectorError>> {
    let mut server = mockito::Server::new();
    let _d = mock_list(&mut server, html);
    let jar = jar_file(tag, JAR);
    let events = run(&server, &ctx(Some(&jar)));
    std::fs::remove_file(jar).unwrap();
    events
}

#[test]
fn complete_fragment_emits_exact_slug_set() {
    let events = run_html("complete", VALID_LICENSES);
    let [Ok(FetchEvent::Item(_)), Ok(FetchEvent::Item(_)), Ok(FetchEvent::ReconcileMarker(marker))] =
        events.as_slice()
    else {
        panic!("unexpected events: {events:?}")
    };
    assert_eq!(marker.scope, "source");
    assert_eq!(
        marker.live_ids,
        HashSet::from(["rust-in-action".into(), "zero-to-production".into()])
    );
}

#[test]
fn an_untitled_row_keeps_the_rest_but_withholds_the_marker() {
    let ev = run_html(
        "untitled",
        r#"<tr class="license-row"><td class="product-title"><a href="/books/a">A</a></td></tr>
               <tr class="license-row"><td class="product-title"></td></tr>"#,
    );
    assert_eq!(ev.len(), 1);
    assert!(matches!(ev[0], Ok(FetchEvent::Item(_))));
}

#[test]
fn two_rows_with_the_same_identity_fail_closed() {
    let ev = run_html(
        "dup",
        r#"<tr class="license-row"><td class="product-title">Same  Title</td></tr>
               <tr class="license-row"><td class="product-title">same title</td></tr>"#,
    );
    assert!(matches!(ev.as_slice(), [Err(ConnectorError::Contract(_))]));
}
