//! Link-rot sentinel: rotating, per-host rate-limited HEAD checks of saved
//! URLs, recorded in `item_health`. Two consecutive definite failures mark an
//! item rotted (the "two-strike rule"); a success clears the streak.
//!
//! Only definite failures (404/410, DNS and TCP connect errors) count as
//! strikes. Auth walls, rate limits, 5xx, TLS errors and timeouts are
//! `Unknown`: they say nothing about the page being gone. Private hosts are never contacted.
//! Standalone: nothing here runs during a backup.
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use reqwest::blocking::{Client, Response};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use reqwest::{Method, Url};
use serde::Serialize;

use crate::errors::DbsError;
use crate::timeutil::iso_z;

/// Consecutive definite failures that make a link "rotted".
pub const STRIKES: i64 = 2;
/// Unconfirmed connect failures left at the end of a run that make it report
/// the network as down: more likely we are offline than that many hosts died.
const NETWORK_DOWN_AFTER: usize = 5;
/// Largest page body read for a snapshot.
const MAX_BODY: u64 = 5 * 1024 * 1024;
/// Largest Wayback availability answer accepted.
const MAX_LOOKUP: u64 = 64 * 1024;
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = "dbs-link-check/0.1 (personal bookmark backup)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Ok,
    Dead,
    Unknown,
    Skipped,
}

impl LinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkState::Ok => "ok",
            LinkState::Dead => "dead",
            LinkState::Unknown => "unknown",
            LinkState::Skipped => "skipped",
        }
    }
}

/// What one check learned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkProbe {
    pub state: LinkState,
    /// HTTP status of the final response; `None` when none arrived.
    pub status: Option<u16>,
    pub error: Option<String>,
}

impl LinkProbe {
    fn unknown(why: String) -> Self {
        Self {
            state: LinkState::Unknown,
            status: None,
            error: Some(why),
        }
    }

    fn skipped(why: &str) -> Self {
        Self {
            state: LinkState::Skipped,
            status: None,
            error: Some(why.to_string()),
        }
    }

    /// No HTTP answer and a definite failure: a connect/DNS error.
    fn connect_failure(&self) -> bool {
        self.state == LinkState::Dead && self.status.is_none()
    }

    /// Map an HTTP status to a verdict.
    pub fn from_status(status: u16) -> Self {
        let (state, error) = match status {
            200..=399 => (LinkState::Ok, None),
            404 | 410 => (LinkState::Dead, Some(format!("HTTP {status}"))),
            _ => (LinkState::Unknown, Some(format!("HTTP {status}"))),
        };
        Self {
            state,
            status: Some(status),
            error,
        }
    }
}

/// A saved link that is due a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueLink {
    pub item_id: i64,
    pub url: String,
    pub fail_count: i64,
    pub snapshot_path: Option<String>,
}

/// Persistence the checker needs.
pub trait HealthStore {
    /// Live http(s) items never checked or last checked before `stale_before`
    /// (ISO-8601 UTC), never-checked first then oldest, at most `limit`.
    fn links_due(&self, stale_before: &str, limit: u32) -> Result<Vec<DueLink>, DbsError>;
    /// Stores a check; returns the item's new consecutive-failure count.
    fn record_link_check(
        &mut self,
        item_id: i64,
        url: &str,
        probe: &LinkProbe,
        now: &str,
    ) -> Result<i64, DbsError>;
    fn record_snapshot(&mut self, item_id: i64, path: &str) -> Result<(), DbsError>;
}

/// Checks one URL.
pub trait Prober {
    fn probe(&mut self, url: &Url) -> LinkProbe;
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Most links checked per run (the rotation is incremental).
    pub limit: u32,
    /// A link is rechecked once its last check is older than this.
    pub recheck_after: SignedDuration,
    /// Extra host suffixes never contacted (private hosts always are skipped).
    pub skip_hosts: Vec<String>,
}

/// One link's outcome in a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    pub item_id: i64,
    pub url: String,
    #[serde(flatten)]
    pub probe: LinkProbe,
    pub fail_count: i64,
    /// Rotted and with no snapshot yet: the caller may snapshot it.
    pub needs_snapshot: bool,
}

