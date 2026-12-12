//! Optional Open Library enrichment for book connectors (Library's
//! `enrich`, ported).
//!
//! Stores rarely expose authors or ISBNs, and Humble and Manning expose no
//! usable cover. With `enrich = true` a connector fills those three fields
//! from [Open Library](https://openlibrary.org) (no key or account), never
//! overwriting a value the store gave. It is off by default because it sends
//! your book titles to a third party.
//!
//! A title search only counts when its best hit is a close fuzzy match
//! ([`MATCH_THRESHOLD`]): a wrong match would silently attach someone else's
//! author, ISBN or cover.
//!
//! Lookups are slow (one paced request or two per book), so they are capped
//! per run (`enrich_limit`) and remembered. The memory rides in the source's
//! own cursor, so there is no extra store: a connector builds an [`Enricher`]
//! from the run context, calls [`Enricher::apply`] on each item, and ends
//! with a checkpoint carrying [`Enricher::cursor`]. A book Open Library does
//! not know is retried after [`RETRY_AFTER_SECS`]; a failed request is not
//! remembered at all.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbs_core::{
    BackupItem, Checkpoint, ConnectorError, Cursor, HttpError, ManagedHttpClient, RunContext,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const CURSOR_KEY: &str = "book_enrich";
/// Jaro-Winkler score a search hit's title needs against ours.
pub const MATCH_THRESHOLD: f64 = 0.90;
/// A miss is looked up again after this long (30 days).
pub const RETRY_AFTER_SECS: i64 = 30 * 24 * 3600;
const UA: &str = "library-inventory/0.1 (personal ebook inventory tool)";
/// Lookups stop for the run after this many failed requests (an outage).
const MAX_ERRORS: usize = 3;

/// Options every enriching connector reads from `[sources.NAME]`.
#[derive(Debug, Clone)]
pub struct EnrichConfig {
    pub enabled: bool,
    /// Books looked up per run; the rest wait for the next run.
    pub limit: usize,
    pub search_base: String,
    pub covers_base: String,
    /// Pause between requests (Open Library asks for modest rates).
    pub delay: Duration,
}

impl Default for EnrichConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            limit: 100,
            search_base: "https://openlibrary.org".to_string(),
            covers_base: "https://covers.openlibrary.org".to_string(),
            delay: Duration::from_millis(350),
        }
    }
}

impl EnrichConfig {
    /// Applies `enrich` and `enrich_limit` from a source's options.
    pub fn configure(&mut self, options: &HashMap<String, Value>) -> Result<(), ConnectorError> {
        if let Some(v) = options.get("enrich") {
            self.enabled = v.as_bool().ok_or_else(|| {
                ConnectorError::Config(format!("sources.<name>.enrich must be a bool, got {v}"))
            })?;
        }
        if let Some(v) = options.get("enrich_limit") {
            self.limit = v.as_u64().map(|n| n as usize).ok_or_else(|| {
                ConnectorError::Config(format!(
                    "sources.<name>.enrich_limit must be a non-negative integer, got {v}"
                ))
            })?;
        }
        Ok(())
    }

    /// The two options' JSON-Schema properties, to merge into a connector's
    /// `config_schema`.
    pub fn schema_properties() -> Value {
        json!({
            "enrich": {
                "type": "boolean", "default": false,
                "description": "Fill missing authors, ISBN and cover from Open Library (sends your book titles to openlibrary.org)."
            },
            "enrich_limit": {
                "type": "integer", "minimum": 0, "default": 100,
                "description": "Books looked up per run when enrich is on; the rest are done on later runs."
            }
        })
    }
}

/// What Open Library told us about one book, remembered in the cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    isbn: Option<String>,
    #[serde(default)]
    cover_url: Option<String>,
    /// Unix seconds of the lookup.
    #[serde(default)]
    checked: i64,
}

impl Entry {
    fn found(&self) -> bool {
        !self.authors.is_empty() || self.isbn.is_some() || self.cover_url.is_some()
    }
}

pub struct Enricher<'a> {
    cfg: EnrichConfig,
    http: &'a RefCell<ManagedHttpClient>,
    previous: BTreeMap<String, Entry>,
    kept: BTreeMap<String, Entry>,
    looked_up: usize,
    errors: usize,
    requests: usize,
    now: i64,
}

