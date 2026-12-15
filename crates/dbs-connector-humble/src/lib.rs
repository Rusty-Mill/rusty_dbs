//! Humble Bundle connector: backs up the ebooks you own, as `book` items.
//! Ported from the Humble source of [baileyrd/Library](https://github.com/baileyrd/Library).
//!
//! Humble has no public API for owners, but the web app's own order API is
//! stable enough: `GET /api/v1/user/order` lists order keys, and
//! `GET /api/v1/order/<key>` lists an order's products. Auth is the
//! `_simpleauth_sess` cookie. Set `HUMBLE_COOKIES_FILE` to a Netscape
//! `cookies.txt` — the in-app "Sign in here" capture (`browser_cookies`)
//! writes exactly that file.
//!
//! One item per ebook, keyed by the product's `machine_name` (one bundle
//! holds many books, so the order key is not an identity). A book owned via
//! several orders is one item whose formats are the union and whose `orders`
//! lists each order. Signed download URLs are deliberately not stored: they
//! expire and would churn every run.
//!
//! Full enumeration, so a [`ReconcileMarker`] soft-deletes books that left
//! the account. It is withheld when any order failed to load (a partial
//! view must not sweep) and when the account lists no orders at all (an
//! expired session can look like an empty one).

pub mod bundles;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use dbs_connector_support::{EnrichConfig, Enricher};
use dbs_core::{
    BackupItem, Capabilities, Connector, ConnectorError, FetchEvent, ItemKind, ManagedHttpClient,
    ReconcileMarker, RunContext,
};
use serde::Deserialize;
use serde_json::{json, Value};

const DEFAULT_BASE_URL: &str = "https://www.humblebundle.com";
const COOKIE_HOST: &str = "www.humblebundle.com";
/// Every request is under this path, so cookies scoped to other paths stay out.
const COOKIE_PATH: &str = "/api/v1/";
const SESSION_COOKIE: &str = "_simpleauth_sess";
const SECRET_KEY: &str = "HUMBLE_COOKIES_FILE";
const UA: &str = "library-inventory/0.1";

#[derive(Deserialize)]
struct OrderStub {
    gamekey: String,
}

#[derive(Deserialize)]
struct Order {
    #[serde(default)]
    product: Product,
    #[serde(default)]
    created: Option<String>,
    // Required: an error object or truncated payload must fail the order, not
    // read as an order with no books (which would let the sweep delete them).
    subproducts: Vec<Subproduct>,
}

#[derive(Deserialize, Default)]
struct Product {
    #[serde(default)]
    human_name: String,
}

#[derive(Deserialize)]
struct Subproduct {
    human_name: String,
    machine_name: String,
    #[serde(default)]
    downloads: Vec<Download>,
}

#[derive(Deserialize)]
struct Download {
    platform: String,
    #[serde(default)]
    download_struct: Vec<DownloadStruct>,
}

#[derive(Deserialize)]
struct DownloadStruct {
    name: String,
}

/// One book as seen across every order that contains it.
struct Book {
    title: String,
    formats: BTreeSet<String>,
    orders: BTreeSet<(String, String)>,
    created: Option<String>,
}

pub struct HumbleConnector {
    base_url: String,
    enrich: EnrichConfig,
    secret_keys: Vec<String>,
    item_kinds: Vec<ItemKind>,
    auth_capture: dbs_core::AuthCapture,
}

