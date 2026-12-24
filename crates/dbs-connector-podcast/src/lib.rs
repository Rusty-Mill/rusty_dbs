//! Podcast / generic feed connector: backs up entries from RSS, Atom
//! and JSON Feed sources you list (issue #93, generalised by card
//! #1978). Mirrors `dbs.connectors.podcast` in
//! baileyrd/Daily-Backup-System. Any feed works, not only podcasts;
//! an entry without an enclosure is simply an item with no media.
//!
//! The source of truth is a plain list of feed URLs — the one format
//! every podcast app can export and no service can take away. Feeds
//! come from the `feeds` config list and/or an OPML file
//! (`opml_path`, the standard subscription-export format), merged and
//! deduplicated.
//!
//! Episode metadata is always stored (title, show notes, publish
//! date, enclosure URL as a `MediaRef`); `download_audio = true`
//! additionally downloads each enclosure into this source's download
//! folder. Audio is written to disk and referenced — never inlined
//! into the DB — because episodes are routinely 50-100 MB. Downloads
//! are idempotent (an existing non-empty file is skipped) and
//! best-effort (a dead enclosure never fails the run).
//!
//! Deletion detection is deliberately **disabled**: a podcast feed is
//! a rolling window over the newest N episodes, so an episode leaving
//! the feed is ordinary aging, not a deletion — sweeping against a
//! feed enumeration would eventually soft-delete every old episode
//! we backed up. Hence `supports_full_enumeration = false` and no
//! [`ReconcileMarker`][dbs_core::ReconcileMarker], ever; what this
//! connector has stored, it keeps. Incremental sync is
//! HTTP-level: the cursor keeps each feed's `ETag`/`Last-Modified`
//! (sent as a conditional GET; a 304 yields nothing, and `download_audio`
//! turns it off so failed downloads retry) and the ids of its last window.
//! A new window sharing no id with the last means the feed rolled past
//! us, so the run warns of a possible gap (stderr and checkpoint note).
//! Private, token-bearing feed URLs belong in the `PODCAST_PRIVATE_FEEDS`
//! secret: they never reach logs, errors or the cursor (ids are
//! stored as fingerprints).
//!
//! One broken feed of many is logged and skipped so the healthy feeds
//! still make progress; only when *every* feed fails does the run
//! fail.
//!
//! Reachable from a real `dbs backup podcast` run since #164's
//! `dbs-connector-podcast` subprocess binary, whose `configure()` (via
//! #166/ADR-0002) reads `feeds` from a real source's config. Tested
//! directly against the `Connector` trait and fixture HTTP responses.

use dbs_connector_support::{step_fetch, Step};
use dbs_core::export_profile::ExportProfile;
use dbs_core::parse_iso;
use dbs_core::{
    BackupItem, Capabilities, Checkpoint, Connector, ConnectorError, Cursor, FetchEvent, ItemKind,
    ManagedHttpClient, MediaRef, RunContext,
};
use jiff::Timestamp;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

const ATOM_NS: &str = "http://www.w3.org/2005/Atom";
const ITUNES_NS: &str = "http://www.itunes.com/dtds/podcast-1.0.dtd";

#[derive(Debug, Clone, Default)]
pub struct PodcastConfig {
    /// RSS/Atom feed URLs to back up.
    pub feeds: Vec<String>,
    /// Path to an OPML subscription export; its feed URLs are merged
    /// with `feeds` (deduplicated).
    pub opml_path: Option<String>,
    /// Also download each episode's enclosure into this source's
    /// download folder (referenced, never inlined into the DB).
    pub download_audio: bool,
    /// Per-feed cap on episodes handled per run (0 = no cap).
    pub max_episodes_per_feed: u32,
}

/// Secret holding extra private feed URLs (whitespace or comma
/// separated) — for token-bearing URLs that must not sit in the config
/// file. A fixed name because the host filters secrets by the
/// handshake's `secret_keys`, which is written before `configure` runs.
pub const PRIVATE_FEEDS_KEY: &str = "PODCAST_PRIVATE_FEEDS";

/// A feed to read; `private` URLs are redacted wherever they'd be shown.
#[derive(Debug, Clone, PartialEq)]
struct FeedRef {
    url: String,
    private: bool,
}

impl FeedRef {
    /// What logs, notes and stored items may show.
    fn label(&self) -> String {
        if !self.private {
            return self.url.clone();
        }
        match reqwest::Url::parse(&self.url) {
            Ok(u) => format!("{}://{}/…", u.scheme(), u.host_str().unwrap_or("?")),
            Err(_) => "private feed".to_string(),
        }
    }

    /// What the cursor stores for an entry id: opaque for private feeds
    /// (ids and enclosure URLs there may carry tokens), equal iff the
    /// ids are.
    fn fingerprint(&self, guid: &str) -> String {
        if self.private {
            feed_ns(guid)
        } else {
            guid.to_string()
        }
    }
}

/// What the previous run learned about one feed.
#[derive(Debug, Clone, Default, PartialEq)]
struct FeedState {
    etag: Option<String>,
    last_modified: Option<String>,
    /// Guids of the last-seen window (its length is the feed's depth).
    guids: Vec<String>,
}

impl FeedState {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "etag": self.etag,
            "last_modified": self.last_modified,
            "guids": self.guids,
        })
    }

    fn from_json(v: &serde_json::Value) -> Self {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        Self {
            etag: text("etag"),
            last_modified: text("last_modified"),
            guids: v
                .get("guids")
                .and_then(|g| g.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|g| g.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

type FeedStates = BTreeMap<String, FeedState>;

fn load_states(cursor: Option<&Cursor>) -> FeedStates {
    cursor
        .and_then(|c| c.value.get("feeds"))
        .and_then(|f| f.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), FeedState::from_json(v)))
                .collect()
        })
        .unwrap_or_default()
}

