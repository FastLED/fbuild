//! Async HTTP file downloader with SHA256 checksum verification.
//!
//! Uses reqwest async client for parallel downloads. Supports streaming
//! downloads with progress reporting for large files.

use std::fmt::{Display, Formatter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fbuild_core::{FbuildError, Result};
use sha2::{Digest, Sha256};

use crate::http;

#[path = "downloader_attempt_error.rs"]
mod attempt_error;
use attempt_error::*;

/// Number of complete GET attempts before giving up on a transient failure.
/// The retry boundary covers both request setup and response-body transfer.
const MAX_ATTEMPTS: u32 = 5;

/// Sleeps after failed attempts 1 through 4: about 110 s in total, so a vendor
/// host or CDN edge that is down for a minute or two no longer outlasts the
/// whole budget (FastLED/fbuild#1463: a 15 s budget lost a ClearCore fetch).
const RETRY_BACKOFFS: &[Duration] = &[
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// Upper bound on a server-requested `Retry-After`, so one header cannot park
/// an install indefinitely.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// Default ceiling on a single scheduled wait (the longest schedule entry).
const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(60);

/// Per-chunk deadline for streaming downloads. A stall fails the current
/// attempt and is retried under the same budget as other transient failures.
const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(60);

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
struct RetryTiming {
    chunk_read_timeout: Duration,
    backoffs: &'static [Duration],
    /// Attempts before giving up. When streaming this is the budget of
    /// consecutive attempts that make *no progress*, not of attempts overall:
    /// a 282 MB download over a link that dies near 90 MB needs several
    /// attempts to finish, and an attempt that advances the part file resets
    /// the count (FastLED/fbuild#1370).
    max_attempts: u32,
    /// Ceiling on any single scheduled wait.
    max_wait: Duration,
    /// Optional streaming byte cap; aborts immediately if a mirror advertises
    /// or sends more bytes than expected (FastLED/fbuild#2241).
    max_bytes: Option<u64>,
}

impl RetryTiming {
    const PRODUCTION: Self = Self {
        chunk_read_timeout: CHUNK_READ_TIMEOUT,
        backoffs: RETRY_BACKOFFS,
        max_attempts: MAX_ATTEMPTS,
        max_wait: DEFAULT_MAX_WAIT,
        max_bytes: None,
    };

    /// Fast failover budget for a non-final mirror candidate (Decision 5: 1
    /// attempt before failing over to the next mirror).
    fn fast_failover(mut self) -> Self {
        self.max_attempts = 1;
        self
    }

    fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    /// [`Self::PRODUCTION`] with the operator overrides applied:
    /// `FBUILD_DOWNLOAD_MAX_ATTEMPTS` (1-20) and `FBUILD_DOWNLOAD_MAX_WAIT`
    /// (seconds per wait). Unset or unparsable values keep the defaults.
    fn from_env() -> Self {
        Self::PRODUCTION.with_overrides(
            std::env::var("FBUILD_DOWNLOAD_MAX_ATTEMPTS")
                .ok()
                .as_deref(),
            std::env::var("FBUILD_DOWNLOAD_MAX_WAIT").ok().as_deref(),
        )
    }

    fn with_overrides(mut self, attempts: Option<&str>, max_wait: Option<&str>) -> Self {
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
    fn backoff(&self, attempt: u32) -> Duration {
        let idx = (attempt.saturating_sub(1) as usize).min(self.backoffs.len() - 1);
        self.backoffs[idx].min(self.max_wait)
    }
}

/// Equal jitter: a uniformly random delay in `[delay/2, delay]`, so clients
/// that failed together do not all come back together.
fn jittered(delay: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let unit = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish() as f64
        / u64::MAX as f64;
    delay.mul_f64(0.5 + 0.5 * unit)
}

/// Classify a `reqwest::Error` as worth retrying — anything that
/// could plausibly succeed on a retry (connect timeout, request /
/// body recv error, server-side 5xx or an undefined 6xx). Deterministic-looking
/// (URL parse, 4xx) are NOT retried; they'd just waste time.
fn is_transient(err: &reqwest::Error) -> bool {
    if err.is_timeout() || err.is_connect() || err.is_request() || err.is_body() {
        return true;
    }
    if let Some(status) = err.status() {
        return is_retryable_status(status);
    }
    // No HTTP status, not classified above → most likely a
    // network-stack transient (DNS, TLS handshake). Retry.
    true
}

async fn open_attempt(
    client: &reqwest::Client,
    url: &str,
) -> std::result::Result<reqwest::Response, DownloadAttemptError> {
    open_attempt_from(client, url, 0)
        .await
        .map(|opened| opened.response)
}

/// A response plus what the server agreed to about resuming.
struct OpenedRange {
    response: reqwest::Response,
    /// Byte offset the body actually starts at. Zero when the server sent a
    /// full body, whether or not a range was requested.
    starts_at: u64,
    /// Total size of the complete resource, when the server disclosed it.
    total: Option<u64>,
    /// The server has nothing left to send (a `416` answer to our range).
    ///
    /// Carried as a flag rather than an empty body because a `416` response
    /// usually *has* a body — S3, GCS and several CDNs send XML or HTML
    /// explaining the error. Streaming that onto the end of an already
    /// complete file would corrupt it, and because those bytes push the
    /// length past the expected total, the short-body check would not catch
    /// it either.
    already_complete: bool,
}

/// GET `url`, asking to resume from `offset` when that is non-zero.
///
/// A server may decline the range and send the whole body instead — that is
/// legal, and the caller has to notice, because appending a full body onto a
/// partial file would silently corrupt it. `starts_at` reports what the
/// server actually did rather than what was asked for (FastLED/fbuild#1370).
async fn open_attempt_from(
    client: &reqwest::Client,
    url: &str,
    offset: u64,
) -> std::result::Result<OpenedRange, DownloadAttemptError> {
    let mut request = client.get(url);
    if offset > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    let response = request
        .send()
        .await
        .map_err(DownloadAttemptError::Request)?;
    let status = response.status();

    // The whole resource is already on disk: the server has nothing left to
    // send. Not an error — the caller finalizes and verifies.
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
        return Ok(OpenedRange {
            response,
            starts_at: offset,
            total: Some(offset),
            already_complete: true,
        });
    }
    if !status.is_success() {
        return Err(DownloadAttemptError::HttpStatus(
            status,
            retry_after(response.headers()),
            responding_host(&response),
        ));
    }

    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let (starts_at, total) = parse_content_range(&response).unwrap_or((offset, None));
        return Ok(OpenedRange {
            response,
            starts_at,
            total,
            already_complete: false,
        });
    }

    // 200 with a full body. If a range was asked for, the server ignored it.
    let total = response.content_length();
    Ok(OpenedRange {
        response,
        starts_at: 0,
        total,
        already_complete: false,
    })
}

/// Parse `Content-Range: bytes <start>-<end>/<total>`.
///
/// Returns the start offset and the total when the total is a number rather
/// than the `*` an origin is allowed to send.
fn parse_content_range(response: &reqwest::Response) -> Option<(u64, Option<u64>)> {
    let value = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    parse_content_range_value(value)
}

/// Parse the value half of `Content-Range: bytes <start>-<end>/<total>`.
///
/// Split from the header lookup so the grammar — the fragile part — is
/// directly testable. `<total>` may be `*` when the origin does not know the
/// full size, which is legal and yields `None` for the total rather than
/// failing the parse.
fn parse_content_range_value(value: &str) -> Option<(u64, Option<u64>)> {
    let spec = value.trim().strip_prefix("bytes ")?;
    let (range, total) = spec.split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse::<u64>().ok()?;
    Some((start, total.trim().parse::<u64>().ok()))
}

async fn wait_before_retry(
    url: &str,
    attempt: u32,
    error: &DownloadAttemptError,
    timing: RetryTiming,
) {
    // A server that says how long to wait knows better than our schedule, but
    // never wait less than the schedule nor more than the cap.
    let delay = match error.retry_after() {
        Some(asked) => timing.backoff(attempt).max(asked.min(MAX_RETRY_AFTER)),
        None => jittered(timing.backoff(attempt)),
    };
    tracing::warn!(
        "download {}: {} on attempt {}/{}, retrying after {:?}",
        url,
        error,
        attempt,
        timing.max_attempts,
        delay
    );
    tokio::time::sleep(delay).await;
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{:02x}", b);
            s
        })
}

