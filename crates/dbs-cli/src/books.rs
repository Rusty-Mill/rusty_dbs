//! `dbs books` command handlers: queries over the book items the ebook
//! connectors (`humble`, `packt`, `manning`, `ebook_csv`, `library`) store.

use dbs_books::{cross_source_duplicates, Book};
use dbs_core::{ExportQuery, ItemRow, Storage};
use serde_json::{json, Value};

use super::*;

/// A stored `book` item as a [`Book`]; `None` for other kinds or an untitled row.
pub(super) fn book_from_row(row: &ItemRow) -> Option<Book> {
    let text = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if row.get("item_kind").and_then(Value::as_str) != Some("book") {
        return None;
    }
    let raw = row.get("raw");
    Some(Book {
        source: text(row.get("source"))?,
        id: text(row.get("external_id"))?,
        title: text(row.get("title")).or_else(|| text(raw.and_then(|r| r.get("title"))))?,
        isbn: text(raw.and_then(|r| r.get("isbn"))),
    })
}

/// Loads every live stored book across sources.
fn load_books(storage: &SqliteStorage) -> Result<Vec<Book>, dbs_core::DbsError> {
    let query = ExportQuery {
        item_types: Some(vec!["book".to_string()]),
        include_raw: true,
        ..Default::default()
    };
    Ok(storage
        .iter_items(&query)?
        .filter_map(|r| book_from_row(&r))
        .collect())
}

/// `dbs books duplicates`: books you hold in more than one source.
pub(super) fn cmd_books_duplicates(config_path: &Path, json_out: bool) -> i32 {
    let cfg = match load_config(config_path) {
        Ok(cfg) => cfg,
        Err(e) => return report_config_error(&e),
    };
    let mut storage = match SqliteStorage::open(&cfg.database_location()) {
        Ok(s) => s,
        Err(e) => return report_config_error(&e),
    };
    if let Err(e) = storage.migrate() {
        return report_config_error(&e);
    }
    let books = match load_books(&storage) {
        Ok(b) => b,
        Err(e) => return report_config_error(&e),
    };
    let pairs = cross_source_duplicates(&books);

    if json_out {
        let out: Vec<Value> = pairs
            .iter()
            .map(|p| {
                json!({
                    "reason": p.reason.to_string(),
                    "confidence": p.reason.confidence(),
                    "a": {"source": p.a.source, "id": p.a.id, "title": p.a.title},
                    "b": {"source": p.b.source, "id": p.b.id, "title": p.b.title},
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }
    if pairs.is_empty() {
        println!("No duplicates across {} books.", books.len());
        return 0;
    }
    for p in &pairs {
        println!(
            "{:<22} {} [{}]  ~  {} [{}]",
            p.reason.to_string(),
            p.a.title,
            p.a.source,
            p.b.title,
            p.b.source
        );
    }
    println!(
        "{} duplicate pair(s) across {} books.",
        pairs.len(),
        books.len()
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, title: Option<&str>, raw: Value) -> ItemRow {
        let mut r = ItemRow::new();
        r.insert("item_kind".into(), json!(kind));
        r.insert("source".into(), json!("humble"));
        r.insert("external_id".into(), json!("x"));
        r.insert("title".into(), title.map_or(Value::Null, |t| json!(t)));
        r.insert("raw".into(), raw);
        r
    }

    #[test]
    fn a_book_row_becomes_a_book_with_its_isbn() {
        let b = book_from_row(&row("book", Some(" T "), json!({"isbn": "978"}))).unwrap();
        assert_eq!((b.title.as_str(), b.isbn.as_deref()), ("T", Some("978")));
    }

    #[test]
    fn title_falls_back_to_raw_and_other_rows_are_skipped() {
        let b = book_from_row(&row("book", None, json!({"title": "From Raw"}))).unwrap();
        assert_eq!(b.title, "From Raw");
        assert!(book_from_row(&row("video", Some("T"), json!({}))).is_none());
        assert!(book_from_row(&row("book", None, json!({}))).is_none());
    }
}
