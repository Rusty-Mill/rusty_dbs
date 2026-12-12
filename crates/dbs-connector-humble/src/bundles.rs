//! Humble Bundle's public book bundles, for "check before buying".
//!
//! Unlike the order API this needs no session: a bundle's contents are a
//! public marketing page, not account data. A bundle page embeds its data as
//! JSON in `<script id="webpack-bundle-page-data">`, and the `/books`
//! storefront lists the bundles on sale in `<script id="landingPage-json-data">`.
//! Both are reverse-engineered (Library's), so a layout change surfaces as an
//! error naming the missing tag rather than as an empty list.
//!
//! Parsing is pure and tested on fixtures; [`fetch_bundle_contents`] and
//! [`fetch_active_bundle_urls`] are the thin I/O around it.

use std::collections::{HashMap, HashSet};
use std::fmt;

use scraper::{Html, Selector};
use serde::Deserialize;

const UA: &str = "library-inventory/0.1";
pub const BOOKS_LISTING_URL: &str = "https://www.humblebundle.com/books";

/// Why a bundle could not be read.
#[derive(Debug, PartialEq, Eq)]
pub struct BundleError(pub String);

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BundleError {}

type Result<T> = std::result::Result<T, BundleError>;

fn err(msg: impl Into<String>) -> BundleError {
    BundleError(msg.into())
}

/// One ebook listed in a bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleItem {
    pub title: String,
    pub authors: Vec<String>,
}

/// A bundle's name and its ebooks (no formats, ISBN or cover).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleContents {
    pub bundle_name: String,
    pub items: Vec<BundleItem>,
}

#[derive(Deserialize)]
struct PageData {
    #[serde(rename = "bundleData")]
    bundle_data: BundleData,
}

#[derive(Deserialize)]
struct BundleData {
    basic_data: BasicData,
    #[serde(default)]
    tier_item_data: HashMap<String, TierItem>,
}

#[derive(Deserialize)]
struct BasicData {
    human_name: String,
}

#[derive(Deserialize)]
struct TierItem {
    human_name: String,
    /// Real books are `"ebook"`; donation sliders and upsells omit it or use
    /// another value, which is what separates books from bundle chrome.
    #[serde(default)]
    item_content_type: Option<String>,
    #[serde(default)]
    developers: Vec<Developer>,
}

#[derive(Deserialize)]
struct Developer {
    #[serde(rename = "developer-name")]
    name: String,
}

/// The JSON text of the `<script id=…>` tag, or an error naming the tag.
fn script_json(html: &str, id: &str, what: &str) -> Result<String> {
    let doc = Html::parse_document(html);
    let sel =
        Selector::parse(&format!("script#{id}")).map_err(|e| err(format!("selector: {e:?}")))?;
    doc.select(&sel)
        .next()
        .map(|s| s.text().collect::<String>())
        .ok_or_else(|| {
            err(format!(
                "{what} has no {id} script tag — wrong URL, or Humble changed its layout"
            ))
        })
}

/// Reads a bundle landing page's name and ebooks (sorted by title).
pub fn parse_bundle_page(html: &str) -> Result<BundleContents> {
    let json = script_json(html, "webpack-bundle-page-data", "the bundle page")?;
    let page: PageData =
        serde_json::from_str(&json).map_err(|e| err(format!("unreadable bundle data: {e}")))?;
    let mut items: Vec<BundleItem> = page
        .bundle_data
        .tier_item_data
        .into_values()
        .filter(|i| i.item_content_type.as_deref() == Some("ebook"))
        .map(|i| BundleItem {
            title: i.human_name,
            authors: i.developers.into_iter().map(|d| d.name).collect(),
        })
        .collect();
    items.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(BundleContents {
        bundle_name: page.bundle_data.basic_data.human_name,
        items,
    })
}

#[derive(Deserialize)]
struct Listing {
    data: ListingData,
}

#[derive(Deserialize)]
struct ListingData {
    books: ListingBooks,
}

