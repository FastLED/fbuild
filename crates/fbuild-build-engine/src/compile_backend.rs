//! Process-wide handle to the embedded zccache compile backend.
//!
//! [FastLED/fbuild#789](https://github.com/FastLED/fbuild/issues/789)
//! Phase 4 stage 2 (#800): the embedded `ZccacheService` is now the
//! ONLY backend. The Phase-1-era `Wrapped` enum variant + the
//! `FBUILD_ZCCACHE_EMBEDDED` runtime env-var hatch + the
//! `--features embedded` Cargo gate are all deleted. `CompileBackend`
//! is now a `newtype` around `Arc<FbuildZccacheService>`.
//!
//! Per-compile call sites (`compile_source` and friends) live in
//! `fbuild-build` and don't have a handle to `DaemonContext`, so the
//! installed backend lives in a process-wide `OnceLock` set by the
//! daemon's `#[tokio::main]` before any compile fires. Reads
//! ([`get_global`]) are lock-free.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::zccache_embedded::{EmbeddedServiceError, FbuildZccacheService};

/// How long a starting daemon tolerates a cache root whose writer is still
/// releasing (FastLED/fbuild#2640).
///
/// A daemon that replaces an exiting one acquires the cache root as soon as the
/// old process gives root ownership up, but zccache's writer lock lives until
/// that process actually ends — up to the exit-flush budget plus the bounded
/// runtime teardown after it. Refusing to start inside that window costs the
/// caller a full respawn (~10 s) instead of a few hundred milliseconds. Sized
/// to cover the whole exit path with room for a loaded host.
pub const WRITER_HANDOVER_BUDGET: Duration = Duration::from_secs(5);

/// Poll interval while [`retry_while_writer_contended`] waits for that writer.
const WRITER_HANDOVER_POLL: Duration = Duration::from_millis(200);

/// The active embedded zccache backend.
///
/// Newtype around `Arc<FbuildZccacheService>` so the underlying
/// `ZccacheService` (which is itself wrapped in an `Arc` inside
/// `FbuildZccacheService`) is reference-counted across every clone
/// that lands on the per-compile call site.
#[derive(Clone)]
pub struct CompileBackend {
    service: Arc<FbuildZccacheService>,
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for CompileBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompileBackend")
            .field("cache_root", &self.service.cache_root())
            .finish()
    }
}

impl CompileBackend {
    /// Start the embedded zccache service and return a backend handle.
    ///
    /// Must be called from inside the daemon's tokio runtime — the
    /// embedded service's `start` is `async` and the runtime handle
    /// captured here is the one synchronous per-compile dispatches
    /// will later `block_on(...)` against.
    pub async fn start() -> Result<Self, crate::zccache_embedded::EmbeddedServiceError> {
        Ok(Self::from_service(FbuildZccacheService::start().await?))
    }

    /// Start, tolerating a cache root whose writer is a daemon on its way out
    /// (FastLED/fbuild#2640).
    ///
    /// This is the daemon's startup form of [`start`]: a replacement daemon
    /// reaches this point in the window between the outgoing process releasing
    /// root ownership and the outgoing process ending, where zccache's writer
    /// lock is still held by the exit flush. Waiting that out is the difference
    /// between a 200 ms handover and a failed start plus a respawn.
    pub async fn start_with_writer_retry(
        budget: Duration,
    ) -> Result<Self, crate::zccache_embedded::EmbeddedServiceError> {
        Ok(Self::from_service(
            retry_while_writer_contended(budget, FbuildZccacheService::start).await?,
        ))
    }

    /// Wrap a started service and log readiness.
    fn from_service(service: FbuildZccacheService) -> Self {
        tracing::info!(
            "zccache backend ready (embedded, cache_root={})",
            service.cache_root().display()
        );
        Self {
            service: Arc::new(service),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// Handle to the embedded service. Cheap to clone (Arc).
    pub fn service(&self) -> &Arc<FbuildZccacheService> {
        &self.service
    }

    /// Tokio runtime handle suitable for `Handle::block_on(...)`.
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }
}

/// Await `attempt` until it stops reporting a contested cache root.
///
/// Retries ONLY [`EmbeddedServiceError::WriterContended`]
/// (FastLED/fbuild#2640): a genuine filesystem fault must surface at once
/// instead of being hammered for the whole budget. The last contention error is
/// returned once `budget` is spent, so the caller still reports the writer that
/// never let go.
pub async fn retry_while_writer_contended<F, Fut>(
    budget: Duration,
    attempt: F,
) -> Result<FbuildZccacheService, EmbeddedServiceError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<FbuildZccacheService, EmbeddedServiceError>>,
{
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let outcome = attempt().await;
        match outcome {
            Err(EmbeddedServiceError::WriterContended { .. }) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return outcome;
                }
                tokio::time::sleep(remaining.min(WRITER_HANDOVER_POLL)).await;
            }
            outcome => return outcome,
        }
    }
}

static GLOBAL: OnceLock<CompileBackend> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
enum BackendInitState {
    Pending,
    Ready,
    Failed(String),
}

static BACKEND_STATE: OnceLock<tokio::sync::watch::Receiver<BackendInitState>> = OnceLock::new();

#[cfg(test)]
#[path = "compile_backend_tests.rs"]
mod tests;

