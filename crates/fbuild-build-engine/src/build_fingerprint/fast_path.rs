//! Shared warm-build fast path for platform orchestrators.
//!
//! The fast-path check lets an orchestrator skip its entire compile /
//! link pipeline when the previous build's metadata and watched input
//! files are byte-identical to the current invocation. It is the
//! critical lever that makes sub-100ms warm rebuilds possible for
//! FastLED (issue #121).
//!
//! The check has three layers, ordered by cost:
//! 1. **Metadata hash**: cheap string compare of the persisted
//!    per-build metadata hash (board, profile, toolchain dir, etc.).
//! 2. **Required artifacts**: stat each output file (firmware.elf,
//!    firmware.bin, compile_commands.json, ...) to make sure a
//!    previous build actually materialised its outputs.
//! 3. **Watched input set**: either the `zccache` daemon's
//!    persistent fingerprint (fastest — delegates the walk) or
//!    [`hash_watch_set_stamps_cached`], which is itself short-
//!    circuited by the daemon-scoped [`WatchSetStampCache`].
//!
//! If all three pass, the orchestrator can reuse the persisted
//! artifacts and size info. The helper hands back a
//! [`FastPathHit`] carrying the already-loaded
//! [`PersistedBuildFingerprint`] so the caller only has to re-use
//! fields, not reload them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fbuild_core::{BuildLog, Result, SizeInfo};
use serde::Serialize;

use super::{
    BUILD_FINGERPRINT_VERSION, PersistedBuildFingerprint, WatchSetStampCache,
    hash_watch_set_stamps_cached, load_json, save_json,
};
use crate::compile_database::CompileDatabase;
use crate::zccache::{self, FingerprintWatch};

/// File extensions considered source inputs for the watch-set fingerprint.
///
/// Covers C/C++ sources, headers, assembly, archives, linker scripts,
/// intermediate binaries, and common config files that influence a
/// build's output (Python build scripts, CSV partition tables, etc.).
pub const FAST_PATH_EXTENSIONS: &[&str] = &[
    "a", "bin", "c", "cc", "cpp", "csv", "elf", "h", "hh", "hpp", "ino", "json", "ld", "lds", "py",
    "s", "S", "txt",
];

/// Directories skipped during watch-set traversal.
///
/// These are either generated (.build, build, target, .pio, .fbuild) or
/// developer-environment noise (.git, .venv, node_modules, agent/cache dirs)
/// that should not invalidate a warm build or bloat the stamp cache.
pub const FAST_PATH_EXCLUDES: &[&str] = &[
    ".agents",
    ".build",
    ".cache",
    ".cached",
    ".claude",
    ".clud",
    ".codex",
    ".cursor",
    ".eggs",
    fbuild_paths::FBUILD_DIR_NAME,
    ".git",
    ".logs",
    ".mypy_cache",
    ".pio",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    ".venv",
    ".vscode",
    "__pycache__",
    "build",
    "node_modules",
    "target",
    "venv",
];

/// Build a default [`FingerprintWatch`] for a directory using the
/// shared fast-path extension / exclude lists.
///
pub fn fast_path_watch(cache_name: &str, build_dir: &Path, root: &Path) -> FingerprintWatch {
    FingerprintWatch {
        cache_file: build_dir.join(format!(".{}.zccache_fp.json", cache_name)),
        root: root.to_path_buf(),
        extensions: FAST_PATH_EXTENSIONS
            .iter()
            .map(|ext| (*ext).to_string())
            .collect(),
        excludes: FAST_PATH_EXCLUDES
            .iter()
            .map(|exclude| (*exclude).to_string())
            .collect(),
    }
}

/// Build the standard warm-build artifact set for a project.
///
/// Returns:
/// - `firmware.elf`
/// - platform-specific output artifacts under `build_dir`
/// - the effective compile database path for `project_dir`
pub fn expected_fast_path_artifacts<const N: usize>(
    build_dir: &Path,
    project_dir: &Path,
    output_names: [&str; N],
) -> (PathBuf, [PathBuf; N], PathBuf) {
    (
        build_dir.join("firmware.elf"),
        output_names.map(|name| build_dir.join(name)),
        CompileDatabase::expected_output_path(build_dir, project_dir),
    )
}