impl<'a> Enricher<'a> {
    /// `None` when enrichment is off or the run has no managed HTTP client.
    pub fn new(cfg: &EnrichConfig, ctx: &'a RunContext) -> Option<Self> {
        let http = ctx.http.as_ref().filter(|_| cfg.enabled)?;
        let previous = ctx
            .cursor
            .as_ref()
            .and_then(|c| c.value.get(CURSOR_KEY))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        Some(Self {
            cfg: cfg.clone(),
            http,
            previous,
            kept: BTreeMap::new(),
            looked_up: 0,
            errors: 0,
            requests: 0,
            now,
        })
    }

    /// Fills the item's missing `authors`, `isbn` and `cover_url` (in `raw`)
    /// and its `body` (authors), leaving anything already set alone.
    pub fn apply(&mut self, item: &mut BackupItem) {
        let needs = Needs::of(&item.raw);
        if !needs.any() {
            return;
        }
        let id = item.external_id().to_string();
        let entry = match self.previous.get(&id) {
            Some(e) if e.found() || self.now - e.checked < RETRY_AFTER_SECS => e.clone(),
            _ => match self.lookup(item, &needs) {
                Some(e) => e,
                None => return,
            },
        };
        self.kept.insert(id, entry.clone());
        fill(item, &entry);
    }

    /// A checkpoint that carries the memory of lookups made so far, merged
    /// into `base` (the connector's own cursor value, `null` if it has none).
    pub fn checkpoint(&self, base: Value, note: &str) -> Checkpoint {
        let mut value = if base.is_object() { base } else { json!({}) };
        value[CURSOR_KEY] = serde_json::to_value(&self.kept).unwrap_or(Value::Null);
        Checkpoint {
            cursor: Cursor { value },
            note: format!(
                "{note}; enrichment: {} looked up, {} remembered, {} errors",
                self.looked_up,
                self.kept.len(),
                self.errors
            ),
        }
    }

    fn lookup(&mut self, item: &BackupItem, needs: &Needs) -> Option<Entry> {
        if self.looked_up >= self.cfg.limit || self.errors >= MAX_ERRORS {
            return None;
        }
        self.looked_up += 1;
        let title = item.title.as_deref().unwrap_or_default();
        match self.fetch(title, needs) {
            Ok(mut e) => {
                e.checked = self.now;
                Some(e)
            }
            Err(why) => {
                self.errors += 1;
                eprintln!("book-enrich: lookup of {title:?} failed ({why})");
                None
            }
        }
    }

    fn fetch(&mut self, title: &str, needs: &Needs) -> Result<Entry, ConnectorError> {
        // An ISBN in hand makes the cover lookup exact; skip the fuzzy search.
        if let (false, false, Some(isbn)) = (needs.authors, needs.isbn, &needs.known_isbn) {
            return Ok(Entry {
                cover_url: self.cover_by_isbn(isbn)?,
                ..Entry::default()
            });
        }
        let Some(hit) = self.search(title)? else {
            return Ok(Entry::default());
        };
        let isbn = needs.known_isbn.clone().or(hit.isbn);
        let cover_url = match (&isbn, needs.cover) {
            (_, false) => None,
            (Some(i), true) => self.cover_by_isbn(i)?.or(hit.cover_url),
            (None, true) => hit.cover_url,
        };
        Ok(Entry {
            authors: hit.authors,
            isbn: needs.isbn.then_some(isbn).flatten(),
            cover_url,
            checked: 0,
        })
    }

    fn pace(&mut self) {
        if self.requests > 0 {
            sleep(self.cfg.delay);
        }
        self.requests += 1;
    }

    fn search(&mut self, title: &str) -> Result<Option<Hit>, ConnectorError> {
        self.pace();
        let url = format!("{}/search.json", self.cfg.search_base);
        let body = self
            .http
            .borrow_mut()
            .request(reqwest::Method::GET, &url, |b| {
                b.header("User-Agent", UA).query(&[
                    ("title", title),
                    ("limit", "5"),
                    ("fields", "title,author_name,isbn,cover_i"),
                ])
            })
            .map_err(to_connector_error)?
            .text()
            .map_err(|e| ConnectorError::Transient(format!("unreadable response: {e}")))?;
        let parsed: Search = serde_json::from_str(&body)
            .map_err(|e| ConnectorError::Transient(format!("unexpected response: {e}")))?;
        Ok(best_hit(parsed, title, &self.cfg.covers_base))
    }

