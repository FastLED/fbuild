//! RP2040/RP2350 build orchestrator â€” wires together config, packages, compiler, linker.
//!
//! Build phases:
//! 1. Parse platformio.ini
//! 2. Load board config (rpipico, rpipico2, etc.)
//! 3. Ensure the arduino-pico-matched pqt-gcc toolchain
//! 4. Ensure RP2040 cores (arduino-pico by earlephilhower)
//! 5. Setup build directories
//! 6. Scan source files
//! 7. Compile core + variant sources
//! 8. Compile sketch sources
//! 9. Link (with linker script from variant dir)
//! 10. Convert to binary + report size

use super::board_props::{apply_rp_board_props, resolve_variant, rp_board_defines};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use fbuild_core::{Platform, Result};
use serde::Serialize;

use crate::build_fingerprint::{
    BUILD_FINGERPRINT_VERSION, FastPathCheckInputs, FastPathContract, FastPathPersistInputs,
    expected_fast_path_artifacts, stable_hash_with_build_config,
};
use crate::compile_database::TargetArchitecture;
use crate::compiler::Compiler as _;
use crate::framework_libs::{
    library_select_kv_store, resolve_framework_library_sources_active_declared,
    resolve_framework_library_sources_cached, warn_if_lib_ldf_mode_unsupported,
};
use crate::generic_arm::{ArmCompiler, ArmLinker};
use crate::pipeline;
use crate::{BuildOrchestrator, BuildParams, BuildResult, SourceScanner};

use super::uf2::convert_elf_to_uf2;

const RP_DEFINE_POLICY: &str = "platform-sdfatdefaults-board-defines-v2";

/// RP2040 platform build orchestrator.
pub struct Rp2040Orchestrator;

struct ArduinoPicoOrchestrator;

#[derive(Debug, Serialize)]
struct Rp2040FingerprintMetadata {
    version: u32,
    // Invalidate firmware produced before SDK platform.txt defaults were applied.
    platform_define_policy: &'static str,
    framework_library_linkage: &'static str,
    env_name: String,
    profile: String,
    board_name: String,
    board_mcu: String,
    board_define: String,
    board_core: String,
    board_variant: String,
    board_f_cpu: String,
    board_extra_flags: Option<String>,
    board_upload_protocol: Option<String>,
    board_menu_overrides: BTreeMap<String, String>,
    board_defines: BTreeMap<String, String>,
    platform: String,
    max_flash: Option<u64>,
    max_ram: Option<u64>,
    eh_frame_policy: &'static str,
}

fn profile_label(profile: fbuild_core::BuildProfile) -> &'static str {
    match profile {
        fbuild_core::BuildProfile::Release => "release",
        fbuild_core::BuildProfile::Quick => "quick",
    }
}

/// RP2040's arduino-pico-matched pqt-gcc toolchain, managed picotool and
/// arduino-pico cores for an env, honoring the `framework-arduinopico`
/// `platform_packages` override (FastLED/fbuild#664, #681). Shared by the
/// build and `fbuild install`, so both provision the same packages
/// (FastLED/fbuild#1433).
pub(crate) async fn rp2040_packages_resolved(
    project_dir: &Path,
    env_config: Option<&HashMap<String, String>>,
) -> Result<(
    fbuild_packages::toolchain::Rp2040PqtToolchain,
    fbuild_packages::toolchain::Rp2040Picotool,
    fbuild_packages::library::Rp2040Cores,
)> {
    if let Some(env) = env_config {
        super::core_select::ensure_arduino_pico_core(env)?;
    }
    let registry_overrides = match env_config {
        Some(env) => {
            crate::package_override::resolve_registry_overrides(
                project_dir,
                env,
                "raspberrypi",
                &[
                    "framework-arduinopico",
                    "toolchain-rp2040-earlephilhower",
                    "tool-picotool-rp2040-earlephilhower",
                ],
                &[],
            )
            .await?
        }
        None => HashMap::new(),
    };
    Ok(rp2040_packages_from_resolved(
        project_dir,
        env_config,
        &registry_overrides,
    ))
}

fn rp2040_packages_from_resolved(
    project_dir: &Path,
    env_config: Option<&HashMap<String, String>>,
    registry_overrides: &HashMap<String, fbuild_config::PackageOverride>,
) -> (
    fbuild_packages::toolchain::Rp2040PqtToolchain,
    fbuild_packages::toolchain::Rp2040Picotool,
    fbuild_packages::library::Rp2040Cores,
) {
    let toolchain = match registry_overrides
        .get("toolchain-rp2040-earlephilhower")
        .cloned()
    {
        Some(o) => fbuild_packages::toolchain::Rp2040PqtToolchain::with_override(project_dir, o),
        None => fbuild_packages::toolchain::Rp2040PqtToolchain::new(project_dir),
    };
    let picotool = match registry_overrides
        .get("tool-picotool-rp2040-earlephilhower")
        .cloned()
    {
        Some(o) => fbuild_packages::toolchain::Rp2040Picotool::with_override(project_dir, o),
        None => fbuild_packages::toolchain::Rp2040Picotool::new(project_dir),
    };
    let override_pin = registry_overrides
        .get("framework-arduinopico")
        .cloned()
        .or_else(|| {
            env_config.and_then(|env| {
                crate::package_override::resolve_override(env, "framework-arduinopico")
            })
        });
    let cores = match override_pin {
        Some(o) => fbuild_packages::library::Rp2040Cores::with_override(project_dir, o),
        None => fbuild_packages::library::Rp2040Cores::new(project_dir),
    };
    (toolchain, picotool, cores)
}

#[async_trait::async_trait]
impl BuildOrchestrator for Rp2040Orchestrator {
    fn platform(&self) -> Platform {
        Platform::RaspberryPi
    }

    async fn build(&self, params: &BuildParams) -> Result<BuildResult> {
        // Select the recipe before BuildContext runs scripts or prepares outputs.
        // Use the same caller overrides as BuildContext; each recipe owns one context.
        let overrides = fbuild_config::PioEnvOverrides::from_map(params.pio_env.clone());
        let config = fbuild_config::PlatformIOConfig::from_path_with_overrides(
            &params.project_dir.join("platformio.ini"),
            overrides,
        )?;
        if super::core_select::selected_core(config.get_env_config(&params.env_name)?)?
            == super::core_select::ArduinoCore::Mbed
        {
            let start = Instant::now();
            let ctx = pipeline::BuildContext::new(params).await?;
            // The Mbed recipe future is ~33 KB under MSVC (clippy::large_futures):
            // `BuildParams`/`BuildContext` are wider there than on Linux, so an
            // inline await sinks the whole state machine into this one future.
            return Box::pin(super::mbed::build(params, ctx, start)).await;
        }
        ArduinoPicoOrchestrator.build(params).await
    }
}

#[async_trait::async_trait]
impl BuildOrchestrator for ArduinoPicoOrchestrator {
    fn platform(&self) -> Platform {
        Platform::RaspberryPi
    }

