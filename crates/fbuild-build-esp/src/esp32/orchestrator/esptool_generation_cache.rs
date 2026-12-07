//! Process-wide memo for the `<esptool> version` probe.
//!
//! `resolve_deploy_esptool` asks the resolved esptool binary which CLI it
//! speaks on **every** deploy, which costs a process spawn (~0.18 s of a
//! ~4.8 s deploy, measured on an ESP32-C6). The verdict only changes when the
//! binary itself does, so it is memoized against a stamp of the binary it was
//! taken from: `(path, mtime, length)`. A replaced or rebuilt esptool gets a
//! new stamp and is probed again. A **failed** probe is never memoized, so a
//! transient spawn failure cannot pin the v4 fallback for the daemon's life.
//!
//! The daemon is the process that resolves the deploy esptool (the CLI spawns
//! no `esptool` child), so the memo outlives one deploy but never a daemon.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use super::packages::EsptoolGeneration;

/// Identity of one probed esptool binary. The path keeps two envs' (or a
/// `FBUILD_ESPTOOL_PATH` override's) esptool from sharing a verdict; the
/// nanosecond mtime and byte length both move when the binary is replaced,
/// and the mtime alone moves on an in-place rebuild of the same size.
pub(super) type Stamp = (String, u128, u64);

/// The stamp of the binary currently at `esptool`, or `None` when its
/// metadata cannot be read (a missing or permission-denied binary is simply
/// never memoized and keeps the unmemoized behaviour).
fn stamp(esptool: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(esptool).ok()?;
    let modified = metadata.modified().ok()?;
    let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
    Some((
        esptool.to_string_lossy().to_string(),
        since_epoch.as_nanos(),
        metadata.len(),
    ))
}

fn cache() -> &'static Mutex<HashMap<Stamp, EsptoolGeneration>> {
    static CACHE: OnceLock<Mutex<HashMap<Stamp, EsptoolGeneration>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn locked() -> std::sync::MutexGuard<'static, HashMap<Stamp, EsptoolGeneration>> {
    cache().lock().unwrap_or_else(|error| error.into_inner())
}

/// The verdict memoized for the binary currently at `esptool`, if any.
pub(super) fn get(esptool: &Path) -> Option<EsptoolGeneration> {
    let key = stamp(esptool)?;
    locked().get(&key).copied()
}

/// Remember `generation` for the binary currently at `esptool`. A binary
/// whose metadata cannot be read is not memoized.
pub(super) fn remember(esptool: &Path, generation: EsptoolGeneration) {
    let Some(key) = stamp(esptool) else {
        return;
    };
    locked().insert(key, generation);
}

#[cfg(test)]
#[path = "esptool_generation_cache_tests.rs"]
mod tests;
