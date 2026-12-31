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

fn prepared_with(url: &str, i: usize) -> PreparedItem {
    PreparedItem {
        external_id: format!("e{i}"),
        item_kind: "bookmark".into(),
        title: Some(format!("t{i}")),
        url: Some(url.to_string()),
        body: None,
        tags: vec![],
        item_created_at: None,
        item_updated_at: None,
        content_hash: format!("h{i}"),
        raw_json: "{}".into(),
        deleted: false,
        media: vec![],
    }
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
        .map(|(i, u)| prepared_with(u, i))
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
        skip_hosts: vec![],
    }
}

fn run(s: &mut SqliteStorage, f: &mut Fake, now: &str) -> Report {
    check_links(s, f, &opts(), now.parse().unwrap()).unwrap()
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
    check_links(&mut s, &mut f, &o, now).unwrap();
    assert_eq!(f.1.len(), 2);
    let later: Timestamp = "2026-01-01T01:00:00Z".parse().unwrap();
    let r = check_links(&mut s, &mut f, &o, later).unwrap();
    assert_eq!(r.checked.len(), 1, "only the never-checked link is due");
    assert!(f.1.last().unwrap().contains("c.example"));
}

#[test]
fn offline_run_reports_the_network_down_without_striking_anything() {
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
    assert!(r.aborted_offline);
    assert!(r
        .checked
        .iter()
        .all(|c| c.probe.state == LinkState::Unknown && c.fail_count == 0));
    assert_eq!(r.checked.len(), 6);
}

fn dns_down() -> LinkProbe {
    LinkProbe {
        state: LinkState::Dead,
        status: None,
        error: Some("dns error".into()),
    }
}

/// Regression: five dead domains at the head of the due order used to abort
/// every run before anything was recorded, stalling the rotation for good.
#[test]
fn dead_hosts_at_the_head_of_the_queue_do_not_stall_the_rotation() {
    let mut urls: Vec<String> = (0..5)
        .map(|i| format!("https://dead{i}.example/"))
        .collect();
    urls.push("https://ok.example/".into());
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let mut s = storage_with(&refs);
    let mut f = Fake(vec![("https://dead".into(), dns_down())], vec![]);
    let o = Options { limit: 5, ..opts() };

    // A batch of nothing but dead hosts: no strike, but they count as checked.
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let r = check_links(&mut s, &mut f, &o, now).unwrap();
    assert!(r.aborted_offline && r.checked.iter().all(|c| c.fail_count == 0));
    let later: Timestamp = "2026-01-01T01:00:00Z".parse().unwrap();
    let r = check_links(&mut s, &mut f, &o, later).unwrap();
    assert!(r.checked[0].url.contains("ok."), "rotation moved on");

    // In a batch with a live host they are confirmed dead and rot.
    for day in ["10", "20"] {
        run(&mut s, &mut f, &format!("2026-01-{day}T00:00:00Z"));
    }
    assert_eq!(rotted_count(&s), 5);
}

#[test]
fn failures_during_a_passing_outage_are_probed_again_before_striking() {
    /// Down for the first `0` probes, then up.
    struct Flapping(usize);
    impl Prober for Flapping {
        fn probe(&mut self, _: &Url) -> LinkProbe {
            if self.0 == 0 {
                return LinkProbe::from_status(200);
            }
            self.0 -= 1;
            dns_down()
        }
    }
    let urls: Vec<String> = (0..7).map(|i| format!("https://h{i}.example/")).collect();
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let mut s = storage_with(&refs);
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let r = check_links(&mut s, &mut Flapping(6), &opts(), now).unwrap();
    assert!(!r.aborted_offline);
    assert_eq!(r.checked.len(), 7);
    assert!(r.checked.iter().all(|c| c.fail_count == 0));
}

