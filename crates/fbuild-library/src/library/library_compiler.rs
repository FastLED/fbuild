//! Library compilation and archiving.
//!
//! Compiles C/C++ source files from downloaded libraries using the ESP32
//! toolchain, then archives the object files into static libraries (.a).

use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fbuild_core::path::NormalizedPath;
use fbuild_core::subprocess::run_command;
use fbuild_core::{FbuildError, Result};
use sha2::{Digest, Sha256};

use super::tu_history;

/// C++-only flags that must not be passed to gcc for .c files.
const CXX_ONLY_PREFIXES: &[&str] = &["-std=gnu++", "-std=c++", "-fno-rtti", "-fuse-cxa-atexit"];

/// Optionally prepend zccache to a compiler command line.
fn wrap_compiler_args(args: &[&str], cache_path: Option<&Path>) -> Vec<String> {
    match cache_path {
        Some(zcc) => {
            let mut wrapped = Vec::with_capacity(args.len() + 2);
            wrapped.push(zcc.to_string_lossy().to_string());
            wrapped.push("wrap".to_string());
            wrapped.extend(args.iter().map(|s| s.to_string()));
            wrapped
        }
        None => args.iter().map(|s| s.to_string()).collect(),
    }
}

fn invocation_response_file_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Check if a compiler flag is C++ only.
fn is_cxx_only_flag(flag: &str) -> bool {
    CXX_ONLY_PREFIXES.iter().any(|p| flag.starts_with(p))
}

/// True when `source` is a C-driver translation unit.
///
/// The C driver owns C *and* assembly: `gcc` preprocesses `.S`
/// (assembler-with-cpp) and assembles `.s`, and the target C flags are the
/// recipe those files expect. Sending them through `g++` instead switches the
/// `#ifdef __cplusplus` branches inside vendored assembly, defines
/// `__cplusplus`, and appends a `-std=gnu++*`/`-fno-rtti` recipe the file was
/// never written for (FastLED/fbuild#1885).
///
/// Case matters, as it does for GCC: `.S` is assembled with the preprocessor
/// and `.s` without, while `.C` is C++. [`crate::library::library_info`] only collects
/// `c`, `S` and `s`, so this is the complete set for library sources. The
/// core/sketch path (`CompilerBase::compile`) already draws the same line;
/// library TUs must not depend on how they entered the build.
fn uses_c_driver(source: &Path) -> bool {
    source
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "c" | "S" | "s"))
}

