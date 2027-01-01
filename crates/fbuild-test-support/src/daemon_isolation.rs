//! Keep a test's daemon off the user's real fbuild stores.
//!
//! An idle daemon runs a cache GC and janitor pass that deletes stale files
//! (FastLED/fbuild#2780), so a test daemon must not reach the real ones.

use std::path::Path;
use std::process::Command;

/// For a daemon binary the test launches itself: give it a throwaway home.
pub fn use_temp_home(command: &mut Command, home: &Path) {
    let key = if fbuild_core::platform::host::is_windows() {
        "USERPROFILE"
    } else {
        "HOME"
    };
    command.env(key, home);
}

/// For an `fbuild` CLI run that may launch a daemon. The CLI starts the daemon
/// with the user's own environment, so a test's `HOME` never reaches it; only
/// `FBUILD_*` does. This turns that daemon's sweeps off.
pub fn keep_real_stores(command: &mut Command) {
    command.env("FBUILD_DISABLE_BACKGROUND_GC", "1");
}