impl Checked {
    pub fn rotted(&self) -> bool {
        self.fail_count >= STRIKES
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub checked: Vec<Checked>,
    /// The network looks down: the unconfirmed failures were recorded as
    /// `Unknown`, so nothing is struck for our own outage.
    pub aborted_offline: bool,
}

/// Per-host request spacing, driven by an explicit clock. One gate serves
/// every request (HEAD, GET fallback, each redirect hop, snapshots) by the
/// host actually contacted.
struct HostGate {
    gap: Duration,
    last: HashMap<String, Instant>,
}

impl HostGate {
    /// How long to wait before the next request to `host`.
    fn delay(&self, host: &str, now: Instant) -> Duration {
        let Some(last) = self.last.get(host) else {
            return Duration::ZERO;
        };
        self.gap
            .saturating_sub(now.saturating_duration_since(*last))
    }

    fn touch(&mut self, host: &str, now: Instant) {
        self.last.insert(host.to_string(), now);
    }
}

/// True for hosts that must never be contacted: single-label names, local
/// suffixes, private/loopback/link-local addresses, and `extra` suffixes.
pub fn is_private_host(url: &Url, extra: &[String]) -> bool {
    match url.host_str().map(|h| h.trim_matches(['[', ']'])) {
        None => true,
        Some(h) => match h.parse::<IpAddr>() {
            Ok(ip) => private_ip(ip),
            Err(_) => private_name(h, extra),
        },
    }
}

fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || first & 0xfe00 == 0xfc00
                || first & 0xffc0 == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| private_ip(v4.into()))
        }
    }
}

fn private_name(host: &str, extra: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    const LOCAL: [&str; 6] = [
        "local",
        "localhost",
        "internal",
        "lan",
        "localdomain",
        "home.arpa",
    ];
    let suffix = |s: &str| host == s || host.ends_with(&format!(".{s}"));
    !host.contains('.')
        || LOCAL.iter().any(|s| suffix(s))
        || extra
            .iter()
            .any(|s| suffix(s.trim_matches('.').to_ascii_lowercase().as_str()))
}

/// Runs one incremental pass: checks up to `opts.limit` due links and
/// records every verdict. Request spacing is the prober's job (see
/// [`HttpProbe`]), since only it sees redirects and fallbacks.
///
/// Connect failures are held until a later HTTP answer (or, at the end of
/// the run, one that answered earlier answering again) proves we are online;
/// the held links are then probed again, so a passing outage cannot strike
/// them. Without that proof they are recorded as `Unknown` (no strike). Every
/// link tried is recorded, so dead hosts cannot stall the rotation.
pub fn check_links(
    store: &mut dyn HealthStore,
    prober: &mut dyn Prober,
    opts: &Options,
    now: Timestamp,
) -> Result<Report, DbsError> {
    let due = store.links_due(&iso_z(now - opts.recheck_after), opts.limit)?;
    let stamp = iso_z(now);
    let mut report = Report::default();
    let mut held: Vec<(DueLink, Url)> = Vec::new();
    let mut errors: Vec<LinkProbe> = Vec::new();
    let mut witness: Option<Url> = None;
    for link in due {
        let (url, probe) = match Url::parse(&link.url) {
            Err(e) => (None, LinkProbe::skipped(&format!("invalid URL: {e}"))),
            Ok(url) if is_private_host(&url, &opts.skip_hosts) => {
                (None, LinkProbe::skipped("private or skipped host"))
            }
            Ok(url) => {
                let probe = prober.probe(&url);
                (Some(url), probe)
            }
        };
        match url {
            Some(url) if probe.connect_failure() => {
                held.push((link, url));
                errors.push(probe);
                continue;
            }
            Some(url) if probe.status.is_some() => {
                errors.clear();
                for (l, u) in held.drain(..) {
                    let again = prober.probe(&u);
                    record(store, &mut report, l, again, &stamp)?;
                }
                witness = Some(url);
            }
            _ => {}
        }
        record(store, &mut report, link, probe, &stamp)?;
    }
    if !held.is_empty() && witness.is_some_and(|u| prober.probe(&u).status.is_some()) {
        errors.clear();
        for (l, u) in held.drain(..) {
            let again = prober.probe(&u);
            record(store, &mut report, l, again, &stamp)?;
        }
    }
    report.aborted_offline = held.len() >= NETWORK_DOWN_AFTER;
    for ((l, _), mut p) in held.into_iter().zip(errors) {
        p.state = LinkState::Unknown;
        p.error = Some("unconfirmed: no HTTP answer from any host to confirm we are online".into());
        record(store, &mut report, l, p, &stamp)?;
    }
    Ok(report)
}

