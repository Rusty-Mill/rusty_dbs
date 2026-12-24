use super::*;
use crate::storage::sqlite_storage::SqliteStorage;
use crate::storage::ExportQuery;
use crate::storage::{PreparedItem, Storage};

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

#[test]
fn private_hosts_are_recognised() {
    let extra = vec!["corp.example".to_string()];
    for private in [
        "http://localhost/x",
        "http://nas/x",
        "http://printer.local/",
        "http://svc.internal/",
        "http://127.0.0.1/",
        "http://10.1.2.3/",
        "http://192.168.0.5:8080/",
        "http://169.254.1.1/",
        "http://100.64.0.1/",
        "http://[::1]/",
        "http://[fd00::1]/",
        "http://wiki.corp.example/",
    ] {
        assert!(is_private_host(&url(private), &extra), "{private}");
    }
    for public in [
        "https://example.com/",
        "http://8.8.8.8/",
        "https://a.b.example.org/",
    ] {
        assert!(!is_private_host(&url(public), &extra), "{public}");
    }
}

#[test]
fn status_classification() {
    assert_eq!(LinkProbe::from_status(200).state, LinkState::Ok);
    assert_eq!(LinkProbe::from_status(301).state, LinkState::Ok);
    assert_eq!(LinkProbe::from_status(404).state, LinkState::Dead);
    assert_eq!(LinkProbe::from_status(410).state, LinkState::Dead);
    for s in [401, 403, 429, 500, 503] {
        assert_eq!(LinkProbe::from_status(s).state, LinkState::Unknown, "{s}");
    }
}

#[test]
fn host_gate_spaces_requests_per_host() {
    let t0 = Instant::now();
    let mut gate = HostGate {
        gap: Duration::from_secs(2),
        last: HashMap::new(),
    };
    assert_eq!(gate.delay("a.com", t0), Duration::ZERO);
    gate.touch("a.com", t0);
    assert_eq!(
        gate.delay("a.com", t0 + Duration::from_millis(500)),
        Duration::from_millis(1500)
    );
    assert_eq!(gate.delay("b.com", t0), Duration::ZERO);
    assert_eq!(
        gate.delay("a.com", t0 + Duration::from_secs(3)),
        Duration::ZERO
    );
}

fn storage_with(urls: &[&str]) -> SqliteStorage {
    let mut s = SqliteStorage::open(":memory:").unwrap();
    let src = s
        .upsert_source("raindrop", "raindrop", "p", "{}", 1)
        .unwrap();
    let run = s.begin_run(src.id, "p", "incremental", None).unwrap();
    let items: Vec<PreparedItem> = urls
        .iter()
        .enumerate()
        .map(|(i, u)| PreparedItem {
            external_id: format!("e{i}"),
            item_kind: "bookmark".into(),
            title: Some(format!("t{i}")),
            url: Some((*u).to_string()),
            body: None,
            tags: vec![],
            item_created_at: None,
            item_updated_at: None,
            content_hash: format!("h{i}"),
            raw_json: "{}".into(),
            deleted: false,
            media: vec![],
        })
        .collect();
    s.upsert_items(src.id, run, &items, false, 0).unwrap();
    s
}

struct Fake(Vec<(String, LinkProbe)>, Vec<String>);

impl Prober for Fake {
    fn probe(&mut self, url: &Url) -> LinkProbe {
        self.1.push(url.to_string());
        self.0
            .iter()
            .find(|(u, _)| url.as_str().starts_with(u.as_str()))
            .map_or_else(|| LinkProbe::from_status(200), |(_, p)| p.clone())
    }
}

fn opts() -> Options {
    Options {
        limit: 100,
        recheck_after: SignedDuration::from_secs(86_400),
        host_gap: Duration::ZERO,
        skip_hosts: vec![],
    }
}

fn run(s: &mut SqliteStorage, f: &mut Fake, now: &str) -> Report {
    check_links(s, f, &opts(), now.parse().unwrap(), &mut |_| {}).unwrap()
}

fn rotted_count(s: &SqliteStorage) -> usize {
    let q = ExportQuery {
        rotted: true,
        ..Default::default()
    };
    s.iter_items(&q).unwrap().count()
}

