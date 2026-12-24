//! The daemon log file shared by every process that launches the daemon.

use crate::{get_daemon_dir, get_daemon_log_file};

/// Open the daemon log for appending, creating its directory if needed.
///
/// Every launcher hands this file to the daemon as stderr. The daemon logs only
/// to stderr, so a launcher that skips it leaves a daemon with no log at all
/// (FastLED/fbuild#2095).
pub fn open_daemon_log() -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(get_daemon_dir())?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(get_daemon_log_file())
}
