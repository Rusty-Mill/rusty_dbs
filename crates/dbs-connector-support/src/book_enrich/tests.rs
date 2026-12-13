use super::*;
use dbs_core::Secrets;

fn ctx(cursor: Option<Value>) -> RunContext {
    RunContext {
        source_id: 1,
        source_name: "s".to_string(),
        cursor: cursor.map(|value| Cursor { value }),
        since: None,
        secrets: Secrets::new(HashMap::new(), Vec::new()),
        run_id: 1,
        mode: "full".to_string(),
        full_refresh: true,
        limit: None,
        store_media: false,
        max_media_bytes: 0,
        download_dir: None,
        items_failed: 0,
        cancel: None,
        http: Some(RefCell::new(
            ManagedHttpClient::with_sleep(reqwest::blocking::Client::new(), |_| {}).max_attempts(1),
        )),
    }
}

fn cfg(server: &mockito::ServerGuard) -> EnrichConfig {
    EnrichConfig {
        enabled: true,
        search_base: server.url(),
        covers_base: server.url(),
        delay: Duration::ZERO,
        ..EnrichConfig::default()
    }
}

fn book(id: &str, title: &str, raw: Value) -> BackupItem {
    let mut item = BackupItem::new(id, "book", raw).unwrap();
    item.title = Some(title.to_string());
    item
}

fn search_body(title: &str) -> String {
    json!({"docs": [{"title": title, "author_name": ["Jim Blandy"],
        "isbn": ["1492052590", "9781492052593"], "cover_i": 7}]})
    .to_string()
}

fn search_mock(server: &mut mockito::ServerGuard, body: &str) -> mockito::Mock {
    server
        .mock("GET", mockito::Matcher::Regex("^/search.json".into()))
        .with_body(body)
        .create()
}

#[test]
fn fills_what_is_missing_and_keeps_what_the_store_gave() {
    let mut server = mockito::Server::new();
    let _s = search_mock(&mut server, &search_body("Programming Rust"));
    let _c = server
        .mock("GET", "/b/isbn/9781492052593-L.jpg?default=false")
        .with_body("jpeg")
        .create();
    let c = cfg(&server);
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    let mut item = book(
        "a",
        "Programming  Rust",
        json!({"authors": [], "isbn": null, "cover_url": null}),
    );
    e.apply(&mut item);
    assert_eq!(item.raw["authors"], json!(["Jim Blandy"]));
    assert_eq!(item.raw["isbn"], "9781492052593");
    assert_eq!(
        item.raw["cover_url"],
        format!("{}/b/isbn/9781492052593-L.jpg", server.url())
    );
    assert_eq!(item.body.as_deref(), Some("Jim Blandy"));

    let mut given = book(
        "b",
        "Programming Rust",
        json!({"authors": ["Me"], "isbn": "1", "cover_url": "c"}),
    );
    e.apply(&mut given);
    assert_eq!(
        given.raw,
        json!({"authors": ["Me"], "isbn": "1", "cover_url": "c"})
    );
}

#[test]
fn cover_only_with_an_isbn_skips_the_title_search() {
    let mut server = mockito::Server::new();
    let search = server
        .mock("GET", mockito::Matcher::Regex("^/search.json".into()))
        .expect(0)
        .create();
    let _c = server
        .mock("GET", "/b/isbn/978-L.jpg?default=false")
        .with_body("x")
        .create();
    let c = cfg(&server);
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    let mut item = book(
        "a",
        "T",
        json!({"authors": ["A"], "isbn": "978", "cover_url": null}),
    );
    e.apply(&mut item);
    assert!(item.raw["cover_url"]
        .as_str()
        .unwrap()
        .ends_with("/b/isbn/978-L.jpg"));
    search.assert();
}

#[test]
fn a_missing_cover_404_is_not_found_not_an_error() {
    let mut server = mockito::Server::new();
    let _c = server
        .mock("GET", mockito::Matcher::Regex("^/b/isbn/".into()))
        .with_status(404)
        .create();
    let c = cfg(&server);
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    let mut item = book(
        "a",
        "T",
        json!({"authors": ["A"], "isbn": "978", "cover_url": null}),
    );
    e.apply(&mut item);
    assert!(item.raw["cover_url"].is_null());
    assert_eq!(e.errors, 0);
}

#[test]
fn a_loose_title_match_is_rejected() {
    let mut server = mockito::Server::new();
    let _s = search_mock(&mut server, &search_body("A Completely Different Book"));
    let c = cfg(&server);
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    let mut item = book("a", "Programming Rust", json!({}));
    e.apply(&mut item);
    assert_eq!(item.raw, json!({}));
}

