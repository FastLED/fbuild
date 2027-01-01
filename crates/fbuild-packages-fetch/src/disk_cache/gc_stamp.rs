//! When the last complete budget pass ran, so a daemon too short-lived for the
//! periodic loop can tell whether one is due.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::DiskCache;

/// Holds the unix time of the last completed pass, under the cache root.
const STAMP_FILE: &str = ".last-gc";

impl DiskCache {
    /// Remember that a budget pass ran to completion. Best-effort.
    pub fn record_completed_gc_pass(&self) {
        let now = unix_secs(SystemTime::now());
        let path = self.cache_root().join(STAMP_FILE);
        if let Err(error) = std::fs::write(path, now.to_string()) {
            tracing::warn!("could not record the completed GC pass: {error}");
        }
    }

    /// Is the last completed pass at least `max_age` old at `now`? A missing,
    /// unreadable or future stamp counts as overdue.
    pub fn gc_pass_overdue(&self, max_age: Duration, now: SystemTime) -> bool {
        std::fs::read_to_string(self.cache_root().join(STAMP_FILE))
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .and_then(|last| unix_secs(now).checked_sub(last))
            .is_none_or(|age| age >= max_age.as_secs())
    }
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recent_completed_pass_is_not_overdue() {
        let root = tempfile::TempDir::new().expect("temp root");
        let cache = DiskCache::open_at(root.path()).expect("open temp cache");
        let hour = Duration::from_secs(3600);
        let now = SystemTime::now();
        assert!(cache.gc_pass_overdue(hour, now), "no stamp");

        cache.record_completed_gc_pass();
        assert!(!cache.gc_pass_overdue(hour, SystemTime::now()));
        assert!(cache.gc_pass_overdue(hour, SystemTime::now() + hour));
        assert!(
            cache.gc_pass_overdue(hour, now - hour),
            "a stamp from the future must not silence the GC"
        );
    }
}
