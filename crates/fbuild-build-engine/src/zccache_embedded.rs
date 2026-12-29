//! Embedded zccache service.
//!
//! Hosts the upstream `zccache::embedded::ZccacheService` inside
//! `fbuild-daemon`'s tokio runtime. Every per-TU compile and every
//! fingerprint check dispatches through this module — there is no
//! wrapper-binary fallback as of
//! [FastLED/fbuild#800](https://github.com/FastLED/fbuild/issues/800)
//! (Phase 4 stage 2 of #789).
//!
//! ## Design constraint: daemon-only
//!
//! The embedded `ZccacheService` lives **inside the long-lived
//! fbuild-daemon process and nowhere else**. Transient processes
//! (CLI invocations, in-process diagnostic subcommands) do not pay
//! `ZccacheService::start` cost — the daemon owns the service and
//! every compile flows through the daemon's HTTP API.
//!
//! ## Tokio runtime sharing
//!
//! `ZccacheConfig::runtime.handle` is left `None`. `ZccacheService::
//! start` is `async`, so the persistent background tasks it spawns
//! via `tokio::spawn` land on the **ambient** runtime — which is
//! the daemon's. Single-runtime attach for tokio-console therefore
//! works without explicit handle plumbing. The explicit-handle path
//! ([zccache#922](https://github.com/zackees/zccache/issues/922))
//! is an optional future refinement.
//!
//! ## Identity defaults
//!
//! Constructed via `HostIdentity::default_for_product("fbuild")`,
//! which hashes the current exe path so two fbuild installs at
//! different paths get distinct cache identities while an
//! upgrade-in-place keeps cache continuity. See zccache#925 for the
//! identity contract.
//!
//! ## Cache root
//!
//! `<fbuild_root>/zccache/` (i.e. `~/.fbuild/<mode>/zccache/`).
//! Created if missing during [`FbuildZccacheService::start`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use zccache::audit::{AuditContext, AuditId, AuditMode};
use zccache::embedded::{
    AuditConfig, CompileRequest as ZccacheCompileRequest, CompileResponse, DetailedFlushReport,
    EmbeddedError, FlushStepOutcome, HostIdentity, RuntimeHooks, ServiceLimits, ShutdownMode,
    ZccacheConfig, ZccacheService,
};
use zccache::fingerprint::{TwoLayerCache, decision::CacheDecision, scan::walk_files};

/// fbuild-side handle around a started [`ZccacheService`].
///
/// Cheap to clone — the underlying `ZccacheService` is wrapped in an
/// `Arc`, so cloning is reference-counting only.
pub struct FbuildZccacheService {
    inner: Arc<ZccacheService>,
    identity: HostIdentity,
    cache_root: PathBuf,
}

