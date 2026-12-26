//! Unpacking on a blocking thread, with progress and cancellation.
//!
//! Unpacking is long synchronous work. Run inside an async function it holds
//! its worker thread and no time limit around it can fire: a 1800 s limit once
//! fired 936 s late (FastLED/fbuild#2689). [`run`] moves the work to a blocking
//! thread and keeps the async side free to report progress and to be dropped.
//!
//! A blocking thread cannot be stopped from outside. When the caller is dropped
//! the work is told to stop, and its next read of the archive fails. Until then
//! it may still write files, so whoever owns the target directory hands over a
//! `hold`: the thread keeps it until it has stopped writing.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use fbuild_core::install_status::{self, InstallPhase, InstallRole};
use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use tokio::time::Instant;

use crate::extractor;
use crate::install_lock::InstallLockGuard;

/// Time between two progress reports.
const REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// How an unpacking reports, and how tests slow it down.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UnpackTiming {
    pub(crate) report_interval: Duration,
    /// Pause before every read of the archive.
    #[cfg(test)]
    pub(crate) read_pause: Duration,
}

impl UnpackTiming {
    pub(crate) const PRODUCTION: Self = Self {
        report_interval: REPORT_INTERVAL,
        #[cfg(test)]
        read_pause: Duration::ZERO,
    };
}

/// State shared between the unpacking thread and the side that waits for it.
#[derive(Debug, Default)]
pub(crate) struct UnpackMonitor {
    cancelled: AtomicBool,
    read_bytes: AtomicU64,
    #[cfg(test)]
    read_pause: Duration,
}

impl UnpackMonitor {
    /// Open an archive so that reading it counts bytes and notices a stop.
    pub(crate) fn open(&self, archive: &Path) -> std::io::Result<MonitoredFile<'_>> {
        Ok(MonitoredFile {
            file: std::fs::File::open(archive)?,
            monitor: self,
        })
    }

    fn read_bytes(&self) -> u64 {
        self.read_bytes.load(Ordering::Relaxed)
    }
}

pub(crate) struct MonitoredFile<'a> {
    file: std::fs::File,
    monitor: &'a UnpackMonitor,
}

impl Read for MonitoredFile<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        fbuild_core::time::sleep_blocking(self.monitor.read_pause);
        if self.monitor.cancelled.load(Ordering::Acquire) {
            // Not `Interrupted`: readers retry that kind.
            return Err(std::io::Error::other("unpacking was cancelled"));
        }
        let count = self.file.read(buffer)?;
        self.monitor
            .read_bytes
            .fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
}

impl Seek for MonitoredFile<'_> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(position)
    }
}

/// Tells the thread to stop once nobody waits for it any more.
struct StopOnDrop(Arc<UnpackMonitor>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Release);
    }
}

/// The staging directory of an install and the lock that protects it.
///
/// Dropping it removes the directory and then releases the lock, in that order.
/// After the commit has renamed the directory there is nothing left to remove.
pub(crate) struct InstallWorkspace {
    staging: NormalizedPath,
    _lock: InstallLockGuard,
}

impl InstallWorkspace {
    /// Take over `staging`, which must be empty and covered by `lock`.
    pub(crate) fn new(staging: NormalizedPath, lock: InstallLockGuard) -> Arc<Self> {
        Arc::new(Self {
            staging,
            _lock: lock,
        })
    }

    pub(crate) fn staging(&self) -> &Path {
        self.staging.as_path()
    }
}

impl Drop for InstallWorkspace {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.staging) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => tracing::warn!(
                "failed to remove staging directory {}: {error}",
                self.staging.display()
            ),
            _ => {}
        }
    }
}

