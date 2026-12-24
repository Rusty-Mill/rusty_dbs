//! Integration test for `dbs digest` error handling (logic is unit-tested in dbs-core).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code

use std::process::Command;

#[test]
fn digest_on_missing_database_exits_4_without_creating_it() {
    let dir = std::env::temp_dir().join(format!("dbs-cli-digest-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("dbs.toml");
    std::fs::write(&cfg, "[dbs]\ndatabase = \"dbs.sqlite3\"\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dbs"))
        .arg("--config")
        .arg(&cfg)
        .arg("digest")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert!(!dir.join("dbs.sqlite3").exists());
    std::fs::remove_dir_all(&dir).ok();
}
