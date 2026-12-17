//! Manning connector: backs up the books you own on Manning, as `book`
//! items. Ported from the Manning source of
//! [baileyrd/Library](https://github.com/baileyrd/Library).
//!
//! Manning has no JSON API for entitlements. The account dashboard page
//! arrives with an empty table and fills it from
//! `/dashboard/getLicensesAjax`, an HTML fragment of one `tr.license-row` per
//! product; that fragment is what this scrapes, authenticated by the browser
//! session. Set `MANNING_COOKIES_FILE` to a Netscape `cookies.txt` — the
//! in-app "Sign in here" capture (`browser_cookies`) writes exactly that
//! file.
//!
//! Identity is the product slug of the row's `/books/<slug>` link, falling
//! back to `title:<normalized title>`. MEAP (early access) books are tagged
//! `meap`. ISBN and formats are not on the dashboard.
//!
//! The site's session cookie lapses long before the sign-in does, and is
//! replaced by a `Set-Cookie` on a redirect of the dashboard page. So the
//! dashboard is loaded first and redirects are followed here, keeping new
//! cookies; the list request then carries the fresh session.
//!
//! A signed-out request is redirected to the login host, which is never
//! followed: that, or a list answered from any URL but the one asked for, is
//! an Auth error. A non-empty fragment with no product
//! row is an error too, so a changed layout fails loudly instead of looking
//! like an empty library.
//!
//! Full enumeration, so a [`ReconcileMarker`] soft-deletes books that left
//! the account. It requires a nonempty list of recognized product rows,
//! each with a title and stable slug.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbs_connector_support::{EnrichConfig, Enricher};
use dbs_core::{
    AuthCapture, BackupItem, Capabilities, Connector, ConnectorError, FetchEvent, ItemKind,
    ManagedHttpClient, ReconcileMarker, RunContext,
};
use scraper::{Html, Selector};
use serde_json::{json, Value};

const DEFAULT_BASE_URL: &str = "https://www.manning.com";
const DASHBOARD_PATH: &str = "/dashboard/index";
const LICENSES_PATH: &str = "/dashboard/getLicensesAjax?order=lastUpdated&sort=desc&filter=book";
const COOKIE_HOST: &str = "www.manning.com";
const SECRET_KEY: &str = "MANNING_COOKIES_FILE";
const UA: &str = "library-inventory/0.1";
const MAX_REDIRECTS: usize = 5;

pub struct ManningConnector {
    base_url: String,
    enrich: EnrichConfig,
    secret_keys: Vec<String>,
    item_kinds: Vec<ItemKind>,
    auth_capture: AuthCapture,
}