#[test]
fn two_consecutive_failures_rot_a_link_and_success_clears_it() {
    let mut s = storage_with(&["https://gone.example/a", "https://fine.example/b"]);
    let dead = LinkProbe::from_status(404);
    let mut f = Fake(vec![("https://gone.example".into(), dead)], vec![]);

    let r1 = run(&mut s, &mut f, "2026-01-01T00:00:00Z");
    assert_eq!(r1.checked.len(), 2);
    assert!(r1.checked.iter().all(|c| !c.rotted()));
    assert_eq!(rotted_count(&s), 0);

    // Not due again within the recheck window.
    assert!(run(&mut s, &mut f, "2026-01-01T12:00:00Z")
        .checked
        .is_empty());

    let r2 = run(&mut s, &mut f, "2026-01-03T00:00:00Z");
    let gone = r2.checked.iter().find(|c| c.url.contains("gone")).unwrap();
    assert!(gone.rotted() && gone.needs_snapshot);
    assert_eq!(rotted_count(&s), 1);

    // The page comes back: streak cleared, filter empty again.
    f.0.clear();
    run(&mut s, &mut f, "2026-01-05T00:00:00Z");
    assert_eq!(rotted_count(&s), 0);
}

#[test]
fn unknown_results_never_add_strikes() {
    let mut s = storage_with(&["https://flaky.example/"]);
    let mut f = Fake(
        vec![("https://flaky".into(), LinkProbe::from_status(503))],
        vec![],
    );
    for day in ["01", "03", "05"] {
        run(&mut s, &mut f, &format!("2026-01-{day}T00:00:00Z"));
    }
    assert_eq!(rotted_count(&s), 0);
}

#[test]
fn a_dead_streak_needs_two_in_a_row() {
    let mut s = storage_with(&["https://x.example/"]);
    let dead = LinkProbe::from_status(404);
    let mut f = Fake(vec![("https://x".into(), dead)], vec![]);
    run(&mut s, &mut f, "2026-01-01T00:00:00Z");
    f.0.clear();
    run(&mut s, &mut f, "2026-01-03T00:00:00Z");
    f.0.push(("https://x".into(), LinkProbe::from_status(410)));
    run(&mut s, &mut f, "2026-01-05T00:00:00Z");
    assert_eq!(rotted_count(&s), 0, "dead, ok, dead is not two in a row");
}

#[test]
fn private_hosts_are_skipped_without_a_request_and_not_struck() {
    let mut s = storage_with(&["http://192.168.1.2/admin", "https://pub.example/"]);
    let mut f = Fake(vec![], vec![]);
    let r = run(&mut s, &mut f, "2026-01-01T00:00:00Z");
    assert_eq!(f.1, vec!["https://pub.example/".to_string()]);
    let skipped = r
        .checked
        .iter()
        .find(|c| c.url.contains("192.168"))
        .unwrap();
    assert_eq!(skipped.probe.state, LinkState::Skipped);
    assert_eq!(skipped.fail_count, 0);
}

#[test]
fn limit_rotates_through_never_checked_links_first() {
    let mut s = storage_with(&[
        "https://a.example/",
        "https://b.example/",
        "https://c.example/",
    ]);
    let mut f = Fake(vec![], vec![]);
    let o = Options { limit: 2, ..opts() };
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    check_links(&mut s, &mut f, &o, now, &mut |_| {}).unwrap();
    assert_eq!(f.1.len(), 2);
    let later: Timestamp = "2026-01-01T01:00:00Z".parse().unwrap();
    let r = check_links(&mut s, &mut f, &o, later, &mut |_| {}).unwrap();
    assert_eq!(r.checked.len(), 1, "only the never-checked link is due");
    assert!(f.1.last().unwrap().contains("c.example"));
}

#[test]
fn offline_run_aborts_without_striking_anything() {
    let urls: Vec<String> = (0..6).map(|i| format!("https://h{i}.example/")).collect();
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let mut s = storage_with(&refs);
    let down = LinkProbe {
        state: LinkState::Dead,
        status: None,
        error: Some("dns error".into()),
    };
    let mut f = Fake(vec![("https://".into(), down)], vec![]);
    let r = run(&mut s, &mut f, "2026-01-01T00:00:00Z");
    assert!(r.aborted_offline && r.checked.is_empty());
    assert_eq!(f.1.len(), NETWORK_DOWN_AFTER);
    assert_eq!(s.links_due("9999-01-01T00:00:00Z", 100).unwrap().len(), 6);
}