/// Errors raised while starting / flushing / shutting the embedded
/// service. Wraps upstream errors as plain strings so callers outside
/// this module don't need to import any `zccache::*` types.
#[derive(Debug, thiserror::Error)]
pub enum EmbeddedServiceError {
    #[error("zccache embedded start failed: {0}")]
    Start(String),
    #[error("zccache embedded flush failed: {0}")]
    Flush(String),
    #[error("zccache embedded shutdown failed: {0}")]
    Shutdown(String),
    /// Per-compile dispatch (Phase 2 / #791) — the underlying
    /// `ZccacheService::compile` failed. Surfaced so the
    /// `compile_source` call site can log a warning and fall back to
    /// the wrapper path.
    #[error("zccache embedded compile failed: {0}")]
    Compile(String),
    #[error("io while preparing zccache cache root: {0}")]
    Io(#[from] std::io::Error),
    /// Another process still holds the cache root as its writer
    /// (FastLED/fbuild#2640). Distinct from [`Start`]: the root itself is
    /// healthy — a daemon of any version is still flushing on its way out, or
    /// genuinely running and sharing the root. Retryable, and never the
    /// permissions/disk fault [`Start`] implies.
    #[error("another live daemon holds the cache root as its writer: {detail}")]
    WriterContended { detail: String },
}

/// Sentence upstream zccache's cache-root writer lock writes when it refuses a
/// second writer (`zccache-core/src/cache_root_lock.rs`, at the exact `zccache`
/// rev the workspace pins).
///
/// zccache flattens that refusal into `EmbeddedError::Start(String)` before
/// fbuild sees it, so the sentence is the only surviving evidence of the
/// `ErrorKind::WouldBlock` it was raised from. Matching it is what tells a
/// handover ([`EmbeddedServiceError::WriterContended`]) from a genuine start
/// fault ([`EmbeddedServiceError::Start`]).
pub const WRITER_CONTENTION_MARKER: &str = "already holds this cache root as its writer";

impl EmbeddedServiceError {
    /// Classify an upstream start failure.
    ///
    /// Only writer contention is retryable; everything else is a real fault
    /// and must surface at once (FastLED/fbuild#2640).
    fn classify_start(error: EmbeddedError) -> Self {
        match &error {
            EmbeddedError::Start(detail) if detail.contains(WRITER_CONTENTION_MARKER) => {
                Self::WriterContended {
                    detail: detail.clone(),
                }
            }
            other => Self::Start(other.to_string()),
        }
    }
}

/// One deferred-write drain phase, as reported by
/// [`FbuildZccacheService::flush_detailed`].
///
/// `outcome` keeps upstream's three-valued vocabulary as a plain string
/// (`completed` / `failed: <error>` / `timed_out`) so callers outside this
/// module never import a `zccache::*` type.
#[derive(Debug, Clone)]
pub struct FlushStepTelemetry {
    pub step: String,
    pub outcome: String,
    /// Wall-clock milliseconds spent in this step.
    pub elapsed_ms: u64,
}

/// Per-phase telemetry for one deferred-write drain
/// ([`FbuildZccacheService::flush_detailed`], FastLED/fbuild#2392).
///
/// The upstream `DetailedFlushReport` is reduced here to a fbuild-owned
/// shape, matching the [`EmbeddedServiceError`] convention of wrapping
/// upstream types.
#[derive(Debug, Clone)]
pub struct FlushTelemetry {
    /// Every queued artifact/metadata write drained.
    pub pending_writes_drained: bool,
    /// The depgraph/index writer drained.
    pub index_writer_drained: bool,
    /// Named persistence steps in the order the service ran them.
    pub steps: Vec<FlushStepTelemetry>,
    pub artifact_entries: u64,
    pub metadata_entries: u64,
}

impl FlushTelemetry {
    /// `true` only when every queued write, index update, and persistence
    /// step completed — the upstream `DetailedFlushReport::is_complete` rule.
    pub fn is_complete(&self) -> bool {
        self.pending_writes_drained
            && self.index_writer_drained
            && self.steps.iter().all(|step| step.outcome == "completed")
    }

    /// Total wall time across the reported persistence steps.
    pub fn steps_elapsed_ms(&self) -> u64 {
        self.steps.iter().map(|step| step.elapsed_ms).sum()
    }

