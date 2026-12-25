use super::*;
use crate::config::load_config;
use crate::registry::ConnectorRegistry;
use crate::service::{BackupService, UnimplementedRunner};
use crate::storage::sqlite_storage::SqliteStorage;
use crate::storage::{BatchResult, PreparedItem, Storage};

fn tmp(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dbs-targets-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path, exports: &str) -> Result<Config, DbsError> {
    let path = dir.join("dbs.toml");
    std::fs::write(
        &path,
        format!("[dbs]\ndatabase = \"db.sqlite3\"\n{exports}"),
    )
    .unwrap();
    load_config(&path)
}

fn seeded() -> SqliteStorage {
    let mut storage = SqliteStorage::open(":memory:").unwrap();
    storage.migrate().unwrap();
    let src = storage
        .upsert_source("raindrop", "raindrop", "raindrop", "{}", 1)
        .unwrap();
    let run = storage.begin_run(src.id, "raindrop", "full", None).unwrap();
    let now = crate::iso_z(jiff::Timestamp::now());
    let item = PreparedItem {
        external_id: "e1".into(),
        item_kind: "bookmark".into(),
        title: Some("First".into()),
        url: Some("https://example.com/e1".into()),
        body: None,
        tags: vec![],
        item_created_at: Some(now.clone()),
        item_updated_at: Some(now),
        content_hash: "h1".into(),
        raw_json: "{}".into(),
        deleted: false,
        media: vec![],
    };
    storage
        .upsert_items(src.id, run, &[item], false, 0)
        .unwrap();
    storage
        .finish_run(run, "success", &BatchResult::default(), 1, None, None, &[])
        .unwrap();
    storage
}

fn run(cfg: &Config, dir: &Path, only: &[&str]) -> Result<Vec<TargetOutcome>, DbsError> {
    let mut storage = seeded();
    let registry = ConnectorRegistry::from_resolved([]);
    let runner = UnimplementedRunner;
    let service = BackupService::new(&mut storage, cfg, &registry, &runner);
    let only: Vec<String> = only.iter().map(|s| s.to_string()).collect();
    run_targets(
        &service,
        cfg,
        &dir.join(crate::export_cursor::CURSOR_FILENAME),
        &only,
    )
}

fn files(dir: &Path, prefix: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix))
        .collect();
    v.sort();
    v
}

#[test]
fn parses_targets_sorted_with_defaults() {
    let dir = tmp("parse");
    let cfg = config(
        &dir,
        "[exports.zeta]\nformat='notes'\nout='n'\n[exports.alpha]\nformat='ndjson'\nout='a.ndjson'\nsources=['raindrop']\nincremental=true\n",
    )
    .unwrap();
    let names: Vec<&str> = cfg.exports.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["alpha", "zeta"]);
    assert_eq!(cfg.exports[0].sources, ["raindrop"]);
    assert!(cfg.exports[0].incremental && !cfg.exports[1].incremental);
    assert_eq!(cfg.exports[1].wiki_grouping, "topic");
    assert!(config(&dir, "").unwrap().exports.is_empty());
}