    #[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
    async fn build(&self, params: &BuildParams) -> Result<BuildResult> {
        let start = Instant::now();
        let compiler_cache: Option<std::path::PathBuf> = None;
        let mut ctx = pipeline::BuildContext::new(params).await?;

        // Compute eh_frame strip policy once per build (FastLED/fbuild#244).
        let eh_frame_policy =
            crate::eh_frame_policy_compute::compute_eh_frame_policy(&ctx, params.profile, None);

        let (toolchain, picotool, framework) = rp2040_packages_resolved(
            &params.project_dir,
            ctx.config.get_env_config(&params.env_name).ok(),
        )
        .await?;

        // 3. Ensure the arduino-pico-matched pqt-gcc toolchain
        let toolchain_dir = fbuild_packages::Package::ensure_installed(&toolchain).await?;
        tracing::info!("rp2040 pqt-gcc toolchain at {}", toolchain_dir.display());

        // Arduino-Pico generates its canonical UF2 from the linked ELF with
        // the managed pqt-picotool package. Do the same here rather than
        // flattening ELF segments in an fbuild-specific encoder.
        let picotool_dir = fbuild_packages::Package::ensure_installed(&picotool).await?;
        tracing::info!("managed picotool at {}", picotool_dir.display());

        use fbuild_packages::Toolchain;
        pipeline::log_toolchain_version(
            &toolchain.get_gcc_path(),
            "arm-none-eabi-gcc",
            &mut ctx.build_log,
        )
        .await;

        // 4. Ensure RP2040 cores (arduino-pico by earlephilhower)
        let framework_dir = fbuild_packages::Package::ensure_installed(&framework).await?;
        tracing::info!("RP2040 cores at {}", framework_dir.display());
        let board_id = ctx
            .config
            .get_env_config(&params.env_name)?
            .get("board")
            .cloned()
            .unwrap_or_default();
        let board_menu_overrides = ctx.config.get_board_overrides(&params.env_name)?;
        let board_props = crate::arduino_props::load_board_props_with_menu_overrides(
            &framework.get_boards_txt(),
            &board_id,
            &board_menu_overrides,
        )
        .or_else(|| {
            crate::arduino_props::load_board_props_with_menu_overrides(
                &framework.get_boards_txt(),
                ctx.board.registry_board_id(),
                &board_menu_overrides,
            )
        });
        ctx.board.variant =
            resolve_variant(&ctx.board.variant, &board_props, &board_menu_overrides);
        let build_dir = ctx.build_dir.clone();
        let metadata_hash = stable_hash_with_build_config(
            &Rp2040FingerprintMetadata {
                version: BUILD_FINGERPRINT_VERSION,
                platform_define_policy: RP_DEFINE_POLICY,
                framework_library_linkage: "local-and-framework-archive-v2",
                env_name: params.env_name.clone(),
                profile: profile_label(params.profile).to_string(),
                board_name: ctx.board.name.clone(),
                board_mcu: ctx.board.mcu.clone(),
                board_define: ctx.board.board.clone(),
                board_core: ctx.board.core.clone(),
                board_variant: ctx.board.variant.clone(),
                board_f_cpu: ctx.board.f_cpu.clone(),
                board_extra_flags: ctx.board.extra_flags.clone(),
                board_upload_protocol: ctx.board.upload_protocol.clone(),
                board_menu_overrides: board_menu_overrides.into_iter().collect(),
                board_defines: ctx.board.get_defines().into_iter().collect(),
                platform: "raspberrypi".to_string(),
                max_flash: ctx.board.max_flash,
                max_ram: ctx.board.max_ram,
                eh_frame_policy: match eh_frame_policy {
                    crate::eh_frame_policy::EhFramePolicy::Strip => "strip",
                    crate::eh_frame_policy::EhFramePolicy::Preserve => "preserve",
                },
            },
            &ctx,
        )?;
        let (fast_elf, [fast_bin, fast_uf2], fast_compile_db) = expected_fast_path_artifacts(
            &build_dir,
            &params.project_dir,
            ["firmware.bin", "firmware.uf2"],
        );
        let fast_path = FastPathContract::for_project_outputs(
            &build_dir,
            &params.project_dir,
            [
                fast_elf.clone(),
                fast_bin,
                fast_uf2.clone(),
                fast_compile_db.clone(),
            ],
        );

        if !params.compiledb_only
            && !params.symbol_analysis
            && params.symbol_analysis_path.is_none()
        {
            let inputs = FastPathCheckInputs {
                metadata_hash: &metadata_hash,
                extra_artifact_ok: None,
                watch_set_cache: params.watch_set_cache.as_deref(),
                compiler_cache: compiler_cache.as_deref(),
            };
            if let Some(hit) = crate::build_fingerprint::fast_path_check(&fast_path, &inputs)? {
                let elapsed = start.elapsed().as_secs_f64();
                return Ok(crate::build_fingerprint::assemble_fast_path_result(
                    hit,
                    ctx.build_log,
                    crate::build_fingerprint::FastPathResultInputs {
                        platform_label: "RP2040",
                        mcu: &ctx.board.mcu,
                        env_name: &params.env_name,
                        firmware_path: fast_uf2,
                        elf_path: fast_elf,
                        compile_database_path: fast_compile_db,
                        elapsed,
                    },
                ));
            }
        }

        // 5. Scan sources (core + variant)
        let core_dir = framework.get_core_dir(&ctx.board.core);
        let variant_dir = framework.get_variant_dir(&ctx.board.variant);

        let scanner = SourceScanner::new(&ctx.src_dir, &ctx.src_build_dir);
        let mut sources = scanner.scan_all_filtered(
            Some(&core_dir),
            Some(&variant_dir),
            ctx.source_filter.as_deref(),
        )?;

        tracing::info!(
            "sources: {} sketch, {} core, {} variant",
            sources.sketch_sources.len(),
            sources.core_sources.len(),
            sources.variant_sources.len(),
        );

        let mcu_config =
            super::mcu_config::get_rp2040_config_for_mcu(&ctx.board.mcu.to_lowercase())?;
        let mut defines = rp_board_defines(&ctx.board, &mcu_config);
        if let Some(max_flash) = ctx.board.max_flash {
            defines.insert("PICO_FLASH_SIZE_BYTES".to_string(), max_flash.to_string());
        }
        add_rp_manifest_defines(&framework_dir, &ctx.board.mcu, &mut defines);
        apply_rp_board_props(&board_props, &framework_dir, &mut defines);
        apply_rp_platform_defines(&framework_dir, &board_props, &mut defines)?;

        // Arduino-Pico ships framework libraries (WiFi, SPI, Wire, ...) under
        // `libraries/`. Mirror PlatformIO's LDF so their headers are visible
        // and only the sources required by the project are compiled.
        let framework_info = fbuild_packages::Package::get_info(&framework);
        let declared_deps = ctx
            .config
            .get_lib_deps(&params.env_name)
            .unwrap_or_default();
        // Bluetooth- and TinyUSB-only libraries cannot compile unless the
        // menu or the user's build_flags enable ENABLE_CLASSIC / USE_TINYUSB;
        // see `bluetooth_libs` and `tinyusb_libs`.
        let framework_libs = {
            let mut effective_defines = defines.clone();
            apply_define_flags(&ctx.user_flags, &mut effective_defines);
            let libs = super::bluetooth_libs::exclude_bluetooth_libraries_when_disabled(
                framework.get_framework_libraries(),
                &effective_defines,
                &declared_deps,
            );
            super::tinyusb_libs::exclude_tinyusb_libraries_when_disabled(
                libs,
                &effective_defines,
                &declared_deps,
            )
        };
        warn_if_lib_ldf_mode_unsupported(
            ctx.config
                .get_lib_ldf_mode(&params.env_name)
                .ok()
                .flatten()
                .as_deref(),
        );
        let framework_library_sources = match library_select_kv_store() {
            Some(store) => {
                let key_inputs = fbuild_library_select::cache::CacheKeyInputs {
                    toolchain_triple: "rp2040-arm-none-eabi",
                    framework_install_path: &framework_info.install_path,
                    framework_version: &framework_info.version,
                    preprocessor_defines: &defines,
                    declared_deps: &declared_deps,
                };
                resolve_framework_library_sources_cached(
                    &framework_libs,
                    &params.project_dir,
                    &ctx.src_dir,
                    &key_inputs,
                    store,
                )?
            }
            None => resolve_framework_library_sources_active_declared(
                &framework_libs,
                &params.project_dir,
                &ctx.src_dir,
                &defines,
                &declared_deps,
            )?,
        };
        if !framework_library_sources.is_empty() {
            tracing::info!(
                "RP2040 framework library sources added: {}",
                framework_library_sources.len()
            );
            sources
                .core_sources
                .extend(framework_library_sources.iter().cloned());
        }
        // Use the resolved core_dir/variant_dir instead of board.get_include_paths():
        // RP2040 board metadata reports `core = earlephilhower`, while the actual
        // package directory is `cores/rp2040/`.
        let mut include_dirs = vec![core_dir.clone(), variant_dir.clone()];
        let framework_include = framework_dir.join("include");
        if framework_include.exists() {
            include_dirs.push(framework_include.clone());
        }
        add_rp_manifest_includes(&framework_dir, &ctx.board.mcu, &mut include_dirs);
        if framework_include.exists() {
            add_rp_family_includes(&framework_include, &ctx.board.mcu, &mut include_dirs);
        }
        add_rp_board_includes(&board_props, &framework_dir, &mut include_dirs);
        include_dirs.extend(framework.get_framework_library_include_dirs());
        include_dirs.push(ctx.src_dir.clone());
        pipeline::discover_project_includes(&params.project_dir, &mut include_dirs)?;
        // Toolchain sysroot includes
        include_dirs.extend(toolchain.get_include_dirs());
        // Pico SDK includes
        let pico_sdk_dir = framework.get_pico_sdk_dir();
        let pico_sdk_src = pico_sdk_dir.join("src");
        if pico_sdk_src.exists() {
            // Common headers (pico.h, pico/types.h, etc.)
            let common_inc = pico_sdk_src
                .join("common")
                .join("pico_base_headers")
                .join("include");
            if common_inc.exists() {
                include_dirs.push(common_inc);
            }
            // Board headers
            let boards_inc = pico_sdk_src.join("boards").join("include");
            if boards_inc.exists() {
                include_dirs.push(boards_inc);
            }
            // ArduinoCore-API's IPAddress.h pulls in lwIP headers even for
            // non-network sketches, so include the Pico SDK lwIP roots.
            let pico_lwip_inc = pico_sdk_src
                .join("rp2_common")
                .join("pico_lwip")
                .join("include");
            if pico_lwip_inc.exists() {
                include_dirs.push(pico_lwip_inc);
            }
        }
        let lwip_inc = pico_sdk_dir
            .join("lib")
            .join("lwip")
            .join("src")
            .join("include");
        if lwip_inc.exists() {
            include_dirs.push(lwip_inc);
        }

        // Resolve lib_deps before compiler creation so dependency headers are visible (#1276).
        let lib_deps = ctx.config.get_lib_deps(&params.env_name)?;
        let lib_ignore = ctx
            .config
            .get_lib_ignore(&params.env_name)
            .unwrap_or_default();
        let external_lib_deps =
            fbuild_library_select::external_declared_deps(&lib_deps, &framework_libs);
        let lib_deps_plan = if !external_lib_deps.is_empty() {
            let temp_compiler = ArmCompiler::new(
                toolchain.get_gcc_path(),
                toolchain.get_gxx_path(),
                &ctx.board.mcu,
                &ctx.board.f_cpu,
                defines.clone(),
                include_dirs.clone(),
                mcu_config.clone(),
                params.profile,
                params.verbose,
            );
            pipeline::resolve_lib_deps(
                &external_lib_deps,
                &lib_ignore,
                &params.project_dir,
                &build_dir,
                &toolchain.get_gcc_path(),
                &toolchain.get_gxx_path(),
                &toolchain.get_ar_path(),
                &toolchain.get_gcc_ar_path(),
                &temp_compiler.c_flags(),
                &temp_compiler.cpp_flags(),
                &mut include_dirs,
                params.verbose,
                compiler_cache.as_deref(),
            )
            .await?
        } else {
            pipeline::LibDeps::default()
        };

        let compiler = ArmCompiler::new(
            toolchain.get_gcc_path(),
            toolchain.get_gxx_path(),
            &ctx.board.mcu,
            &ctx.board.f_cpu,
            defines,
            include_dirs.clone(),
            mcu_config.clone(),
            params.profile,
            params.verbose,
        )
        .with_build_unflags(ctx.build_unflags.clone())
        .with_eh_frame_policy(eh_frame_policy);

        // 7. Generate the linker script the same way upstream does.
        let linker_script =
            generate_linker_script(&framework, &ctx.build_dir, &ctx.board, &board_props)?;
        let boot2_object = compile_boot2_object(
            &compiler,
            &framework_dir,
            &ctx.build_dir,
            &ctx.board.mcu,
            board_props
                .as_ref()
                .and_then(|props| props.get("boot2"))
                .map(String::as_str)
                .unwrap_or("boot2_w25q080_2_padded_checksum"),
        )
        .await?;
        let mut mcu_config = mcu_config;
        add_rp_linker_flags(&framework_dir, &ctx.board.mcu, &mut mcu_config);
        let linker = ArmLinker::new(
            toolchain.get_gcc_path(),
            toolchain.get_ar_path(),
            toolchain.get_objcopy_path(),
            toolchain.get_size_path(),
            linker_script,
            mcu_config,
            params.profile,
            ctx.board.max_flash,
            ctx.board.max_ram,
            params.verbose,
        );

        let gcc_path = toolchain.get_gcc_path();
        let gxx_path = toolchain.get_gxx_path();
        let ar_path = toolchain.get_ar_path();
        let gcc_ar_path = toolchain.get_gcc_ar_path();
        let c_flags = compiler.c_flags();
        let cpp_flags = compiler.cpp_flags();
        // Use gcc-ar for LTO archives so the linker-plugin index is written.
        let lib_ar_path = pipeline::pick_archiver(&ar_path, &gcc_ar_path, &c_flags, &cpp_flags);
        let lib_env = pipeline::LibraryBuildEnv {
            gcc_path: &gcc_path,
            gxx_path: &gxx_path,
            ar_path: lib_ar_path,
            c_flags: &c_flags,
            cpp_flags: &cpp_flags,
            include_dirs: &include_dirs,
            verbose: params.verbose,
            jobs: crate::parallel::effective_jobs(params.jobs),
            compiler_cache: None,
        };

        let mut support_link_inputs =
            rp_support_objects(&framework_dir, &ctx.board.mcu, &board_props);
        support_link_inputs.push(boot2_object);

        // 9. Run shared sequential build pipeline
        let board_mcu = ctx.board.mcu.clone();
        let framework_archive_sources = pipeline::archive_eligible_library_sources(
            &framework_libs,
            &framework_library_sources,
            ctx.lib_archive,
        )?;
        let mut build_result = pipeline::run_sequential_build_with_optional_framework_libs(
            &compiler,
            &linker,
            ctx,
            params,
            &sources,
            &support_link_inputs,
            lib_deps_plan,
            Some(&lib_env),
            Some(&framework_archive_sources),
            TargetArchitecture::Arm,
            "RP2040",
            start,
        )
        .await?;

        if build_result.success && !params.compiledb_only {
            let elf = build_result.elf_path.as_deref().ok_or_else(|| {
                fbuild_core::FbuildError::BuildFailed(
                    "RP2040 link succeeded without a firmware ELF artifact".to_string(),
                )
            })?;
            let uf2 = elf.with_extension("uf2");
            convert_elf_to_uf2(&picotool.executable(), elf, &uf2, &board_mcu).await?;
            build_result.firmware_path = Some(uf2);
        }

        if build_result.success
            && !params.compiledb_only
            && !params.symbol_analysis
            && params.symbol_analysis_path.is_none()
        {
            crate::build_fingerprint::persist_fast_path_success(
                &fast_path,
                &FastPathPersistInputs {
                    metadata_hash: &metadata_hash,
                    size_info: build_result.size_info.clone(),
                    watch_set_cache: params.watch_set_cache.as_deref(),
                    compiler_cache: compiler_cache.as_deref(),
                },
            );
        }

        Ok(build_result)
    }
}

