//! `impl BuildOrchestrator for Esp32Orchestrator` â€” the high-level build flow.
//!
//! Most heavy work delegates to sibling submodules (`packages`, `framework_libs`,
//! `local_libs`, `boot_artifacts`, `embed_stage`, `helpers`).

use std::time::Instant;

use fbuild_build_engine::framework_libs::resolve_framework_library_selection_active_declared_with_extra;
use fbuild_core::{Platform, Result};
use fbuild_packages::Framework;

use super::super::esp32_compiler::Esp32Compiler;
use super::super::esp32_linker::Esp32Linker;
use super::super::espidf_delegate::{self, EspBuildSystem};
use super::super::fixups;
use super::super::mcu_config::get_mcu_config;
use super::Esp32Orchestrator;
use super::boot_artifacts::prepare_boot_artifacts;
use super::cdc::warn_if_cdc_on_boot;
use super::embed_stage::stage_embed_files;
use super::fingerprint::Esp32FingerprintMetadata;
use super::framework_libs::prepare_framework_libs;
use super::helpers::{
    SdkIncludeFarm, apply_effective_define_flags, compile_db_is_current, compile_include_dirs,
    framework_macro_prefix_map, prepare_build_system, profile_label,
};
use super::local_libs::compile_local_libraries;
use super::packages::resolve_pioarduino_packages;
use super::prefix_map;

use crate::build_fingerprint::{
    BUILD_FINGERPRINT_VERSION, FastPathCheckInputs, FastPathContract, FastPathPersistInputs,
    expected_fast_path_artifacts, stable_hash_with_build_config,
};
use crate::compiler::Compiler as _;
use crate::linker::LinkerScripts;
use crate::{BuildOrchestrator, BuildParams, BuildResult, SourceScanner};

#[async_trait::async_trait]
impl BuildOrchestrator for Esp32Orchestrator {
    fn platform(&self) -> Platform {
        Platform::Espressif32
    }

