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
