//! Rotated database snapshots and the restore drill.
//!
//! A snapshot is a `VACUUM INTO` copy named `dbs-<UTC stamp>.db`
//! (`.db.enc` when encrypted with the export AES-GCM format). Names sort
//! chronologically, so rotation is "keep the last N names". The drill
//! proves a snapshot is restorable: decrypt to a temp file, run
//! `PRAGMA integrity_check`, count rows, compare against the live DB.

use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::crypto::{decrypt_file, EncryptingWriter};
use crate::errors::DbsError;

const PREFIX: &str = "dbs-";
const EXT: &str = ".db";
const EXT_ENC: &str = ".db.enc";

/// `[dbs] snapshot_*` settings. No `dir` means snapshots are off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotConfig {
    pub dir: Option<String>,
    /// Newest snapshots to keep (0 is treated as 1: never delete the one just made).
    pub keep: u32,
    /// Env var holding the passphrase; present means encrypt.
    pub passphrase_env: Option<String>,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            dir: None,
            keep: 7,
            passphrase_env: None,
        }
    }
}

fn io_err(what: &str, e: std::io::Error) -> DbsError {
    DbsError::Storage(format!("snapshot {what}: {e}"))
}

/// `dbs-20261224T125900123Z.db` (`.db.enc` when `encrypted`): UTC to the
/// millisecond, so names sort chronologically and rarely collide (publishing
/// never overwrites regardless).
pub fn snapshot_name(now: jiff::Timestamp, encrypted: bool) -> String {
    let ext = if encrypted { EXT_ENC } else { EXT };
    let ms = now.subsec_nanosecond() / 1_000_000;
    format!("{PREFIX}{}{ms:03}Z{ext}", now.strftime("%Y%m%dT%H%M%S"))
}

/// Exactly what [`snapshot_name`] produces; anything else in the directory
/// (`dbs-archive.db`, ...) is not ours to rotate.
fn is_snapshot_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(PREFIX) else {
        return false;
    };
    let Some(stamp) = rest
        .strip_suffix(EXT_ENC)
        .or_else(|| rest.strip_suffix(EXT))
    else {
        return false;
    };
    let b = stamp.as_bytes();
    b.len() == 19
        && b[8] == b'T'
        && b[18] == b'Z'
        && b[..18]
            .iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
}

/// Snapshots in `dir`, oldest first. A missing dir is empty.
pub fn list_snapshots(dir: &Path) -> Result<Vec<PathBuf>, DbsError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_err("list", e)),
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_snapshot_name)
                && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
        })
        .collect();
    found.sort();
    Ok(found)
}

/// Deletes all but the newest `keep` snapshots; returns the removed paths.
/// `protect` (the snapshot just written) counts toward `keep` but is never
/// deleted, even if a clock step left older files with later names.
pub fn rotate(dir: &Path, keep: u32, protect: Option<&Path>) -> Result<Vec<PathBuf>, DbsError> {
    let all = list_snapshots(dir)?;
    let excess = all.len().saturating_sub(keep.max(1) as usize);
    let doomed: Vec<PathBuf> = all
        .into_iter()
        .filter(|p| Some(p.as_path()) != protect)
        .take(excess)
        .collect();
    for path in &doomed {
        std::fs::remove_file(path).map_err(|e| io_err("remove", e))?;
    }
    Ok(doomed)
}