impl Default for HumbleConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl HumbleConnector {
    pub fn new() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            enrich: EnrichConfig::default(),
            secret_keys: vec![SECRET_KEY.to_string()],
            item_kinds: vec![ItemKind {
                name: "book".to_string(),
                display_name: "Book".to_string(),
                description: "An owned ebook".to_string(),
            }],
            auth_capture: dbs_core::AuthCapture {
                kind: "browser_cookies".to_string(),
                secret_key: SECRET_KEY.to_string(),
                login_url: format!("{DEFAULT_BASE_URL}/login"),
                label: "Humble Bundle login".to_string(),
                per_source: true,
                // Humble sets `_simpleauth_sess` for guests too, so it cannot
                // prove a login on its own (a guest session fails the order
                // list instead), but a capture without it can never work:
                // refuse to save it instead of replacing a working session.
                login_cookie: SESSION_COOKIE.to_string(),
                ..Default::default()
            },
        }
    }

    /// Overrides the API base URL (tests point it at a mock server).
    pub fn with_base_url(mut self, base: impl Into<String>) -> Self {
        self.base_url = base.into();
        self
    }

    fn get(
        &self,
        http: &RefCell<ManagedHttpClient>,
        cookie: &str,
        path: &str,
    ) -> Result<String, ConnectorError> {
        let url = format!("{}{path}", self.base_url);
        http.borrow_mut()
            .request(reqwest::Method::GET, &url, |b| {
                b.header("Cookie", cookie)
                    .header("User-Agent", UA)
                    .header("Accept", "application/json")
                    .header("X-Requested-By", "hb_android_app")
            })
            .map_err(classify)?
            .text()
            .map_err(|e| ConnectorError::Transient(format!("unreadable response: {e}")))
    }

    fn order_keys(
        &self,
        http: &RefCell<ManagedHttpClient>,
        cookie: &str,
    ) -> Result<Vec<String>, ConnectorError> {
        let body = self.get(http, cookie, "/api/v1/user/order?ajax=true")?;
        let stubs: Vec<OrderStub> = serde_json::from_str(&body).map_err(|_| expired())?;
        Ok(stubs.into_iter().map(|s| s.gamekey).collect())
    }
}

fn expired() -> ConnectorError {
    ConnectorError::Auth(
        "Humble Bundle did not return an order list — sign in again to refresh the session"
            .to_string(),
    )
}

/// Humble rejects a missing or expired session with 401/403.
fn classify(e: dbs_core::HttpError) -> ConnectorError {
    match e {
        dbs_core::HttpError::Exhausted(inner) => inner,
        dbs_core::HttpError::Status { error, .. } => match error.status().map(|s| s.as_u16()) {
            Some(401 | 403) => expired(),
            Some(status) => ConnectorError::Transient(format!("Humble Bundle API error {status}")),
            None => ConnectorError::Transient(error.to_string()),
        },
        too_large @ dbs_core::HttpError::TooLarge { .. } => {
            ConnectorError::Transient(too_large.to_string())
        }
    }
}

/// `"PDF (HD)"` → `"pdf"`.
fn normalize_format(name: &str) -> String {
    let lower = name.to_lowercase();
    lower.split('(').next().unwrap_or("").trim().to_string()
}

/// Folds one order's ebooks into `books`; non-ebook products are skipped.
fn merge_order(books: &mut BTreeMap<String, Book>, gamekey: &str, order: Order) {
    for sp in order.subproducts {
        let formats: BTreeSet<String> = sp
            .downloads
            .iter()
            .filter(|d| d.platform == "ebook")
            .flat_map(|d| &d.download_struct)
            .map(|ds| normalize_format(&ds.name))
            .collect();
        if formats.is_empty() {
            continue;
        }
        let book = books.entry(sp.machine_name).or_insert_with(|| Book {
            title: sp.human_name,
            formats: BTreeSet::new(),
            orders: BTreeSet::new(),
            created: None,
        });
        book.formats.extend(formats);
        book.orders
            .insert((gamekey.to_string(), order.product.human_name.clone()));
        if let Some(c) = order.created.as_ref().filter(|c| !c.is_empty()) {
            if book.created.as_ref().is_none_or(|old| c < old) {
                book.created = Some(c.clone());
            }
        }
    }
}