/// Outcome of a single [`LibCompileBackend::compile`] dispatch.
pub struct LibCompileOutcome {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Pluggable compile dispatch for library TUs (FastLED/fbuild#986).
///
/// The #800 embedded-service migration routed sketch/core compiles through the
/// in-process `ZccacheService`, but library compilation here still shells out
/// via `run_command` (uncached — `compiler_cache` is `None`). `fbuild-packages`
/// cannot depend on `fbuild-build` (which owns the embedded service), so an
/// orchestrator injects the service as a trait object: when a backend is
/// supplied, `compile_one_source` dispatches through it (cached, hits
/// cross-project via #985's project-independent keys) instead of spawning gcc
/// directly. `None` preserves the historical subprocess behavior exactly.
#[async_trait::async_trait]
pub trait LibCompileBackend: Send + Sync {
    /// Compile one TU. `args` are the sanitized flags that follow the compiler
    /// (source/`-o` included); `env` carries the scratch TMP/TEMP + any
    /// `ZCCACHE_WORKTREE_ROOT`.
    async fn compile(
        &self,
        compiler: &Path,
        args: Vec<String>,
        cwd: NormalizedPath,
        env: Vec<(String, String)>,
    ) -> Result<LibCompileOutcome>;
}

/// Compile all source files in a library and produce a static archive.
///
/// - C files compiled with gcc + C-safe flags (no C++ flags)
/// - C++ files compiled with g++ + full flags
/// - Objects archived into `lib{name}.a`
///
/// Returns the archive path, or None if the library is header-only.
#[allow(clippy::too_many_arguments)]
pub async fn compile_library(
    name: &str,
    source_files: &[PathBuf],
    include_dirs: &[PathBuf],
    gcc_path: &Path,
    gxx_path: &Path,
    ar_path: &Path,
    c_flags: &[String],
    cpp_flags: &[String],
    output_dir: &Path,
    verbose: bool,
    compiler_cache: Option<&Path>,
) -> Result<Option<PathBuf>> {
    compile_library_with_jobs(
        name,
        source_files,
        include_dirs,
        gcc_path,
        gxx_path,
        ar_path,
        c_flags,
        cpp_flags,
        output_dir,
        verbose,
        1,
        compiler_cache,
        None,
        None,
    )
    .await
}

/// A build's shared compile job budget. Every compile phase that draws from
/// the same gate runs in one pool, so a library's tail no longer idles cores
/// that another library or the core could use (FastLED/fbuild#1559).
pub type JobGate = std::sync::Arc<tokio::sync::Semaphore>;

/// A fresh gate admitting `jobs` concurrent compiles (at least one).
pub fn job_gate(jobs: usize) -> JobGate {
    std::sync::Arc::new(tokio::sync::Semaphore::new(jobs.max(1)))
}

/// Compile all source files in a library with parallel jobs.
///
/// Uses a gate of its own; [`compile_library_gated`] shares one.
#[allow(clippy::too_many_arguments)]
pub async fn compile_library_with_jobs(
    name: &str,
    source_files: &[PathBuf],
    include_dirs: &[PathBuf],
    gcc_path: &Path,
    gxx_path: &Path,
    ar_path: &Path,
    c_flags: &[String],
    cpp_flags: &[String],
    output_dir: &Path,
    verbose: bool,
    jobs: usize,
    compiler_cache: Option<&Path>,
    // When `Some(workspace_root)`, compiles run workspace-relative (source
    // / `-o` / project `-I` relativized, cwd = workspace) so their zccache
    // keys are stable across project directories and hit the warm cache
    // (FastLED/fbuild#952). `None` keeps the historical absolute-path,
    // ambient-cwd invocation for every caller that hasn't opted in.
    compile_cwd: Option<PathBuf>,
    // When `Some`, dispatch each TU through the embedded zccache service so lib
    // compiles are cached and hit cross-project (FastLED/fbuild#986). `None`
    // keeps the direct-subprocess path for every caller that hasn't opted in.
    backend: Option<std::sync::Arc<dyn LibCompileBackend>>,
) -> Result<Option<PathBuf>> {
    compile_library_gated(
        name,
        source_files,
        include_dirs,
        gcc_path,
        gxx_path,
        ar_path,
        c_flags,
        cpp_flags,
        output_dir,
        verbose,
        &job_gate(jobs),
        compiler_cache,
        compile_cwd,
        backend,
        None,
    )
    .await
}

/// [`compile_library_with_jobs`] drawing its permits from `gate`, so it can
/// share one job budget with the rest of the build (FastLED/fbuild#1559).
///
/// Permits are taken in the spawn loop, in dispatch order: on a multi-thread
/// runtime spawned tasks first run in no particular order. Spawning stops at
/// the first failure; every spawned task is awaited before returning.
#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "baseline, zackees/ci.yml#229"
)]
pub async fn compile_library_link_inputs_gated(
    name: &str,
    source_files: &[PathBuf],
    include_dirs: &[PathBuf],
    gcc_path: &Path,
    gxx_path: &Path,
    ar_path: &Path,
    c_flags: &[String],
    cpp_flags: &[String],
    output_dir: &Path,
    verbose: bool,
    gate: &JobGate,
    compiler_cache: Option<&Path>,
    compile_cwd: Option<PathBuf>,
    backend: Option<std::sync::Arc<dyn LibCompileBackend>>,
    // `Some` overrides the TU-history root; `None` uses the cache root (#1564).
    history_root: Option<&Path>,
    archive: bool,
) -> Result<Vec<PathBuf>> {
    let history_root_owned = history_root
        .map(Path::to_path_buf)
        .unwrap_or_else(fbuild_paths::get_cache_root);
    if source_files.is_empty() {
        tracing::debug!("library {} is header-only, skipping compile", name);
        return Ok(Vec::new());
    }

    let obj_dir = output_dir.join("obj");
    std::fs::create_dir_all(&obj_dir)?;

    for source in source_files {
        let obj = object_path(source, &obj_dir);
        if let Some(parent) = obj.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let include_flags = build_include_flags(include_dirs, output_dir).await?;

    let c_safe_flags: Vec<String> = c_flags
        .iter()
        .filter(|f| !is_cxx_only_flag(f))
        .cloned()
        .collect();

    let cpp_flags = cpp_flags.to_vec();
    // Normalize project-rooted paths once for stable compiler/cache keys (#952).
    let (include_flags, c_safe_flags, cpp_flags) = match compile_cwd.as_deref() {
        Some(cwd) => (
            fbuild_core::path::normalize_flags_for_compile_cwd(&include_flags, cwd),
            fbuild_core::path::normalize_flags_for_compile_cwd(&c_safe_flags, cwd),
            fbuild_core::path::normalize_flags_for_compile_cwd(&cpp_flags, cwd),
        ),
        None => (include_flags, c_safe_flags, cpp_flags),
    };
    let all_objects: Vec<PathBuf> = source_files
        .iter()
        .map(|source| object_path(source, &obj_dir))
        .collect();
    let stale_sources: Vec<(PathBuf, String)> = source_files
        .iter()
        .zip(all_objects.iter())
        .filter_map(|(source, obj)| {
            let signature = compile_signature(
                source,
                gcc_path,
                gxx_path,
                &c_safe_flags,
                &cpp_flags,
                &include_flags,
            );
            if object_needs_rebuild(source, obj, &signature).unwrap_or(true) {
                Some((source.clone(), signature))
            } else {
                None
            }
        })
        .collect();
    let archive_path = output_dir.join(format!("lib{}.a", name));

    if stale_sources.is_empty()
        && (!archive || archive_is_up_to_date(&archive_path, &all_objects).unwrap_or(false))
    {
        tracing::info!(
            "library {} is up to date: {} files -> {}",
            name,
            all_objects.len(),
            archive_path.display()
        );
        return Ok(if archive {
            vec![archive_path]
        } else {
            all_objects
        });
    }

    let mut stale_sources = stale_sources;
    tu_history::dispatch_order_in(
        &history_root_owned,
        &mut stale_sources,
        |(source, signature)| (NormalizedPath::new(source), signature.clone()),
    );
    let total = stale_sources.len();

    let mut tasks = tokio::task::JoinSet::new();
    let compiled_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let obj_dir_owned = obj_dir.clone();
    let gcc_path_owned = gcc_path.to_path_buf();
    let gxx_path_owned = gxx_path.to_path_buf();
    let c_safe_flags_arc = std::sync::Arc::new(c_safe_flags);
    let cpp_flags_arc = std::sync::Arc::new(cpp_flags.clone());
    let include_flags_arc = std::sync::Arc::new(include_flags.clone());
    let name_owned = name.to_string();
    let compiler_cache_owned = compiler_cache.map(|p| p.to_path_buf());
    let compile_cwd_owned = compile_cwd.clone();
    let backend_owned = backend.clone();
    let history_root_arc = std::sync::Arc::new(history_root_owned);

    // Keep the error itself, not just its text: a signal kill must stay
    // recognisable to callers that remember failures (FastLED/fbuild#1628
    // ask 2, #1630), and flattening it to a string erased that.
    let mut first_error: Option<FbuildError> = None;
    for (source, signature) in stale_sources {
        if failed.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let permit = match gate.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(e) => {
                first_error = Some(FbuildError::BuildFailed(format!("semaphore closed: {e}")));
                break;
            }
        };
        // A compile may have failed while this loop waited for the permit.
        if failed.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let obj_dir_t = obj_dir_owned.clone();
        let gcc_t = gcc_path_owned.clone();
        let gxx_t = gxx_path_owned.clone();
        let c_safe_t = c_safe_flags_arc.clone();
        let cpp_t = cpp_flags_arc.clone();
        let inc_t = include_flags_arc.clone();
        let lib_name_t = name_owned.clone();
        let cache_t = compiler_cache_owned.clone();
        let cwd_t = compile_cwd_owned.clone();
        let backend_t = backend_owned.clone();
        let counter = compiled_count.clone();
        let failed_t = failed.clone();
        let history_root_t = history_root_arc.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let started = std::time::Instant::now();
            let result = compile_one_source(
                &source,
                &obj_dir_t,
                &gcc_t,
                &gxx_t,
                &c_safe_t,
                &cpp_t,
                &inc_t,
                &lib_name_t,
                verbose,
                cache_t.as_deref(),
                cwd_t.as_deref(),
                backend_t.as_ref(),
            )
            .await;
            if result.is_err() {
                failed_t.store(true, std::sync::atomic::Ordering::Relaxed);
            } else {
                tu_history::record_in(&history_root_t, &source, &signature, started.elapsed());
            }
            result?;
            let count = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if count.is_multiple_of(20) || count == total {
                tracing::info!("[{}/{}] compiled [{}]", count, total, lib_name_t);
            }
            Ok::<(), FbuildError>(())
        });
    }

    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
            Err(join_err) => {
                if first_error.is_none() {
                    first_error = Some(FbuildError::BuildFailed(format!(
                        "compile task panicked: {join_err}"
                    )));
                }
            }
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }

    let mut all_objects = all_objects;
    all_objects.sort(); // deterministic archive

    if !archive {
        return Ok(all_objects);
    }

    tracing::info!(
        "archiving library {}: {} objects -> {}",
        name,
        all_objects.len(),
        archive_path.display()
    );
    archive_objects(ar_path, &all_objects, &archive_path, archive_timeout()).await?;

    tracing::info!(
        "compiled library {}: {} changed / {} total files -> {}",
        name,
        total,
        all_objects.len(),
        archive_path.display()
    );

    Ok(vec![archive_path])
}