fn states_json(states: &FeedStates) -> serde_json::Value {
    states
        .iter()
        .map(|(k, v)| (k.clone(), v.to_json()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// A feed is a rolling window: when the new window shares no guid
/// with the last one, entries published in between may be gone.
/// Returns `(previous depth, current depth)` in that case.
fn possible_gap(prior: &[String], current: &[String]) -> Option<(usize, usize)> {
    if prior.is_empty() || current.is_empty() {
        return None;
    }
    let seen: HashSet<&str> = prior.iter().map(String::as_str).collect();
    (!current.iter().any(|g| seen.contains(g.as_str()))).then_some((prior.len(), current.len()))
}

/// Outcome of one conditional GET.
enum Fetched {
    NotModified,
    Fresh {
        show: Option<String>,
        episodes: Vec<Episode>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

pub struct PodcastConnector {
    config: PodcastConfig,
    secret_keys: Vec<String>,
    item_kinds: Vec<ItemKind>,
}

impl PodcastConnector {
    pub fn new(config: PodcastConfig) -> Self {
        Self {
            secret_keys: vec![PRIVATE_FEEDS_KEY.to_string()],
            config,
            item_kinds: vec![ItemKind {
                name: "episode".to_string(),
                display_name: "Episode".to_string(),
                description: String::new(),
            }],
        }
    }

    /// `feeds` + the OPML file's outlines + private feeds from the
    /// secret, deduplicated, order-preserving.
    fn resolve_feeds(&self, secrets: &dbs_core::Secrets) -> Result<Vec<FeedRef>, ConnectorError> {
        let mut urls: Vec<FeedRef> = self
            .config
            .feeds
            .iter()
            .map(|u| FeedRef {
                url: u.trim().to_string(),
                private: false,
            })
            .collect();
        if let Some(path) = &self.config.opml_path {
            urls.extend(read_opml(path)?.into_iter().map(|url| FeedRef {
                url,
                private: false,
            }));
        }
        if let Some(raw) = secrets.get_optional(PRIVATE_FEEDS_KEY, None)? {
            urls.extend(
                raw.split(|c: char| c.is_whitespace() || c == ',')
                    .filter(|u| !u.is_empty())
                    .map(|u| FeedRef {
                        url: u.to_string(),
                        private: true,
                    }),
            );
        }
        let mut seen = HashSet::new();
        let out: Vec<FeedRef> = urls
            .into_iter()
            .filter(|f| !f.url.is_empty() && seen.insert(f.url.clone()))
            .collect();
        if out.is_empty() {
            return Err(ConnectorError::Config(format!(
                "the feed connector needs at least one feed: set `feeds`, `opml_path` and/or \
                 the {PRIVATE_FEEDS_KEY} secret"
            )));
        }
        Ok(out)
    }

    /// Conditionally fetch and parse one feed. Any failure here —
    /// network or parse — is the caller's to log and skip; a single bad
    /// feed must never abort the whole run.
    fn fetch_feed(
        &self,
        http: &RefCell<ManagedHttpClient>,
        feed: &FeedRef,
        prior: Option<&FeedState>,
    ) -> Result<Fetched, ConnectorError> {
        use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
        let response = http
            .borrow_mut()
            .request(reqwest::Method::GET, &feed.url, |b| {
                let b = match prior.and_then(|p| p.etag.as_deref()) {
                    Some(etag) => b.header(IF_NONE_MATCH, etag),
                    None => b,
                };
                match prior.and_then(|p| p.last_modified.as_deref()) {
                    Some(lm) => b.header(IF_MODIFIED_SINCE, lm),
                    None => b,
                }
            })
            .map_err(|e| classify_feed_error(e, feed))?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(Fetched::NotModified);
        }
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (etag, last_modified) = (header(ETAG), header(LAST_MODIFIED));
        let text = response
            .text()
            .map_err(|e| ConnectorError::Transient(format!("invalid feed response: {e}")))?;
        let (show, episodes) = parse_feed(&text)
            .map_err(|e| ConnectorError::Transient(format!("feed did not parse: {e}")))?;
        Ok(Fetched::Fresh {
            show,
            episodes,
            etag,
            last_modified,
        })
    }

    fn to_item(
        &self,
        http: &RefCell<ManagedHttpClient>,
        download_dir: Option<&PathBuf>,
        feed_url: &str,
        ns: &str,
        show_title: Option<&str>,
        ep: &Episode,
    ) -> Option<BackupItem> {
        let raw = serde_json::json!({
            "guid": ep.guid,
            "title": ep.title,
            "link": ep.link,
            "description": ep.description,
            "published": ep.published,
            "enclosure_url": ep.enclosure_url,
            "enclosure_type": ep.enclosure_type,
            "enclosure_length": ep.enclosure_length,
            "itunes_duration": ep.itunes_duration,
            "itunes_episode": ep.itunes_episode,
            "feed_url": feed_url,
            "show_title": show_title,
        });
        let mut media = Vec::new();
        if let Some(enclosure) = &ep.enclosure_url {
            let local = if self.config.download_audio {
                download_enclosure(http, download_dir, show_title, ep, enclosure)
            } else {
                None
            };
            let filename = local
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string());
            let url = local
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| enclosure.clone());
            media.push(MediaRef {
                url,
                kind: "audio".to_string(),
                filename,
                mime: ep.enclosure_type.clone(),
                data: None,
            });
        }
        let mut item = BackupItem::new(format!("{ns}:{}", ep.guid), "episode", raw).ok()?;
        item.title = ep.title.clone();
        item.url = ep.link.clone().or_else(|| ep.enclosure_url.clone());
        item.body = ep.description.clone();
        item.tags = show_title.map(|s| vec![s.to_string()]).unwrap_or_default();
        item.created_at = ep.published;
        item.media = media;
        Some(item)
    }
}

/// The `xmlUrl` of every outline in an OPML subscription export.
fn read_opml(path: &str) -> Result<Vec<String>, ConnectorError> {
    if !std::path::Path::new(path).exists() {
        return Err(ConnectorError::Config(format!(
            "OPML file not found: {path}"
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| ConnectorError::Config(format!("OPML file {path} could not be read: {e}")))?;
    let doc = roxmltree::Document::parse(&text)
        .map_err(|e| ConnectorError::Config(format!("OPML file {path} is not valid XML: {e}")))?;
    Ok(doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "outline")
        .filter_map(|n| n.attribute("xmlUrl"))
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect())
}

/// Idempotent (existing non-empty file wins) and best-effort — a dead
/// enclosure must never fail the backup run.
fn download_enclosure(
    http: &RefCell<ManagedHttpClient>,
    download_dir: Option<&PathBuf>,
    show_title: Option<&str>,
    ep: &Episode,
    url: &str,
) -> Option<PathBuf> {
    let Some(download_dir) = download_dir else {
        eprintln!("podcast: no download_dir; skipping audio download");
        return None;
    };
    let folder = download_dir.join(slug(show_title.unwrap_or("podcast")));
    let target = folder.join(audio_filename(ep, url));
    if target.exists() && target.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Some(target);
    }
    // Enclosure URLs of private feeds carry tokens: never print them whole.
    let feed = FeedRef {
        url: url.to_string(),
        private: true,
    };
    let shown = feed.label();
    let response = match http.borrow_mut().get(url) {
        Ok(r) => r,
        Err(e) => {
            let e = classify_feed_error(e, &feed);
            eprintln!("podcast: audio download failed for {shown}: {e}");
            return None;
        }
    };
    let bytes = match response.bytes() {
        Ok(b) => b,
        Err(e) => {
            let e = e.without_url();
            eprintln!("podcast: audio download failed for {shown}: {e}");
            return None;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&folder) {
        eprintln!("podcast: audio download failed for {shown}: {e}");
        return None;
    }
    if let Err(e) = std::fs::write(&target, &bytes) {
        eprintln!("podcast: audio download failed for {shown}: {e}");
        return None;
    }
    Some(target)
}

#[derive(Debug, Clone, Default)]
struct Episode {
    guid: String,
    title: Option<String>,
    link: Option<String>,
    description: Option<String>,
    published: Option<Timestamp>,
    enclosure_url: Option<String>,
    enclosure_type: Option<String>,
    enclosure_length: Option<String>,
    itunes_duration: Option<String>,
    itunes_episode: Option<String>,
}

#[derive(Debug)]
enum ParseFeedError {
    Xml(roxmltree::Error),
    Json(String),
    NotRssOrAtom(String),
}

impl std::fmt::Display for ParseFeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Xml(e) => write!(f, "{e}"),
            Self::Json(e) => write!(f, "invalid JSON Feed: {e}"),
            Self::NotRssOrAtom(tag) => write!(f, "not an RSS or Atom feed (root <{tag}>)"),
        }
    }
}

/// Pure; what the tests assert on directly.
fn parse_feed(text: &str) -> Result<(Option<String>, Vec<Episode>), ParseFeedError> {
    if text.trim_start().starts_with('{') {
        return parse_json_feed(text);
    }
    let doc = roxmltree::Document::parse(text).map_err(ParseFeedError::Xml)?;
    let root = doc.root_element();
    if root.tag_name().name() == "feed" && root.tag_name().namespace() == Some(ATOM_NS) {
        return Ok(parse_atom(root));
    }
    if root.tag_name().name() == "rss" {
        let channel = root
            .children()
            .find(|c| c.is_element() && c.tag_name().name() == "channel");
        if let Some(channel) = channel {
            return Ok(parse_rss(channel));
        }
    }
    Err(ParseFeedError::NotRssOrAtom(
        root.tag_name().name().to_string(),
    ))
}

/// JSON Feed 1.x (jsonfeed.org): `items[]` with `id`, `url`,
/// `content_html`/`content_text`, `date_published` and the first
/// `attachments[]` entry playing the enclosure.
fn parse_json_feed(text: &str) -> Result<(Option<String>, Vec<Episode>), ParseFeedError> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| ParseFeedError::Json(e.to_string()))?;
    let version = v.get("version").and_then(|x| x.as_str()).unwrap_or("");
    if !version.starts_with("https://jsonfeed.org/version/") {
        return Err(ParseFeedError::NotRssOrAtom("json".to_string()));
    }
    let s = |n: &serde_json::Value, k: &str| {
        n.get(k)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(str::to_string)
    };
    let items = v
        .get("items")
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default();
    let episodes = items
        .iter()
        .filter_map(|item| {
            let att = item.get("attachments").and_then(|a| a.get(0));
            let enclosure_url = att.and_then(|a| s(a, "url"));
            let link = s(item, "url");
            let guid = s(item, "id")
                .or_else(|| enclosure_url.clone())
                .or_else(|| link.clone())?;
            Some(Episode {
                guid,
                title: s(item, "title"),
                link,
                description: s(item, "content_html")
                    .or_else(|| s(item, "content_text"))
                    .or_else(|| s(item, "summary")),
                published: s(item, "date_published").and_then(|d| parse_iso(Some(&d))),
                enclosure_url,
                enclosure_type: att.and_then(|a| s(a, "mime_type")),
                enclosure_length: att
                    .and_then(|a| a.get("size_in_bytes"))
                    .map(|n| n.to_string()),
                itunes_duration: att
                    .and_then(|a| a.get("duration_in_seconds"))
                    .map(|n| n.to_string()),
                itunes_episode: None,
            })
        })
        .collect();
    Ok((s(&v, "title"), episodes))
}

