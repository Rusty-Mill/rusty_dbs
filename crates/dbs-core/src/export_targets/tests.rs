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

fn run(cfg: &Config, only: &[&str]) -> Result<Vec<TargetOutcome>, DbsError> {
    run_on(&mut seeded(), cfg, only)
}

fn run_on(
    storage: &mut SqliteStorage,
    cfg: &Config,
    only: &[&str],
) -> Result<Vec<TargetOutcome>, DbsError> {
    let registry = ConnectorRegistry::from_resolved([]);
    let runner = UnimplementedRunner;
    let service = BackupService::new(storage, cfg, &registry, &runner);
    let only: Vec<String> = only.iter().map(|s| s.to_string()).collect();
    run_targets(&service, cfg, &only)
}

/// Upserts an item into the seeded source.
fn add(storage: &mut SqliteStorage, id: &str, created: &str) {
    let src = storage
        .upsert_source("raindrop", "raindrop", "raindrop", "{}", 1)
        .unwrap();
    let run = storage.begin_run(src.id, "raindrop", "full", None).unwrap();
    let item = PreparedItem {
        external_id: id.into(),
        item_kind: "bookmark".into(),
        title: Some(id.into()),
        url: None,
        body: None,
        tags: vec![],
        item_created_at: Some(created.into()),
        item_updated_at: Some(created.into()),
        content_hash: id.into(),
        raw_json: "{}".into(),
        deleted: false,
        media: vec![],
    };
    storage
        .upsert_items(src.id, run, &[item], false, 0)
        .unwrap();
}

/// The path a successful single-target run published, if any.
fn published(mut out: Vec<TargetOutcome>) -> Option<PathBuf> {
    assert_eq!(out.len(), 1);
    out.remove(0).result.unwrap().path.map(PathBuf::from)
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
    let out = run(&cfg, &[]).unwrap();
    let names: Vec<&str> = out.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["a_ok", "b_broken", "c_notes"]);
    assert_eq!(out[0].result.as_ref().unwrap().item_count, 1);
    assert!(out[1].result.is_err());
    assert_eq!(out[2].result.as_ref().unwrap().item_count, 1);
    assert_eq!(files(&dir, "a-").len(), 1);
    let notes = PathBuf::from(out[2].result.as_ref().unwrap().path.clone().unwrap());
    assert_eq!(files(&notes, ""), [COMPLETE_MARKER, "First.md"]);
}

fn cursors(dir: &Path) -> std::collections::BTreeMap<String, String> {
    let text = read(&dir.join(crate::export_cursor::CURSOR_FILENAME));
    serde_json::from_str(&text).unwrap()
}

const INC: &str = "[exports.inc]\nformat='ndjson'\nout='out/inc.ndjson'\nincremental=true\n";

#[test]
fn a_future_dated_cursor_warns_exports_everything_and_recovers() {
    let dir = tmp("future");
    let cfg = config(&dir, INC).unwrap();
    published(run(&cfg, &[]).unwrap()).unwrap();
    let path = dir.join(crate::export_cursor::CURSOR_FILENAME);
    let key = cursors(&dir).into_keys().next().unwrap();
    std::fs::write(&path, format!("{{\"{key}\":\"2999-01-01T00:00:00Z\"}}")).unwrap();
    let out = run(&cfg, &[]).unwrap();
    let result = out[0].result.as_ref().unwrap();
    assert_eq!(result.item_count, 1);
    assert!(result.extra["warning"].as_str().unwrap().contains("future"));
    assert!(!cursors(&dir)[&key].starts_with("2999"));
}

#[test]
fn a_delta_with_nothing_new_writes_nothing() {
    let dir = tmp("nothing");
    let cfg = config(
        &dir,
        &format!("{INC}[exports.v]\nformat='notes'\nout='vault'\n"),
    )
    .unwrap();
    for o in run(&cfg, &[]).unwrap() {
        assert!(o.result.unwrap().path.is_some());
    }
    // Move both cursors past the seeded row.
    let path = dir.join(crate::export_cursor::CURSOR_FILENAME);
    let now = crate::iso_z(jiff::Timestamp::now());
    let map: std::collections::BTreeMap<_, _> = cursors(&dir)
        .into_keys()
        .map(|k| (k, now.clone()))
        .collect();
    std::fs::write(&path, serde_json::to_string(&map).unwrap()).unwrap();
    let mut storage = SqliteStorage::open(":memory:").unwrap();
    storage.migrate().unwrap();
    for o in run_on(&mut storage, &cfg, &[]).unwrap() {
        let r = o.result.unwrap();
        assert_eq!((r.item_count, r.path), (0, None), "{}", o.name);
    }
    assert_eq!(files(&dir.join("out"), "").len(), 1);
    assert_eq!(files(&dir.join("vault"), "").len(), 1, "no staging left");
}