fn record(
    store: &mut dyn HealthStore,
    report: &mut Report,
    link: DueLink,
    probe: LinkProbe,
    stamp: &str,
) -> Result<(), DbsError> {
    let fail_count = store.record_link_check(link.item_id, &link.url, &probe, stamp)?;
    report.checked.push(Checked {
        // Only a definite failure is worth a snapshot; a skipped or
        // inconclusive check must never cause a request.
        needs_snapshot: probe.state == LinkState::Dead
            && fail_count >= STRIKES
            && link.snapshot_path.is_none(),
        item_id: link.item_id,
        url: link.url,
        probe,
        fail_count,
    });
    Ok(())
}

/// Why the connection policy refused a request (never a strike).
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// Looks up a host's addresses (the system resolver, or a test double).
type Lookup = Arc<dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

/// Fails closed on any answer holding a private address: the addresses
/// vetted here are the ones the connection uses, so a DNS answer that
/// changes between lookups cannot slip past a separate preflight check.
fn vet_addrs(host: &str, addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    if addrs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no addresses"));
    }
    if addrs.iter().any(|a| private_ip(a.ip())) {
        let refused = Refused(format!("{host} resolves to a private address"));
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, refused));
    }
    Ok(addrs)
}

struct PolicyResolver(Lookup);

impl Resolve for PolicyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let lookup = Arc::clone(&self.0);
        // The lookup blocks, which is fine: requests here are sequential.
        Box::pin(async move {
            let host = name.as_str();
            let addrs = vet_addrs(host, lookup(host)?)?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn system_lookup(host: &str) -> io::Result<Vec<SocketAddr>> {
    Ok((host, 0).to_socket_addrs()?.collect())
}

/// Real HTTP: HEAD (GET when a server rejects HEAD). Redirects are followed
/// by hand so every hop is policy-checked and spaced by the host it
/// contacts, and DNS answers are vetted at connect time.
pub struct HttpProbe {
    client: Client,
    skip_hosts: Vec<String>,
    gate: HostGate,
}

/// Why a request produced no response.
enum Fail {
    Http(reqwest::Error),
    Refused(String),
}

impl HttpProbe {
    /// `host_gap` is the minimum time between two requests to one host.
    pub fn new(
        timeout: Duration,
        host_gap: Duration,
        skip_hosts: Vec<String>,
    ) -> Result<Self, DbsError> {
        Self::with_lookup(timeout, host_gap, skip_hosts, Arc::new(system_lookup))
    }

    fn with_lookup(
        timeout: Duration,
        host_gap: Duration,
        skip_hosts: Vec<String>,
        lookup: Lookup,
    ) -> Result<Self, DbsError> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .redirect(Policy::none())
            .dns_resolver(Arc::new(PolicyResolver(lookup)))
            .build()
            .map_err(|e| DbsError::Config(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            skip_hosts,
            gate: HostGate {
                gap: host_gap,
                last: HashMap::new(),
            },
        })
    }

    /// GET a page as text, for snapshots. Refuses private and skipped hosts
    /// itself, whatever the caller checked.
    pub fn fetch_html(&mut self, url: &str) -> Result<String, String> {
        let url = Url::parse(url).map_err(|e| e.to_string())?;
        if is_private_host(&url, &self.skip_hosts) {
            return Err("private or skipped host".to_string());
        }
        let resp = self.send(&Method::GET, &url).map_err(fail_text)?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let body = read_capped(resp, MAX_BODY)?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Newest Wayback Machine capture of `url` per its availability API at
    /// `base` (`https://archive.org/`). Sends the URL to a third party.
    pub fn wayback_closest(&mut self, base: &Url, url: &str) -> Option<String> {
        let mut api = base.join("wayback/available").ok()?;
        api.query_pairs_mut().append_pair("url", url);
        let resp = self.send(&Method::GET, &api).ok()?;
        let body = read_capped(resp, MAX_LOOKUP).ok()?;
        let json: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let closest = &json["archived_snapshots"]["closest"];
        if closest["available"].as_bool() != Some(true) {
            return None;
        }
        closest["url"].as_str().map(str::to_string)
    }

    fn throttle(&mut self, url: &Url) -> String {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let wait = self.gate.delay(&host, Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        host
    }

    /// One request, following up to five redirects by hand. The first URL
    /// is the caller's to vet; every later hop is vetted here.
    fn send(&mut self, method: &Method, start: &Url) -> Result<Response, Fail> {
        let mut url = start.clone();
        for hop in 0..=MAX_REDIRECTS {
            if hop > 0 && is_private_host(&url, &self.skip_hosts) {
                return Err(Fail::Refused(
                    "redirect to a private or skipped host".into(),
                ));
            }
            let host = self.throttle(&url);
            let sent = self.client.request(method.clone(), url.clone()).send();
            self.gate.touch(&host, Instant::now());
            let resp = sent.map_err(Fail::Http)?;
            if !resp.status().is_redirection() {
                return Ok(resp);
            }
            let next = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|l| url.join(l).ok());
            let Some(next) = next else {
                return Ok(resp);
            };
            if !matches!(next.scheme(), "http" | "https") {
                return Err(Fail::Refused("redirect to a non-http URL".into()));
            }
            url = next;
        }
        Err(Fail::Refused("too many redirects".into()))
    }
}

/// Reads at most `cap` bytes; a larger body is an error, not a truncation.
fn read_capped(resp: Response, cap: u64) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(resp, cap + 1), &mut body)
        .map_err(|e| e.to_string())?;
    if body.len() as u64 > cap {
        return Err(format!("response larger than {cap} bytes"));
    }
    Ok(body)
}