/// Shared declaration of the artifacts and watched roots that make up
/// a warm-build cache hit for one orchestrator invocation.
///
/// Orchestrators own the platform-specific metadata hash and named
/// output paths, but the shared layer owns:
/// - the persisted fingerprint path convention
/// - the default watch roots (`project` + resolved `libs`)
/// - the list of artifacts that must exist on a fast-path hit
#[derive(Debug, Clone)]
pub struct FastPathContract {
    build_dir: PathBuf,
    fingerprint_path: PathBuf,
    watches: Vec<FingerprintWatch>,
    required_artifacts: Vec<PathBuf>,
}

impl FastPathContract {
    /// Create an empty contract rooted at `build_dir`.
    pub fn new(build_dir: &Path) -> Self {
        Self {
            build_dir: build_dir.to_path_buf(),
            fingerprint_path: build_dir.join("build_fingerprint.json"),
            watches: Vec::new(),
            required_artifacts: Vec::new(),
        }
    }

    /// Standard project contract: watch the project tree plus
    /// resolved libraries, and require the provided outputs.
    pub fn for_project_outputs<I>(
        build_dir: &Path,
        project_dir: &Path,
        required_artifacts: I,
    ) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut contract = Self::new(build_dir);
        contract.add_default_watches(project_dir);
        contract.add_required_artifacts(required_artifacts);
        contract
    }

    /// Add a watched root. Missing roots are still recorded so the
    /// fingerprint encodes that absence until the directory appears.
    pub fn add_watch_root(&mut self, cache_name: &str, root: &Path) -> &mut Self {
        self.watches
            .push(fast_path_watch(cache_name, &self.build_dir, root));
        self
    }

    /// Add the shared project + resolved-library watch roots.
    pub fn add_default_watches(&mut self, project_dir: &Path) -> &mut Self {
        self.add_watch_root("project", project_dir);
        self.add_watch_root("dep_libs", &self.build_dir.join("libs"));
        self
    }

    /// Declare outputs that must exist for a warm-build reuse hit.
    pub fn add_required_artifacts<I>(&mut self, artifacts: I) -> &mut Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        self.required_artifacts.extend(artifacts);
        self
    }

    pub fn fingerprint_path(&self) -> &Path {
        &self.fingerprint_path
    }

    pub fn watches(&self) -> &[FingerprintWatch] {
        &self.watches
    }

    pub fn required_artifacts(&self) -> &[PathBuf] {
        &self.required_artifacts
    }
}

/// Inputs to [`fast_path_check`].
///
/// Bundled in a struct so callers don't accumulate several arguments
/// that vary per invocation while the contract stays fixed.
pub struct FastPathCheckInputs<'a> {
    /// Current build's metadata hash (board, profile, flash params, …).
    /// A mismatch against the persisted value forces a full rebuild.
    pub metadata_hash: &'a str,
    /// Optional extra "is current?" callback run after the artifact
    /// existence check. ESP32 uses this to require that
    /// `compile_commands.json` also has the PlatformIO-style project-root
    /// copy. Returning `false` forces a full rebuild.
    pub extra_artifact_ok: Option<&'a dyn Fn() -> bool>,
    /// Optional daemon-scoped memo for the
    /// [`super::hash_watch_set_stamps`] walk (see
    /// [`WatchSetStampCache`]). `None` when invoked outside the daemon
    /// (tests, direct CLI).
    pub watch_set_cache: Option<&'a dyn WatchSetStampCache>,
    /// Discovered zccache binary, if any. When present the helper
    /// uses its persistent fingerprint as the primary invalidation
    /// signal and falls back to the watch-set hash only on zccache
    /// failure.
    pub compiler_cache: Option<&'a Path>,
}

/// Back-compat alias for earlier call sites/tests that imported the
/// original name before the shared contract existed.
pub type FastPathInputs<'a> = FastPathCheckInputs<'a>;

/// Inputs to [`persist_fast_path_success`].
pub struct FastPathPersistInputs<'a> {
    /// Current build's metadata hash (board, profile, flash params, …).
    pub metadata_hash: &'a str,
    /// Size info to persist alongside the fingerprint for fast-path reuse.
    pub size_info: Option<SizeInfo>,
    /// Optional daemon-scoped memo for the watch-set traversal.
    pub watch_set_cache: Option<&'a dyn WatchSetStampCache>,
    /// Discovered zccache binary, if any. When present each watch root is
    /// marked successful after the fingerprint is persisted.
    pub compiler_cache: Option<&'a Path>,
}

