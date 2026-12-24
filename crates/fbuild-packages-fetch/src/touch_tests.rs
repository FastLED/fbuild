use fbuild_core::path::NormalizedPath;

use super::*;
use crate::{CacheSubdir, DiskCache};

/// FastLED/fbuild#2556: the row of a chip slice is `<version>+<chip>`. The
/// touch looked up the plain version, found nothing, and left the toolchain a
/// running build depends on as the oldest entry in the LRU.
#[test]
fn a_warm_chip_slice_refreshes_its_own_index_row() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cache_root = tmp.path().join("cache");
    let key = "chip-slice-touch";
    let base = PackageBase::with_cache_root(
        "tool",
        "1.0",
        key,
        key,
        None,
        CacheSubdir::Toolchains,
        tmp.path(),
        &cache_root,
    )
    .with_slice_variant("esp32s3");
    let install = base.chip_install_path().unwrap();
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(disk_cache::paths::install_complete_sentinel(&install), b"").unwrap();
    let dc = DiskCache::open_at(&cache_root).unwrap();
    let rel = NormalizedPath::from(install.as_path())
        .relative_to(&NormalizedPath::from(dc.cache_root()))
        .unwrap();
    dc.record_install(
        disk_cache::Kind::Toolchains,
        key,
        "1.0+esp32s3",
        &rel.to_string_lossy(),
        1,
    )
    .unwrap();

    assert!(base.is_cached());

    let entry = dc
        .lookup(disk_cache::Kind::Toolchains, key, "1.0+esp32s3")
        .unwrap()
        .unwrap();
    assert_eq!(entry.use_count, 1, "a warm slice hit must count as a use");
}

#[test]
fn a_claim_expires_so_a_long_lived_daemon_keeps_touching() {
    let start = Instant::now();
    let key = || "expiring-claim".to_string();
    assert!(claim_touch(key(), start));
    assert!(!claim_touch(key(), start + TOUCH_INTERVAL / 2));
    assert!(claim_touch(key(), start + TOUCH_INTERVAL));
}