    /// The cover URL for `isbn`, or `None` when Open Library has no cover
    /// (`default=false` makes it 404 instead of serving a grey placeholder).
    fn cover_by_isbn(&mut self, isbn: &str) -> Result<Option<String>, ConnectorError> {
        self.pace();
        let url = format!("{}/b/isbn/{isbn}-L.jpg", self.cfg.covers_base);
        let probe = self
            .http
            .borrow_mut()
            .request(reqwest::Method::GET, &url, |b| {
                b.header("User-Agent", UA).query(&[("default", "false")])
            });
        match probe {
            Ok(_) => Ok(Some(url)),
            Err(HttpError::Status { error, .. }) if error.status().is_some_and(|s| s == 404) => {
                Ok(None)
            }
            Err(e) => Err(to_connector_error(e)),
        }
    }
}

fn to_connector_error(e: HttpError) -> ConnectorError {
    match e {
        HttpError::Exhausted(inner) => inner,
        other => ConnectorError::Transient(other.to_string()),
    }
}

/// What a book still lacks.
struct Needs {
    authors: bool,
    isbn: bool,
    cover: bool,
    known_isbn: Option<String>,
}

impl Needs {
    fn of(raw: &Value) -> Self {
        let text = |k: &str| {
            raw.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let known_isbn = text("isbn");
        Self {
            authors: raw
                .get("authors")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty),
            isbn: known_isbn.is_none(),
            cover: text("cover_url").is_none(),
            known_isbn,
        }
    }

    fn any(&self) -> bool {
        self.authors || self.isbn || self.cover
    }
}

/// Writes `entry`'s fields into whatever the item still lacks.
fn fill(item: &mut BackupItem, entry: &Entry) {
    let needs = Needs::of(&item.raw);
    let Some(raw) = item.raw.as_object_mut() else {
        return;
    };
    if needs.authors && !entry.authors.is_empty() {
        raw.insert("authors".into(), json!(entry.authors));
        item.body.get_or_insert_with(|| entry.authors.join(", "));
    }
    if needs.isbn {
        if let Some(isbn) = &entry.isbn {
            raw.insert("isbn".into(), json!(isbn));
        }
    }
    if needs.cover {
        if let Some(cover) = &entry.cover_url {
            raw.insert("cover_url".into(), json!(cover));
        }
    }
}

#[derive(Deserialize, Default)]
struct Search {
    #[serde(default)]
    docs: Vec<Doc>,
}

#[derive(Deserialize, Default)]
struct Doc {
    #[serde(default)]
    title: String,
    #[serde(default)]
    author_name: Vec<String>,
    #[serde(default)]
    isbn: Vec<String>,
    #[serde(default)]
    cover_i: Option<u64>,
}

struct Hit {
    authors: Vec<String>,
    isbn: Option<String>,
    cover_url: Option<String>,
}

fn normalize(t: &str) -> String {
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The closest-titled doc at or above [`MATCH_THRESHOLD`], if it has data.
fn best_hit(search: Search, title: &str, covers_base: &str) -> Option<Hit> {
    let want = normalize(title);
    let (_, doc) = search
        .docs
        .into_iter()
        .map(|d| (strsim::jaro_winkler(&want, &normalize(&d.title)), d))
        .filter(|(s, _)| *s >= MATCH_THRESHOLD)
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    let hit = Hit {
        isbn: best_isbn(&doc.isbn),
        cover_url: doc
            .cover_i
            .map(|id| format!("{covers_base}/b/id/{id}-L.jpg")),
        authors: doc.author_name,
    };
    (!hit.authors.is_empty() || hit.isbn.is_some() || hit.cover_url.is_some()).then_some(hit)
}

/// Prefers an ISBN-13, then an ISBN-10, then none.
fn best_isbn(candidates: &[String]) -> Option<String> {
    let is13 = |s: &&String| s.len() == 13 && s.bytes().all(|b| b.is_ascii_digit());
    let is10 = |s: &&String| {
        s.len() == 10
            && s.bytes().take(9).all(|b| b.is_ascii_digit())
            && matches!(s.as_bytes()[9], b'0'..=b'9' | b'X' | b'x')
    };
    candidates
        .iter()
        .find(is13)
        .or_else(|| candidates.iter().find(is10))
        .cloned()
}

#[cfg(test)]
mod tests;