#[derive(Deserialize)]
struct ListingBooks {
    #[serde(default)]
    mosaic: Vec<Section>,
}

#[derive(Deserialize)]
struct Section {
    #[serde(default)]
    products: Vec<Product>,
}

#[derive(Deserialize)]
struct Product {
    category: String,
    product_url: String,
}

/// Full URLs of the bundles on the `/books` storefront (sorted, deduped).
/// Only `category == "bundle"` products: single-book listings have no bundle page.
pub fn parse_active_bundle_urls(html: &str) -> Result<Vec<String>> {
    let json = script_json(html, "landingPage-json-data", "the books listing")?;
    let page: Listing =
        serde_json::from_str(&json).map_err(|e| err(format!("unreadable listing data: {e}")))?;
    let urls: HashSet<String> = page
        .data
        .books
        .mosaic
        .into_iter()
        .flat_map(|s| s.products)
        .filter(|p| p.category == "bundle")
        .map(|p| format!("https://www.humblebundle.com{}", p.product_url))
        .collect();
    let mut urls: Vec<String> = urls.into_iter().collect();
    urls.sort();
    Ok(urls)
}

/// Accepts only `humblebundle.com` URLs: the argument is user input.
pub fn validate_bundle_url(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| err(format!("not a valid URL: {url}")))?;
    let ok = parsed.scheme() == "https"
        && parsed
            .host_str()
            .is_some_and(|h| h == "humblebundle.com" || h.ends_with(".humblebundle.com"));
    if ok {
        Ok(())
    } else {
        Err(err(format!("not an https humblebundle.com URL: {url}")))
    }
}

/// Titles that read as fiction or comics. Humble's pages carry no genre, so
/// this is a title-keyword heuristic: it misses unlabelled fiction and can
/// flag an odd technical title ("Fantasy Football Analytics"). Single words
/// match whole words; phrases match as substrings.
pub fn is_fiction_or_comic(title: &str) -> bool {
    const KEYWORDS: [&str; 14] = [
        "comic",
        "comics",
        "graphic novel",
        "manga",
        "novel",
        "trilogy",
        "saga",
        "chronicles",
        "fantasy",
        "science fiction",
        "sci-fi",
        "scifi",
        "thriller",
        "short stories",
    ];
    let lower = title.to_lowercase();
    let words: HashSet<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    KEYWORDS.iter().any(|kw| {
        if kw.chars().all(char::is_alphanumeric) {
            words.contains(kw)
        } else {
            lower.contains(kw)
        }
    })
}

/// Whether `bundle_name` contains any non-blank term (case-insensitive),
/// e.g. `software` to hide the recurring non-book bundles in the Books listing.
pub fn matches_excluded(bundle_name: &str, terms: &[String]) -> bool {
    let lower = bundle_name.to_lowercase();
    terms
        .iter()
        .any(|t| !t.trim().is_empty() && lower.contains(&t.trim().to_lowercase()))
}

fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(UA)
        .build()
        .map_err(|e| err(format!("cannot build HTTP client: {e}")))
}

fn fetch_page(client: &reqwest::blocking::Client, url: &str) -> Result<String> {
    let response = client
        .get(url)
        .send()
        .map_err(|e| err(format!("cannot fetch {url}: {e}")))?;
    if !response.status().is_success() {
        return Err(err(format!("{url} answered HTTP {}", response.status())));
    }
    response
        .text()
        .map_err(|e| err(format!("cannot read {url}: {e}")))
}

/// Fetches and reads one bundle page (`https://www.humblebundle.com/books/<slug>`).
pub fn fetch_bundle_contents(url: &str) -> Result<BundleContents> {
    validate_bundle_url(url)?;
    parse_bundle_page(&fetch_page(&client()?, url)?)
}

/// URLs of every book bundle currently on sale.
pub fn fetch_active_bundle_urls() -> Result<Vec<String>> {
    parse_active_bundle_urls(&fetch_page(&client()?, BOOKS_LISTING_URL)?)
}

#[cfg(test)]
mod tests;
