//! Garbage collection for the two-phase disk cache.
//!
//! Eviction order (cheap to expensive):
//! 1. Installed directories (LRU-first, skip pinned/leased)
//! 2. Archive files (LRU-first, skip leased)
//!
//! GC stops at LOW_WATERMARK to avoid over-evicting.

use super::budget::CacheBudget;
use super::index::CacheIndex;
use std::path::Path;
use std::time::Duration;

/// Default window during which an unindexed filesystem entry is presumed to be
/// a sibling slot's in-flight work rather than a crash leftover.
///
/// Not every writer takes an install lock (a plain archive download, a daemon
/// that died between `create_dir` and `owner.txt`), so freshness is the second,
/// lock-free signal. Deferring a collection by one window is always safe: the
/// entry is collected on a later pass. CI can tune it with
/// `FBUILD_CACHE_ORPHAN_GRACE_SECS` (`0` = judge lock state only).
const ORPHAN_GRACE: Duration = Duration::from_secs(10 * 60);

/// Read the reconciliation grace window, honoring `FBUILD_CACHE_ORPHAN_GRACE_SECS`.
fn orphan_grace() -> Duration {
    match std::env::var("FBUILD_CACHE_ORPHAN_GRACE_SECS") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(secs) => Duration::from_secs(secs),
            Err(_) => ORPHAN_GRACE,
        },
        Err(_) => ORPHAN_GRACE,
    }
}

/// Could a concurrent slot own this path right now?
///
/// Two independent signals, either of which is enough to leave it alone: a live
/// `.install.lock` held by this path's installer, or a modification time inside
/// the grace window. Unreadable metadata is treated as *not* in flight so a
/// vanished entry is still collected.
fn in_flight(path: &Path, grace: Duration) -> bool {
    if crate::install_lock::install_in_progress(path) {
        return true;
    }
    match std::fs::symlink_metadata(path).and_then(|meta| meta.modified()) {
        Ok(modified) => modified.elapsed().map(|age| age < grace).unwrap_or(false),
        Err(_) => false,
    }
}

/// How long an entry must have gone unused before the background sweep may
/// evict it, however far over budget the cache is.
///
/// Resolving a package touches its row, and an operation is capped at 60
/// minutes, so everything a live build resolved stays younger than this. That
/// holds for a build in a sibling daemon too, which the in-process
/// `operation_in_progress` deferral cannot see (FastLED/fbuild#2556).
pub const BACKGROUND_GC_IDLE_FLOOR: Duration = Duration::from_secs(65 * 60);

/// What a GC pass may touch.
pub struct GcPolicy<'a> {
    /// Entries used more recently than this are kept.
    pub idle_floor: Duration,
    /// Asked before every eviction; `false` ends the pass.
    pub keep_going: &'a dyn Fn() -> bool,
}

impl GcPolicy<'_> {
    /// An explicit request (`fbuild purge`, `/api/cache/gc`): evict by budget.
    pub const EXPLICIT: GcPolicy<'static> = GcPolicy {
        idle_floor: Duration::ZERO,
        keep_going: &|| true,
    };

    /// Re-read at eviction time: the pass works from a list it took earlier,
    /// and a build may have resolved or leased the entry since.
    fn may_evict(&self, index: &CacheIndex, entry_id: i64) -> rusqlite::Result<bool> {
        index.is_evictable(entry_id, self.idle_floor)
    }
}

/// Report of a GC run.
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    pub installed_evicted: u64,
    pub installed_bytes_freed: u64,
    pub archives_evicted: u64,
    pub archive_bytes_freed: u64,
    pub leases_reaped: usize,
    pub orphan_files_removed: usize,
    pub orphan_rows_cleaned: usize,
    /// Trees under `toolchains/` and `platforms/` with no index row. Reported
    /// only: several installers there never write one, so absence of a row
    /// does not mean a tree is dead.
    pub unindexed_dirs: usize,
}

impl GcReport {
    pub fn total_bytes_freed(&self) -> u64 {
        self.installed_bytes_freed + self.archive_bytes_freed
    }
}