/// Payload returned by a successful [`fast_path_check`].
///
/// Gives the caller what it needs to assemble a `BuildResult` without
/// re-reading the fingerprint or re-running the size analysis.
#[derive(Debug, Clone)]
pub struct FastPathHit {
    /// Full persisted fingerprint for the prior build.
    pub persisted: PersistedBuildFingerprint,
    /// Size info from the prior build (forwarded into the BuildResult).
    pub size_info: Option<SizeInfo>,
}

/// Check whether a prior build's artifacts can be reused for the
/// current invocation.
///
/// Returns:
/// - `Ok(Some(hit))` — all checks passed; the caller should short-
///   circuit and return a BuildResult using `hit.persisted` +
///   `hit.size_info` plus the artifact paths it tracks itself.
/// - `Ok(None)` — any check failed (no persisted fingerprint,
///   metadata mismatch, missing artifact, watched files changed).
///   The caller should do a full build.
/// - `Err(e)` — an I/O or hashing failure that the caller should
///   surface. Logging a warning and treating this as a miss is also
///   acceptable; callers that match existing ESP32 behaviour should
///   do so.
///
/// The helper itself logs parse/hash warnings via `tracing::warn!`
/// but never panics.
pub fn fast_path_check(
    contract: &FastPathContract,
    inputs: &FastPathCheckInputs<'_>,
) -> Result<Option<FastPathHit>> {
    // Load the persisted fingerprint. A parse error falls back to a
    // full build (matches the pre-extraction ESP32 behaviour).
    let persisted: Option<PersistedBuildFingerprint> =
        match load_json::<PersistedBuildFingerprint>(contract.fingerprint_path()) {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!("ignoring invalid build fingerprint: {}", e);
                None
            }
        };

    let Some(previous) = persisted else {
        return Ok(None);
    };

    if previous.version != BUILD_FINGERPRINT_VERSION {
        return Ok(None);
    }
    if previous.metadata_hash != inputs.metadata_hash {
        return Ok(None);
    }

    // All declared artifacts must exist.
    for artifact in contract.required_artifacts() {
        if !artifact.exists() {
            return Ok(None);
        }
    }
    // Optional caller-supplied freshness hook (e.g. compile-db copy
    // parity between build_dir and project_dir on ESP32).
    if let Some(check) = inputs.extra_artifact_ok {
        if !check() {
            return Ok(None);
        }
    }

    // Watch-set fingerprint: when the caller opts into the embedded
    // zccache fingerprint engine (`compiler_cache.is_some()`, a
    // marker now that the wrapper path is gone — FastLED/fbuild#800),
    // route through that. Otherwise fall back to the recorded
    // `file_set_hash` using the in-memory WatchSetStampCache. The
    // orchestrators all pass `None` today, so the stamps path is the
    // production default; the embedded-fingerprint path is wired for
    // a future caller that wants it.
    let file_set_matches = if inputs.compiler_cache.is_some() {
        check_with_zccache(contract.watches(), &previous, inputs.watch_set_cache)
    } else {
        check_with_stamps(contract.watches(), &previous, inputs.watch_set_cache)
    };

    if !file_set_matches {
        return Ok(None);
    }

    Ok(Some(FastPathHit {
        size_info: previous.size_info.clone(),
        persisted: previous,
    }))
}

/// Persist the fingerprint after a successful full build and mark the
/// zccache watch roots successful when available.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
pub fn persist_fast_path_success(contract: &FastPathContract, inputs: &FastPathPersistInputs<'_>) {
    let persisted_fingerprint = PersistedBuildFingerprint {
        version: BUILD_FINGERPRINT_VERSION,
        metadata_hash: inputs.metadata_hash.to_string(),
        file_set_hash: match hash_watch_set_stamps_cached(
            contract.watches(),
            inputs.watch_set_cache,
        ) {
            Ok(hash) => Some(hash),
            Err(e) => {
                tracing::warn!("failed to hash watched inputs for fingerprint save: {}", e);
                None
            }
        },
        size_info: inputs.size_info.clone(),
    };
    if let Err(e) = save_json(contract.fingerprint_path(), &persisted_fingerprint) {
        tracing::warn!("failed to write build fingerprint: {}", e);
    }
    // Same gating as `fast_path_check`: only mark zccache success
    // when the caller opted into the embedded zccache path. The
    // stamps fallback has no per-watch marker — `persisted_fingerprint`
    // above is the only state it persists.
    if inputs.compiler_cache.is_some() {
        for watch in contract.watches() {
            if let Err(e) = crate::zccache::mark_fingerprint_success(watch) {
                tracing::warn!(
                    "failed to mark zccache fingerprint success for {}: {}",
                    watch.root.display(),
                    e
                );
            }
        }
    }
}