/// Compile an archived library, preserving the default API for existing callers.
#[allow(clippy::too_many_arguments)]
pub async fn compile_library_gated(
    name: &str,
    source_files: &[PathBuf],
    include_dirs: &[PathBuf],
    gcc_path: &Path,
    gxx_path: &Path,
    ar_path: &Path,
    c_flags: &[String],
    cpp_flags: &[String],
    output_dir: &Path,
    verbose: bool,
    gate: &JobGate,
    compiler_cache: Option<&Path>,
    compile_cwd: Option<PathBuf>,
    backend: Option<std::sync::Arc<dyn LibCompileBackend>>,
    history_root: Option<&Path>,
) -> Result<Option<PathBuf>> {
    compile_library_link_inputs_gated(
        name,
        source_files,
        include_dirs,
        gcc_path,
        gxx_path,
        ar_path,
        c_flags,
        cpp_flags,
        output_dir,
        verbose,
        gate,
        compiler_cache,
        compile_cwd,
        backend,
        history_root,
        true,
    )
    .await
    .map(|inputs| inputs.into_iter().next())
}

/// Compile a single source file, returning its object path.
///
/// On Windows, ALL compiler flags are written to a GCC response file (`@file`)
/// to avoid exceeding the 32KB command-line limit (OS error 206).
#[allow(clippy::too_many_arguments)]
async fn compile_one_source(
    source: &Path,
    obj_dir: &Path,
    gcc_path: &Path,
    gxx_path: &Path,
    c_safe_flags: &[String],
    cpp_flags: &[String],
    include_flags: &[String],
    lib_name: &str,
    verbose: bool,
    compiler_cache: Option<&Path>,
    // When `Some`, run the compiler from this workspace root and pass
    // source / `-o` as workspace-relative args, so the zccache key is
    // stable across project directories (FastLED/fbuild#952). When `None`
    // (every non-opted-in caller) the invocation is byte-identical to
    // before: absolute paths, ambient cwd.
    compile_cwd: Option<&Path>,
    // When `Some`, dispatch through the embedded zccache service instead of
    // spawning gcc directly, so lib TUs are cached (FastLED/fbuild#986).
    backend: Option<&std::sync::Arc<dyn LibCompileBackend>>,
) -> Result<PathBuf> {
    let obj = object_path(source, obj_dir);
    let rsp_dir = obj_dir.parent().unwrap_or(obj_dir).join("tmp");

    let (compiler, flags): (&Path, &[String]) = if uses_c_driver(source) {
        (gcc_path, c_safe_flags)
    } else {
        (gxx_path, cpp_flags)
    };
    let rebuild_signature = build_rebuild_signature(compiler, flags, include_flags);

    if verbose {
        tracing::info!(
            "compile [{}]: {}",
            lib_name,
            source.file_name().unwrap_or_default().to_string_lossy()
        );
    }

    // Source and object args: workspace-relative when opted in, else the
    // historical absolute strings.
    let (source_arg, obj_arg) = match compile_cwd {
        Some(cwd) => (
            fbuild_core::path::path_arg_for_compile_cwd(source, cwd),
            fbuild_core::path::path_arg_for_compile_cwd(&obj, cwd),
        ),
        None => (
            source.to_string_lossy().to_string(),
            obj.to_string_lossy().to_string(),
        ),
    };

    // Collect all flags that follow the compiler executable
    let mut all_flags: Vec<String> = Vec::new();
    all_flags.extend_from_slice(flags);
    all_flags.extend_from_slice(include_flags);
    all_flags.extend(["-c".to_string(), source_arg, "-o".to_string(), obj_arg]);

    // Dispatch the compile. With a backend (FastLED/fbuild#986), route through
    // the in-process zccache service — cached, and project-directory-independent
    // via #985 — mirroring fbuild-build's compile_source. Without one, keep the
    // historical direct-subprocess path byte-identical.
    let (exit_code, stderr) = if let Some(backend) = backend {
        let sanitized = fbuild_core::compiler_flags::prepare_flags_for_exec(all_flags);
        // Scratch dir for the compiler's TMP/TEMP: the library's build dir,
        // never the compile cwd, which is the project root for workspace-
        // relative compiles (FastLED/fbuild#1568).
        let scratch = obj_dir.parent().unwrap_or(obj_dir);
        let mut env = fbuild_core::subprocess::compile_env_for_build(scratch).unwrap_or_default();
        if let Some(root) = compile_cwd {
            if root.is_dir() {
                env.push((
                    "ZCCACHE_WORKTREE_ROOT".to_string(),
                    root.to_string_lossy().to_string(),
                ));
            }
        }
        let cwd = compile_cwd
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let cwd = NormalizedPath::new(cwd);
        // No @response-file: the embedded service manages long arg lists itself.
        let outcome = backend.compile(compiler, sanitized, cwd, env).await?;
        (
            outcome.exit_code,
            String::from_utf8_lossy(&outcome.stderr).into_owned(),
        )
    } else {
        // On Windows, put ALL flags in a response file to avoid command-line
        // length limits (OS error 206): `[zccache] <compiler> @response.rsp`.
        let args = if fbuild_core::platform::host::is_windows() {
            let rsp_path = fbuild_core::response_file::write_response_file(
                &all_flags,
                &rsp_dir,
                "lib_compile",
            )
            .await?;
            let rsp_path = invocation_response_file_path(&rsp_path)?;
            let raw_args = [
                compiler.to_string_lossy().to_string(),
                format!("@{}", rsp_path.display()),
            ];
            let raw_refs: Vec<&str> = raw_args.iter().map(|s| s.as_str()).collect();
            wrap_compiler_args(&raw_refs, compiler_cache)
        } else {
            let sanitized = fbuild_core::compiler_flags::prepare_flags_for_exec(all_flags);
            let mut raw_args: Vec<String> = vec![compiler.to_string_lossy().to_string()];
            raw_args.extend(sanitized);
            let raw_refs: Vec<&str> = raw_args.iter().map(|s| s.as_str()).collect();
            wrap_compiler_args(&raw_refs, compiler_cache)
        };
        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        // FastLED/fbuild#966: pin worktree_root on the subprocess path too. The
        // env vec must outlive the borrow passed to run_command.
        let worktree_root = compile_cwd.map(|cwd| cwd.to_string_lossy().to_string());
        let env_pairs: Option<Vec<(&str, &str)>> = worktree_root
            .as_deref()
            .map(|root| vec![("ZCCACHE_WORKTREE_ROOT", root)]);
        // FastLED/fbuild#844: explicit 15 min cap — a single cold-cache
        // templated TU is the worst case that still finishes inside it.
        let result = run_command(
            &args_ref,
            compile_cwd,
            env_pairs.as_deref(),
            Some(fbuild_core::time::REAL_BUILD_TIMEOUT),
        )
        .await?;
        (result.exit_code, result.stderr)
    };

    if exit_code != 0 {
        return Err(compile_exit_error(source, lib_name, exit_code, &stderr));
    }

    std::fs::write(command_hash_path(&obj), rebuild_signature)?;

    Ok(obj)
}

