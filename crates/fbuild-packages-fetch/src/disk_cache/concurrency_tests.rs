//! Concurrency tests for one disk cache shared by independent slots
//! (FastLED/fbuild#2410 AC1).
//!
//! Dell `forge-pool` runners mount a shared `/opt/forge-cache`, so several
//! board jobs point `FBUILD_CACHE_DIR` at ONE index. These tests pin the two
//! hazards that sharing exposes: concurrent SQLite writers (`SQLITE_BUSY`) and
//! `reconcile()` deleting a sibling slot's in-flight install.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use fbuild_core::path::NormalizedPath;

use super::DiskCache;
use super::paths::Kind;

/// A throwaway cache root under fbuild's own scratch tree (GATE-012 forbids an
/// unrooted temp directory).
fn fixture_root() -> tempfile::TempDir {
    tempfile::tempdir_in(fbuild_paths::temp_subdir("disk-cache-concurrency-tests"))
        .expect("cache-root tmp dir")
}

/// Relative install path an extractor would own while it is still unpacking.
const IN_FLIGHT_INSTALL: &str = "installed/packages/arm-gcc-14.2.tar.zst";

/// Record a slot's failure (if any) without threading an error type through the
/// whole workload.
fn note<T>(errors: &AtomicU64, outcome: Result<T, String>, slot: usize, what: &str) {
    if let Err(why) = outcome {
        tracing::warn!("slot {slot} {what} failed: {why}");
        errors.fetch_add(1, Ordering::Relaxed);
    }
}

/// One slot's round: record an archive + a install for its own url, then read
/// the entry back.
fn slot_round(cache: &DiskCache, slot: usize, round: usize, errors: &AtomicU64) {
    let url = format!("https://example.com/slot{slot}/pkg-{round}.tar.gz");
    note(
        errors,
        cache
            .record_archive(
                Kind::Packages,
                &url,
                "1.0",
                format!("archives/packages/slot{slot}-{round}.tar.zst").as_str(),
                1024,
                "sha",
            )
            .map(|_| ())
            .map_err(|err| err.to_string()),
        slot,
        "record_archive",
    );
    note(
        errors,
        cache
            .record_install(
                Kind::Packages,
                &url,
                "1.0",
                format!("installed/packages/slot{slot}-{round}").as_str(),
                1024,
            )
            .map(|_| ())
            .map_err(|err| err.to_string()),
        slot,
        "record_install",
    );
    note(
        errors,
        cache
            .lookup(Kind::Packages, &url, "1.0")
            .map_err(|err| err.to_string())
            .and_then(|entry| match entry {
                Some(_) => Ok(()),
                None => Err("own entry vanished".to_string()),
            }),
        slot,
        "lookup",
    );
}

/// One slot's workload: open the SHARED index, then write its own entries the way a
/// real board job does.
fn slot_workload(root: &Arc<NormalizedPath>, slot: usize, errors: &AtomicU64) {
    match DiskCache::open_at(root.as_path()) {
        Ok(cache) => (0..40).for_each(|round| slot_round(&cache, slot, round, errors)),
        Err(err) => {
            tracing::warn!("slot {slot} failed to open the shared cache: {err}");
            errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Four slots writing one shared index concurrently must all succeed: a cache
/// shared across Dell slots cannot depend on a zero SQLite busy timeout.
#[test]
fn four_slots_record_into_one_shared_index_without_busy_errors() {
    let tmp = fixture_root();
    let root = tmp.path().to_path_buf();
    // Prime the layout so every slot races on writes, not on first-boot setup.
    DiskCache::open_at(&root).expect("prime shared cache");

    let shared_root = Arc::new(NormalizedPath::new(&root));
    let errors = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = (0..4)
        .map(|slot| {
            let errors = Arc::clone(&errors);
            let root = Arc::clone(&shared_root);
            thread::spawn(move || slot_workload(&root, slot, &errors))
        })
        .collect();
    for handle in handles {
        handle.join().expect("slot thread");
    }

    assert_eq!(
        errors.load(Ordering::Relaxed),
        0,
        "concurrent slots must not fail on a shared disk-cache index"
    );
    let cache = DiskCache::open_at(&root).expect("reopen shared cache");
    let stats = cache.stats().expect("stats");
    assert_eq!(
        stats.entry_count, 160,
        "every slot's 40 entries must persist"
    );
}

/// `reconcile()` runs on every daemon start and every 5 minutes. It must never
/// delete an install a sibling slot is still extracting: phase 1 removes any
/// installed dir without the completion sentinel, sentinel-less precisely
/// because the peer has not written it yet.
#[tokio::test]
async fn reconcile_skips_an_install_a_sibling_slot_still_holds() {
    let tmp = fixture_root();
    let root = tmp.path().to_path_buf();
    let cache = DiskCache::open_at(&root).expect("shared cache");
    let install_dir = root.join(IN_FLIGHT_INSTALL);
    std::fs::create_dir_all(&install_dir).expect("in-flight install dir");
    std::fs::write(install_dir.join("partial.bin"), b"half-extracted").expect("partial payload");

    let lock = crate::install_lock::acquire_for_install(&install_dir, "arm-gcc", "14.2")
        .await
        .expect("sibling install lock");

    let report = cache.reconcile().expect("reconcile");

    assert!(
        install_dir.exists(),
        "reconcile deleted an install a live sibling slot still held"
    );
    assert_eq!(
        report.orphan_files_removed, 0,
        "reconcile must remove nothing while a sibling holds the install"
    );
    drop(lock);
}

/// The same hazard for an entry with no lock at all (a peer that died before
/// writing one, or a writer that never takes the install lock): a freshly
/// created staging dir must survive the grace window.
#[test]
fn reconcile_skips_a_freshly_staged_directory_without_an_install_lock() {
    let tmp = fixture_root();
    let root = tmp.path().to_path_buf();
    let cache = DiskCache::open_at(&root).expect("shared cache");
    let staging = root.join("installed/packages/.partial-arm-gcc");
    std::fs::create_dir_all(&staging).expect("staging dir");
    std::fs::write(staging.join("partial.bin"), b"half-extracted").expect("partial payload");

    let report = cache.reconcile().expect("reconcile");
    assert!(
        staging.exists(),
        "reconcile deleted a just-created staging dir"
    );
    assert_eq!(report.orphan_files_removed, 0);
}

/// The window must only DEFER a collection, never disable it: with the window
/// not in force the very same walk still removes the abandoned directory.
#[test]
fn reconcile_still_collects_an_aged_orphan_without_an_install_lock() {
    let tmp = fixture_root();
    let root = tmp.path().to_path_buf();
    let cache = DiskCache::open_at(&root).expect("shared cache");
    let orphan = root.join("installed/packages/.partial-crashed-slot");
    std::fs::create_dir_all(&orphan).expect("orphan dir");
    std::fs::write(orphan.join("partial.bin"), b"abandoned").expect("partial payload");

    let report = cache
        .reconcile_with_zero_grace_for_tests()
        .expect("reconcile");

    assert!(!orphan.exists(), "an aged orphan must still be collected");
    assert_eq!(report.orphan_files_removed, 1);
}
