//! AVR build orchestrator â€” wires together config, packages, compiler, linker.
//!
//! Build phases:
//! 1. Parse platformio.ini
//! 2. Load board config
//! 3. Ensure avr-gcc toolchain
//! 4. Ensure Arduino AVR core
//! 5. Setup build directories
//! 6. Scan source files
//! 7. Compile all sources
//! 8. Link into firmware.elf
//! 9. Convert to firmware.hex
//! 10. Report size

use std::path::{Path, PathBuf};
use std::time::Instant;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{Platform, Result};
use serde::Serialize;

use crate::build_fingerprint::{
    BUILD_FINGERPRINT_VERSION, FastPathCheckInputs, FastPathContract, FastPathPersistInputs,
    expected_fast_path_artifacts, stable_hash_with_build_config,
};
use crate::compile_database::TargetArchitecture;
use crate::compiler::Compiler as _;
use crate::pipeline;
use crate::{BuildOrchestrator, BuildParams, BuildResult, SourceScanner};

use super::avr_compiler::AvrCompiler;
use super::avr_linker::AvrLinker;

/// AVR platform build orchestrator.
pub struct AvrOrchestrator;

/// Per-build metadata hashed into the AVR no-op fast path.
///
/// Any field that can change the produced firmware belongs here;
/// a change flips the hash and forces a full rebuild. Keep this in
/// sync with what [`AvrCompiler`] / [`AvrLinker`] actually read off
/// of `BoardConfig` â€” extra fields only cost a tiny amount of CPU,
/// but missing fields silently let stale artifacts get reused.
#[derive(Debug, Serialize)]
struct AvrFingerprintMetadata {
    version: u32,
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
    board_upload_speed: Option<String>,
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

#[async_trait::async_trait]
impl BuildOrchestrator for AvrOrchestrator {
    fn platform(&self) -> Platform {
        Platform::AtmelAvr
    }

