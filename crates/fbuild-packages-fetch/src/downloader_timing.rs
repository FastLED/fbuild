//! Retry, stall and transfer limits for downloads.

use std::time::Duration;

/// Number of complete GET attempts before giving up on a transient failure.
/// The retry boundary covers both request setup and response-body transfer.
pub(super) const MAX_ATTEMPTS: u32 = 5;

/// Sleeps after failed attempts 1 through 4: about 110 s in total, so a vendor
/// host or CDN edge that is down for a minute or two no longer outlasts the
/// whole budget (FastLED/fbuild#1463: a 15 s budget lost a ClearCore fetch).
pub(super) const RETRY_BACKOFFS: &[Duration] = &[
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// Upper bound on a server-requested `Retry-After`, so one header cannot park
/// an install indefinitely.
pub(super) const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// Default ceiling on a single scheduled wait (the longest schedule entry).
pub(super) const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(60);

/// Per-chunk deadline for streaming downloads. A stall fails the current
/// attempt and is retried under the same budget as other transient failures.
pub(super) const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Limit on one streaming request. The shared client's 300 s limit cut a
/// 477 MB archive arriving at 1 MB/s every five minutes, and its server ignores
/// `Range`, so it restarted from zero until the job ran out of time
/// (FastLED/fbuild#2551). Dead connections are caught much earlier by
/// [`CHUNK_READ_TIMEOUT`] and [`MIN_WINDOW_BYTES`].
pub(super) const MAX_TRANSFER: Duration = Duration::from_secs(6 * 60 * 60);

/// Slowest transfer worth keeping, per [`CHUNK_READ_TIMEOUT`]: about 1 KB/s.
/// Low on purpose, so a slow but working link is never cut off.
pub(super) const MIN_WINDOW_BYTES: u64 = 64 * 1024;

/// Longest time between two progress reports while bytes arrive. It must stay
/// well below the CLI's 600 s stall window, which only sees these reports.
pub(super) const REPORT_INTERVAL: Duration = Duration::from_secs(15);

/// The wall-clock durations the retry loop waits on.
///
/// Extracted so tests can drive the *same* retry logic on millisecond
/// durations instead of reaching for `#[tokio::test(start_paused = true)]`.
/// Paused time and a real `TcpListener` don't mix: socket readiness is driven
/// by the OS reactor, not the virtual clock, so when every task parks the
/// clock can jump past a socket operation that was about to become ready —
/// which is what made the chunk-stall test flake on loaded macOS runners
/// (FastLED/fbuild#1222).
#[derive(Clone, Copy, Debug)]
pub(super) struct RetryTiming {
    /// Host cache gets one request, even if the interrupted body made progress.
    pub(super) host_cache: bool,
    pub(super) chunk_read_timeout: Duration,
    pub(super) backoffs: &'static [Duration],
    /// Attempts before giving up. When streaming this is the budget of
    /// consecutive attempts that make *no progress*, not of attempts overall:
    /// a 282 MB download over a link that dies near 90 MB needs several
    /// attempts to finish, and an attempt that advances the part file resets
    /// the count (FastLED/fbuild#1370).
    pub(super) max_attempts: u32,
    /// Ceiling on any single scheduled wait.
    pub(super) max_wait: Duration,
    /// Optional streaming byte cap; aborts immediately if a mirror advertises
    /// or sends more bytes than expected (FastLED/fbuild#2241).
    pub(super) max_bytes: Option<u64>,
    /// Limit on one streaming request, replacing the client's own limit on a
    /// whole request; `None` keeps the client's.
    pub(super) transfer_limit: Option<Duration>,
    /// Bytes that must arrive for every `chunk_read_timeout` spent waiting on
    /// the network. Fewer means the connection is trickling: drop it and
    /// resume on a new one.
    pub(super) min_window_bytes: u64,
    /// Time between two progress reports. A report needs new bytes as well, so
    /// a transfer that stands still stays silent.
    pub(super) report_interval: Duration,
}

impl RetryTiming {
    pub(super) const PRODUCTION: Self = Self {
        host_cache: false,
        chunk_read_timeout: CHUNK_READ_TIMEOUT,
        backoffs: RETRY_BACKOFFS,
        max_attempts: MAX_ATTEMPTS,
        max_wait: DEFAULT_MAX_WAIT,
        max_bytes: None,
        transfer_limit: Some(MAX_TRANSFER),
        min_window_bytes: MIN_WINDOW_BYTES,
        report_interval: REPORT_INTERVAL,
    };

    /// Fast failover budget for a non-final mirror candidate (Decision 5: 1
    /// attempt before failing over to the next mirror). It keeps the client's
    /// request limit, so a slow mirror still gives way to the next one.
    pub(super) fn fast_failover(mut self) -> Self {
        self.max_attempts = 1;
        self.transfer_limit = None;
        self
    }

    pub(super) fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    /// [`Self::PRODUCTION`] with the operator overrides applied:
    /// `FBUILD_DOWNLOAD_MAX_ATTEMPTS` (1-20) and `FBUILD_DOWNLOAD_MAX_WAIT`
    /// (seconds per wait). Unset or unparsable values keep the defaults.
    pub(super) fn from_env() -> Self {
        Self::PRODUCTION.with_overrides(
            std::env::var("FBUILD_DOWNLOAD_MAX_ATTEMPTS")
                .ok()
                .as_deref(),
            std::env::var("FBUILD_DOWNLOAD_MAX_WAIT").ok().as_deref(),
        )
    }

    pub(super) fn with_overrides(mut self, attempts: Option<&str>, max_wait: Option<&str>) -> Self {
        if let Some(n) = attempts.and_then(|v| v.trim().parse::<u32>().ok()) {
            self.max_attempts = n.clamp(1, 20);
        }
        if let Some(secs) = max_wait.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.max_wait = Duration::from_secs(secs);
        }
        self
    }

    /// Wait after failed `attempt` (1-based). Attempts past the end of the
    /// schedule repeat its last entry; every wait respects `max_wait`.
    pub(super) fn backoff(&self, attempt: u32) -> Duration {
        let idx = (attempt.saturating_sub(1) as usize).min(self.backoffs.len() - 1);
        self.backoffs[idx].min(self.max_wait)
    }
}
