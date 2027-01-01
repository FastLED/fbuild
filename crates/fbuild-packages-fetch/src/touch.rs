//! Rate-limited DiskCache LRU touches.
//!
//! `PackageBase::is_cached` refreshes the DiskCache LRU when an install hits
//! the cache, so background GC cannot treat a package that is in active use
//! as the oldest unused entry and delete it mid-build (FastLED/fbuild#1341).
//! Resolving one package from dozens of transitive dependencies would rewrite
//! the same index row just as many times, so each row is written at most once
//! per [`TOUCH_INTERVAL`].
//!
//! The claim must expire. A daemon that stays up all day used to touch a
//! toolchain on its first build only, so the LRU forgot every later build and
//! the sweep saw the busiest toolchain as an old one (FastLED/fbuild#2556).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::{PackageBase, disk_cache};

/// How long one touch covers repeated hits on the same row. Far below
/// `disk_cache::BACKGROUND_GC_IDLE_FLOOR`, which is what makes an entry a
/// build resolved ineligible for the background sweep.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);

static PACKAGE_TOUCHES: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

impl PackageBase {
    /// Best-effort LRU touch of the index row behind this package's install.
    pub(crate) fn touch_disk_cache(&self) {
        let Some(ref dc) = self.disk_cache else {
            return;
        };
        let kind = self.cache_subdir.into();
        let version = self.installed_row_version();
        let key = format!(
            "{}|{}|{}|{}",
            disk_cache::Kind::as_str(&kind),
            self.cache_key,
            version,
            dc.cache_root().display()
        );
        if !claim_touch(key, Instant::now()) {
            return;
        }
        if let Ok(Some(entry)) = dc.lookup(kind, &self.cache_key, &version) {
            let _ = dc.touch(&entry);
        }
    }

    /// Record the install's current size, after a step that added files to it.
    /// Best-effort, like the other index writes.
    pub fn remeasure_install(&self) {
        let Some(ref dc) = self.disk_cache else {
            return;
        };
        let kind = self.cache_subdir.into();
        let version = self.installed_row_version();
        if let Ok(Some(entry)) = dc.lookup(kind, &self.cache_key, &version) {
            if let Err(error) = dc.remeasure(&entry) {
                tracing::warn!("could not re-measure {}: {error}", self.name);
            }
        }
    }

    /// The index version of the tree that is actually on disk: the plain
    /// version for the shared install, the chip-scoped one for a slice.
    ///
    /// A slice is recorded as `<version>+<chip>`. Touching the plain version
    /// found no row, so a sliced ESP32 toolchain kept its install-time recency
    /// forever and was always the first eviction candidate (FastLED/fbuild#2556).
    pub(crate) fn installed_row_version(&self) -> String {
        if Self::is_complete_install(&self.install_path()) {
            self.version.clone()
        } else {
            self.effective_version()
        }
    }
}

/// Claim `key` at `now`. `true` means this caller must do the touch.
fn claim_touch(key: String, now: Instant) -> bool {
    let mut touched = PACKAGE_TOUCHES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match touched.get(&key) {
        Some(last) if now.saturating_duration_since(*last) < TOUCH_INTERVAL => false,
        _ => {
            touched.insert(key, now);
            true
        }
    }
}

#[cfg(test)]
pub(crate) fn clear_package_touch_cache_for_tests() {
    if let Some(touched) = PACKAGE_TOUCHES.get() {
        touched.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

#[cfg(test)]
#[path = "touch_tests.rs"]
mod tests;