fn fail_text(f: Fail) -> String {
    match f {
        Fail::Refused(why) => why,
        Fail::Http(e) => e.without_url().to_string(),
    }
}

impl Prober for HttpProbe {
    fn probe(&mut self, url: &Url) -> LinkProbe {
        // Many servers answer HEAD with 4xx/5xx even though GET works.
        let mut result = self.send(&Method::HEAD, url);
        if let Ok(r) = &result {
            if matches!(r.status().as_u16(), 400 | 403 | 405 | 501) {
                result = self.send(&Method::GET, url);
            }
        }
        match result {
            Ok(resp) => LinkProbe::from_status(resp.status().as_u16()),
            Err(Fail::Refused(why)) => LinkProbe::unknown(why),
            Err(Fail::Http(e)) => from_error(e),
        }
    }
}

/// True when the connection policy (not the network) caused the error.
fn refused_by_policy(e: &reqwest::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(c) = cause {
        // `io::Error::source` skips its own payload, so look inside it too.
        let wrapped = c
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(|inner| inner.is::<Refused>());
        if c.is::<Refused>() || wrapped {
            return true;
        }
        cause = c.source();
    }
    false
}

/// True for a failed DNS lookup or TCP connect. TLS failures are also
/// "connect" errors to reqwest, but the host is there. The connector's error
/// type is private, so it is recognised by its message.
fn dns_or_tcp_failure(e: &reqwest::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(c) = cause {
        if matches!(c.to_string().as_str(), "dns error" | "tcp connect error") {
            return true;
        }
        cause = c.source();
    }
    false
}

fn from_error(e: reqwest::Error) -> LinkProbe {
    let state = if dns_or_tcp_failure(&e) && !e.is_timeout() && !refused_by_policy(&e) {
        LinkState::Dead
    } else {
        LinkState::Unknown
    };
    LinkProbe {
        state,
        status: None,
        error: Some(e.without_url().to_string()),
    }
}

#[cfg(test)]
mod tests;
