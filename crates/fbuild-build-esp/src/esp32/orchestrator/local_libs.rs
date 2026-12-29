//! Compile local libraries from the project's `lib/` directory (PlatformIO convention).

use std::path::{Path, PathBuf};

use fbuild_core::Result;
use fbuild_packages::library::library_compiler::JobGate;

use super::super::esp32_compiler::Esp32Compiler;
use crate::flag_overlay::LanguageExtraFlags;

#[allow(clippy::too_many_arguments)]
async fn compile_one_local_library(
    library: &fbuild_packages::library::FrameworkLibrary,
    project_dir: &Path,
    src_dir: &Path,
    lib_build_dir: &Path,
    include_dirs: &[PathBuf],
    gcc_path: &Path,
    gxx_path: &Path,
    archiver: &Path,
    c_flags: &[String],
    cpp_flags: &[String],
    verbose: bool,
    gate: &JobGate,
    compiler_cache: Option<&Path>,
    archive_override: Option<bool>,
) -> Result<Vec<PathBuf>> {
    let archive =
        fbuild_packages::library::library_info::InstalledLibrary::new(&library.dir, &library.name)
            .archive_enabled(archive_override)?;
    if archive {
        let project_dir_owned = project_dir.to_path_buf();
        let src_dir_owned = src_dir.to_path_buf();
        let lib_name = library.name.clone();
        let lib_dir = library.dir.clone();
        let source_files = library.source_files.clone();
        let include_dirs_owned = include_dirs.to_vec();
        let gcc_owned = gcc_path.to_path_buf();
        let gxx_owned = gxx_path.to_path_buf();
        let ar_owned = archiver.to_path_buf();
        let c_flags_owned = c_flags.to_vec();
        let cpp_flags_owned = cpp_flags.to_vec();
        let lib_build_owned = lib_build_dir.to_path_buf();
        let hydrated = tokio::task::spawn_blocking(move || {
            let inputs = super::lib_archive_cache::LibArchiveInputs {
                project_dir: &project_dir_owned,
                src_dir: &src_dir_owned,
                lib_name: &lib_name,
                lib_dir: &lib_dir,
                source_files: &source_files,
                include_dirs: &include_dirs_owned,
                gcc_path: &gcc_owned,
                gxx_path: &gxx_owned,
                ar_path: &ar_owned,
                c_flags: &c_flags_owned,
                cpp_flags: &cpp_flags_owned,
            };
            super::lib_archive_cache::try_hydrate_library(&inputs, &lib_build_owned)
        })
        .await
        .ok()
        .flatten();
        if let Some(cached) = hydrated {
            return Ok(vec![cached.into_path_buf()]);
        }
    }
    let inputs = fbuild_packages::library::library_compiler::compile_library_link_inputs_gated(
        &library.name,
        &library.source_files,
        include_dirs,
        gcc_path,
        gxx_path,
        archiver,
        c_flags,
        cpp_flags,
        lib_build_dir,
        verbose,
        gate,
        compiler_cache,
        None,
        None,
        None,
        archive,
    )
    .await?;
    if archive {
        if let Some(a_path) = inputs
            .iter()
            .find(|p| p.extension().is_some_and(|e| e == "a"))
            .cloned()
        {
            let project_dir_owned = project_dir.to_path_buf();
            let src_dir_owned = src_dir.to_path_buf();
            let lib_name = library.name.clone();
            let lib_dir = library.dir.clone();
            let source_files = library.source_files.clone();
            let include_dirs_owned = include_dirs.to_vec();
            let gcc_owned = gcc_path.to_path_buf();
            let gxx_owned = gxx_path.to_path_buf();
            let ar_owned = archiver.to_path_buf();
            let c_flags_owned = c_flags.to_vec();
            let cpp_flags_owned = cpp_flags.to_vec();
            let lib_build_owned = lib_build_dir.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                let cache_inputs = super::lib_archive_cache::LibArchiveInputs {
                    project_dir: &project_dir_owned,
                    src_dir: &src_dir_owned,
                    lib_name: &lib_name,
                    lib_dir: &lib_dir,
                    source_files: &source_files,
                    include_dirs: &include_dirs_owned,
                    gcc_path: &gcc_owned,
                    gxx_path: &gxx_owned,
                    ar_path: &ar_owned,
                    c_flags: &c_flags_owned,
                    cpp_flags: &cpp_flags_owned,
                };
                super::lib_archive_cache::store_library(&cache_inputs, &lib_build_owned, &a_path);
            })
            .await;
        }
    }
    Ok(inputs)
}