/// Unpack `archive` into `dest` on a blocking thread, like [`extractor::extract`].
///
/// Dropping the returned future stops the work soon after. `hold` must own
/// whatever removes or protects `dest`, for example a temporary directory: the
/// thread releases its share only after its last write.
pub async fn extract<H>(label: &str, archive: &Path, dest: &Path, hold: &Arc<H>) -> Result<()>
where
    H: Send + Sync + 'static,
{
    let (source, dest) = (NormalizedPath::new(archive), NormalizedPath::new(dest));
    run(
        InstallPhase::Extracting,
        label,
        archive,
        hold,
        UnpackTiming::PRODUCTION,
        move |monitor| extractor::extract_monitored(source.as_path(), dest.as_path(), monitor),
    )
    .await
}

/// Run `work`, which reads `archive` through the monitor, on a blocking thread.
pub(crate) async fn run<H, W>(
    phase: InstallPhase,
    label: &str,
    archive: &Path,
    hold: &Arc<H>,
    timing: UnpackTiming,
    work: W,
) -> Result<()>
where
    H: Send + Sync + 'static,
    W: FnOnce(&UnpackMonitor) -> Result<()> + Send + 'static,
{
    let total = archive.metadata().map_or(0, |meta| meta.len());
    let monitor = Arc::new(UnpackMonitor {
        #[cfg(test)]
        read_pause: timing.read_pause,
        ..UnpackMonitor::default()
    });
    let _stop = StopOnDrop(Arc::clone(&monitor));
    let mut task = tokio::task::spawn_blocking({
        let (monitor, hold) = (Arc::clone(&monitor), Arc::clone(hold));
        move || {
            let outcome = work(&monitor);
            drop(hold);
            outcome
        }
    });
    let mut report = Report::new(phase, label, total);
    loop {
        tokio::select! {
            joined = &mut task => {
                return joined.unwrap_or_else(|error| {
                    Err(FbuildError::PackageError(format!("{phase} {label} failed: {error}")))
                });
            }
            () = tokio::time::sleep(timing.report_interval) => {
                report.publish(monitor.read_bytes());
            }
        }
    }
}

/// Turns byte counts into log lines.
struct Report<'a> {
    phase: InstallPhase,
    label: &'a str,
    total: u64,
    last_bytes: u64,
    last_at: Instant,
    standstill: bool,
}

impl<'a> Report<'a> {
    fn new(phase: InstallPhase, label: &'a str, total: u64) -> Self {
        Self {
            phase,
            label,
            total,
            last_bytes: 0,
            last_at: Instant::now(),
            standstill: false,
        }
    }

    /// Log what happened since the last report.
    ///
    /// The CLI's stall watchdog counts daemon log lines as life, so a
    /// standstill is logged once and then stays silent: a real hang must still
    /// run into the stall window (FastLED/fbuild#2646).
    fn publish(&mut self, bytes: u64) {
        let elapsed = self.last_at.elapsed();
        if bytes == self.last_bytes {
            if !self.standstill {
                self.standstill = true;
                tracing::warn!(
                    "{} {}: no progress for {:.0} s at {}",
                    self.phase,
                    self.label,
                    elapsed.as_secs_f64(),
                    self.position(bytes)
                );
            }
            return;
        }
        let rate = megabytes(bytes - self.last_bytes) / elapsed.as_secs_f64().max(0.001);
        let message = format!(
            "{} {}: {}, {rate:.1} MB/s",
            self.phase,
            self.label,
            self.position(bytes)
        );
        tracing::info!("{message}");
        install_status::publish_install_status(install_status::status(
            self.label,
            None::<String>,
            self.phase,
            InstallRole::Installer,
            message,
            None::<String>,
        ));
        self.last_bytes = bytes;
        self.last_at = Instant::now();
        self.standstill = false;
    }

    /// Position in the packed archive. Zip readers go back and forth, so the
    /// count is capped at the archive's size.
    fn position(&self, bytes: u64) -> String {
        let bytes = bytes.min(self.total);
        let percent = (bytes * 100).checked_div(self.total).unwrap_or(0);
        format!(
            "read {:.1} of {:.1} MB ({percent}%)",
            megabytes(bytes),
            megabytes(self.total)
        )
    }
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

#[cfg(test)]
#[path = "unpack_task_tests.rs"]
mod tests;
