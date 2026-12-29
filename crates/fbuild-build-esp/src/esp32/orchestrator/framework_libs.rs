//! Compile selected framework built-in libraries (WiFi, FS, SPIFFS, Network,
//! etc.) shipped under `framework/libraries/<lib>/src/`.
//!
//! The ESP32 linker cannot reliably garbage-collect every bundled Arduino
//! library: Matter carries global roots that pull its full networking stack into
//! otherwise empty sketches. Callers must therefore pass only the libraries
//! selected by the active-branch LDF resolver (FastLED/fbuild#1449).
//!
//! The work is split in three so the compiles can share the build's one job
//! pool with everything else (FastLED/fbuild#1559):
//! 1. [`prepare_framework_libs`] (sync): cache eviction/hydration, cache hits
//!    and failure-marker skips; decides what still needs compiling.
//! 2. [`FwLibsPlan::compile`] (async): compiles every pending library
//!    concurrently on a shared [`JobGate`]. Touches no perf/build-log state.
//! 3. [`FwLibsPlan::finish`] (sync): applies the outcomes in selected-library
//!    order — cache stores, failure markers, perf checkpoints, build log — and
//!    returns the archives in exactly the order the old serial loop produced.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fbuild_core::Result;
use fbuild_packages::Framework;
use fbuild_packages::library::library_compiler::{JobGate, LibCompileBackend};

use super::super::esp32_compiler::Esp32Compiler;
use super::super::mcu_config::Esp32McuConfig;
use super::framework_library_cache::{FrameworkLibraryCache, hydrate_summary, store_summary};
use super::helpers::{
    framework_failure_marker, framework_signature, record_failed_framework_lib,
    should_skip_failed_framework_lib,
};
use crate::BuildParams;
use crate::flag_overlay::LanguageExtraFlags;
use crate::perf_log::PerfTimer;

/// Everything a framework-library compile needs, fixed before compiling.
pub(super) struct FwLibsContext {
    pub build_dir: PathBuf,
    pub include_dirs: Vec<PathBuf>,
    pub gcc_path: PathBuf,
    pub gxx_path: PathBuf,
    pub ar_path: PathBuf,
    pub c_flags: Vec<String>,
    pub cpp_flags: Vec<String>,
    /// Failure-marker signature (include dirs + flags).
    pub signature: String,
    pub verbose: bool,
    pub compiler_cache: Option<PathBuf>,
    pub compile_cwd: Option<PathBuf>,
    pub backend: Arc<dyn LibCompileBackend>,
    pub cache: FrameworkLibraryCache,
    pub archive_override: Option<bool>,
}

/// One selected library that yields an archive (or may), in selection order.
enum FwLibEntry {
    /// The archive is already in the build dir (built earlier or hydrated).
    Cached { archive: PathBuf },
    /// Needs compiling.
    Compile {
        name: String,
        index: usize,
        sources: Vec<PathBuf>,
        include_dirs: Vec<PathBuf>,
        marker: PathBuf,
        archive: bool,
    },
}

/// Framework libraries resolved against the cache; see the module docs.
pub(super) struct FwLibsPlan {
    /// `None` when the framework ships no libraries dir (or `clean_only`).
    ctx: Option<FwLibsContext>,
    entries: Vec<FwLibEntry>,
    /// Time spent in [`prepare_framework_libs`].
    prepare_elapsed: Duration,
}

/// Result of [`FwLibsPlan::compile`]: one outcome per [`FwLibEntry::Compile`]
/// (in entry order), plus the compile's own wall time.
pub(super) struct FwLibsCompiled {
    outcomes: Vec<Result<Vec<PathBuf>>>,
    elapsed: Duration,
}