/// Owner-only (0700) directory created exclusively, removed with its
/// contents on drop. Holds plaintext and unfinished files, so a crash or
/// error never leaves them where a listing or another user can reach them.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn create_in(parent: &Path, label: &str) -> Result<Self, DbsError> {
        let path = parent.join(format!(
            ".{label}-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&path)
            .map_err(|e| io_err("staging dir", e))?;
        Ok(Self(path))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Encrypts `plain` into `dest` (export format). `dest` must not exist.
fn encrypt_file(plain: &Path, dest: &Path, passphrase: &str) -> Result<(), DbsError> {
    let mut src = std::fs::File::open(plain).map_err(|e| io_err("open", e))?;
    let out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| io_err("create", e))?;
    let mut writer = EncryptingWriter::new(out, passphrase)?;
    std::io::copy(&mut src, &mut writer).map_err(|e| io_err("encrypt", e))?;
    writer.finish()?.flush().map_err(|e| io_err("flush", e))
}

/// Takes one snapshot into `dir`: `write_plain` creates a plaintext database
/// inside a private staging directory, which is optionally encrypted, then
/// published with a hard link (atomic, never replaces an existing snapshot)
/// and only then rotated. Any error leaves `dir` untouched.
pub fn take(
    dir: &Path,
    keep: u32,
    passphrase: Option<&str>,
    write_plain: impl FnOnce(&Path) -> Result<u64, DbsError>,
) -> Result<SnapshotOutcome, DbsError> {
    std::fs::create_dir_all(dir).map_err(|e| io_err("create dir", e))?;
    let staging = PrivateDir::create_in(dir, "staging")?;
    let plain = staging.0.join("snapshot.db");
    let mut bytes = write_plain(&plain)?;
    let mut ready = plain;
    if let Some(pass) = passphrase {
        let enc = staging.0.join("snapshot.db.enc");
        encrypt_file(&ready, &enc, pass)?;
        std::fs::remove_file(&ready).map_err(|e| io_err("remove plaintext", e))?;
        bytes = std::fs::metadata(&enc)
            .map_err(|e| io_err("stat", e))?
            .len();
        ready = enc;
    }
    #[cfg(unix)]
    std::fs::set_permissions(&ready, std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .map_err(|e| io_err("chmod", e))?;
    let path = dir.join(snapshot_name(jiff::Timestamp::now(), passphrase.is_some()));
    std::fs::hard_link(&ready, &path).map_err(|e| io_err("publish", e))?;
    let removed = rotate(dir, keep, Some(&path))?.len();
    Ok(SnapshotOutcome {
        path,
        bytes,
        removed,
    })
}

/// What one automatic snapshot produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotOutcome {
    pub path: PathBuf,
    pub bytes: u64,
    /// Older snapshots deleted by rotation.
    pub removed: usize,
}

/// Row counts that must survive a restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub sources: u64,
    pub items: u64,
    pub revisions: u64,
}

/// Outcome of [`restore_drill`]. `ok` is the verdict on the snapshot alone:
/// `problems` means the snapshot itself is bad. `warnings` are about the
/// comparison with the live database (unreadable, or fewer rows than the
/// snapshot) and never fail the drill, so a damaged live DB cannot veto
/// recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrillReport {
    pub snapshot: String,
    pub encrypted: bool,
    pub integrity: String,
    pub snapshot_counts: Counts,
    pub live_counts: Option<Counts>,
    pub problems: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl DrillReport {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

fn count(conn: &Connection, table: &str) -> Result<u64, DbsError> {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
        r.get::<_, i64>(0)
    })
    .map(|n| u64::try_from(n).unwrap_or(0))
    .map_err(|e| DbsError::Storage(format!("count {table}: {e}")))
}

fn open_ro(path: &Path) -> Result<Connection, DbsError> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| DbsError::Storage(format!("open {}: {e}", path.display())))
}

/// Counts rows in a database file (read-only).
pub fn count_rows(path: &Path) -> Result<Counts, DbsError> {
    let conn = open_ro(path)?;
    Ok(Counts {
        sources: count(&conn, "sources")?,
        items: count(&conn, "items")?,
        revisions: count(&conn, "item_revisions")?,
    })
}

fn integrity(path: &Path) -> Result<String, DbsError> {
    open_ro(path)?
        .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
        .map_err(|e| DbsError::Storage(format!("integrity_check: {e}")))
}