/// Progress information for a download in progress.
#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total_bytes: Option<u64>,
    pub filename: String,
}

impl DownloadProgress {
    /// Format a human-readable progress message.
    pub fn format_message(&self) -> String {
        let dl_mb = self.downloaded as f64 / (1024.0 * 1024.0);
        match self.total_bytes {
            Some(total) => {
                let total_mb = total as f64 / (1024.0 * 1024.0);
                let pct = if total > 0 {
                    (self.downloaded as f64 / total as f64 * 100.0) as u32
                } else {
                    0
                };
                format!(
                    "downloading {}: {:.0}/{:.0} MB ({}%)",
                    self.filename, dl_mb, total_mb, pct
                )
            }
            None => {
                format!("downloading {}: {:.0} MB", self.filename, dl_mb)
            }
        }
    }
}

/// Download a file from a URL into the destination directory (async).
///
/// Returns the path to the downloaded file. Uses buffered download (loads
/// entire response into memory). For large files with progress reporting,
/// use [`download_file_with_progress`].
pub async fn download_file(url: &str, dest_dir: &Path) -> Result<PathBuf> {
    // Boxed `dyn Future` keeps the download state machine out of every
    // caller's future, so it is compiled once rather than inlined per caller.
    download_file_boxed(url, dest_dir).await
}