impl std::fmt::Display for GcReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GC: freed {} installed ({} bytes), {} archives ({} bytes), \
             reaped {} leases, {} orphan files, {} orphan rows, {} unindexed",
            self.installed_evicted,
            self.installed_bytes_freed,
            self.archives_evicted,
            self.archive_bytes_freed,
            self.leases_reaped,
            self.orphan_files_removed,
            self.orphan_rows_cleaned,
            self.unindexed_dirs,
        )
    }
}

/// Run a full GC pass against the index and on-disk state.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
pub fn run_gc(
    index: &CacheIndex,
    budget: &CacheBudget,
    policy: &GcPolicy<'_>,
) -> rusqlite::Result<GcReport> {
    let leases_reaped = index.reap_dead_leases()?;
    let mut report = GcReport {
        leases_reaped,
        ..Default::default()
    };

    // Step 1: evict installed directories if over budget
    let mut installed_bytes = index.total_installed_bytes()?.max(0) as u64;
    let total_bytes = index.total_archive_bytes()?.max(0) as u64 + installed_bytes;

    if installed_bytes > budget.installed_budget || total_bytes > budget.high_watermark {
        let target = budget.low_watermark.min(budget.installed_budget);
        let entries = index.lru_installed_entries(1000)?;

        for entry in entries {
            if installed_bytes <= target {
                break;
            }
            if !(policy.keep_going)() {
                return Ok(report);
            }
            if !policy.may_evict(index, entry.id)? {
                continue;
            }
            let bytes = entry.installed_bytes.unwrap_or(0) as u64;

            // Remove the directory from disk
            if let Some(ref path) = entry.installed_path {
                let full_path = index.cache_root().join(path);
                match super::evict::remove_installed_tree(index.cache_root(), &full_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!("GC: failed to remove {}: {}", full_path.display(), e);
                        continue;
                    }
                }
            }

            index.clear_installed(entry.id)?;
            installed_bytes = installed_bytes.saturating_sub(bytes);
            report.installed_evicted += 1;
            report.installed_bytes_freed += bytes;

            // If archive was already gone, delete the now-empty row
            if entry.archive_path.is_none() {
                index.delete_entry(entry.id)?;
            }
        }
    }

    // Step 2: evict archives if over per-phase budget OR combined high watermark
    let mut archive_bytes = index.total_archive_bytes()?.max(0) as u64;
    let mut total_bytes = archive_bytes + installed_bytes;

    if archive_bytes > budget.archive_budget || total_bytes > budget.high_watermark {
        let entries = index.lru_archive_entries(1000)?;

        for entry in entries {
            if archive_bytes <= budget.archive_budget && total_bytes <= budget.high_watermark {
                break;
            }
            if !(policy.keep_going)() {
                return Ok(report);
            }
            if !policy.may_evict(index, entry.id)? {
                continue;
            }
            let bytes = entry.archive_bytes.unwrap_or(0) as u64;

            // Remove the archive file from disk
            if let Some(ref path) = entry.archive_path {
                let full_path = index.cache_root().join(path);
                match remove_path(&full_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!("GC: failed to remove {}: {}", full_path.display(), e);
                        continue;
                    }
                }
            }

            index.clear_archive(entry.id)?;
            archive_bytes = archive_bytes.saturating_sub(bytes);
            total_bytes = total_bytes.saturating_sub(bytes);
            report.archives_evicted += 1;
            report.archive_bytes_freed += bytes;

            // If both archive and installed are gone, delete the row
            if entry.installed_path.is_none() {
                index.delete_entry(entry.id)?;
            }
        }
    }

    Ok(report)
}

/// Reconcile the index against the filesystem.
///
/// - Entries pointing to missing paths → null out the column
/// - Files on disk with no index entry → delete (orphans from crashes), except
///   entries a concurrent slot still owns (live install lock, or a modification
///   time inside `orphan_grace()`) — see FastLED/fbuild#2410.
pub fn reconcile(index: &CacheIndex) -> rusqlite::Result<GcReport> {
    reconcile_with_grace(index, orphan_grace())
}

