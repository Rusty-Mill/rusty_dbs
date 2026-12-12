//! Ebook CSV connector: backs up ebooks you list in a CSV file, as `book`
//! items. Ported from the Kindle and manual-entry sources of
//! [baileyrd/Library](https://github.com/baileyrd/Library).
//!
//! Amazon has no official API for owned Kindle books, and the unofficial
//! routes need TLS-fingerprint evasion, so Kindle stays a file import (from
//! Amazon's "Request Your Information" export or hand-typed from "Manage
//! Your Content and Devices"). The same file shape serves manual entries
//! for books bought anywhere else: add a second source with its own file.
//!
//! Columns: `title` (required), `authors` and `formats` (`;`-separated),
//! `isbn`. Config (`[sources.NAME]`): `path` (required) and `store`
//! (a label tagged on every item; default `kindle`).
//!
//! Identity is the ISBN, else the normalized title, so re-reading an edited
//! file updates rows instead of duplicating them; a repeated identity keeps
//! its first row. Full enumeration: a [`ReconcileMarker`] soft-deletes rows
//! removed from the file, withheld when the file lists no books.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use dbs_connector_support::{EnrichConfig, Enricher};
use dbs_core::{
    BackupItem, Capabilities, Connector, ConnectorError, FetchEvent, ItemKind, ReconcileMarker,
    RunContext,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
struct Row {
    title: String,
    #[serde(default)]
    authors: String,
    #[serde(default)]
    isbn: String,
    #[serde(default)]
    formats: String,
}

pub struct EbookCsvConnector {
    path: Option<PathBuf>,
    store: String,
    enrich: EnrichConfig,
    item_kinds: Vec<ItemKind>,
}

impl Default for EbookCsvConnector {
    fn default() -> Self {
        Self {
            path: None,
            store: "kindle".to_string(),
            enrich: EnrichConfig::default(),
            item_kinds: vec![ItemKind {
                name: "book".to_string(),
                display_name: "Book".to_string(),
                description: "An owned ebook".to_string(),
            }],
        }
    }
}

fn split_list(s: &str, lower: bool) -> Vec<String> {
    s.split(';')
        .map(|p| {
            if lower {
                p.trim().to_lowercase()
            } else {
                p.trim().to_string()
            }
        })
        .filter(|p| !p.is_empty())
        .collect()
}

fn normalize_title(t: &str) -> String {
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `(external_id, item)`, or `None` for a row with no title.
fn to_item(row: Row, store: &str) -> Option<(String, BackupItem)> {
    let title = row.title.trim().to_string();
    if title.is_empty() {
        return None;
    }
    let isbn = Some(row.isbn.trim().to_string()).filter(|i| !i.is_empty());
    let id = isbn
        .clone()
        .unwrap_or_else(|| format!("title:{}", normalize_title(&title)));
    let authors = split_list(&row.authors, false);
    let formats = split_list(&row.formats, true);
    let raw = json!({
        "title": title, "authors": authors, "isbn": isbn, "formats": formats, "cover_url": null, "store": store,
    });
    let mut item = BackupItem::new(id.clone(), "book", raw).ok()?;
    item.title = Some(title);
    item.body = (!authors.is_empty()).then(|| authors.join(", "));
    item.tags = std::iter::once(store.to_string()).chain(formats).collect();
    Some((id, item))
}

fn read_books(
    path: &std::path::Path,
    store: &str,
) -> Result<BTreeMap<String, BackupItem>, ConnectorError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        ConnectorError::Config(format!("cannot read CSV at {}: {e}", path.display()))
    })?;
    let mut books = BTreeMap::new();
    for (n, row) in csv::Reader::from_reader(text.as_bytes())
        .deserialize::<Row>()
        .enumerate()
    {
        let row = row.map_err(|e| {
            ConnectorError::Config(format!("{} row {}: {e}", path.display(), n + 1))
        })?;
        if let Some((id, item)) = to_item(row, store) {
            books.entry(id).or_insert(item);
        }
    }
    Ok(books)
}

impl Connector for EbookCsvConnector {
    fn type_name(&self) -> &str {
        "ebook_csv"
    }

    fn display_name(&self) -> &str {
        "Ebooks from a CSV file"
    }

    fn description(&self) -> &str {
        "Ebooks listed in a CSV file: a Kindle export, or books you add by hand."
    }

    fn docs_url(&self) -> &str {
        "https://github.com/baileyrd/Library"
    }

    fn setup_hint(&self) -> &str {
        "Set path to a CSV with columns title,authors,isbn,formats (authors and formats are \
         ';'-separated). Set store to label the books (default kindle)."
    }

    fn wants_managed_http(&self) -> bool {
        true // only for optional Open Library enrichment
    }

    fn item_kinds(&self) -> &[ItemKind] {
        &self.item_kinds
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_incremental: false,
            supports_full_enumeration: true,
            supports_native_deletes: false,
            produces_media: false,
            items_mutable: true,
            requires_auth: false,
            paginated: false,
            ..Capabilities::default()
        }
    }

    fn config_schema(&self) -> Value {
        let mut properties = EnrichConfig::schema_properties();
        properties["path"] = json!({"type": "string", "description": "CSV file with columns title,authors,isbn,formats."});
        properties["store"] = json!({"type": "string", "default": "kindle", "description": "Label tagged on every book (e.g. kindle, manual)."});
        json!({"type": "object", "properties": properties, "required": ["path"]})
    }

    fn configure(&mut self, options: &HashMap<String, Value>) -> Result<(), ConnectorError> {
        let text = |key: &str| -> Result<Option<String>, ConnectorError> {
            let Some(v) = options.get(key) else {
                return Ok(None);
            };
            v.as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| {
                    ConnectorError::Config(format!(
                        "sources.<name>.{key} must be a non-empty string, got {v}"
                    ))
                })
        };
        if let Some(p) = text("path")? {
            self.path = Some(PathBuf::from(p));
        }
        if let Some(s) = text("store")? {
            self.store = s;
        }
        self.enrich.configure(options)
    }

    fn fetch<'a>(
        &'a mut self,
        ctx: &'a RunContext,
    ) -> Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + 'a> {
        let books = self
            .path
            .as_deref()
            .ok_or_else(|| ConnectorError::Config("set sources.<name>.path to a CSV file".into()))
            .and_then(|p| read_books(p, &self.store));
        let mut books = match books {
            Ok(b) => b,
            Err(e) => return Box::new(std::iter::once(Err(e))),
        };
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
        Box::new(out.into_iter().map(Ok))
    }
}

#[cfg(test)]
mod tests;