impl Default for ManningConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ManningConnector {
    pub fn new() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            enrich: EnrichConfig::default(),
            secret_keys: vec![SECRET_KEY.to_string()],
            item_kinds: vec![ItemKind {
                name: "book".to_string(),
                display_name: "Book".to_string(),
                description: "An owned book (or MEAP)".to_string(),
            }],
            auth_capture: AuthCapture {
                kind: "browser_cookies".to_string(),
                secret_key: SECRET_KEY.to_string(),
                login_url: format!("{DEFAULT_BASE_URL}/dashboard"),
                label: "Manning login".to_string(),
                per_source: true,
                ..Default::default()
            },
        }
    }

    /// Overrides the site base URL (tests point it at a mock server).
    pub fn with_base_url(mut self, base: impl Into<String>) -> Self {
        self.base_url = base.into();
        self
    }

    /// GET `path`, following redirects within the site and keeping the
    /// cookies they set. Returns the final URL and body.
    fn get(
        &self,
        http: &mut ManagedHttpClient,
        cookies: &mut BTreeMap<String, String>,
        path: &str,
    ) -> Result<(reqwest::Url, String), ConnectorError> {
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base_url))
            .map_err(|_| ConnectorError::Config("invalid Manning URL".to_string()))?;
        let origin = url.origin();
        for _ in 0..=MAX_REDIRECTS {
            let header = cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            let response = http
                .request(reqwest::Method::GET, url.as_str(), |b| {
                    b.header("Cookie", &header)
                        .header("User-Agent", UA)
                        .header("X-Requested-With", "XMLHttpRequest")
                })
                .map_err(classify)?;
            for set in response.headers().get_all(reqwest::header::SET_COOKIE) {
                let pair = set.to_str().ok().and_then(|s| s.split(';').next());
                if let Some((name, value)) = pair.and_then(|p| p.split_once('=')) {
                    cookies.insert(name.trim().to_string(), value.trim().to_string());
                }
            }
            if !response.status().is_redirection() {
                return response
                    .text()
                    .map(|body| (url, body))
                    .map_err(|e| ConnectorError::Transient(format!("unreadable response: {e}")));
            }
            url = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|l| l.to_str().ok())
                .and_then(|l| url.join(l).ok())
                .filter(|next| next.origin() == origin)
                .ok_or_else(logged_out)?;
        }
        Err(logged_out())
    }

    fn licenses(&self, cookie: &str) -> Result<String, ConnectorError> {
        // The host's client follows redirects itself and drops their cookies.
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| ConnectorError::Config(format!("cannot build HTTP client: {e}")))?;
        let mut http = ManagedHttpClient::new(client);
        let mut cookies: BTreeMap<String, String> = cookie
            .split("; ")
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        self.get(&mut http, &mut cookies, DASHBOARD_PATH)?;
        let (url, body) = self.get(&mut http, &mut cookies, LICENSES_PATH)?;
        if !url.as_str().ends_with(LICENSES_PATH) {
            return Err(logged_out());
        }
        Ok(body)
    }

    fn collect_events(&self, ctx: &RunContext) -> Result<Vec<FetchEvent>, ConnectorError> {
        let cookie = session_cookie(ctx)?;
        let (mut books, complete) = parse_licenses(&self.licenses(&cookie)?)?;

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
        if complete && !live.is_empty() {
            out.push(FetchEvent::ReconcileMarker(ReconcileMarker::new(live)));
        }
        Ok(out)
    }
}

fn session_cookie(ctx: &RunContext) -> Result<String, ConnectorError> {
    let path = ctx.secrets.get(SECRET_KEY)?;
    let text = std::fs::read_to_string(path).map_err(|e| {
        ConnectorError::Auth(format!(
            "cannot read {SECRET_KEY} ({path}): {e} — sign in to Manning again"
        ))
    })?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let header =
        dbs_connector_support::cookie_header(&text, COOKIE_HOST, "/dashboard/getLicensesAjax", now);
    if header.is_empty() {
        return Err(ConnectorError::Auth(format!(
            "no live {COOKIE_HOST} cookies in {path} — sign in to Manning again"
        )));
    }
    Ok(header)
}

fn logged_out() -> ConnectorError {
    ConnectorError::Auth(
        "Manning did not return your product list — the session expired; sign in again".to_string(),
    )
}

fn classify(e: dbs_core::HttpError) -> ConnectorError {
    match e {
        dbs_core::HttpError::Exhausted(inner) => inner,
        dbs_core::HttpError::Status { error, .. } => match error.status().map(|s| s.as_u16()) {
            Some(401 | 403) => logged_out(),
            Some(status) => ConnectorError::Transient(format!("Manning error {status}")),
            None => ConnectorError::Transient(error.to_string()),
        },
        too_large @ dbs_core::HttpError::TooLarge { .. } => {
            ConnectorError::Transient(too_large.to_string())
        }
    }
}

fn selector(css: &str) -> Selector {
    // Constant selectors, covered by tests; failing here is a programming error.
    Selector::parse(css).unwrap_or_else(|e| unreachable!("bad selector {css}: {e:?}"))
}

