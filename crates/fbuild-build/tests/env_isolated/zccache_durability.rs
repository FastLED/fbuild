//! FastLED/fbuild#2391 / #2392: embedded zccache honors `ZCCACHE_DURABILITY=none`
//! and `FBUILD_ZCCACHE_DURABILITY` (and `FbuildZccacheService::set_checkpoint_sync`)
//! so disposable CI caches skip checkpoint fsync barriers while still draining
//! pending writes cleanly.

use fbuild_build::zccache_embedded::{
    FBUILD_ZCCACHE_DURABILITY_ENV, FbuildZccacheService, ZCCACHE_DURABILITY_ENV,
};
use zccache::embedded::ShutdownMode;

struct RestoreEnv {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        // SAFETY: held while crate::ENV_LOCK is locked by the enclosing test.
        match self.previous.take() {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

/// Both spellings are restored per test so the process-global environment
/// mutation stays serialized under `crate::ENV_LOCK`.
fn restore(key: &'static str) -> RestoreEnv {
    RestoreEnv {
        key,
        previous: std::env::var_os(key),
    }
}

async fn start_and_checkpoint_sync() -> bool {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let svc = FbuildZccacheService::start_in(dir.path().join("zccache"))
        .await
        .expect("embedded service should start");
    let checkpoint_sync = svc.checkpoint_sync();
    svc.shutdown(ShutdownMode::Graceful)
        .await
        .expect("service shutdown");
    checkpoint_sync
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_zccache_honors_zccache_durability_env() {
    let _env = crate::ENV_LOCK.lock().await;
    let _restore_zccache = restore(ZCCACHE_DURABILITY_ENV);
    let _restore_fbuild = restore(FBUILD_ZCCACHE_DURABILITY_ENV);

    // SAFETY: every test in this binary holds crate::ENV_LOCK for its entire
    // body, so no peer test observes the process-wide environment change.
    unsafe { std::env::remove_var(ZCCACHE_DURABILITY_ENV) };
    unsafe { std::env::remove_var(FBUILD_ZCCACHE_DURABILITY_ENV) };
    assert!(
        start_and_checkpoint_sync().await,
        "checkpoint sync must default to enabled when neither durability var is set"
    );

    // SAFETY: same crate::ENV_LOCK guarantee.
    unsafe { std::env::set_var(ZCCACHE_DURABILITY_ENV, "none") };
    assert!(
        !start_and_checkpoint_sync().await,
        "{ZCCACHE_DURABILITY_ENV}=none must disable checkpoint fsync barriers"
    );

    // fbuild's spelling survives the CLI's scrubbed daemon spawn (#2392).
    unsafe { std::env::remove_var(ZCCACHE_DURABILITY_ENV) };
    unsafe { std::env::set_var(FBUILD_ZCCACHE_DURABILITY_ENV, "none") };
    assert!(
        !start_and_checkpoint_sync().await,
        "{FBUILD_ZCCACHE_DURABILITY_ENV}=none must disable checkpoint fsync barriers"
    );

    // An explicit ZCCACHE_* value outranks fbuild's spelling, matching the
    // compile-cap precedence.
    unsafe { std::env::set_var(ZCCACHE_DURABILITY_ENV, "checkpoint") };
    assert!(
        start_and_checkpoint_sync().await,
        "{ZCCACHE_DURABILITY_ENV}=checkpoint must outrank {FBUILD_ZCCACHE_DURABILITY_ENV}=none"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_zccache_flushes_with_checkpoint_sync_disabled() {
    let _env = crate::ENV_LOCK.lock().await;
    let _restore_zccache = restore(ZCCACHE_DURABILITY_ENV);
    let _restore_fbuild = restore(FBUILD_ZCCACHE_DURABILITY_ENV);

    // SAFETY: same crate::ENV_LOCK guarantee.
    unsafe { std::env::remove_var(FBUILD_ZCCACHE_DURABILITY_ENV) };
    unsafe { std::env::set_var(ZCCACHE_DURABILITY_ENV, "none") };
    let dir = tempfile::TempDir::new().expect("ci tempdir");
    let ci_svc = FbuildZccacheService::start_in(dir.path().join("zccache"))
        .await
        .expect("embedded service with ZCCACHE_DURABILITY=none should start");
    ci_svc
        .flush()
        .await
        .expect("flush with checkpoint_sync=false must still succeed");
    ci_svc.set_checkpoint_sync(true);
    assert!(
        ci_svc.checkpoint_sync(),
        "explicit set_checkpoint_sync(true) must re-enable checkpoint sync"
    );
    ci_svc
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("ci service shutdown");
}