/// [`reconcile`] with the grace window injected, so tests can exercise the
/// crash-leftover path without waiting out the production window.
pub(crate) fn reconcile_with_grace(
    index: &CacheIndex,
    grace: Duration,
) -> rusqlite::Result<GcReport> {
    let mut report = GcReport::default();
    let cache_root = index.cache_root().to_path_buf();

    // Phase 1: check all entries, null out paths that don't exist on disk
    let entries = index.all_entries()?;
    for entry in &entries {
        if let Some(ref path) = entry.archive_path {
            let full = cache_root.join(path);
            if !full.exists() {
                index.clear_archive(entry.id)?;
                report.orphan_rows_cleaned += 1;
            }
        }
        if let Some(ref path) = entry.installed_path {
            let full = cache_root.join(path);
            if !full.exists() {
                index.clear_installed(entry.id)?;
                report.orphan_rows_cleaned += 1;
            } else {
                // Check for .install_complete sentinel
                let sentinel = super::paths::install_complete_sentinel(&full);
                if !sentinel.exists() {
                    // A sibling slot may be extracting into this directory right
                    // now (the sentinel is written last), so never tear it out
                    // from under a live installer or inside the grace window.
                    if in_flight(&full, grace) {
                        continue;
                    }
                    // Partial install — remove it
                    let _ = std::fs::remove_dir_all(&full);
                    index.clear_installed(entry.id)?;
                    report.orphan_files_removed += 1;
                }
            }
        }
    }

    // Phase 2: walk filesystem, remove orphan files not in the index
    let all_entries = index.all_entries()?;
    let preserved = PreservedPaths::collect(&cache_root, &all_entries);

    for phase_root in &[
        super::paths::archives_root(&cache_root),
        super::paths::installed_root(&cache_root),
    ] {
        if !phase_root.exists() {
            continue;
        }
        remove_orphan_entries(phase_root, &preserved, &mut report, grace);
    }
    remove_compact_staging(&cache_root, &mut report);
    for root in super::paths::package_roots(&cache_root) {
        report_unindexed(&root, &preserved, &mut report);
    }

    Ok(report)
}

fn remove_compact_staging(cache_root: &Path, report: &mut GcReport) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(target) = crate::compact_install::staging_target_name(&name.to_string_lossy())
            .map(|name| cache_root.join(name))
        else {
            continue;
        };
        let Some(_install) = crate::install_lock::try_acquire_for_reconciliation(&target) else {
            continue;
        };
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && std::fs::remove_dir_all(entry.path()).is_ok()
        {
            report.orphan_files_removed += 1;
        }
    }
}

#[cfg(test)]
#[test]
fn compact_staging_reconciliation_skips_active_installers() {
    let cache = tempfile::tempdir().unwrap();
    let root = cache.path();
    let target = root.join("1234567890abcdef");
    let staging = root.join("s1234567890abcdef");
    std::fs::create_dir_all(&staging).unwrap();
    let install = crate::install_lock::try_acquire_for_reconciliation(&target).unwrap();
    let mut report = GcReport::default();
    remove_compact_staging(root, &mut report);
    assert!(staging.is_dir());
    assert_eq!(report.orphan_files_removed, 0);

    drop(install);
    remove_compact_staging(root, &mut report);
    assert!(!staging.exists());
    assert_eq!(report.orphan_files_removed, 1);
}

struct PreservedPaths {
    /// Normalized keys for tracked installed directories and tracked archive files/directories.
    roots: std::collections::HashSet<String>,
    /// Normalized keys for every strict ancestor directory of a preserved root up to `cache_root`.
    ancestors: std::collections::HashSet<String>,
}