fn parse_rss(channel: roxmltree::Node) -> (Option<String>, Vec<Episode>) {
    let show = direct_text(channel, None, "title");
    let mut episodes = Vec::new();
    for item in channel.children().filter(|c| {
        c.is_element() && c.tag_name().name() == "item" && c.tag_name().namespace().is_none()
    }) {
        let enclosure = item.children().find(|c| {
            c.is_element()
                && c.tag_name().name() == "enclosure"
                && c.tag_name().namespace().is_none()
        });
        let enclosure_url = enclosure
            .and_then(|e| e.attribute("url"))
            .map(str::to_string);
        let Some(guid) = direct_text(item, None, "guid")
            .or_else(|| enclosure_url.clone())
            .or_else(|| direct_text(item, None, "link"))
        else {
            continue; // nothing stable to identify the episode by
        };
        episodes.push(Episode {
            guid,
            title: direct_text(item, None, "title"),
            link: direct_text(item, None, "link"),
            description: direct_text(item, None, "description")
                .or_else(|| direct_text(item, Some(ITUNES_NS), "summary")),
            published: direct_text(item, None, "pubDate").and_then(|s| parse_pub_date(&s)),
            enclosure_url,
            enclosure_type: enclosure
                .and_then(|e| e.attribute("type"))
                .map(str::to_string),
            enclosure_length: enclosure
                .and_then(|e| e.attribute("length"))
                .map(str::to_string),
            itunes_duration: direct_text(item, Some(ITUNES_NS), "duration"),
            itunes_episode: direct_text(item, Some(ITUNES_NS), "episode"),
        });
    }
    (show, episodes)
}

fn parse_atom(feed: roxmltree::Node) -> (Option<String>, Vec<Episode>) {
    let show = direct_text(feed, Some(ATOM_NS), "title");
    let mut episodes = Vec::new();
    for entry in feed.children().filter(|c| {
        c.is_element()
            && c.tag_name().name() == "entry"
            && c.tag_name().namespace() == Some(ATOM_NS)
    }) {
        let mut link = None;
        let mut enclosure_url = None;
        let mut enclosure_type = None;
        for ln in entry.children().filter(|c| {
            c.is_element()
                && c.tag_name().name() == "link"
                && c.tag_name().namespace() == Some(ATOM_NS)
        }) {
            if ln.attribute("rel") == Some("enclosure") {
                enclosure_url = ln.attribute("href").map(str::to_string);
                enclosure_type = ln.attribute("type").map(str::to_string);
            } else if link.is_none() {
                link = ln.attribute("href").map(str::to_string);
            }
        }
        let Some(guid) = direct_text(entry, Some(ATOM_NS), "id")
            .or_else(|| enclosure_url.clone())
            .or_else(|| link.clone())
        else {
            continue;
        };
        let published = direct_text(entry, Some(ATOM_NS), "published")
            .or_else(|| direct_text(entry, Some(ATOM_NS), "updated"));
        episodes.push(Episode {
            guid,
            title: direct_text(entry, Some(ATOM_NS), "title"),
            link,
            description: direct_text(entry, Some(ATOM_NS), "summary")
                .or_else(|| direct_text(entry, Some(ATOM_NS), "content")),
            published: published.and_then(|s| parse_iso(Some(&s))),
            enclosure_url,
            enclosure_type,
            enclosure_length: None,
            itunes_duration: direct_text(entry, Some(ITUNES_NS), "duration"),
            itunes_episode: direct_text(entry, Some(ITUNES_NS), "episode"),
        });
    }
    (show, episodes)
}

/// The first direct child element named `name` in namespace `ns`
/// (`None` for no namespace), its text trimmed — `None` if missing or
/// empty, mirroring the reference's `_text` helper.
fn direct_text(node: roxmltree::Node, ns: Option<&str>, name: &str) -> Option<String> {
    let child = node.children().find(|c| {
        c.is_element() && c.tag_name().name() == name && c.tag_name().namespace() == ns
    })?;
    let text: String = child.children().filter_map(|t| t.text()).collect();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// RFC 2822 (the common `pubDate` format) with an ISO-8601 fallback —
/// some feeds put ISO stamps in `pubDate` despite the spec.
fn parse_pub_date(value: &str) -> Option<Timestamp> {
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = jiff::fmt::rfc2822::parse(value) {
        return Some(dt.timestamp());
    }
    parse_iso(Some(value))
}

/// A stable short per-feed namespace so guids can't collide across
/// feeds. Not required to match the reference's SHA-1-based value bit
/// for bit — these are two independent datastores — only to be
/// stable and distinct per URL.
fn feed_ns(feed_url: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    feed_url.hash(&mut hasher);
    format!("{:016x}", hasher.finish())[..12].to_string()
}

fn slug(name: &str) -> String {
    let mut result = String::new();
    let mut last_was_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            result.push(c);
            last_was_dash = false;
        } else if !last_was_dash {
            result.push('-');
            last_was_dash = true;
        }
    }
    let trimmed = result.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "podcast".to_string()
    } else {
        trimmed.to_string()
    }
}

