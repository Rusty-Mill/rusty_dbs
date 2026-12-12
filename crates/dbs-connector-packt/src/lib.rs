//! Packt connector: backs up the ebooks you own on Packt, as `book` items.
//! Ported from the Packt source of [baileyrd/Library](https://github.com/baileyrd/Library).
//!
//! Packt has no official API. This uses the endpoint the subscription site's
//! own frontend calls, `GET /api/entitlements/users/me/owned`, authenticated
//! by the browser session: the `packt_session` cookie plus an `XSRF-TOKEN`
//! cookie whose value is echoed in an `X-Xsrf-Token` header (double-submit
//! CSRF). Set `PACKT_COOKIES_FILE` to a Netscape `cookies.txt` — the in-app
//! "Sign in here" capture (`browser_cookies`) writes exactly that file.
//!
//! Identity is Packt's `productId` (a string, often the ISBN-13; not the
//! unrelated integer entitlement `id`), falling back to `isbn:<isbn>` then
//! `title:<normalized title>` for an entry without one. Authors are only
//! opaque ids in this response and per-book formats need one extra request
//! per book, so neither is stored.
//!
//! Full enumeration, so a [`ReconcileMarker`] soft-deletes books that left
//! the account. Any page failing fails the run (nothing partial is emitted),
//! and an account listing no books withholds the marker, since an expired
//! session can look empty.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbs_connector_support::{EnrichConfig, Enricher};
use dbs_core::{
    AuthCapture, BackupItem, Capabilities, Connector, ConnectorError, FetchEvent, ItemKind,
    ManagedHttpClient, ReconcileMarker, RunContext,
};
use serde::Deserialize;
use serde_json::{json, Value};

const DEFAULT_BASE_URL: &str = "https://subscription.packtpub.com";
const COOKIE_HOST: &str = "subscription.packtpub.com";
const COOKIE_PATH: &str = "/api/entitlements/users/me/owned";
const SESSION_COOKIE: &str = "packt_session";
const XSRF_COOKIE: &str = "XSRF-TOKEN";
const SECRET_KEY: &str = "PACKT_COOKIES_FILE";
const UA: &str = "library-inventory/0.1";
const PAGE_LIMIT: usize = 100;
/// Packt sits behind Cloudflare, which can challenge back-to-back requests.
const DEFAULT_PAGE_DELAY: Duration = Duration::from_millis(400);

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    count: Option<usize>,
    data: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "productId", default)]
    product_id: Option<String>,
    #[serde(rename = "productName")]
    product_name: String,
    #[serde(rename = "simplifiedProduct", default)]
    simplified: Option<Simplified>,
}

#[derive(Deserialize, Default)]
struct Simplified {
    #[serde(default)]
    isbn13: Option<String>,
    #[serde(rename = "smallImage", default)]
    small_image: Option<String>,
    #[serde(rename = "coverImage", default)]
    cover_image: Option<String>,
}

pub struct PacktConnector {
    base_url: String,
    enrich: EnrichConfig,
    page_delay: Duration,
    secret_keys: Vec<String>,
    item_kinds: Vec<ItemKind>,
    auth_capture: AuthCapture,
}