impl PreservedPaths {
    fn collect(cache_root: &Path, entries: &[super::index::CacheEntry]) -> Self {
        let root_key = fbuild_core::path::normalize_for_key(cache_root);
        let mut roots = std::collections::HashSet::new();
        let mut ancestors = std::collections::HashSet::new();

        for entry in entries {
            for rel in entry.archive_path.iter().chain(entry.installed_path.iter()) {
                let full = fbuild_core::path::normalize(&cache_root.join(rel));
                roots.insert(fbuild_core::path::normalize_for_key(&full));

                let mut cursor = full.parent();
                while let Some(ancestor) = cursor {
                    let ancestor_key = fbuild_core::path::normalize_for_key(ancestor);
                    let inserted = ancestors.insert(ancestor_key.clone());
                    if !inserted || ancestor_key == root_key {
                        break;
                    }
                    cursor = ancestor.parent();
                }
            }
        }

        Self { roots, ancestors }
    }
}

/// Recursively remove unindexed files, symlinks, `.partial` staging directories,
/// and orphan subtrees under a phase root (`archives/` or `installed/`).
///
/// - Any path matching a known tracked root (an installed directory or tracked
///   archive file/directory) is preserved intact without descending into it.
/// - Any directory that is an ancestor of a known tracked path is preserved and
///   traversed so untracked siblings inside it can be pruned.
/// - Any other file, symlink, or directory subtree is an orphan and is removed
///   in a single pass, keeping `reconcile()` idempotent.
fn remove_orphan_entries(
    dir: &Path,
    preserved: &PreservedPaths,
    report: &mut GcReport,
    grace: Duration,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let key = fbuild_core::path::normalize_for_key(&path);

        if preserved.roots.contains(&key) {
            continue;
        }

        if meta.is_dir() {
            if preserved.ancestors.contains(&key) {
                remove_orphan_entries(&path, preserved, report, grace);
            } else if !in_flight(&path, grace) && std::fs::remove_dir_all(&path).is_ok() {
                report.orphan_files_removed += 1;
            }
        } else if !in_flight(&path, grace) && remove_orphan_leaf(&path, &meta).is_ok() {
            report.orphan_files_removed += 1;
        }
    }
}

/// Count and log the topmost directories under `dir` that no row covers.
/// Deletes nothing (see [`GcReport::unindexed_dirs`]).
fn report_unindexed(dir: &Path, preserved: &PreservedPaths, report: &mut GcReport) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let key = fbuild_core::path::normalize_for_key(&path);
        if preserved.roots.contains(&key) {
            continue;
        }
        if preserved.ancestors.contains(&key) {
            report_unindexed(&path, preserved, report);
        } else {
            tracing::info!("reconcile: no index entry for {}", path.display());
            report.unindexed_dirs += 1;
        }
    }
}

/// Remove an orphan non-directory entry (regular file or symlink) without
/// following symlinks.
fn remove_orphan_leaf(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    if meta.file_type().is_symlink() {
        // On Windows, directory symlinks require `remove_dir`; regular/file
        // symlinks use `remove_file`. Neither follows the target.
        std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
    } else {
        std::fs::remove_file(path)
    }
}