fn audio_filename(ep: &Episode, url: &str) -> String {
    let base_src = ep
        .title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&ep.guid);
    let base: String = slug(base_src).chars().take(120).collect();
    let tail = url.split('?').next().unwrap_or(url);
    let tail = tail.rsplit('/').next().unwrap_or(tail);
    let ext = match tail.rfind('.') {
        Some(idx) => format!(".{}", &tail[idx + 1..]),
        None => ".mp3".to_string(),
    };
    format!("{base}{ext}")
}

/// 5xx/timeouts already surface as `Transient`/`RateLimited` from the
/// managed client after its retries; a 4xx here is just this feed's
/// problem, not a fatal auth error — feeds are public and this
/// connector has no token to reject.
///
/// Errors may embed the request URL — original, normalized or
/// redirected — so a private feed's diagnostics carry no URL at all.
fn classify_feed_error(e: dbs_core::HttpError, feed: &FeedRef) -> ConnectorError {
    match e {
        dbs_core::HttpError::Exhausted(inner) if feed.private => match inner {
            ConnectorError::RateLimited(_) => {
                ConnectorError::RateLimited("private feed rate limited".to_string())
            }
            _ => ConnectorError::Transient("private feed request failed".to_string()),
        },
        dbs_core::HttpError::Exhausted(inner) => inner,
        dbs_core::HttpError::Status { error, .. } => match error.status().map(|s| s.as_u16()) {
            Some(status) => ConnectorError::Transient(format!("feed error {status}")),
            None if feed.private => {
                ConnectorError::Transient("private feed request failed".to_string())
            }
            None => ConnectorError::Transient(error.to_string()),
        },
        too_large @ dbs_core::HttpError::TooLarge { .. } => {
            ConnectorError::Transient(too_large.to_string())
        }
    }
}

fn string_list(v: &serde_json::Value, key: &str) -> Result<Vec<String>, ConnectorError> {
    let arr = v.as_array().ok_or_else(|| {
        ConnectorError::Config(format!(
            "sources.<name>.{key} must be an array of strings, got {v}"
        ))
    })?;
    arr.iter()
        .map(|f| {
            f.as_str().map(str::to_string).ok_or_else(|| {
                ConnectorError::Config(format!(
                    "sources.<name>.{key} entries must be strings, got {f}"
                ))
            })
        })
        .collect()
}

fn opt_str(v: &serde_json::Value, key: &str) -> Result<String, ConnectorError> {
    v.as_str().map(str::to_string).ok_or_else(|| {
        ConnectorError::Config(format!("sources.<name>.{key} must be a string, got {v}"))
    })
}

impl Connector for PodcastConnector {
    fn type_name(&self) -> &str {
        "podcast"
    }

    fn display_name(&self) -> &str {
        "Feeds & podcasts (RSS/Atom/JSON)"
    }

    fn description(&self) -> &str {
        "Backs up entries from RSS, Atom and JSON Feed sources (podcasts, blogs, any feed) and \
         OPML exports, with conditional GETs."
    }

    fn setup_hint(&self) -> &str {
        "List feed URLs under `feeds`, or point `opml_path` at a subscription export. Feeds whose \
         URL contains a token go in the PODCAST_PRIVATE_FEEDS secret (API keys page / .env)."
    }

    fn secret_keys(&self) -> &[String] {
        &self.secret_keys
    }

    fn wants_managed_http(&self) -> bool {
        true
    }

    fn item_kinds(&self) -> &[ItemKind] {
        &self.item_kinds
    }