#[inline(never)]
fn download_file_boxed<'a>(
    url: &'a str,
    dest_dir: &'a Path,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<PathBuf>> + Send + 'a>> {
    Box::pin(download_file_impl(url, dest_dir))
}

async fn download_file_impl(url: &str, dest_dir: &Path) -> Result<PathBuf> {
    let filename = url.rsplit('/').next().unwrap_or("download").to_string();
    let dest_path = dest_dir.join(&filename);

    let bytes = get_with_retry(url).await?;

    tokio::fs::write(&dest_path, &bytes).await.map_err(|e| {
        FbuildError::PackageError(format!(
            "failed to write downloaded file to {}: {}",
            dest_path.display(),
            e
        ))
    })?;

    tracing::info!("downloaded {} ({} bytes)", filename, bytes.len());
    Ok(dest_path)
}

/// GET `url` and return the body bytes, retrying transient failures
/// up to [`MAX_ATTEMPTS`] times with [`RETRY_BACKOFFS`] between
/// attempts (a server's `Retry-After` may lengthen a wait). A non-2xx HTTP
/// status is a hard failure unless it is 5xx, 429 or 408.
async fn get_with_retry(url: &str) -> Result<Vec<u8>> {
    let candidates = resolve_candidates(url).await;
    get_from_candidates(http::client(), &candidates, RetryTiming::from_env()).await
}

async fn get_with_retry_timed(
    client: &reqwest::Client,
    url: &str,
    timing: RetryTiming,
) -> Result<Vec<u8>> {
    let started = Instant::now();
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let result = match open_attempt(client, url).await {
            Ok(response) => response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(DownloadAttemptError::Body),
            Err(error) => Err(error),
        };
        match result {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.is_retryable() && attempt < timing.max_attempts => {
                wait_before_retry(url, attempt, &error, timing).await;
            }
            Err(error) => {
                // The retries are otherwise invisible to the caller; say how
                // many happened and how long they took, so CI output can tell
                // "retried 5x" from "never retried" (FastLED/fbuild#1463).
                let message = error.into_fbuild_error(url).to_string();
                return Err(FbuildError::PackageError(format!(
                    "{message} (after {attempt} attempt{} over {:.1}s)",
                    if attempt == 1 { "" } else { "s" },
                    started.elapsed().as_secs_f64()
                )));
            }
        }
    }
}

/// Download a file with streaming progress reporting.
///
/// The `on_progress` callback is called periodically during the download
/// (every 15 seconds or every 10% progress, whichever comes first).
pub async fn download_file_with_progress(
    url: &str,
    dest_dir: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
) -> Result<PathBuf> {
    download_file_with_progress_using(http::client(), url, dest_dir, on_progress).await?;
    let filename = url.rsplit('/').next().unwrap_or("download");
    Ok(dest_dir.join(filename))
}

