//! Age out the stores under the fbuild root that no cache index covers
//! (FastLED/fbuild#2780): wheel-build targets, the temp directory, and the
//! derived caches under the cache root (`core`, `framework-libs`,
//! `include-farms`, `tu-durations`) that each owner writes and no pass evicts.
//!
//! Doubt keeps. A tree that cannot be dated in full (unreadable, a symlink,
//! over the scan budget) stays, and so does a target cargo holds a lock on.

use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime};

use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::host;

use crate::wheel_targets::{self, DEFAULT_IDLE_DAYS, scan_tree};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Temp entries are work files of one operation; a week covers any of them.
const TEMP_IDLE_DAYS: u32 = 7;
/// Derived caches under the cache root that carry no index row: the cross-run
/// framework-core artifact cache, framework-library bundles, include farms and
/// per-TU compile durations. Each is named by the module that writes it, and
/// losing one costs a rebuild, so a month of idleness is enough evidence that
/// nothing will ask for it again -- long enough to cover a project built once a
/// release cycle.
const DERIVED_STORES: [&str; 4] = ["core", "framework-libs", "include-farms", "tu-durations"];
/// Idle gate for one derived cache entry, in days.
const DERIVED_IDLE_DAYS: u32 = 30;
/// Well above a release target, so a real one is dated rather than kept.
const SCAN_BUDGET: usize = 500_000;
/// What cargo flocks in a profile directory for the length of a build.
const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
/// Suffix of a target moved aside for removal.
const REAPING: &str = ".reaping";

/// Sweep both stores under their default roots, returning the entries removed.
pub fn sweep(now: SystemTime, keep_going: &dyn Fn() -> bool) -> usize {
    let wheels = wheel_targets::store_root().map_or(0, |store| {
        sweep_wheel_targets(store.as_path(), now, keep_going)
    });
    let temp = crate::try_get_fbuild_root()
        .map_or(0, |root| sweep_temp(&root.join("tmp"), now, keep_going));
    let derived =
        derived_cache_root().map_or(0, |root| sweep_derived(root.as_path(), now, keep_going));
    wheels + temp + derived
}

/// The cache root the derived stores live in, when one is resolved.
///
/// Mirrors [`crate::get_cache_root`] without its panic: a store this pass
/// cannot locate is left alone, exactly like a tree it cannot date.
fn derived_cache_root() -> Option<NormalizedPath> {
    if let Some(resolution) = crate::long_paths::current_resolution() {
        return Some(resolution.cache_root.clone());
    }
    if let Ok(dir) = std::env::var(crate::running_process::FBUILD_CACHE_DIR_ENV) {
        return Some(NormalizedPath::new(dir));
    }
    crate::try_get_fbuild_root().map(|root| NormalizedPath::new(root.join("cache")))
}

/// Remove entries of [`DERIVED_STORES`] that nothing has written to for
/// [`DERIVED_IDLE_DAYS`].
///
/// A store that does not exist is not an error, and an entry that cannot be
/// dated in full (over the scan budget) is kept: this pass assumes idleness,
/// so doubt keeps.
pub fn sweep_derived(store: &Path, now: SystemTime, keep_going: &dyn Fn() -> bool) -> usize {
    let Some(cutoff) = now.checked_sub(DAY * DERIVED_IDLE_DAYS) else {
        return 0;
    };
    let mut removed = 0;
    for name in DERIVED_STORES {
        let owned = store.join(name);
        for (path, kind) in children(&owned) {
            if !keep_going() {
                return removed;
            }
            if remove_idle_entry(path.as_path(), kind, cutoff) {
                tracing::info!("janitor: removed {}", path.display());
                removed += 1;
            }
        }
    }
    removed
}

