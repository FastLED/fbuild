//! The daemon log file shared by every process that launches the daemon.

use std::path::Path;

use crate::{get_daemon_dir, get_daemon_log_file};

/// Past this size the log moves to `daemon.log.1`, replacing the previous one
/// (FastLED/fbuild#2780).
const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;

/// Best-effort: a launcher that cannot rotate still appends.
fn rotate_if_over(log: &Path, cap: u64) {
    if std::fs::metadata(log).is_ok_and(|meta| meta.len() > cap) {
        let _ = fbuild_core::platform::fs::rename_path(log, &log.with_extension("log.1"));
    }
}

/// Open the daemon log for appending, creating its directory if needed.
///
/// Every launcher hands this file to the daemon as stderr. The daemon logs only
/// to stderr, so a launcher that skips it leaves a daemon with no log at all
/// (FastLED/fbuild#2095).
pub fn open_daemon_log() -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(get_daemon_dir())?;
    rotate_if_over(&get_daemon_log_file(), MAX_LOG_BYTES);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(get_daemon_log_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_log_moves_aside_and_a_small_one_stays() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let log = tmp.path().join("daemon.log");
        std::fs::write(&log, b"12345").expect("log");

        rotate_if_over(&log, 5);
        assert!(log.exists());

        rotate_if_over(&log, 4);
        assert!(!log.exists());
        assert!(tmp.path().join("daemon.log.1").exists());
    }
}
