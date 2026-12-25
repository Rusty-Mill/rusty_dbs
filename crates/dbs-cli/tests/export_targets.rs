//! `[exports.*]` targets: run after `backup --all` and on demand.
#![cfg(unix)] // targets refuse to run elsewhere
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use dbs_core::{PreparedItem, SqliteStorage, Storage};

// `file/x.json` can never be created: its parent is a regular file.
const TARGETS: &str = "[exports.a_ok]\nformat = \"ndjson\"\nout = \"a.ndjson\"\n\
    [exports.b_broken]\nformat = \"json\"\nout = \"file/x.json\"\n\
    [exports.c_notes]\nformat = \"notes\"\nout = \"vault\"\n";

fn setup(label: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("dbs-cli-targets-{label}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("file"), "x").unwrap();
    let config = dir.join("dbs.toml");
    std::fs::write(
        &config,
        format!(
            "[dbs]\ndatabase = \"dbs.sqlite3\"\nsnapshot_dir = \"snaps\"\n\
             [sources.a]\ntype = \"raindrop\"\nenabled = false\n{TARGETS}"
        ),
    )
    .unwrap();
    let mut storage = SqliteStorage::open(dir.join("dbs.sqlite3").to_str().unwrap()).unwrap();
    storage.migrate().unwrap();
    let source = storage
        .upsert_source("a", "raindrop", "raindrop", "{}", 1)
        .unwrap();
    let run_id = storage
        .begin_run(source.id, "raindrop", "incremental", None)
        .unwrap();
    let item = PreparedItem {
        external_id: "1".into(),
        item_kind: "bookmark".into(),
        title: Some("t".into()),
        url: None,
        body: None,
        tags: vec![],
        item_created_at: None,
        item_updated_at: None,
        content_hash: "h".into(),
        raw_json: "{}".into(),
        deleted: false,
        media: Vec::new(),
    };
    storage
        .upsert_items(source.id, run_id, &[item], false, 0)
        .unwrap();
    (dir, config)
}

fn dbs(dir: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dbs"))
        .current_dir(dir)
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn backup_all_runs_targets_and_snapshot_even_when_one_target_fails() {
    let (dir, config) = setup("after");
    let out = dbs(&dir, &config, &["backup", "--all"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("Export b_broken failed"), "{stderr}");
    assert!(
        dir.join("a.ndjson").exists(),
        "target before the failure ran"
    );
    assert!(
        dir.join("vault/t.md").exists(),
        "target after the failure ran"
    );
    let snaps = dbs_core::snapshot::list_snapshots(&dir.join("snaps")).unwrap();
    assert_eq!(snaps.len(), 1, "snapshot still taken");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn export_targets_runs_all_or_named_and_rejects_unknown_names() {
    let (dir, config) = setup("manual");
    let out = dbs(&dir, &config, &["export-targets", "a_ok"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("Export a_ok: 1 item(s)"));
    assert!(dir.join("a.ndjson").exists() && !dir.join("vault").exists());

    let out = dbs(&dir, &config, &["export-targets", "nope"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    std::fs::remove_dir_all(&dir).ok();
}