/// Remove a file or directory.
fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::index::CacheIndex;
    use super::super::paths::Kind;
    use super::*;

    fn make_budget(archive: u64, installed: u64, high: u64) -> CacheBudget {
        CacheBudget {
            archive_budget: archive,
            installed_budget: installed,
            high_watermark: high,
            low_watermark: (high as f64 * 0.80) as u64,
        }
    }

    #[test]
    fn test_gc_no_eviction_under_budget() {
        let idx = CacheIndex::open_in_memory().unwrap();
        idx.record_install(Kind::Packages, "https://a.com/a", "1.0", "p", 100)
            .unwrap();

        let budget = make_budget(1_000_000, 1_000_000, 2_000_000);
        let report = run_gc(&idx, &budget, &GcPolicy::EXPLICIT).unwrap();
        assert_eq!(report.installed_evicted, 0);
        assert_eq!(report.archives_evicted, 0);
    }

    #[test]
    fn test_gc_evicts_installed_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let idx = CacheIndex::open(tmp.path()).unwrap();

        // installed: 3000 bytes over budget of 2000
        idx.record_install(
            Kind::Packages,
            "https://a.com/a",
            "1.0",
            "installed/a",
            1000,
        )
        .unwrap();
        idx.record_install(
            Kind::Packages,
            "https://b.com/b",
            "1.0",
            "installed/b",
            1000,
        )
        .unwrap();
        idx.record_install(
            Kind::Packages,
            "https://c.com/c",
            "1.0",
            "installed/c",
            1000,
        )
        .unwrap();

        // archive: 500 bytes within budget
        idx.record_archive(
            Kind::Packages,
            "https://d.com/d",
            "1.0",
            "archives/d",
            500,
            "sha",
        )
        .unwrap();

        let budget = make_budget(10000, 2000, 5000);
        let report = run_gc(&idx, &budget, &GcPolicy::EXPLICIT).unwrap();

        // Should evict installed to get under budget, archives untouched
        assert!(report.installed_evicted > 0);
        assert_eq!(report.archives_evicted, 0);
    }

    #[test]
    fn test_gc_evicts_archives_when_over_budget() {
        let tmp = tempfile::TempDir::new().unwrap();
        let idx = CacheIndex::open(tmp.path()).unwrap();

        // archives: 3000 bytes over budget of 1000
        idx.record_archive(
            Kind::Packages,
            "https://a.com/a",
            "1.0",
            "archives/a",
            1000,
            "s1",
        )
        .unwrap();
        idx.record_archive(
            Kind::Packages,
            "https://b.com/b",
            "1.0",
            "archives/b",
            1000,
            "s2",
        )
        .unwrap();
        idx.record_archive(
            Kind::Packages,
            "https://c.com/c",
            "1.0",
            "archives/c",
            1000,
            "s3",
        )
        .unwrap();

        let budget = make_budget(1000, 10000, 20000);
        let report = run_gc(&idx, &budget, &GcPolicy::EXPLICIT).unwrap();

        assert!(report.archives_evicted > 0);
        assert!(report.archive_bytes_freed > 0);
    }

    #[test]
    fn test_gc_lease_blocks_eviction() {
        let tmp = tempfile::TempDir::new().unwrap();
        let idx = CacheIndex::open(tmp.path()).unwrap();

        // One installed entry, pinned
        let entry = idx
            .record_install(
                Kind::Packages,
                "https://a.com/a",
                "1.0",
                "installed/a",
                5000,
            )
            .unwrap();
        idx.pin(entry.id, std::process::id(), 1).unwrap();

        // Budget is tiny — would normally evict
        let budget = make_budget(100, 100, 200);
        let report = run_gc(&idx, &budget, &GcPolicy::EXPLICIT).unwrap();

        // But it's pinned, so no eviction
        assert_eq!(report.installed_evicted, 0);
    }

    #[test]
    fn test_gc_low_watermark_stops_eviction() {
        let tmp = tempfile::TempDir::new().unwrap();
        let idx = CacheIndex::open(tmp.path()).unwrap();

        // 10 entries, 100 bytes each = 1000 total
        for i in 0..10 {
            idx.record_install(
                Kind::Packages,
                &format!("https://x.com/{}", i),
                "1.0",
                &format!("installed/{}", i),
                100,
            )
            .unwrap();
        }

        // installed_budget = 500, high_watermark = 1200, low_watermark = 960
        // Combined = 1000, not > high_watermark (1200), but installed (1000) > installed_budget (500)
        // Should evict down to low_watermark min installed_budget = 500
        let budget = make_budget(10000, 500, 1200);
        let report = run_gc(&idx, &budget, &GcPolicy::EXPLICIT).unwrap();

        // Should have evicted some entries
        assert!(report.installed_evicted > 0);
        // But not all of them
        let remaining = idx.total_installed_bytes().unwrap() as u64;
        assert!(remaining <= 500, "remaining {} should be <= 500", remaining);
    }

    #[test]
    fn test_reconcile_removes_partial_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let idx = CacheIndex::open(tmp.path()).unwrap();

        // Create a .partial directory in installed/
        let partial = super::super::paths::installed_root(tmp.path())
            .join("packages")
            .join("test")
            .join("abc")
            .join("1.0.partial");
        std::fs::create_dir_all(&partial).unwrap();
        assert!(partial.exists());

        let report = reconcile_with_grace(&idx, Duration::ZERO).unwrap();
        assert!(report.orphan_files_removed > 0);
        assert!(!partial.exists());
    }

    #[test]
    fn test_reconcile_removes_recorded_install_without_complete_sentinel() {
        let tmp = tempfile::TempDir::new().unwrap();
        let idx = CacheIndex::open(tmp.path()).unwrap();
        let rel_path = "installed/packages/example/abc123/1.0";
        let installed = tmp.path().join(rel_path);
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("payload.txt"), b"incomplete").unwrap();

        let entry = idx
            .record_install(
                Kind::Packages,
                "https://example.com/pkg.tar.gz",
                "1.0",
                rel_path,
                10,
            )
            .unwrap();
        assert!(entry.installed_path.is_some());
        assert!(installed.exists());
        assert!(!super::super::paths::install_complete_sentinel(&installed).exists());

        let report = reconcile_with_grace(&idx, Duration::ZERO).unwrap();

        assert!(report.orphan_files_removed >= 1);
        assert!(!installed.exists());
        let entry = idx
            .lookup(Kind::Packages, "https://example.com/pkg.tar.gz", "1.0")
            .unwrap()
            .unwrap();
        assert!(entry.installed_path.is_none());
        assert!(entry.installed_bytes.is_none());
    }

    #[test]
    fn test_reconcile_preserves_valid_install_subdirs_and_tracked_archives() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = super::super::DiskCache::open_at(tmp.path()).unwrap();

        // Valid tracked install with nested subdirectories and .install_complete
        let install_rel = "installed/toolchains/avr-gcc/abc123/7.3.0";
        let install_root = tmp.path().join(install_rel);
        std::fs::create_dir_all(install_root.join("bin")).unwrap();
        std::fs::create_dir_all(install_root.join("include/avr")).unwrap();
        std::fs::write(install_root.join("bin/avr-gcc"), b"compiler").unwrap();
        std::fs::write(install_root.join("include/avr/io.h"), b"#pragma once\n").unwrap();
        std::fs::write(
            super::super::paths::install_complete_sentinel(&install_root),
            b"",
        )
        .unwrap();
        cache
            .record_install(
                Kind::Toolchains,
                "https://example.com/avr-gcc.tar.gz",
                "7.3.0",
                install_rel,
                1024,
            )
            .unwrap();

        // Valid tracked archive file inside a version leaf directory
        let archive_rel = "archives/packages/example/abc123/1.0/avr.tar.gz";
        let archive_file = tmp.path().join(archive_rel);
        std::fs::create_dir_all(archive_file.parent().unwrap()).unwrap();
        std::fs::write(&archive_file, b"archive-bytes").unwrap();
        cache
            .record_archive(
                Kind::Packages,
                "https://example.com/avr.tar.gz",
                "1.0",
                archive_rel,
                512,
                "deadbeef",
            )
            .unwrap();

        // Genuine unindexed orphan directory
        let orphan_dir = tmp.path().join("installed/packages/orphan/def/1.0");
        std::fs::create_dir_all(&orphan_dir).unwrap();
        std::fs::write(orphan_dir.join("stale.txt"), b"orphan").unwrap();

        let report = reconcile_with_grace(&cache.index_for_tests(), Duration::ZERO).unwrap();
        assert!(report.orphan_files_removed >= 1);
        assert_eq!(report.orphan_rows_cleaned, 0);
        assert!(
            !orphan_dir.exists(),
            "unindexed orphan dir should be removed"
        );
        assert!(
            install_root.join("bin/avr-gcc").is_file(),
            "bin/avr-gcc inside valid install must be preserved"
        );
        assert!(
            install_root.join("include/avr/io.h").is_file(),
            "include/avr/io.h inside valid install must be preserved"
        );
        assert!(
            super::super::paths::install_complete_sentinel(&install_root).is_file(),
            ".install_complete sentinel must be preserved"
        );
        assert!(
            archive_file.is_file(),
            "tracked archive file must be preserved"
        );

        // Second pass must be idempotent
        let second = cache.reconcile().unwrap();
        assert_eq!(
            second.orphan_files_removed, 0,
            "second reconcile pass should remove zero additional files"
        );
        assert_eq!(second.orphan_rows_cleaned, 0);
        assert!(install_root.join("bin/avr-gcc").is_file());
        assert!(install_root.join("include/avr/io.h").is_file());
        assert!(archive_file.is_file());
    }

    #[test]
    fn test_reconcile_removes_orphan_siblings_next_to_tracked_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = super::super::DiskCache::open_at(tmp.path()).unwrap();

        // Valid install that happens to contain an internal *.partial subdir
        let install_rel = "installed/toolchains/avr-gcc/abc123/7.3.0";
        let install_root = tmp.path().join(install_rel);
        std::fs::create_dir_all(install_root.join("share/templates.partial")).unwrap();
        std::fs::write(
            install_root.join("share/templates.partial/keep.txt"),
            b"internal",
        )
        .unwrap();
        std::fs::write(
            super::super::paths::install_complete_sentinel(&install_root),
            b"",
        )
        .unwrap();
        cache
            .record_install(
                Kind::Toolchains,
                "https://example.com/avr-gcc.tar.gz",
                "7.3.0",
                install_rel,
                256,
            )
            .unwrap();

        // Sibling orphan install with nested subdirs + sibling .partial staging dir
        let orphan_sibling = tmp.path().join("installed/toolchains/avr-gcc/abc123/7.2.0");
        std::fs::create_dir_all(orphan_sibling.join("bin")).unwrap();
        std::fs::write(orphan_sibling.join("bin/old-gcc"), b"old").unwrap();
        let partial_sibling = tmp
            .path()
            .join("installed/toolchains/avr-gcc/abc123/7.4.0.partial");
        std::fs::create_dir_all(&partial_sibling).unwrap();
        std::fs::write(partial_sibling.join("tmp.bin"), b"partial").unwrap();

        // Tracked archive recorded with absolute path (matching lnk resolver) + orphan siblings
        let archive_dir = tmp.path().join("archives/lnk-blobs/blob/abc123/sha1");
        std::fs::create_dir_all(&archive_dir).unwrap();
        let tracked_blob = archive_dir.join("blob.bin");
        std::fs::write(&tracked_blob, b"blob").unwrap();
        cache
            .record_archive(
                Kind::LnkBlobs,
                "https://example.com/blob.bin",
                "sha1",
                &tracked_blob.to_string_lossy(),
                4,
                "sha1",
            )
            .unwrap();
        let orphan_file = archive_dir.join("untracked.tmp");
        std::fs::write(&orphan_file, b"junk").unwrap();
        let orphan_subdir = archive_dir.join("stray_dir");
        std::fs::create_dir_all(&orphan_subdir).unwrap();
        std::fs::write(orphan_subdir.join("x"), b"x").unwrap();

        let report = reconcile_with_grace(&cache.index_for_tests(), Duration::ZERO).unwrap();
        assert_eq!(report.orphan_rows_cleaned, 0);
        assert!(report.orphan_files_removed >= 4);

        // Valid entries survive completely
        assert!(
            install_root
                .join("share/templates.partial/keep.txt")
                .is_file()
        );
        assert!(tracked_blob.is_file());

        // All orphan siblings removed on first pass
        assert!(!orphan_sibling.exists());
        assert!(!partial_sibling.exists());
        assert!(!orphan_file.exists());
        assert!(!orphan_subdir.exists());

        // Idempotent on second pass
        let second = reconcile_with_grace(&cache.index_for_tests(), Duration::ZERO).unwrap();
        assert_eq!(second.orphan_files_removed, 0);
        assert_eq!(second.orphan_rows_cleaned, 0);
    }
}
