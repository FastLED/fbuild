//! Wait for the previous daemon to let go of the zccache cache root
//! (FastLED/fbuild#2640).
//!
//! zccache lets one live process write to a cache root and refuses a second
//! one at once. An exiting daemon keeps that claim until its process is gone,
//! so a replacement that starts in this moment must wait for it.

use std::path::Path;
use std::time::{Duration, Instant};

use fbuild_core::file_lock::{FileLockMode, try_acquire};
use fbuild_core::path::NormalizedPath;

use crate::zccache_embedded::EmbeddedServiceError;

/// How long a starting daemon waits. An exiting one needs 250 ms at most; the
/// rest is for older daemons and busy machines. The same as the wait for
/// root ownership just before it.
pub(crate) const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);

/// The lock file zccache claims for the service rooted at `cache_root`.
pub fn lock_path(cache_root: &Path) -> NormalizedPath {
    let root = zccache::core::config::effective_cache_root_from_top_level(
        &cache_root.to_path_buf().into(),
    );
    NormalizedPath::new(root.as_path()).join(".writer.lock")
}

/// Return once no other process holds the writer lock of `cache_root`, or
/// [`EmbeddedServiceError::WriterBusy`] after `budget`.
pub(crate) async fn wait_until_free(
    cache_root: &Path,
    budget: Duration,
) -> Result<(), EmbeddedServiceError> {
    let lock = lock_path(cache_root);
    let started = Instant::now();
    let mut announced = false;
    loop {
        match try_acquire(&lock, FileLockMode::Exclusive) {
            Ok(None) => {}
            Ok(Some(_probe)) => {
                if announced {
                    tracing::info!(
                        waited_ms = started.elapsed().as_millis(),
                        "the previous daemon released the zccache cache root"
                    );
                }
                return Ok(());
            }
            // The service opens the same file and reports the reason better.
            Err(error) => {
                tracing::debug!(%error, lock = %lock.display(), "cannot probe the writer lock");
                return Ok(());
            }
        }
        // zccache writes its PID into the file when it takes the lock.
        let pid = std::fs::read_to_string(&lock)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if started.elapsed() >= budget {
            return Err(EmbeddedServiceError::WriterBusy {
                holder: pid.map_or_else(|| "unknown pid".to_string(), |pid| format!("pid {pid}")),
                waited_secs: budget.as_secs(),
                lock,
            });
        }
        if !announced {
            announced = true;
            tracing::info!(
                ?pid,
                lock = %lock.display(),
                "waiting for the previous daemon to release the zccache cache root"
            );
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zccache_embedded::FbuildZccacheService;
    use zccache::embedded::ShutdownMode;

    /// Uses a real service, so a new place or kind of lock in zccache fails
    /// here instead of turning the wait off unnoticed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waits_for_a_real_service_to_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("zccache");
        let old = FbuildZccacheService::start_in(root.clone()).await.unwrap();

        let error = wait_until_free(&root, Duration::from_millis(200))
            .await
            .unwrap_err()
            .to_string();
        let pid = format!("pid {}", std::process::id());
        assert!(error.contains(&pid), "{error}");
        assert!(error.contains("still in use by another process"), "{error}");
        assert!(error.contains(".writer.lock"), "{error}");

        let waiting = tokio::spawn({
            let root = root.clone();
            async move { wait_until_free(&root, Duration::from_secs(60)).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "the old service still writes");
        old.shutdown(ShutdownMode::Graceful).await.unwrap();
        waiting.await.unwrap().unwrap();
        FbuildZccacheService::start_in(root).await.unwrap();
    }

    #[tokio::test]
    async fn a_free_root_costs_no_wait() {
        let dir = tempfile::tempdir().unwrap();
        wait_until_free(&dir.path().join("zccache"), Duration::ZERO)
            .await
            .unwrap();
    }
}