/// Create an RP2040 orchestrator.
pub fn create() -> Box<dyn BuildOrchestrator> {
    Box::new(Rp2040Orchestrator)
}

/// Check if a project is configured for RP2040.
pub fn is_rp2040_project(project_dir: &Path, env_name: &str) -> bool {
    crate::pipeline::is_platform_project(project_dir, env_name, fbuild_core::Platform::RaspberryPi)
}

fn add_rp_family_includes(
    framework_include: &Path,
    mcu: &str,
    include_dirs: &mut Vec<std::path::PathBuf>,
) {
    let family = if mcu.to_lowercase().starts_with("rp2350") {
        "rp2350"
    } else {
        "rp2040"
    };
    let family_dir = framework_include.join(family);
    if !family_dir.is_dir() {
        return;
    }

    include_dirs.push(family_dir.clone());
    if let Ok(entries) = std::fs::read_dir(&family_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                include_dirs.push(path);
            }
        }
    }
}

fn add_rp_manifest_includes(
    framework_dir: &Path,
    mcu: &str,
    include_dirs: &mut Vec<std::path::PathBuf>,
) {
    for path in rp_manifest_include_files(framework_dir, mcu) {
        add_prefixed_include_file(&path, framework_dir, include_dirs);
    }
}

fn add_rp_manifest_defines(framework_dir: &Path, mcu: &str, defines: &mut HashMap<String, String>) {
    for path in rp_manifest_define_files(framework_dir, mcu) {
        add_define_file(&path, defines);
    }
}

