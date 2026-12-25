//! Publication of a target's files. A target may create files and may
//! replace only those it wrote itself, unchanged since: `export-owned.json`
//! beside the cursor file records each one's target and content hash.
//! Every destination is checked before any is changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{bad, check_protected};
use crate::errors::DbsError;
use crate::export_cursor::{load_map, store_map};
use crate::tmp_file::{sync_parent, TmpFile};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Owned {
    target: String,
    /// Hash being written, and the one it replaces: both are ours, so a
    /// crash between recording and writing does not disown the file.
    sha256: String,
    previous: Option<String>,
}

pub(super) fn record_path(cursor_path: &Path) -> PathBuf {
    cursor_path.with_file_name("export-owned.json")
}

fn io(path: &Path, e: std::io::Error) -> DbsError {
    DbsError::Storage(format!("failed to write {}: {e}", path.display()))
}

fn hash(path: &Path) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// One spelling per destination, whatever aliases its directory.
fn key(dest: &Path) -> std::io::Result<String> {
    let abs = std::path::absolute(dest)?;
    let real = match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => dir.canonicalize()?.join(name),
        _ => abs,
    };
    real.into_os_string()
        .into_string()
        .map_err(|_| std::io::Error::other("path is not UTF-8"))
}

pub(super) struct Publisher<'a> {
    pub(super) target: &'a str,
    pub(super) cursor_path: &'a Path,
    pub(super) protected: &'a [PathBuf],
}

impl Publisher<'_> {
    /// Puts a directory export's file `name` in a temp file beside its
    /// destination.
    pub(super) fn stage(
        &self,
        dir: &Path,
        name: &str,
        bytes: &[u8],
    ) -> Result<(PathBuf, TmpFile), DbsError> {
        let mut parts = Path::new(name).components();
        if !matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        ) {
            return Err(bad(self.target, &format!("unsafe file name {name:?}")));
        }
        let dest = dir.join(name);
        let tmp = TmpFile::write(&dest, bytes).map_err(|e| io(&dest, e))?;
        Ok((dest, tmp))
    }

    /// Checks every destination, records ownership, then publishes in order.
    /// Call with the export state lock held.
    pub(super) fn publish(&self, files: Vec<(PathBuf, TmpFile)>) -> Result<(), DbsError> {
        let records = record_path(self.cursor_path);
        let mut owned: BTreeMap<String, Owned> = load_map(&records)?;
        let mut seen = BTreeSet::new();
        let mut plan = Vec::new();
        for (dest, tmp) in files {
            check_protected(self.protected, self.target, &dest)?;
            let key = key(&dest).map_err(|e| io(&dest, e))?;
            if !seen.insert(key.clone()) {
                return Err(bad(
                    self.target,
                    &format!("two outputs are named {}", dest.display()),
                ));
            }
            let previous = match std::fs::symlink_metadata(&dest) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(io(&dest, e)),
                Ok(meta) => {
                    let current = if meta.is_file() {
                        Some(hash(&dest).map_err(|e| io(&dest, e))?)
                    } else {
                        None
                    };
                    let ours = owned.get(&key).is_some_and(|o| {
                        o.target == self.target
                            && current
                                .as_ref()
                                .is_some_and(|c| *c == o.sha256 || Some(c) == o.previous.as_ref())
                    });
                    if !ours {
                        return Err(bad(
                            self.target,
                            &format!(
                                "{} exists and was not written by this target, or was \
                                 changed since; nothing was written. Move or delete it",
                                dest.display()
                            ),
                        ));
                    }
                    current
                }
            };
            let record = Owned {
                target: self.target.to_string(),
                sha256: hash(tmp.path()).map_err(|e| io(&dest, e))?,
                previous: previous.clone(),
            };
            owned.insert(key, record);
            plan.push((dest, tmp, previous.is_some()));
        }
        store_map(&records, &owned)?;
        sync_parent(&records).map_err(|e| io(&records, e))?;
        let last = plan.len().saturating_sub(1);
        for (i, (dest, tmp, replace)) in plan.into_iter().enumerate() {
            // The last file (the notes state) records progress: everything
            // before it must be durable first.
            if i == last {
                sync_parent(&dest).map_err(|e| io(&dest, e))?;
            }
            if replace {
                tmp.persist(&dest)
            } else {
                tmp.persist_new(&dest)
            }
            .map_err(|e| io(&dest, e))?;
            if i == last {
                sync_parent(&dest).map_err(|e| io(&dest, e))?;
            }
        }
        Ok(())
    }
}