/// Remove wheel-build targets whose checkout is gone, or that nothing has
/// written to for [`DEFAULT_IDLE_DAYS`] whether or not it still exists.
pub fn sweep_wheel_targets(store: &Path, now: SystemTime, keep_going: &dyn Fn() -> bool) -> usize {
    let cutoff = now.checked_sub(DAY.mul_f64(DEFAULT_IDLE_DAYS));
    let mut removed = 0;
    for (path, kind) in children(store) {
        if !keep_going() {
            break;
        }
        if !kind.is_dir() {
            continue;
        }
        let Some(scan) = scan_tree(path.as_path(), SCAN_BUDGET) else {
            continue;
        };
        let owner_gone = wheel_targets::recorded_owner(path.as_path())
            .is_some_and(|owner| !Path::new(&owner).exists());
        let idle = cutoff.is_some_and(|cutoff| scan.newest < cutoff);
        if (owner_gone || idle) && remove_unlocked_target(path.as_path()) {
            tracing::info!("janitor: removed {}", path.display());
            removed += 1;
        }
    }
    removed
}

/// Remove temp entries idle for [`TEMP_IDLE_DAYS`]. A top-level directory is a
/// named subdirectory its users expect to find, so its children are aged one by
/// one and the directory itself goes only once empty.
pub fn sweep_temp(root: &Path, now: SystemTime, keep_going: &dyn Fn() -> bool) -> usize {
    let Some(cutoff) = now.checked_sub(DAY * TEMP_IDLE_DAYS) else {
        return 0;
    };
    let mut removed = 0;
    for (path, kind) in children(root) {
        if !keep_going() {
            break;
        }
        if !kind.is_dir() {
            removed += usize::from(remove_idle_entry(path.as_path(), kind, cutoff));
            continue;
        }
        let was_idle = modified(path.as_path()).is_some_and(|at| at < cutoff);
        let entries = children(path.as_path());
        if entries.is_empty() {
            // `remove_dir` refuses a directory someone has just written into.
            removed += usize::from(was_idle && fs::remove_dir(path.as_path()).is_ok());
            continue;
        }
        for (entry, kind) in entries {
            if !keep_going() {
                break;
            }
            removed += usize::from(remove_idle_entry(entry.as_path(), kind, cutoff));
        }
    }
    removed
}

fn children(dir: &Path) -> Vec<(NormalizedPath, fs::FileType)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| Some((NormalizedPath::new(entry.path()), entry.file_type().ok()?)))
        .collect()
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path).ok()?.modified().ok()
}

fn remove_idle_entry(path: &Path, kind: fs::FileType, cutoff: SystemTime) -> bool {
    if kind.is_dir() {
        return scan_tree(path, SCAN_BUDGET).is_some_and(|scan| scan.newest < cutoff)
            && fs::remove_dir_all(path).is_ok();
    }
    kind.is_file() && modified(path).is_some_and(|at| at < cutoff) && fs::remove_file(path).is_ok()
}

/// Take cargo's own build locks in every profile directory of `target`.
/// `None` when one is held, or cannot be probed.
fn lock_cargo_target(target: &Path) -> Option<Vec<File>> {
    // `<target>/<profile>` and `<target>/<triple>/<profile>`.
    let mut dirs: Vec<NormalizedPath> = Vec::new();
    for (path, kind) in children(target) {
        if kind.is_dir() {
            dirs.extend(
                children(path.as_path())
                    .into_iter()
                    .filter(|(_, kind)| kind.is_dir())
                    .map(|(path, _)| path),
            );
            dirs.push(path);
        }
    }
    let mut held = Vec::new();
    for dir in dirs {
        for name in CARGO_LOCKS {
            match File::options().read(true).write(true).open(dir.join(name)) {
                Ok(file) => {
                    file.try_lock().ok()?;
                    held.push(file);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
    }
    Some(held)
}

/// Remove `target` unless a build is using it. It is renamed aside first, so a
/// cargo starting meanwhile gets a fresh directory instead of a vanishing one.
fn remove_unlocked_target(target: &Path) -> bool {
    let Some(locks) = lock_cargo_target(target) else {
        return false;
    };
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    if name.ends_with(REAPING) {
        return fs::remove_dir_all(target).is_ok();
    }
    let aside = target.with_file_name(format!("{name}{REAPING}"));
    // Windows cannot rename a directory holding open files.
    let locks = (!host::is_windows()).then_some(locks);
    let renamed = fbuild_core::platform::fs::rename_path(target, &aside).is_ok();
    drop(locks);
    renamed && fs::remove_dir_all(&aside).is_ok()
}

#[cfg(test)]
#[path = "janitor_tests.rs"]
mod tests;
