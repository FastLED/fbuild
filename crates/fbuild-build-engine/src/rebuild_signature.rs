//! Rebuild-signature fingerprints for incremental compile invalidation.
//!
//! Extracted from `compiler.rs` to keep both files under the workspace's
//! 1000-LOC limit; all public items are re-exported from
//! [`crate::compiler`] so external paths are unchanged.

use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use sha2::{Digest, Sha256};

/// Memoized `<compiler> -dumpversion` output, keyed by
/// `fbuild_core::path::normalize_for_key` rather than the raw path. Two
/// spellings of the same compiler (case differences on Windows, a
/// verbatim prefix, a trailing slash) are the same toolchain and must
/// not each pay for a subprocess — FastLED/fbuild#952.
///
/// Each compiler gets one `OnceCell`, so concurrent first callers share a
/// single probe instead of each spawning one (FastLED/fbuild#1466): one
/// `-dumpversion` per compiler per daemon lifetime, shared by rebuild
/// signatures and the build log's toolchain line.
type VersionSlot = Arc<tokio::sync::OnceCell<String>>;
static COMPILER_VERSIONS: OnceLock<Mutex<HashMap<String, VersionSlot>>> = OnceLock::new();

/// `-dumpversion` is trivial, but 5 seconds were not enough on a busy host
/// (FastLED/fbuild#2649).
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Covers one probe of another caller plus an own one.
const PROBE_BRIDGE_TIMEOUT: Duration = Duration::from_secs(65);

/// Stable fingerprint of a compile invocation, used for incremental rebuild
/// invalidation.
///
/// `unflags` are applied to `flags` and `extra_flags` **inside** this function
/// (matching the write side, where `compile_c`/`compile_cpp` run
/// `apply_compile_unflags` over exactly those two groups before compiling).
/// Centralizing the stripping here — rather than at each caller — is load
/// bearing: every `Compiler::rebuild_signature` override funnels through this
/// one function, so none of them can silently forget to strip `build_unflags`
/// and drift from the written signature (FastLED/fbuild#970). `pre_flags`
/// (e.g. ESP32 include flags) are **not** unflag-filtered, mirroring the write
/// side. Platforms with no `build_unflags` pass an empty slice → the hash is
/// byte-identical to before, so no signature churn for them.
pub fn build_rebuild_signature(
    compiler_path: &Path,
    flags: &[String],
    pre_flags: &[String],
    extra_flags: &[String],
    unflags: &[String],
) -> String {
    build_rebuild_signature_with_normalizer(
        compiler_path,
        flags,
        pre_flags,
        extra_flags,
        unflags,
        &normalize_signature_value,
    )
}

/// Variant of [`build_rebuild_signature`] for global artifact cache keys.
///
/// Any absolute path under `project_dir` is reduced to `.project/<relative>`
/// before hashing, so two fresh checkouts with the same project layout produce
/// the same cache key even when their absolute roots or basenames differ.
pub fn build_rebuild_signature_for_project(
    project_dir: &Path,
    compiler_path: &Path,
    flags: &[String],
    pre_flags: &[String],
    extra_flags: &[String],
    unflags: &[String],
) -> String {
    let normalize = |value: &str| normalize_signature_value_for_project(value, project_dir);
    build_rebuild_signature_with_normalizer(
        compiler_path,
        flags,
        pre_flags,
        extra_flags,
        unflags,
        &normalize,
    )
}

/// Variant of [`build_rebuild_signature`] anchored to a compile workspace.
///
/// Absolute path-bearing flag values that live *inside* `compile_cwd` are
/// relativized against it before hashing — exactly the transform the executed
/// argv undergoes in [`crate::compiler::compile_source`] — so two workspaces
/// that would run byte-identical compiler commands hash identically even when
/// their absolute roots differ. Values outside the workspace fall back to the
/// legacy project-independent normalization. With `compile_cwd = None` this is
/// byte-for-byte [`build_rebuild_signature`].
///
/// FastLED/fbuild#1346: without the workspace anchor, sibling stage-2
/// workspaces (`.tmpX/s0/src` vs `.tmpX/s1/src`) hit the last-two-components
/// fallback and produced different signatures from identical effective
/// commands, so every seeded framework object failed its `.cmdhash` check and
/// stage 2 recompiled the whole framework.
pub fn build_rebuild_signature_for_workspace(
    compile_cwd: Option<&Path>,
    compiler_path: &Path,
    flags: &[String],
    pre_flags: &[String],
    extra_flags: &[String],
    unflags: &[String],
) -> String {
    let normalize = |value: &str| match compile_cwd {
        Some(cwd) => normalize_signature_value_for_workspace(value, cwd),
        None => normalize_signature_value(value),
    };
    build_rebuild_signature_with_normalizer(
        compiler_path,
        flags,
        pre_flags,
        extra_flags,
        unflags,
        &normalize,
    )
}