async fn download_file_with_progress_using(
    client: &reqwest::Client,
    url: &str,
    dest_dir: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
) -> Result<()> {
    let candidates = resolve_candidates(url).await;
    download_from_candidates(
        client,
        &candidates,
        dest_dir,
        on_progress,
        RetryTiming::from_env(),
    )
    .await
}

/// Absolute ceiling on attempts, whatever progress is being made.
///
/// The stall budget alone is not a bound: a server that drops the connection
/// after a handful of bytes resets it every single time, and the loop would
/// run forever at a byte rate no operator would accept. There is no outer
/// timeout above this function, so "forever" means a wedged install rather
/// than a failed one — the same non-terminating shape FastLED/fbuild#1370
/// reported, reached from the opposite direction.
///
/// Sized so a genuinely converging download still finishes: the reporter's
/// 282 MB archive over a link dying at ~90 MB needs four attempts, and this
/// leaves an order of magnitude of headroom.
const MAX_TOTAL_ATTEMPTS: u32 = 40;

/// Why the retry loop is giving up, when it has spent its budget.
///
/// A restart spends the stall budget, but the message has to say so: "five
/// consecutive attempts made no progress" is exactly wrong for a server that
/// re-sent the whole body five times.
fn retry_exhausted(stalled: u32, restarts: u32, attempt: u32, max_attempts: u32) -> Option<String> {
    if stalled >= max_attempts {
        return Some(if restarts > 0 {
            format!(
                "{stalled} consecutive attempts made no progress; {restarts} of them \
                 restarted from 0 because the server ignored the Range request"
            )
        } else {
            format!("{stalled} consecutive attempts made no progress")
        });
    }
    if attempt >= MAX_TOTAL_ATTEMPTS {
        return Some(format!(
            "hit the {MAX_TOTAL_ATTEMPTS}-attempt ceiling while making only intermittent progress"
        ));
    }
    None
}

#[cfg(test)]
/// [`download_file_with_progress_using`] with the retry durations injected.
/// See [`RetryTiming`] for why tests need this instead of paused Tokio time.
///
/// Bytes land in a `<filename>.part` beside the destination and are appended
/// to across retries, so a failed attempt costs only the bytes it did not
/// finish rather than everything downloaded so far. The part file is renamed
/// into place only once the body is complete, so a consumer never observes a
/// truncated archive at the real path.
async fn download_file_with_progress_timed(
    client: &reqwest::Client,
    url: &str,
    dest_dir: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
) -> Result<()> {
    let filename = url.rsplit('/').next().unwrap_or("download").to_string();
    download_file_with_progress_named(client, url, &filename, dest_dir, on_progress, timing).await
}