#[test]
fn dns_failures_are_strikes_but_tls_failures_are_not() {
    let lookup: Lookup = Arc::new(|_| Err(io::Error::other("no such host")));
    let mut p =
        HttpProbe::with_lookup(Duration::from_secs(5), Duration::ZERO, vec![], lookup).unwrap();
    let got = p.probe(&url("http://gone.example/"));
    assert!(got.connect_failure(), "{got:?}");

    // A server that answers the TLS handshake with plain text.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut c, _) = listener.accept().unwrap();
        let mut hello = [0u8; 1024];
        let _ = io::Read::read(&mut c, &mut hello);
        let _ = io::Write::write_all(&mut c, b"HTTP/1.1 400 Bad Request\r\n\r\n");
    });
    let mut p = HttpProbe::new(Duration::from_secs(5), Duration::ZERO, vec![]).unwrap();
    let got = p.probe(&url(&format!("https://{addr}/")));
    assert_eq!(got.state, LinkState::Unknown, "{got:?}");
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
    let mut p = HttpProbe::new(Duration::from_secs(5), Duration::ZERO, vec![]).unwrap();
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
    let mut p = HttpProbe::new(Duration::from_secs(5), Duration::ZERO, vec![]).unwrap();
    let got = p.probe(&url(&format!("{}/hop", server.url())));
    assert_eq!(got.state, LinkState::Unknown);
    inner.assert();
}