    fn from_report(report: DetailedFlushReport) -> Self {
        Self {
            pending_writes_drained: report.pending_writes_drained,
            index_writer_drained: report.index_writer_drained,
            steps: report
                .steps
                .into_iter()
                .map(|step| FlushStepTelemetry {
                    step: step.step,
                    outcome: match step.outcome {
                        FlushStepOutcome::Completed => "completed".to_string(),
                        FlushStepOutcome::Failed(error) => format!("failed: {error}"),
                        FlushStepOutcome::TimedOut => "timed_out".to_string(),
                    },
                    elapsed_ms: step.elapsed_ms,
                })
                .collect(),
            artifact_entries: report.artifact_entries,
            metadata_entries: report.metadata_entries,
        }
    }
}

/// Per-compile outcome surfaced to fbuild's wrapper-mode call sites
/// (Phase 2 / #791). Mirrors the shape of `CompileResult` field-by-
/// field minus the path/object metadata that's not zccache-owned.
#[derive(Debug, Clone)]
pub struct EmbeddedCompileOutcome {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub cached: bool,
}

/// zccache's process-wide cap on concurrently running compilers. It is read
/// once, when the embedded service starts.
pub const ZCCACHE_MAX_PARALLEL_COMPILES_ENV: &str = "ZCCACHE_MAX_PARALLEL_COMPILES";

/// fbuild's spelling of that cap. `FBUILD_*` variables survive the scrubbed
/// environment the CLI spawns the daemon with; `ZCCACHE_*` ones do not.
pub const FBUILD_MAX_PARALLEL_COMPILES_ENV: &str = "FBUILD_MAX_PARALLEL_COMPILES";

/// Value to export as [`ZCCACHE_MAX_PARALLEL_COMPILES_ENV`] before the
/// embedded service starts, or `None` to leave an explicit value alone.
///
/// Unset, zccache caps compiles at `cores - 1` unless it sees a CI marker,
/// and the daemon's scrubbed environment never carries one — so every build,
/// CI included, left a core idle (3 of 4 on a GitHub runner). The cap is the
/// one global governor across concurrent builds; it defaults to every core
/// because zccache already runs compiles at low priority on interactive hosts.
pub fn compile_cap_env_value(
    zccache_value: Option<&str>,
    fbuild_value: Option<&str>,
    cores: usize,
) -> Option<String> {
    if zccache_value.is_some() {
        return None;
    }
    let requested = fbuild_value
        .map(str::trim)
        .filter(|value| value.eq_ignore_ascii_case("unlimited") || value.parse::<usize>().is_ok());
    Some(requested.map_or_else(|| cores.max(1).to_string(), str::to_string))
}

/// zccache's own spelling of the cache-hit delivery override.
pub const ZCCACHE_MODE_ENV: &str = "ZCCACHE_MODE";

/// zccache's own spelling of the checkpoint durability override (`"none"`
/// skips checkpoint fsync barriers on disposable CI caches — FastLED/fbuild#2391).
pub const ZCCACHE_DURABILITY_ENV: &str = "ZCCACHE_DURABILITY";

/// fbuild's spelling of that override. `FBUILD_*` variables survive the
/// scrubbed environment the CLI spawns the daemon with (FastLED/fbuild#2392).
pub const FBUILD_ZCCACHE_DURABILITY_ENV: &str = "FBUILD_ZCCACHE_DURABILITY";

/// Checkpoint-sync value to apply to the embedded service, or `None` to leave
/// zccache's own resolution alone (FastLED/fbuild#2392).
///
/// Precedence mirrors the compile cap: an explicit `ZCCACHE_DURABILITY` is
/// respected as-is because zccache itself consumes it when the service starts;
/// only the `FBUILD_ZCCACHE_DURABILITY` spelling needs applying here. Unset
/// (or empty) keeps zccache's default, `checkpoint`.
pub fn checkpoint_sync_for(
    zccache_value: Option<&str>,
    fbuild_value: Option<&str>,
) -> Option<bool> {
    if zccache_value.is_some_and(|value| !value.trim().is_empty()) {
        return None;
    }
    fbuild_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| zccache::core::durability::checkpoint_sync_for(Some(value)))
}

/// Delivery mode to set on the embedded service, or `None` to leave zccache's
/// default alone (FastLED/fbuild#1565).
///
/// zccache 1.15.0 makes `AUTO` reflink-else-copy and never hardlink, which
/// turns every warm hit on ext4/NTFS into a full copy. fbuild owns every build
/// of the directories it caches into, so it can pick the fastest tier the
/// volume supports itself. An explicit `ZCCACHE_MODE` is always respected.
pub fn materialization_mode_for(
    explicit: Option<&str>,
    reflink_ok: bool,
    hardlink_ok: bool,
) -> Option<zccache::embedded::MaterializationMode> {
    use zccache::embedded::MaterializationMode;
    if explicit.is_some_and(|value| !value.trim().is_empty()) {
        return None;
    }
    Some(if reflink_ok {
        MaterializationMode::Reflink
    } else if hardlink_ok {
        MaterializationMode::Link
    } else {
        MaterializationMode::Copy
    })
}

