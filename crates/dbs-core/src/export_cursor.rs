//! Per-target export cursors for incremental export (`dbs export
//! --changed-since-last`). A small JSON map `{target: iso8601}` kept in
//! a file next to the config, so no DB migration is needed.
//!
//! Writers are serialized across processes by an exclusive SQLite
//! transaction on `export-cursors.json.lock`, and a cursor only moves
//! forward, except to replace a future-dated (therefore wrong) one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use rusqlite::Connection;

use crate::errors::DbsError;
use crate::timeutil::{iso_z, parse_iso};
use crate::tmp_file::TmpFile;

pub const CURSOR_FILENAME: &str = "export-cursors.json";

/// Overlap between consecutive incremental exports: a cursor trails run
/// start by this long, because a concurrent backup batch stamps its rows
/// before it commits. Re-sent rows are idempotent, missed ones are not.
pub const CURSOR_OVERLAP_SECS: i64 = 300;

/// How long a writer waits for another one before giving up.
const LOCK_WAIT: Duration = Duration::from_secs(600);

fn lock_path(cursor_path: &Path) -> PathBuf {
    let mut p = cursor_path.as_os_str().to_os_string();
    p.push(".lock");
    p.into()
}

/// The export state lock for the config owning `cursor_path`, held until the
/// returned connection is dropped (or the process dies). Not reentrant.
fn lock(cursor_path: &Path) -> Result<Connection, DbsError> {
    let path = lock_path(cursor_path);
    let take = || -> rusqlite::Result<Connection> {
        let conn = Connection::open(&path)?;
        conn.busy_timeout(LOCK_WAIT)?;
        conn.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(conn)
    };
    take().map_err(|e| DbsError::Storage(format!("failed to lock {}: {e}", path.display())))
}

fn load_map(path: &Path) -> Result<BTreeMap<String, String>, DbsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| DbsError::Config(format!("corrupt cursor file {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(DbsError::Storage(format!(
            "failed to read cursor file {}: {e}",
            path.display()
        ))),
    }
}

/// The saved cursor for `target`, or `None` before its first export.
pub fn load_cursor(path: &Path, target: &str) -> Result<Option<Timestamp>, DbsError> {
    let map: BTreeMap<String, String> = load_map(path)?;
    Ok(parse_iso(map.get(target).map(String::as_str)))
}

/// [`load_cursor`] for an export run at `now`. A future-dated cursor (the
/// clock moved back, or the file was edited) would select nothing until the
/// clock passed it, so it is ignored, with a warning to show the user.
pub(crate) fn load_checked(
    path: &Path,
    target: &str,
    now: Timestamp,
) -> Result<(Option<Timestamp>, Option<String>), DbsError> {
    Ok(match load_cursor(path, target)? {
        Some(saved) if saved > now => (
            None,
            Some(format!(
                "export cursor {} is in the future (check the clock); exporting everything",
                iso_z(saved)
            )),
        ),
        saved => (saved, None),
    })
}

/// Records `at` as `target`'s cursor, keeping other targets' cursors and a
/// later value already saved for this one (a run that started earlier may
/// finish last).
pub fn save_cursor(path: &Path, target: &str, at: Timestamp) -> Result<(), DbsError> {
    save_with(path, target, at, || {})
}

/// `loaded` runs between the read and the write, for tests.
fn save_with(
    path: &Path,
    target: &str,
    at: Timestamp,
    loaded: impl FnOnce(),
) -> Result<(), DbsError> {
    let _lock = lock(path)?;
    let mut map: BTreeMap<String, String> = load_map(path)?;
    loaded();
    let now = Timestamp::now();
    if parse_iso(map.get(target).map(String::as_str)).is_some_and(|s| s >= at && s <= now) {
        return Ok(());
    }
    map.insert(target.to_string(), iso_z(at));
    let text = serde_json::to_string_pretty(&map)
        .map_err(|e| DbsError::Storage(format!("failed to encode cursors: {e}")))?;
    TmpFile::write(path, text.as_bytes())
        .and_then(|tmp| tmp.persist(path))
        .map_err(|e| DbsError::Storage(format!("failed to write {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_no_cursor_and_saves_round_trip_per_target() {
        let dir = std::env::temp_dir().join(format!("dbs-cur-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(CURSOR_FILENAME);
        assert_eq!(load_cursor(&p, "a").unwrap(), None);
        let t: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
        save_cursor(&p, "a", t).unwrap();
        assert_eq!(load_cursor(&p, "a").unwrap(), Some(t));
        assert_eq!(load_cursor(&p, "b").unwrap(), None);
        std::fs::write(&p, "{nope").unwrap();
        assert!(load_cursor(&p, "a").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fresh(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dbs-cur-{label}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(CURSOR_FILENAME)
    }

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// Writer A stops inside its read-modify-write; writer B, started then,
    /// must not get in (without the lock it would finish during the pause
    /// and A would overwrite it).
    fn interleave(p: &Path, a: (&str, Timestamp), b: (&str, Timestamp)) {
        use std::sync::{mpsc, Barrier};
        let inside = Barrier::new(2);
        let release = Barrier::new(2);
        let (done, b_done) = mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                save_with(p, a.0, a.1, || {
                    inside.wait();
                    release.wait();
                })
                .unwrap();
            });
            inside.wait();
            s.spawn(move || {
                save_cursor(p, b.0, b.1).unwrap();
                done.send(()).unwrap();
            });
            let early = b_done.recv_timeout(Duration::from_millis(300));
            release.wait();
            assert!(early.is_err(), "second writer got in while the first held");
        });
    }

    #[test]
    fn a_future_dated_cursor_warns_and_is_replaced() {
        let p = fresh("future");
        let (now, future) = (Timestamp::now(), at("2999-01-01T00:00:00Z"));
        save_cursor(&p, "a", future).unwrap();
        let (since, warning) = load_checked(&p, "a", now).unwrap();
        assert_eq!(since, None);
        assert!(warning.unwrap().contains("in the future"));
        save_cursor(&p, "a", now).unwrap();
        assert_eq!(load_checked(&p, "a", now).unwrap().1, None);
        assert!(load_cursor(&p, "a").unwrap().unwrap() < future);
    }

    #[test]
    fn concurrent_saves_of_two_keys_keep_both() {
        let p = fresh("two");
        let (t1, t2) = (at("2026-01-01T00:00:00Z"), at("2026-01-02T00:00:00Z"));
        interleave(&p, ("a", t1), ("b", t2));
        assert_eq!(load_cursor(&p, "a").unwrap(), Some(t1));
        assert_eq!(load_cursor(&p, "b").unwrap(), Some(t2));
    }

    #[test]
    fn a_key_never_moves_backwards() {
        let p = fresh("order");
        let (old, new) = (at("2026-01-01T00:00:00Z"), at("2026-01-02T00:00:00.5Z"));
        // The newer run holds the lock first, the older one finishes last.
        interleave(&p, ("a", new), ("a", old));
        assert_eq!(load_cursor(&p, "a").unwrap(), Some(new));
        // The older run holds the lock first.
        let p = fresh("order2");
        interleave(&p, ("a", old), ("a", new));
        assert_eq!(load_cursor(&p, "a").unwrap(), Some(new));
    }
}
