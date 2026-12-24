//! `backup --all` snapshot rotation and `dbs restore-drill`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use dbs_core::{PreparedItem, SqliteStorage, Storage};

fn setup(label: &str, extra: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("dbs-cli-snapshot-{label}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("dbs.toml");
    std::fs::write(
        &config,
        format!(
            "[dbs]\ndatabase = \"dbs.sqlite3\"\nsnapshot_dir = \"snaps\"\n{extra}\n\
             [sources.a]\ntype = \"raindrop\"\nenabled = false\n"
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

fn dbs(dir: &Path, config: &Path, passphrase: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dbs"));
    cmd.current_dir(dir).arg("--config").arg(config).args(args);
    if let Some(p) = passphrase {
        cmd.env("SNAP_PASS", p);
    }
    cmd.output().unwrap()
}

fn snaps(dir: &Path) -> Vec<PathBuf> {
    dbs_core::snapshot::list_snapshots(&dir.join("snaps")).unwrap()
}

#[test]
fn backup_all_takes_a_snapshot_and_the_drill_passes_then_fails_when_corrupted() {
    let (dir, config) = setup("plain", "");
    let out = dbs(&dir, &config, None, &["backup", "--all"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(snaps(&dir).len(), 1);

    let drill = dbs(&dir, &config, None, &["restore-drill"]);
    assert_eq!(drill.status.code(), Some(0), "{drill:?}");
    assert!(String::from_utf8(drill.stdout).unwrap().contains("1 items"));

    let snap = snaps(&dir).pop().unwrap();
    let mut bytes = std::fs::read(&snap).unwrap();
    bytes[..64].fill(0xAB);
    std::fs::write(&snap, bytes).unwrap();
    let drill = dbs(&dir, &config, None, &["restore-drill"]);
    assert_eq!(drill.status.code(), Some(3), "{drill:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn rotation_keeps_only_snapshot_keep_and_encrypted_drill_needs_the_passphrase() {
    let (dir, config) = setup(
        "enc",
        "snapshot_keep = 1\nsnapshot_passphrase_env = \"SNAP_PASS\"",
    );
    for _ in 0..2 {
        let out = dbs(&dir, &config, Some("pw"), &["backup", "--all"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
    let left = snaps(&dir);
    assert_eq!(left.len(), 1);
    assert!(left[0].to_string_lossy().ends_with(".db.enc"));

    assert_eq!(
        dbs(&dir, &config, Some("pw"), &["restore-drill"])
            .status
            .code(),
        Some(0)
    );
    assert_ne!(
        dbs(&dir, &config, Some("wrong"), &["restore-drill"])
            .status
            .code(),
        Some(0)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dry_run_takes_no_snapshot() {
    let (dir, config) = setup("dry", "");
    dbs(&dir, &config, None, &["backup", "--all", "--dry-run"]);
    assert!(snaps(&dir).is_empty());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn only_due_with_nothing_due_takes_no_snapshot() {
    let (dir, config) = setup("notdue", "");
    let out = dbs(&dir, &config, None, &["backup", "--all", "--only-due"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(snaps(&dir).is_empty());
    std::fs::remove_dir_all(&dir).ok();
}
