//! Humble Bundle connector: backs up the ebooks you own, as `book` items.
//! Ported from the Humble source of [baileyrd/Library](https://github.com/baileyrd/Library).
//!
//! Humble has no public API. Its web app (rebuilt in November 2026, which
//! removed the old `/api/v1/` order API) renders the library server-side:
//! `/home/library` embeds the list of purchases and `/home/library/<id>` one
//! purchase's entitlements, both as React Server Components payload chunks.
//! Auth is the `ory_session_*` cookie. Set `HUMBLE_COOKIES_FILE` to a
//! Netscape `cookies.txt` — the in-app "Sign in here" capture
//! (`browser_cookies`) writes exactly that file.
//!
//! One item per ebook, keyed by the download key without its format suffix
//! (the old API's `machine_name`; one bundle holds many books, so the
//! purchase id is not an identity). A book owned via several purchases is one
//! item whose formats are the union and whose `orders` lists each purchase.
//! Signed download URLs are deliberately not stored: they expire and would
//! churn every run. The pages give no purchase date.
//!
//! A purchase that only hands out keys to redeem elsewhere names no books:
//! it becomes one `key_bundle` item with the bundle name and tiers. Key
//! values are never read or stored.
//!
//! Full enumeration, so a [`ReconcileMarker`] soft-deletes books that left
//! the account. It is withheld when any purchase failed to load (a partial
//! view must not sweep), when the library lists no purchases at all, and at
//! [`LIST_LIMIT`] purchases, where the list may have been cut off.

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
const COOKIE_PATH: &str = "/home/library";
/// What Humble's login sets; the suffix is its Ory project name.
const SESSION_COOKIE: &str = "ory_session_stoiccohens510ht9xek";
const SESSION_PREFIX: &str = "ory_session_";
/// The site's own library views page by 50.
const LIST_LIMIT: usize = 50;
const SECRET_KEY: &str = "HUMBLE_COOKIES_FILE";
const UA: &str = "library-inventory/0.1";

#[derive(Deserialize)]
struct PurchaseStub {
    id: String,
}

#[derive(Deserialize)]
struct Purchase {
    #[serde(default)]
    title: String,
    entitlements: Entitlements,
}

#[derive(Deserialize)]
struct Entitlements {
    // Required: a changed or truncated payload must fail the purchase, not
    // read as one with no books (which would let the sweep delete them).
    downloads: Vec<Entitlement>,
    // Missing key data is not proof that a purchase has no key entitlements.
    keys: Vec<KeyStub>,
}