    fn export_profile(&self) -> Option<ExportProfile> {
        Some(ExportProfile {
            group_by: vec!["feed_title".to_string()],
            body_from: vec!["summary".to_string()],
            ..Default::default()
        })
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // Conditional GET: an unchanged feed costs one 304.
            supports_incremental: true,
            // Rolling windows — never sweep (see module docstring).
            supports_full_enumeration: false,
            supports_native_deletes: false,
            produces_media: true,
            media_inline: false,
            items_mutable: true, // show notes get edited upstream
            requires_auth: false,
            supports_rate_limit_backoff: true,
            paginated: false,
            ..Capabilities::default()
        }
    }

    fn config_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "feeds": {
                    "type": "array",
                    "items": {"type": "string"},
                    "default": [],
                    "description": "RSS/Atom/JSON Feed URLs to back up."
                },
                "opml_path": {
                    "type": "string",
                    "description": "OPML subscription export; its feeds are merged with `feeds`."
                },
                "download_audio": {
                    "type": "boolean",
                    "default": false,
                    "description": "Also download each enclosure into the source's download folder."
                },
                "max_episodes_per_feed": {
                    "type": "integer",
                    "default": 0,
                    "description": "Per-feed cap on entries handled per run (0 = no cap)."
                }
            }
        })
    }

    /// Reads `feeds` from this source's `[sources.NAME]` config
    /// (ADR-0002) — unlike every other connector wired up so far, this
    /// one has no separate "host" field at all; the feed URL list *is*
    /// the entire input, so without this there is nothing to back up.
    fn configure(
        &mut self,
        options: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Result<(), ConnectorError> {
        if let Some(v) = options.get("feeds") {
            self.config.feeds = string_list(v, "feeds")?;
        }
        if let Some(v) = options.get("opml_path") {
            self.config.opml_path = Some(opt_str(v, "opml_path")?);
        }
        if let Some(v) = options.get("download_audio") {
            self.config.download_audio = v.as_bool().ok_or_else(|| {
                ConnectorError::Config(format!(
                    "sources.<name>.download_audio must be a boolean, got {v}"
                ))
            })?;
        }
        if let Some(v) = options.get("max_episodes_per_feed") {
            self.config.max_episodes_per_feed = v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| {
                    ConnectorError::Config(format!(
                        "sources.<name>.max_episodes_per_feed must be a non-negative integer, got {v}"
                    ))
                })?;
        }
        Ok(())
    }

    fn fetch<'a>(
        &'a mut self,
        ctx: &'a RunContext,
    ) -> Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + 'a> {
        let mut out = Vec::new();

        let Some(http) = ctx.http.as_ref() else {
            out.push(Err(ConnectorError::Config(
                "Podcast connector requires managed HTTP".to_string(),
            )));
            return Box::new(out.into_iter());
        };
        let feeds = match self.resolve_feeds(&ctx.secrets) {
            Ok(f) => f,
            Err(e) => {
                out.push(Err(e));
                return Box::new(out.into_iter());
            }
        };

        let mut feeds = feeds.into_iter();
        let mut failures: Vec<String> = Vec::new();
        let mut done = 0usize;
        let mut stage = Stage::NextFeed;
        let this = &*self;
        // History is kept even on a forced re-read (a feed that fails keeps its
        // window); validators and gap checks are what a force ignores.
        let forced = ctx.full_refresh;
        // A conditional skip would also skip retrying failed enclosure downloads.
        let conditional = !forced && !this.config.download_audio;
        let mut states = load_states(ctx.cursor.as_ref());

        // One step = one feed request, or one episode (which may download
        // its audio). Each episode reaches the host before the next one's
        // download starts, and each feed's checkpoint before the next feed
        // is requested.
        step_fetch(
            move |out| match std::mem::replace(&mut stage, Stage::NextFeed) {
                Stage::NextFeed => {
                    let Some(feed) = feeds.next() else {
                        if !failures.is_empty() && done == 0 {
                            out.push_back(Err(ConnectorError::Transient(format!(
                                "podcast: every feed failed ({}): {}",
                                failures.len(),
                                failures.join(", ")
                            ))));
                        }
                        return Step::Done;
                    };
                    let ns = feed_ns(&feed.url);
                    let prior = states.get(&ns).cloned();
                    let request_prior = prior.as_ref().filter(|_| conditional);
                    match this.fetch_feed(http, &feed, request_prior) {
                        Ok(Fetched::NotModified) => {
                            stage = Stage::Episodes(FeedWalk {
                                ns,
                                label: feed.label(),
                                show_title: None,
                                episodes: Vec::new().into_iter(),
                                state: prior.unwrap_or_default(),
                                note: "unchanged (304)".to_string(),
                            });
                        }
                        Ok(Fetched::Fresh {
                            show,
                            episodes,
                            etag,
                            last_modified,
                        }) => {
                            let label = feed.label();
                            let state = FeedState {
                                etag,
                                last_modified,
                                guids: episodes.iter().map(|e| feed.fingerprint(&e.guid)).collect(),
                            };
                            let mut note = format!("after {}", show.as_deref().unwrap_or(&label));
                            let gap = prior
                                .as_ref()
                                .filter(|_| !forced)
                                .and_then(|p| possible_gap(&p.guids, &state.guids));
                            if let Some((was, now)) = gap {
                                let warn = format!(
                                    "WARNING possible gap: none of the {was} entries seen last run are in the \
                                     current {now}-entry window; entries may have been missed"
                                );
                                eprintln!("podcast: feed {label}: {warn}");
                                note = format!("{note}; {warn}");
                            }
                            let episodes: Vec<Episode> = if this.config.max_episodes_per_feed > 0 {
                                episodes
                                    .into_iter()
                                    .take(this.config.max_episodes_per_feed as usize)
                                    .collect()
                            } else {
                                episodes
                            };
                            stage = Stage::Episodes(FeedWalk {
                                ns,
                                label,
                                show_title: show,
                                episodes: episodes.into_iter(),
                                state,
                                note,
                            });
                        }
                        // A broken feed is logged and skipped, never fatal on its own.
                        Err(e) => {
                            let label = feed.label();
                            eprintln!("podcast: feed {label} failed: {e}");
                            failures.push(label);
                        }
                    }
                    Step::More
                }
                Stage::Episodes(mut walk) => {
                    let Some(ep) = walk.episodes.next() else {
                        done += 1;
                        // State is committed only once the feed's entries all
                        // reached the host, so an interrupted run re-reads it.
                        states.insert(walk.ns, walk.state);
                        out.push_back(Ok(FetchEvent::Checkpoint(Checkpoint {
                            cursor: Cursor {
                                value: serde_json::json!({
                                    "feeds_done": done,
                                    "feeds": states_json(&states),
                                }),
                            },
                            note: walk.note,
                        })));
                        return Step::More;
                    };
                    if let Some(item) = this.to_item(
                        http,
                        ctx.download_dir.as_ref(),
                        &walk.label,
                        &walk.ns,
                        walk.show_title.as_deref(),
                        &ep,
                    ) {
                        out.push_back(Ok(FetchEvent::Item(item)));
                    }
                    stage = Stage::Episodes(walk);
                    Step::More
                }
            },
        )
    }
}

/// One fetched feed whose episodes are still being turned into items.
struct FeedWalk {
    /// Redacted for private feeds.
    label: String,
    ns: String,
    show_title: Option<String>,
    episodes: std::vec::IntoIter<Episode>,
    /// Committed to the cursor once the walk completes.
    state: FeedState,
    note: String,
}

/// Where a fetch is in its run.
enum Stage {
    /// Request the next feed, or finish if none remain.
    NextFeed,
    /// Turn the current feed's next episode into an item; once none
    /// remain, checkpoint the feed.
    Episodes(FeedWalk),
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbs_core::Secrets;
    use std::collections::HashMap;

    fn ctx_with(http: ManagedHttpClient, download_dir: Option<PathBuf>) -> RunContext {
        RunContext {
            source_id: 1,
            source_name: "podcast".to_string(),
            cursor: None,
            since: None,
            secrets: Secrets::new(HashMap::new(), vec![PRIVATE_FEEDS_KEY.to_string()]),
            run_id: 1,
            mode: "incremental".to_string(),
            full_refresh: false,
            limit: None,
            store_media: false,
            max_media_bytes: 0,
            download_dir,
            items_failed: 0,
            cancel: None,
            http: Some(RefCell::new(http)),
        }
    }

