//! `dbs books` command handlers: queries over the book items the ebook
//! connectors (`humble`, `packt`, `manning`, `ebook_csv`, `library`) store.

use dbs_books::{cross_source_duplicates, find_owned, Book};
use dbs_connector_humble::bundles::{
    fetch_active_bundle_urls, fetch_bundle_contents, is_fiction_or_comic, matches_excluded,
    BundleContents,
};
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
        authors: raw
            .and_then(|r| r.get("authors"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| text(Some(v))).collect())
            .unwrap_or_default(),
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
        println!("No possible duplicates across {} books.", books.len());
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
        "{} possible duplicate pair(s) across {} books (title matches may be one purchase mirrored by a Library import and a direct connector).",
        pairs.len(),
        books.len()
    );
    0
}

/// One bundle's report: printable lines plus counts.
#[derive(Debug, PartialEq, Eq)]
struct BundleReport {
    lines: Vec<String>,
    owned: usize,
    total: usize,
    hidden: usize,
}

/// Compares each ebook in `bundle` with `owned`. Titles that read as fiction
/// or comics are left out (counted in `hidden`) unless `include_fiction`.
fn report_bundle(bundle: &BundleContents, owned: &[Book], include_fiction: bool) -> BundleReport {
    let mut report = BundleReport {
        lines: Vec::new(),
        owned: 0,
        total: 0,
        hidden: 0,
    };
    for item in &bundle.items {
        if !include_fiction && is_fiction_or_comic(&item.title) {
            report.hidden += 1;
            continue;
        }
        report.total += 1;
        let candidate = Book {
            source: "bundle".to_string(),
            id: item.title.clone(),
            title: item.title.clone(),
            isbn: None,
            authors: item.authors.clone(),
        };
        match find_owned(owned, &candidate).first() {
            Some((have, reason)) => {
                report.owned += 1;
                report.lines.push(format!(
                    "  Likely title match  {}  (imported \"{}\" in {}: {reason}; not purchase evidence)",
                    item.title, have.title, have.source
                ));
            }
            None => report
                .lines
                .push(format!("  Not found in imported inventory  {}", item.title)),
        }
    }
    report
}

/// `dbs books check-bundle`: which of a bundle's books you already hold.
pub(super) fn cmd_books_check_bundle(
    config_path: &Path,
    url: Option<String>,
    active: bool,
    exclude: &[String],
    include_fiction: bool,
) -> i32 {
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
    let owned = match load_books(&storage) {
        Ok(b) => b,
        Err(e) => return report_config_error(&e),
    };
    let urls = match (url, active) {
        (Some(u), false) => vec![u],
        _ => match fetch_active_bundle_urls() {
            Ok(u) => u,
            Err(e) => {
                eprintln!("cannot list bundles: {e}");
                return 1;
            }
        },
    };
    let mut failed = 0;
    for (i, url) in urls.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400)); // be polite
        }
        match fetch_bundle_contents(url) {
            Ok(bundle) if matches_excluded(&bundle.bundle_name, exclude) => {}
            Ok(bundle) => {
                let r = report_bundle(&bundle, &owned, include_fiction);
                println!("== {} ({url})", bundle.bundle_name);
                r.lines.iter().for_each(|l| println!("{l}"));
                let hidden = if r.hidden > 0 {
                    format!(", {} fiction/comic title(s) hidden", r.hidden)
                } else {
                    String::new()
                };
                println!(
                    "   {} of {} have a likely match in imported inventory{hidden}\n",
                    r.owned, r.total
                );
            }
            Err(e) => {
                failed += 1;
                eprintln!("{url}: {e}");
            }
        }
    }
    i32::from(failed > 0 && failed == urls.len())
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

    fn bundle() -> BundleContents {
        use dbs_connector_humble::bundles::BundleItem;
        let item = |t: &str| BundleItem {
            title: t.to_string(),
            authors: Vec::new(),
        };
        BundleContents {
            bundle_name: "B".into(),
            items: vec![
                item("Programming Rust"),
                item("Kubernetes Patterns"),
                item("Saga (Graphic Novel)"),
            ],
        }
    }

    fn owned() -> Vec<Book> {
        vec![Book {
            source: "packt".into(),
            id: "1".into(),
            title: "Programming Rust, 2nd Edition".into(),
            isbn: None,
            authors: vec!["Jim Blandy".into()],
        }]
    }

    #[test]
    fn a_bundle_report_marks_owned_titles_and_hides_fiction_by_default() {
        let r = report_bundle(&bundle(), &owned(), false);
        assert_eq!((r.owned, r.total, r.hidden), (1, 2, 1));
        assert!(
            r.lines[0].starts_with("  Likely title match  Programming Rust")
                && r.lines[0].contains("in packt")
        );
        assert_eq!(
            r.lines[1],
            "  Not found in imported inventory  Kubernetes Patterns"
        );
        let all = report_bundle(&bundle(), &owned(), true);
        assert_eq!((all.total, all.hidden), (3, 0));
    }

    #[test]
    fn a_same_title_by_another_author_is_not_a_match_and_empty_inventory_finds_none() {
        let mut b = bundle();
        b.items[0].authors = vec!["Someone Else".into()];
        let r = report_bundle(&b, &owned(), false);
        assert_eq!(r.owned, 0);
        let empty = report_bundle(&bundle(), &[], false);
        assert_eq!((empty.owned, empty.total), (0, 2));
        assert!(empty.lines.iter().all(|l| l.contains("Not found")));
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
