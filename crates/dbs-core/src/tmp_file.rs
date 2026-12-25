//! Temp files for write-then-rename publication.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A sibling of the destination that no other run writes to (process id plus
/// a per-process counter). Removed on drop, a no-op once renamed away.
pub(crate) struct TmpFile(pub(crate) PathBuf);

impl TmpFile {
    pub(crate) fn beside(dest: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut name = dest.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}-{n}.tmp", std::process::id()));
        Self(dest.with_file_name(name))
    }
}

impl Drop for TmpFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