/// The error for a non-zero compiler exit.
///
/// A killed compiler reached no verdict about the source, so its failure gets
/// its own kind and no caller that remembers failures may cache it
/// (FastLED/fbuild#1628 ask 2, #1630). The daemon log is the only place the
/// signal survives after the fact.
fn compile_exit_error(source: &Path, lib_name: &str, exit_code: i32, stderr: &str) -> FbuildError {
    let message = compile_failure_message(source, lib_name, exit_code, stderr);
    match fbuild_core::termination::host_termination(exit_code) {
        Some(termination) => {
            tracing::warn!(
                "compiler for {} in library {} {}",
                source.display(),
                lib_name,
                termination.log_line()
            );
            FbuildError::ProcessTerminated { message, exit_code }
        }
        None => FbuildError::BuildFailed(message),
    }
}

/// The error for a failed library TU. The exit status is always included: a
/// compiler killed by a signal exits non-zero with no stderr, and without it
/// the failure is undiagnosable (FastLED/fbuild#1569). A kill additionally
/// names its signal and says that nothing was compiled and nothing was wrong
/// with the source (FastLED/fbuild#1628 ask 3, #1630) — `-9` alone reads like a
/// compiler crash.
fn compile_failure_message(source: &Path, lib_name: &str, exit_code: i32, stderr: &str) -> String {
    let stderr = stderr.trim_end();
    let detail = if stderr.is_empty() {
        "(the compiler wrote nothing to stderr)"
    } else {
        stderr
    };
    match fbuild_core::termination::host_termination(exit_code) {
        Some(termination) => {
            let label = termination.label();
            let hint = fbuild_core::termination::KILL_HINT;
            format!(
                "failed to compile {} in library {} (exit code {exit_code} = {label}):\n\
                 {detail}\n\n{hint}",
                source.display(),
                lib_name
            )
        }
        None => format!(
            "failed to compile {} in library {} (exit code {exit_code}):\n{detail}",
            source.display(),
            lib_name
        ),
    }
}