/// Shared fingerprint metadata for all platform orchestrators.
///
/// Replace the 7 original per-platform metadata structs that had silently
/// diverged. Every orchestrator hashes this struct via [`super::stable_hash_json`]
/// to decide whether a prior build's artifacts are still valid.
///
/// Platform-specific fields (flash mode, lpc-family, etc.) go into `extra`.
/// FastLED/fbuild#1288.
#[derive(Debug, Serialize)]
pub struct CoreFingerprintMetadata {
    pub version: u32,
    pub env_name: String,
    pub profile: String,
    pub board_name: String,
    pub board_mcu: String,
    pub board_define: String,
    pub board_core: String,
    pub board_f_cpu: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_extra_flags: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_ldscript: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_variant: Option<String>,
    pub platform: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_flash: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ram: Option<u64>,
    /// `"strip"` / `"preserve"`. Absent when the platform doesn't compute it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eh_frame_policy: Option<String>,
    /// Platform-specific key-value pairs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<BTreeMap<String, String>>,
}

/// Inputs to [`assemble_fast_path_result`].
pub struct FastPathResultInputs<'a> {
    /// Platform label for log/result messages (e.g. `"AVR"`, `"ESP32"`).
    pub platform_label: &'a str,
    /// MCU name for the result message.
    pub mcu: &'a str,
    /// Environment name for the result message.
    pub env_name: &'a str,
    /// Firmware artifact path (`.hex`, `.bin`, or `.uf2` depending on platform).
    pub firmware_path: PathBuf,
    /// ELF artifact path.
    pub elf_path: PathBuf,
    /// Compile database output path.
    pub compile_database_path: PathBuf,
    /// Elapsed wall-clock time in seconds.
    pub elapsed: f64,
}

/// Assemble a [`crate::BuildResult`] from a fast-path cache hit.
///
/// Owns the log-push, size-report reprint, artifact listing, and message
/// formatting that every platform orchestrator previously duplicated.
/// A single call site per orchestrator means new build-output features
/// (e.g. `log_size_report` on cached hits — FastLED/fbuild#1277) are
/// added once and affect every platform.
///
/// The artifact paths are also logged here so the fast-path output
/// includes the same `Artifact:` lines as the normal link path.
pub fn assemble_fast_path_result(
    hit: FastPathHit,
    mut build_log: BuildLog,
    inputs: FastPathResultInputs<'_>,
) -> crate::BuildResult {
    build_log.push(format!(
        "No-op fingerprint matched; reusing existing {} artifacts.",
        inputs.platform_label
    ));
    if let Some(ref size) = hit.size_info {
        crate::build_output::log_size_report(&mut build_log, size);
    }
    // Match the artifact-listing behaviour of the normal link path
    // (pipeline::link::handle_link_result).
    crate::build_output::log_artifact(&mut build_log, &inputs.elf_path);
    crate::build_output::log_artifact(&mut build_log, &inputs.firmware_path);

    crate::BuildResult {
        success: true,
        firmware_path: Some(inputs.firmware_path),
        elf_path: Some(inputs.elf_path),
        size_info: hit.size_info,
        symbol_map: None,
        build_time_secs: inputs.elapsed,
        message: format!(
            "{} ({}) build for {} reused cached artifacts",
            inputs.platform_label, inputs.mcu, inputs.env_name
        ),
        compile_database_path: Some(inputs.compile_database_path),
        build_log,
    }
}

/// zccache-powered fingerprint check with graceful fallback.
///
/// FastLED/fbuild#800: the wrapper-binary path is gone; this routes
/// through the embedded fingerprint API
/// ([`crate::zccache_embedded`]) directly. The `zcc: &Path` arg from
/// the wrapper-era signature was deleted.
fn check_with_zccache(
    watches: &[FingerprintWatch],
    previous: &PersistedBuildFingerprint,
    watch_set_cache: Option<&dyn WatchSetStampCache>,
) -> bool {
    let mut changed = false;
    let mut zccache_ok = true;
    for watch in watches {
        match zccache::check_fingerprint(watch) {
            Ok(zccache::FingerprintCheck::Unchanged) => {}
            Ok(zccache::FingerprintCheck::Changed) => {
                changed = true;
                break;
            }
            Err(e) => {
                tracing::warn!(
                    "zccache fingerprint unavailable for {}: {}",
                    watch.root.display(),
                    e
                );
                zccache_ok = false;
                break;
            }
        }
    }
    if zccache_ok {
        !changed
    } else {
        check_with_stamps(watches, previous, watch_set_cache)
    }
}