    #[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
    async fn build(&self, params: &BuildParams) -> Result<BuildResult> {
        let config = fbuild_config::PlatformIOConfig::from_path_with_overrides(
            &params.project_dir.join("platformio.ini"),
            fbuild_config::PioEnvOverrides::from_map(params.pio_env.clone()),
        )?;
        let build_system = prepare_build_system(&config, &params.env_name)?;

        let start = Instant::now();
        // Env-gated per-phase timer (FBUILD_PERF_LOG=1); zero overhead when unset.
        let mut perf = crate::perf_log::PerfTimer::new("esp32-orchestrator");
        // Wrapper-binary discovery removed in FastLED/fbuild#800 â€” every
        // compile dispatches through the embedded zccache service.
        let compiler_cache: Option<std::path::PathBuf> = None;
        // 1-2. Parse config, load board, setup build dirs, resolve src dir, collect flags
        let mut ctx = crate::pipeline::BuildContext::new_with_perf(params, Some(&mut perf)).await?;
        // An opted-in environment is finished here (FastLED/fbuild#1971).
        if build_system == EspBuildSystem::EspIdf {
            return espidf_delegate::delegate_build(params, ctx).await;
        }
        // Compute eh_frame strip policy once per build (FastLED/fbuild#243).
        // Reads sdkconfig from the project dir (ESP32 only) so panic-backtrace
        // / gdbstub users automatically Preserve.
        let sdkconfig =
            fbuild_config::sdkconfig::SdkConfigSummary::from_project_dir(&params.project_dir);
        let eh_frame_policy = crate::eh_frame_policy_compute::compute_eh_frame_policy(
            &ctx,
            params.profile,
            Some(&sdkconfig),
        );
        // 3. Load MCU config from embedded JSON
        let mcu_config = get_mcu_config(&ctx.board.mcu)?;

        tracing::info!(
            "ESP32 build: {} ({}, {})",
            ctx.board.name,
            ctx.board.mcu,
            mcu_config.architecture
        );
        // 4-6. Resolve platform, toolchain, and framework.
        // Look up the env's `platform_packages` overrides so the platform
        // (`platform-espressif32`) and framework (`framework-arduinoespressif32`)
        // packages can honor consumer-pinned URLs (FastLED/fbuild#672).
        let env_config = ctx.config.get_env_config(&params.env_name).ok();
        let archive_override = ctx.lib_archive;
        super::disk_requirements::preflight_if_needed(params, &mut perf)?;
        let mut footprint = fbuild_build_engine::disk_footprint::DiskFootprint::new(
            "esp32",
            &fbuild_build_engine::disk_preflight::HostFreeSpace,
            super::disk_requirements::footprint_roots(&params.project_dir),
        );
        let _resolve_phase = perf.phase("pioarduino-resolve");
        let (toolchain, framework, esptool_bin, platform_info) =
            resolve_pioarduino_packages(params, &ctx.board, &mcu_config, env_config).await?;
        drop(_resolve_phase);
        footprint.sample("pioarduino-resolve");
        let toolchain_info = fbuild_packages::Package::get_info(&toolchain);
        ctx.build_log
            .push(super::helpers::esp32_package_stack_summary(
                env_config,
                &platform_info,
                &fbuild_packages::Package::get_info(&framework),
                &toolchain_info,
                &framework,
                &ctx.board.mcu,
            ));
        let mcu_config = fixups::for_toolchain(mcu_config, &toolchain_info);
        // Aliases for build dirs (already set up by BuildContext::new())
        let build_dir = &ctx.build_dir;
        let core_build_dir = &ctx.core_build_dir;
        let src_build_dir = &ctx.src_build_dir;
        // SDK directory selector: matches the chip's ROM revision (e.g.
        // `esp32p4_es` for ESP32-P4 eco0â€“eco2). Falls back to `mcu`.
        let sdk_variant = ctx.board.sdk_variant().to_string();
        // Read link-affecting config before the expensive include/library/source discovery steps
        // so the no-op fast path can return early on warm builds.
        let sdk_ld_flags = fixups::effective_sdk_ld_flags(
            framework.get_sdk_ld_flags(&sdk_variant),
            &ctx.build_unflags,
        );
        let sdk_defines = framework.get_sdk_defines(&sdk_variant);
        let mcu_config = fixups::for_sdk_ld_flags(mcu_config, &sdk_ld_flags);

        let embed_files = ctx.config.get_embed_files(&params.env_name)?;
        let embed_txtfiles = ctx.config.get_embed_txtfiles(&params.env_name)?;

        let (flash_freq, flash_mode, flash_size) =
            super::helpers::flash_settings(&ctx.board, &mcu_config);
        let metadata_hash = stable_hash_with_build_config(
            &Esp32FingerprintMetadata {
                version: BUILD_FINGERPRINT_VERSION,
                env_name: params.env_name.clone(),
                profile: profile_label(params.profile).to_string(),
                board_name: ctx.board.name.clone(),
                board_mcu: ctx.board.mcu.clone(),
                board_define: ctx.board.board.clone(),
                board_core: ctx.board.core.clone(),
                board_variant: ctx.board.variant.clone(),
                board_variant_h: ctx.board.variant_h.clone(),
                board_chip_variant: ctx.board.chip_variant.clone(),
                board_extra_flags: ctx.board.extra_flags.clone(),
                board_upload_protocol: ctx.board.upload_protocol.clone(),
                board_upload_speed: ctx.board.upload_speed.clone(),
                board_partitions: ctx.board.partitions.clone(),
                board_ldscript: ctx.board.ldscript.clone(),
                board_platform: ctx.board.platform_str.clone(),
                architecture: mcu_config.architecture.clone(),
                platform: "espressif32".to_string(),
                toolchain_name: toolchain_info.name.clone(),
                toolchain_version: toolchain_info.version.clone(),
                flash_mode: flash_mode.clone(),
                flash_freq: flash_freq.clone(),
                flash_size: flash_size.clone(),
                max_flash: ctx.board.max_flash,
                max_ram: ctx.board.max_ram,
                eh_frame_policy: match eh_frame_policy {
                    crate::eh_frame_policy::EhFramePolicy::Strip => "strip",
                    crate::eh_frame_policy::EhFramePolicy::Preserve => "preserve",
                },
                sdk_defines,
                shrink_mode: params.shrink.as_str().to_string(),
                // The framework bytes the flags above point at. `None` for a
                // legacy tree, which keeps hashing as it did before the field
                // existed (docs/design/artifact-serving-decisions.md §8a).
                framework_identity: framework.framework_identity(&ctx.board.mcu, &sdk_variant),
            },
            &ctx,
        )?;
        let (fast_elf, [fast_bin, fast_boot, fast_parts, fast_app0], fast_compile_db) =
            expected_fast_path_artifacts(
                build_dir,
                &params.project_dir,
                [
                    "firmware.bin",
                    "bootloader.bin",
                    "partitions.bin",
                    "boot_app0.bin",
                ],
            );
        let fast_path = {
            let _g = perf.phase("fp-watches-collect");
            FastPathContract::for_project_outputs(
                build_dir,
                &params.project_dir,
                [
                    fast_elf.clone(),
                    fast_bin.clone(),
                    fast_boot.clone(),
                    fast_parts.clone(),
                    fast_app0.clone(),
                    fast_compile_db.clone(),
                ],
            )
        };

        if !params.compiledb_only
            && !params.symbol_analysis
            && params.symbol_analysis_path.is_none()
        {
            let _fast_path_phase = perf.phase("fast-path-check");
            // ESP32 also requires the project-root copy of compile_commands.json
            // to be in sync with the build-dir copy. That's platform-specific,
            // so it rides on the shared helper via `extra_artifact_ok`.
            let compile_db_fresh = || compile_db_is_current(build_dir, &params.project_dir);
            let inputs = FastPathCheckInputs {
                metadata_hash: &metadata_hash,
                extra_artifact_ok: Some(&compile_db_fresh),
                watch_set_cache: params.watch_set_cache.as_deref(),
                compiler_cache: compiler_cache.as_deref(),
            };
            if let Some(hit) = crate::build_fingerprint::fast_path_check(&fast_path, &inputs)? {
                let elapsed = start.elapsed().as_secs_f64();
                return Ok(crate::build_fingerprint::assemble_fast_path_result(
                    hit,
                    ctx.build_log,
                    crate::build_fingerprint::FastPathResultInputs {
                        platform_label: "ESP32",
                        mcu: &ctx.board.mcu,
                        env_name: &params.env_name,
                        firmware_path: fast_bin,
                        elf_path: fast_elf,
                        compile_database_path: fast_compile_db,
                        elapsed,
                    },
                ));
            }
        }
        // FastLED/fbuild#800: the `zccache start` daemon-spawn was deleted.
        // The embedded service is part of fbuild-daemon's own lifecycle.
        // Toolchain and framework install independently (FastLED/fbuild#1559).
        let (toolchain_dir, framework_dir) = tokio::join!(
            fbuild_packages::Package::ensure_installed(&toolchain),
            fbuild_packages::Package::ensure_installed(&framework)
        );
        let toolchain_dir = toolchain_dir?;
        tracing::info!(
            "ESP32 {} toolchain at {}",
            if mcu_config.is_riscv() {
                "RISC-V"
            } else {
                "Xtensa"
            },
            toolchain_dir.display()
        );

        let framework_dir = framework_dir?;
        tracing::info!("ESP32 framework at {}", framework_dir.display());

        let tc_label = format!("{}gcc", mcu_config.toolchain_prefix());
        crate::pipeline::log_toolchain_version(
            &toolchain.get_gcc_path(),
            &tc_label,
            &mut ctx.build_log,
        )
        .await;

        let core_dir = framework.get_core_dir(&ctx.board.core);
        let variant_dir = framework.get_variant_dir(&ctx.board.variant);
        let sdk_memory_type = ctx
            .board
            .effective_esp32_memory_type(mcu_config.default_flash_mode());

        let mut include_dirs = vec![core_dir.clone()];
        if variant_dir.exists() {
            include_dirs.push(variant_dir.clone());
        }
        // Add SDK include paths (294+ paths from ESP-IDF)
        let sdk_block_start = include_dirs.len();
        include_dirs
            .extend(framework.get_sdk_include_dirs(&sdk_variant, sdk_memory_type.as_deref()));
        let sdk_farm =
            SdkIncludeFarm::build(&include_dirs, sdk_block_start..include_dirs.len()).await;

        let builtin_libs_dir = framework.get_libraries_dir();

        include_dirs.push(ctx.src_dir.clone());
        crate::pipeline::discover_project_includes(&params.project_dir, &mut include_dirs)?;
        // Toolchain sysroot includes (xtensa headers, etc.)
        include_dirs.extend(toolchain.get_include_dirs());

        // GCC picks the multilib from the *link* line, so a `-march` the
        // toolchain no longer ships silently links the default F/D libraries
        // and every `sinf` traps on a soft-float chip (FastLED/fbuild#2264).
        let gcc_path = fbuild_core::path::NormalizedPath::new(toolchain.get_gcc_path());
        let sdk_ld_flags = crate::esp32::riscv_multilib::ensure_chip_multilib(
            &gcc_path,
            fixups::effective_sdk_ld_flags(
                framework.get_sdk_ld_flags(&sdk_variant),
                &ctx.build_unflags,
            ),
        )
        .await;
        // The JSON linker-flag fallback (a framework shipping no
        // `flags/ld_flags`) carries the same stale `-march` and no `-mabi`.
        let mut mcu_config = mcu_config;
        if sdk_ld_flags.is_empty() {
            mcu_config.linker_flags = crate::esp32::riscv_multilib::ensure_chip_multilib(
                &gcc_path,
                mcu_config.linker_flags.clone(),
            )
            .await;
        }
        let sdk_lib_flags = framework.get_sdk_lib_flags(&sdk_variant, sdk_memory_type.as_deref());
        let mut raw_ld_scripts =
            framework.get_sdk_ld_scripts(&sdk_variant, sdk_memory_type.as_deref());
        if !raw_ld_scripts
            .iter()
            .any(|flag| flag == "-T" || flag.starts_with("-T"))
        {
            for script in &mcu_config.linker_scripts {
                raw_ld_scripts.extend(["-T".to_string(), script.clone()]);
            }
        }
        let sdk_ld_scripts = LinkerScripts::from_raw_flags(&raw_ld_scripts);
        let sdk_defines = framework.get_sdk_defines(&sdk_variant);
        let mcu_config = fixups::for_sdk_ld_flags(mcu_config, &sdk_ld_flags);
        // 8.5. Library dependencies
        //
        // `lib_deps` may name libraries the Arduino core bundles (`FS`,
        // `ArduinoOTA`, `ESPmDNS`, ...), as PlatformIO allows. Those are
        // already on the include path above and compiled with the framework,
        // so drop them rather than sending them to the registry, which does
        // not carry them (FastLED/fbuild#1442). RP2040 does the same.
        let declared_lib_deps = ctx.config.get_lib_deps(&params.env_name)?;
        let framework_libraries =
            fbuild_packages::library::framework_library::discover_framework_libraries(
                &builtin_libs_dir,
            );
        let lib_deps =
            fbuild_library_select::external_declared_deps(&declared_lib_deps, &framework_libraries);
        let lib_ignore = ctx.config.get_lib_ignore(&params.env_name)?;

        use fbuild_packages::Toolchain;
        // Read user build_flags early â€” needed for both library and sketch compilation.
        // SDK defines (from flags/defines) are prepended so user flags can override them.
        let mut user_flags = sdk_defines.clone();
        // Before the user's build_flags, so their own prefix maps still win.
        if fixups::supports_macro_prefix_map(&toolchain_info) {
            user_flags.extend(framework_macro_prefix_map(&core_dir));
            user_flags.extend(sdk_farm.as_ref().map(SdkIncludeFarm::macro_prefix_map));
        }
        // FastLED/fbuild#1414: without this the compiler records the absolute
        // build directory as `DW_AT_comp_dir` and absolute source paths, so two
        // identical sketches in two directories compile to different objects
        // and zccache can never serve the second one. Both the framework and
        // the sketch stage get the same mapping, so a hydrated core object and a
        // freshly compiled one still compare equal. Modern toolchains also map
        // the `-ffile-prefix-map`/`-fmacro-prefix-map` channels: a shared cache
        // only reuses an object across project dirs once every channel covers
        // the root, so the debug-only spelling keeps the sketch worktree-scoped.
        // `-fdebug-prefix-map` exists back to GCC 4.3, so the legacy ESP32 GCC 5
        // toolchain is covered too (unlike the other two, which are GCC 8+).
        user_flags.extend(prefix_map::sketch_prefix_map_args(
            fixups::supports_macro_prefix_map(&toolchain_info),
            &params.project_dir,
            &ctx.build_dir,
        ));
        let mut user_build_flags = ctx.config.get_build_flags(&params.env_name)?;
        user_build_flags.extend(params.extra_build_flags.clone());
        user_flags.extend(user_build_flags.clone());
        // FastLED/fbuild#574: shared overlay assembly. ESP32 prepends SDK
        // defines to the user flags, so it passes the combined base explicitly.
        let (user_overlay, src_overlay) = ctx.compile_overlays_with_base(&user_flags);

        // Emit a warning if CDC on boot is effectively enabled (may cause Serial to block
        // when no USB host is connected).
        warn_if_cdc_on_boot(
            &ctx.board.name,
            ctx.board.extra_flags.as_deref(),
            &user_build_flags,
        );
        crate::warn_debug_build_flags(&user_build_flags);

        // External libraries are planned before their framework dependencies
        // are selected. Give their compilation all bundled include roots, then
        // seed the later LDF pass with their source files to select only the
        // archives that external code actually reaches. Nothing compiles here:
        // the plan joins the build's one job pool below (FastLED/fbuild#1559).
        let mut external_base_includes = include_dirs.clone();
        external_base_includes.extend(
            framework_libraries
                .iter()
                .flat_map(|library| library.include_dirs.iter().cloned()),
        );
        let external_compile_includes =
            compile_include_dirs(sdk_farm.as_ref(), &external_base_includes);
        let mut external_library_sources = Vec::new();
        let mut lib_deps_plan = None;

        if !lib_deps.is_empty() {
            let resolved = super::helpers::resolve_lib_deps(
                params,
                &lib_deps,
                &lib_ignore,
                &toolchain,
                &mcu_config,
                &ctx.board,
                &ctx.build_unflags,
                eh_frame_policy,
                &external_compile_includes,
                &user_overlay,
                build_dir,
                compiler_cache.as_deref(),
            )
            .await?;

            // Add library include dirs to the main include list. Sort them
            // first (FastLED/fbuild#966): the library set is discovered via
            // `read_dir`, whose filesystem order differs between two checkouts
            // of the same project — leaving it unsorted reorders the resulting
            // `-I` flags and changes each TU's zccache context key, defeating
            // cross-project cache hits. Library includes are same-tier, so a
            // stable sort is safe for include resolution.
            external_library_sources = resolved.source_files;
            let mut lib_include_dirs = resolved.include_dirs;
            lib_include_dirs.sort();
            include_dirs.extend(lib_include_dirs);
            tracing::info!(
                "libraries: {} planned archives, {} include dirs",
                resolved.plan.archive_names().len(),
                include_dirs.len()
            );
            lib_deps_plan = Some(resolved.plan);
        }

        // Unlike section GC, Arduino's Matter archive can retain global roots
        // which pull its entire Wi-Fi/BLE stack into an otherwise empty sketch.
        // Select only active, reachable framework libraries (or explicit
        // `lib_deps`) after external library translation units are available.
        let mut library_selection_defines = ctx.board.get_defines();
        library_selection_defines.extend(mcu_config.defines_map());
        apply_effective_define_flags(
            &mut library_selection_defines,
            &sdk_defines,
            &user_build_flags,
            &ctx.build_unflags,
        );
        let framework_selection = resolve_framework_library_selection_active_declared_with_extra(
            &framework_libraries,
            &params.project_dir,
            &ctx.src_dir,
            &library_selection_defines,
            &declared_lib_deps,
            &external_library_sources,
            &include_dirs,
        )?;
        let selected_framework_libraries: Vec<_> = framework_libraries
            .iter()
            .filter(|library| {
                framework_selection
                    .required_libraries
                    .iter()
                    .any(|name| name == &library.name)
            })
            .cloned()
            .collect();
        tracing::info!(
            libraries = ?framework_selection.required_libraries,
            "ESP32 framework libraries selected: {}",
            selected_framework_libraries.len()
        );
        include_dirs.extend(framework_selection.include_dirs);
        let compile_includes = compile_include_dirs(sdk_farm.as_ref(), &include_dirs);

        tracing::info!("include paths: {} total", include_dirs.len());

        // 9. Scan sources
        let sources = {
            let _g = perf.phase("scan-sources");
            let scanner = SourceScanner::new(&ctx.src_dir, src_build_dir);
            let variant_dir_opt = if variant_dir.exists() {
                Some(variant_dir.as_path())
            } else {
                None
            };
            scanner.scan_all_filtered(
                Some(&core_dir),
                variant_dir_opt,
                ctx.source_filter.as_deref(),
            )?
        };

        tracing::info!(
            "sources: {} sketch, {} core, {} variant",
            sources.sketch_sources.len(),
            sources.core_sources.len(),
            sources.variant_sources.len(),
        );

        // 10-11. Compile
        let mut defines = ctx.board.get_defines();
        defines.extend(mcu_config.defines_map());

        // Defines required by the new framework (3.3.7+).
        // Use \" escapes for GCC response file compatibility (see ctx.board.rs).
        defines
            .entry("ARDUINO_BOARD".to_string())
            .or_insert_with(|| format!("\\\"{}\\\"", ctx.board.name));
        defines
            .entry("ARDUINO_VARIANT".to_string())
            .or_insert_with(|| format!("\\\"{}\\\"", ctx.board.variant));

        let compiler = Esp32Compiler::with_temp_dir(
            toolchain.get_gcc_path(),
            toolchain.get_gxx_path(),
            mcu_config.clone(),
            &ctx.board.f_cpu,
            defines,
            compile_includes.clone(),
            params.profile,
            params.verbose,
            build_dir.join("tmp"),
        )
        .with_build_unflags(ctx.build_unflags.clone())
        .with_eh_frame_policy(eh_frame_policy);
        let jobs = crate::parallel::effective_jobs(params.jobs);
        tracing::info!("parallel compilation: {} jobs", jobs);

        // Build source lists and flags needed for compile_commands.json
        let mut all_core_sources: Vec<std::path::PathBuf> = Vec::new();
        all_core_sources.extend(sources.core_sources.iter().cloned());
        all_core_sources.extend(sources.variant_sources.iter().cloned());

        // Precompute values needed for compile_commands.json in both paths
        let include_flags = compiler.base.build_include_flags();
        let arch = if mcu_config.is_xtensa() {
            crate::compile_database::TargetArchitecture::Xtensa
        } else {
            crate::compile_database::TargetArchitecture::Riscv32
        };

        // compiledb_only: generate compile_commands.json without compiling
        if params.compiledb_only {
            let compile_database_path = {
                let _g = perf.phase("compile-db");
                crate::pipeline::generate_compile_db(
                    compiler.gcc_path(),
                    compiler.gxx_path(),
                    &compiler.c_flags(),
                    &compiler.cpp_flags(),
                    &include_flags,
                    &user_overlay,
                    &src_overlay,
                    &all_core_sources,
                    &sources.sketch_sources,
                    &sources.ino_preludes,
                    core_build_dir,
                    src_build_dir,
                    build_dir,
                    &params.project_dir,
                    arch,
                )?
            };
            let elapsed = start.elapsed().as_secs_f64();
            return Ok(BuildResult {
                success: true,
                firmware_path: None,
                elf_path: None,
                size_info: None,
                symbol_map: None,
                build_time_secs: elapsed,
                message: format!(
                    "compile_commands.json generated for {} ({})",
                    params.env_name, ctx.board.mcu
                ),
                compile_database_path,
                build_log: ctx.build_log,
            });
        }

        // 8.5b. Project-as-library: when the project root carries library.json
        // or library.properties (e.g. FastLED), its src/ is compiled as an
        // archive that example sketches link against. Shared with the
        // sequential pipeline via pipeline::compile_project_as_library.
        let project_library = super::local_libs::ProjectLibrary::prepare(
            params,
            &toolchain,
            &mcu_config,
            &ctx.board,
            &ctx.build_unflags,
            eh_frame_policy,
            &compile_includes,
            &src_overlay,
            build_dir,
        );

        // 8.6. The active LDF-selected framework libraries: cache hits now,
        // compiles in the job pool. One a lib_deps or project library already
        // provides is skipped.
        let already_compiled = super::job_pool::already_compiled(
            lib_deps_plan
                .as_ref()
                .map(|plan| plan.archive_names())
                .unwrap_or_default(),
            project_library.name(&params.project_dir, &ctx.src_dir)?,
        );
        let fw_libs = prepare_framework_libs(
            params,
            &mut perf,
            &framework,
            &toolchain,
            &mcu_config,
            &ctx.board,
            &ctx.build_unflags,
            eh_frame_policy,
            &compile_includes,
            &user_overlay,
            build_dir,
            compiler_cache.as_deref(),
            &selected_framework_libraries,
            &already_compiled,
            &mut ctx.build_log,
            archive_override,
        )?;

        // Compile core + variant sources in parallel
        // `--clean` resets only the project build directory. Framework core
        // objects are content-addressed global artifacts, so hydrate them even
        // for a clean build; `--clean-all` is the explicit cache eviction path.
        let core_cache = crate::framework_core_cache::FrameworkCoreCache::new(
            &params.project_dir,
            "esp32",
            &params.env_name,
            params.profile,
            &compiler,
            &all_core_sources,
            &user_overlay,
        );
        if params.clean_all {
            let _g = perf.phase("core-cache-remove");
            match core_cache.remove() {
                Ok(()) => tracing::info!(
                    "removed framework core cache {}",
                    core_cache.path().display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    "failed to remove framework core cache {}: {error}",
                    core_cache.path().display()
                ),
            }
        }
        if params.clean_only {
            if params.build_dir.exists() {
                std::fs::remove_dir_all(&params.build_dir)?;
            }
            return Ok(BuildResult {
                success: true,
                firmware_path: None,
                elf_path: None,
                size_info: None,
                symbol_map: None,
                build_time_secs: start.elapsed().as_secs_f64(),
                message: format!(
                    "cleaned {} ({})",
                    params.env_name,
                    params.profile.as_dir_name()
                ),
                compile_database_path: None,
                build_log: ctx.build_log,
            });
        }
        let build_log_mutex = std::sync::Mutex::new(ctx.build_log);
        {
            let _g = perf.phase("core-cache-hydrate");
            let outcome =
                core_cache.hydrate(core_build_dir, &compiler, &all_core_sources, &user_overlay);
            let mut log = build_log_mutex.lock().unwrap_or_else(|e| e.into_inner());
            log.push(core_cache.hydrate_summary(&outcome));
            match &outcome {
                Ok(stats) if stats.copied > 0 || stats.skipped > 0 => tracing::info!(
                    "framework core cache hydrate key={} copied={} skipped={} from {}",
                    core_cache.key(),
                    stats.copied,
                    stats.skipped,
                    core_cache.path().display()
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    "framework core cache hydrate failed key={} at {}: {e}",
                    core_cache.key(),
                    core_cache.path().display()
                ),
            }
        }
        // #1882 / #2196 cell 3: ask the exact-fingerprint ladder for this build's
        // compiled core objects before the core is compiled (opt-in; a failure
        // is one log line, never a build error).
        let prebuilt = super::prebuilt_core::consult_and_hydrate(
            params,
            &ctx.board,
            &framework,
            &compiler,
            &toolchain_info,
            all_core_sources
                .iter()
                .map(fbuild_core::path::NormalizedPath::new),
            core_build_dir,
        )
        .await;
        prebuilt.log_into(&build_log_mutex);
        let gate = fbuild_packages::library::library_compiler::job_gate(jobs);
        let local_libraries = crate::framework_libs::select_local_libraries(
            &params.project_dir,
            &ctx.src_dir,
            &declared_lib_deps,
        )?;
        let library_jobs = super::job_pool::LibraryJobs {
            lib_deps: async {
                match lib_deps_plan {
                    Some(plan) => {
                        plan.with_archive_override(archive_override)
                            .compile(&gate)
                            .await
                    }
                    None => Ok(Vec::new()),
                }
            },
            project_library: project_library.compile(
                &params.project_dir,
                &ctx.src_dir,
                build_dir,
                &toolchain,
                &compile_includes,
                params.verbose,
                compiler_cache.as_deref(),
                &gate,
                archive_override,
            ),
            local_libs: compile_local_libraries(
                &local_libraries,
                build_dir,
                &compiler,
                &toolchain,
                &compile_includes,
                &src_overlay,
                &gate,
                params.verbose,
                compiler_cache.as_deref(),
                archive_override,
            ),
            boot_artifacts: prepare_boot_artifacts(
                build_dir,
                &params.project_dir,
                &framework,
                &ctx.board,
                &mcu_config,
                &flash_freq,
                esptool_bin.as_ref().map(|path| path.as_path()),
                params.caller_path.as_deref(),
            ),
        };
        // The pool future is ~40 KB under MSVC (clippy::large_futures), so it
        // lives on the heap; the host that sizes it that way is the Windows
        // ci-full lane, which builds with `-D warnings` (#2217).
        let pool = Box::pin(super::job_pool::run(
            &mut perf,
            &gate,
            &compiler,
            super::compile_phases::CompileTarget {
                sources: &all_core_sources,
                build_dir: core_build_dir,
                overlay: &user_overlay,
            },
            super::compile_phases::CompileTarget {
                sources: &sources.sketch_sources,
                build_dir: src_build_dir,
                overlay: &src_overlay,
            },
            &build_log_mutex,
            &fw_libs,
            library_jobs,
        ))
        .await?;
        let (core_result, sketch_result) = (pool.core, pool.sketch);
        {
            let _g = perf.phase("core-cache-store");
            let outcome = core_cache.store(core_build_dir);
            build_log_mutex
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(core_cache.store_summary(&outcome));
            match &outcome {
                Ok(stats) if stats.copied > 0 => tracing::info!(
                    "framework core cache store key={} copied={} to {}",
                    core_cache.key(),
                    stats.copied,
                    core_cache.path().display()
                ),
                Ok(_) => tracing::debug!(
                    "framework core cache store key={} had no new artifacts",
                    core_cache.key()
                ),
                Err(e) => tracing::warn!(
                    "framework core cache store failed key={} at {}: {}",
                    core_cache.key(),
                    core_cache.path().display(),
                    e
                ),
            }
        }

        // Unwrap build log and flush collected warnings
        let mut build_log = build_log_mutex
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());
        for w in core_result.warnings.iter().chain(&sketch_result.warnings) {
            crate::build_output::collect_warnings(w, &mut build_log);
        }
        let framework_archives = fw_libs.finish(pool.framework_libs, &mut perf, &mut build_log);
        let library_archives = super::job_pool::link_order(
            pool.lib_deps,
            pool.project_library,
            framework_archives,
            pool.local_libs,
        );

