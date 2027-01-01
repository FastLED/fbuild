//! GC totals must follow what is on disk, not what was there at install time.

use super::{DiskCache, Kind};

#[test]
fn gc_counts_files_added_under_a_registered_install() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = DiskCache::open_at(tmp.path()).unwrap();
    let rel = "platforms/framework/abc/4.0.0";
    let tools = tmp.path().join(rel).join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(tmp.path().join(rel).join("core.h"), [0u8; 100]).unwrap();
    cache
        .record_install(Kind::Platforms, "https://example.com/fw", "4.0.0", rel, 100)
        .unwrap();

    std::fs::write(tools.join("libs.a"), [0u8; 5000]).unwrap();
    cache.run_gc().unwrap();

    assert_eq!(cache.stats().unwrap().installed_bytes, 5100);
}

#[test]
fn reconcile_finds_unindexed_trees_and_keeps_them() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = DiskCache::open_at(tmp.path()).unwrap();
    let indexed = "toolchains/gcc/abc/1.0";
    for rel in [indexed, "toolchains/gcc/abc/0.9", "platforms/core/def/2.0"] {
        let dir = tmp.path().join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".install_complete"), b"").unwrap();
    }
    cache
        .record_install(
            Kind::Toolchains,
            "https://example.com/gcc",
            "1.0",
            indexed,
            1,
        )
        .unwrap();

    let report = cache.reconcile().unwrap().to_string();

    assert!(report.contains("2 unindexed"), "{report}");
    assert!(tmp.path().join("toolchains/gcc/abc/0.9").is_dir());
    assert!(tmp.path().join("platforms/core/def/2.0").is_dir());
}