fn rp_manifest_include_files(framework_dir: &Path, mcu: &str) -> Vec<std::path::PathBuf> {
    let family = if mcu.to_lowercase().starts_with("rp2350") {
        "rp2350"
    } else {
        "rp2040"
    };
    vec![
        framework_dir.join("lib").join("core_inc.txt"),
        framework_dir
            .join("lib")
            .join(family)
            .join("platform_inc.txt"),
    ]
}

fn rp_manifest_define_files(framework_dir: &Path, mcu: &str) -> Vec<std::path::PathBuf> {
    let family = if mcu.to_lowercase().starts_with("rp2350") {
        "rp2350"
    } else {
        "rp2040"
    };
    vec![
        framework_dir.join("lib").join("platform_def.txt"),
        framework_dir
            .join("lib")
            .join(family)
            .join("platform_def.txt"),
    ]
}

fn add_prefixed_include_file(
    include_file: &Path,
    base_dir: &Path,
    include_dirs: &mut Vec<std::path::PathBuf>,
) {
    let Ok(content) = std::fs::read_to_string(include_file) else {
        return;
    };

    for line in content.lines() {
        let trimmed = line.trim();
        let rel = trimmed
            .strip_prefix("-iwithprefixbefore/")
            .or_else(|| trimmed.strip_prefix("-iwithprefixbefore"));
        let Some(rel) = rel else {
            continue;
        };
        let path = base_dir.join(rel.trim_start_matches('/'));
        if path.is_dir() {
            include_dirs.push(path);
        }
    }
}

fn add_define_file(define_file: &Path, defines: &mut HashMap<String, String>) {
    let Ok(content) = std::fs::read_to_string(define_file) else {
        return;
    };

    let flags = content
        .lines()
        .flat_map(fbuild_core::shell_split::split)
        .collect::<Vec<_>>();
    apply_define_flags(&flags, defines);
}

/// Apply Arduino-Pico's framework compiler definitions, with selected board
/// properties overriding platform defaults. SdFat's public-copy setting lives
/// in platform.txt, not boards.txt, and is required to compile bundled SDFS.
fn apply_rp_platform_defines(
    framework_dir: &Path,
    board_props: &Option<HashMap<String, String>>,
    defines: &mut HashMap<String, String>,
) -> Result<()> {
    let platform_txt = framework_dir.join("platform.txt");
    let content = std::fs::read_to_string(platform_txt)?;
    let property = |name: &str| {
        content.lines().find_map(|line| {
            let (key, value) = line.trim().split_once('=')?;
            (key.trim() == name).then(|| value.trim())
        })
    };
    let sdfat_flags = board_props
        .as_ref()
        .and_then(|props| props.get("sdfatdefines"))
        .map(String::as_str)
        .or_else(|| property("build.sdfatdefines"));
    if let Some(flags) = sdfat_flags {
        let expanded = flags.replace("{runtime.platform.path}", &framework_dir.to_string_lossy());
        apply_define_flags(&fbuild_core::shell_split::split(&expanded), defines);
    }

    let Some(flags) = property("compiler.netdefines") else {
        return Ok(());
    };

    let libpicowdefs = board_props
        .as_ref()
        .and_then(|props| props.get("libpicowdefs"))
        .map(String::as_str)
        .unwrap_or_default();
    let expanded = flags.replace("{build.libpicowdefs}", libpicowdefs);
    let tokens = fbuild_core::shell_split::split(&expanded);
    apply_define_flags(&tokens, defines);
    Ok(())
}