        let core_objects = core_result.objects;
        let mut sketch_objects = sketch_result.objects;

        footprint.sample("compile");

        // 11.5. Process embedded files (board_build.embed_files + embed_txtfiles)
        //
        // `.lnk` entries are pre-resolved: each `.lnk` is parsed, its blob is
        // fetched (or pulled from the disk cache), and the materialized path
        // is substituted in place before objcopy sees it. The `_lnk_leases`
        // vector keeps cache leases alive until we leave this scope, so the
        // disk-cache GC can't reap a blob mid-build.
        if !embed_files.is_empty() || !embed_txtfiles.is_empty() {
            let _g = perf.phase("embed-files");
            let objcopy_path = toolchain.get_objcopy_path();
            let embed_objects = stage_embed_files(
                &embed_files,
                &embed_txtfiles,
                &params.project_dir,
                build_dir,
                &objcopy_path,
                &mcu_config,
                params.verbose,
            )
            .await?;
            sketch_objects.extend(embed_objects);
        }

        // 11.6. Generate compile_commands.json
        let compile_database_path = {
            let _g = perf.phase("compile-db");
            crate::pipeline::generate_compile_db(
                compiler.gcc_path(),
                compiler.gxx_path(),
                &compiler.c_flags(),
                &compiler.cpp_flags(),
                &include_flags,
                &user_overlay,
                &src_overlay,
                &all_core_sources,
                &sources.sketch_sources,
                &sources.ino_preludes,
                core_build_dir,
                src_build_dir,
                build_dir,
                &params.project_dir,
                arch,
            )?
        };