/// Install the process-wide compile backend.
///
/// Idempotent on second-call (the second invocation logs a warning
/// and is otherwise a no-op). Tests that need to exercise multiple
/// services in one process should pass the constructed
/// `FbuildZccacheService` directly to the code under test rather
/// than going through the global.
pub fn install_global(backend: CompileBackend) {
    if GLOBAL.get().is_some() {
        tracing::warn!(
            "compile_backend::install_global called more than once; second call ignored"
        );
        return;
    }
    // Lazy `get_or_init` rather than `OnceLock::set`: installation is
    // idempotent and an already-populated global is the documented outcome,
    // not a silently ignored `set` result (FastLED/fbuild#840, lint
    // `require_oncelock_install_before_use`).
    GLOBAL.get_or_init(|| backend);
}

/// Start the embedded zccache compile backend asynchronously on the daemon's
/// tokio runtime so daemon HTTP startup completes in < 0.2 s while `metadata.bin`
/// loads in the background (FastLED/fbuild#2727).
///
/// Non-compile RPCs (`health`, `port scan`, `link`, cached deploys, LDF/PCH
/// preparation) proceed immediately; the first actual compilation awaits
/// readiness via [`wait_global`]. If initialization fails, `shutdown_tx` (when
/// provided) is signaled so the daemon exits cleanly instead of serving
/// `/health` forever with a broken compile backend.
pub fn start_global_background(
    budget: Duration,
    shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
) {
    if GLOBAL.get().is_some() || BACKEND_STATE.get().is_some() {
        return;
    }
    let (tx, rx) = tokio::sync::watch::channel(BackendInitState::Pending);
    let mut won = false;
    BACKEND_STATE.get_or_init(|| {
        won = true;
        rx
    });
    if !won {
        return;
    }
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        match CompileBackend::start_with_writer_retry(budget).await {
            Ok(backend) => {
                install_global(backend);
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis(),
                    "zccache background startup finished"
                );
                let _ = tx.send(BackendInitState::Ready);
            }
            Err(err) => {
                tracing::error!("zccache background startup failed: {err}");
                let _ = tx.send(BackendInitState::Failed(err.to_string()));
                if let Some(shutdown) = shutdown_tx {
                    let _ = shutdown.send(true);
                }
            }
        }
    });
}

/// Read the process-wide compile backend, if already initialized.
pub fn get_global() -> Option<&'static CompileBackend> {
    GLOBAL.get()
}

/// Await the process-wide compile backend (instant atomic read once ready, or
/// waits for [`start_global_background`] to finish loading `metadata.bin`).
pub async fn wait_global() -> fbuild_core::Result<&'static CompileBackend> {
    if let Some(backend) = GLOBAL.get() {
        return Ok(backend);
    }
    if let Some(rx) = BACKEND_STATE.get() {
        let mut rx = rx.clone();
        loop {
            let state = rx.borrow().clone();
            match state {
                BackendInitState::Ready => {
                    if let Some(backend) = GLOBAL.get() {
                        return Ok(backend);
                    }
                    return Err(fbuild_core::FbuildError::BuildFailed(
                        "compile_backend reported Ready without installing global".to_string(),
                    ));
                }
                BackendInitState::Failed(msg) => {
                    return Err(fbuild_core::FbuildError::BuildFailed(format!(
                        "zccache compile backend failed to start: {msg}"
                    )));
                }
                BackendInitState::Pending => {
                    if rx.changed().await.is_err() {
                        return Err(fbuild_core::FbuildError::BuildFailed(
                            "zccache background startup task terminated unexpectedly".to_string(),
                        ));
                    }
                }
            }
        }
    }
    Err(fbuild_core::FbuildError::BuildFailed(
        "compile_backend not installed — fbuild-daemon must call \
         compile_backend::install_global at startup before any compile \
         fires (FastLED/fbuild#800)"
            .to_string(),
    ))
}

/// Routes library-TU compiles through the in-process embedded zccache service
/// (FastLED/fbuild#986) so they are cached like sketch/core compiles. Injected
/// into `fbuild_packages`' library compiler as a trait object, since that crate
/// cannot depend on `fbuild-build`.
pub struct EmbeddedLibBackend;

#[async_trait::async_trait]
impl fbuild_packages::library::library_compiler::LibCompileBackend for EmbeddedLibBackend {
    async fn compile(
        &self,
        compiler: &std::path::Path,
        args: Vec<String>,
        cwd: fbuild_core::path::NormalizedPath,
        env: Vec<(String, String)>,
    ) -> fbuild_core::Result<fbuild_packages::library::library_compiler::LibCompileOutcome> {
        let global = wait_global().await?;
        let svc = global.service();
        let compile_fut = svc.compile(compiler, args, cwd.into_path_buf(), env);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(300), compile_fut)
            .await
            .map_err(|_| {
                fbuild_core::FbuildError::BuildFailed(
                    "embedded library compile timed out after 300s".to_string(),
                )
            })?
            .map_err(|e| {
                fbuild_core::FbuildError::BuildFailed(format!(
                    "embedded library compile failed: {e}"
                ))
            })?;
        Ok(
            fbuild_packages::library::library_compiler::LibCompileOutcome {
                exit_code: outcome.exit_code,
                stdout: outcome.stdout,
                stderr: outcome.stderr,
            },
        )
    }
}