#[test]
fn lookups_are_remembered_in_the_cursor_and_misses_wait_a_month() {
    let mut server = mockito::Server::new();
    let hit = search_mock(&mut server, &search_body("Programming Rust")).expect(1);
    let _c = server
        .mock("GET", mockito::Matcher::Regex("^/b/isbn/".into()))
        .with_status(404)
        .create();
    let c = cfg(&server);
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    let mut known = book("hit", "Programming Rust", json!({"authors": []}));
    e.apply(&mut known);
    let cp = e.checkpoint(json!({"keep": 1}), "2 books");
    assert_eq!(cp.cursor.value["keep"], 1);
    assert!(cp.note.contains("1 looked up"));

    // Second run: the cache answers; the one search above is the only request.
    let run2 = ctx(Some(cp.cursor.value.clone()));
    let mut e2 = Enricher::new(&c, &run2).unwrap();
    let mut again = book("hit", "Programming Rust", json!({"authors": []}));
    e2.apply(&mut again);
    assert_eq!(again.raw["authors"], json!(["Jim Blandy"]));
    hit.assert();

    // A miss is remembered too, until it is a month old.
    let mut stale = e2.kept.clone();
    stale.insert(
        "miss".into(),
        Entry {
            checked: 0,
            ..Entry::default()
        },
    );
    let run3 = ctx(Some(json!({ (CURSOR_KEY): stale })));
    let mut e3 = Enricher::new(&c, &run3).unwrap();
    let mut miss = book("miss", "Zzz Unknown", json!({}));
    e3.apply(&mut miss);
    assert_eq!(e3.looked_up, 1, "a month-old miss is looked up again");
}

#[test]
fn the_per_run_limit_defers_the_rest() {
    let mut server = mockito::Server::new();
    let _s = search_mock(&mut server, &search_body("Programming Rust"));
    let _c = server
        .mock("GET", mockito::Matcher::Regex("^/b/isbn/".into()))
        .with_status(404)
        .create();
    let c = EnrichConfig {
        limit: 1,
        ..cfg(&server)
    };
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    let mut a = book("a", "Programming Rust", json!({}));
    let mut b = book("b", "Programming Rust", json!({}));
    e.apply(&mut a);
    e.apply(&mut b);
    assert!(a.raw.get("authors").is_some());
    assert!(b.raw.get("authors").is_none());
    assert!(!e.kept.contains_key("b"));
}

#[test]
fn failures_are_not_remembered_and_stop_lookups_after_three() {
    let mut server = mockito::Server::new();
    let s = server
        .mock("GET", mockito::Matcher::Regex("^/search.json".into()))
        .with_status(500)
        .expect(3)
        .create();
    let c = cfg(&server);
    let run = ctx(None);
    let mut e = Enricher::new(&c, &run).unwrap();
    for i in 0..5 {
        let mut item = book(&format!("b{i}"), "Programming Rust", json!({}));
        e.apply(&mut item);
    }
    s.assert();
    assert!(e.kept.is_empty());
    assert_eq!(e.errors, 3);
}

#[test]
fn disabled_or_without_http_there_is_no_enricher() {
    let server = mockito::Server::new();
    let mut c = cfg(&server);
    let run = ctx(None);
    c.enabled = false;
    assert!(Enricher::new(&c, &run).is_none());
    c.enabled = true;
    let mut no_http = ctx(None);
    no_http.http = None;
    assert!(Enricher::new(&c, &no_http).is_none());
}

#[test]
fn options_are_validated() {
    let mut c = EnrichConfig::default();
    c.configure(&HashMap::from([
        ("enrich".into(), json!(true)),
        ("enrich_limit".into(), json!(5)),
    ]))
    .unwrap();
    assert!(c.enabled && c.limit == 5);
    assert!(c
        .configure(&HashMap::from([("enrich".into(), json!("yes"))]))
        .is_err());
    assert!(c
        .configure(&HashMap::from([("enrich_limit".into(), json!(-1))]))
        .is_err());
}

#[test]
fn isbn_preference_is_13_then_10() {
    let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        best_isbn(&v(&["1492052590", "9781492052593"])).as_deref(),
        Some("9781492052593")
    );
    assert_eq!(
        best_isbn(&v(&["080442957X"])).as_deref(),
        Some("080442957X")
    );
    assert_eq!(best_isbn(&v(&["bad"])), None);
}