fn to_item(machine_name: &str, b: &Book) -> Option<BackupItem> {
    let formats: Vec<&String> = b.formats.iter().collect();
    let orders: Vec<Value> = b
        .orders
        .iter()
        .map(|(key, bundle)| json!({"gamekey": key, "bundle": bundle}))
        .collect();
    let raw = json!({
        "title": b.title,
        "source": "humble_bundle",
        "source_id": machine_name,
        "formats": formats,
        // Humble exposes none of these; `enrich = true` can fill them.
        "authors": [],
        "isbn": null,
        "cover_url": null,
        "orders": orders,
        "acquired_at": b.created,
    });
    let mut item = BackupItem::new(machine_name, "book", raw).ok()?;
    item.title = Some(b.title.clone());
    item.tags = std::iter::once("humble_bundle".to_string())
        .chain(b.formats.iter().cloned())
        .collect();
    // Humble's `created` is a zone-less ISO timestamp; it is UTC.
    item.created_at = b.created.as_deref().and_then(|c| {
        let c = c.trim_end_matches('Z');
        dbs_core::parse_iso(Some(&format!("{c}Z")))
    });
    Some(item)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Reads the session cookie file and returns the `Cookie` header for Humble.
fn session_cookie(ctx: &RunContext) -> Result<String, ConnectorError> {
    let path = ctx.secrets.get(SECRET_KEY)?;
    let text = std::fs::read_to_string(path).map_err(|e| {
        ConnectorError::Auth(format!(
            "cannot read {SECRET_KEY} ({path}): {e} — sign in to Humble Bundle again"
        ))
    })?;
    let header = dbs_connector_support::cookie_header(&text, COOKIE_HOST, COOKIE_PATH, now_unix());
    if !header.contains(&format!("{SESSION_COOKIE}=")) {
        return Err(ConnectorError::Auth(format!(
            "no live {SESSION_COOKIE} cookie in {path} ({}) — sign in to Humble Bundle again",
            dbs_connector_support::cookie_diagnosis(&text, SESSION_COOKIE, now_unix())
        )));
    }
    Ok(header)
}

impl Connector for HumbleConnector {
    fn type_name(&self) -> &str {
        "humble"
    }

    fn display_name(&self) -> &str {
        "Humble Bundle (ebooks)"
    }

    fn description(&self) -> &str {
        "The ebooks you own on Humble Bundle: title, formats and the bundles they came from."
    }

    fn docs_url(&self) -> &str {
        "https://github.com/baileyrd/Library"
    }

    fn setup_hint(&self) -> &str {
        "Click 'Humble Bundle login' to sign in once; the session is saved as a cookies file \
         (HUMBLE_COOKIES_FILE). Sign in again if a run reports the session expired."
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

    fn auth_capture(&self) -> Option<&dbs_core::AuthCapture> {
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
            paginated: false,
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
        Box::new(self.collect_events(ctx).into_iter())
    }
}

impl HumbleConnector {
    fn collect_events(&self, ctx: &RunContext) -> Vec<Result<FetchEvent, ConnectorError>> {
        let Some(http) = ctx.http.as_ref() else {
            return vec![Err(ConnectorError::Config(
                "Humble connector requires managed HTTP".to_string(),
            ))];
        };
        let cookie = match session_cookie(ctx) {
            Ok(c) => c,
            Err(e) => return vec![Err(e)],
        };
        let keys = match self.order_keys(http, &cookie) {
            Ok(k) => k,
            Err(e) => return vec![Err(e)],
        };

        let mut books = BTreeMap::new();
        let mut partial = keys.is_empty();
        for key in &keys {
            let loaded = self
                .get(
                    http,
                    &cookie,
                    &format!("/api/v1/order/{key}?ajax=true&all_tpkds=true"),
                )
                .and_then(|body| {
                    serde_json::from_str::<Order>(&body).map_err(|e| {
                        ConnectorError::Transient(format!("unparseable order {key}: {e}"))
                    })
                });
            match loaded {
                Ok(order) => merge_order(&mut books, key, order),
                // A dead session fails every order; stop instead of grinding on.
                Err(e @ ConnectorError::Auth(_)) => return vec![Err(e)],
                Err(e) => {
                    eprintln!("humble: order {key} skipped ({e}) — deletion detection skipped");
                    partial = true;
                }
            }
        }

        let mut enricher = Enricher::new(&self.enrich, ctx);
        let mut out = Vec::with_capacity(books.len() + 2);
        let mut live = HashSet::new();
        for (machine_name, book) in &books {
            if let Some(mut item) = to_item(machine_name, book) {
                if let Some(e) = enricher.as_mut() {
                    e.apply(&mut item);
                }
                live.insert(machine_name.clone());
                out.push(Ok(FetchEvent::Item(item)));
            } else {
                // A blank identity cannot be stored; the view is incomplete.
                partial = true;
            }
        }
        if let Some(e) = &enricher {
            let note = format!("{} books", live.len());
            out.push(Ok(FetchEvent::Checkpoint(e.checkpoint(Value::Null, &note))));
        }
        if !partial {
            out.push(Ok(FetchEvent::ReconcileMarker(ReconcileMarker::new(live))));
        }
        out
    }
}

#[cfg(test)]
mod tests;
