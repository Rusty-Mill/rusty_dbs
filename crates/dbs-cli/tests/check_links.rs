//! Integration tests for `dbs check-links` and `dbs items --rotted`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code

use std::path::{Path, PathBuf};
use std::process::Command;

use dbs_core::{PreparedItem, SqliteStorage, Storage};

fn dbs(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dbs"))
        .current_dir(dir)
        .arg("--config")
        .arg(dir.join("dbs.toml"))
        .args(args)
        .output()
        .unwrap()
}

/// A config plus a database holding three bookmarks on private hosts, so
/// the checker never touches the network.
fn setup(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dbs-cli-links-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("dbs.toml"),
        "[dbs]\ndatabase = \"dbs.sqlite3\"\nexport_dir = \"exports\"\ndownload_root = \"downloads\"\n",
    )
    .unwrap();
    let mut s = SqliteStorage::open(dir.join("dbs.sqlite3").to_str().unwrap()).unwrap();
    let src = s
        .upsert_source("raindrop", "raindrop", "p", "{}", 1)
        .unwrap();
    let run = s.begin_run(src.id, "p", "incremental", None).unwrap();
    let items: Vec<PreparedItem> = [
        "http://nas.local/a",
        "http://10.0.0.2/b",
        "http://localhost/c",
    ]
    .iter()
    .enumerate()
    .map(|(i, u)| PreparedItem {
        external_id: format!("e{i}"),
        item_kind: "bookmark".into(),
        title: Some(format!("link {i}")),
        url: Some((*u).to_string()),
        body: None,
        tags: vec![],
        item_created_at: None,
        item_updated_at: None,
        content_hash: format!("h{i}"),
        raw_json: "{}".into(),
        deleted: false,
        media: vec![],
    })
    .collect();
    s.upsert_items(src.id, run, &items, false, 0).unwrap();
    dir
}

#[test]
fn private_hosts_are_skipped_and_never_rot() {
    let dir = setup("skip");
    let out = dbs(&dir, &["check-links", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let checked = report["checked"].as_array().unwrap();
    assert_eq!(checked.len(), 3);
    assert!(checked
        .iter()
        .all(|c| c["state"] == "skipped" && c["fail_count"] == 0));

    // Checked just now: nothing is due on the next run.
    let again: serde_json::Value =
        serde_json::from_slice(&dbs(&dir, &["check-links", "--json"]).stdout).unwrap();
    assert!(again["checked"].as_array().unwrap().is_empty());
}

#[test]
fn items_rotted_lists_only_links_with_two_strikes() {
    let dir = setup("rotted");
    assert!(dbs(&dir, &["check-links"]).status.success());
    let db = rusqlite::Connection::open(dir.join("dbs.sqlite3")).unwrap();
    db.execute(
        "UPDATE item_health SET fail_count = 1 WHERE item_id = 1",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE item_health SET fail_count = 2 WHERE item_id = 2",
        [],
    )
    .unwrap();
    drop(db);

    let out = dbs(&dir, &["items", "--rotted", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["id"], 2);

    let all: serde_json::Value =
        serde_json::from_slice(&dbs(&dir, &["items", "--json"]).stdout).unwrap();
    assert_eq!(all["total"], 3);
}

#[test]
fn bad_arguments_exit_4() {
    let dir = setup("args");
    assert_eq!(
        dbs(&dir, &["check-links", "--recheck-after", "soon"])
            .status
            .code(),
        Some(4)
    );
    assert_eq!(
        dbs(&dir, &["check-links", "--wayback"]).status.code(),
        Some(4)
    );
}
