//! Shared plumbing for the link-list exporters (html, bookmarks, opml):
//! live items with a URL, grouped by source. Tombstones (deleted items)
//! are skipped — these formats are snapshots, not change feeds.

use std::collections::BTreeMap;

use crate::storage::ItemRow;
use crate::timeutil::parse_iso;

use super::ExportSource;

pub(super) struct Link {
    pub title: String,
    pub url: String,
    pub tags: Vec<String>,
    /// Unix seconds of `created_at`, if parseable.
    pub added: Option<i64>,
}

fn str_of<'a>(row: &'a ItemRow, key: &str) -> Option<&'a str> {
    row.get(key)?.as_str().filter(|s| !s.is_empty())
}

/// Connector-supplied URLs are untrusted: never emit script-bearing ones.
fn is_executable_scheme(url: &str) -> bool {
    let u: String = url
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect::<String>()
        .to_ascii_lowercase();
    ["javascript:", "data:", "vbscript:"]
        .iter()
        .any(|p| u.starts_with(p))
}

fn link_of(row: &ItemRow) -> Option<Link> {
    if row.get("deleted").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let url = str_of(row, "url")?.to_string();
    if is_executable_scheme(&url) {
        return None;
    }
    let tags = row
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Some(Link {
        title: str_of(row, "title").unwrap_or(&url).to_string(),
        added: parse_iso(str_of(row, "created_at")).map(|t| t.as_second()),
        tags,
        url,
    })
}

/// Links per source name, sources sorted, items in source order.
pub(super) fn links_by_source(source: &dyn ExportSource) -> BTreeMap<String, Vec<Link>> {
    let mut out: BTreeMap<String, Vec<Link>> = BTreeMap::new();
    for row in source.items() {
        let name = str_of(&row, "source").unwrap_or("unknown").to_string();
        if let Some(link) = link_of(&row) {
            out.entry(name).or_default().push(link);
        }
    }
    out
}

/// Escapes text for an HTML/XML text node or double-quoted attribute.
pub(super) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Test helper: all values of attribute `name` in `doc`, unescaped.
#[cfg(test)]
pub(super) fn attr_values(doc: &str, name: &str) -> Vec<String> {
    let pat = format!("{name}=\"");
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(i) = rest.find(&pat) {
        rest = &rest[i + pat.len()..];
        let end = rest.find('"').unwrap();
        out.push(
            rest[..end]
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .replace("&amp;", "&"),
        );
        rest = &rest[end..];
    }
    out
}

/// Test helper: an in-memory source of the given rows.
#[cfg(test)]
pub(super) struct TestSource(pub Vec<ItemRow>);

#[cfg(test)]
impl ExportSource for TestSource {
    fn items(&self) -> Box<dyn Iterator<Item = ItemRow> + '_> {
        Box::new(self.0.iter().cloned())
    }
    fn revisions(&self) -> Box<dyn Iterator<Item = ItemRow> + '_> {
        Box::new(std::iter::empty())
    }
    fn media_blobs(&self) -> Box<dyn Iterator<Item = ItemRow> + '_> {
        Box::new(std::iter::empty())
    }
    fn manifest(&self) -> ItemRow {
        ItemRow::new()
    }
}

/// Test helper: a link row.
#[cfg(test)]
pub(super) fn test_row(source: &str, title: &str, url: &str, deleted: bool) -> ItemRow {
    let mut r = ItemRow::new();
    r.insert("source".into(), source.into());
    r.insert("title".into(), title.into());
    r.insert("url".into(), url.into());
    r.insert("tags".into(), serde_json::json!(["a", "b&c"]));
    r.insert("created_at".into(), "2026-01-02T03:04:05Z".into());
    r.insert("deleted".into(), deleted.into());
    r
}
