//! All-or-nothing removal of an installed tree.
//!
//! `remove_dir_all` deletes file by file. A build resolving the tree meanwhile,
//! or any later build when the walk stops half way (a locked file, a killed
//! daemon), saw an install that still had its `.install_complete` sentinel and
//! its `gcc` but not its `as`. GCC then falls back to the host `as` on `PATH`,
//! which rejects `--longcalls` (FastLED/fbuild#2556).
//!
//! Renaming the tree away first means a reader finds all of it or none of it.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::paths;

/// Remove `installed` so that no observer can see part of it.
///
/// An error means the tree is untouched at its original path. Once the rename
/// succeeds the eviction has happened: a failure to delete the renamed tree is
/// logged and left to `gc::reconcile`, which collects it as an orphan.
pub(super) fn remove_installed_tree(cache_root: &Path, installed: &Path) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let evicting = paths::evicting_root(cache_root);
    std::fs::create_dir_all(&evicting)?;
    let doomed = evicting.join(format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fbuild_core::platform::fs::rename_path(installed, &doomed)?;
    if let Err(error) = std::fs::remove_dir_all(&doomed) {
        tracing::warn!(
            "evicted {} but could not delete {}: {error}",
            installed.display(),
            doomed.display()
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "evict_tests.rs"]
mod tests;