#[test]
fn rejects_bad_targets_naming_the_target() {
    let dir = tmp("bad");
    for (body, needle) in [
        ("format='ndjson'", "out is required"),
        ("out='x'", "format is required"),
        ("format='nope'\nout='x'", "unknown export format"),
        ("format='ndjson'\nout='x'\ntypo=1", "unknown key"),
        (
            "format='notes'\nout='x'\nincremental=true",
            "file formats only",
        ),
        (
            "format='html'\nout='x'\nincremental=true",
            "file formats only",
        ),
        (
            "format='wiki-dir'\nout='x'\npassphrase_env='P'",
            "file formats only",
        ),
        (
            "format='ndjson'\nout='x'\nsources='raindrop'",
            "array of strings",
        ),
        (
            "format='notes'\nout='x'\ninclude_deleted=true",
            "does not apply to notes",
        ),
        (
            "format='notes'\nout='x'\nwiki_grouping='item'",
            "does not apply to notes",
        ),
        (
            "format='notes'\nout='x'\nno_raw=false",
            "does not apply to notes",
        ),
        (
            "format='wiki-dir'\nout='x'\nno_raw=true",
            "does not apply to wiki-dir",
        ),
        (
            "format='wiki-dir'\nout='x'\ninclude_deleted=true",
            "does not apply to wiki-dir",
        ),
    ] {
        let err = config(&dir, &format!("[exports.t]\n{body}\n"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("[exports.t]") && err.contains(needle),
            "{body}: {err}"
        );
    }
    let err = config(&dir, "[exports.'a b']\nformat='ndjson'\nout='x'\n").unwrap_err();
    assert!(err.to_string().contains("name may use only"));
}

#[test]
fn one_failing_target_does_not_skip_the_others() {
    let dir = tmp("isolate");
    std::fs::write(dir.join("file"), "x").unwrap();
    // `file/out.json` cannot be created: its parent is a regular file.
    let cfg = config(
        &dir,
        "[exports.a_ok]\nformat='ndjson'\nout='a.ndjson'\n\
         [exports.b_broken]\nformat='json'\nout='file/out.json'\n\
         [exports.c_notes]\nformat='notes'\nout='vault'\n",
    )
    .unwrap();
    let out = run(&cfg, &dir, &[]).unwrap();
    let names: Vec<&str> = out.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["a_ok", "b_broken", "c_notes"]);
    assert_eq!(out[0].result.as_ref().unwrap().item_count, 1);
    assert!(out[1].result.is_err());
    assert_eq!(out[2].result.as_ref().unwrap().item_count, 1);
    assert!(dir.join("a.ndjson").exists());
    assert!(dir.join("vault/First.md").exists());
}

#[test]
fn incremental_target_keeps_its_own_cursor_and_writes_stamped_files() {
    let dir = tmp("cursor");
    let cfg = config(
        &dir,
        "[exports.inc]\nformat='ndjson'\nout='out/inc.ndjson'\nincremental=true\n\
         [exports.other]\nformat='ndjson'\nout='out/other.ndjson'\nincremental=true\n",
    )
    .unwrap();
    let cursors = dir.join(crate::export_cursor::CURSOR_FILENAME);
    let first = run(&cfg, &dir, &["inc"]).unwrap();
    assert_eq!(first[0].result.as_ref().unwrap().item_count, 1);
    assert_eq!(
        files(&dir.join("out"), "inc-").len(),
        1,
        "stamped, not inc.ndjson"
    );
    assert!(crate::export_cursor::load_cursor(&cursors, "target:inc")
        .unwrap()
        .is_some());
    assert!(
        crate::export_cursor::load_cursor(&cursors, "target:other")
            .unwrap()
            .is_none(),
        "targets do not share a cursor"
    );
    // A cursor in the future means nothing has changed since: an empty delta.
    let future = crate::minus_secs(jiff::Timestamp::now(), -3600);
    crate::export_cursor::save_cursor(&cursors, "target:inc", future).unwrap();
    let again = run(&cfg, &dir, &["inc"]).unwrap();
    assert_eq!(again[0].result.as_ref().unwrap().item_count, 0);
    assert!(again[0].result.as_ref().unwrap().path.is_none());
    assert_eq!(
        files(&dir.join("out"), "inc-").len(),
        1,
        "nothing new: no empty file"
    );
}

#[test]
fn only_filters_by_name_and_unknown_name_runs_nothing() {
    let dir = tmp("only");
    let cfg = config(
        &dir,
        "[exports.a]\nformat='ndjson'\nout='a.ndjson'\n[exports.b]\nformat='ndjson'\nout='b.ndjson'\n",
    )
    .unwrap();
    let out = run(&cfg, &dir, &["b"]).unwrap();
    assert_eq!(out.len(), 1);
    assert!(dir.join("b.ndjson").exists() && !dir.join("a.ndjson").exists());
    let err = run(&cfg, &dir, &["a", "nope"]).unwrap_err().to_string();
    assert!(err.contains("nope"));
    assert!(!dir.join("a.ndjson").exists(), "unknown name runs nothing");
}

