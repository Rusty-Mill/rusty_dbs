//! Library connector: backs up the ebook inventory kept by
//! [baileyrd/Library](https://github.com/baileyrd/Library) — its local
//! SQLite `books` table (Humble Bundle, Packt, Manning, Kindle and manual
//! entries) — as `book` items.
//!
//! Library is treated as a *data source*, not a crate dependency: this
//! connector only reads its database file (opened read-only), so the two
//! projects share a schema contract and nothing else. Library does its own
//! fetching/auth; run `library sync` first, then `dbs backup <source>`.
//!
//! The table is small and local, so every run reads all rows and lets the
//! engine's content hash classify new/changed/unchanged (no cursor).
//! Full/reconcile runs also yield a [`ReconcileMarker`] so books deleted
//! from Library are soft-deleted here.
//!
//! Identity is `source:source_id`, falling back to `source:isbn:<isbn>`
//! then `source:title:<normalized_title>` for manual entries. The row's
//! autoincrement `id` and `created_at` are deliberately left out of `raw`:
//! they churn on a rebuild without being real edits.
//! Identity never depends on other rows; two rows deriving the same identity
//! fail the whole scan before anything is emitted (fail closed).
//!
//! Config (`[sources.NAME]`): `db_path` — defaults to Library's own
//! `$XDG_DATA_HOME/library-inventory/library.db`.

use std::collections::HashSet;
use std::path::PathBuf;

use dbs_core::{
    BackupItem, Capabilities, Checkpoint, Connector, ConnectorError, Cursor, FetchEvent, ItemKind,
    ReconcileMarker, RunContext,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

#[derive(Debug, Clone, Default)]
pub struct LibraryConfig {
    /// Overrides the default database location when set.
    pub db_path: Option<PathBuf>,
}

pub struct LibraryConnector {
    config: LibraryConfig,
    item_kinds: Vec<ItemKind>,
}

impl LibraryConnector {
    pub fn new(config: LibraryConfig) -> Self {
        Self {
            config,
            item_kinds: vec![ItemKind {
                name: "book".to_string(),
                display_name: "Book".to_string(),
                description: "An owned ebook".to_string(),
            }],
        }
    }

    fn resolve_db_path(&self) -> Result<PathBuf, ConnectorError> {
        if let Some(p) = &self.config.db_path {
            return Ok(p.clone());
        }
        default_db_path().ok_or_else(|| {
            ConnectorError::Config(
                "cannot locate Library's database: set sources.<name>.db_path".to_string(),
            )
        })
    }
}

fn default_db_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
        })?;
    Some(base.join("library-inventory").join("library.db"))
}

/// One `books` row, as read (columns we project into an item).
#[derive(Debug)]
struct Book {
    id: i64,
    title: String,
    normalized_title: String,
    authors: Option<String>,
    isbn: Option<String>,
    source: String,
    source_id: Option<String>,
    formats: Option<String>,
    acquired_at: Option<String>,
    cover_url: Option<String>,
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Stable identity: `source:source_id`, else ISBN, else normalized title.
fn external_id(b: &Book) -> String {
    let key = match (non_empty(&b.source_id), non_empty(&b.isbn)) {
        (Some(id), _) => id.to_string(),
        (None, Some(isbn)) => format!("isbn:{isbn}"),
        (None, None) => format!("title:{}", b.normalized_title),
    };
    format!("{}:{key}", b.source)
}

/// Library stores `authors`/`formats` as JSON arrays; tolerate plain text.
fn string_list(raw: &Option<String>) -> Vec<String> {
    let Some(s) = non_empty(raw) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<String>>(s) {
        Ok(v) => v,
        Err(_) => vec![s.to_string()],
    }
}

fn to_item(b: &Book, ext_id: String) -> Option<BackupItem> {
    let authors = string_list(&b.authors);
    let formats = string_list(&b.formats);
    let raw = json!({
        "title": b.title,
        "authors": authors,
        "isbn": b.isbn,
        "source": b.source,
        "source_id": b.source_id,
        "formats": formats,
        "acquired_at": b.acquired_at,
        "cover_url": b.cover_url,
    });
    let mut item = BackupItem::new(ext_id, "book", raw).ok()?;
    item.title = Some(b.title.clone());
    item.body = (!authors.is_empty()).then(|| authors.join(", "));
    item.tags = std::iter::once(b.source.clone()).chain(formats).collect();
    item.created_at = non_empty(&b.acquired_at)
        .and_then(|d| dbs_core::parse_iso(Some(&format!("{d}T00:00:00Z"))));
    Some(item)
}

fn read_books(path: &std::path::Path) -> Result<Vec<Book>, ConnectorError> {
    if !path.is_file() {
        return Err(ConnectorError::Config(format!(
            "Library database not found at {} — run `library sync` or set sources.<name>.db_path",
            path.display()
        )));
    }
    let transient = |e: rusqlite::Error| ConnectorError::Transient(format!("library db: {e}"));
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(transient)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, title, normalized_title, authors, isbn, source, source_id, \
             formats, acquired_at, cover_url FROM books ORDER BY id",
        )
        .map_err(transient)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Book {
                id: r.get(0)?,
                title: r.get(1)?,
                normalized_title: r.get(2)?,
                authors: r.get(3)?,
                isbn: r.get(4)?,
                source: r.get(5)?,
                source_id: r.get(6)?,
                formats: r.get(7)?,
                acquired_at: r.get(8)?,
                cover_url: r.get(9)?,
            })
        })
        .map_err(transient)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(transient)
}