    fn no_sleep_client() -> ManagedHttpClient {
        ManagedHttpClient::with_sleep(reqwest::blocking::Client::new(), |_| {})
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dbs-connector-podcast-test-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const RSS_FEED: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>A Show</title>
    <item>
      <guid>ep-1</guid>
      <title>Episode One</title>
      <link>https://example.com/ep1</link>
      <description>Show notes for episode one</description>
      <pubDate>Wed, 01 Jun 2024 12:00:00 +0000</pubDate>
      <enclosure url="https://example.com/ep1.mp3" type="audio/mpeg" length="12345"/>
      <itunes:duration>30:00</itunes:duration>
      <itunes:episode>1</itunes:episode>
    </item>
  </channel>
</rss>"#;

    const ATOM_FEED: &str = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>An Atom Show</title>
  <entry>
    <id>atom-ep-1</id>
    <title>Atom Episode One</title>
    <link href="https://example.com/atom-ep1"/>
    <link rel="enclosure" href="https://example.com/atom-ep1.mp3" type="audio/mpeg"/>
    <summary>Atom show notes</summary>
    <published>2024-06-01T12:00:00Z</published>
  </entry>
</feed>"#;

    fn events(
        iter: Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + '_>,
    ) -> Vec<Result<FetchEvent, ConnectorError>> {
        iter.collect()
    }

    #[test]
    fn configure_applies_a_feeds_array_from_options() {
        let mut connector = PodcastConnector::new(PodcastConfig::default());
        assert!(connector.config.feeds.is_empty());
        let options = HashMap::from([(
            "feeds".to_string(),
            serde_json::json!(["https://example.com/a.xml", "https://example.com/b.xml"]),
        )]);
        connector.configure(&options).unwrap();
        assert_eq!(
            connector.config.feeds,
            vec![
                "https://example.com/a.xml".to_string(),
                "https://example.com/b.xml".to_string(),
            ]
        );
    }

    #[test]
    fn configure_rejects_a_non_array_feeds_value() {
        let mut connector = PodcastConnector::new(PodcastConfig::default());
        let options = HashMap::from([("feeds".to_string(), serde_json::json!("not-an-array"))]);
        let err = connector.configure(&options).unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)));
    }

    #[test]
    fn configure_rejects_a_feeds_array_with_a_non_string_entry() {
        let mut connector = PodcastConnector::new(PodcastConfig::default());
        let options = HashMap::from([("feeds".to_string(), serde_json::json!([1, 2]))]);
        let err = connector.configure(&options).unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)));
    }

    #[test]
    fn fetch_without_managed_http_is_a_config_error() {
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec!["https://example.com/feed.xml".to_string()],
            ..Default::default()
        });
        let ctx = RunContext {
            source_id: 1,
            source_name: "podcast".to_string(),
            cursor: None,
            since: None,
            secrets: Secrets::new(HashMap::new(), vec![PRIVATE_FEEDS_KEY.to_string()]),
            run_id: 1,
            mode: "incremental".to_string(),
            full_refresh: false,
            limit: None,
            store_media: false,
            max_media_bytes: 0,
            download_dir: None,
            items_failed: 0,
            cancel: None,
            http: None,
        };
        let result = events(connector.fetch(&ctx));
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], Err(ConnectorError::Config(_))));
    }

    #[test]
    fn fetch_with_no_feeds_configured_is_a_config_error() {
        let mut connector = PodcastConnector::new(PodcastConfig::default());
        let ctx = ctx_with(no_sleep_client(), None);
        let result = events(connector.fetch(&ctx));
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], Err(ConnectorError::Config(_))));
    }

    #[test]
    fn a_single_rss_feed_is_parsed_into_episodes() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/feed.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();

        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/feed.xml", server.url())],
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
        assert_eq!(items[0].title.as_deref(), Some("Episode One"));
        assert_eq!(items[0].tags, vec!["A Show".to_string()]);
        assert_eq!(items[0].url.as_deref(), Some("https://example.com/ep1"));
        assert_eq!(items[0].media.len(), 1);
        assert_eq!(items[0].media[0].url, "https://example.com/ep1.mp3");
        assert!(!evs
            .iter()
            .any(|e| matches!(e, FetchEvent::ReconcileMarker(_))));
    }

    #[test]
    fn an_atom_feed_is_parsed_into_episodes() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/atom.xml")
            .with_status(200)
            .with_body(ATOM_FEED)
            .create();

        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/atom.xml", server.url())],
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
        assert_eq!(items[0].title.as_deref(), Some("Atom Episode One"));
        assert_eq!(items[0].media[0].url, "https://example.com/atom-ep1.mp3");
    }

    #[test]
    fn opml_feeds_are_merged_and_deduplicated_with_configured_feeds() {
        let mut server = mockito::Server::new();
        let feed_url = format!("{}/feed.xml", server.url());
        let _m = server
            .mock("GET", "/feed.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();

        let dir = temp_dir("opml");
        let opml_path = dir.join("subscriptions.opml");
        std::fs::write(
            &opml_path,
            format!(
                r#"<opml version="1.0"><body><outline text="feeds"><outline xmlUrl="{feed_url}"/></outline></body></opml>"#
            ),
        )
        .unwrap();

        // The OPML file references the SAME feed already in `feeds`,
        // proving dedup, not just merge.
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![feed_url],
            opml_path: Some(opml_path.to_string_lossy().to_string()),
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter(|e| matches!(e, FetchEvent::Item(_)))
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
    }

    #[test]
    fn one_broken_feed_of_many_is_skipped_and_healthy_feeds_still_yield_items() {
        let mut server = mockito::Server::new();
        let _m_good = server
            .mock("GET", "/good.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let _m_bad = server
            .mock("GET", "/bad.xml")
            .with_status(500)
            .with_body("boom")
            .create();

        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![
                format!("{}/bad.xml", server.url()),
                format!("{}/good.xml", server.url()),
            ],
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), None);
        let result = events(connector.fetch(&ctx));
        assert!(!result.iter().any(|r| r.is_err()), "{result:?}");
        let items: Vec<_> = result
            .iter()
            .filter(|r| matches!(r, Ok(FetchEvent::Item(_))))
            .collect();
        assert_eq!(items.len(), 1, "{result:?}");
    }

    #[test]
    fn every_feed_failing_is_a_transient_error() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/bad.xml")
            .with_status(500)
            .with_body("boom")
            .create();

        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/bad.xml", server.url())],
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), None);
        let result = events(connector.fetch(&ctx));
        assert!(
            result
                .iter()
                .any(|r| matches!(r, Err(ConnectorError::Transient(_)))),
            "{result:?}"
        );
    }

    #[test]
    fn download_audio_is_off_by_default() {
        assert!(!PodcastConfig::default().download_audio);
    }

    #[test]
    fn download_audio_downloads_the_enclosure_into_the_download_dir() {
        let mut server = mockito::Server::new();
        let _m_feed = server
            .mock("GET", "/feed.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let _m_audio = server
            .mock("GET", "/ep1.mp3")
            .with_status(200)
            .with_body(b"fake-audio-bytes".as_slice())
            .create();
        // The RSS body's enclosure URL is a fixed example.com host, so
        // point the connector at a feed that instead references this
        // mock server's own audio path.
        let feed_with_local_enclosure = RSS_FEED.replace(
            "https://example.com/ep1.mp3",
            &format!("{}/ep1.mp3", server.url()),
        );
        let _m_feed2 = server
            .mock("GET", "/feed2.xml")
            .with_status(200)
            .with_body(feed_with_local_enclosure)
            .create();

        let dir = temp_dir("download");
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/feed2.xml", server.url())],
            download_audio: true,
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), Some(dir.clone()));
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let item = evs
            .iter()
            .find_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .unwrap();
        let local_path = std::path::Path::new(&item.media[0].url);
        assert!(local_path.exists(), "{local_path:?} should exist");
        assert_eq!(std::fs::read(local_path).unwrap(), b"fake-audio-bytes");
        assert!(local_path.starts_with(&dir));
    }

    /// The fix for "a big first backup shows nothing and saves nothing
    /// until it finishes": an episode's audio must not be downloaded, nor
    /// the next feed requested, until the events before it have been
    /// handed to the caller.
    #[test]
    fn fetch_yields_each_episode_and_feed_before_starting_the_next() {
        let mut server = mockito::Server::new();
        let two_episode_feed = RSS_FEED
            .replace(
                "https://example.com/ep1.mp3",
                &format!("{}/ep1.mp3", server.url()),
            )
            .replace(
                "</channel>",
                &format!(
                    r#"<item><guid>ep-2</guid><title>Episode Two</title>
                       <enclosure url="{}/ep2.mp3" type="audio/mpeg"/></item></channel>"#,
                    server.url()
                ),
            );
        let m_feed1 = server
            .mock("GET", "/feed1.xml")
            .with_status(200)
            .with_body(two_episode_feed)
            .expect(1)
            .create();
        let m_ep1 = server
            .mock("GET", "/ep1.mp3")
            .with_status(200)
            .with_body(b"audio-1".as_slice())
            .expect(1)
            .create();
        let m_ep2 = server
            .mock("GET", "/ep2.mp3")
            .with_status(200)
            .with_body(b"audio-2".as_slice())
            .expect(1)
            .create();
        let m_feed2 = server
            .mock("GET", "/feed2.xml")
            .with_status(200)
            .with_body(ATOM_FEED)
            .expect(1)
            .create();

        let dir = temp_dir("lazy");
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![
                format!("{}/feed1.xml", server.url()),
                format!("{}/feed2.xml", server.url()),
            ],
            download_audio: true,
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), Some(dir));
        let mut iter = connector.fetch(&ctx);

        // Episode 1 arrives before episode 2's audio is downloaded.
        assert!(matches!(iter.next(), Some(Ok(FetchEvent::Item(_)))));
        m_feed1.assert();
        m_ep1.assert();
        assert!(
            !m_ep2.matched(),
            "episode 2 was downloaded before episode 1 was consumed"
        );

        // Episode 2, then feed 1's checkpoint, before feed 2 is requested.
        assert!(matches!(iter.next(), Some(Ok(FetchEvent::Item(_)))));
        m_ep2.assert();
        match iter.next() {
            Some(Ok(FetchEvent::Checkpoint(cp))) => assert_eq!(cp.note, "after A Show"),
            other => panic!("expected feed 1's checkpoint, got {other:?}"),
        }
        assert!(
            !m_feed2.matched(),
            "feed 2 was requested before feed 1 was consumed"
        );

        // Draining the rest fetches feed 2 exactly once.
        let rest: Vec<FetchEvent> = iter.map(|r| r.unwrap()).collect();
        m_feed2.assert();
        assert_eq!(rest.len(), 2, "{rest:?}");
        assert!(matches!(rest[0], FetchEvent::Item(_)));
        assert!(matches!(rest[1], FetchEvent::Checkpoint(_)));
    }

    #[test]
    fn max_episodes_per_feed_caps_the_episode_count() {
        let two_episode_feed = RSS_FEED.replace(
            "</channel>",
            r#"<item><guid>ep-2</guid><title>Episode Two</title>
               <pubDate>Thu, 02 Jun 2024 12:00:00 +0000</pubDate></item></channel>"#,
        );
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/feed.xml")
            .with_status(200)
            .with_body(two_episode_feed)
            .create();

        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/feed.xml", server.url())],
            max_episodes_per_feed: 1,
            ..Default::default()
        });
        let ctx = ctx_with(no_sleep_client(), None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter(|e| matches!(e, FetchEvent::Item(_)))
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
    }

    #[test]
    fn parse_feed_rejects_a_non_rss_atom_root() {
        let result = parse_feed("<not-a-feed/>");
        assert!(matches!(result, Err(ParseFeedError::NotRssOrAtom(_))));
    }

    #[test]
    fn an_episode_with_no_guid_link_or_enclosure_is_skipped() {
        let feed = r#"<rss version="2.0"><channel><title>S</title>
            <item><title>No identity</title></item></channel></rss>"#;
        let (_, episodes) = parse_feed(feed).unwrap();
        assert!(episodes.is_empty());
    }

    #[test]
    fn connector_metadata_matches_the_reference() {
        let connector = PodcastConnector::new(PodcastConfig::default());
        assert_eq!(connector.type_name(), "podcast");
        assert_eq!(connector.secret_keys(), &[PRIVATE_FEEDS_KEY.to_string()]);
        assert!(connector.wants_managed_http());
        assert_eq!(connector.item_kinds().len(), 1);
        assert!(!connector.capabilities().requires_auth);
        assert!(connector.capabilities().supports_incremental);
        assert!(!connector.capabilities().supports_full_enumeration);
        assert!(connector.capabilities().produces_media);
        assert!(connector.export_profile().is_some());
    }

    #[test]
    fn config_schema_describes_every_key_configure_reads() {
        let connector = PodcastConnector::new(PodcastConfig::default());
        let schema = connector.config_schema();
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("feeds"), "missing schema key: feeds");
        assert_eq!(schema["properties"]["feeds"]["items"]["type"], "string");
    }

    const JSON_FEED: &str = r#"{"version":"https://jsonfeed.org/version/1.1","title":"A Blog",
      "items":[{"id":"j1","url":"https://example.com/j1","title":"Post One",
      "content_html":"<p>hi</p>","date_published":"2024-06-01T12:00:00Z",
      "attachments":[{"url":"https://example.com/j1.mp3","mime_type":"audio/mpeg"}]}]}"#;

    fn run(connector: &mut PodcastConnector, ctx: &RunContext) -> Vec<FetchEvent> {
        events(connector.fetch(ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect()
    }

    fn last_checkpoint(evs: &[FetchEvent]) -> Checkpoint {
        evs.iter()
            .rev()
            .find_map(|e| match e {
                FetchEvent::Checkpoint(c) => Some(c.clone()),
                _ => None,
            })
            .expect("a checkpoint")
    }

    #[test]
    fn a_json_feed_is_parsed_into_entries() {
        let (show, eps) = parse_feed(JSON_FEED).unwrap();
        assert_eq!(show.as_deref(), Some("A Blog"));
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].guid, "j1");
        assert_eq!(eps[0].description.as_deref(), Some("<p>hi</p>"));
        assert_eq!(
            eps[0].enclosure_url.as_deref(),
            Some("https://example.com/j1.mp3")
        );
        assert!(eps[0].published.is_some());
    }

    #[test]
    fn json_that_is_not_a_json_feed_is_rejected() {
        assert!(parse_feed(r#"{"hello":"world"}"#).is_err());
        assert!(parse_feed("{ not json").is_err());
    }

    #[test]
    fn configure_reads_opml_private_env_and_download_options() {
        let mut c = PodcastConnector::new(PodcastConfig::default());
        let opts: HashMap<String, serde_json::Value> = serde_json::from_value(serde_json::json!({
            "opml_path": "/x.opml",
            "download_audio": true, "max_episodes_per_feed": 5
        }))
        .unwrap();
        c.configure(&opts).unwrap();
        assert_eq!(c.config.opml_path.as_deref(), Some("/x.opml"));
        assert!(c.config.download_audio);
        assert_eq!(c.config.max_episodes_per_feed, 5);
        assert_eq!(c.secret_keys(), &[PRIVATE_FEEDS_KEY.to_string()]);
        let bad: HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({"max_episodes_per_feed": -1})).unwrap();
        assert!(c.configure(&bad).is_err());
    }

    #[test]
    fn second_run_sends_a_conditional_get_and_a_304_yields_nothing() {
        let mut server = mockito::Server::new();
        let first = server
            .mock("GET", "/feed.xml")
            .with_status(200)
            .with_header("etag", "\"v1\"")
            .with_header("last-modified", "Wed, 01 Jun 2024 12:00:00 GMT")
            .with_body(RSS_FEED)
            .create();
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/feed.xml", server.url())],
            ..Default::default()
        });
        let evs = run(&mut connector, &ctx_with(no_sleep_client(), None));
        first.assert();
        let cp = last_checkpoint(&evs);
        first.remove();

        let second = server
            .mock("GET", "/feed.xml")
            .match_header("if-none-match", "\"v1\"")
            .match_header("if-modified-since", "Wed, 01 Jun 2024 12:00:00 GMT")
            .with_status(304)
            .create();
        let mut ctx = ctx_with(no_sleep_client(), None);
        ctx.cursor = Some(cp.cursor.clone());
        let evs = run(&mut connector, &ctx);
        second.assert();
        assert!(!evs.iter().any(|e| matches!(e, FetchEvent::Item(_))));
        // State survives an unchanged run, so the next one stays conditional.
        assert_eq!(
            last_checkpoint(&evs).cursor.value["feeds"],
            cp.cursor.value["feeds"]
        );
    }

    #[test]
    fn full_refresh_ignores_the_stored_validators() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/feed.xml")
            .match_header("if-none-match", mockito::Matcher::Missing)
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![format!("{}/feed.xml", server.url())],
            ..Default::default()
        });
        let url = format!("{}/feed.xml", server.url());
        let mut states = FeedStates::new();
        states.insert(
            feed_ns(&url),
            FeedState {
                etag: Some("\"old\"".into()),
                ..Default::default()
            },
        );
        let mut ctx = ctx_with(no_sleep_client(), None);
        ctx.cursor = Some(Cursor {
            value: serde_json::json!({"feeds": states_json(&states)}),
        });
        ctx.full_refresh = true;
        let evs = run(&mut connector, &ctx);
        assert!(evs.iter().any(|e| matches!(e, FetchEvent::Item(_))));
    }

    #[test]
    fn a_window_sharing_no_guid_with_the_last_run_warns_of_a_gap() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/feed.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let url = format!("{}/feed.xml", server.url());
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![url.clone()],
            ..Default::default()
        });
        let mut ctx = ctx_with(no_sleep_client(), None);
        let mut states = FeedStates::new();
        states.insert(
            feed_ns(&url),
            FeedState {
                guids: vec!["gone-1".into(), "gone-2".into()],
                ..Default::default()
            },
        );
        ctx.cursor = Some(Cursor {
            value: serde_json::json!({"feeds": states_json(&states)}),
        });
        let note = last_checkpoint(&run(&mut connector, &ctx)).note;
        assert!(note.contains("possible gap"), "{note}");

        // An overlapping window is not a gap.
        states.insert(
            feed_ns(&url),
            FeedState {
                guids: vec!["ep-1".into()],
                ..Default::default()
            },
        );
        ctx.cursor = Some(Cursor {
            value: serde_json::json!({"feeds": states_json(&states)}),
        });
        assert!(!last_checkpoint(&run(&mut connector, &ctx))
            .note
            .contains("gap"));
    }

    #[test]
    fn possible_gap_needs_history_and_a_non_empty_window() {
        let g = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(possible_gap(&[], &g(&["a"])), None);
        assert_eq!(possible_gap(&g(&["a"]), &[]), None);
        assert_eq!(possible_gap(&g(&["a"]), &g(&["a", "b"])), None);
        assert_eq!(possible_gap(&g(&["a", "z"]), &g(&["b"])), Some((2, 1)));
    }

    #[test]
    fn private_feeds_come_from_the_secret_and_are_never_shown() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/p/s3cret-token.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let url = format!("{}/p/s3cret-token.xml", server.url());
        let mut connector = PodcastConnector::new(PodcastConfig::default());
        let mut ctx = ctx_with(no_sleep_client(), None);
        ctx.secrets = Secrets::new(
            HashMap::from([(PRIVATE_FEEDS_KEY.to_string(), format!("{url}\n"))]),
            vec![PRIVATE_FEEDS_KEY.into()],
        );
        let evs = run(&mut connector, &ctx);
        let item = evs
            .iter()
            .find_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .unwrap();
        let shown = format!("{:?}{:?}", item, last_checkpoint(&evs));
        assert!(!shown.contains("s3cret-token"), "{shown}");

        // Entry ids (here the enclosure URL, which may carry a token) are
        // stored as opaque fingerprints, not verbatim.
        let cursor = last_checkpoint(&evs).cursor.value.to_string();
        assert!(
            !cursor.contains("ep-1") && !cursor.contains("s3cret"),
            "{cursor}"
        );

        // No secret and no other feed is a config error, not a silent empty run.
        ctx.secrets = Secrets::new(HashMap::new(), vec![PRIVATE_FEEDS_KEY.into()]);
        let errs = events(connector.fetch(&ctx));
        assert!(
            matches!(errs[0], Err(ConnectorError::Config(_))),
            "{errs:?}"
        );
    }

    #[test]
    fn a_failing_private_feed_error_does_not_leak_its_url() {
        let feed = FeedRef {
            url: "https://h.example/t0ken".into(),
            private: true,
        };
        let e = classify_feed_error(
            dbs_core::HttpError::Exhausted(ConnectorError::Transient(
                "GET https://H.example/t0ken/ failed: redirected to https://h.example/t0ken2"
                    .into(),
            )),
            &feed,
        );
        assert!(!e.to_string().contains("t0ken"), "{e}");
    }

    #[test]
    fn forced_refresh_keeps_a_failed_feeds_history() {
        let mut server = mockito::Server::new();
        let _ok = server
            .mock("GET", "/ok.xml")
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let _bad = server.mock("GET", "/bad.xml").with_status(404).create();
        let (ok, bad) = (
            format!("{}/ok.xml", server.url()),
            format!("{}/bad.xml", server.url()),
        );
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![ok, bad.clone()],
            ..Default::default()
        });
        let mut states = FeedStates::new();
        states.insert(
            feed_ns(&bad),
            FeedState {
                guids: vec!["old".into()],
                ..Default::default()
            },
        );
        let mut ctx = ctx_with(no_sleep_client(), None);
        ctx.cursor = Some(Cursor {
            value: serde_json::json!({"feeds": states_json(&states)}),
        });
        ctx.full_refresh = true;
        let kept = last_checkpoint(&run(&mut connector, &ctx)).cursor.value["feeds"][feed_ns(&bad)]
            ["guids"]
            .clone();
        assert_eq!(kept, serde_json::json!(["old"]));
    }

    #[test]
    fn download_audio_disables_conditional_requests_so_failed_downloads_retry() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/feed.xml")
            .match_header("if-none-match", mockito::Matcher::Missing)
            .with_status(200)
            .with_body(RSS_FEED)
            .create();
        let url = format!("{}/feed.xml", server.url());
        let mut connector = PodcastConnector::new(PodcastConfig {
            feeds: vec![url.clone()],
            download_audio: true,
            ..Default::default()
        });
        let mut states = FeedStates::new();
        states.insert(
            feed_ns(&url),
            FeedState {
                etag: Some("\"v1\"".into()),
                ..Default::default()
            },
        );
        let mut ctx = ctx_with(no_sleep_client(), Some(temp_dir("noncond")));
        ctx.cursor = Some(Cursor {
            value: serde_json::json!({"feeds": states_json(&states)}),
        });
        run(&mut connector, &ctx);
        m.assert();
    }
}