/// Resolve the LDF-selected framework libraries for this build: flags,
/// cache hydrate, cache hits and failure skips. `already_compiled` names the
/// archives a `lib_deps` / project library provides, which are skipped.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_framework_libs(
    params: &BuildParams,
    perf: &mut PerfTimer,
    framework: &fbuild_packages::library::Esp32Framework,
    toolchain: &fbuild_packages::toolchain::Esp32Toolchain,
    mcu_config: &Esp32McuConfig,
    board: &fbuild_config::BoardConfig,
    build_unflags: &[String],
    eh_frame_policy: crate::eh_frame_policy::EhFramePolicy,
    core_compile_includes: &[PathBuf],
    project_includes: &[PathBuf],
    user_overlay: &LanguageExtraFlags,
    build_dir: &Path,
    compiler_cache: Option<&Path>,
    all_framework_libraries: &[fbuild_packages::library::FrameworkLibrary],
    selected_libraries: &[fbuild_packages::library::FrameworkLibrary],
    already_compiled: &HashSet<String>,
    build_log: &mut fbuild_core::BuildLog,
    archive_override: Option<bool>,
) -> Result<FwLibsPlan> {
    use fbuild_packages::Toolchain;

    let started = Instant::now();
    perf.checkpoint("fw-libs-start");
    let builtin_libs_dir = framework.get_libraries_dir();
    if !builtin_libs_dir.is_dir() {
        return Ok(FwLibsPlan::empty(started.elapsed()));
    }

    let fw_libs_build_dir = build_dir.join("fw_libs");
    std::fs::create_dir_all(&fw_libs_build_dir)?;

    // Compile framework libs workspace-relative so their zccache keys are
    // stable across project directories and hit the warm cache instead of
    // recompiling ~150s on every fresh project (FastLED/fbuild#952).
    let fw_compile_cwd =
        fbuild_core::path::compile_cwd_from_output(&fw_libs_build_dir.join("obj").join("_probe.o"));

    // FastLED/fbuild#2734, #2735: decouple framework-lib flags & includes from
    // sketch-only macros and unrelated lib_deps/project headers.
    let core_dir = framework.get_core_dir(&board.core);
    let variant_dir = framework.get_variant_dir(&board.variant);
    let mut filter_roots: Vec<&Path> = vec![builtin_libs_dir.as_path(), core_dir.as_path()];
    if variant_dir.is_dir() {
        filter_roots.push(variant_dir.as_path());
    }
    let (fw_user_overlay, _) =
        crate::macro_scope::filter_overlay_for_roots(user_overlay, &filter_roots);

    let mut fw_base_includes = core_compile_includes.to_vec();
    for shadow in super::include_scope::project_shadowing_include_dirs(
        project_includes,
        &[builtin_libs_dir.as_path()],
        core_compile_includes,
    ) {
        let p = shadow.into_path_buf();
        if !fw_base_includes.contains(&p) {
            fw_base_includes.push(p);
        }
    }

    let mut fw_defines = board.get_defines();
    fw_defines.extend(mcu_config.defines_map());

    let fw_compiler = Esp32Compiler::with_temp_dir(
        toolchain.get_gcc_path(),
        toolchain.get_gxx_path(),
        mcu_config.clone(),
        &board.f_cpu,
        fw_defines,
        fw_base_includes.clone(),
        params.profile,
        params.verbose,
        build_dir.join("tmp"),
    )
    .with_build_unflags(build_unflags.to_vec())
    .with_eh_frame_policy(eh_frame_policy);
    let (fw_c_flags, fw_cpp_flags) =
        super::library_flags::library_compile_flags(&fw_compiler, &fw_user_overlay, build_unflags);
    let fw_signature = framework_signature(&fw_base_includes, &fw_c_flags, &fw_cpp_flags);
    let mut extra_header_roots: Vec<&Path> = vec![core_dir.as_path()];
    if variant_dir.is_dir() {
        extra_header_roots.push(variant_dir.as_path());
    }
    let cache = FrameworkLibraryCache::new_with_scope(
        &params.project_dir,
        params.profile,
        &fw_signature,
        &builtin_libs_dir,
        &extra_header_roots,
        project_includes,
    );
    // Use gcc-ar for LTO archives so the linker-plugin index is written.
    let ar_path = crate::pipeline::pick_archiver(
        &toolchain.get_ar_path(),
        &toolchain.get_gcc_ar_path(),
        &fw_c_flags,
        &fw_cpp_flags,
    )
    .to_path_buf();
    let ctx = FwLibsContext {
        build_dir: fw_libs_build_dir,
        include_dirs: fw_base_includes,
        gcc_path: toolchain.get_gcc_path(),
        gxx_path: toolchain.get_gxx_path(),
        ar_path,
        c_flags: fw_c_flags,
        cpp_flags: fw_cpp_flags,
        signature: fw_signature,
        verbose: params.verbose,
        compiler_cache: compiler_cache.map(Path::to_path_buf),
        compile_cwd: fw_compile_cwd,
        // FastLED/fbuild#986: route framework-lib TU compiles through the
        // in-process embedded zccache service (the same path sketch/core use)
        // so they are cached and hit cross-project via #985's
        // project-independent keys.
        backend: Arc::new(crate::compile_backend::EmbeddedLibBackend),
        cache,
        archive_override,
    };
    let mut plan = FwLibsPlan::new_with_all_libs(
        ctx,
        all_framework_libraries,
        selected_libraries,
        already_compiled,
        params.clean_all,
        params.clean_only,
        perf,
        build_log,
    )?;
    plan.prepare_elapsed = started.elapsed();
    Ok(plan)
}