fn object_needs_rebuild(source: &Path, object: &Path, signature: &str) -> Result<bool> {
    if !object.exists() {
        return Ok(true);
    }

    let object_meta = std::fs::metadata(object)?;
    let object_time = modified_time(&object_meta)?;
    let actual_signature = std::fs::read_to_string(command_hash_path(object)).unwrap_or_default();
    if actual_signature != signature {
        return Ok(true);
    }
    let depfile = object.with_extension("d");
    if depfile.exists() {
        // A depfile we cannot read is staleness, not a build error: treating it
        // as `Err` aborted the whole incremental build until a manual clean.
        // `fbuild_build_engine::compiler` already swallows the same error with
        // `unwrap_or(true)` (FastLED/fbuild#2355).
        return Ok(dependency_is_newer_than_object(&depfile, object_time).unwrap_or(true));
    }

    let source_meta = std::fs::metadata(source)?;
    Ok(object_time < modified_time(&source_meta)?)
}

fn command_hash_path(object: &Path) -> PathBuf {
    object.with_extension("cmdhash")
}

fn compile_signature(
    source: &Path,
    gcc_path: &Path,
    gxx_path: &Path,
    c_safe_flags: &[String],
    cpp_flags: &[String],
    include_flags: &[String],
) -> String {
    let (compiler, flags): (&Path, &[String]) = if uses_c_driver(source) {
        (gcc_path, c_safe_flags)
    } else {
        (gxx_path, cpp_flags)
    };
    build_rebuild_signature(compiler, flags, include_flags)
}

