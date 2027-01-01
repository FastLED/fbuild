//! Bring recorded install sizes back in line with the disk.
//!
//! A size is taken when a package is installed, but later steps merge files
//! into the tree (the ESP32 SDK libs land under the framework's `tools/`), so
//! the budget undercounted by gigabytes and never saw itself exceeded.
//!
//! Every installed entry is measured, not just the largest on record: the
//! entries that grew are exactly the ones recorded as small.

use std::time::Duration;

use super::index::{CacheEntry, CacheIndex};

/// How often the background sweep walks the installed trees again.
pub(super) const REMEASURE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// `cache_meta` key holding the unix time of the last complete walk.
const LAST_MEASURED_KEY: &str = "last_measured";

/// Store the on-disk size of one entry. A missing tree keeps its record;
/// `reconcile()` owns that case.
pub(super) fn remeasure_entry(index: &CacheIndex, entry: &CacheEntry) -> rusqlite::Result<()> {
    let Some(rel) = entry.installed_path.as_deref() else {
        return Ok(());
    };
    let path = index.cache_root().join(rel);
    if !path.is_dir() {
        return Ok(());
    }
    let bytes = i64::try_from(crate::dir_size(&path)).unwrap_or(i64::MAX);
    if entry.installed_bytes != Some(bytes) {
        index.set_installed_bytes(entry.id, rel, bytes)?;
    }
    Ok(())
}

/// Measure every installed entry, stopping early once `keep_going` is false.
pub(super) fn remeasure_all(
    index: &CacheIndex,
    keep_going: &dyn Fn() -> bool,
) -> rusqlite::Result<()> {
    for entry in index.all_entries()? {
        if !keep_going() {
            return Ok(());
        }
        remeasure_entry(index, &entry)?;
    }
    index.set_meta(LAST_MEASURED_KEY, &CacheIndex::now_epoch().to_string())
}

/// [`remeasure_all`] when the last complete walk is older than
/// [`REMEASURE_INTERVAL`].
pub(super) fn remeasure_if_due(
    index: &CacheIndex,
    keep_going: &dyn Fn() -> bool,
) -> rusqlite::Result<()> {
    let last = index
        .meta(LAST_MEASURED_KEY)?
        .and_then(|raw| raw.parse::<i64>().ok());
    let recent = last.is_some_and(|at| {
        let age = CacheIndex::now_epoch() - at;
        (0..REMEASURE_INTERVAL.as_secs() as i64).contains(&age)
    });
    if recent {
        return Ok(());
    }
    remeasure_all(index, keep_going)
}