/// [`download_file_with_progress_timed`] writing to `dest_dir/<filename>`
/// instead of a name taken from `url`. A mirror URL may carry a query string
/// (`…/pkg.bin?raw=1`); the file must still land under the primary's name.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
async fn download_file_with_progress_named(
    client: &reqwest::Client,
    url: &str,
    filename: &str,
    dest_dir: &Path,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
) -> Result<()> {
    let filename = filename.to_string();
    let dest_path = dest_dir.join(&filename);
    let part_path = dest_dir.join(format!("{filename}.part"));

    // Start from a known state. A part file left by an earlier invocation
    // cannot be trusted: nothing proves it came from this URL, and the
    // caller wipes its staging directory anyway.
    if let Err(error) = tokio::fs::remove_file(&part_path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(FbuildError::PackageError(format!(
                "failed to clear partial download at {}: {}",
                part_path.display(),
                error
            )));
        }
    }

    let mut resume_from: u64 = 0;
    let mut stalled: u32 = 0;
    let mut restarts: u32 = 0;
    let mut attempt: u32 = 0;

    loop {
        attempt += 1;
        let started_at = resume_from;

        let (outcome, restarted_from_zero) = match fetch_into_part(
            client,
            url,
            &part_path,
            resume_from,
            &filename,
            on_progress,
            timing,
        )
        .await
        {
            Ok(report) => (report.error, report.restarted_from_zero),
            Err(error) => (Some(error), false),
        };

        resume_from = part_len(&part_path).await;

        if restarted_from_zero {
            tracing::warn!(
                "download {}: attempt {} restarted from 0, discarding {} bytes: \
                 the server ignored the Range request",
                url,
                attempt,
                started_at
            );
        }

        let error = match outcome {
            None => break,
            Some(error) => error,
        };

        // Progress, not attempt count, is what earns another try. A restart is
        // explicitly not progress: the server answered a ranged request with a
        // whole body, so every byte on disk had to be discarded and this
        // attempt started over from zero. Counting the re-arriving bytes as
        // progress is what let a server that ignores `Range` re-fetch the whole
        // body until `MAX_TOTAL_ATTEMPTS` — FastLED/fbuild#2551 spent ~20 min of
        // a half-hour CI job re-fetching it.
        if restarted_from_zero {
            restarts += 1;
            stalled += 1;
        } else if resume_from > started_at {
            stalled = 0;
            tracing::info!(
                "download {}: attempt {} ended at {} bytes; resuming",
                url,
                attempt,
                resume_from
            );
        } else {
            stalled += 1;
        }

        let exhausted = retry_exhausted(stalled, restarts, attempt, timing.max_attempts);

        if error.is_retryable() && exhausted.is_none() {
            wait_before_retry(url, stalled.max(1), &error, timing).await;
            continue;
        }

        let _ = tokio::fs::remove_file(&part_path).await;
        let reason = exhausted.unwrap_or_else(|| "error is not retryable".to_string());
        return Err(FbuildError::PackageError(format!(
            "{} (gave up after {} attempts at byte offset {}; {})",
            error.into_fbuild_error(url),
            attempt,
            resume_from,
            reason
        )));
    }

    // Windows will not rename over an existing file.
    if let Err(error) = tokio::fs::remove_file(&dest_path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(FbuildError::PackageError(format!(
                "failed to replace {}: {}",
                dest_path.display(),
                error
            )));
        }
    }
    tokio::fs::rename(&part_path, &dest_path)
        .await
        .map_err(|e| {
            FbuildError::PackageError(format!(
                "failed to move completed download into {}: {}",
                dest_path.display(),
                e
            ))
        })?;

    tracing::info!("downloaded {} ({} bytes)", filename, resume_from);
    Ok(())
}

/// Bytes already in the part file, or zero when it does not exist.
async fn part_len(part_path: &Path) -> u64 {
    tokio::fs::metadata(part_path)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0)
}

/// What one attempt did, once it got as far as opening the body.
///
/// The restart flag has to reach the caller on the *failure* path too: an
/// attempt that re-downloaded the body from zero and then dropped has thrown
/// away everything on disk, which is the expensive shape FastLED/fbuild#2551
/// measured (477 MB at ~0.3 MB/s, one restart costing ~20 min of a 30 min CI
/// budget).
struct AttemptOutcome {
    /// The server answered the ranged request with a whole body, so the bytes
    /// the earlier attempts wrote were discarded before this one started.
    restarted_from_zero: bool,
    /// The body failure, or `None` when the file is complete.
    error: Option<DownloadAttemptError>,
}