fn add_rp_board_includes(
    board_props: &Option<HashMap<String, String>>,
    framework_dir: &Path,
    include_dirs: &mut Vec<std::path::PathBuf>,
) {
    let Some(props) = board_props.as_ref() else {
        return;
    };
    let Some(flags) = props.get("usbstack_flags") else {
        return;
    };
    let expanded = flags.replace("{runtime.platform.path}", &framework_dir.to_string_lossy());
    for token in fbuild_core::shell_split::split(&expanded) {
        if let Some(path) = token.strip_prefix("-I") {
            let candidate = Path::new(path);
            if candidate.is_dir() {
                include_dirs.push(candidate.to_path_buf());
            }
        }
    }
}

fn apply_define_flags(flags: &[String], defines: &mut HashMap<String, String>) {
    defines.extend(fbuild_core::compiler_flags::parse_define_flags(flags));
}

fn rp_family(mcu: &str) -> &'static str {
    if mcu.to_lowercase().starts_with("rp2350") {
        "rp2350"
    } else {
        "rp2040"
    }
}

fn generate_linker_script(
    framework: &fbuild_packages::library::Rp2040Cores,
    build_dir: &Path,
    board: &fbuild_config::BoardConfig,
    board_props: &Option<HashMap<String, String>>,
) -> Result<PathBuf> {
    let template = framework.get_linker_script(&board.variant, &board.mcu);
    let mut content = std::fs::read_to_string(&template).map_err(|e| {
        fbuild_core::FbuildError::BuildFailed(format!(
            "failed to read RP2040 linker script template {}: {}",
            template.display(),
            e
        ))
    })?;

    let props = board_props.as_ref();
    let flash_length = props
        .and_then(|p| p.get("flash_length"))
        .cloned()
        .or_else(|| board.max_flash.map(|value| value.to_string()))
        .ok_or_else(|| {
            fbuild_core::FbuildError::BuildFailed(format!(
                "RP2040 board '{}' is missing flash_length / maximum_size metadata",
                board.name
            ))
        })?;
    let ram_length = props
        .and_then(|p| p.get("ram_length"))
        .cloned()
        .or_else(|| board.max_ram.map(|value| format!("{}k", value / 1024)))
        .ok_or_else(|| {
            fbuild_core::FbuildError::BuildFailed(format!(
                "RP2040 board '{}' is missing ram_length / maximum_ram_size metadata",
                board.name
            ))
        })?;

    let flash_total = props
        .and_then(|p| p.get("flash_total"))
        .and_then(|value| value.parse::<u64>().ok())
        .or(board.max_flash)
        .unwrap_or(0);
    let flash_base = 0x1000_0000u64;
    let default_flash_end = flash_base.saturating_add(flash_total);
    let default_flash_end = format!("0x{default_flash_end:08x}");

    let substitutions = [
        ("__FLASH_LENGTH__", flash_length),
        (
            "__EEPROM_START__",
            props
                .and_then(|p| p.get("eeprom_start"))
                .cloned()
                .unwrap_or_else(|| default_flash_end.clone()),
        ),
        (
            "__FS_START__",
            props
                .and_then(|p| p.get("fs_start"))
                .cloned()
                .unwrap_or_else(|| default_flash_end.clone()),
        ),
        (
            "__FS_END__",
            props
                .and_then(|p| p.get("fs_end"))
                .cloned()
                .unwrap_or_else(|| default_flash_end.clone()),
        ),
        ("__RAM_LENGTH__", ram_length),
        (
            "__PSRAM_LENGTH__",
            props
                .and_then(|p| p.get("psram_length"))
                .cloned()
                .unwrap_or_else(|| "0x000000".to_string()),
        ),
    ];

    for (needle, replacement) in substitutions {
        content = content.replace(needle, &replacement);
    }

    let output = build_dir.join("memmap_default.ld");
    std::fs::write(&output, content).map_err(|e| {
        fbuild_core::FbuildError::BuildFailed(format!(
            "failed to write generated RP2040 linker script {}: {}",
            output.display(),
            e
        ))
    })?;
    tracing::info!(
        "generated RP2040 linker script at {} from {}",
        output.display(),
        template.display()
    );
    Ok(output)
}

async fn compile_boot2_object(
    compiler: &ArmCompiler,
    framework_dir: &Path,
    build_dir: &Path,
    mcu: &str,
    boot2_name: &str,
) -> Result<PathBuf> {
    let boot2_source = framework_dir
        .join("boot2")
        .join(rp_family(mcu))
        .join(format!("{boot2_name}.S"));
    if !boot2_source.exists() {
        return Err(fbuild_core::FbuildError::BuildFailed(format!(
            "RP2040 boot2 source not found: {}",
            boot2_source.display()
        )));
    }

    let boot2_object = build_dir.join("boot2.o");
    let extra_flags = vec![
        "-I".to_string(),
        framework_dir
            .join("pico-sdk")
            .join("src")
            .join(rp_family(mcu))
            .join("hardware_regs")
            .join("include")
            .to_string_lossy()
            .to_string(),
        "-I".to_string(),
        framework_dir
            .join("pico-sdk")
            .join("src")
            .join("common")
            .join("pico_binary_info")
            .join("include")
            .to_string_lossy()
            .to_string(),
    ];
    let mut boot2_flags = compiler.c_flags();
    boot2_flags.retain(|flag| {
        !matches!(
            flag.as_str(),
            "-flto" | "-fuse-linker-plugin" | "-fno-fat-lto-objects"
        )
    });
    let result = crate::compiler::Compiler::compile_one(
        compiler,
        compiler.gcc_path(),
        &boot2_source,
        &boot2_object,
        &boot2_flags,
        &extra_flags,
    )
    .await?;
    if !result.success {
        return Err(fbuild_core::FbuildError::BuildFailed(format!(
            "RP2040 boot2 compile failed for {}:\n{}",
            boot2_source.display(),
            result.stderr
        )));
    }
    Ok(boot2_object)
}