/// Probe once whether `dir`'s volume supports reflinks and hardlinks.
fn probe_delivery_tiers(dir: &Path) -> (bool, bool) {
    let probe = dir.join(format!(".delivery-probe-{}", std::process::id()));
    let (src, reflinked, linked) = (
        probe.with_extension("src"),
        probe.with_extension("reflink"),
        probe.with_extension("link"),
    );
    let result = if std::fs::write(&src, b"probe").is_ok() {
        (
            reflink_copy::reflink(&src, &reflinked).is_ok(),
            std::fs::hard_link(&src, &linked).is_ok(),
        )
    } else {
        (false, false)
    };
    for path in [&src, &reflinked, &linked] {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Apply `FBUILD_ZCCACHE_DURABILITY` to a freshly started service, leaving an
/// explicit `ZCCACHE_DURABILITY` alone (see [`checkpoint_sync_for`]).
fn apply_checkpoint_durability_override(svc: &ZccacheService) {
    let Some(checkpoint_sync) = checkpoint_sync_for(
        std::env::var(ZCCACHE_DURABILITY_ENV).ok().as_deref(),
        std::env::var(FBUILD_ZCCACHE_DURABILITY_ENV).ok().as_deref(),
    ) else {
        return;
    };
    tracing::info!(
        checkpoint_sync,
        %FBUILD_ZCCACHE_DURABILITY_ENV,
        "zccache: applying fbuild checkpoint durability override"
    );
    svc.set_checkpoint_sync(checkpoint_sync);
}

/// zccache's compile future, boxed and type-erased.
///
/// Proving this deeply nested future `Send` passes rustc's default recursion
/// limit, which becomes a hard error (rust-lang/rust#159228). Only this crate
/// raises the limit, so only this crate may do the proof. Optimized builds
/// instantiate the async callers in other crates; `inline(never)` keeps the
/// conversion itself here. Only optimized builds show the difference.
#[inline(never)]
fn erased_compile(
    service: &ZccacheService,
    request: ZccacheCompileRequest,
) -> Pin<Box<dyn Future<Output = Result<CompileResponse, EmbeddedError>> + Send + '_>> {
    Box::pin(service.compile(request))
}

/// Non-blocking probe for whether another process currently holds zccache's
/// cache-root `.writer.lock` (FastLED/fbuild#2727, #2640).
///
/// Lets `fbuild-daemon` keep the synchronous `"compile_backend"` startup-gate
/// phase during a genuine daemon handover while launching cold startups
/// asynchronously in the background (< 0.2 s readiness).
pub fn is_writer_lock_contended() -> bool {
    let root = std::env::var_os("FBUILD_ZCCACHE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| fbuild_paths::get_fbuild_root().join("zccache"));
    is_writer_lock_contended_in(&root)
}

fn is_lock_file_contended(lock_path: &Path) -> bool {
    if !lock_path.is_file() {
        return false;
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
    {
        Ok(file) => file,
        Err(err) => {
            return matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::PermissionDenied
            ) || err.raw_os_error() == Some(32);
        }
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

pub(crate) fn is_writer_lock_contended_in(root: &Path) -> bool {
    if is_lock_file_contended(&root.join(".writer.lock")) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        if is_lock_file_contended(&entry.path().join(".writer.lock")) {
            return true;
        }
    }
    false
}

impl FbuildZccacheService {
    /// Start the embedded service on the caller's tokio runtime.
    ///
    /// Root resolution, in precedence order:
    ///
    /// 1. `FBUILD_ZCCACHE_ROOT`, used verbatim when set. This mirrors
    ///    `fbuild_paths`' own `FBUILD_CACHE_DIR` escape hatch and lets a
    ///    test harness isolate the embedded cache instead of contending
    ///    with the shared prod writer slot — FastLED/fbuild#1346, #1347.
    /// 2. `fbuild_paths::get_fbuild_root().join("zccache")`, i.e.
    ///    `~/.fbuild/<mode>/zccache/`, the production default.
    ///
    /// Idempotent only at the file-system level — `create_dir_all`
    /// on the cache root is safe under concurrent callers. Two
    /// concurrent `start()` calls would each spawn an
    /// independent `ZccacheService` with the same identity; the
    /// daemon's startup path is single-threaded so this is not
    /// exercised today.
    pub async fn start() -> Result<Self, EmbeddedServiceError> {
        // Escape hatch mirroring fbuild_paths' `FBUILD_CACHE_DIR`: point
        // the embedded service at an alternate root. Test harnesses use
        // this to avoid contending with (or polluting) the shared prod
        // writer slot — FastLED/fbuild#1346, #1347.
        if let Some(root) = std::env::var_os("FBUILD_ZCCACHE_ROOT") {
            return Self::start_in(PathBuf::from(root)).await;
        }
        Self::start_in(fbuild_paths::get_fbuild_root().join("zccache")).await
    }

    /// Start with an explicit cache root.
    ///
    /// The root is used exactly as given — neither
    /// `FBUILD_ZCCACHE_ROOT` nor `fbuild_paths` is consulted here.
    /// Production callers should use [`Self::start`], which applies
    /// that precedence chain. This entry point exists so the smoke test
    /// (`tests/zccache_embedded_smoke.rs`) can point at a per-test
    /// tempdir and not contaminate the user's real
    /// `~/.fbuild/<mode>/zccache/`. Phase 2 (#791) may also use this
    /// to host multiple service instances per integration test.
    pub async fn start_in(cache_root: PathBuf) -> Result<Self, EmbeddedServiceError> {
        std::fs::create_dir_all(&cache_root)?;
        let identity = HostIdentity::default_for_product("fbuild");

        // zccache#926: `AuditConfig::default()` ships `mode = Normal`
        // + `output_root = None`, which the strict-validation pass
        // rejects ("audit sink requires output_root when mode > Off").
        // fbuild does not consume zccache audit events today, so set
        // mode = Off explicitly. The daemon's own tracing layer
        // captures everything fbuild cares about.
        let audit = AuditConfig {
            mode: AuditMode::Off,
            ..AuditConfig::default()
        };
        let cfg = ZccacheConfig {
            host: identity.clone(),
            cache_root: cache_root.clone().into(),
            audit,
            limits: ServiceLimits::default(),
            runtime: RuntimeHooks {
                service_name: Some("fbuild-daemon".into()),
                // Leave None for Phase 1; tasks land on the ambient
                // runtime which is the daemon's. zccache#922 follow-up
                // adds explicit handle plumbing.
                handle: None,
            },
            // Leave None — the daemon's existing shutdown signal
            // races completion in fbuild's own code; the embedded
            // service doesn't need its own cancellation token for
            // Phase 1.
            cancellation: None,
        };

        let svc = ZccacheService::start(cfg)
            .await
            .map_err(EmbeddedServiceError::classify_start)?;
        let (reflink_ok, hardlink_ok) = probe_delivery_tiers(&cache_root);
        if let Some(mode) = materialization_mode_for(
            std::env::var(ZCCACHE_MODE_ENV).ok().as_deref(),
            reflink_ok,
            hardlink_ok,
        ) {
            tracing::info!(%mode, reflink_ok, hardlink_ok, "zccache: explicit hit-delivery mode");
            svc.set_materialization_mode(Some(mode));
        }
        apply_checkpoint_durability_override(&svc);
        if !svc.checkpoint_sync() {
            tracing::info!(
                "zccache: checkpoint fsync barriers disabled ({ZCCACHE_DURABILITY_ENV}=none)"
            );
        }
        Ok(Self {
            inner: Arc::new(svc),
            identity,
            cache_root,
        })
    }

    /// Resolved on-disk cache root for this service.
    pub fn cache_root(&self) -> &std::path::Path {
        &self.cache_root
    }

    /// Stable host identity used to derive cache keys.
    pub fn identity(&self) -> &HostIdentity {
        &self.identity
    }

    /// Whether periodic and shutdown cache checkpoints fsync to disk.
    ///
    /// Initialized from `ZCCACHE_DURABILITY` when the embedded service starts
    /// (`false` under `ZCCACHE_DURABILITY=none`, `true` otherwise).
    pub fn checkpoint_sync(&self) -> bool {
        self.inner.checkpoint_sync()
    }

    /// Enable or disable checkpoint fsync barriers on the embedded service
    /// (FastLED/fbuild#2391).
    pub fn set_checkpoint_sync(&self, enabled: bool) {
        self.inner.set_checkpoint_sync(enabled);
    }

    /// Internal handle to the underlying `ZccacheService` for the
    /// sync-from-blocking call path. Phase 2 (#791) only — the field
    /// itself is private.
    pub(crate) fn inner(&self) -> &Arc<ZccacheService> {
        &self.inner
    }

    /// Async per-compile dispatch (FastLED/fbuild#820, Phase B of #813).
    ///
    /// Builds a [`ZccacheCompileRequest`] and awaits the underlying
    /// [`ZccacheService::compile`] directly. Replaces `compile_blocking`
    /// on the hot path now that `compile_source` and the `Compiler`
    /// trait are fully `async fn`. No `block_on` — the call happens on
    /// whatever tokio task the orchestrator is already running on.
    ///
    /// `env` is forwarded as a `Vec<(String, String)>` — zccache's
    /// embedded API takes the same shape. fbuild does NOT inherit
    /// caller env here; the call site must pass exactly the env vars
    /// the compile needs (typically the empty vec — gcc reads no env
    /// fbuild cares about for caching).
    pub async fn compile(
        &self,
        compiler: &Path,
        args: Vec<String>,
        cwd: PathBuf,
        mut env: Vec<(String, String)>,
    ) -> Result<EmbeddedCompileOutcome, EmbeddedServiceError> {
        fbuild_core::platform::ape::add_environment_overrides(&mut env, compiler, &cwd);
        let req = ZccacheCompileRequest {
            audit: default_audit_context(),
            compiler: compiler.into(),
            args,
            cwd: cwd.into(),
            env,
            stdin: Vec::new(),
        };
        let resp = erased_compile(&self.inner, req)
            .await
            .map_err(|e| EmbeddedServiceError::Compile(e.to_string()))?;
        Ok(EmbeddedCompileOutcome {
            exit_code: resp.exit_code,
            stdout: resp.stdout,
            stderr: resp.stderr,
            cached: resp.cached,
        })
    }

    /// Deprecated sync wrapper around [`Self::compile`]. Retained
    /// transiently for any out-of-tree caller that hasn't migrated to
    /// the async path. `compile_source` no longer routes through this.
    #[deprecated(
        since = "0.2.0",
        note = "FastLED/fbuild#820: use the async `compile` method directly; \
                the build pipeline is fully async as of #813 Phase B"
    )]
    pub fn compile_blocking(
        &self,
        runtime: &tokio::runtime::Handle,
        compiler: &Path,
        args: Vec<String>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    ) -> Result<EmbeddedCompileOutcome, EmbeddedServiceError> {
        let svc = self.clone_handle();
        runtime.block_on(async move { svc.compile(compiler, args, cwd, env).await })
    }

    /// Cheap clone of the service handle (Arc bump) for the deprecated
    /// `compile_blocking` shim. Kept private to discourage direct use.
    fn clone_handle(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            identity: self.identity.clone(),
            cache_root: self.cache_root.clone(),
        }
    }

    /// Drain pending writes. Useful at end-of-session boundaries.
    pub async fn flush(&self) -> Result<(), EmbeddedServiceError> {
        self.inner
            .flush()
            .await
            .map(|_| ())
            .map_err(|e| EmbeddedServiceError::Flush(e.to_string()))
    }

    /// Drain pending writes and report every durability phase
    /// (`ZccacheService::flush_detailed`, upstream forge-ci/zccache#2341 /
    /// #2348). FastLED/fbuild#2392: the daemon's exit path logs one line per
    /// phase so a deferred writeback that missed the
    /// `EXIT_FLUSH_BUDGET` names the step instead of only "flush timed out".
    pub async fn flush_detailed(&self) -> Result<FlushTelemetry, EmbeddedServiceError> {
        self.inner
            .flush_detailed()
            .await
            .map(FlushTelemetry::from_report)
            .map_err(|e| EmbeddedServiceError::Flush(e.to_string()))
    }

    /// Suppress dead-code warnings under the embedded-feature build
    /// for the (intentionally currently-unused) `inner` accessor. The
    /// helper exists for Phase 3+ callers that need direct
    /// `ZccacheService` access (e.g. the fingerprint API in #792).
    #[doc(hidden)]
    #[allow(dead_code)]
    fn _keep_inner_alive(&self) -> &Arc<ZccacheService> {
        self.inner()
    }

    /// Graceful shutdown. Called from the daemon's normal exit path.
    ///
    /// If other clones of the underlying `Arc<ZccacheService>` exist
    /// (Phase 2 holds one per `GlobalCompileBackend`), fall back to a
    /// `flush()` and let `Drop` reap the rest.
    pub async fn shutdown(self, mode: ShutdownMode) -> Result<(), EmbeddedServiceError> {
        match Arc::try_unwrap(self.inner) {
            Ok(svc) => svc
                .shutdown(mode)
                .await
                .map(|_| ())
                .map_err(|e| EmbeddedServiceError::Shutdown(e.to_string())),
            Err(arc) => {
                let _ = arc.flush().await;
                Ok(())
            }
        }
    }
}

