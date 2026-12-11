//! FastLED/fbuild#2391: embedded zccache honors `ZCCACHE_DURABILITY=none`
//! (and `FbuildZccacheService::set_checkpoint_sync`) so disposable CI caches
//! skip checkpoint fsync barriers while still draining pending writes cleanly.

use fbuild_build::zccache_embedded::{FbuildZccacheService, ZCCACHE_DURABILITY_ENV};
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

/// One test covering both default and `ZCCACHE_DURABILITY=none` so the
/// process-global env mutation stays serialized under `crate::ENV_LOCK`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_zccache_honors_zccache_durability_env() {
    let _env = crate::ENV_LOCK.lock().await;
    let _restore = RestoreEnv {
        key: ZCCACHE_DURABILITY_ENV,
        previous: std::env::var_os(ZCCACHE_DURABILITY_ENV),
    };

    // SAFETY: every test in this binary holds crate::ENV_LOCK for its entire
    // body, so no peer test observes the process-wide environment change.
    unsafe { std::env::remove_var(ZCCACHE_DURABILITY_ENV) };
    let default_dir = tempfile::TempDir::new().expect("default tempdir");
    let default_svc = FbuildZccacheService::start_in(default_dir.path().join("zccache"))
        .await
        .expect("default embedded service should start");
    assert!(
        default_svc.checkpoint_sync(),
        "checkpoint sync must default to enabled when {ZCCACHE_DURABILITY_ENV} is unset"
    );
    default_svc
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("default service shutdown");

    // SAFETY: same crate::ENV_LOCK guarantee.
    unsafe { std::env::set_var(ZCCACHE_DURABILITY_ENV, "none") };
    let ci_dir = tempfile::TempDir::new().expect("ci tempdir");
    let ci_svc = FbuildZccacheService::start_in(ci_dir.path().join("zccache"))
        .await
        .expect("embedded service with ZCCACHE_DURABILITY=none should start");
    assert!(
        !ci_svc.checkpoint_sync(),
        "{ZCCACHE_DURABILITY_ENV}=none must disable checkpoint fsync barriers"
    );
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