fn build_rebuild_signature_with_normalizer(
    compiler_path: &Path,
    flags: &[String],
    pre_flags: &[String],
    extra_flags: &[String],
    unflags: &[String],
    normalize_value: &dyn Fn(&str) -> String,
) -> String {
    let strip = |group: &[String]| -> Vec<String> {
        if unflags.is_empty() {
            return group.to_vec();
        }
        let mut filtered = group.to_vec();
        crate::pipeline::remove_unflagged_tokens(&mut filtered, unflags);
        filtered
    };
    let flags = strip(flags);
    let extra_flags = strip(extra_flags);

    let mut hasher = Sha256::new();
    hasher.update(compiler_identity(compiler_path).as_bytes());
    hasher.update([0]);
    for group in [flags.as_slice(), pre_flags, extra_flags.as_slice()] {
        hash_signature_group(&mut hasher, group, normalize_value);
        hasher.update([0xff]);
    }
    format!("{:x}", hasher.finalize())
}

fn hash_signature_group(
    hasher: &mut Sha256,
    group: &[String],
    normalize_value: &dyn Fn(&str) -> String,
) {
    let mut expects_path_value = false;
    for flag in group {
        let normalized = if expects_path_value {
            expects_path_value = false;
            normalize_value(flag)
        } else {
            expects_path_value = is_split_path_flag(flag);
            normalize_signature_flag(flag, normalize_value)
        };
        hasher.update(normalized.as_bytes());
        hasher.update([0]);
    }
}

fn is_split_path_flag(flag: &str) -> bool {
    matches!(
        flag,
        "-I" | "-isystem" | "-iquote" | "-include" | "--sysroot"
    )
}

fn normalize_signature_flag(flag: &str, normalize_value: &dyn Fn(&str) -> String) -> String {
    for prefix in ["-I", "-isystem=", "-iquote=", "-include=", "--sysroot="] {
        if let Some(value) = flag.strip_prefix(prefix) {
            return format!("{prefix}{}", normalize_value(value));
        }
    }
    // `-f{debug,file,macro}-prefix-map=OLD=NEW`: OLD is a path and is often
    // project-local (`-fdebug-prefix-map=<project>=.`, FastLED/fbuild#1414),
    // so it has to be normalized like any other path-bearing value. Without
    // this the map flag alone would give every project a unique signature and
    // defeat the cross-project core cache it exists to enable.
    for prefix in [
        "-fdebug-prefix-map=",
        "-ffile-prefix-map=",
        "-fmacro-prefix-map=",
    ] {
        if let Some(value) = flag.strip_prefix(prefix) {
            return match value.rsplit_once('=') {
                Some((old, new)) => format!("{prefix}{}={new}", normalize_value(old)),
                None => flag.to_string(),
            };
        }
    }
    flag.to_string()
}

fn normalize_signature_value(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let path = Path::new(value);
    if !looks_like_absolute_path(path, value) {
        return value.to_string();
    }
    normalize_signature_path(path)
}

/// Workspace-anchored counterpart of [`normalize_signature_value`].
///
/// Absolute values inside the compile workspace relativize to their
/// workspace-relative form (the same string the compiler actually sees on its
/// command line); everything else keeps the legacy project-independent
/// normalization.
fn normalize_signature_value_for_workspace(value: &str, compile_cwd: &Path) -> String {
    if value.is_empty() {
        return String::new();
    }
    let path = Path::new(value);
    if !looks_like_absolute_path(path, value) {
        return value.to_string();
    }
    let arg = fbuild_core::path::path_arg_for_compile_cwd(path, compile_cwd);
    if !looks_like_absolute_path(Path::new(&arg), &arg) {
        return arg;
    }
    normalize_signature_path(path)
}

fn normalize_signature_value_for_project(value: &str, project_dir: &Path) -> String {
    if value.is_empty() {
        return String::new();
    }
    let path = Path::new(value);
    if !looks_like_absolute_path(path, value) {
        return value.to_string();
    }
    let arg = fbuild_core::path::path_arg_for_compile_cwd(path, project_dir);
    if !looks_like_absolute_path(Path::new(&arg), &arg) {
        if arg == "." {
            ".project".to_string()
        } else {
            format!(".project/{arg}")
        }
    } else {
        normalize_signature_path(path)
    }
}

fn normalize_signature_path(path: &Path) -> String {
    let normalized = normalize_signature_components(path);
    if let Some(index) = normalized
        .iter()
        .position(|component| component.eq_ignore_ascii_case(fbuild_paths::FBUILD_DIR_NAME))
    {
        return normalized[index..].join("/");
    }
    if let Some(index) = normalized
        .iter()
        .position(|component| component.eq_ignore_ascii_case(".build"))
    {
        return normalized[index..].join("/");
    }
    const TAIL_COMPONENTS: usize = 2;
    let start = normalized.len().saturating_sub(TAIL_COMPONENTS);
    normalized[start..].join("/")
}

