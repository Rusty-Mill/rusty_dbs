//! Link-rot sentinel: rotating, per-host rate-limited HEAD checks of saved
//! URLs, recorded in `item_health`. Two consecutive definite failures mark an
//! item rotted (the "two-strike rule"); a success clears the streak.
//!
//! Only definite failures (404/410, connect/DNS errors) count as strikes.
//! Auth walls, rate limits, 5xx and timeouts are `Unknown`: they say nothing
//! about the page being gone. Private hosts are never contacted.
//! Standalone: nothing here runs during a backup.
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::{Method, Url};
use serde::Serialize;

use crate::errors::DbsError;
use crate::timeutil::iso_z;

/// Consecutive definite failures that make a link "rotted".
pub const STRIKES: i64 = 2;
/// Consecutive connect failures (no HTTP answer at all) that abort a run:
/// more likely we are offline than that many hosts died.
const NETWORK_DOWN_AFTER: usize = 5;
/// Largest page body read for a snapshot.
const MAX_BODY: u64 = 5 * 1024 * 1024;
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
    /// Minimum gap between two requests to one host.
    pub host_gap: Duration,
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
    /// Stopped early because the network looks down; the held results were
    /// discarded (not recorded) so nothing is struck for our own outage.
    pub aborted_offline: bool,
}

/// Per-host request spacing, driven by an explicit clock.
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

/// Runs one incremental pass: checks up to `opts.limit` due links, spacing
/// requests per host with `sleep`, and records every verdict.
pub fn check_links(
    store: &mut dyn HealthStore,
    prober: &mut dyn Prober,
    opts: &Options,
    now: Timestamp,
    sleep: &mut dyn FnMut(Duration),
) -> Result<Report, DbsError> {
    let due = store.links_due(&iso_z(now - opts.recheck_after), opts.limit)?;
    let stamp = iso_z(now);
    let mut gate = HostGate {
        gap: opts.host_gap,
        last: HashMap::new(),
    };
    let mut report = Report::default();
    let mut held: Vec<(DueLink, LinkProbe)> = Vec::new();
    for link in due {
        let probe = match Url::parse(&link.url) {
            Err(e) => LinkProbe::skipped(&format!("invalid URL: {e}")),
            Ok(url) if is_private_host(&url, &opts.skip_hosts) => {
                LinkProbe::skipped("private or skipped host")
            }
            Ok(url) => {
                let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
                let wait = gate.delay(&host, Instant::now());
                if !wait.is_zero() {
                    sleep(wait);
                }
                let probe = prober.probe(&url);
                gate.touch(&host, Instant::now());
                probe
            }
        };
        if probe.connect_failure() {
            held.push((link, probe));
            if held.len() >= NETWORK_DOWN_AFTER {
                report.aborted_offline = true;
                return Ok(report);
            }
            continue;
        }
        if probe.status.is_some() {
            for (l, p) in held.drain(..) {
                record(store, &mut report, l, p, &stamp)?;
            }
        }
        record(store, &mut report, link, probe, &stamp)?;
    }
    for (l, p) in held {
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
        needs_snapshot: fail_count >= STRIKES && link.snapshot_path.is_none(),
        item_id: link.item_id,
        url: link.url,
        probe,
        fail_count,
    });
    Ok(())
}

/// Real HTTP: HEAD (GET when a server rejects HEAD), redirects followed
/// but never into a private host.
pub struct HttpProbe {
    client: Client,
}

impl HttpProbe {
    pub fn new(timeout: Duration, skip_hosts: Vec<String>) -> Result<Self, DbsError> {
        let policy = Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if is_private_host(attempt.url(), &skip_hosts) {
                attempt.error("redirect to a private host")
            } else {
                attempt.follow()
            }
        });
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .redirect(policy)
            .build()
            .map_err(|e| DbsError::Config(format!("failed to build HTTP client: {e}")))?;
        Ok(Self { client })
    }

    /// GET a page as text (capped at 5 MiB), for snapshots.
    pub fn fetch_html(&self, url: &str) -> Result<String, String> {
        let resp = self.client.get(url).send().map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(resp, MAX_BODY), &mut body)
            .map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Newest Wayback Machine capture of `url` per its availability API at
    /// `base` (`https://archive.org/`). Sends the URL to a third party.
    pub fn wayback_closest(&self, base: &Url, url: &str) -> Option<String> {
        let mut api = base.join("wayback/available").ok()?;
        api.query_pairs_mut().append_pair("url", url);
        let body = self.client.get(api).send().ok()?.text().ok()?;
        let json: serde_json::Value = serde_json::from_str(&body).ok()?;
        let closest = &json["archived_snapshots"]["closest"];
        if closest["available"].as_bool() != Some(true) {
            return None;
        }
        closest["url"].as_str().map(str::to_string)
    }

    fn send(&self, method: Method, url: &Url) -> Result<u16, reqwest::Error> {
        let resp = self.client.request(method, url.clone()).send()?;
        Ok(resp.status().as_u16())
    }
}

impl Prober for HttpProbe {
    fn probe(&mut self, url: &Url) -> LinkProbe {
        // Many servers answer HEAD with 4xx/5xx even though GET works.
        let result = match self.send(Method::HEAD, url) {
            Ok(400 | 403 | 405 | 501) => self.send(Method::GET, url),
            other => other,
        };
        match result {
            Ok(status) => LinkProbe::from_status(status),
            Err(e) => from_error(e),
        }
    }
}

fn from_error(e: reqwest::Error) -> LinkProbe {
    let state = if e.is_connect() && !e.is_timeout() {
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
