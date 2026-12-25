//! Temp files and directories for write-then-publish.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A sibling of the destination that this value created itself (exclusive
/// create, so it never follows or truncates an existing path). Removed on
/// drop unless renamed away by [`TmpFile::persist`].
#[derive(Debug)]
pub(crate) struct TmpFile(PathBuf);

impl TmpFile {
    pub(crate) fn create(dest: &Path) -> io::Result<(Self, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let mut name = dest.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".{}-{n}.tmp", std::process::id()));
            let path = dest.with_file_name(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((Self(path), file)),
                // Someone else's file (e.g. a crashed run with our pid): skip it.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// A temp file holding `bytes`, synced.
    pub(crate) fn write(dest: &Path, bytes: &[u8]) -> io::Result<Self> {
        let (tmp, mut file) = Self::create(dest)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(tmp)
    }

    #[cfg(test)]
    fn path(&self) -> &Path {
        &self.0
    }

    /// Publishes over `dest`, replacing what is there.
    pub(crate) fn persist(mut self, dest: &Path) -> io::Result<()> {
        std::fs::rename(&self.0, dest)?;
        // The name is free again and no longer ours to remove.
        self.0 = PathBuf::new();
        Ok(())
    }

    /// Publishes at `dest` only if nothing is there (hard link, atomic);
    /// fails with `AlreadyExists` otherwise.
    pub(crate) fn persist_new(&self, dest: &Path) -> io::Result<()> {
        std::fs::hard_link(&self.0, dest)
    }
}

impl Drop for TmpFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// A new hidden directory this value created, removed with its contents on
/// drop unless renamed away by [`TmpDir::persist`].
#[derive(Debug)]
pub(crate) struct TmpDir(PathBuf);

impl TmpDir {
    pub(crate) fn create_in(parent: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".partial-{}-{n}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Renames to `dest`, which on Unix may only be an empty directory.
    pub(crate) fn persist(mut self, dest: &Path) -> io::Result<()> {
        std::fs::rename(&self.0, dest)?;
        self.0 = PathBuf::new();
        Ok(())
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Makes the names in `dir` durable. A no-op off Unix, where callers that
/// depend on it must not run.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// [`sync_dir`] of the directory holding `path` (`.` for a bare file name).
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => sync_dir(dir),
        Some(_) => sync_dir(Path::new(".")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_paths_are_never_followed_truncated_or_removed() {
        let dir = std::env::temp_dir().join(format!("dbs-tmpfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out");
        // Occupy the names the next calls would pick (the counter is shared
        // with other tests, so cover a range).
        let taken: Vec<PathBuf> = (0..2000)
            .map(|n| dir.join(format!("out.{}-{n}.tmp", std::process::id())))
            .collect();
        for p in &taken {
            std::fs::write(p, "theirs").unwrap();
        }
        let tmp = TmpFile::write(&dest, b"ours").unwrap();
        assert!(!taken.contains(&tmp.path().to_path_buf()));
        drop(tmp);
        assert!(taken
            .iter()
            .all(|p| std::fs::read_to_string(p).unwrap() == "theirs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
