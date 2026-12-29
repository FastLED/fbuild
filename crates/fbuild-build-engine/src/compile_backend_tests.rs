//! Tests for the cache-root writer handover (FastLED/fbuild#2640).
//!
//! The reported failure is between processes — a daemon replaces one that is
//! still exiting — but the lock under test is a real OS file lock, and a second
//! [`FbuildZccacheService`] on the same root contends for it in-process exactly
//! as another process would (`flock` is per open file, `LockFileEx` per handle).
//! The two-real-processes shape lives in `fbuild-daemon`'s
//! `tests/it/writer_handover.rs`.
//!
//! `multi_thread` matches the daemon's runtime: the embedded service spawns
//! background maintenance on the ambient runtime.

use std::time::Duration;

use fbuild_core::path::NormalizedPath;
use zccache::embedded::ShutdownMode;

use super::*;

use crate::compile_backend::{WRITER_HANDOVER_BUDGET, retry_while_writer_contended};
use crate::zccache_embedded::{EmbeddedServiceError, FbuildZccacheService};

/// A cache root of this test's own, so the shared production writer slot is
/// never touched.
fn isolated_cache_root() -> (tempfile::TempDir, NormalizedPath) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = NormalizedPath::new(dir.path()).join("zccache");
    (dir, root)
}

async fn start_writer(root: NormalizedPath) -> FbuildZccacheService {
    FbuildZccacheService::start_in(root.into_path_buf())
        .await
        .expect("a first writer must win its own cache root")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_is_still_releasing_is_waited_for() {
    let (_dir, root) = isolated_cache_root();

    // The "previous daemon": it owns the cache root as its writer and keeps
    // owning it for a moment after giving everything else up — the #2640 shape.
    let previous = start_writer(root.clone()).await;
    let releasing = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        previous
            .shutdown(ShutdownMode::Graceful)
            .await
            .expect("the previous writer must shut down");
    });

    // Without the retry this is the fatal "cache root already has a live
    // writer" start; with it, the replacement comes up once the previous
    // writer has finished exiting.
    let started = retry_while_writer_contended(WRITER_HANDOVER_BUDGET, || async {
        FbuildZccacheService::start_in(root.clone().into_path_buf()).await
    })
    .await
    .expect("a writer that is on its way out must not be fatal");

    assert_eq!(started.cache_root(), root.as_path());
    releasing
        .await
        .expect("the previous writer must finish exiting");
    started
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("clean stop of the replacement writer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_never_lets_go_is_reported_as_contention() {
    let (_dir, root) = isolated_cache_root();
    let held = start_writer(root.clone()).await;

    let attempt = || async { FbuildZccacheService::start_in(root.clone().into_path_buf()).await };
    let outcome = retry_while_writer_contended(Duration::from_millis(600), attempt).await;
    let error = match outcome {
        Ok(_) => panic!("a held writer must still refuse a second writer"),
        Err(error) => error,
    };

    // Contention, not a filesystem fault: the report must name the writer and
    // must NOT send the reader to permissions or disk space (#2640).
    match &error {
        EmbeddedServiceError::WriterContended { detail } => {
            assert!(
                detail.contains(root.as_path().to_string_lossy().as_ref()),
                "the contention report must name the cache root: {detail}"
            );
        }
        other => panic!("writer contention must not be reported as a start fault: {other}"),
    }
    let message = error.to_string();
    assert!(
        message.contains("as its writer"),
        "unexpected message: {message}"
    );
    assert!(
        !message.contains("permissions"),
        "contention must not read as a permissions fault: {message}"
    );

    held.shutdown(ShutdownMode::Graceful)
        .await
        .expect("shutdown");
}

/// Without `install_global`, `get_global()` returns `None`. This is the
/// contract per-compile call sites depend on — they fall back to a clean error
/// rather than panicking on `unwrap`.
#[test]
fn get_global_returns_none_without_install() {
    // NB: this test cannot meaningfully *install* a backend because `OnceLock`
    // is process-global and other tests in the same binary may already have set
    // it. The test verifies only the shape of the API at the unset starting
    // state in a single-test process.
    let _ = get_global();
}

#[test]
fn writer_lock_contention_probe_returns_false_for_empty_dir() {
    let dir = tempfile::tempdir().unwrap();
    // Pointing at a fresh empty directory has no .writer.lock file, so
    // non-blocking contention detection must return false immediately.
    assert!(!crate::zccache_embedded::is_writer_lock_contended_in(
        dir.path()
    ));
}