/// Embedded fingerprint check (Phase 3 of FastLED/fbuild#789 / #792).
///
/// Drives the upstream `TwoLayerCache` directly instead of shelling
/// out to `zccache fp check`. Returns the wrapper-mode-equivalent
/// `(Changed | Unchanged)` verdict so the caller in
/// [`crate::zccache::check_fingerprint`] can dispatch to either path
/// behind a single API.
///
/// Synchronous because `TwoLayerCache::check` is synchronous —
/// fingerprint walking is rayon-parallel internally but no tokio
/// runtime is involved.
pub fn check_fingerprint_embedded(
    cache_file: &Path,
    root: &Path,
    extensions: &[String],
    excludes: &[String],
) -> Result<EmbeddedFingerprintCheck, EmbeddedServiceError> {
    if let Some(parent) = cache_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let ext_refs: Vec<&str> = extensions.iter().map(String::as_str).collect();
    let exc_refs: Vec<&str> = excludes.iter().map(String::as_str).collect();
    let files = walk_files(root, &ext_refs, &exc_refs)
        .map_err(|e| EmbeddedServiceError::Compile(format!("fp walk_files: {e}")))?;
    let cache = TwoLayerCache::new(cache_file.to_path_buf());
    let decision = cache
        .check(&files)
        .map_err(|e| EmbeddedServiceError::Compile(format!("fp check: {e}")))?;
    Ok(match decision {
        CacheDecision::Skip => EmbeddedFingerprintCheck::Unchanged,
        CacheDecision::Run(_) => EmbeddedFingerprintCheck::Changed,
    })
}