/// Hash-based fingerprint check against the persisted `file_set_hash`.
fn check_with_stamps(
    watches: &[FingerprintWatch],
    previous: &PersistedBuildFingerprint,
    watch_set_cache: Option<&dyn WatchSetStampCache>,
) -> bool {
    let Some(previous_hash) = previous.file_set_hash.as_deref() else {
        return false;
    };
    match hash_watch_set_stamps_cached(watches, watch_set_cache) {
        Ok(current_hash) => current_hash == previous_hash,
        Err(e) => {
            tracing::warn!("failed to hash watched inputs: {}", e);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Mutex};

    /// Simple stamp cache used to prove the orchestrator wiring flows
    /// through the shared helper. Not what the daemon ships.
    #[derive(Default)]
    struct RecordingCache {
        entries: Mutex<Vec<(Vec<PathBuf>, String)>>,
    }

    impl WatchSetStampCache for RecordingCache {
        fn get(&self, watches: &[FingerprintWatch]) -> Option<String> {
            let key = key_for(watches);
            self.entries
                .lock()
                .unwrap()
                .iter()
                .find(|(k, _)| k == &key)
                .map(|(_, v)| v.clone())
        }

        fn put(&self, watches: &[FingerprintWatch], hash: String) {
            let key = key_for(watches);
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|(k, _)| k != &key);
            entries.push((key, hash));
        }
    }

    fn key_for(watches: &[FingerprintWatch]) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = watches.iter().map(|w| w.root.clone()).collect();
        roots.sort();
        roots
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        required_artifact: PathBuf,
        src_root: PathBuf,
        contract: FastPathContract,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::TempDir::new().unwrap();
            let build_dir = tmp.path().join("build");
            fs::create_dir_all(&build_dir).unwrap();
            let src_root = tmp.path().join("src");
            fs::create_dir_all(&src_root).unwrap();
            let main = src_root.join("main.cpp");
            fs::write(&main, "int main() { return 0; }\n").unwrap();

            let required_artifact = build_dir.join("firmware.elf");
            fs::write(&required_artifact, b"elf-bytes").unwrap();

            let mut contract = FastPathContract::new(&build_dir);
            contract.add_watch_root("project", &src_root);
            contract.add_required_artifacts([required_artifact.clone()]);

            Self {
                _tmp: tmp,
                required_artifact,
                src_root,
                contract,
            }
        }

        fn write_fingerprint(&self, metadata_hash: &str) -> String {
            let file_set_hash =
                super::super::hash_watch_set_stamps(self.contract.watches()).unwrap();
            let fp = PersistedBuildFingerprint {
                version: BUILD_FINGERPRINT_VERSION,
                metadata_hash: metadata_hash.to_string(),
                file_set_hash: Some(file_set_hash.clone()),
                size_info: None,
            };
            super::super::save_json(self.contract.fingerprint_path(), &fp).unwrap();
            file_set_hash
        }
    }

    #[test]
    fn fast_path_hits_when_inputs_unchanged() {
        let fx = Fixture::new();
        fx.write_fingerprint("meta-abc");

        let cache: Arc<RecordingCache> = Arc::new(RecordingCache::default());
        let inputs = FastPathCheckInputs {
            metadata_hash: "meta-abc",
            extra_artifact_ok: None,
            watch_set_cache: Some(cache.as_ref()),
            compiler_cache: None,
        };

        let hit =
            fast_path_check(&fx.contract, &inputs).expect("check must not error on happy path");
        assert!(hit.is_some(), "expected fast-path hit");

        // Second call should populate the memoised watch-set cache so
        // a third call skips the walk entirely (can't observe the
        // skip directly without instrumentation, but the cache must
        // hold an entry).
        let _ = fast_path_check(&fx.contract, &inputs).unwrap();
        let recorded = cache.entries.lock().unwrap().len();
        assert_eq!(recorded, 1, "watch-set cache should record one entry");
    }

    #[test]
    fn fast_path_misses_when_fingerprint_absent() {
        let fx = Fixture::new();
        // Deliberately do NOT write the fingerprint file.
        let inputs = FastPathCheckInputs {
            metadata_hash: "meta-abc",
            extra_artifact_ok: None,
            watch_set_cache: None,
            compiler_cache: None,
        };
        let hit = fast_path_check(&fx.contract, &inputs).unwrap();
        assert!(hit.is_none(), "missing fingerprint must force a full build");
    }

    #[test]
    fn fast_path_misses_when_watch_set_changes() {
        let fx = Fixture::new();
        fx.write_fingerprint("meta-abc");

        // Touch a tracked source file to invalidate the stamp.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            fx.src_root.join("main.cpp"),
            "int main() { return 1; }\n// touched\n",
        )
        .unwrap();

        let inputs = FastPathCheckInputs {
            metadata_hash: "meta-abc",
            extra_artifact_ok: None,
            watch_set_cache: None,
            compiler_cache: None,
        };
        let hit = fast_path_check(&fx.contract, &inputs).unwrap();
        assert!(
            hit.is_none(),
            "changed source file must invalidate fast path"
        );
    }

    #[test]
    fn fast_path_misses_when_metadata_hash_changes() {
        let fx = Fixture::new();
        fx.write_fingerprint("meta-abc");

        let inputs = FastPathCheckInputs {
            metadata_hash: "meta-xyz",
            extra_artifact_ok: None,
            watch_set_cache: None,
            compiler_cache: None,
        };
        let hit = fast_path_check(&fx.contract, &inputs).unwrap();
        assert!(hit.is_none(), "metadata hash mismatch must invalidate");
    }

    #[test]
    fn fast_path_misses_when_required_artifact_missing() {
        let fx = Fixture::new();
        fx.write_fingerprint("meta-abc");
        fs::remove_file(&fx.required_artifact).unwrap();

        let inputs = FastPathCheckInputs {
            metadata_hash: "meta-abc",
            extra_artifact_ok: None,
            watch_set_cache: None,
            compiler_cache: None,
        };
        let hit = fast_path_check(&fx.contract, &inputs).unwrap();
        assert!(hit.is_none(), "missing artifact must invalidate");
    }

    #[test]
    fn fast_path_respects_extra_artifact_ok_callback() {
        let fx = Fixture::new();
        fx.write_fingerprint("meta-abc");

        let always_stale = || false;
        let inputs = FastPathCheckInputs {
            metadata_hash: "meta-abc",
            extra_artifact_ok: Some(&always_stale),
            watch_set_cache: None,
            compiler_cache: None,
        };
        let hit = fast_path_check(&fx.contract, &inputs).unwrap();
        assert!(
            hit.is_none(),
            "extra_artifact_ok returning false must invalidate"
        );
    }

    #[test]
    fn contract_uses_shared_path_and_default_watches() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build_dir = tmp.path().join("build");
        let project_dir = tmp.path().join("project");
        fs::create_dir_all(&build_dir).unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        let artifact = build_dir.join("firmware.elf");

        let contract =
            FastPathContract::for_project_outputs(&build_dir, &project_dir, [artifact.clone()]);

        assert_eq!(
            contract.fingerprint_path(),
            build_dir.join("build_fingerprint.json")
        );
        assert_eq!(contract.required_artifacts(), &[artifact]);
        assert_eq!(contract.watches().len(), 2);
        assert_eq!(contract.watches()[0].root, project_dir);
        assert_eq!(contract.watches()[1].root, build_dir.join("libs"));
    }

    #[test]
    fn expected_fast_path_artifacts_follow_compile_db_location() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build_dir = tmp.path().join("build");
        let app_project = tmp.path().join("app");
        let lib_project = tmp.path().join("libproj");
        fs::create_dir_all(&build_dir).unwrap();
        fs::create_dir_all(&app_project).unwrap();
        fs::create_dir_all(&lib_project).unwrap();
        fs::write(lib_project.join("library.json"), r#"{"name":"libproj"}"#).unwrap();

        let (app_elf, [app_hex], app_compile_db) =
            expected_fast_path_artifacts(&build_dir, &app_project, ["firmware.hex"]);
        let (lib_elf, [lib_hex], lib_compile_db) =
            expected_fast_path_artifacts(&build_dir, &lib_project, ["firmware.hex"]);

        assert_eq!(app_elf, build_dir.join("firmware.elf"));
        assert_eq!(app_hex, build_dir.join("firmware.hex"));
        assert_eq!(lib_elf, build_dir.join("firmware.elf"));
        assert_eq!(lib_hex, build_dir.join("firmware.hex"));
        assert_eq!(app_compile_db, app_project.join("compile_commands.json"));
        assert_eq!(lib_compile_db, build_dir.join("compile_commands.json"));
    }

    #[test]
    fn persist_success_writes_fingerprint_for_contract() {
        let fx = Fixture::new();

        persist_fast_path_success(
            &fx.contract,
            &FastPathPersistInputs {
                metadata_hash: "meta-abc",
                size_info: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        );

        let hit = fast_path_check(
            &fx.contract,
            &FastPathCheckInputs {
                metadata_hash: "meta-abc",
                extra_artifact_ok: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        )
        .unwrap();
        assert!(
            hit.is_some(),
            "persisted contract should produce a fast-path hit"
        );
    }

    #[test]
    fn fast_path_excludes_dot_build_and_tool_caches() {
        assert!(FAST_PATH_EXCLUDES.contains(&".build"));
        assert!(FAST_PATH_EXCLUDES.contains(&".cached"));
        assert!(FAST_PATH_EXCLUDES.contains(&".pytest_cache"));
        assert!(FAST_PATH_EXCLUDES.contains(&".venv"));

        let fx = Fixture::new();
        let dot_build = fx.src_root.join("lib").join("FastLED").join(".build");
        fs::create_dir_all(&dot_build).unwrap();
        fs::write(dot_build.join("giant_artifact.cpp"), "// ignored").unwrap();

        persist_fast_path_success(
            &fx.contract,
            &FastPathPersistInputs {
                metadata_hash: "meta-dot-build",
                size_info: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        );

        // Mutating a file under `.build` must not invalidate the fast-path hash.
        fs::write(dot_build.join("giant_artifact.cpp"), "// changed").unwrap();
        let hit = fast_path_check(
            &fx.contract,
            &FastPathCheckInputs {
                metadata_hash: "meta-dot-build",
                extra_artifact_ok: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        )
        .unwrap();
        assert!(
            hit.is_some(),
            "changes inside .build/ must be excluded from fast-path watch traversal"
        );
    }

    #[test]
    fn fast_path_ignores_generated_compile_db_build_info_and_readme_txt() {
        let fx = Fixture::new();
        fs::write(fx.src_root.join("compile_commands.json"), "[]").unwrap();
        fs::write(fx.src_root.join("build_info.json"), "{}").unwrap();
        fs::write(fx.src_root.join("README.txt"), "v1").unwrap();

        persist_fast_path_success(
            &fx.contract,
            &FastPathPersistInputs {
                metadata_hash: "meta-noise",
                size_info: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        );

        fs::write(
            fx.src_root.join("compile_commands.json"),
            r#"[{"file":"main.cpp"}]"#,
        )
        .unwrap();
        fs::write(fx.src_root.join("build_info.json"), r#"{"ok":true}"#).unwrap();
        fs::write(fx.src_root.join("README.txt"), "v2").unwrap();

        let hit = fast_path_check(
            &fx.contract,
            &FastPathCheckInputs {
                metadata_hash: "meta-noise",
                extra_artifact_ok: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        )
        .unwrap();
        assert!(
            hit.is_some(),
            "rewriting compile_commands.json, build_info.json, or README.txt must preserve FastPathHit"
        );

        // Embedded text inputs (board_build.embed_txtfiles) must still invalidate.
        fs::write(fx.src_root.join("banner.txt"), "hello").unwrap();
        let miss_embed = fast_path_check(
            &fx.contract,
            &FastPathCheckInputs {
                metadata_hash: "meta-noise",
                extra_artifact_ok: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        )
        .unwrap();
        assert!(
            miss_embed.is_none(),
            "adding or modifying non-doc banner.txt (embed_txtfiles) must invalidate FastPath"
        );

        // Real build inputs like library.json must still invalidate.
        fs::write(fx.src_root.join("library.json"), r#"{"name":"demo"}"#).unwrap();
        let miss = fast_path_check(
            &fx.contract,
            &FastPathCheckInputs {
                metadata_hash: "meta-noise",
                extra_artifact_ok: None,
                watch_set_cache: None,
                compiler_cache: None,
            },
        )
        .unwrap();
        assert!(
            miss.is_none(),
            "adding or modifying library.json must invalidate FastPath"
        );
    }
}