fn normalize_title(t: &str) -> String {
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `"A, B Jr., Ph.D., and C Foreword by D"` → `["A", "B Jr., Ph.D.", "C"]`.
fn authors(line: &str) -> Vec<String> {
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.split("Foreword by").next().unwrap_or_default();
    let line = line.trim_start_matches("With chapters selected by ");
    let mut names: Vec<String> = Vec::new();
    for part in line.split(',').flat_map(|p| p.split(" and ")) {
        let part = part.trim().trim_start_matches("and ").trim();
        match names.last_mut() {
            Some(last) if matches!(part, "Jr." | "Sr." | "Ph.D." | "PhD" | "II" | "III") => {
                last.push_str(", ");
                last.push_str(part);
            }
            _ if !part.is_empty() => names.push(part.to_string()),
            _ => {}
        }
    }
    names
}

fn book_slug(href: &str) -> Option<&str> {
    let path = href.strip_prefix("/books/")?.split(['?', '#']).next()?;
    let slug = path.strip_suffix('/').unwrap_or(path);
    (slug.bytes().any(|b| b.is_ascii_alphanumeric())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)))
    .then_some(slug)
}

/// Returns readable items and whether every product row had a stable identity.
/// Rows sharing an identity fail.
fn parse_licenses(fragment: &str) -> Result<(BTreeMap<String, BackupItem>, bool), ConnectorError> {
    // Bare `<tr>`s are dropped by an HTML parser unless a table holds them.
    let doc = Html::parse_document(&format!("<table><tbody>{fragment}</tbody></table>"));
    let (rows, title_sel, link_sel, author_sel) = (
        selector("tr.license-row"),
        selector(".product-title"),
        selector(r#"a[href^="/books/"]"#),
        selector(".product-authorship"),
    );
    if !fragment.trim().is_empty() && doc.select(&rows).next().is_none() {
        return Err(ConnectorError::Transient(
            "Manning's product list has no readable rows — the site may have changed".to_string(),
        ));
    }
    let mut books = BTreeMap::new();
    // A layout change can leave recognizable product fields outside the rows we ingest.
    let product_fields = selector(
        r#".license-row, [is-meap], .product-title, .product-authorship, a[href^="/books/"]"#,
    );
    let mut complete = doc.select(&product_fields).all(|field| {
        std::iter::once(field)
            .chain(field.ancestors().filter_map(scraper::ElementRef::wrap))
            .find(|el| el.value().name() == "tr")
            .is_some_and(|row| rows.matches(&row))
    });
    for row in doc.select(&rows) {
        let title = row
            .select(&title_sel)
            .next()
            .map(|el| el.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        if title.is_empty() {
            complete = false;
            continue;
        }
        let meap = row.value().attr("is-meap") == Some("true");
        let mut slugs = row
            .select(&link_sel)
            .map(|a| a.value().attr("href").and_then(book_slug));
        let slug = slugs.next().flatten();
        complete &= slug.is_some() && slugs.all(|candidate| candidate == slug);
        let by = row
            .select(&author_sel)
            .next()
            .map(|el| authors(&el.text().collect::<String>()))
            .unwrap_or_default();
        let id = slug.map_or_else(
            || format!("title:{}", normalize_title(&title)),
            str::to_string,
        );
        let raw = json!({"title": title, "source": "manning", "source_id": slug, "is_meap": meap,
            "authors": by, "isbn": null, "cover_url": null});
        let Ok(mut item) = BackupItem::new(id.clone(), "book", raw) else {
            complete = false;
            continue;
        };
        item.title = Some(title);
        item.tags = std::iter::once("manning".to_string())
            .chain(meap.then(|| "meap".to_string()))
            .collect();
        if books.insert(id.clone(), item).is_some() {
            return Err(ConnectorError::Contract(format!(
                "two Manning rows share identity {id:?}; refusing a partial view"
            )));
        }
    }
    Ok((books, complete))
}

impl Connector for ManningConnector {
    fn type_name(&self) -> &str {
        "manning"
    }

    fn display_name(&self) -> &str {
        "Manning (books)"
    }

    fn description(&self) -> &str {
        "The books and MEAPs you own on Manning, read from your account dashboard."
    }

    fn docs_url(&self) -> &str {
        "https://github.com/baileyrd/Library"
    }

    fn setup_hint(&self) -> &str {
        "Click 'Manning login' to sign in once; the session is saved as a cookies file \
         (MANNING_COOKIES_FILE). Sign in again if a run reports the session expired."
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
        match self.collect_events(ctx) {
            Ok(events) => Box::new(events.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }
}

#[cfg(test)]
mod tests;