/// Promote the pending fingerprint snapshot written by the last
/// [`check_fingerprint_embedded`] call to the success state.
pub fn mark_fingerprint_success_embedded(cache_file: &Path) -> Result<(), EmbeddedServiceError> {
    if let Some(parent) = cache_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let cache = TwoLayerCache::new(cache_file.to_path_buf());
    cache
        .mark_success()
        .map_err(|e| EmbeddedServiceError::Compile(format!("fp mark_success: {e}")))
}

/// Conservative fingerprint verdict (Phase 3 / #792). Matches the
/// shape of the wrapper-mode [`crate::zccache::FingerprintCheck`]
/// enum so the caller can normalize without an intermediate type
/// in non-embedded builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedFingerprintCheck {
    Changed,
    Unchanged,
}

/// Per-call `AuditContext` for fbuild-issued compiles.
///
/// fbuild does not consume zccache audit events (the host service is
/// configured with `AuditMode::Off`), so the IDs here are placeholders
/// — `ZccacheService::compile` uses them only as opaque correlation
/// values. A 32-hex-char synthetic id is plenty unique for the
/// in-process case and avoids a new uuid-on-call dep.
fn default_audit_context() -> AuditContext {
    let id = synthetic_audit_id();
    let run_id = AuditId::new(id.clone()).expect("non-empty audit id");
    let trace_id = AuditId::new(id).expect("non-empty audit id");
    AuditContext::new(run_id, trace_id)
}