fn add_rp_linker_flags(
    framework_dir: &Path,
    mcu: &str,
    mcu_config: &mut crate::generic_arm::ArmMcuConfig,
) {
    let family = rp_family(mcu);
    let mut extra_flags = vec![
        format!(
            "@{}",
            framework_dir
                .join("lib")
                .join(family)
                .join("platform_wrap.txt")
                .display()
        ),
        format!(
            "@{}",
            framework_dir.join("lib").join("core_wrap.txt").display()
        ),
        "-u_printf_float".to_string(),
        "-u_scanf_float".to_string(),
        "-Wl,--no-warn-rwx-segments".to_string(),
        "-Wl,--check-sections".to_string(),
        "-Wl,--unresolved-symbols=report-all".to_string(),
        "-Wl,--warn-common".to_string(),
        "-Wl,--undefined=runtime_init_install_ram_vector_table".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_clocks".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_bootrom_reset".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_early_resets".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_usb_power_down".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_post_clock_resets".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_spin_locks_reset".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_boot_locks_reset".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_bootrom_locking_enable".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_mutex".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_default_alarm_pool".to_string(),
        "-Wl,--undefined=__pre_init_first_per_core_initializer".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_per_core_bootrom_reset".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_per_core_h3_irq_registers".to_string(),
        "-Wl,--undefined=__pre_init_runtime_init_per_core_irq_priorities".to_string(),
        "-Wl,--start-group".to_string(),
    ];
    mcu_config.linker_flags.append(&mut extra_flags);
    mcu_config.linker_libs.push("-Wl,--end-group".to_string());
}