/// Verifies `snapshot` (encrypted ones are decrypted into a private temp
/// dir first; plain ones are opened read-only in place) and compares counts
/// with `live` when it exists. A corrupt snapshot is an error or a
/// `problems` entry; the live comparison only ever adds `warnings`.
/// Revision counts are not compared: pruning legitimately shrinks them.
pub fn restore_drill(
    snapshot: &Path,
    passphrase: Option<&str>,
    live: Option<&Path>,
) -> Result<DrillReport, DbsError> {
    let encrypted = crate::crypto::is_encrypted(snapshot);
    let tmp;
    let target: PathBuf = if encrypted {
        let pass = passphrase.ok_or_else(|| {
            DbsError::Config("snapshot is encrypted: a passphrase is required".to_string())
        })?;
        tmp = PrivateDir::create_in(&std::env::temp_dir(), "dbs-drill")?;
        let plain = tmp.0.join("restored.db");
        decrypt_file(snapshot, &plain, pass)?;
        plain
    } else {
        snapshot.to_path_buf()
    };
    let target = target.as_path();

    let integrity = integrity(target)?;
    let snapshot_counts = count_rows(target)?;
    let mut warnings = Vec::new();
    let live_counts = match live {
        Some(p) if p.is_file() => match count_rows(p) {
            Ok(c) => Some(c),
            Err(e) => {
                warnings.push(format!("live database not compared: {e}"));
                None
            }
        },
        _ => None,
    };

    let mut problems = Vec::new();
    if integrity != "ok" {
        problems.push(format!("integrity_check: {integrity}"));
    }
    if let Some(l) = live_counts {
        for (name, snap, now) in [
            ("sources", snapshot_counts.sources, l.sources),
            ("items", snapshot_counts.items, l.items),
        ] {
            if snap > now {
                warnings.push(format!(
                    "snapshot has {snap} {name} but the live database only {now}"
                ));
            }
        }
    }
    Ok(DrillReport {
        snapshot: snapshot.display().to_string(),
        encrypted,
        integrity,
        snapshot_counts,
        live_counts,
        problems,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dbs-snapshot-test-{label}-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_db(path: &Path, items: u32) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE sources(id); CREATE TABLE items(id); CREATE TABLE item_revisions(id);",
        )
        .unwrap();
        for i in 0..items {
            c.execute("INSERT INTO items VALUES (?1)", [i]).unwrap();
        }
        c.execute("INSERT INTO sources VALUES (1)", []).unwrap();
    }

    #[test]
    fn names_sort_chronologically_and_flag_encryption() {
        let a = snapshot_name("2026-01-02T03:04:05Z".parse().unwrap(), false);
        let b = snapshot_name("2026-01-02T03:04:06Z".parse().unwrap(), true);
        assert_eq!(a, "dbs-20260102T030405000Z.db");
        assert_eq!(b, "dbs-20260102T030406000Z.db.enc");
        assert!(is_snapshot_name(&a) && is_snapshot_name(&b));
        for bad in [
            "dbs-archive.db",
            "dbs-manual.db.enc",
            "dbs-1.db",
            "x-20260102T030405000Z.db",
        ] {
            assert!(!is_snapshot_name(bad), "{bad}");
        }
        assert!(a < b);
    }

    #[test]
    fn rotate_keeps_newest_and_ignores_foreign_files() {
        let d = dir("rotate");
        let n1 = "dbs-20260101T000000000Z.db";
        for n in [
            n1,
            "dbs-20260102T000000000Z.db.enc",
            "dbs-20260103T000000000Z.db",
            "notes.txt",
            "dbs-archive.db",
        ] {
            std::fs::write(d.join(n), "x").unwrap();
        }
        let removed = rotate(&d, 2, None).unwrap();
        assert_eq!(removed, vec![d.join(n1)]);
        assert!(d.join("dbs-archive.db").exists());
        assert_eq!(list_snapshots(&d).unwrap().len(), 2);
        assert!(d.join("notes.txt").exists());
        assert!(
            rotate(&d, 0, None).unwrap().len() == 1,
            "keep 0 still keeps one"
        );
        assert!(list_snapshots(&d.join("missing")).unwrap().is_empty());
    }

    #[test]
    fn take_writes_encrypts_and_rotates() {
        let d = dir("take");
        std::fs::write(d.join("dbs-20200101T000000000Z.db"), "old").unwrap();
        let out = take(&d, 1, Some("pw"), |p| {
            make_db(p, 2);
            Ok(1)
        })
        .unwrap();
        let leftovers = std::fs::read_dir(&d).unwrap().count();
        assert_eq!(leftovers, 1, "staging dir and plaintext must be gone");
        assert!(out.path.to_string_lossy().ends_with(".db.enc"));
        assert_eq!(out.removed, 1);
        assert_eq!(list_snapshots(&d).unwrap(), vec![out.path.clone()]);
        assert!(restore_drill(&out.path, Some("pw"), None).unwrap().ok());
    }

    #[test]
    fn take_never_rotates_away_the_snapshot_it_just_wrote() {
        let d = dir("future");
        let future = d.join("dbs-99990101T000000000Z.db");
        std::fs::write(&future, "from a skewed clock").unwrap();
        let out = take(&d, 1, None, |p| {
            make_db(p, 1);
            Ok(1)
        })
        .unwrap();
        assert_eq!(list_snapshots(&d).unwrap(), vec![out.path]);
        assert!(!future.exists());
    }

    #[test]
    fn failed_write_publishes_nothing_and_keeps_old_snapshots() {
        let d = dir("fail-take");
        let old = d.join("dbs-20200101T000000000Z.db");
        std::fs::write(&old, "old").unwrap();
        let r = take(&d, 1, None, |p| {
            std::fs::write(p, "partial").unwrap();
            Err(DbsError::Storage("boom".into()))
        });
        assert!(r.is_err());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        assert!(old.exists());
    }

    #[cfg(unix)]
    #[test]
    fn staging_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("perm");
        take(&d, 1, None, |p| {
            let mode = std::fs::metadata(p.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "staging dir mode {mode:o}");
            make_db(p, 1);
            Ok(1)
        })
        .unwrap();
    }

    #[test]
    fn drill_passes_fresh_plain_and_encrypted_snapshots() {
        let d = dir("pass");
        let live = d.join("live.db");
        make_db(&live, 3);
        let snap = d.join("dbs-a.db");
        std::fs::copy(&live, &snap).unwrap();
        let r = restore_drill(&snap, None, Some(&live)).unwrap();
        assert!(r.ok(), "{:?}", r.problems);
        assert_eq!(r.snapshot_counts.items, 3);

        let enc = d.join("dbs-a.db.enc");
        encrypt_file(&snap, &enc, "pw").unwrap();
        let r = restore_drill(&enc, Some("pw"), Some(&live)).unwrap();
        assert!(r.ok() && r.encrypted);
    }

    #[test]
    fn drill_fails_on_corruption_wrong_passphrase_and_lost_rows() {
        let d = dir("fail");
        let live = d.join("live.db");
        make_db(&live, 3);
        let snap = d.join("dbs-a.db");
        std::fs::copy(&live, &snap).unwrap();

        let mut bytes = std::fs::read(&snap).unwrap();
        bytes[..64].fill(0xAB);
        let bad = d.join("dbs-bad.db");
        std::fs::write(&bad, bytes).unwrap();
        assert!(restore_drill(&bad, None, Some(&live)).is_err());

        let enc = d.join("dbs-a.db.enc");
        encrypt_file(&snap, &enc, "pw").unwrap();
        assert!(restore_drill(&enc, Some("nope"), None).is_err());
        assert!(restore_drill(&enc, None, None).is_err());
        let mut tampered = std::fs::read(&enc).unwrap();
        let mid = tampered.len() / 2;
        tampered[mid] ^= 0xFF;
        std::fs::write(&enc, tampered).unwrap();
        assert!(restore_drill(&enc, Some("pw"), None).is_err());

        // Fewer live rows is a warning, not a failed snapshot.
        let small = d.join("small.db");
        make_db(&small, 1);
        let r = restore_drill(&live, None, Some(&small)).unwrap();
        assert!(r.ok());
        assert!(r.warnings[0].contains("items"), "{:?}", r.warnings);

        // A damaged live DB must not veto an intact snapshot.
        let broken = d.join("broken.db");
        std::fs::write(&broken, "not a database at all").unwrap();
        let r = restore_drill(&live, None, Some(&broken)).unwrap();
        assert!(r.ok());
        assert!(r.warnings[0].contains("not compared"), "{:?}", r.warnings);

        // Pruned live revisions are ordinary drift: no warning at all.
        let pruned = d.join("pruned.db");
        make_db(&pruned, 3);
        Connection::open(&live)
            .unwrap()
            .execute("INSERT INTO item_revisions VALUES (1)", [])
            .unwrap();
        let r = restore_drill(&live, None, Some(&pruned)).unwrap();
        assert!(r.ok() && r.warnings.is_empty(), "{:?}", r.warnings);
    }
}