        // 12-13. Link + convert
        // The core reaches the linker as an archive, like PlatformIO's
        // libFrameworkArduino.a. Loose objects are always linked whole, which
        // kept every core file's constructors and the SDK code they reach:
        // about 11 KB on an ESP32-S3 Blink (FastLED/fbuild#1432).
        let mut all_archives: Vec<std::path::PathBuf> = Vec::new();
        if !core_objects.is_empty() {
            let _g = perf.phase("archive-core");
            let core_archive = core_build_dir.join("libFrameworkArduino.a");
            let ar_path = toolchain.get_ar_path();
            let gcc_ar_path = toolchain.get_gcc_ar_path();
            let archiver = crate::pipeline::pick_archiver(
                &ar_path,
                &gcc_ar_path,
                &compiler.c_flags(),
                &compiler.cpp_flags(),
            );
            crate::linker::LinkerBase::archive_if_stale(
                archiver,
                &core_objects,
                &core_archive,
                "ar",
            )
            .await?;
            all_archives.push(core_archive);
        }
        all_archives.extend(library_archives);

        let linker = Esp32Linker::new(
            toolchain.get_gcc_path().into(),
            toolchain.get_ar_path().into(),
            toolchain.get_objcopy_path().into(),
            toolchain.get_size_path().into(),
            mcu_config.clone(),
            sdk_ld_flags,
            sdk_lib_flags,
            sdk_ld_scripts,
            params.profile,
            Some(flash_mode.clone()),
            &flash_freq,
            ctx.board.max_flash,
            ctx.board.max_ram,
            esptool_bin.clone(),
            params.verbose,
        )
        .with_caller_path(params.caller_path.clone())
        .with_memory_usage_reporting(toolchain_info.name != "toolchain-xtensa32")
        .with_app_size_limit(super::boot_artifacts::app_partition_limit(
            &params.project_dir,
            &framework,
            &ctx.board,
        ))
        .with_link_output_cache_dir(Some(fbuild_core::path::NormalizedPath::new(
            fbuild_paths::get_cache_root().join("link-output"),
        )));