fn normalize_signature_components(path: &Path) -> Vec<String> {
    // FastLED/fbuild#911 — every per-component slash rewrite delegates
    // to `NormalizedPath::display_slash()`, which owns the Windows
    // `\` → `/` transform (and the UNC prefix strip) for the workspace.
    // Same hand-rolled anti-pattern the compile pipeline used to have.
    path.components()
        .filter_map(|component| match component {
            Component::Prefix(prefix) => {
                Some(NormalizedPath::new(prefix.as_os_str()).display_slash())
            }
            Component::RootDir => None,
            Component::CurDir => None,
            Component::ParentDir => Some("..".to_string()),
            Component::Normal(value) => Some(NormalizedPath::new(value).display_slash()),
        })
        .collect()
}

fn looks_like_absolute_path(path: &Path, raw: &str) -> bool {
    path.is_absolute()
        || path.has_root()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.as_bytes().get(1) == Some(&b':')
}

fn compiler_identity(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    format!("{stem}\0{}", compiler_version(path))
}

fn version_slot(path: &Path) -> VersionSlot {
    let key = fbuild_core::path::normalize_for_key(path);
    let slots = COMPILER_VERSIONS.get_or_init(|| Mutex::new(HashMap::new()));
    Arc::clone(
        slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default(),
    )
}

/// `<compiler> -dumpversion`, probed at most once per compiler (see
/// `COMPILER_VERSIONS`). A failure is not remembered: the next caller probes
/// again, because a slow answer usually means a busy computer.
pub async fn cached_compiler_version(path: &Path) -> Result<String> {
    compiler_version_within(path, PROBE_TIMEOUT).await
}

async fn compiler_version_within(path: &Path, limit: Duration) -> Result<String> {
    version_slot(path)
        .get_or_try_init(|| probe_compiler_version(path, limit))
        .await
        .cloned()
}

/// Read both compiler versions before a build computes its first signature.
///
/// Only a timeout stops the build. A compiler that cannot run at all is
/// reported better by the first compile.
pub async fn require_compiler_versions(compiler: &dyn crate::compiler::Compiler) -> Result<()> {
    for path in [compiler.gcc_path(), compiler.gxx_path()] {
        if let Err(error @ FbuildError::Timeout(_)) = cached_compiler_version(path).await {
            return Err(error);
        }
    }
    Ok(())
}

/// Stands in for a version that could not be read. It differs in every
/// process, so such a signature never matches one from another daemon, and two
/// versions of a compiler can never share a cache entry through it.
fn unknown_version() -> &'static str {
    static UNKNOWN: OnceLock<String> = OnceLock::new();
    UNKNOWN.get_or_init(|| {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!("unknown-{}-{started}", std::process::id())
    })
}

fn compiler_version(path: &Path) -> String {
    let slot = version_slot(path);
    if let Some(version) = slot.get() {
        return version.clone();
    }
    // FastLED/fbuild#820 (Phase B of #813): the probe is `async`, while
    // `compiler_version` is called from the sync `rebuild_signature` trait
    // method, so bridge to the ambient tokio runtime via `block_in_place` +
    // `block_on`. This is safe because the daemon runs on a multi-thread
    // tokio runtime and `block_in_place` permits this exact pattern.
    // Builds have filled the slot by now (`require_compiler_versions`).
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        // Only unit tests have no runtime.
        return unknown_version().to_string();
    };
    let probed = tokio::task::block_in_place(|| {
        let _ticket = fbuild_core::wait_watchdog::WaitTicket::enter(
            "rebuild_signature::compiler_version",
            PROBE_BRIDGE_TIMEOUT,
        );
        handle.block_on(tokio::time::timeout(
            PROBE_BRIDGE_TIMEOUT,
            cached_compiler_version(path),
        ))
    });
    match probed {
        Ok(Ok(version)) => version,
        Ok(Err(error)) => {
            tracing::warn!("{error}");
            unknown_version().to_string()
        }
        Err(_) => {
            tracing::warn!(
                compiler = %path.display(),
                timeout_secs = PROBE_BRIDGE_TIMEOUT.as_secs(),
                "compiler version probe bridge timed out (FastLED/fbuild#2422)"
            );
            unknown_version().to_string()
        }
    }
}

