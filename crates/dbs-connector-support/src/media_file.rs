//! Safe helpers for connectors that cache media under a download dir.
//! Cache paths are never trusted: a symlink planted at one must neither
//! be reused as media nor written through.

use std::io;
use std::path::{Path, PathBuf};

/// Size of `path` if it is a non-empty regular file, not a symlink.
pub fn plain_file_len(path: &Path) -> Option<u64> {
    let m = std::fs::symlink_metadata(path).ok()?;
    (m.is_file() && m.len() > 0).then_some(m.len())
}

/// Writes `bytes` to `dest` through a fresh temp file in the same
/// directory and renames it into place, so a symlink at `dest` is
/// replaced, never followed.
///
/// # Errors
/// Directory creation, write or rename failed.
pub fn write_new(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let dir = dest.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = tmp_sibling(dest);
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&tmp, dest));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn tmp_sibling(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.tmp-{}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(label: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("dbs-support-media-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn plain_file_len_requires_a_non_empty_regular_file() {
        let d = dir("plain");
        std::fs::write(d.join("a"), b"xy").unwrap();
        std::fs::write(d.join("empty"), b"").unwrap();
        assert_eq!(plain_file_len(&d.join("a")), Some(2));
        assert_eq!(plain_file_len(&d.join("empty")), None);
        assert_eq!(plain_file_len(&d.join("missing")), None);
        assert_eq!(plain_file_len(&d), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_plain_files_and_are_replaced_not_followed() {
        let d = dir("link");
        let outside = d.join("outside");
        std::fs::write(&outside, b"secret").unwrap();
        let link = d.join("1.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(plain_file_len(&link), None);
        write_new(&link, b"new").unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"secret");
        assert_eq!(std::fs::read(&link).unwrap(), b"new");
        assert_eq!(plain_file_len(&link), Some(3));
    }

    #[test]
    fn write_new_creates_missing_directories() {
        let d = dir("mk");
        write_new(&d.join("sub/f.bin"), b"z").unwrap();
        assert_eq!(std::fs::read(d.join("sub/f.bin")).unwrap(), b"z");
    }
}