        // `--shrink=printf` (FastLED/fbuild#1459): opt-in, probed, and
        // arch-gated -- see `shrink_link::resolve_shrink`.
        let mut overlay_link_flags = ctx.overlay_link_flags.clone();
        let shrink_record = super::shrink_link::resolve_shrink(
            params.shrink,
            &toolchain.get_gcc_path(),
            params.caller_path.as_deref(),
            &toolchain_info.name,
            mcu_config.is_xtensa(),
            &mut overlay_link_flags,
            &mut build_log,
        )
        .await;
        let link_started = Instant::now();
        let link_result = crate::linker::Linker::link_all(
            &linker,
            &sketch_objects,
            &all_archives,
            build_dir,
            &crate::linker::LinkExtraArgs {
                flags: overlay_link_flags.clone(),
                libs: ctx.overlay_link_libs.clone(),
                bloat_analysis: false,
            },
            params.symbol_analysis,
            &mut perf,
        )
        .await?;
        perf.record("link-convert-size", link_started.elapsed());

        footprint.sample("link-convert");

        // FastLED's size/symbol tooling reads build_info (FastLED/fbuild#1459).
        super::shrink_link::emit_build_info(
            &params.project_dir,
            &params.env_name,
            &ctx.board.board,
            &linker,
            &compiler,
            &link_result,
            &overlay_link_flags,
            &ctx.overlay_link_libs,
            &shrink_record,
            Some(prebuilt.record()),
        );