/// `limit` keeps a hung toolchain binary (corrupt EXE, missing-DLL hang on
/// Windows) from blocking the build forever (FastLED/fbuild#809).
async fn probe_compiler_version(path: &Path, limit: Duration) -> Result<String> {
    let program = path.to_string_lossy().to_string();
    let output = fbuild_core::subprocess::run_command(
        &[program.as_str(), "-dumpversion"],
        None,
        None,
        Some(limit),
    )
    .await
    .map_err(|error| match error {
        FbuildError::Timeout(_) => FbuildError::Timeout(format!(
            "{program} did not report its version within {}s; the computer may be overloaded, or \
             the toolchain is damaged. Please run the build again",
            limit.as_secs()
        )),
        other => other,
    })?;
    let version = output.stdout.trim();
    if !output.success() || version.is_empty() {
        return Err(FbuildError::BuildFailed(format!(
            "{program} -dumpversion reported no version"
        )));
    }
    Ok(version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FastLED/fbuild#1466: concurrent first callers, from both the async
    /// build-log path and the sync rebuild-signature path, share a single
    /// `-dumpversion` probe per compiler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn compiler_version_probes_each_compiler_once() {
        // The fake compiler is a POSIX shell script.
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("probes.log");
        let gcc = tmp.path().join("avr-gcc");
        std::fs::write(
            &gcc,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nsleep 0.2\necho 7.3.0\n",
                log.display()
            ),
        )
        .unwrap();
        fbuild_core::platform::fs::set_executable(&gcc).unwrap();

        let mut callers = tokio::task::JoinSet::new();
        for i in 0..16 {
            let gcc = gcc.clone();
            if i % 2 == 0 {
                callers.spawn(async move { cached_compiler_version(&gcc).await.unwrap() });
            } else {
                callers.spawn_blocking(move || compiler_version(&gcc));
            }
        }
        while let Some(version) = callers.join_next().await {
            assert_eq!(version.unwrap(), "7.3.0");
        }
        assert_eq!(compiler_identity(&gcc), "avr-gcc\x007.3.0");

        let probes = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(probes, 1, "16 concurrent callers spawned {probes} probes");
    }

    /// A compiler that answers too late must neither count as version "" nor
    /// stay unknown for the rest of the daemon's life.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_compiler_version_is_an_error_and_is_probed_again() {
        // The fake compiler is a POSIX shell script.
        if fbuild_core::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("ready");
        let gcc = tmp.path().join("avr-gcc");
        std::fs::write(
            &gcc,
            format!(
                "#!/bin/sh\n[ -e '{}' ] || exec sleep 60\necho 7.3.0\n",
                ready.display()
            ),
        )
        .unwrap();
        fbuild_core::platform::fs::set_executable(&gcc).unwrap();

        let late = compiler_version_within(&gcc, Duration::from_millis(500)).await;
        assert!(matches!(late, Err(FbuildError::Timeout(_))), "{late:?}");

        std::fs::write(&ready, "").unwrap();
        assert_eq!(cached_compiler_version(&gcc).await.unwrap(), "7.3.0");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreadable_compiler_version_is_never_empty() {
        let gcc = Path::new("/no/such/avr-gcc");
        assert!(cached_compiler_version(gcc).await.is_err());
        assert_eq!(
            compiler_identity(gcc),
            format!("avr-gcc\0{}", unknown_version())
        );
        assert!(unknown_version().starts_with("unknown-"));
    }

    /// The `-fdebug-prefix-map=<project>=.` flag (FastLED/fbuild#1414) names
    /// the project directory, so it must not make two projects' signatures
    /// differ — that would cost the cross-project core cache the flag is
    /// there to fill.
    #[test]
    fn prefix_map_flags_normalize_their_source_path() {
        // FastLED/fbuild#1780: a rootless POSIX-looking path is *not* absolute
        // on Windows, so the flag value would never relativize there and the
        // assertion below would compare two unrelated paths. Fabricate the
        // projects under a host-native root instead.
        let base = if fbuild_core::platform::host::current().is_windows() {
            "C:/projects"
        } else {
            "/home"
        };
        let project_a = format!("{base}/one/blink");
        let project_b = format!("{base}/two/other-blink");
        let compiler = Path::new("/tools/gcc");
        let flags_for =
            |project: &str| vec![format!("-fdebug-prefix-map={project}=."), "-O2".to_string()];
        let signature_for = |project: &str| {
            build_rebuild_signature_for_project(
                Path::new(project),
                compiler,
                &flags_for(project),
                &[],
                &[],
                &[],
            )
        };
        assert_eq!(signature_for(&project_a), signature_for(&project_b));
        // A different remap target is still a different build.
        let other_target = build_rebuild_signature_for_project(
            Path::new(&project_a),
            compiler,
            &[format!("-fdebug-prefix-map={project_a}={base}/elsewhere")],
            &[],
            &[],
            &[],
        );
        assert_ne!(signature_for(&project_a), other_target);
    }
}