/// Only the title: the key itself must not reach storage.
#[derive(Deserialize)]
struct KeyStub {
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
struct Entitlement {
    #[serde(default)]
    title: String,
    // An array of files, or the string "$undefined" when there are none.
    downloads: Value,
}

#[derive(Deserialize)]
struct Download {
    key: String,
    platform: String,
    #[serde(default, rename = "downloadStruct")]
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
            item_kinds: vec![
                ItemKind {
                    name: "book".to_string(),
                    display_name: "Book".to_string(),
                    description: "An owned ebook".to_string(),
                },
                ItemKind {
                    name: "key_bundle".to_string(),
                    display_name: "Key bundle".to_string(),
                    description: "A purchase redeemed elsewhere; its books are not listed"
                        .to_string(),
                },
            ],
            auth_capture: dbs_core::AuthCapture {
                kind: "browser_cookies".to_string(),
                secret_key: SECRET_KEY.to_string(),
                login_url: format!("{DEFAULT_BASE_URL}/login"),
                label: "Humble Bundle login".to_string(),
                per_source: true,
                // Only a signed-in session has it: refuse to save a capture
                // without it instead of replacing a working one.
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

    /// A library page's decoded payload.
    fn page(
        &self,
        http: &RefCell<ManagedHttpClient>,
        cookie: &str,
        path: &str,
    ) -> Result<String, ConnectorError> {
        let url = format!("{}{path}", self.base_url);
        let expected = reqwest::Url::parse(&url)
            .map_err(|_| ConnectorError::Config("invalid Humble library URL".to_string()))?;
        let response = http
            .borrow_mut()
            .request(reqwest::Method::GET, &url, |b| {
                b.header("Cookie", cookie)
                    .header("User-Agent", UA)
                    .header("Accept", "text/html")
            })
            .map_err(classify)?;
        if response.url() != &expected {
            return Err(ConnectorError::Transient(
                "Humble library response URL did not match the request".to_string(),
            ));
        }
        let html = response
            .text()
            .map_err(|e| ConnectorError::Transient(format!("unreadable response: {e}")))?;
        Ok(payload(&html))
    }

    fn purchase_ids(
        &self,
        http: &RefCell<ManagedHttpClient>,
        cookie: &str,
    ) -> Result<Vec<String>, ConnectorError> {
        let page = self.page(http, cookie, "/home/library")?;
        let stubs: Vec<PurchaseStub> = value_of(&page, "bundleItems")?;
        Ok(stubs.into_iter().map(|s| s.id).collect())
    }

    fn purchase(
        &self,
        http: &RefCell<ManagedHttpClient>,
        cookie: &str,
        id: &str,
    ) -> Result<Purchase, ConnectorError> {
        // The id goes into a URL path: take nothing that could leave it.
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(ConnectorError::Transient(format!("odd purchase id {id:?}")));
        }
        let page = self.page(http, cookie, &format!("/home/library/{id}"))?;
        let purchase: Purchase = value_of(&page, "userLibraryItem")?;
        // The URL's id is the page's `productEntitlementId`; the item's own
        // `id` is a different one. Some payloads may omit it: the response
        // URL has already been checked.
        let found = value_of::<String>(&page, "productEntitlementId").ok();
        if found.is_some_and(|found| found != id) {
            return Err(ConnectorError::Transient(
                "Humble library response purchase ID did not match the request".to_string(),
            ));
        }
        Ok(purchase)
    }
}

/// Joins the `self.__next_f.push([1,"…"])` chunks of a page.
fn payload(html: &str) -> String {
    const PUSH: &str = "self.__next_f.push([1,";
    html.match_indices(PUSH)
        .filter_map(|(at, _)| {
            serde_json::Deserializer::from_str(&html[at + PUSH.len()..])
                .into_iter::<String>()
                .next()?
                .ok()
        })
        .collect()
}

/// The JSON value of the payload's first `"key":`. A signed-out page is still
/// a 200, told apart by its `logged_in` flag.
fn value_of<T: serde::de::DeserializeOwned>(page: &str, key: &str) -> Result<T, ConnectorError> {
    if !page.contains("\"logged_in\":true") {
        return Err(expired());
    }
    let changed = |why: String| {
        ConnectorError::Transient(format!(
            "Humble Bundle page has no readable {key} ({why}) — the site may have changed"
        ))
    };
    let marker = format!("\"{key}\":");
    let at = page
        .find(&marker)
        .ok_or_else(|| changed("missing".to_string()))?;
    serde_json::Deserializer::from_str(&page[at + marker.len()..])
        .into_iter::<T>()
        .next()
        .ok_or_else(|| changed("empty".to_string()))?
        .map_err(|e| changed(e.to_string()))
}

/// The payload doubles a leading `$` to tell text from references.
fn unescape(text: &str) -> &str {
    if text.starts_with("$$") {
        &text[1..]
    } else {
        text
    }
}

fn expired() -> ConnectorError {
    ConnectorError::Auth(
        "Humble Bundle did not show the library — sign in again to refresh the session".to_string(),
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

/// `"crafting_ebook"` → `"crafting"`.
fn machine_name(key: &str) -> &str {
    ["_ebook", "_pdf", "_epub", "_mobi"]
        .iter()
        .find_map(|suffix| key.strip_suffix(suffix))
        .unwrap_or(key)
}

/// A purchase that gave only keys.
struct KeyBundle {
    title: String,
    tiers: Vec<String>,
}

fn key_bundle_item(id: &str, b: &KeyBundle) -> Option<BackupItem> {
    let raw = json!({
        "title": b.title,
        "source": "humble_bundle",
        "source_id": id,
        "tiers": b.tiers,
    });
    let mut item = BackupItem::new(format!("bundle:{id}"), "key_bundle", raw).ok()?;
    item.title = Some(b.title.clone());
    item.tags = vec!["humble_bundle".to_string()];
    Some(item)
}

/// Folds one purchase's ebooks into `books`; keys, games and other products
/// are skipped, and a purchase with keys and no ebook is noted in
/// `key_bundles`. Fails on file lists it cannot read.
fn merge_purchase(
    books: &mut BTreeMap<String, Book>,
    key_bundles: &mut BTreeMap<String, KeyBundle>,
    id: &str,
    purchase: Purchase,
) -> Result<(), ConnectorError> {
    let bundle = unescape(&purchase.title).to_string();
    let mut has_ebook = false;
    for entitlement in purchase.entitlements.downloads {
        if entitlement.downloads.as_str() == Some("$undefined") {
            continue;
        }
        let files: Vec<Download> = serde_json::from_value(entitlement.downloads)
            .map_err(|e| ConnectorError::Transient(format!("unreadable file list: {e}")))?;
        let ebooks: Vec<&Download> = files.iter().filter(|d| d.platform == "ebook").collect();
        let formats: BTreeSet<String> = ebooks
            .iter()
            .flat_map(|d| &d.download_struct)
            .map(|ds| normalize_format(&ds.name))
            .collect();
        let Some(key) = ebooks.iter().map(|d| d.key.as_str()).min() else {
            continue;
        };
        if formats.is_empty() {
            continue;
        }
        has_ebook = true;
        let book = books
            .entry(machine_name(key).to_string())
            .or_insert_with(|| Book {
                title: unescape(&entitlement.title).to_string(),
                formats: BTreeSet::new(),
                orders: BTreeSet::new(),
            });
        book.formats.extend(formats);
        book.orders.insert((id.to_string(), bundle.clone()));
    }
    let keys = purchase.entitlements.keys;
    if !has_ebook && !keys.is_empty() {
        let tiers = keys
            .iter()
            .map(|k| unescape(&k.title).to_string())
            .collect();
        let title = bundle;
        key_bundles.insert(id.to_string(), KeyBundle { title, tiers });
    }
    Ok(())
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
        "acquired_at": null,
    });
    let mut item = BackupItem::new(machine_name, "book", raw).ok()?;
    item.title = Some(b.title.clone());
    item.tags = std::iter::once("humble_bundle".to_string())
        .chain(b.formats.iter().cloned())
        .collect();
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
    if !header.contains(SESSION_PREFIX) {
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
        let ids = match self.purchase_ids(http, &cookie) {
            Ok(ids) => ids,
            Err(e) => return vec![Err(e)],
        };

        let mut books = BTreeMap::new();
        let mut key_bundles = BTreeMap::new();
        let mut partial = ids.is_empty() || ids.len() >= LIST_LIMIT;
        let mut failed = 0;
        let mut first_failure = None;
        for id in &ids {
            let loaded = self
                .purchase(http, &cookie, id)
                .and_then(|p| merge_purchase(&mut books, &mut key_bundles, id, p));
            match loaded {
                Ok(()) => {}
                // A dead session fails every purchase; stop instead of grinding on.
                Err(e @ ConnectorError::Auth(_)) => return vec![Err(e)],
                Err(e) => {
                    eprintln!("humble: purchase {id} skipped ({e}) — deletion detection skipped");
                    partial = true;
                    failed += 1;
                    first_failure.get_or_insert(e);
                }
            }
        }
        // The host drops stderr on success: a run that read nothing must fail.
        if failed == ids.len() {
            if let Some(e) = first_failure {
                return vec![Err(e)];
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
        let book_count = live.len();
        for (id, bundle) in &key_bundles {
            if let Some(item) = key_bundle_item(id, bundle) {
                live.insert(format!("bundle:{id}"));
                out.push(Ok(FetchEvent::Item(item)));
            }
        }
        if let Some(e) = &enricher {
            let note = format!("{book_count} books");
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