fn synthetic_audit_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    // blake3-hash (pid, nanos) → first 16 bytes → hex. Avoids the uuid
    // crate purely for this module while still being adequately unique
    // for per-call correlation.
    let mut hasher = blake3::Hasher::new();
    hasher.update(&pid.to_le_bytes());
    hasher.update(&nanos.to_le_bytes());
    let bytes = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &bytes.as_bytes()[..16] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod compile_cap_tests {
    use super::compile_cap_env_value;

    #[test]
    fn defaults_to_every_core() {
        assert_eq!(compile_cap_env_value(None, None, 4).as_deref(), Some("4"));
    }

    #[test]
    fn never_exports_zero_cores() {
        assert_eq!(compile_cap_env_value(None, None, 0).as_deref(), Some("1"));
    }

    #[test]
    fn explicit_zccache_value_is_left_alone() {
        assert_eq!(compile_cap_env_value(Some("2"), Some("6"), 4), None);
    }

    #[test]
    fn fbuild_override_wins_over_the_default() {
        assert_eq!(
            compile_cap_env_value(None, Some(" 6 "), 4).as_deref(),
            Some("6")
        );
        assert_eq!(
            compile_cap_env_value(None, Some("Unlimited"), 4).as_deref(),
            Some("Unlimited")
        );
        assert_eq!(
            compile_cap_env_value(None, Some("0"), 4).as_deref(),
            Some("0")
        );
    }

    #[test]
    fn invalid_fbuild_override_falls_back_to_every_core() {
        assert_eq!(
            compile_cap_env_value(None, Some("lots"), 4).as_deref(),
            Some("4")
        );
        assert_eq!(
            compile_cap_env_value(None, Some(""), 4).as_deref(),
            Some("4")
        );
    }
}

