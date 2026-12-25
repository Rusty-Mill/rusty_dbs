//! Per-target export cursors for incremental export (`dbs export
//! --changed-since-last`). A small JSON map `{target: iso8601}` kept in
//! a file next to the config, so no DB migration is needed.

use std::collections::BTreeMap;
use std::path::Path;

use jiff::Timestamp;

use crate::errors::DbsError;
use crate::timeutil::{iso_z, parse_iso};

pub const CURSOR_FILENAME: &str = "export-cursors.json";

/// Overlap between consecutive incremental exports: a cursor trails run
/// start by this long, because a concurrent backup batch stamps its rows
/// before it commits. Re-sent rows are idempotent, missed ones are not.
pub const CURSOR_OVERLAP_SECS: i64 = 300;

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
    Ok(parse_iso(load_map(path)?.get(target).map(String::as_str)))
}

/// Records `at` as `target`'s cursor (atomic temp-file replace).
pub fn save_cursor(path: &Path, target: &str, at: Timestamp) -> Result<(), DbsError> {
    let mut map = load_map(path)?;
    map.insert(target.to_string(), iso_z(at));
    let text = serde_json::to_string_pretty(&map)
        .map_err(|e| DbsError::Storage(format!("failed to encode cursors: {e}")))?;
    // Unique temp name so concurrent writers never share an inode. The
    // read-modify-write itself is not locked (MSRV predates `File::lock`):
    // run one incremental export at a time per config.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        DbsError::Storage(format!("failed to write {}: {e}", path.display()))
    })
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
}