/// Compile each selected `lib/` library as an archive. `libraries` comes from
/// [`crate::framework_libs::select_local_libraries`], so a library nothing
/// includes is never compiled (FastLED/fbuild#1410).
///
/// All libraries compile concurrently, each translation unit drawing a permit
/// from the build's shared `gate` (FastLED/fbuild#1559). Archives come back in
/// library order (the link order); the first failure in that order is the
/// error, reported once every library has finished.
#[allow(clippy::too_many_arguments)]
pub(super) async fn compile_local_libraries(
    libraries: &[fbuild_packages::library::FrameworkLibrary],
    project_dir: &Path,
    src_dir: &Path,
    build_dir: &Path,
    compiler: &Esp32Compiler,
    toolchain: &fbuild_packages::toolchain::Esp32Toolchain,
    core_compile_includes: &[PathBuf],
    all_framework_libs: &[fbuild_packages::library::FrameworkLibrary],
    extra_include_dirs: &[PathBuf],
    macro_roots: &[&Path],
    src_overlay: &LanguageExtraFlags,
    gate: &JobGate,
    verbose: bool,
    compiler_cache: Option<&Path>,
    archive_override: Option<bool>,
) -> Result<Vec<PathBuf>> {
    use fbuild_packages::Toolchain;

    let unflags = crate::compiler::Compiler::build_unflags(compiler);
    let ar_path = toolchain.get_ar_path();
    let gcc_ar_path = toolchain.get_gcc_ar_path();
    let gcc_path = toolchain.get_gcc_path();
    let gxx_path = toolchain.get_gxx_path();

    let compiles = libraries
        .iter()
        .filter(|library| !library.source_files.is_empty())
        .map(|library| {
            // FastLED/fbuild#2734: filter sketch-only defines (e.g. -DPIR_PIN=7
            // from build_flags or build_src_flags) out of local `lib/` libraries
            // like `lib/FastLED` unless referenced by the library, core, variant,
            // framework libs, sibling `lib/`, `lib_deps`, or `include/`.
            let mut lib_roots: Vec<&Path> = macro_roots.to_vec();
            if !lib_roots.contains(&library.dir.as_path()) {
                lib_roots.push(library.dir.as_path());
            }
            let (lib_overlay, _) =
                crate::macro_scope::filter_overlay_for_roots(src_overlay, &lib_roots);
            let (c_flags, cpp_flags) =
                super::library_flags::library_compile_flags(compiler, &lib_overlay, unflags);
            let archiver =
                crate::pipeline::pick_archiver(&ar_path, &gcc_ar_path, &c_flags, &cpp_flags)
                    .to_path_buf();
            let lib_build_dir = build_dir.join("lib").join(&library.name);
            let scoped_includes: Vec<PathBuf> = super::include_scope::scoped_local_lib_includes(
                library,
                core_compile_includes,
                all_framework_libs,
                libraries,
                extra_include_dirs,
                src_dir,
            )
            .into_iter()
            .map(fbuild_core::path::NormalizedPath::into_path_buf)
            .collect();
            tracing::info!(
                "compiling local library '{}': {} source files",
                library.name,
                library.source_files.len()
            );
            let (gcc_path, gxx_path) = (&gcc_path, &gxx_path);
            async move {
                let result = compile_one_local_library(
                    library,
                    project_dir,
                    src_dir,
                    &lib_build_dir,
                    &scoped_includes,
                    gcc_path,
                    gxx_path,
                    &archiver,
                    &c_flags,
                    &cpp_flags,
                    verbose,
                    gate,
                    compiler_cache,
                    archive_override,
                )
                .await;
                (library.name.as_str(), result)
            }
        });
    // join_all runs every compile to completion even if one fails.
    let outcomes = futures::future::join_all(compiles).await;

    let mut archives = Vec::new();
    for (lib_name, outcome) in outcomes {
        match outcome {
            Ok(inputs) => archives.extend(inputs),
            Err(e) => {
                return Err(fbuild_core::FbuildError::BuildFailed(format!(
                    "local library '{}' failed to compile: {}",
                    lib_name, e
                )));
            }
        }
    }
    Ok(archives)
}

