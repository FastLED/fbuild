//! Temp roots only: nothing here may reach the real fbuild root. Age comes from
//! a `now` in the future; a "live" file is one stamped at that `now`.

use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::*;

fn later() -> SystemTime {
    SystemTime::now() + Duration::from_secs(20 * 24 * 60 * 60)
}

fn seed(path: &Path) {
    fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    fs::write(path, b"x").expect("file");
}

fn used_at(path: &Path, when: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(when))
        .expect("set mtime");
}

/// A wheel target whose checkout still exists.
fn owned_target(store: &Path, name: &str) -> NormalizedPath {
    let target = NormalizedPath::new(store.join(name));
    seed(&target.join("release/.cargo-lock"));
    fs::write(
        target.join(crate::wheel_targets::source_stamp_name()),
        store.to_string_lossy().as_bytes(),
    )
    .expect("stamp");
    target
}

#[test]
fn idle_wheel_targets_go_even_with_a_live_checkout() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let now = later();
    let idle = owned_target(tmp.path(), "idle");
    let fresh = owned_target(tmp.path(), "fresh");
    used_at(&fresh.join("release/.cargo-lock"), now);

    assert_eq!(sweep_wheel_targets(tmp.path(), now, &|| true), 1);
    assert!(!idle.exists());
    assert!(fresh.exists());
}

#[test]
fn a_wheel_target_cargo_has_locked_is_kept() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let building = owned_target(tmp.path(), "building");
    let lock = File::options()
        .write(true)
        .open(building.join("release/.cargo-lock"))
        .expect("open lock");
    lock.try_lock().expect("hold it as cargo does");

    assert_eq!(sweep_wheel_targets(tmp.path(), later(), &|| true), 0);
    assert!(building.exists());
}

#[test]
fn temp_entries_age_out_and_named_subdirs_stay() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let now = later();
    let stale = tmp.path().join("daemon-tests/stale/file");
    let live = tmp.path().join("daemon-tests/live/file");
    let loose = tmp.path().join("loose.txt");
    let empty = tmp.path().join("fbuild_test_empty");
    seed(&stale);
    seed(&live);
    seed(&loose);
    fs::create_dir_all(&empty).expect("empty dir");
    used_at(&live, now);

    sweep_temp(tmp.path(), now, &|| true);

    assert!(!stale.parent().expect("parent").exists());
    assert!(!loose.exists());
    assert!(!empty.exists());
    assert!(live.exists());
    assert!(tmp.path().join("daemon-tests").is_dir());
}

#[test]
fn an_interrupted_sweep_removes_nothing_more() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let idle = owned_target(tmp.path(), "idle");

    assert_eq!(sweep_wheel_targets(tmp.path(), later(), &|| false), 0);
    assert!(idle.exists());
}

/// Bytes a target tree holds, measured exactly as the sweep measures it, so a
/// test can aim the cap without seeding gigabytes.
fn held_bytes(target: &Path) -> u64 {
    scan_tree(target, SCAN_BUDGET)
        .expect("scan the target")
        .bytes
}

/// Three alive targets -- all younger than the idle gate -- far over the cap:
/// the oldest go, the newest stays (FastLED/fbuild#2780, "cap `wheel-build` by
/// total size").
#[test]
fn the_oldest_live_wheel_targets_go_when_the_store_is_over_the_cap() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let now = later();
    let oldest = owned_target(tmp.path(), "oldest");
    let middle = owned_target(tmp.path(), "middle");
    let newest = owned_target(tmp.path(), "newest");
    // Alive: every one is newer than `now - DEFAULT_IDLE_DAYS`, oldest first.
    used_at(&oldest.join("release/.cargo-lock"), now - DAY * 10);
    used_at(&middle.join("release/.cargo-lock"), now - DAY * 5);
    used_at(&newest.join("release/.cargo-lock"), now - DAY);
    let cap = held_bytes(newest.as_path());

    assert_eq!(
        sweep_wheel_targets_with_cap(tmp.path(), cap, now, &|| true),
        2
    );
    assert!(
        !oldest.exists(),
        "the least recently written tree goes first"
    );
    assert!(!middle.exists());
    assert!(newest.exists(), "the newest tree is what the cap keeps");
}

/// The cap never reaches a tree cargo holds a lock on: an in-progress wheel
/// build outranks the ceiling, so the next-oldest tree goes instead.
#[test]
fn a_wheel_build_over_the_cap_keeps_its_tree() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let now = later();
    let building = owned_target(tmp.path(), "building");
    let newer = owned_target(tmp.path(), "newer");
    used_at(&building.join("release/.cargo-lock"), now - DAY * 10);
    used_at(&newer.join("release/.cargo-lock"), now - DAY);
    let lock = File::options()
        .write(true)
        .open(building.join("release/.cargo-lock"))
        .expect("open lock");
    lock.try_lock().expect("hold it as cargo does");
    let cap = held_bytes(newer.as_path());

    assert_eq!(
        sweep_wheel_targets_with_cap(tmp.path(), cap, now, &|| true),
        1
    );
    assert!(building.exists(), "a locked tree is never evicted");
    assert!(!newer.exists());
}

/// A store inside the cap loses nothing to it: the ceiling only ever evicts.
#[test]
fn a_store_inside_the_cap_keeps_every_target() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let now = later();
    let first = owned_target(tmp.path(), "first");
    let second = owned_target(tmp.path(), "second");
    used_at(&first.join("release/.cargo-lock"), now - DAY * 10);
    used_at(&second.join("release/.cargo-lock"), now - DAY);

    assert_eq!(
        sweep_wheel_targets_with_cap(tmp.path(), u64::MAX, now, &|| true),
        0
    );
    assert!(first.exists());
    assert!(second.exists());
}

/// Date a directory itself. The write-mode [`used_at`] cannot open one, and a
/// plain opener cannot on Windows, so this asks the platform facade for a
/// handle.
fn dir_used_at(path: &Path, when: SystemTime) {
    fbuild_core::platform::fs::open_for_time_update(path)
        .and_then(|dir| dir.set_modified(when))
        .expect("set dir mtime");
}

/// A derived-cache entry in the shape its owner writes: one file under a
/// digest directory, except `tu-durations`, which keeps one file per record.
fn derived_entry(store: &Path, name: &str, at: SystemTime) -> NormalizedPath {
    let entry = NormalizedPath::new(store.join(name));
    if store.file_name().is_some_and(|leaf| leaf == "tu-durations") {
        seed(entry.as_path());
        used_at(entry.as_path(), at);
        return entry;
    }
    let artifact = entry.join("artifact.o");
    seed(&artifact);
    used_at(&artifact, at);
    // The scan reads a directory's own mtime too, and seeding created it now.
    dir_used_at(entry.as_path(), at);
    entry
}

#[test]
fn derived_cache_entries_age_out_and_live_ones_stay() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let now = later();
    for name in DERIVED_STORES {
        let store = tmp.path().join(name);
        let stale = derived_entry(&store, "stale", SystemTime::UNIX_EPOCH);
        let live = derived_entry(&store, "live", now);

        assert_eq!(
            sweep_derived(tmp.path(), now, &|| true),
            1,
            "{name}: exactly the idle entry goes"
        );
        assert!(!stale.exists(), "{name}: an idle entry is removed");
        assert!(live.exists(), "{name}: a live entry stays");
    }
}

#[test]
fn a_derived_store_that_does_not_exist_is_not_an_error() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    assert_eq!(sweep_derived(tmp.path(), later(), &|| true), 0);
}