    #[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
    async fn build(&self, params: &BuildParams) -> Result<BuildResult> {
        let start = Instant::now();
        // Env-gated per-phase timer (FBUILD_PERF_LOG=1); zero-overhead when unset.
        let mut perf = crate::perf_log::PerfTimer::new("avr-orchestrator");

        // Wrapper-binary discovery removed in FastLED/fbuild#800 â€” every
        // compile dispatches through the embedded zccache service. The
        // `compiler_cache: Option<PathBuf>` slot is retained as a dead
        // pass-through for the per-platform compiler API until a future
        // PR rewrites those signatures.
        let compiler_cache: Option<std::path::PathBuf> = None;

        // 1-2. Parse config, load board, setup build dirs, resolve src dir,
        //      collect flags. `new_with_perf` records its own sub-phases
        //      (config-parse, board-load, build-dirs, flag-collect) into
        //      the shared `perf` timer.
        let mut ctx = pipeline::BuildContext::new_with_perf(params, Some(&mut perf)).await?;

        // Compute eh_frame strip policy once per build (FastLED/fbuild#244).
        // No sdkconfig on AVR.
        let eh_frame_policy =
            crate::eh_frame_policy_compute::compute_eh_frame_policy(&ctx, params.profile, None);

        // 3-4. Resolve the avr-gcc toolchain and Arduino core packages.
        //
        // The board core selects the PlatformIO framework package name.
        // Registry pins resolve exact payloads; URL overrides keep their
        // existing precedence and cache identity.
        let env_config = ctx.config.get_env_config(&params.env_name).ok();
        let (toolchain, framework) =
            avr_packages(&params.project_dir, env_config, &ctx.board).await?;
        use fbuild_packages::Package as _;
        let toolchain_info = toolchain.get_info();
        let framework_info = framework.get_info();
        if let Some(env) = env_config {
            let platform_request = env
                .get("platform")
                .map(String::as_str)
                .unwrap_or("atmelavr");
            let package_request = env
                .get("platform_packages")
                .map(|value| value.split_whitespace().collect::<Vec<_>>().join(", "))
                .unwrap_or_else(|| "(default)".to_string());
            ctx.build_log.push(format!(
                "AVR requested: platform={platform_request}; platform_packages={package_request}"
            ));
        }
        ctx.build_log.push(format!(
            "AVR resolved: {}@{} ({}); {}@{} ({})",
            toolchain_info.name,
            toolchain_info.version,
            toolchain_info.url,
            framework_info.name,
            framework_info.version,
            framework_info.url,
        ));

        // 3. Ensure toolchain
        let toolchain_dir = {
            let _g = perf.phase("toolchain-ensure");
            fbuild_packages::Package::ensure_installed(&toolchain).await?
        };
        tracing::info!("avr-gcc toolchain at {}", toolchain_dir.display());

        use fbuild_packages::Toolchain as _;
        pipeline::log_toolchain_version(&toolchain.get_gcc_path(), "avr-gcc", &mut ctx.build_log)
            .await;

        // 4. Ensure Arduino core
        let (_framework_dir, core_dir, variant_dir) = {
            let _g = perf.phase("framework-ensure");
            ensure_avr_framework(&framework, &ctx.board.core, &ctx.board.variant).await?
        };

        // 4.5. Warm-build fast path.
        //
        // All link-affecting config that influences the produced ELF gets
        // folded into `metadata_hash`. If it matches the persisted fingerprint
        // AND the watched inputs (project + resolved libs) are byte-identical
        // since the last successful build, skip the entire compile/link stack.
        // This lives here rather than before `ensure_installed` so the hashed
        // toolchain/framework paths reflect the real install location.
        let build_dir = &ctx.build_dir;
        let metadata_hash = stable_hash_with_build_config(
            &AvrFingerprintMetadata {
                version: BUILD_FINGERPRINT_VERSION,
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
                board_upload_speed: ctx.board.upload_speed.clone(),
                platform: "atmelavr".to_string(),
                max_flash: ctx.board.max_flash,
                max_ram: ctx.board.max_ram,
                eh_frame_policy: match eh_frame_policy {
                    crate::eh_frame_policy::EhFramePolicy::Strip => "strip",
                    crate::eh_frame_policy::EhFramePolicy::Preserve => "preserve",
                },
            },
            &ctx,
        )?;
        let (fast_elf, [fast_hex], fast_compile_db) =
            expected_fast_path_artifacts(build_dir, &params.project_dir, ["firmware.hex"]);
        let fast_path = {
            let _g = perf.phase("fp-watches-collect");
            FastPathContract::for_project_outputs(
                build_dir,
                &params.project_dir,
                [fast_elf.clone(), fast_hex.clone(), fast_compile_db.clone()],
            )
        };

        if !params.compiledb_only
            && !params.symbol_analysis
            && params.symbol_analysis_path.is_none()
        {
            let _fast_path_phase = perf.phase("fast-path-check");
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
                        platform_label: "AVR",
                        mcu: &ctx.board.mcu,
                        env_name: &params.env_name,
                        firmware_path: fast_hex,
                        elf_path: fast_elf,
                        compile_database_path: fast_compile_db,
                        elapsed,
                    },
                ));
            }
        }

        // 5. Scan sources
        let mut sources = {
            let _g = perf.phase("source-scan");
            let scanner = SourceScanner::new(&ctx.src_dir, &ctx.src_build_dir);
            scanner.scan_all_filtered(
                Some(&core_dir),
                Some(&variant_dir),
                ctx.source_filter.as_deref(),
            )?
        };

        tracing::info!(
            "sources: {} sketch, {} core, {} variant",
            sources.sketch_sources.len(),
            sources.core_sources.len(),
            sources.variant_sources.len(),
        );

        // 6. Build include dirs (initial set — lib_deps dirs are added below).
        let defines = ctx.board.get_defines();
        // Use the resolved core_dir/variant_dir directly — board.get_include_paths()
        // uses the raw board core name which may differ from the actual directory
        // (e.g. MiniCore's core dir is "MCUdude_corefiles", not "MiniCore").
        let mut include_dirs = avr_core_include_dirs(&core_dir, &variant_dir);
        include_dirs.push(ctx.src_dir.clone());
        pipeline::discover_project_includes(&params.project_dir, &mut include_dirs)?;
        // Toolchain sysroot includes (avr/io.h, etc.)
        include_dirs.extend(toolchain.get_include_dirs());

        let mcu_config = super::mcu_config::get_avr_config()?;

        // 6a. Download `lib_deps` from the registry / remote URLs before
        // creating the compiler, so the downloaded library include directories
        // are available during compilation (FastLED/fbuild#1276).
        let lib_deps = ctx.config.get_lib_deps(&params.env_name)?;
        let lib_ignore = ctx
            .config
            .get_lib_ignore(&params.env_name)
            .unwrap_or_default();
        let lib_deps_plan = if !lib_deps.is_empty() {
            // Build a temp compiler solely to get the c/cxx flags for library
            // compilation. The temp compiler is discarded — the *real* compiler
            // is created afterwards with the full include-dir set.
            let temp_compiler = AvrCompiler::new(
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
                &lib_deps,
                &lib_ignore,
                &params.project_dir,
                build_dir,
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

        // 6b. Bundled Arduino libraries this project reaches
        // (FastLED/fbuild#2358). Every Arduino AVR core ships `libraries/`
        // (`Wire`, `SPI`, `EEPROM`, `SoftwareSerial`, `HID`) next to `cores/`;
        // none of it was on the include path or compiled, so `#include
        // <Wire.h>` died at the include itself with `fatal error: Wire.h: No
        // such file or directory`. Resolve the same library-dependency
        // selection the Renesas/nRF52/Teensy/ESP orchestrators use, with the
        // include path built above so SDK headers resolve as they will at
        // compile time. Only reached libraries are added: an unreached one
        // (`HID`, ...) must never shadow a core header.
        crate::framework_libs::warn_if_lib_ldf_mode_unsupported(
            ctx.config
                .get_lib_ldf_mode(&params.env_name)
                .ok()
                .flatten()
                .as_deref(),
        );
        let bundled_libraries = {
            let _g = perf.phase("bundled-libs");
            let search_path: Vec<NormalizedPath> =
                include_dirs.iter().map(NormalizedPath::new).collect();
            crate::framework_libs::select_bundled_libraries(
                &framework.get_framework_libraries(),
                &params.project_dir,
                &ctx.src_dir,
                &defines,
                &lib_deps,
                &search_path,
                // PlatformIO semantics: `lib_ignore` outranks reachability, so
                // e.g. `lib_ignore = SoftwareSerial` keeps an ATmega8A build
                // from compiling MiniCore's SoftwareSerial.cpp at all
                // (FastLED/fbuild#2548).
                &lib_ignore,
            )?
        };
        if !bundled_libraries.is_empty() {
            let added = crate::framework_libs::apply_bundled_libraries(
                &bundled_libraries,
                &mut include_dirs,
                &mut sources.core_sources,
            );
            tracing::info!(
                "AVR bundled libraries: compiled {added} source file(s) from {} ({})",
                bundled_libraries.names.len(),
                bundled_libraries.names.join(", "),
            );
        }

        // 6c. Create compiler with the full include-dir set (core, variant,
        // toolchain sysroot, *and* downloaded library paths).
        let compiler = AvrCompiler::new(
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

        // 7. Create linker â€” pass gcc-ar so framework .o inputs can be
        // archived into libframework.a with the LTO bytecode plugin index
        // intact (preserves `-fuse-linker-plugin`). See FastLED/fbuild#304.
        let linker = AvrLinker::new(
            toolchain.get_gcc_path(),
            toolchain.get_ar_path(),
            toolchain.get_gcc_ar_path(),
            toolchain.get_objcopy_path(),
            toolchain.get_size_path(),
            &ctx.board.mcu,
            mcu_config,
            params.profile,
            ctx.board.max_flash,
            ctx.board.max_ram,
            params.verbose,
        );

        // 8. Build LibraryBuildEnv for project-as-library compilation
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

        // 9. Run shared sequential build pipeline — pass downloaded library
        // archives as extra link inputs (FastLED/fbuild#1276).
        let build_result = pipeline::run_sequential_build_with_libs(
            &compiler,
            &linker,
            ctx,
            params,
            &sources,
            &[],
            lib_deps_plan,
            Some(&lib_env),
            TargetArchitecture::Avr,
            "AVR",
            start,
        )
        .await?;

        // 10. Persist fingerprint so the next warm invocation can hit the
        // fast path. Skip this for compile-db-only / symbol-analysis runs
        // â€” they don't produce the full artifact set the fast path
        // requires.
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

/// Build the base core/variant include directory list for an AVR or megaAVR
/// build.
///
/// ArduinoCore-API-based megaAVR cores (`ArduinoCore-megaavr`, `megaTinyCore`,
/// `MegaCoreX`, `DxCore`) ship legacy compatibility wrappers (`Print.h`,
/// `Stream.h`, `HardwareSerial.h`, `Client.h`, `Server.h`, `Udp.h`,
/// `WString.h`) in `<core_dir>/api/deprecated` and pass
/// `-I{build.core.path}/api/deprecated` in their `platform.txt` recipes.
/// Including `api/deprecated` when present lets bundled framework libraries
/// such as `SD` and `SoftwareSerial` resolve `<Print.h>` and `<Stream.h>`
/// without putting `api/String.h` on the include path (which collides with
/// `<string.h>` on case-insensitive filesystems) or `api/deprecated-avr-comp`
/// (which would shadow real avr-libc `<avr/*.h>` headers).
/// See FastLED/fbuild#2497.
fn avr_core_include_dirs(core_dir: &Path, variant_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![core_dir.to_path_buf()];
    let deprecated_api = core_dir.join("api").join("deprecated");
    if deprecated_api.is_dir() {
        dirs.push(deprecated_api);
    }
    dirs.push(variant_dir.to_path_buf());
    dirs
}

/// Create an AVR orchestrator (convenience for get_orchestrator dispatch).
pub fn create() -> Box<dyn BuildOrchestrator> {
    Box::new(AvrOrchestrator)
}

/// The avr-gcc toolchain and the Arduino framework package for an env's board,
/// honoring board-specific `platform_packages` and versioned `platform`
/// aliases. Shared by the build and `fbuild install`, so both provision the
/// same packages (FastLED/fbuild#1433, #1494).
pub(crate) async fn avr_packages(
    project_dir: &Path,
    env_config: Option<&std::collections::HashMap<String, String>>,
    board: &fbuild_config::BoardConfig,
) -> Result<(
    fbuild_packages::toolchain::AvrToolchain,
    fbuild_packages::library::AvrFramework,
)> {
    let platform = board.platform();
    let (_, framework_name) = avr_core_package(&board.core, platform)?;
    let platform_name = if platform == Some(Platform::AtmelMegaAvr) {
        "atmelmegaavr"
    } else {
        "atmelavr"
    };
    let registry_overrides = if let Some(env) = env_config {
        let mega_toolchain_defaults = [(
            "toolchain-atmelavr",
            crate::package_override::PlatformDefaultVersion::BuilderBranch {
                marker: "if build_core in (\"megatinycore\", \"dxcore\"):",
                after: None,
            },
        )];
        let defaults = if platform == Some(Platform::AtmelMegaAvr)
            && matches!(board.core.as_str(), "megatinycore" | "dxcore")
        {
            &mega_toolchain_defaults[..]
        } else {
            &[][..]
        };
        crate::package_override::resolve_registry_overrides(
            project_dir,
            env,
            platform_name,
            &[framework_name, "toolchain-atmelavr"],
            defaults,
        )
        .await?
    } else {
        std::collections::HashMap::new()
    };
    avr_packages_from_resolved(project_dir, env_config, board, &registry_overrides)
}

fn avr_packages_from_resolved(
    project_dir: &Path,
    env_config: Option<&std::collections::HashMap<String, String>>,
    board: &fbuild_config::BoardConfig,
    registry_overrides: &std::collections::HashMap<String, fbuild_config::PackageOverride>,
) -> Result<(
    fbuild_packages::toolchain::AvrToolchain,
    fbuild_packages::library::AvrFramework,
)> {
    let (core_key, framework_name) = avr_core_package(&board.core, board.platform())?;
    let toolchain_override = registry_overrides
        .get("toolchain-atmelavr")
        .cloned()
        .or_else(|| {
            env_config.and_then(|env| {
                crate::package_override::resolve_override(env, "toolchain-atmelavr")
            })
        });
    let toolchain = match toolchain_override {
        Some(ovr) => fbuild_packages::toolchain::AvrToolchain::with_override(project_dir, ovr),
        None => fbuild_packages::toolchain::AvrToolchain::new(project_dir),
    };
    let framework_override = registry_overrides.get(framework_name).cloned().or_else(|| {
        env_config.and_then(|env| crate::package_override::resolve_override(env, framework_name))
    });
    let framework = match framework_override {
        Some(ovr) => fbuild_packages::library::AvrFramework::for_core_with_override(
            core_key,
            project_dir,
            ovr,
        )?,
        None => fbuild_packages::library::AvrFramework::for_core(core_key, project_dir)?,
    };
    use fbuild_packages::Package as _;
    let toolchain_info = toolchain.get_info();
    let framework_info = framework.get_info();
    tracing::info!(
        "AVR packages for core `{}`: toolchain {}@{} ({}), framework {}@{} ({})",
        board.core,
        toolchain_info.name,
        toolchain_info.version,
        toolchain_info.url,
        framework_info.name,
        framework_info.version,
        framework_info.url,
    );
    Ok((toolchain, framework))
}

/// Install an AVR framework package and resolve the board's core and variant
/// directories inside it.
///
/// Returns (framework_root, core_dir, variant_dir).
async fn ensure_avr_framework(
    framework: &fbuild_packages::library::AvrFramework,
    core_name: &str,
    variant_name: &str,
) -> fbuild_core::Result<(PathBuf, PathBuf, PathBuf)> {
    use fbuild_packages::Package;

    let framework_dir = framework.ensure_installed().await?;
    tracing::info!(
        "AVR framework for core '{}' at {}",
        core_name,
        framework_dir.display()
    );
    let core_dir = framework.get_core_dir(core_name);
    let variant_dir = framework.get_variant_dir(variant_name);
    Ok((framework_dir, core_dir, variant_dir))
}

/// Map a board core to its local framework key and PlatformIO package alias.
/// megaAVR `arduino` uses a distinct package from standard AVR `arduino`.
fn avr_core_package(
    core_name: &str,
    platform: Option<fbuild_core::Platform>,
) -> fbuild_core::Result<(&str, &'static str)> {
    // megaAVR boards (e.g. nano_every) share core name "arduino" with standard AVR
    // but need ArduinoCore-megaavr instead of ArduinoCore-avr.
    let lookup_key =
        if platform == Some(fbuild_core::Platform::AtmelMegaAvr) && core_name == "arduino" {
            "arduino_megaavr"
        } else {
            core_name
        };

    let package = match (platform, lookup_key) {
        (Some(Platform::AtmelMegaAvr), "arduino_megaavr") => "framework-arduino-megaavr",
        (Some(Platform::AtmelMegaAvr), "MegaCoreX") => "framework-arduino-megaavr-megacorex",
        (Some(Platform::AtmelMegaAvr), "megatinycore") => "framework-arduino-megaavr-megatinycore",
        (Some(Platform::AtmelMegaAvr), "dxcore") => "framework-arduino-megaavr-dxcore",
        (_, "arduino") => "framework-arduino-avr",
        (_, "tiny" | "tinymodern") => "framework-arduino-avr-attiny",
        (_, "dtiny" | "pro") => "framework-arduino-avr-digistump",
        (_, "MiniCore") => "framework-arduino-avr-minicore",
        (_, "MajorCore") => "framework-arduino-avr-majorcore",
        (_, "MegaCore") => "framework-arduino-avr-megacore",
        (_, "MicroCore") => "framework-arduino-avr-microcore",
        (_, "MightyCore") => "framework-arduino-avr-mightycore",
        (_, "bean") => "framework-arduino-avr-bean",
        (_, "dwenguino") => "framework-arduino-avr-dwenguino",
        (_, "nicai") => "framework-arduino-avr-nicai",
        (_, "panstamp") => "framework-arduino-avr-panstamp",
        (_, "prusa_rambo") => "framework-arduino-avr-prusa_rambo",
        _ => {
            return Err(fbuild_core::FbuildError::ConfigError(format!(
                "unsupported AVR framework core `{core_name}`"
            )));
        }
    };
    Ok((lookup_key, package))
}

/// Check if a project is configured for AVR by reading its platformio.ini.
pub fn is_avr_project(project_dir: &Path, env_name: &str) -> bool {
    crate::pipeline::is_platform_project(project_dir, env_name, fbuild_core::Platform::AtmelAvr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avr_orchestrator_platform() {
        let orch = AvrOrchestrator;
        assert_eq!(orch.platform(), Platform::AtmelAvr);
    }

    #[test]
    fn test_is_avr_project() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("platformio.ini"),
            "[env:uno]\nplatform = atmelavr\nboard = uno\nframework = arduino\n",
        )
        .unwrap();
        assert!(is_avr_project(tmp.path(), "uno"));
        assert!(!is_avr_project(tmp.path(), "esp32"));
    }

    #[test]
    fn test_is_not_avr_project() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("platformio.ini"),
            "[env:esp32]\nplatform = espressif32\nboard = esp32dev\nframework = arduino\n",
        )
        .unwrap();
        assert!(!is_avr_project(tmp.path(), "esp32"));
    }

    #[test]
    fn minicore_registry_pin_must_not_fall_back_to_embedded_default() {
        use fbuild_packages::Package as _;

        let project = tempfile::TempDir::new().unwrap();
        let board =
            fbuild_config::BoardConfig::from_board_id("ATmega8", &std::collections::HashMap::new())
                .unwrap();
        assert_eq!(board.core, "MiniCore");
        let env = std::collections::HashMap::from([
            ("platform".to_string(), "atmelavr".to_string()),
            (
                "platform_packages".to_string(),
                "framework-arduino-avr-minicore@3.1.2".to_string(),
            ),
        ]);
        let registry_overrides = std::collections::HashMap::from([(
            "framework-arduino-avr-minicore".to_string(),
            fbuild_config::PackageOverride {
                url: "https://dl.registry.platformio.org/download/platformio/tool/framework-arduino-avr-minicore/3.1.2/framework-arduino-avr-minicore-3.1.2.tar.gz".to_string(),
                version: "3.1.2".to_string(),
                checksum: Some("3cc43553f35d2d00a277d488eefba628816104ae61a9ca9cecd60470f555c9f6".to_string()),
            },
        )]);
        let (_, framework) =
            avr_packages_from_resolved(project.path(), Some(&env), &board, &registry_overrides)
                .unwrap();
        assert_eq!(framework.get_info().version, "3.1.2");
        assert_eq!(
            framework.get_info().checksum.as_deref(),
            Some("3cc43553f35d2d00a277d488eefba628816104ae61a9ca9cecd60470f555c9f6")
        );
    }

    #[test]
    fn avr_board_cores_select_their_platformio_package_names() {
        for (board_id, expected_name) in [
            ("uno", "framework-arduino-avr"),
            ("1284p16m", "framework-arduino-avr"),
            ("644pa16m", "framework-arduino-avr"),
            ("attiny44", "framework-arduino-avr-attiny"),
            ("ATmega8", "framework-arduino-avr-minicore"),
            ("nano_every", "framework-arduino-megaavr"),
            ("curiosity_nano_4809", "framework-arduino-megaavr-megacorex"),
            ("ATtiny1616", "framework-arduino-megaavr-megatinycore"),
        ] {
            let board = fbuild_config::BoardConfig::from_board_id(
                board_id,
                &std::collections::HashMap::new(),
            )
            .unwrap();
            assert_eq!(
                avr_core_package(&board.core, board.platform()).unwrap().1,
                expected_name,
                "{board_id}"
            );
        }
    }

    #[test]
    fn avr_adapter_uses_resolved_framework_and_toolchain_payloads() {
        use fbuild_packages::Package as _;

        let project = tempfile::TempDir::new().unwrap();
        let board = fbuild_config::BoardConfig::from_board_id(
            "nano_every",
            &std::collections::HashMap::new(),
        )
        .unwrap();
        let overrides = std::collections::HashMap::from([
            (
                "framework-arduino-megaavr".to_string(),
                fbuild_config::PackageOverride {
                    url: "https://example.test/megaavr-1.8.8.tar.gz".to_string(),
                    version: "1.8.8".to_string(),
                    checksum: Some(
                        "7f13029f3a4621c89c4676bd6192f39ef5de3b9dd77316e9931d9b07e56411d7"
                            .to_string(),
                    ),
                },
            ),
            (
                "toolchain-atmelavr".to_string(),
                fbuild_config::PackageOverride {
                    url: "https://example.test/avr-gcc-1.70300.191015.tar.gz".to_string(),
                    version: "1.70300.191015".to_string(),
                    checksum: Some(
                        "664f0b7b08a15e8d6362b87e2fdb5a4dcfd5959ebc5b19d938e7dff6f12f0524"
                            .to_string(),
                    ),
                },
            ),
        ]);
        let (toolchain, framework) =
            avr_packages_from_resolved(project.path(), None, &board, &overrides).unwrap();
        assert_eq!(toolchain.get_info().version, "1.70300.191015");
        assert_eq!(framework.get_info().version, "1.8.8");
        assert_ne!(
            toolchain.get_info().install_path,
            framework.get_info().install_path
        );
    }

    #[test]
    fn avr_archive_url_override_keeps_precedence_without_registry_lookup() {
        use fbuild_packages::Package as _;

        let project = tempfile::TempDir::new().unwrap();
        let board =
            fbuild_config::BoardConfig::from_board_id("ATmega8", &std::collections::HashMap::new())
                .unwrap();
        let env = std::collections::HashMap::from([(
            "platform_packages".to_string(),
            "framework-arduino-avr-minicore@https://example.test/minicore-custom.tar.gz"
                .to_string(),
        )]);
        let (_, framework) = avr_packages_from_resolved(
            project.path(),
            Some(&env),
            &board,
            &std::collections::HashMap::new(),
        )
        .unwrap();
        let info = framework.get_info();
        assert_eq!(info.url, "https://example.test/minicore-custom.tar.gz");
        assert_ne!(info.version, "2.2.2");
    }

    /// Verify that megaAVR boards remap "arduino" core to "arduino_megaavr" framework.
    #[test]
    fn test_megaavr_core_remaps_to_megaavr_framework() {
        let core = "arduino";
        let platform = Some(Platform::AtmelMegaAvr);
        let lookup_key = if platform == Some(Platform::AtmelMegaAvr) && core == "arduino" {
            "arduino_megaavr"
        } else {
            core
        };
        assert_eq!(lookup_key, "arduino_megaavr");

        // Standard AVR should NOT remap
        let platform_avr = Some(Platform::AtmelAvr);
        let lookup_avr = if platform_avr == Some(Platform::AtmelMegaAvr) && core == "arduino" {
            "arduino_megaavr"
        } else {
            core
        };
        assert_eq!(lookup_avr, "arduino");
    }

    #[test]
    fn avr_core_include_dirs_includes_api_deprecated_when_present() {
        // FastLED/fbuild#2497: megaAVR cores (megaTinyCore, ArduinoCore-megaavr)
        // ship Print.h / Stream.h compatibility shims under cores/<core>/api/deprecated.
        let tmp = tempfile::TempDir::new().unwrap();
        let core_dir = tmp.path().join("cores").join("megatinycore");
        let api_dir = core_dir.join("api");
        let deprecated_dir = api_dir.join("deprecated");
        let avr_comp_dir = api_dir.join("deprecated-avr-comp");
        let variant_dir = tmp.path().join("variants").join("txy6");
        std::fs::create_dir_all(&deprecated_dir).unwrap();
        std::fs::create_dir_all(&avr_comp_dir).unwrap();
        std::fs::create_dir_all(&variant_dir).unwrap();

        let dirs = avr_core_include_dirs(&core_dir, &variant_dir);
        assert_eq!(dirs, vec![core_dir, deprecated_dir, variant_dir]);
        assert!(
            !dirs.contains(&api_dir),
            "api/ must not be added directly (String.h collides with <string.h> on case-insensitive hosts)"
        );
        assert!(
            !dirs.contains(&avr_comp_dir),
            "api/deprecated-avr-comp must not be added on AVR (shadows avr-libc <avr/*.h>)"
        );
    }

    #[test]
    fn avr_core_include_dirs_omits_api_deprecated_for_classic_avr() {
        let tmp = tempfile::TempDir::new().unwrap();
        let core_dir = tmp.path().join("cores").join("arduino");
        let variant_dir = tmp.path().join("variants").join("standard");
        std::fs::create_dir_all(&core_dir).unwrap();
        std::fs::create_dir_all(&variant_dir).unwrap();

        let dirs = avr_core_include_dirs(&core_dir, &variant_dir);
        assert_eq!(dirs, vec![core_dir, variant_dir]);
    }
}
