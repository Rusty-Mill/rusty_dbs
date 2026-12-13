//! Integration tests for `dbs books duplicates`: seeds book items for two
//! sources in a real `SqliteStorage` and runs the real binary.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use dbs_core::{PreparedItem, SqliteStorage, Storage};

fn temp_dir(label: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("dbs-cli-books-test-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_config(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("dbs.toml");
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "[dbs]\ndatabase = \"dbs.sqlite3\"\nexport_dir = \"exports\"\ndownload_root = \"downloads\"").unwrap();
    path
}

fn book(id: &str, title: &str, isbn: Option<&str>) -> PreparedItem {
    PreparedItem {
        external_id: id.to_string(),
        item_kind: "book".to_string(),
        title: Some(title.to_string()),
        url: None,
        body: None,
        tags: Vec::new(),
        item_created_at: None,
        item_updated_at: None,
        content_hash: format!("hash-{id}"),
        raw_json: serde_json::json!({"title": title, "isbn": isbn}).to_string(),
        deleted: false,
        media: Vec::new(),
    }
}

fn seed(dir: &std::path::Path, source: &str, items: &[PreparedItem]) {
    let mut storage = SqliteStorage::open(dir.join("dbs.sqlite3").to_str().unwrap()).unwrap();
    storage.migrate().unwrap();
    let s = storage
        .upsert_source(source, "ebook_csv", "ebook_csv", "{}", 1)
        .unwrap();
    let run = storage.begin_run(s.id, "ebook_csv", "full", None).unwrap();
    storage.upsert_items(s.id, run, items, false, 0).unwrap();
}

fn run(dir: &std::path::Path, cfg: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dbs"))
        .current_dir(dir)
        .arg("--config")
        .arg(cfg)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn duplicates_lists_books_held_in_two_sources_only() {
    let dir = temp_dir("dups");
    let cfg = write_config(&dir);
    seed(
        &dir,
        "humble",
        &[
            book("a", "Programming Rust", Some("9781492052593")),
            book("b", "Only Here", None),
        ],
    );
    seed(
        &dir,
        "kindle",
        &[
            book(
                "c",
                "Programming Rust, 2nd Edition",
                Some("978-1-4920-5259-3"),
            ),
            book("d", "Humble Twin", None),
        ],
    );

    let out = run(&dir, &cfg, &["books", "duplicates"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("same ISBN") && text.contains("Programming Rust"),
        "{text}"
    );
    assert!(
        !text.contains("Only Here") && !text.contains("Humble Twin"),
        "{text}"
    );
    assert!(
        text.contains("1 possible duplicate pair(s) across 4 books"),
        "{text}"
    );

    let json = run(&dir, &cfg, &["books", "duplicates", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["reason"], "same ISBN");
}

#[test]
fn an_empty_database_reports_no_duplicates() {
    let dir = temp_dir("empty");
    let cfg = write_config(&dir);
    let out = run(&dir, &cfg, &["books", "duplicates"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("No possible duplicates across 0 books."));
}

#[test]
fn check_bundle_rejects_non_humble_urls_without_any_request() {
    let dir = temp_dir("bundle-url");
    let cfg = write_config(&dir);
    let out = run(
        &dir,
        &cfg,
        &["books", "check-bundle", "https://evil.example.com/books/x"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not an https humblebundle.com URL"));
}

#[test]
fn check_bundle_needs_a_url_or_active_and_exclude_needs_active() {
    let dir = temp_dir("bundle-args");
    let cfg = write_config(&dir);
    assert!(!run(&dir, &cfg, &["books", "check-bundle"]).status.success());
    assert!(!run(
        &dir,
        &cfg,
        &[
            "books",
            "check-bundle",
            "https://humblebundle.com/x",
            "--exclude",
            "a"
        ]
    )
    .status
    .success());
    assert!(!run(
        &dir,
        &cfg,
        &[
            "books",
            "check-bundle",
            "https://humblebundle.com/x",
            "--active"
        ]
    )
    .status
    .success());
}