fn build_rebuild_signature(compiler: &Path, flags: &[String], include_flags: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(compiler.to_string_lossy().as_bytes());
    hasher.update([0]);
    for flag in flags {
        hasher.update(flag.as_bytes());
        hasher.update([0]);
    }
    hasher.update([0xff]);
    for flag in include_flags {
        hasher.update(flag.as_bytes());
        hasher.update([0]);
    }
    format!("{:x}", hasher.finalize())
}

fn dependency_is_newer_than_object(depfile: &Path, object_time: SystemTime) -> Result<bool> {
    // The depfile's OWN mtime is deliberately NOT compared against the object.
    // gcc finalizes the `.d` right after the `.o`, so on a cold build the
    // depfile is always slightly newer and treating that as stale recompiled
    // every library TU once after each cold build (FastLED/fbuild#957, the
    // same rule `compiler.rs` already applies). Only the prerequisites the
    // depfile lists decide staleness.
    for dependency in parse_depfile_paths(depfile)? {
        // A prerequisite that vanished (a header deleted or renamed) must mean
        // "stale", not an `Err` that aborts the incremental build; the
        // build-engine TU check treats the same case as needing a rebuild
        // (FastLED/fbuild#2355).
        let Ok(dep_meta) = std::fs::metadata(&dependency) else {
            return Ok(true);
        };
        let dep_time = modified_time(&dep_meta)?;
        if dep_time > object_time {
            return Ok(true);
        }
    }

    Ok(false)
}