/// Stream one attempt's worth of body into `part_path`, resuming at `offset`.
///
/// Appends when the server honors the range and truncates when it does not,
/// so the part file always matches what the server is actually sending.
#[allow(clippy::too_many_arguments)]
async fn fetch_into_part(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    offset: u64,
    filename: &str,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
) -> std::result::Result<AttemptOutcome, DownloadAttemptError> {
    use tokio::io::AsyncWriteExt;

    let opened = open_attempt_from(client, url, offset).await?;
    let OpenedRange {
        mut response,
        starts_at,
        total,
        already_complete,
    } = opened;

    // Nothing left to fetch. Return before touching the file: the `416`
    // response body is an error document, not resource bytes.
    if already_complete {
        return Ok(AttemptOutcome {
            restarted_from_zero: false,
            error: None,
        });
    }

    // The server declined the range and restarted the body. Anything already
    // written is now the wrong prefix, so drop it rather than append.
    let appending = starts_at == offset && offset > 0;
    let restarted_from_zero = !appending && offset > 0;
    if restarted_from_zero {
        tracing::warn!(
            "download {}: server ignored the resume request and restarted from 0; \
             discarding {} partial bytes",
            url,
            offset
        );
    }

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(appending)
        .truncate(!appending)
        .open(part_path)
        .await
        .map_err(|error| DownloadAttemptError::PartFile {
            path: part_path.display().to_string(),
            error: error.to_string(),
        })?;

    let initial_downloaded: u64 = if appending { offset } else { 0 };
    // `content_length()` on a 206 is what remains, not the whole resource, so
    // the total has to come from Content-Range when resuming — otherwise the
    // percentage the caller renders would restart at 0 on every retry.
    let total_bytes = total.or_else(|| {
        response
            .content_length()
            .map(|len| len + initial_downloaded)
    });
    if let (Some(total), Some(limit)) = (total_bytes, timing.max_bytes) {
        if total > limit {
            return Err(DownloadAttemptError::BodyTooLarge { got: total, limit });
        }
    }

    let (downloaded, body_error) = stream_response_to_file(
        &mut response,
        &mut file,
        part_path,
        initial_downloaded,
        total_bytes,
        filename,
        on_progress,
        timing,
    )
    .await?;

    // Flush before the caller stats the file to decide whether this attempt
    // made progress — buffered bytes would read as a stall.
    //
    // FastLED/fbuild#1370: this has to run on the *failure* path too, which
    // is the whole point. A dropped connection used to return from inside the
    // loop above, skipping this; `tokio::fs::File` makes no promise to flush
    // on drop, so the bytes that did arrive could vanish. The retry loop then
    // stats a short `.part`, resumes from a stale offset, and asks the server
    // for a range it already has — losing exactly the progress this feature
    // exists to keep, on the one path where keeping it matters.
    file.flush()
        .await
        .map_err(|error| DownloadAttemptError::PartFile {
            path: part_path.display().to_string(),
            error: error.to_string(),
        })?;

    if let Some(error) = body_error {
        return Ok(AttemptOutcome {
            restarted_from_zero,
            error: Some(error),
        });
    }

    // A short body is a dropped connection that happened to end on a chunk
    // boundary. Treat it as a retryable failure so the resume loop continues
    // rather than renaming a truncated archive into place.
    if let Some(total) = total_bytes {
        if downloaded < total {
            return Ok(AttemptOutcome {
                restarted_from_zero,
                error: Some(DownloadAttemptError::BodyTruncated {
                    got: downloaded,
                    expected: total,
                }),
            });
        }
    }
    Ok(AttemptOutcome {
        restarted_from_zero,
        error: None,
    })
}

#[allow(clippy::too_many_arguments)]
async fn stream_response_to_file(
    response: &mut reqwest::Response,
    file: &mut tokio::fs::File,
    part_path: &Path,
    mut downloaded: u64,
    total_bytes: Option<u64>,
    filename: &str,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    timing: RetryTiming,
) -> std::result::Result<(u64, Option<DownloadAttemptError>), DownloadAttemptError> {
    use tokio::io::AsyncWriteExt;

    let mut last_report = Instant::now();
    let mut last_pct: u32 = 0;

    loop {
        let chunk = match tokio::time::timeout(timing.chunk_read_timeout, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => return Ok((downloaded, None)),
            Ok(Err(error)) => return Ok((downloaded, Some(DownloadAttemptError::Body(error)))),
            Err(_) => {
                return Ok((
                    downloaded,
                    Some(DownloadAttemptError::BodyStalled {
                        filename: filename.to_string(),
                    }),
                ));
            }
        };
        let next_downloaded = downloaded.saturating_add(chunk.len() as u64);
        if let Some(limit) = timing.max_bytes {
            if next_downloaded > limit {
                return Ok((
                    downloaded,
                    Some(DownloadAttemptError::BodyTooLarge {
                        got: next_downloaded,
                        limit,
                    }),
                ));
            }
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| DownloadAttemptError::PartFile {
                path: part_path.display().to_string(),
                error: error.to_string(),
            })?;
        downloaded = next_downloaded;
        maybe_report_progress(
            downloaded,
            total_bytes,
            filename,
            on_progress,
            &mut last_report,
            &mut last_pct,
        );
    }
}