impl Default for PacktConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl PacktConnector {
    pub fn new() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            enrich: EnrichConfig::default(),
            page_delay: DEFAULT_PAGE_DELAY,
            secret_keys: vec![SECRET_KEY.to_string()],
            item_kinds: vec![ItemKind {
                name: "book".to_string(),
                display_name: "Book".to_string(),
                description: "An owned ebook".to_string(),
            }],
            auth_capture: AuthCapture {
                kind: "browser_cookies".to_string(),
                secret_key: SECRET_KEY.to_string(),
                login_url: format!("{DEFAULT_BASE_URL}/login"),
                label: "Packt login".to_string(),
                per_source: true,
                ..Default::default()
            },
        }
    }

    /// Overrides the API base URL (tests point it at a mock server).
    pub fn with_base_url(mut self, base: impl Into<String>) -> Self {
        self.base_url = base.into();
        self
    }

    /// Overrides the pause between pages (tests use zero).
    pub fn with_page_delay(mut self, delay: Duration) -> Self {
        self.page_delay = delay;
        self
    }

    fn get_page(
        &self,
        http: &RefCell<ManagedHttpClient>,
        auth: &Auth,
        offset: usize,
    ) -> Result<Page, ConnectorError> {
        let url = format!(
            "{}/api/entitlements/users/me/owned?sort=createdAt:desc&search=&offset={offset}&limit={PAGE_LIMIT}",
            self.base_url
        );
        let body = http
            .borrow_mut()
            .request(reqwest::Method::GET, &url, |b| {
                b.header("Cookie", &auth.cookie)
                    .header("X-Xsrf-Token", &auth.xsrf)
                    .header("User-Agent", UA)
                    .header("Accept", "application/json")
            })
            .map_err(classify)?
            .text()
            .map_err(|e| ConnectorError::Transient(format!("unreadable response: {e}")))?;
        serde_json::from_str(&body).map_err(|e| {
            ConnectorError::Transient(format!("unexpected Packt response at offset {offset}: {e}"))
        })
    }

    fn collect_events(&self, ctx: &RunContext) -> Result<Vec<FetchEvent>, ConnectorError> {
        let http = ctx.http.as_ref().ok_or_else(|| {
            ConnectorError::Config("Packt connector requires managed HTTP".into())
        })?;
        let auth = Auth::from_secret(ctx)?;

        let mut books = BTreeMap::new();
        let mut offset = 0;
        loop {
            if offset > 0 {
                sleep(self.page_delay);
            }
            let page = self.get_page(http, &auth, offset)?;
            let len = page.data.len();
            for entry in page.data {
                let Some((id, item)) = to_item(entry) else {
                    continue;
                };
                // The same entry may reappear when pages shift; two different
                // entries sharing a fallback identity are ambiguous.
                if let Some(prev) = books.insert(id.clone(), item.clone()) {
                    if prev.raw != item.raw {
                        return Err(ConnectorError::Contract(format!(
                            "two Packt entries share identity {id:?}; refusing a partial view"
                        )));
                    }
                }
            }
            offset += len;
            // A short page is the reliable end signal; `count` only saves a request.
            if len < PAGE_LIMIT || page.count.is_some_and(|c| offset >= c) {
                break;
            }
        }

        let mut enricher = Enricher::new(&self.enrich, ctx);
        if let Some(e) = enricher.as_mut() {
            books.values_mut().for_each(|item| e.apply(item));
        }
        let live: HashSet<String> = books.keys().cloned().collect();
        let mut out: Vec<FetchEvent> = books.into_values().map(FetchEvent::Item).collect();
        if let Some(e) = &enricher {
            let note = format!("{} books", live.len());
            out.push(FetchEvent::Checkpoint(e.checkpoint(Value::Null, &note)));
        }
        if !live.is_empty() {
            out.push(FetchEvent::ReconcileMarker(ReconcileMarker::new(live)));
        }
        Ok(out)
    }
}

/// The `Cookie` header plus the CSRF token echoed from it.
struct Auth {
    cookie: String,
    xsrf: String,
}

impl Auth {
    fn from_secret(ctx: &RunContext) -> Result<Self, ConnectorError> {
        let path = ctx.secrets.get(SECRET_KEY)?;
        let text = std::fs::read_to_string(path).map_err(|e| {
            ConnectorError::Auth(format!(
                "cannot read {SECRET_KEY} ({path}): {e} — sign in to Packt again"
            ))
        })?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let cookie = dbs_connector_support::cookie_header(&text, COOKIE_HOST, COOKIE_PATH, now);
        let value = |name: &str| {
            cookie
                .split("; ")
                .find_map(|p| p.strip_prefix(&format!("{name}=")))
                .map(str::to_string)
        };
        match (value(SESSION_COOKIE), value(XSRF_COOKIE)) {
            (Some(_), Some(xsrf)) => Ok(Self { cookie, xsrf }),
            _ => Err(ConnectorError::Auth(format!(
                "{path} lacks a live {SESSION_COOKIE} and {XSRF_COOKIE} cookie — sign in to Packt again"
            ))),
        }
    }
}