#[test]
fn late_arriving_old_items_reach_the_next_notes_run() {
    let dir = tmp("late");
    let cfg = config(&dir, "[exports.v]\nformat='notes'\nout='vault'\n").unwrap();
    let mut storage = seeded();
    let first = published(run_on(&mut storage, &cfg, &[]).unwrap()).unwrap();
    add(&mut storage, "ancient", "2000-01-01T00:00:00Z");
    let second = published(run_on(&mut storage, &cfg, &[]).unwrap()).unwrap();
    assert_ne!(first, second);
    assert!(
        second.join("ancient.md").exists(),
        "{:?}",
        files(&second, "")
    );
}

#[test]
fn changing_the_selection_or_the_database_starts_over() {
    let dir = tmp("selection");
    let key = |toml: &str| {
        let cfg = config(&dir, toml).unwrap();
        cursor_key(&cfg, &cfg.exports[0])
    };
    let base = format!("{INC}sources=['a','b']\n");
    assert_eq!(key(&base), key(&format!("{INC}sources=['b','a']\n")));
    for changed in [
        format!("{INC}sources=['a']\n"),
        format!("{base}types=['x']\n"),
        format!("{base}include_deleted=true\n"),
        base.replace("inc.ndjson", "other.ndjson"),
    ] {
        assert_ne!(key(&base), key(&changed), "{changed}");
    }
    // Same target in two configs of one directory, and another database.
    let cfg = config(&dir, &base).unwrap();
    let other = dir.join("other.toml");
    std::fs::copy(dir.join("dbs.toml"), &other).unwrap();
    let other = load_config(&other).unwrap();
    let mine = cursor_key(&cfg, &cfg.exports[0]);
    assert_ne!(mine, cursor_key(&other, &other.exports[0]));
    let mut moved = cfg.clone();
    moved.database = "other.sqlite3".into();
    assert_ne!(mine, cursor_key(&moved, &moved.exports[0]));
}