fn maybe_report_progress(
    downloaded: u64,
    total_bytes: Option<u64>,
    filename: &str,
    on_progress: &mut (dyn FnMut(&DownloadProgress) + Send),
    last_report: &mut Instant,
    last_pct: &mut u32,
) {
    let current_pct = total_bytes
        .filter(|&total| total > 0)
        .map_or(0, |total| (downloaded as f64 / total as f64 * 100.0) as u32);
    if last_report.elapsed().as_secs() >= 15 || current_pct >= *last_pct + 10 {
        on_progress(&DownloadProgress {
            downloaded,
            total_bytes,
            filename: filename.to_string(),
        });
        *last_report = Instant::now();
        *last_pct = current_pct;
    }
}

/// Download multiple files in parallel (async).
///
/// Returns paths to all downloaded files. Fails fast on first error.
pub async fn download_all(urls: &[(&str, &Path)]) -> Result<Vec<PathBuf>> {
    let mut handles = Vec::new();

    for &(url, dest_dir) in urls {
        let url = url.to_string();
        let dest_dir = dest_dir.to_path_buf();
        handles.push(tokio::spawn(
            async move { download_file(&url, &dest_dir).await },
        ));
    }

    let mut results = Vec::new();
    for handle in handles {
        let path = handle
            .await
            .map_err(|e| FbuildError::PackageError(format!("download task failed: {}", e)))??;
        results.push(path);
    }

    Ok(results)
}

/// Compute a file's lowercase hex SHA-256 by streaming in fixed 64 KiB chunks
/// so 100–413 MB archives are never buffered whole in RAM.
pub(crate) fn sha256_file_streaming(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// Async counterpart of [`sha256_file_streaming`].
pub(crate) async fn sha256_file_streaming_async(path: &Path) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// Verify a file's SHA256 checksum (streaming, constant memory).
pub fn verify_checksum(path: &Path, expected: &str) -> Result<()> {
    let actual = sha256_file_streaming(path)?;
    if actual != expected.to_lowercase() {
        return Err(FbuildError::PackageError(format!(
            "checksum mismatch for {}: expected {}, got {}",
            path.display(),
            expected,
            actual
        )));
    }
    Ok(())
}

/// Async version of verify_checksum (streaming, constant memory).
pub async fn verify_checksum_async(path: &Path, expected: &str) -> Result<()> {
    let actual = sha256_file_streaming_async(path).await?;
    if actual != expected.to_lowercase() {
        return Err(FbuildError::PackageError(format!(
            "checksum mismatch for {}: expected {}, got {}",
            path.display(),
            expected,
            actual
        )));
    }
    Ok(())
}

#[path = "downloader_mirror_manifest.rs"]
pub(crate) mod manifest;
pub(crate) use manifest::{
    CACHE_TTL, MirrorManifest, ShardLookup, current as published_manifest, decode_component,
    encode_component, load_with, names_key, names_keys, owner_key,
};
#[cfg(test)]
#[path = "downloader_mirror_manifest_tests.rs"]
mod manifest_tests;
#[cfg(test)]
#[path = "downloader_mirror_tests.rs"]
mod mirror_tests;
#[path = "downloader_mirrors.rs"]
pub(crate) mod mirrors;
use mirrors::{download_from_candidates, get_from_candidates, resolve_candidates};
pub(crate) use mirrors::{
    download_verified_candidates, download_verified_candidates_with_progress,
    download_whole_streaming_candidates, manifest_enabled,
};

#[cfg(test)]
#[path = "downloader_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "downloader_disk_tests.rs"]
mod disk_tests;

#[cfg(test)]
#[path = "downloader_restart_tests.rs"]
mod restart_tests;

#[cfg(test)]
#[path = "downloader_gate_tests.rs"]
mod gate_tests;

#[cfg(test)]
#[path = "downloader_cdn_status_tests.rs"]
mod cdn_status_tests;

#[cfg(test)]
#[path = "backend_switch_tests.rs"]
mod backend_switch_tests;