fn parse_depfile_paths(depfile: &Path) -> Result<Vec<PathBuf>> {
    // Shared with `fbuild_build_engine::compiler` so the two rebuild checks
    // tokenize depfiles identically (FastLED/fbuild#2310).
    let text = std::fs::read_to_string(depfile).map_err(|e| {
        FbuildError::BuildFailed(format!("failed to read depfile {}: {e}", depfile.display()))
    })?;
    Ok(fbuild_core::depfile::parse_dependencies(&text)
        .into_iter()
        .map(|dependency| PathBuf::from(OsString::from(dependency)))
        .collect())
}

fn archive_is_up_to_date(archive: &Path, objects: &[PathBuf]) -> Result<bool> {
    if !archive.exists() || objects.is_empty() {
        return Ok(false);
    }

    let archive_time = modified_time(&std::fs::metadata(archive)?)?;
    for object in objects {
        if !object.exists() {
            return Ok(false);
        }
        if archive_time < modified_time(&std::fs::metadata(object)?)? {
            return Ok(false);
        }
    }

    Ok(true)
}

fn modified_time(metadata: &Metadata) -> Result<SystemTime> {
    metadata.modified().map_err(|e| {
        FbuildError::BuildFailed(format!("failed to read file modification time: {e}"))
    })
}

/// Build include flags, using a response file on Windows if needed.
///
/// When there are many include paths (>100), writes a response file.
/// Uses `-iprefix` + `-iwithprefixbefore` for paths sharing a common prefix
/// to keep the total command line under GCC 8.4.0's 32KB CreateProcess limit.
async fn build_include_flags(include_dirs: &[PathBuf], _temp_dir: &Path) -> Result<Vec<String>> {
    let flags: Vec<String> = include_dirs
        .iter()
        .map(|d| format!("-I{}", d.display()))
        .collect();

    if fbuild_core::platform::host::is_windows() && flags.len() > 100 {
        let rsp_dir = _temp_dir.join("tmp");
        let rsp_path =
            fbuild_core::response_file::write_response_file(&flags, &rsp_dir, "lib_includes")
                .await?;
        Ok(vec![format!("@{}", rsp_path.display())])
    } else {
        Ok(flags)
    }
}

/// Default watchdog for one archiver invocation (#844).
///
/// `ar` over a library's object set is normally millisecond work, so a minute
/// is already generous; on a loaded CI runner five fixtures stampeding the box
/// can still exceed it, which turned a merge-queue group red with
/// `Timeout("command timed out after 60s")` and no build defect
/// (FastLED/fbuild#2399).
pub(crate) const DEFAULT_ARCHIVE_TIMEOUT_SECS: u64 = 60;

/// Environment override for [`DEFAULT_ARCHIVE_TIMEOUT_SECS`].
pub(crate) const ARCHIVE_TIMEOUT_ENV: &str = "FBUILD_LIBRARY_ARCHIVE_TIMEOUT_SECS";