impl FwLibsPlan {
    fn empty(prepare_elapsed: Duration) -> Self {
        Self {
            ctx: None,
            entries: Vec::new(),
            prepare_elapsed,
        }
    }

    /// Evict (`clean_all`) / hydrate the cache, then classify each selected
    /// library in order: skipped, already archived, or to compile.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new(
        ctx: FwLibsContext,
        selected_libraries: &[fbuild_packages::library::FrameworkLibrary],
        already_compiled: &HashSet<String>,
        clean_all: bool,
        clean_only: bool,
        perf: &mut PerfTimer,
        build_log: &mut fbuild_core::BuildLog,
    ) -> Result<Self> {
        Self::new_with_all_libs(
            ctx,
            selected_libraries,
            selected_libraries,
            already_compiled,
            clean_all,
            clean_only,
            perf,
            build_log,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_one_library(
        ctx: &FwLibsContext,
        library: &fbuild_packages::library::FrameworkLibrary,
        all_framework_libraries: &[fbuild_packages::library::FrameworkLibrary],
        lib_name: String,
        seen: usize,
        perf: &mut PerfTimer,
        hydrated_count: &mut usize,
    ) -> Result<Option<FwLibEntry>> {
        let archive = ctx.build_dir.join(format!("lib{}.a", lib_name));
        let archive_enabled = fbuild_packages::library::library_info::InstalledLibrary::new(
            &library.dir,
            &library.name,
        )
        .archive_enabled(ctx.archive_override)?;
        if archive_enabled {
            if ctx.archive_override != Some(false)
                && ctx.cache.hydrate_library(&lib_name, &ctx.build_dir)?
            {
                *hydrated_count += 1;
            }
            if archive.exists() {
                if perf.is_active() {
                    perf.checkpoint(format!("fw-lib-cache-hit name={} index={}", lib_name, seen));
                }
                return Ok(Some(FwLibEntry::Cached { archive }));
            }
        }
        let sources = &library.source_files;
        if sources.is_empty() {
            return Ok(None);
        }
        let marker = framework_failure_marker(&ctx.build_dir, &lib_name);
        if should_skip_failed_framework_lib(&marker, &ctx.signature, sources)? {
            if perf.is_active() {
                perf.checkpoint(format!(
                    "fw-lib-skip-failed name={} index={} sources={}",
                    lib_name,
                    seen,
                    sources.len()
                ));
            }
            tracing::debug!(
                "skipping previously failed framework library '{}'",
                lib_name
            );
            return Ok(None);
        }
        if ctx.cache.has_failed(&lib_name) {
            if perf.is_active() {
                perf.checkpoint(format!(
                    "fw-lib-cache-skip-failed name={} index={}",
                    lib_name, seen
                ));
            }
            return Ok(None);
        }
        if perf.is_active() {
            perf.checkpoint(format!(
                "fw-lib-compile-queued name={} index={} sources={}",
                lib_name,
                seen,
                sources.len()
            ));
        }
        let lib_includes =
            scoped_fw_lib_includes(&ctx.include_dirs, library, all_framework_libraries);
        Ok(Some(FwLibEntry::Compile {
            archive: archive_enabled,
            name: lib_name,
            index: seen,
            sources: sources.clone(),
            include_dirs: lib_includes,
            marker,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_with_all_libs(
        ctx: FwLibsContext,
        all_framework_libraries: &[fbuild_packages::library::FrameworkLibrary],
        selected_libraries: &[fbuild_packages::library::FrameworkLibrary],
        already_compiled: &HashSet<String>,
        clean_all: bool,
        clean_only: bool,
        perf: &mut PerfTimer,
        build_log: &mut fbuild_core::BuildLog,
    ) -> Result<Self> {
        if clean_all {
            remove_framework_cache(&ctx.cache);
        }
        if clean_only {
            return Ok(Self::empty(Duration::ZERO));
        }

        let mut hydrated_count = 0usize;
        let mut entries = Vec::new();
        let mut seen = 0;
        for library in selected_libraries {
            let lib_name = library.name.to_lowercase();
            if already_compiled.contains(&lib_name) {
                continue;
            }
            seen += 1;
            if let Some(entry) = Self::plan_one_library(
                &ctx,
                library,
                all_framework_libraries,
                lib_name,
                seen,
                perf,
                &mut hydrated_count,
            )? {
                entries.push(entry);
            }
        }
        build_log.push(hydrate_summary(&Ok(hydrated_count)));
        log_hydrated_framework_libs(hydrated_count);
        Ok(Self {
            ctx: Some(ctx),
            entries,
            prepare_elapsed: Duration::ZERO,
        })
    }

    /// Compile every pending library concurrently, each translation unit
    /// drawing a permit from `gate`. A failing library does not stop the
    /// others: framework-library failures are tolerated (see [`Self::finish`]).
    pub(super) async fn compile(&self, gate: &JobGate) -> FwLibsCompiled {
        let started = Instant::now();
        let Some(ctx) = &self.ctx else {
            return FwLibsCompiled {
                outcomes: Vec::new(),
                elapsed: Duration::ZERO,
            };
        };
        let compiles = self.entries.iter().filter_map(|entry| match entry {
            FwLibEntry::Cached { .. } => None,
            FwLibEntry::Compile {
                name,
                sources,
                include_dirs,
                archive,
                ..
            } => Some(async move {
                fbuild_packages::library::library_compiler::compile_library_link_inputs_gated(
                    name,
                    sources,
                    include_dirs,
                    &ctx.gcc_path,
                    &ctx.gxx_path,
                    &ctx.ar_path,
                    &ctx.c_flags,
                    &ctx.cpp_flags,
                    &ctx.build_dir,
                    ctx.verbose,
                    gate,
                    ctx.compiler_cache.as_deref(),
                    ctx.compile_cwd.clone(),
                    Some(ctx.backend.clone()),
                    None,
                    *archive,
                )
                .await
            }),
        });
        // join_all runs every compile to completion even if one fails.
        let outcomes = futures::future::join_all(compiles).await;
        FwLibsCompiled {
            outcomes,
            elapsed: started.elapsed(),
        }
    }

    /// Apply compile outcomes in selected-library order and return the
    /// archives to link, cache hits and fresh compiles interleaved exactly as
    /// selected. Failures are recorded (failure marker + cache) and skipped:
    /// some framework libraries do not build for every chip, and the linker
    /// reports any symbol that was actually needed.
    #[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
    pub(super) fn finish(
        self,
        compiled: FwLibsCompiled,
        perf: &mut PerfTimer,
        build_log: &mut fbuild_core::BuildLog,
    ) -> Vec<PathBuf> {
        let finish_started = Instant::now();
        let mut archives = Vec::new();
        let Some(ctx) = self.ctx else {
            perf.record("fw-libs", self.prepare_elapsed + compiled.elapsed);
            perf.checkpoint("fw-libs-finish");
            return archives;
        };
        let mut outcomes = compiled.outcomes.into_iter();
        let mut stored = 0;
        for entry in self.entries {
            let (name, index, marker) = match entry {
                FwLibEntry::Cached { archive } => {
                    archives.push(archive);
                    continue;
                }
                FwLibEntry::Compile {
                    name,
                    index,
                    marker,
                    ..
                } => (name, index, marker),
            };
            let outcome = outcomes.next().unwrap_or_else(|| {
                Err(fbuild_core::FbuildError::BuildFailed(
                    "framework library was not compiled".into(),
                ))
            });
            match outcome {
                Ok(inputs) => {
                    let _ = std::fs::remove_file(&marker);
                    for archive in &inputs {
                        if archive
                            .extension()
                            .is_some_and(|extension| extension == "a")
                        {
                            let _ = ctx.cache.mark_library_local_fresh(&name, &ctx.build_dir);
                            match ctx.cache.store_archive(archive) {
                                Ok(()) => stored += 1,
                                Err(error) => {
                                    tracing::warn!(
                                        "failed to cache framework library {}: {}",
                                        name,
                                        error
                                    )
                                }
                            }
                        }
                    }
                    archives.extend(inputs);
                    if perf.is_active() {
                        perf.checkpoint(format!(
                            "fw-lib-compile-finish name={} index={} count={}",
                            name,
                            index,
                            archives.len()
                        ));
                    }
                }
                Err(e) => {
                    if perf.is_active() {
                        perf.checkpoint(format!(
                            "fw-lib-compile-error name={} index={}",
                            name, index
                        ));
                    }
                    tracing::debug!("framework library {} failed to compile: {}", name, e);
                    if e.is_signal_kill() {
                        // A kill is not a verdict about this library: the
                        // compiler never evaluated it and wrote no diagnostic.
                        // Remembering it would replay the kill on every later
                        // build (both markers are consulted before compiling),
                        // so a retry could never recover (FastLED/fbuild#1628
                        // ask 2, #1630).
                        tracing::warn!(
                            "framework library {} was killed before any diagnostic; \
                             not remembering the failure so the next build retries",
                            name
                        );
                        continue;
                    }
                    record_failed_framework_lib(&marker, &ctx.signature, &e.to_string());
                    if let Err(error) = ctx.cache.record_failure(&name) {
                        tracing::warn!(
                            "failed to cache framework library failure {}: {}",
                            name,
                            error
                        );
                    }
                }
            }
        }

        if !archives.is_empty() {
            tracing::info!("compiled {} framework built-in libraries", archives.len());
        }
        build_log.push(store_summary(stored));
        perf.record(
            "fw-libs",
            self.prepare_elapsed + compiled.elapsed + finish_started.elapsed(),
        );
        perf.checkpoint("fw-libs-finish");
        archives
    }
}

fn remove_framework_cache(cache: &FrameworkLibraryCache) {
    match cache.remove() {
        Ok(()) => tracing::info!("removed ESP32 framework library cache"),
        Err(error) => tracing::warn!("failed to remove ESP32 framework library cache: {}", error),
    }
}

fn log_hydrated_framework_libs(hydrated_count: usize) {
    if hydrated_count > 0 {
        tracing::info!(
            "hydrated {} cached ESP32 framework library archives",
            hydrated_count
        );
    }
}

fn scoped_fw_lib_includes(
    base_includes: &[PathBuf],
    library: &fbuild_packages::library::FrameworkLibrary,
    all_framework_libraries: &[fbuild_packages::library::FrameworkLibrary],
) -> Vec<PathBuf> {
    let mut lib_includes = base_includes.to_vec();
    for inc in super::include_scope::framework_lib_transitive_include_dirs(
        library,
        all_framework_libraries,
    ) {
        let p = inc.into_path_buf();
        if !lib_includes.contains(&p) {
            lib_includes.push(p);
        }
    }
    lib_includes
}

#[cfg(test)]
#[path = "framework_libs_tests.rs"]
pub(super) mod tests;