fn rp_support_objects(
    framework_dir: &Path,
    mcu: &str,
    board_props: &Option<HashMap<String, String>>,
) -> Vec<PathBuf> {
    let family = rp_family(mcu);
    let lib_dir = framework_dir.join("lib").join(family);
    let network_library = board_props
        .as_ref()
        .and_then(|props| props.get("libpicow"))
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("libipv4.a");
    let mut objects = vec![
        lib_dir.join("ota.o"),
        lib_dir.join("libpico.a"),
        lib_dir.join(network_library),
        lib_dir.join("libbearssl.a"),
    ];
    objects.retain(|path| path.exists());
    objects
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn platform_default_policy_invalidates_legacy_firmware_cache() {
        assert_policy_invalidates_legacy_firmware_cache("platform_define_policy", None);
    }

    #[test]
    fn board_define_precedence_invalidates_previous_firmware_cache() {
        assert_policy_invalidates_legacy_firmware_cache(
            "platform_define_policy",
            Some("platform-sdfatdefaults-v1"),
        );
    }

    #[test]
    fn framework_archive_policy_invalidates_legacy_firmware_cache() {
        assert_policy_invalidates_legacy_firmware_cache("framework_library_linkage", None);
    }

    #[test]
    fn local_archive_policy_invalidates_sdk_only_firmware_cache() {
        assert_policy_invalidates_legacy_firmware_cache(
            "framework_library_linkage",
            Some("archive"),
        );
    }

    fn assert_policy_invalidates_legacy_firmware_cache(policy: &str, previous_value: Option<&str>) {
        use crate::build_fingerprint::{
            PersistedBuildFingerprint, fast_path_check, hash_watch_set_stamps, save_json,
            stable_hash_json,
        };

        let metadata = Rp2040FingerprintMetadata {
            version: BUILD_FINGERPRINT_VERSION,
            platform_define_policy: RP_DEFINE_POLICY,
            framework_library_linkage: "local-and-framework-archive-v2",
            env_name: "pico".into(),
            profile: "release".into(),
            board_name: "Pico".into(),
            board_mcu: "rp2040".into(),
            board_define: "ARDUINO_RASPBERRY_PI_PICO".into(),
            board_core: "rp2040".into(),
            board_variant: "rpipico".into(),
            board_f_cpu: "133000000L".into(),
            board_extra_flags: None,
            board_upload_protocol: None,
            board_menu_overrides: BTreeMap::new(),
            board_defines: BTreeMap::new(),
            platform: "raspberrypi".into(),
            max_flash: None,
            max_ram: None,
            eh_frame_policy: "strip",
        };
        let current = serde_json::to_value(&metadata).unwrap();
        let mut legacy = current.clone();
        // Successful builds before the policy change did not encode this field.
        legacy.as_object_mut().unwrap().remove(policy);
        if let Some(value) = previous_value {
            legacy
                .as_object_mut()
                .unwrap()
                .insert(policy.into(), value.into());
        }
        let current_hash = stable_hash_json(&current).unwrap();
        let legacy_hash = stable_hash_json(&legacy).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let source_dir = tmp.path().join("src");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("main.cpp"), "void setup() {}\n").unwrap();
        let firmware = tmp.path().join("firmware.elf");
        std::fs::write(&firmware, "previous successful firmware").unwrap();
        let mut contract = FastPathContract::new(tmp.path());
        contract.add_watch_root("project", &source_dir);
        contract.add_required_artifacts([firmware]);
        let mut persisted = PersistedBuildFingerprint {
            version: BUILD_FINGERPRINT_VERSION,
            metadata_hash: legacy_hash,
            file_set_hash: Some(hash_watch_set_stamps(contract.watches()).unwrap()),
            size_info: None,
        };
        save_json(contract.fingerprint_path(), &persisted).unwrap();
        let inputs = FastPathCheckInputs {
            metadata_hash: &current_hash,
            extra_artifact_ok: None,
            watch_set_cache: None,
            compiler_cache: None,
        };
        assert!(
            fast_path_check(&contract, &inputs).unwrap().is_none(),
            "firmware built without current {policy} must be rebuilt"
        );
        persisted.metadata_hash = current_hash.clone();
        save_json(contract.fingerprint_path(), &persisted).unwrap();
        assert!(
            fast_path_check(&contract, &inputs).unwrap().is_some(),
            "unchanged firmware built with current {policy} remains reusable"
        );
    }

    #[test]
    fn rp2040_consumes_resolved_framework_toolchain_and_picotool() {
        let tmp = tempfile::tempdir().unwrap();
        let overrides = HashMap::from([
            (
                "framework-arduinopico".into(),
                fbuild_config::PackageOverride::new("https://example.test/pico.zip", "4.4.0"),
            ),
            (
                "toolchain-rp2040-earlephilhower".into(),
                fbuild_config::PackageOverride::new("https://example.test/gcc.tar.gz", "5.0.0"),
            ),
            (
                "tool-picotool-rp2040-earlephilhower".into(),
                fbuild_config::PackageOverride::new(
                    "https://example.test/picotool.tar.gz",
                    "5.0.0",
                ),
            ),
        ]);
        let (toolchain, picotool, cores) =
            rp2040_packages_from_resolved(tmp.path(), None, &overrides);
        assert_eq!(
            fbuild_packages::Package::get_info(&toolchain).version,
            "5.0.0"
        );
        assert_eq!(
            fbuild_packages::Package::get_info(&picotool).version,
            "5.0.0"
        );
        assert_eq!(fbuild_packages::Package::get_info(&cores).version, "4.4.0");
    }

    #[test]
    fn test_rp2040_orchestrator_platform() {
        let orch = Rp2040Orchestrator;
        assert_eq!(orch.platform(), Platform::RaspberryPi);
    }

    #[test]
    fn test_rp_support_objects_uses_selected_bluetooth_network_library() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_dir = tmp.path().join("lib").join("rp2350");
        std::fs::create_dir_all(&lib_dir).unwrap();
        for name in [
            "ota.o",
            "libpico.a",
            "libipv4.a",
            "libipv4-bt.a",
            "libbearssl.a",
        ] {
            std::fs::write(lib_dir.join(name), "").unwrap();
        }
        let props = Some(HashMap::from([(
            String::from("libpicow"),
            String::from("libipv4-bt.a"),
        )]));

        let inputs = rp_support_objects(tmp.path(), "rp2350", &props);

        assert!(inputs.contains(&lib_dir.join("libipv4-bt.a")));
        assert!(!inputs.contains(&lib_dir.join("libipv4.a")));
    }

    #[test]
    fn test_add_rp_family_includes_discovers_mcu_specific_subdirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rp2040 = tmp.path().join("rp2040");
        std::fs::create_dir_all(rp2040.join("pico_base")).unwrap();
        std::fs::create_dir_all(rp2040.join("hardware_gpio")).unwrap();

        let mut include_dirs = Vec::new();
        add_rp_family_includes(tmp.path(), "rp2040", &mut include_dirs);

        assert!(include_dirs.contains(&rp2040));
        assert!(include_dirs.contains(&rp2040.join("pico_base")));
        assert!(include_dirs.contains(&rp2040.join("hardware_gpio")));
    }

    #[test]
    fn test_add_prefixed_include_file_reads_platformio_manifest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp
            .path()
            .join("pico-sdk")
            .join("src")
            .join("rp2_common")
            .join("pico_platform")
            .join("include");
        std::fs::create_dir_all(&target).unwrap();

        let manifest = tmp.path().join("core_inc.txt");
        std::fs::write(
            &manifest,
            "-iwithprefixbefore/pico-sdk/src/rp2_common/pico_platform/include\n",
        )
        .unwrap();

        let mut include_dirs = Vec::new();
        add_prefixed_include_file(&manifest, tmp.path(), &mut include_dirs);

        assert_eq!(include_dirs, vec![target]);
    }

    #[test]
    fn test_add_define_file_reads_platformio_manifest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manifest = tmp.path().join("platform_def.txt");
        std::fs::write(&manifest, "-DTARGET_RP2040\n-DPICO_RP2040=1 \n").unwrap();

        let mut defines = HashMap::new();
        add_define_file(&manifest, &mut defines);

        assert_eq!(defines.get("TARGET_RP2040").map(String::as_str), Some("1"));
        assert_eq!(defines.get("PICO_RP2040").map(String::as_str), Some("1"));
    }

    #[test]
    fn test_add_rp_manifest_defines_reads_common_and_family_manifests() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_dir = tmp.path().join("lib");
        let family_dir = lib_dir.join("rp2350");
        std::fs::create_dir_all(&family_dir).unwrap();
        std::fs::write(
            lib_dir.join("platform_def.txt"),
            "-DPICO_CYW43_ARCH_HEADER=stdint.h\n-DFAMILY_OVERRIDE=common\n",
        )
        .unwrap();
        std::fs::write(
            family_dir.join("platform_def.txt"),
            "-DPICO_RP2350=1\n-DFAMILY_OVERRIDE=rp2350\n",
        )
        .unwrap();

        let mut defines = HashMap::new();
        add_rp_manifest_defines(tmp.path(), "rp2350", &mut defines);

        assert_eq!(
            defines.get("PICO_CYW43_ARCH_HEADER").map(String::as_str),
            Some("stdint.h")
        );
        assert_eq!(defines.get("PICO_RP2350").map(String::as_str), Some("1"));
        assert_eq!(
            defines.get("FAMILY_OVERRIDE").map(String::as_str),
            Some("rp2350")
        );
    }

    #[test]
    fn test_rp_platform_sdfat_defaults_without_network_flags() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("platform.txt"),
            "build.sdfatdefines=-DFILE_COPY_CONSTRUCTOR_SELECT=FILE_COPY_CONSTRUCTOR_PUBLIC -DUSE_UTF8_LONG_NAMES=1 -DDISABLE_FS_H_WARNING=1\n",
        )
        .unwrap();
        let mut defines = HashMap::new();
        apply_rp_platform_defines(tmp.path(), &None, &mut defines).unwrap();
        assert_eq!(
            defines
                .get("FILE_COPY_CONSTRUCTOR_SELECT")
                .map(String::as_str),
            Some("FILE_COPY_CONSTRUCTOR_PUBLIC")
        );
        assert_eq!(
            defines.get("USE_UTF8_LONG_NAMES").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            defines.get("DISABLE_FS_H_WARNING").map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    #[ignore = "requires Arduino-Pico SDK and GCC in FBUILD_TEST_PICO_FRAMEWORK and FBUILD_TEST_PICO_CXX"]
    async fn test_rp_platform_sdfat_compiles_real_sdk_sdfs() {
        let framework = fbuild_core::path::NormalizedPath::from(
            std::env::var("FBUILD_TEST_PICO_FRAMEWORK").unwrap(),
        )
        .into_path_buf();
        let cxx =
            fbuild_core::path::NormalizedPath::from(std::env::var("FBUILD_TEST_PICO_CXX").unwrap())
                .into_path_buf();
        for board_id in ["rpipico", "rpipico2"] {
            let board =
                fbuild_config::BoardConfig::from_board_id(board_id, &HashMap::new()).unwrap();
            let props = crate::arduino_props::load_board_props_with_default_menus(
                &framework.join("boards.txt"),
                board_id,
            );
            let mcu = super::super::mcu_config::get_rp2040_config_for_mcu(&board.mcu).unwrap();
            let mut defines = rp_board_defines(&board, &mcu);
            add_rp_manifest_defines(&framework, &board.mcu, &mut defines);
            apply_rp_board_props(&props, &framework, &mut defines);
            apply_rp_platform_defines(&framework, &props, &mut defines).unwrap();
            let mut includes = vec![
                framework.join("cores/rp2040"),
                framework.join("variants").join(&board.variant),
                framework.join("include"),
            ];
            add_rp_manifest_includes(&framework, &board.mcu, &mut includes);
            add_rp_family_includes(&framework.join("include"), &board.mcu, &mut includes);
            add_rp_board_includes(&props, &framework, &mut includes);
            for library in ["SDFS", "SdFat", "SPI"] {
                includes.push(framework.join("libraries").join(library).join("src"));
            }
            let compiler = ArmCompiler::new(
                cxx.clone(),
                cxx.clone(),
                &board.mcu,
                &board.f_cpu,
                defines,
                includes,
                mcu,
                fbuild_core::BuildProfile::Quick,
                false,
            );
            let mut command = vec![cxx.to_string_lossy().into_owned()];
            command.extend(
                compiler
                    .cpp_flags()
                    .into_iter()
                    .filter(|flag| flag != "-MMD"),
            );
            command.push("-fsyntax-only".into());
            command.push(
                framework
                    .join("libraries/SDFS/src/SDFS.cpp")
                    .to_string_lossy()
                    .into_owned(),
            );
            let args: Vec<&str> = command.iter().map(String::as_str).collect();
            let output = fbuild_core::subprocess::run_command(
                &args,
                None,
                None,
                Some(std::time::Duration::from_secs(60)),
            )
            .await
            .unwrap();
            assert!(output.success(), "{board_id}: {}", output.stderr);
        }
    }

    #[test]
    fn test_rp_platform_sdfat_board_override_replaces_default_flags() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("platform.txt"),
            "build.sdfatdefines=-DFILE_COPY_CONSTRUCTOR_SELECT=FILE_COPY_CONSTRUCTOR_PUBLIC -DUSE_UTF8_LONG_NAMES=1\n",
        )
        .unwrap();
        let board_props = Some(HashMap::from([(
            "sdfatdefines".to_string(),
            "-DFILE_COPY_CONSTRUCTOR_SELECT=FILE_COPY_CONSTRUCTOR_PRIVATE".to_string(),
        )]));
        let mut defines = HashMap::new();
        apply_rp_platform_defines(tmp.path(), &board_props, &mut defines).unwrap();
        assert_eq!(
            defines
                .get("FILE_COPY_CONSTRUCTOR_SELECT")
                .map(String::as_str),
            Some("FILE_COPY_CONSTRUCTOR_PRIVATE")
        );
        assert!(!defines.contains_key("USE_UTF8_LONG_NAMES"));
    }

    #[test]
    fn test_apply_rp_platform_net_defines_expands_board_wifi_flags() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("platform.txt"),
            "compiler.netdefines={build.libpicowdefs} -DLWIP_IGMP=1 -DLWIP_CHECKSUM_CTRL_PER_NETIF=1\n",
        )
        .unwrap();
        let board_props = Some(HashMap::from([(
            "libpicowdefs".to_string(),
            "-DLWIP_IPV6=0 -DLWIP_IPV4=1".to_string(),
        )]));
        let mut defines = HashMap::new();

        apply_rp_platform_defines(tmp.path(), &board_props, &mut defines).unwrap();

        assert_eq!(defines.get("LWIP_IPV6").map(String::as_str), Some("0"));
        assert_eq!(defines.get("LWIP_IPV4").map(String::as_str), Some("1"));
        assert_eq!(defines.get("LWIP_IGMP").map(String::as_str), Some("1"));
        assert_eq!(
            defines
                .get("LWIP_CHECKSUM_CTRL_PER_NETIF")
                .map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn test_apply_rp_board_props_applies_wifi_country() {
        let board_props = Some(HashMap::from([(
            "wificc".to_string(),
            "-DWIFICC=CYW43_COUNTRY_WORLDWIDE".to_string(),
        )]));
        let mut defines = HashMap::new();

        apply_rp_board_props(&board_props, Path::new("framework"), &mut defines);

        assert_eq!(
            defines.get("WIFICC").map(String::as_str),
            Some("CYW43_COUNTRY_WORLDWIDE")
        );
    }

    #[test]
    fn test_apply_rp_board_props_applies_flash_layout_defines() {
        let board_props = Some(HashMap::from([
            ("flash_total".to_string(), "4194304".to_string()),
            ("fs_start".to_string(), "272097280".to_string()),
            ("fs_end".to_string(), "272621568".to_string()),
        ]));
        let mut defines = HashMap::new();

        apply_rp_board_props(&board_props, Path::new("framework"), &mut defines);

        assert_eq!(
            defines.get("PICO_FLASH_SIZE_BYTES").map(String::as_str),
            Some("4194304")
        );
        assert_eq!(
            defines.get("FS_START").map(String::as_str),
            Some("272097280")
        );
        assert_eq!(defines.get("FS_END").map(String::as_str), Some("272621568"));
    }

    #[test]
    fn test_generate_linker_script_substitutes_family_values() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).unwrap();
        // An isolated cache root: `get_variant_dir` writes below the cache, and
        // the ambient root is the user's real install. Writing the test's
        // template there both pollutes a live framework and, when the core is
        // not installed yet, creates a sentinel-less tree the installer used to
        // trust (FastLED/fbuild#2043).
        let framework = fbuild_packages::library::Rp2040Cores::with_cache_root(
            tmp.path(),
            &tmp.path().join("cache"),
        );
        let mut board = fbuild_test_support::board_for_test("rpipico");
        board.variant = "fbuild-test-rpipico".to_string();
        board.max_flash = Some(2_097_152);
        board.max_ram = Some(262_144);
        let template = framework
            .get_variant_dir(&board.variant)
            .join("memmap_default.ld");
        std::fs::create_dir_all(template.parent().unwrap()).unwrap();
        std::fs::write(
            &template,
            "FLASH=__FLASH_LENGTH__ RAM=__RAM_LENGTH__ FS=__FS_START__-__FS_END__ EEPROM=__EEPROM_START__ PSRAM=__PSRAM_LENGTH__",
        )
        .unwrap();

        let mut props = HashMap::new();
        props.insert("flash_length".to_string(), "2093056".to_string());
        props.insert("ram_length".to_string(), "256k".to_string());
        props.insert("fs_start".to_string(), "270528512".to_string());
        props.insert("fs_end".to_string(), "270528512".to_string());
        props.insert("eeprom_start".to_string(), "270528512".to_string());

        let output = generate_linker_script(&framework, &build_dir, &board, &Some(props)).unwrap();
        let generated = std::fs::read_to_string(output).unwrap();
        assert!(generated.contains("FLASH=2093056"));
        assert!(generated.contains("RAM=256k"));
        assert!(generated.contains("FS=270528512-270528512"));
        assert!(generated.contains("EEPROM=270528512"));
        assert!(generated.contains("PSRAM=0x000000"));
    }

    #[test]
    fn test_fast_path_contract_preserves_missing_dep_libs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build_dir = tmp.path().join("build");
        let project_dir = tmp.path().join("project");
        std::fs::create_dir_all(&build_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();

        let contract =
            FastPathContract::for_project_outputs(&build_dir, &project_dir, Vec::<PathBuf>::new());
        assert_eq!(contract.watches().len(), 2);
        assert_eq!(contract.watches()[0].root, project_dir);
        assert_eq!(contract.watches()[1].root, build_dir.join("libs"));
    }

    #[test]
    fn test_fast_path_contract_includes_dep_libs_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build_dir = tmp.path().join("build");
        let project_dir = tmp.path().join("project");
        let dep_libs_dir = build_dir.join("libs");
        std::fs::create_dir_all(&dep_libs_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();

        let contract =
            FastPathContract::for_project_outputs(&build_dir, &project_dir, Vec::<PathBuf>::new());
        assert_eq!(contract.watches().len(), 2);
        assert_eq!(contract.watches()[0].root, project_dir);
        assert_eq!(contract.watches()[1].root, dep_libs_dir);
    }
}