/// 401/403 are a dead session (or a Cloudflare challenge); other statuses are transient.
fn classify(e: dbs_core::HttpError) -> ConnectorError {
    match e {
        dbs_core::HttpError::Exhausted(inner) => inner,
        dbs_core::HttpError::Status { error, .. } => match error.status().map(|s| s.as_u16()) {
            Some(status @ (401 | 403)) => ConnectorError::Auth(format!(
                "Packt rejected the session ({status}) — sign in again; if it persists, \
                 Cloudflare may be challenging this client"
            )),
            Some(status) => ConnectorError::Transient(format!("Packt API error {status}")),
            None => ConnectorError::Transient(error.to_string()),
        },
        too_large @ dbs_core::HttpError::TooLarge { .. } => {
            ConnectorError::Transient(too_large.to_string())
        }
    }
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn normalize_title(t: &str) -> String {
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `(external_id, item)`; `None` only if the identity would be empty.
fn to_item(e: Entry) -> Option<(String, BackupItem)> {
    let isbn = e
        .simplified
        .as_ref()
        .and_then(|s| non_empty(s.isbn13.as_deref()))
        .map(str::to_string);
    let cover = e.simplified.as_ref().and_then(|s| {
        non_empty(s.cover_image.as_deref())
            .or(non_empty(s.small_image.as_deref()))
            .map(str::to_string)
    });
    let id = match (non_empty(e.product_id.as_deref()), &isbn) {
        (Some(p), _) => p.to_string(),
        (None, Some(i)) => format!("isbn:{i}"),
        (None, None) => format!("title:{}", normalize_title(&e.product_name)),
    };
    let raw = json!({
        "title": e.product_name,
        "source": "packt",
        "source_id": e.product_id,
        "authors": [],
        "isbn": isbn,
        "cover_url": cover,
    });
    let mut item = BackupItem::new(id.clone(), "book", raw).ok()?;
    item.title = Some(e.product_name);
    item.tags = vec!["packt".to_string()];
    Some((id, item))
}

impl Connector for PacktConnector {
    fn type_name(&self) -> &str {
        "packt"
    }

    fn display_name(&self) -> &str {
        "Packt (ebooks)"
    }

    fn description(&self) -> &str {
        "The ebooks you own on Packt: title, ISBN and cover."
    }

    fn docs_url(&self) -> &str {
        "https://github.com/baileyrd/Library"
    }

    fn setup_hint(&self) -> &str {
        "Click 'Packt login' to sign in once; the session is saved as a cookies file \
         (PACKT_COOKIES_FILE). Sign in again if a run reports the session rejected."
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

    fn needs_playwright_browser(&self) -> bool {
        true
    }

    fn auth_capture(&self) -> Option<&AuthCapture> {
        Some(&self.auth_capture)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_incremental: false,
            supports_full_enumeration: true,
            supports_native_deletes: false,
            produces_media: false,
            items_mutable: true,
            requires_auth: true,
            supports_rate_limit_backoff: true,
            paginated: true,
            ..Capabilities::default()
        }
    }

    fn config_schema(&self) -> Value {
        json!({"type": "object", "properties": EnrichConfig::schema_properties()})
    }

    fn configure(&mut self, options: &HashMap<String, Value>) -> Result<(), ConnectorError> {
        self.enrich.configure(options)
    }

    fn fetch<'a>(
        &'a mut self,
        ctx: &'a RunContext,
    ) -> Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + 'a> {
        match self.collect_events(ctx) {
            Ok(events) => Box::new(events.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }
}

#[cfg(test)]
mod tests;