impl Connector for LibraryConnector {
    fn type_name(&self) -> &str {
        "library"
    }

    fn display_name(&self) -> &str {
        "Library"
    }

    fn description(&self) -> &str {
        "Backs up your ebook inventory from a baileyrd/Library database."
    }

    fn docs_url(&self) -> &str {
        "https://github.com/baileyrd/Library"
    }

    fn setup_hint(&self) -> &str {
        "Run `library sync` to populate Library's database; set db_path if it is not in the default location."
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
        json!({
            "type": "object",
            "properties": {
                "db_path": {
                    "type": "string",
                    "description": "Path to Library's library.db (default: $XDG_DATA_HOME/library-inventory/library.db)."
                }
            },
            "required": []
        })
    }

    fn configure(
        &mut self,
        options: &std::collections::HashMap<String, Value>,
    ) -> Result<(), ConnectorError> {
        let Some(v) = options.get("db_path") else {
            return Ok(());
        };
        let s = v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
            ConnectorError::Config(format!(
                "sources.<name>.db_path must be a non-empty string, got {v}"
            ))
        })?;
        self.config.db_path = Some(PathBuf::from(s));
        Ok(())
    }

    fn fetch<'a>(
        &'a mut self,
        ctx: &'a RunContext,
    ) -> Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + 'a> {
        let books = self.resolve_db_path().and_then(|p| read_books(&p));
        let books = match books {
            Ok(b) => b,
            Err(e) => return Box::new(std::iter::once(Err(e))),
        };
        let mut out = Vec::with_capacity(books.len() + 2);
        let mut live_ids = HashSet::new();
        for b in &books {
            // Identity depends only on the row itself, never on which other
            // rows exist. Any collision is ambiguous, so fail the whole scan
            // before anything is emitted: a partial or merged view must not
            // reach storage or the reconcile sweep.
            let id = external_id(b);
            if !live_ids.insert(id.clone()) {
                return Box::new(std::iter::once(Err(ConnectorError::Contract(format!(
                    "library row {} has ambiguous identity {id:?} (shared with another row); \
                     give the entries distinct source ids or ISBNs",
                    b.id
                )))));
            }
            let Some(item) = to_item(b, id) else {
                return Box::new(std::iter::once(Err(ConnectorError::Contract(format!(
                    "library row {} has an empty identity; refusing partial read",
                    b.id
                )))));
            };
            out.push(Ok(FetchEvent::Item(item)));
        }
        out.push(Ok(FetchEvent::Checkpoint(Checkpoint {
            cursor: Cursor { value: Value::Null },
            note: format!("{} books read", live_ids.len()),
        })));
        if ctx.mode == "full" || ctx.mode == "reconcile" {
            out.push(Ok(FetchEvent::ReconcileMarker(ReconcileMarker::new(
                live_ids,
            ))));
        }
        Box::new(out.into_iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbs_core::Secrets;
    use std::collections::HashMap;

    fn ctx(mode: &str) -> RunContext {
        RunContext {
            source_id: 1,
            source_name: "library".to_string(),
            cursor: None,
            since: None,
            secrets: Secrets::new(HashMap::new(), Vec::new()),
            run_id: 1,
            mode: mode.to_string(),
            full_refresh: false,
            limit: None,
            store_media: false,
            max_media_bytes: 0,
            download_dir: None,
            items_failed: 0,
            cancel: None,
            http: None,
        }
    }

    /// A scratch Library DB under the OS temp dir, removed on drop.
    struct TempDb(PathBuf);
    impl TempDb {
        fn new(tag: &str, rows: &[(&str, Option<&str>, &str, Option<&str>)]) -> Self {
            let path = std::env::temp_dir()
                .join(format!("dbs-library-test-{}-{tag}.db", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, \
                 normalized_title TEXT NOT NULL, authors TEXT, isbn TEXT, source TEXT NOT NULL, \
                 source_id TEXT, formats TEXT, acquired_at TEXT, raw_json TEXT, cover_url TEXT, \
                 created_at TEXT NOT NULL);",
            )
            .unwrap();
            for (title, source_id, source, isbn) in rows {
                conn.execute(
                    "INSERT INTO books (title, normalized_title, authors, isbn, source, source_id, \
                     formats, acquired_at, created_at) \
                     VALUES (?1, lower(?1), '[\"A. Author\"]', ?4, ?3, ?2, '[\"epub\",\"pdf\"]', \
                     '2024-03-05', '2024-01-01')",
                    rusqlite::params![title, source_id, source, isbn],
                )
                .unwrap();
            }
            Self(path)
        }
        fn connector(&self) -> LibraryConnector {
            LibraryConnector::new(LibraryConfig {
                db_path: Some(self.0.clone()),
            })
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn events(c: &mut LibraryConnector, mode: &str) -> Vec<FetchEvent> {
        let ctx = ctx(mode);
        let v: Vec<_> = c.fetch(&ctx).map(|e| e.unwrap()).collect();
        v
    }

    #[test]
    fn emits_books_with_identity_fallbacks_and_projected_fields() {
        let db = TempDb::new(
            "items",
            &[
                ("Rust in Action", Some("p1"), "packt", Some("978")),
                ("Isbn Only", None, "manual", Some("123")),
                ("Title Only", None, "manual", None),
            ],
        );
        let evs = events(&mut db.connector(), "incremental");
        let items: Vec<&BackupItem> = evs
            .iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .collect();
        let ids: Vec<&str> = items.iter().map(|i| i.external_id()).collect();
        assert_eq!(
            ids,
            ["packt:p1", "manual:isbn:123", "manual:title:title only"]
        );
        assert_eq!(items[0].title.as_deref(), Some("Rust in Action"));
        assert_eq!(items[0].body.as_deref(), Some("A. Author"));
        assert_eq!(items[0].tags, ["packt", "epub", "pdf"]);
        assert!(items[0].created_at.is_some());
        assert!(!evs
            .iter()
            .any(|e| matches!(e, FetchEvent::ReconcileMarker(_))));
    }

    fn fetch_all(c: &mut LibraryConnector, mode: &str) -> Vec<Result<FetchEvent, ConnectorError>> {
        let ctx = ctx(mode);
        let v: Vec<_> = c.fetch(&ctx).collect();
        v
    }

    fn live_ids(evs: &[FetchEvent]) -> HashSet<String> {
        evs.iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i.external_id().to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ambiguous_identities_fail_the_whole_scan_before_any_item() {
        let db = TempDb::new(
            "dups",
            &[
                ("Same", None, "manual", None),
                ("Same", None, "manual", None),
            ],
        );
        let out = fetch_all(&mut db.connector(), "full");
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(ConnectorError::Contract(_))));
    }

    #[test]
    fn ids_do_not_depend_on_other_rows_and_never_alias_suffix_like_ids() {
        // A source id that looks like a disambiguation suffix is just an id.
        let two = TempDb::new(
            "two",
            &[
                ("Same", Some("x"), "packt", None),
                ("Same", Some("x#2"), "packt", None),
            ],
        );
        let both = live_ids(&events(&mut two.connector(), "full"));
        assert_eq!(
            both,
            HashSet::from(["packt:x".to_string(), "packt:x#2".to_string()])
        );
        // Removing one row leaves the survivor's identity unchanged.
        let one = TempDb::new("one", &[("Same", Some("x#2"), "packt", None)]);
        let after = live_ids(&events(&mut one.connector(), "full"));
        assert_eq!(after, HashSet::from(["packt:x#2".to_string()]));
    }

    #[test]
    fn full_run_yields_a_reconcile_marker() {
        let db = TempDb::new("full", &[("A", Some("1"), "humble_bundle", None)]);
        let evs = events(&mut db.connector(), "full");
        assert!(matches!(evs.last(), Some(FetchEvent::ReconcileMarker(_))));
    }

    #[test]
    fn missing_database_is_a_config_error() {
        let mut c = LibraryConnector::new(LibraryConfig {
            db_path: Some(PathBuf::from("/nonexistent/library.db")),
        });
        let ctx = ctx("full");
        let first = c.fetch(&ctx).next().unwrap();
        assert!(matches!(first, Err(ConnectorError::Config(_))));
    }

    #[test]
    fn configure_sets_db_path_and_rejects_bad_values() {
        let mut c = LibraryConnector::new(LibraryConfig::default());
        c.configure(&HashMap::from([("db_path".to_string(), json!("/x/y.db"))]))
            .unwrap();
        assert_eq!(c.config.db_path, Some(PathBuf::from("/x/y.db")));
        let err = c
            .configure(&HashMap::from([("db_path".to_string(), json!(3))]))
            .unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)));
    }
}