#[test]
fn only_filters_by_name_and_unknown_name_runs_nothing() {
    let dir = tmp("only");
    let cfg = config(
        &dir,
        "[exports.a]\nformat='ndjson'\nout='a.ndjson'\n[exports.b]\nformat='ndjson'\nout='b.ndjson'\n",
    )
    .unwrap();
    let out = run(&cfg, &["b"]).unwrap();
    assert_eq!(out.len(), 1);
    assert!(files(&dir, "b-").len() == 1 && files(&dir, "a-").is_empty());
    let err = run(&cfg, &["a", "nope"]).unwrap_err().to_string();
    assert!(err.contains("nope"));
    assert!(files(&dir, "a-").is_empty(), "unknown name runs nothing");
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
fn same_stamp_publications_get_new_names_and_replace_nothing() {
    let dir = tmp("stamp");
    let now = jiff::Timestamp::now();
    let out = dir.join("inc.ndjson");
    std::fs::write(stamped(&out, now, 0), "theirs").unwrap();
    let file = publish_file(&TmpFile::write(&out, b"ours").unwrap(), &out, now).unwrap();
    assert_eq!(file, stamped(&out, now, 1));
    assert_eq!(read(&stamped(&out, now, 0)), "theirs");

    // Even an empty directory in the way is left alone.
    std::fs::create_dir(dir.join(stamp(now, 0))).unwrap();
    let staging = TmpDir::create_in(&dir).unwrap();
    std::fs::write(staging.path().join("n.md"), "ours").unwrap();
    let published = publish_dir(staging, &dir, now).unwrap();
    assert_eq!(published, dir.join(stamp(now, 1)));
    assert!(files(&dir.join(stamp(now, 0)), "").is_empty());
    assert_eq!(files(&published, ""), [COMPLETE_MARKER, "n.md"]);
    assert!(files(&dir, ".partial").is_empty());
}

#[test]
fn an_interrupted_directory_publication_is_unmarked_and_keeps_the_cursor() {
    let dir = tmp("interrupted");
    let cfg = config(&dir, "[exports.v]\nformat='notes'\nout='vault'\n").unwrap();
    let (vault, cursor) = (
        dir.join("vault"),
        dir.join(crate::export_cursor::CURSOR_FILENAME),
    );
    // Dies with the name claimed and the contents still in staging.
    AFTER_CLAIM.set(Some(|claimed| {
        assert!(files(claimed, "").is_empty(), "no marker, no notes");
        panic!("interrupted");
    }));
    let died = std::panic::catch_unwind(|| run(&cfg, &[])).unwrap_err();
    assert_eq!(died.downcast_ref::<&str>(), Some(&"interrupted"));
    let claim = files(&vault, "");
    assert_eq!(claim.len(), 1);
    assert!(files(&vault.join(&claim[0]), "").is_empty());
    assert!(!cursor.exists());

    // The next run sends the same rows under a new name.
    let done = run(&cfg, &[]).unwrap().remove(0).result.unwrap();
    let published = PathBuf::from(done.path.unwrap());
    assert_ne!(published, vault.join(&claim[0]));
    assert_eq!(files(&published, ""), [COMPLETE_MARKER, "First.md"]);
    assert!(files(&vault.join(&claim[0]), "").is_empty());
    assert!(cursor.exists());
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
    let out = run(&cfg, &[]).unwrap();
    let err = out[0].result.as_ref().unwrap_err().to_string();
    assert!(err.contains("failed to publish"), "{err}");
    assert!(files(&dir.join("out"), "").is_empty());
    assert!(!dir.join(crate::export_cursor::CURSOR_FILENAME).exists());
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn every_run_adds_output_and_changes_no_existing_file() {
    let dir = tmp("immutable");
    std::fs::create_dir_all(dir.join("vault")).unwrap();
    std::fs::create_dir_all(dir.join("wiki")).unwrap();
    for (name, text) in [
        ("j.json", "mine"),
        ("vault/First.md", "my note"),
        ("wiki/index.md", "my index"),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    // `out` may even name a file dbs uses: only stamped siblings are made.
    let cfg = config(
        &dir,
        "[exports.c]\nformat='json'\nout='dbs.toml'\n\
         [exports.j]\nformat='json'\nout='j.json'\n\
         [exports.v]\nformat='notes'\nout='vault'\n\
         [exports.w]\nformat='wiki-dir'\nout='wiki'\n",
    )
    .unwrap();
    let toml = read(&dir.join("dbs.toml"));
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..2 {
        let mut storage = seeded();
        for o in run_on(&mut storage, &cfg, &[]).unwrap() {
            let path = o.result.unwrap().path.unwrap();
            assert!(seen.insert(path.clone()), "reused {path}");
        }
    }
    assert!(seen.iter().all(|p| Path::new(p).exists()));
    assert_eq!(read(&dir.join("dbs.toml")), toml);
    assert_eq!(read(&dir.join("j.json")), "mine");
    assert_eq!(read(&dir.join("vault/First.md")), "my note");
    assert_eq!(read(&dir.join("wiki/index.md")), "my index");
    assert_eq!(files(&dir.join("wiki"), "").len(), 3);
}

#[test]
fn concurrent_runs_neither_fail_nor_lose_output() {
    let dir = tmp("concurrent");
    let cfg = config(
        &dir,
        &format!(
            "{INC}[exports.snap]\nformat='json'\nout='out/snap.json'\n\
             [exports.w]\nformat='wiki-dir'\nout='wiki'\n"
        ),
    )
    .unwrap();
    std::thread::scope(|s| {
        let runs: Vec<_> = (0..6)
            .map(|_| s.spawn(|| run(&cfg, &[]).unwrap()))
            .collect();
        for r in runs {
            for o in r.join().unwrap() {
                assert!(o.result.is_ok(), "{o:?}");
            }
        }
    });
    assert_eq!(files(&dir.join("out"), "inc-").len(), 6);
    assert_eq!(files(&dir.join("out"), "snap-").len(), 6);
    assert_eq!(files(&dir.join("out"), "").len(), 12, "no temp files");
    assert_eq!(files(&dir.join("wiki"), "").len(), 6);
}

#[test]
fn failed_exports_leave_nothing_behind_and_no_cursor() {
    let dir = tmp("failed");
    let cfg = config(
        &dir,
        "[exports.w]\nformat='wiki'\nout='out/w.zip'\nincremental=true\nwiki_grouping='nope'\n\
         [exports.d]\nformat='wiki-dir'\nout='wiki'\nwiki_grouping='nope'\n",
    )
    .unwrap();
    assert!(run(&cfg, &[]).unwrap().iter().all(|o| o.result.is_err()));
    assert!(files(&dir.join("out"), "").is_empty());
    assert!(files(&dir.join("wiki"), "").is_empty());
    assert!(!dir.join(crate::export_cursor::CURSOR_FILENAME).exists());
}