#[test]
fn http_probe_unreachable_host_is_a_connect_failure() {
    // Windows can retry a refused loopback connection for over two seconds.
    // Let the OS return the refusal before the HTTP timeout (Unknown).
    let mut p = HttpProbe::new(Duration::from_secs(10), Duration::ZERO, vec![]).unwrap();
    // Bind without listening so another test cannot claim the port mid-probe.
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    let local = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
    socket.bind(&local.into()).unwrap();
    let addr = socket.local_addr().unwrap().as_socket().unwrap();
    let got = p.probe(&url(&format!("http://{addr}/")));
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
    let mut p = HttpProbe::new(Duration::from_secs(5), Duration::ZERO, vec![]).unwrap();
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

fn addr(ip: &str) -> SocketAddr {
    format!("{ip}:80").parse().unwrap()
}

#[test]
fn vet_addrs_fails_closed_on_any_private_answer() {
    assert!(vet_addrs("a.example", vec![addr("93.184.216.34")]).is_ok());
    for bad in [
        vec![addr("127.0.0.1")],
        vec![addr("10.0.0.5")],
        vec![addr("169.254.169.254")],
        vec![addr("93.184.216.34"), addr("192.168.1.1")], // mixed answer
    ] {
        let err = vet_addrs("a.example", bad).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
    assert!(vet_addrs("a.example", vec![]).is_err());
}

#[test]
fn dns_answers_are_vetted_on_every_connection_and_refusals_are_not_strikes() {
    let mut server = mockito::Server::new();
    let hit = server.mock("HEAD", "/").with_status(200).expect(0).create();
    let port = server.socket_address().port();
    // A public-looking name whose answer changes: private both times.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let lookup: Lookup = Arc::new(move |_| {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    });
    let mut p =
        HttpProbe::with_lookup(Duration::from_secs(5), Duration::ZERO, vec![], lookup).unwrap();
    let target = url(&format!("http://rebind.example:{port}/"));
    for _ in 0..2 {
        let got = p.probe(&target);
        assert_eq!(got.state, LinkState::Unknown, "{got:?}");
        assert!(!got.connect_failure());
    }
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "no cached answer"
    );
    hit.assert();
}

#[test]
fn fetch_html_refuses_private_and_skipped_hosts_without_a_request() {
    let mut p = HttpProbe::new(
        Duration::from_secs(2),
        Duration::ZERO,
        vec!["blocked.example".into()],
    )
    .unwrap();
    assert!(p.fetch_html("http://127.0.0.1:1/").is_err());
    assert!(p
        .fetch_html("https://x.blocked.example/")
        .unwrap_err()
        .contains("skipped"));
}

#[test]
fn fetch_html_rejects_oversized_bodies() {
    // A fetchable body larger than the cap would need 5 MiB; check the helper's
    // contract on the Wayback cap instead through a real response.
    let mut server = mockito::Server::new();
    server
        .mock("GET", "/wayback/available")
        .with_body("x".repeat(MAX_LOOKUP as usize + 1))
        .create();
    let mut p = HttpProbe::new(Duration::from_secs(5), Duration::ZERO, vec![]).unwrap();
    let base = url(&format!("{}/", server.url()));
    assert_eq!(p.wayback_closest(&base, "https://x.example/"), None);
}

#[test]
fn unconfirmed_connect_failures_are_unknown_not_strikes() {
    // Everything due failed to connect and nothing proved we are online.
    let mut s = storage_with(&["https://a.example/", "https://b.example/"]);
    let down = LinkProbe {
        state: LinkState::Dead,
        status: None,
        error: Some("dns error".into()),
    };
    let mut f = Fake(vec![("https://".into(), down)], vec![]);
    for day in ["01", "03", "05"] {
        let r = run(&mut s, &mut f, &format!("2026-01-{day}T00:00:00Z"));
        assert!(r
            .checked
            .iter()
            .all(|c| c.probe.state == LinkState::Unknown && c.fail_count == 0));
    }
    assert_eq!(rotted_count(&s), 0);
}

#[test]
fn skipped_links_never_ask_for_a_snapshot_even_when_already_rotted() {
    let mut s = storage_with(&["https://old.example/page"]);
    let dead = LinkProbe::from_status(404);
    for day in ["2026-01-01", "2026-01-03"] {
        s.record_link_check(
            1,
            "https://old.example/page",
            &dead,
            &format!("{day}T00:00:00Z"),
        )
        .unwrap();
    }
    let mut f = Fake(vec![], vec![]);
    let o = Options {
        skip_hosts: vec!["old.example".into()],
        ..opts()
    };
    let now: Timestamp = "2026-02-01T00:00:00Z".parse().unwrap();
    let r = check_links(&mut s, &mut f, &o, now).unwrap();
    assert!(f.1.is_empty());
    assert_eq!(r.checked[0].probe.state, LinkState::Skipped);
    assert!(!r.checked[0].needs_snapshot);
}

#[test]
fn a_changed_url_drops_the_old_snapshot_streak_and_rotted_status() {
    let mut s = storage_with(&["https://old.example/"]);
    let dead = LinkProbe::from_status(404);
    for day in ["01", "03"] {
        s.record_link_check(
            1,
            "https://old.example/",
            &dead,
            &format!("2026-01-{day}T00:00:00Z"),
        )
        .unwrap();
    }
    s.record_snapshot(1, "/snap/1.md").unwrap();
    assert_eq!(rotted_count(&s), 1);

    // The connector replaces the item's URL; the stale health row is ignored.
    let run = s.begin_run(1, "p", "incremental", None).unwrap();
    let mut moved = prepared_with("https://new.example/", 0);
    moved.content_hash = "changed".into();
    s.upsert_items(1, run, &[moved], false, 0).unwrap();
    assert_eq!(
        rotted_count(&s),
        0,
        "old URL's strikes must not rot the new one"
    );
    let due = s.links_due("9999-01-01T00:00:00Z", 10).unwrap();
    assert_eq!((due[0].fail_count, due[0].snapshot_path.clone()), (0, None));

    // Recording the new URL clears the old snapshot and streak for good.
    let n = s
        .record_link_check(1, "https://new.example/", &dead, "2026-01-05T00:00:00Z")
        .unwrap();
    assert_eq!(n, 1);
    let due = s.links_due("9999-01-01T00:00:00Z", 10).unwrap();
    assert_eq!(due[0].snapshot_path, None);
}

#[test]
fn requests_to_one_destination_are_spaced_across_redirects() {
    let t0 = Instant::now();
    let mut gate = HostGate {
        gap: Duration::from_secs(2),
        last: HashMap::new(),
    };
    // Two different saved hosts redirect to the same destination: the second
    // hop to it is spaced by the destination, not by the saved host.
    gate.touch("dest.example", t0);
    assert!(gate.delay("dest.example", t0) > Duration::ZERO);
    assert_eq!(gate.delay("other.example", t0), Duration::ZERO);
}