#[test]
fn exports_that_is_not_a_table_is_an_error() {
    let dir = tmp("shape");
    let path = dir.join("dbs.toml");
    for body in [
        "exports='vault'",
        "exports=['vault']",
        "[[exports]]\nout='x'",
    ] {
        std::fs::write(&path, body).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("exports must be a table"), "{body}: {err}");
    }
}

#[test]
fn same_stamp_deltas_get_distinct_files_and_never_replace() {
    let dir = tmp("stamp");
    let now = jiff::Timestamp::now();
    let out = dir.join("inc.ndjson");
    let first = TmpFile::write(&out, b"one").unwrap();
    let second = TmpFile::write(&out, b"two").unwrap();
    let a = publish_delta(&first, &out, now).unwrap();
    let b = publish_delta(&second, &out, now).unwrap();
    assert_ne!(a, b);
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "two");
}

#[test]
fn a_delta_that_cannot_be_published_keeps_the_cursor() {
    let dir = tmp("unpublished");
    // A stamped name longer than the filesystem allows: the temp file
    // (shorter suffix) is written, publication fails.
    let name = "n".repeat(230);
    let cfg = config(
        &dir,
        &format!("[exports.inc]\nformat='ndjson'\nout='out/{name}.ndjson'\nincremental=true\n"),
    )
    .unwrap();
    let cursors = dir.join(crate::export_cursor::CURSOR_FILENAME);
    let old = "2000-01-01T00:00:00Z".parse().unwrap();
    crate::export_cursor::save_cursor(&cursors, "target:inc", old).unwrap();
    let err = run(&cfg, &dir, &[]).unwrap()[0]
        .result
        .as_ref()
        .unwrap_err()
        .to_string();
    assert!(err.contains("failed to publish"), "{err}");
    assert!(files(&dir.join("out"), "").is_empty());
    assert_eq!(
        crate::export_cursor::load_cursor(&cursors, "target:inc").unwrap(),
        Some(old)
    );
}