#[cfg(test)]
mod checkpoint_sync_tests {
    use super::checkpoint_sync_for;

    #[test]
    fn unset_leaves_zccache_alone() {
        assert_eq!(checkpoint_sync_for(None, None), None);
        assert_eq!(checkpoint_sync_for(Some(""), Some("  ")), None);
    }

    #[test]
    fn explicit_zccache_value_is_left_alone() {
        assert_eq!(checkpoint_sync_for(Some("none"), Some("checkpoint")), None);
        assert_eq!(checkpoint_sync_for(Some("checkpoint"), Some("none")), None);
    }

    #[test]
    fn fbuild_override_resolves_durability() {
        assert_eq!(checkpoint_sync_for(None, Some("none")), Some(false));
        assert_eq!(checkpoint_sync_for(None, Some(" none ")), Some(false));
        assert_eq!(checkpoint_sync_for(None, Some("checkpoint")), Some(true));
        assert_eq!(checkpoint_sync_for(None, Some("unknown")), Some(true));
    }
}

#[cfg(test)]
mod materialization_mode_tests {
    use super::materialization_mode_for;
    use zccache::embedded::MaterializationMode::{Copy, Link, Reflink};

    #[test]
    fn each_probe_verdict_picks_its_tier() {
        assert_eq!(materialization_mode_for(None, true, true), Some(Reflink));
        assert_eq!(materialization_mode_for(None, false, true), Some(Link));
        assert_eq!(materialization_mode_for(None, false, false), Some(Copy));
    }

    #[test]
    fn explicit_mode_is_left_alone() {
        assert_eq!(materialization_mode_for(Some("COPY"), true, true), None);
    }

    #[test]
    fn blank_explicit_mode_counts_as_unset() {
        assert_eq!(
            materialization_mode_for(Some("  "), false, true),
            Some(Link)
        );
    }

    #[test]
    fn probe_leaves_no_files_behind() {
        let dir = tempfile::TempDir::new().unwrap();
        let _ = super::probe_delivery_tiers(dir.path());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// #1866 failure 2: zccache 1.15.23 is the first release whose lock-holder
    /// watchdog REPORTS an overdue spawn/materialization hold instead of
    /// aborting the process (upstream forge-ci/zccache 645b00ac). A downgrade
    /// silently reintroduces the mid-build daemon kill, so guard the floor.
    #[test]
    fn embedded_zccache_keeps_the_no_abort_lock_watchdog() {
        fn components(version: &str) -> (u32, u32, u32) {
            let mut parts = version.split('.').map(|part| {
                part.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            });
            (
                parts.next().unwrap_or(0),
                parts.next().unwrap_or(0),
                parts.next().unwrap_or(0),
            )
        }
        let version = zccache::core::VERSION;
        assert!(
            components(version) >= (1, 15, 23),
            "embedded zccache {version} predates the no-abort lock watchdog \
             (1.15.23), which regresses #1866 failure 2"
        );
        assert!(
            components("1.15.22") < (1, 15, 23),
            "the floor check must reject the still-aborting 1.15.22"
        );
    }

    /// FastLED/fbuild#2391: zccache 1.15.29 brings the zero-fsync hot path
    /// (#2341), `ZCCACHE_DURABILITY=none` / `set_checkpoint_sync` (#2362), and
    /// the `posix_spawn` helper (#2374). Guard the floor so a downgrade cannot
    /// silently drop those speedups.
    #[test]
    fn embedded_zccache_includes_zero_fsync_and_durability_controls() {
        fn components(version: &str) -> (u32, u32, u32) {
            let mut parts = version.split('.').map(|part| {
                part.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            });
            (
                parts.next().unwrap_or(0),
                parts.next().unwrap_or(0),
                parts.next().unwrap_or(0),
            )
        }
        let version = zccache::core::VERSION;
        assert!(
            components(version) >= (1, 15, 29),
            "embedded zccache {version} predates 1.15.29 (zero-fsync hot path, \
             ZCCACHE_DURABILITY=none, and posix_spawn helper — FastLED/fbuild#2391)"
        );
        assert!(
            components("1.15.28") < (1, 15, 29),
            "the floor check must reject versions older than 1.15.29"
        );
    }
}