/// Effective archiver watchdog: the env override when it is a positive second
/// count, otherwise [`DEFAULT_ARCHIVE_TIMEOUT_SECS`]. Garbage (empty, `0`,
/// `-5`, `1.5`, `60s`) never narrows or removes the hang guard.
fn archive_timeout_from(raw: Option<&str>) -> std::time::Duration {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or_else(
            || std::time::Duration::from_secs(DEFAULT_ARCHIVE_TIMEOUT_SECS),
            std::time::Duration::from_secs,
        )
}

/// Resolve the archiver watchdog from the live environment.
fn archive_timeout() -> std::time::Duration {
    archive_timeout_from(std::env::var(ARCHIVE_TIMEOUT_ENV).ok().as_deref())
}

/// Create a static archive from object files, bounded by `timeout`.
async fn archive_objects(
    ar_path: &Path,
    objects: &[PathBuf],
    output: &Path,
    timeout: std::time::Duration,
) -> Result<()> {
    fbuild_core::archive::create(ar_path, objects, output, "ar", timeout).await
}

/// Compute the object file path for a source file.
fn object_path(source: &Path, obj_dir: &Path) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    // FastLED/fbuild#966: the disambiguating hash must be
    // project-directory-independent — the object filename becomes the `-o`
    // arg that zccache folds into the per-TU context key, so hashing the
    // absolute source path defeats cross-project cache hits. Hash the source
    // relative to the project workspace (parent of `.fbuild/` in obj_dir);
    // sources outside it (global framework/library cache) keep their absolute
    // path, which is already project-independent.
    let hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(object_hash_key(source, obj_dir).as_bytes());
        let result = hasher.finalize();
        format!("{:02x}{:02x}", result[0], result[1])
    };
    obj_dir.join(format!("{}_{}.o", stem, hash))
}

/// Project-workspace-relative key for the object hash (FastLED/fbuild#966).
///
/// Relativizes the source against the project workspace (parent of the
/// `.fbuild/` component in `obj_dir`) through the blessed
/// [`fbuild_core::path::path_arg_for_compile_cwd`], which owns the
/// `strip_prefix` + slash normalization so the object name — and therefore
/// the zccache per-TU key — stays project-directory-independent. Sources
/// outside the workspace (global framework/library cache) keep their
/// absolute path, already project-independent.
fn object_hash_key(source: &Path, obj_dir: &Path) -> String {
    for ancestor in obj_dir.ancestors() {
        if ancestor
            .file_name()
            .map(|n| n == fbuild_core::path::FBUILD_DIR_NAME)
            .unwrap_or(false)
        {
            if let Some(workspace) = ancestor.parent() {
                return fbuild_core::path::path_arg_for_compile_cwd(source, workspace);
            }
            break;
        }
    }
    fbuild_core::path::NormalizedPath::from(source).display_slash()
}

/// Test helper kept here: the sibling test file may not name `PathBuf`.
#[cfg(test)]
fn write_sources(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|n| {
            let p = dir.join(n);
            std::fs::write(&p, "// src").unwrap();
            p
        })
        .collect()
}

#[cfg(test)]
#[path = "library_compiler_tests.rs"]
mod tests;

/// Depfile rebuild checks live in their own file: `library_compiler_tests.rs`
/// is at the 1000-LOC gate's limit (FastLED/fbuild#2310).
#[cfg(test)]
#[path = "library_compiler_depfile_tests.rs"]
mod depfile_tests;

/// Signal-kill reporting lives in its own file: `library_compiler_tests.rs` is
/// at the 1000-LOC gate's limit and these are a separate concern
/// (FastLED/fbuild#1628 ask 3, #1630).
#[cfg(test)]
#[path = "library_compiler_signal_tests.rs"]
mod signal_tests;

#[cfg(test)]
#[path = "library_dispatch_tests.rs"]
mod dispatch_tests;

/// Archiver watchdog budget: default, override and propagation
/// (FastLED/fbuild#2399). Separate file for the same LOC-gate reason.
#[cfg(test)]
#[path = "library_compiler_archive_timeout_tests.rs"]
mod archive_timeout_tests;