fn only_error(cfg: &Config, dir: &Path, name: &str) -> String {
    let out = run(cfg, dir, &[name]).unwrap();
    out[0].result.as_ref().unwrap_err().to_string()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn a_target_replaces_its_own_files_but_not_changed_or_unowned_ones() {
    let dir = tmp("owned");
    let cfg = config(
        &dir,
        "[exports.j]\nformat='json'\nout='j.json'\n\
         [exports.v]\nformat='notes'\nout='vault'\n\
         [exports.w]\nformat='wiki-dir'\nout='wiki'\n",
    )
    .unwrap();
    let ok = |out: Vec<TargetOutcome>| {
        for o in out {
            assert!(o.result.is_ok(), "{o:?}");
        }
    };
    ok(run(&cfg, &dir, &[]).unwrap());
    ok(run(&cfg, &dir, &[]).unwrap());

    // Edited since: refused, and no other file of the target changes.
    let state = read(&dir.join("vault/.dbs_export_state.json"));
    std::fs::remove_file(dir.join("vault/First.md")).unwrap();
    std::fs::write(dir.join("vault/.dbs_export_state.json"), "{}").unwrap();
    assert!(only_error(&cfg, &dir, "v").contains("nothing was written"));
    assert!(!dir.join("vault/First.md").exists());
    assert_ne!(read(&dir.join("vault/.dbs_export_state.json")), state);
    std::fs::write(dir.join("j.json"), "mine").unwrap();
    assert!(only_error(&cfg, &dir, "j").contains("nothing was written"));
    assert_eq!(read(&dir.join("j.json")), "mine");

    // A hand-written file under a generated name: no page is written either.
    let pages = files(&dir.join("wiki"), "");
    for p in &pages {
        std::fs::remove_file(dir.join("wiki").join(p)).unwrap();
    }
    std::fs::write(dir.join("wiki/index.md"), "handwritten").unwrap();
    assert!(only_error(&cfg, &dir, "w").contains("index.md"));
    assert_eq!(files(&dir.join("wiki"), ""), ["index.md"]);
    assert_eq!(read(&dir.join("wiki/index.md")), "handwritten");
}

#[test]
fn generated_children_that_alias_other_files_are_refused() {
    let dir = tmp("alias");
    std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
    let cfg = config(&dir, "[exports.v]\nformat='notes'\nout='vault'\n").unwrap();
    std::fs::create_dir_all(dir.join("vault")).unwrap();
    let child = dir.join("vault/First.md");
    std::os::unix::fs::symlink(dir.join(".env"), &child).unwrap();
    assert!(only_error(&cfg, &dir, "v").contains("which dbs uses"));
    std::fs::remove_file(&child).unwrap();
    std::fs::hard_link(dir.join(".env"), &child).unwrap();
    assert!(only_error(&cfg, &dir, "v").contains("which dbs uses"));
    std::fs::remove_file(&child).unwrap();
    std::os::unix::fs::symlink(dir.join("gone"), &child).unwrap();
    assert!(only_error(&cfg, &dir, "v").contains("not written by this target"));
    assert_eq!(read(&dir.join(".env")), "SECRET=1");
    assert!(files(&dir.join("vault"), ".dbs").is_empty());
}

#[test]
fn a_target_nested_in_another_cannot_replace_its_files() {
    let dir = tmp("nested");
    let cfg = config(
        &dir,
        "[exports.a]\nformat='notes'\nout='vault'\n\
         [exports.b]\nformat='json'\nout='alias/First.md'\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("vault")).unwrap();
    std::os::unix::fs::symlink(dir.join("vault"), dir.join("alias")).unwrap();
    let out = run(&cfg, &dir, &[]).unwrap();
    assert!(out[0].result.is_ok(), "{out:?}");
    let note = read(&dir.join("vault/First.md"));
    let err = out[1].result.as_ref().unwrap_err().to_string();
    assert!(err.contains("not written by this target"), "{err}");
    assert_eq!(read(&dir.join("vault/First.md")), note);
}

#[test]
fn concurrent_runs_neither_fail_nor_lose_files() {
    let dir = tmp("concurrent");
    let cfg = config(
        &dir,
        "[exports.inc]\nformat='ndjson'\nout='out/inc.ndjson'\nincremental=true\n\
         [exports.snap]\nformat='json'\nout='out/snap.json'\n\
         [exports.vault]\nformat='notes'\nout='vault'\n",
    )
    .unwrap();
    for _ in 0..10 {
        let _ = std::fs::remove_file(dir.join(crate::export_cursor::CURSOR_FILENAME));
        // Removing `out` leaves stale records, which only allow creating.
        let _ = std::fs::remove_dir_all(dir.join("out"));
        std::thread::scope(|s| {
            let runs: Vec<_> = (0..6)
                .map(|_| s.spawn(|| run(&cfg, &dir, &[]).unwrap()))
                .collect();
            for r in runs {
                for o in r.join().unwrap() {
                    assert!(o.result.is_ok(), "{o:?}");
                }
            }
        });
        let deltas = files(&dir.join("out"), "inc-");
        assert_eq!(deltas.len(), 6, "one file per run: {deltas:?}");
        assert!(files(&dir.join("out"), "")
            .iter()
            .all(|f| !f.ends_with(".tmp")));
    }
}

#[test]
fn failed_incremental_export_leaves_no_file_and_no_cursor() {
    let dir = tmp("failed");
    let cfg = config(
        &dir,
        "[exports.w]\nformat='wiki'\nout='out/w.zip'\nincremental=true\nwiki_grouping='nope'\n",
    )
    .unwrap();
    assert!(run(&cfg, &dir, &[]).unwrap()[0].result.is_err());
    assert!(files(&dir.join("out"), "").is_empty());
    let cursors = dir.join(crate::export_cursor::CURSOR_FILENAME);
    assert!(crate::export_cursor::load_cursor(&cursors, "target:w")
        .unwrap()
        .is_none());
}

#[test]
fn out_naming_a_file_dbs_uses_is_rejected_and_left_unchanged() {
    let dir = tmp("protected");
    let kept = [
        "dbs.toml",
        "db.sqlite3",
        "db.sqlite3-wal",
        ".env",
        "export-cursors.json",
        "export-owned.json",
        "export-cursors.json.lock",
    ];
    let mut outs: Vec<&str> = kept.to_vec();
    outs.extend(["DBS.TOML", "missing/../dbs.toml"]);
    #[cfg(unix)]
    outs.extend(["symlink", "hardlink"]);
    config(&dir, "").unwrap();
    for name in &kept[1..] {
        // The lock is a SQLite database: empty is a valid one.
        let text = if name.ends_with(".lock") { "" } else { "{}" };
        std::fs::write(dir.join(name), text).unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join(".env"), dir.join("symlink")).unwrap();
        std::fs::hard_link(dir.join("db.sqlite3"), dir.join("hardlink")).unwrap();
    }
    let before: Vec<Vec<u8>> = kept
        .iter()
        .map(|n| std::fs::read(dir.join(n)).unwrap())
        .collect();
    // One config per spelling: together they would be rejected as duplicates.
    let mut cases: Vec<(&str, &str)> = outs.iter().map(|out| ("json", *out)).collect();
    cases.push(("notes", "dbs.toml"));
    for (format, out) in cases {
        let cfg = config(
            &dir,
            &format!(
                "[exports.t]\nformat='{format}'\nout='{out}'\n\
                 [exports.zz_ok]\nformat='ndjson'\nout='ok.ndjson'\n"
            ),
        )
        .unwrap();
        // `config` rewrote dbs.toml; it must survive the run as written.
        let written = std::fs::read(dir.join("dbs.toml")).unwrap();
        let results = run(&cfg, &dir, &[]).unwrap();
        let err = results[0].result.as_ref().unwrap_err().to_string();
        assert!(err.contains("which dbs uses"), "{out}: {err}");
        assert!(results[1].result.is_ok(), "{out}");
        assert_eq!(std::fs::read(dir.join("dbs.toml")).unwrap(), written);
    }
    for (name, bytes) in kept.iter().zip(before).skip(1) {
        let now = std::fs::read(dir.join(name)).unwrap();
        if *name == "export-owned.json" {
            // Updated by `zz_ok`, never replaced by the refused export.
            let now = String::from_utf8_lossy(&now).into_owned();
            assert!(now.contains("ok.ndjson"), "{now}");
        } else {
            assert_eq!(now, bytes, "{name}");
        }
    }
}

#[test]
fn targets_sharing_an_out_run_nothing() {
    let dir = tmp("shared");
    std::fs::create_dir_all(dir.join("real")).unwrap();
    std::fs::write(dir.join("linked.json"), "kept").unwrap();
    #[allow(unused_mut)]
    let mut pairs = vec![
        ("a.json", "a.json"),
        ("a.json", "A.JSON"),
        ("new/a.json", "new/x/../a.json"),
        ("new/a.json", "NEW/a.json"),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join("real"), dir.join("alias")).unwrap();
        std::os::unix::fs::symlink(dir.join("linked.json"), dir.join("link.json")).unwrap();
        std::fs::hard_link(dir.join("linked.json"), dir.join("hard.json")).unwrap();
        pairs.extend([
            ("real/new.json", "alias/new.json"),
            ("linked.json", "link.json"),
            ("linked.json", "hard.json"),
        ]);
    }
    for (a, b) in pairs {
        let cfg = config(
            &dir,
            &format!(
                "[exports.a_first]\nformat='ndjson'\nout='first.ndjson'\n\
                 [exports.b]\nformat='json'\nout='{a}'\n[exports.c]\nformat='json'\nout='{b}'\n"
            ),
        )
        .unwrap();
        for only in [&[][..], &["a_first"][..]] {
            let err = run(&cfg, &dir, only).unwrap_err().to_string();
            assert!(err.contains("same out"), "{a} {b}: {err}");
        }
        assert!(!dir.join("first.ndjson").exists() && !dir.join("new").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("linked.json")).unwrap(),
            "kept"
        );
    }
}
