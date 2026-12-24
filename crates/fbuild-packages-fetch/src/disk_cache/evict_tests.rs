//! FastLED/fbuild#2556: eviction must not remove or gut a toolchain in use.

use std::cell::Cell;
use std::time::Duration;

use fbuild_core::path::NormalizedPath;

use super::super::budget::CacheBudget;
use super::super::gc::{BACKGROUND_GC_IDLE_FLOOR, GcPolicy, reconcile_with_grace, run_gc};
use super::super::index::CacheIndex;
use super::super::paths::{self, Kind};
use super::*;

/// A budget every install exceeds.
const OVER_BUDGET: CacheBudget = CacheBudget {
    archive_budget: 0,
    installed_budget: 0,
    high_watermark: 0,
    low_watermark: 0,
};

/// Record a complete install of `name` holding one tool, and return its path.
fn install(index: &CacheIndex, name: &str) -> NormalizedPath {
    let rel = format!("installed/toolchains/{name}");
    let dir = index.cache_root().join(&rel);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("bin/as"), b"as").unwrap();
    std::fs::write(paths::install_complete_sentinel(&dir), b"").unwrap();
    index
        .record_install(Kind::Toolchains, name, "1.0", &rel, 100)
        .unwrap();
    dir.into()
}

#[test]
fn an_evicted_tree_is_gone_and_leaves_no_residue() {
    let tmp = tempfile::TempDir::new().unwrap();
    let index = CacheIndex::open(tmp.path()).unwrap();
    let dir = install(&index, "a");

    remove_installed_tree(tmp.path(), &dir).unwrap();

    assert!(!dir.exists());
    let residue = std::fs::read_dir(paths::evicting_root(tmp.path())).unwrap();
    assert_eq!(residue.count(), 0);
}

#[test]
fn a_missing_tree_is_reported_as_not_found() {
    let tmp = tempfile::TempDir::new().unwrap();
    let error = remove_installed_tree(tmp.path(), &tmp.path().join("gone")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

/// A daemon killed between the rename and the delete leaves the renamed tree.
#[test]
fn reconcile_collects_an_interrupted_eviction() {
    let tmp = tempfile::TempDir::new().unwrap();
    let index = CacheIndex::open(tmp.path()).unwrap();
    let kept = install(&index, "kept");
    let left = paths::evicting_root(tmp.path()).join("1-2-3");
    std::fs::create_dir_all(left.join("bin")).unwrap();

    reconcile_with_grace(&index, Duration::ZERO).unwrap();

    assert!(!left.exists());
    assert!(kept.join("bin/as").exists());
}

#[test]
fn the_background_floor_keeps_a_recently_used_install_even_over_budget() {
    let tmp = tempfile::TempDir::new().unwrap();
    let index = CacheIndex::open(tmp.path()).unwrap();
    let dir = install(&index, "in-use");
    let background = GcPolicy {
        idle_floor: BACKGROUND_GC_IDLE_FLOOR,
        keep_going: &|| true,
    };

    let report = run_gc(&index, &OVER_BUDGET, &background).unwrap();
    assert_eq!(report.installed_evicted, 0);
    assert!(dir.join("bin/as").exists());

    let report = run_gc(&index, &OVER_BUDGET, &GcPolicy::EXPLICIT).unwrap();
    assert_eq!(
        report.installed_evicted, 1,
        "an explicit request still evicts"
    );
    assert!(!dir.exists());
}

/// The pass was already walking its list when an operation began.
#[test]
fn a_pass_stops_before_the_next_eviction_when_an_operation_starts() {
    let tmp = tempfile::TempDir::new().unwrap();
    let index = CacheIndex::open(tmp.path()).unwrap();
    let dirs = [install(&index, "a"), install(&index, "b")];
    let asked = Cell::new(0);
    let policy = GcPolicy {
        idle_floor: Duration::ZERO,
        keep_going: &|| {
            asked.set(asked.get() + 1);
            asked.get() == 1
        },
    };

    let report = run_gc(&index, &OVER_BUDGET, &policy).unwrap();

    assert_eq!(report.installed_evicted, 1);
    assert_eq!(dirs.iter().filter(|dir| dir.exists()).count(), 1);
}

/// A build leased the entry after the pass listed it.
#[test]
fn an_entry_leased_after_listing_is_kept() {
    let tmp = tempfile::TempDir::new().unwrap();
    let index = CacheIndex::open(tmp.path()).unwrap();
    let dir = install(&index, "leased");
    let entry = index
        .lookup(Kind::Toolchains, "leased", "1.0")
        .unwrap()
        .unwrap();
    let policy = GcPolicy {
        idle_floor: Duration::ZERO,
        keep_going: &|| {
            index.pin(entry.id, std::process::id(), 1).unwrap();
            true
        },
    };

    let report = run_gc(&index, &OVER_BUDGET, &policy).unwrap();

    assert_eq!(report.installed_evicted, 0);
    assert!(dir.join("bin/as").exists());
}