#[test]
fn a_few_connect_failures_among_working_hosts_are_real_strikes() {
    let mut s = storage_with(&["https://dead.example/", "https://ok.example/"]);
    let down = LinkProbe {
        state: LinkState::Dead,
        status: None,
        error: Some("dns error".into()),
    };
    let mut f = Fake(vec![("https://dead".into(), down)], vec![]);
    let r = run(&mut s, &mut f, "2026-01-01T00:00:00Z");
    assert!(!r.aborted_offline);
    let dead = r.checked.iter().find(|c| c.url.contains("dead")).unwrap();
    assert_eq!(dead.fail_count, 1);
}

#[test]
fn changed_url_resets_the_streak() {
    let mut s = storage_with(&["https://old.example/"]);
    let dead = LinkProbe::from_status(404);
    s.record_link_check(1, "https://old.example/", &dead, "2026-01-01T00:00:00Z")
        .unwrap();
    let n = s
        .record_link_check(1, "https://new.example/", &dead, "2026-01-02T00:00:00Z")
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn http_probe_maps_statuses_and_retries_head_rejections_with_get() {
    let mut server = mockito::Server::new();
    let gone = server.mock("HEAD", "/gone").with_status(404).create();
    let no_head = server.mock("HEAD", "/nohead").with_status(405).create();
    let get = server.mock("GET", "/nohead").with_status(200).create();
    let busy = server.mock("HEAD", "/busy").with_status(503).create();
    let mut p = HttpProbe::new(Duration::from_secs(5), vec![]).unwrap();
    let base = server.url();
    assert_eq!(
        p.probe(&url(&format!("{base}/gone"))).state,
        LinkState::Dead
    );
    assert_eq!(
        p.probe(&url(&format!("{base}/nohead"))).state,
        LinkState::Ok
    );
    assert_eq!(
        p.probe(&url(&format!("{base}/busy"))).state,
        LinkState::Unknown
    );
    gone.assert();
    no_head.assert();
    get.assert();
    busy.assert();
}

#[test]
fn http_probe_refuses_redirects_into_private_hosts() {
    let mut server = mockito::Server::new();
    let target = format!("{}/inner", server.url());
    server
        .mock("HEAD", "/hop")
        .with_status(302)
        .with_header("location", &target)
        .create();
    let inner = server
        .mock("HEAD", "/inner")
        .with_status(200)
        .expect(0)
        .create();
    let mut p = HttpProbe::new(Duration::from_secs(5), vec![]).unwrap();
    let got = p.probe(&url(&format!("{}/hop", server.url())));
    assert_eq!(got.state, LinkState::Unknown);
    inner.assert();
}

#[test]
fn http_probe_unreachable_host_is_a_connect_failure() {
    let mut p = HttpProbe::new(Duration::from_secs(2), vec![]).unwrap();
    // Port 1 on loopback: connection refused, no HTTP answer.
    let got = p.probe(&url("http://127.0.0.1:1/"));
    assert!(got.connect_failure(), "{got:?}");
}

#[test]
fn wayback_lookup_reads_the_closest_capture() {
    let mut server = mockito::Server::new();
    let hit = server
        .mock("GET", "/wayback/available")
        .match_query(mockito::Matcher::UrlEncoded("url".into(), "https://gone.example/".into()))
        .with_body(r#"{"archived_snapshots":{"closest":{"available":true,"url":"http://web.archive.org/web/2020/https://gone.example/"}}}"#)
        .create();
    let p = HttpProbe::new(Duration::from_secs(5), vec![]).unwrap();
    let base = url(&format!("{}/", server.url()));
    assert_eq!(
        p.wayback_closest(&base, "https://gone.example/").as_deref(),
        Some("http://web.archive.org/web/2020/https://gone.example/")
    );
    hit.assert();
    server
        .mock("GET", "/wayback/available")
        .with_body(r#"{"archived_snapshots":{}}"#)
        .create();
    assert_eq!(p.wayback_closest(&base, "https://other.example/"), None);
}