/// The project's own `src/` compiled as a library archive when the project
/// root carries `library.json`/`library.properties` (e.g. FastLED building an
/// example); shared with the sequential pipeline via
/// [`crate::pipeline::compile_project_as_library`].
pub(super) struct ProjectLibrary {
    c_flags: Vec<String>,
    cpp_flags: Vec<String>,
    ar_path: PathBuf,
    /// `lib/*` names, so a collision with the project-as-library is detected.
    existing_lib_names: std::collections::HashSet<String>,
    jobs: usize,
}

impl ProjectLibrary {
    /// Flags as the sketch sees them: SDK defines + user flags, so the
    /// archive matches what sketch sources compile against.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        params: &crate::BuildParams,
        toolchain: &fbuild_packages::toolchain::Esp32Toolchain,
        mcu_config: &super::super::mcu_config::Esp32McuConfig,
        board: &fbuild_config::BoardConfig,
        build_unflags: &[String],
        eh_frame_policy: crate::eh_frame_policy::EhFramePolicy,
        include_dirs: &[PathBuf],
        src_overlay: &LanguageExtraFlags,
        build_dir: &Path,
    ) -> Self {
        use fbuild_packages::Toolchain;

        let mut defines = board.get_defines();
        defines.extend(mcu_config.defines_map());
        let compiler = Esp32Compiler::with_temp_dir(
            toolchain.get_gcc_path(),
            toolchain.get_gxx_path(),
            mcu_config.clone(),
            &board.f_cpu,
            defines,
            include_dirs.to_vec(),
            params.profile,
            params.verbose,
            build_dir.join("tmp"),
        )
        .with_build_unflags(build_unflags.to_vec())
        .with_eh_frame_policy(eh_frame_policy);
        let (c_flags, cpp_flags) =
            super::library_flags::library_compile_flags(&compiler, src_overlay, build_unflags);

        let mut existing_lib_names = std::collections::HashSet::new();
        if let Ok(entries) = std::fs::read_dir(params.project_dir.join("lib")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        existing_lib_names.insert(name.to_lowercase());
                    }
                }
            }
        }

        // Use gcc-ar for LTO archives so the linker-plugin index is written.
        let ar_path = crate::pipeline::pick_archiver(
            &toolchain.get_ar_path(),
            &toolchain.get_gcc_ar_path(),
            &c_flags,
            &cpp_flags,
        )
        .to_path_buf();
        Self {
            c_flags,
            cpp_flags,
            ar_path,
            existing_lib_names,
            jobs: crate::parallel::effective_jobs(params.jobs),
        }
    }

    /// The archive name (`lib{name}.a`) this produces, if any, before compiling.
    pub(super) fn name(
        &self,
        project_dir: &Path,
        src_dir: &Path,
    ) -> fbuild_core::Result<Option<String>> {
        crate::pipeline::project_library_name(project_dir, src_dir, &self.existing_lib_names)
    }

    /// Compile on the build's shared `gate`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn compile(
        &self,
        project_dir: &Path,
        src_dir: &Path,
        build_dir: &Path,
        toolchain: &fbuild_packages::toolchain::Esp32Toolchain,
        include_dirs: &[PathBuf],
        verbose: bool,
        compiler_cache: Option<&Path>,
        gate: &JobGate,
        archive_override: Option<bool>,
    ) -> Result<Vec<PathBuf>> {
        use fbuild_packages::Toolchain;

        let gcc_path = toolchain.get_gcc_path();
        let gxx_path = toolchain.get_gxx_path();
        let env = crate::pipeline::LibraryBuildEnv {
            gcc_path: &gcc_path,
            gxx_path: &gxx_path,
            ar_path: &self.ar_path,
            c_flags: &self.c_flags,
            cpp_flags: &self.cpp_flags,
            include_dirs,
            verbose,
            jobs: self.jobs,
            compiler_cache,
        };
        crate::pipeline::compile_project_as_library_link_inputs(
            project_dir,
            src_dir,
            build_dir,
            &env,
            &self.existing_lib_names,
            gate,
            archive_override,
        )
        .await
    }
}

#[cfg(test)]
#[path = "local_libs_tests.rs"]
mod tests;