        // 15. Size reporting + result assembly
        let fingerprint_started = Instant::now();
        perf.checkpoint("fingerprint-save-start");
        let fast_path_ready = fast_path
            .required_artifacts()
            .iter()
            .all(|path| path.exists())
            && compile_db_is_current(build_dir, &params.project_dir);
        if fast_path_ready {
            crate::build_fingerprint::persist_fast_path_success(
                &fast_path,
                &FastPathPersistInputs {
                    metadata_hash: &metadata_hash,
                    size_info: link_result.size_info.clone(),
                    watch_set_cache: params.watch_set_cache.as_deref(),
                    compiler_cache: compiler_cache.as_deref(),
                },
            );
        } else {
            tracing::warn!(
                "skipping ESP32 fast-path persistence because final artifacts are incomplete"
            );
        }
        perf.record("fingerprint-save", fingerprint_started.elapsed());
        perf.checkpoint("fingerprint-save-finish");

        crate::pipeline::handle_link_result(
            &link_result,
            &mut build_log,
            params.symbol_analysis_path.as_deref(),
            params.verbose,
        );
        let elapsed = start.elapsed().as_secs_f64();
        let platform_label = format!("ESP32 ({})", ctx.board.mcu);
        Ok(crate::pipeline::assemble_build_result(
            link_result,
            elapsed,
            &platform_label,
            &params.env_name,
            compile_database_path,
            build_log,
        ))
    }
}
