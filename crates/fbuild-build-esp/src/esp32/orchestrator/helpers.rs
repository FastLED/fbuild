//! Helper functions for the ESP32 orchestrator: failure markers, fingerprinting,
//! and small utilities used across orchestration phases.
//!
//! Flag merging primitives (`apply_user_flags`, `apply_overlay_flags`) used to
//! live here and were shared across ESP32 orchestration phases. They were
//! lifted to `crate::flag_overlay` so the NXP LPC8xx orchestrator (and any
//! future platform that compiles its libraries against the `[env:*] build_flags`
//! overlay) can reach them without depending on `esp32::orchestrator::helpers`.
//! See FastLED/fbuild#587.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use sha2::{Digest, Sha256};

use super::super::espidf_artifacts::IdfArtifacts;

use super::super::espidf_delegate::{EspBuildSystem, IdfCacheMode};

/// How fbuild integrates ESP-IDF for an environment.
///
/// fbuild has no CMake/`idf.py` component build: every ESP32 environment is
/// compiled with the Arduino core. Recording the mode beside the requested and
/// resolved frameworks keeps a build log from claiming IDF component coverage
/// it never produced (FastLED/fbuild#1664).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Esp32Integration {
    /// `framework = arduino`: the Arduino core only.
    ArduinoCore,
    /// `framework = arduino, espidf`: the Arduino core links the precompiled
    /// ESP-IDF SDK. Not an ESP-IDF component build.
    ArduinoOnIdf,
    /// A delegated CMake/`idf.py` build (FastLED/fbuild#1971). The variant
    /// carries [`IdfCmakeProof`], so no code can name this mode — and
    /// `RequestedFrameworks::integration`, which has no build result to
    /// inspect, cannot produce it at all — without the artifacts behind it
    /// (FastLED/fbuild#1972).
    IdfCmake(IdfCmakeProof),
}

impl Esp32Integration {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::ArduinoCore => "arduino-core",
            Self::ArduinoOnIdf => "arduino-on-idf",
            Self::IdfCmake(_) => IdfCmakeProof::INTEGRATION_LABEL,
        }
    }
}

/// Proof that a delegated `idf.py` build actually produced an application.
///
/// `integration=idf-cmake` is a claim about what a build did, and the whole
/// point of recording it is that a claim must never outrun the artifacts
/// behind it (FastLED/fbuild#1972, #1730). The fields are private and
/// [`IdfCmakeProof::verified`] is the only constructor, so a value of this
/// type exists only after the app image and ELF were measured non-empty, the
/// compile database was seen to hold at least one entry, and the generated
/// `sdkconfig` was hashed. A build that cannot produce that proof is an error,
/// never a silent downgrade to a weaker label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdfCmakeProof {
    idf_release: String,
    app_bin_bytes: u64,
    elf_bytes: u64,
    compile_db_entries: usize,
    sdkconfig_sha256: String,
}

impl IdfCmakeProof {
    /// The only spelling of the integration mode; [`Esp32Integration::label`]
    /// reads it from here so the literal has a single owner.
    pub(crate) const INTEGRATION_LABEL: &'static str = "idf-cmake";

    /// Measure `artifacts` and accept the claim only if every proof element is
    /// present: non-empty app image and ELF, a non-empty compile database and
    /// a readable `sdkconfig` digest.
    pub(crate) fn verified(artifacts: &IdfArtifacts, idf_release: &str) -> Result<Self> {
        let app_bin_bytes = nonempty_bytes(&artifacts.app_bin, "app image")?;
        let elf_bytes = nonempty_bytes(&artifacts.elf, "app ELF")?;
        let compile_db_entries = compile_db_entry_count(&artifacts.compile_commands)?;
        if compile_db_entries == 0 {
            return Err(FbuildError::Other(format!(
                "the delegated ESP-IDF build produced an empty compile database ({}): a                  CMake/component build compiles at least one translation unit, so                  {}={} cannot be claimed for it",
                artifacts.compile_commands,
                "integration",
                Self::INTEGRATION_LABEL
            )));
        }
        let sdkconfig_sha256 = sha256_file(&artifacts.sdkconfig, "generated sdkconfig")?;
        Ok(Self {
            idf_release: idf_release.to_string(),
            app_bin_bytes,
            elf_bytes,
            compile_db_entries,
            sdkconfig_sha256,
        })
    }

    pub(crate) fn idf_release(&self) -> &str {
        &self.idf_release
    }

    pub(crate) fn app_bin_bytes(&self) -> u64 {
        self.app_bin_bytes
    }

    pub(crate) fn elf_bytes(&self) -> u64 {
        self.elf_bytes
    }

    pub(crate) fn compile_db_entries(&self) -> usize {
        self.compile_db_entries
    }

    pub(crate) fn sdkconfig_sha256(&self) -> &str {
        &self.sdkconfig_sha256
    }
}

/// The stack summary for a delegated build — the only summary line allowed to
/// name `integration=idf-cmake`, and it cannot be written without the proof.
/// The pinned IDF release is part of the line so a log says *what* it built
/// with, not merely that it was "espidf".
pub(in crate::esp32) fn esp32_idf_cmake_stack_summary(
    proof: &IdfCmakeProof,
    chip: &str,
    cache: IdfCacheMode,
) -> String {
    let integration = Esp32Integration::IdfCmake(proof.clone());
    format!(
        "ESP32 packages: build_system=espidf, chip={chip}, integration={}, cache={}, idf={}; proof: app_bin_bytes={}, elf_bytes={}, compile_db_entries={}, sdkconfig_sha256={}",
        integration.label(),
        cache.label(),
        proof.idf_release(),
        proof.app_bin_bytes(),
        proof.elf_bytes(),
        proof.compile_db_entries(),
        proof.sdkconfig_sha256(),
    )
}

/// A required artifact's byte count; zero bytes is a failed build, not proof.
fn nonempty_bytes(path: &NormalizedPath, label: &str) -> Result<u64> {
    let bytes = std::fs::metadata(path.as_path())
        .map_err(|error| {
            FbuildError::Other(format!(
                "the delegated ESP-IDF build's {label} {path} is unreadable ({error});                  {}={} needs it as proof",
                "integration",
                IdfCmakeProof::INTEGRATION_LABEL
            ))
        })?
        .len();
    if bytes == 0 {
        return Err(FbuildError::Other(format!(
            "the delegated ESP-IDF build's {label} {path} is empty; {}={} cannot be claimed              for a build with no {label}",
            "integration",
            IdfCmakeProof::INTEGRATION_LABEL
        )));
    }
    Ok(bytes)
}

/// How many translation units the delegated build's compile database names.
fn compile_db_entry_count(path: &NormalizedPath) -> Result<usize> {
    let raw = std::fs::read(path.as_path()).map_err(|error| {
        FbuildError::Other(format!(
            "the delegated ESP-IDF build's compile database {path} is unreadable ({error})"
        ))
    })?;
    let entries: serde_json::Value = serde_json::from_slice(&raw).map_err(|error| {
        FbuildError::Other(format!(
            "the delegated ESP-IDF build's compile database {path} is not valid JSON ({error})"
        ))
    })?;
    entries.as_array().map(Vec::len).ok_or_else(|| {
        FbuildError::Other(format!(
            "the delegated ESP-IDF build's compile database {path} is not a JSON array of              compile commands"
        ))
    })
}

/// SHA-256 of a file, streamed so a large `sdkconfig` is not held in memory.
fn sha256_file(path: &NormalizedPath, label: &str) -> Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path.as_path()).map_err(|error| {
        FbuildError::Other(format!(
            "the delegated ESP-IDF build's {label} {path} is unreadable ({error})"
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            FbuildError::Other(format!(
                "reading the delegated ESP-IDF build's {label} {path} failed: {error}"
            ))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The frameworks an environment's `framework =` value requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct RequestedFrameworks {
    pub arduino: bool,
    pub espidf: bool,
}

impl RequestedFrameworks {
    /// `None` when the request is a bare `espidf` build fbuild cannot perform,
    /// otherwise the integration mode the build will actually use.
    pub(super) fn integration(self) -> Option<Esp32Integration> {
        match (self.arduino, self.espidf) {
            (true, true) => Some(Esp32Integration::ArduinoOnIdf),
            (false, true) => None,
            _ => Some(Esp32Integration::ArduinoCore),
        }
    }
}

/// Parse a PlatformIO `framework =` value into the requested frameworks.
pub(super) fn requested_frameworks(framework: &str) -> RequestedFrameworks {
    let mut requested = RequestedFrameworks::default();
    for part in framework.split(',').map(str::trim) {
        requested.arduino |= part.eq_ignore_ascii_case("arduino");
        requested.espidf |= part.eq_ignore_ascii_case("espidf");
    }
    requested
}

/// Say when the sketch carries an `@sdkconfig` block, which only the delegated
/// ESP-IDF build reads (FastLED/fbuild#1880).
pub(super) fn warn_ignored_sdkconfig_block(
    ctx: &mut crate::pipeline::BuildContext,
    env_name: &str,
) {
    let framework = ctx
        .config
        .get_env_config(env_name)
        .ok()
        .and_then(|env| env.get("framework"))
        .map_or("arduino", String::as_str);
    if let Some(warning) =
        super::super::espidf_sdkconfig::ignored_block_warning(&ctx.src_dir, framework)
    {
        tracing::warn!("{warning}");
        ctx.build_log.push(format!("warning: {warning}"));
    }
}

/// Record the requested framework, the requested package pins and the actual
/// integration mode beside the installed stack so a successful build cannot
/// conceal a cross-version framework, an SDK mismatch or an integration mode
/// other than the one requested (FastLED/fbuild#1664).
pub(super) fn esp32_package_stack_summary(
    env_config: Option<&HashMap<String, String>>,
    platform: &fbuild_packages::PackageInfo,
    framework: &fbuild_packages::PackageInfo,
    toolchain: &fbuild_packages::PackageInfo,
    installed_framework: &fbuild_packages::library::Esp32Framework,
    mcu: &str,
) -> String {
    let requested_platform = env_config
        .and_then(|env| env.get("platform"))
        .map_or("<default>", String::as_str);
    let requested_framework = env_config
        .and_then(|env| env.get("framework"))
        .map_or("<board default>", String::as_str);
    let framework_pin = env_config
        .and_then(|env| env.get("platform_packages"))
        .and_then(|raw| {
            raw.lines().find(|line| {
                line.trim()
                    .split_once('@')
                    .is_some_and(|(name, _)| name.trim().ends_with("framework-arduinoespressif32"))
            })
        })
        .map_or("<platform manifest>", str::trim);
    let integration = requested_frameworks(requested_framework)
        .integration()
        .map_or("unsupported-espidf", |integration| integration.label());
    let sdk_version = installed_framework
        .bundled_esp_idf_version(mcu)
        .unwrap_or_else(|| "unknown (bundled with framework)".to_string());
    format!(
        "ESP32 packages: requested platform={requested_platform}, framework={requested_framework}, framework_pin={framework_pin}, integration={integration}; resolved platform={}@{}, framework={}@{}, toolchain={}@{}, ESP-IDF SDK={sdk_version}",
        platform.name,
        platform.version,
        framework.name,
        framework.version,
        toolchain.name,
        toolchain.version,
    )
}

/// Resolve the image settings once so the fingerprint and linker use identical values.
pub(super) fn flash_settings(
    board: &fbuild_config::BoardConfig,
    mcu_config: &crate::esp32::mcu_config::Esp32McuConfig,
) -> (String, String, String) {
    let f_for_image = board.f_image.as_deref().or(board.f_flash.as_deref());
    let flash_freq = crate::esp32::esp32_linker::f_flash_to_esptool_freq(
        f_for_image,
        mcu_config.default_flash_freq(),
    );
    let flash_mode = board
        .flash_mode
        .clone()
        .unwrap_or_else(|| mcu_config.default_flash_mode().to_string());
    let flash_size = crate::esp32::mcu_config::bytes_to_flash_size(
        board.max_flash,
        mcu_config.default_flash_size(),
    )
    .to_string();
    (flash_freq, flash_mode, flash_size)
}

/// fbuild builds ESP32 projects through the Arduino core and its precompiled
/// ESP-IDF libraries by default; a bare `framework = espidf` project has an
/// `app_main()` and no `setup()`/`loop()`, so building it as Arduino reports a
/// success that is not the requested build. Reject it before anything runs
/// (FastLED/fbuild#1664) — unless the environment opted into the delegated
/// CMake build, which is exactly the path that can build it
/// (FastLED/fbuild#1971).
/// `arduino, espidf` still builds, since Arduino-on-IDF links the same SDK,
/// but it is not an IDF component build and the warning says so.
pub(super) fn reject_unsupported_esp_framework(
    config: &fbuild_config::PlatformIOConfig,
    env_name: &str,
    build_system: EspBuildSystem,
) -> Result<()> {
    if build_system == EspBuildSystem::EspIdf {
        return Ok(());
    }
    let env = config.get_env_config(env_name)?;
    let Some(framework) = env.get("framework") else {
        return Ok(());
    };
    let RequestedFrameworks { arduino, espidf } = requested_frameworks(framework);
    if espidf && !arduino {
        return Err(fbuild_core::FbuildError::ConfigError(format!(
            "framework = {framework} is unsupported for environment '{env_name}': fbuild builds \
             ESP32 projects through the Arduino core only and has no ESP-IDF (CMake/idf.py) \
             build. Use `framework = arduino`, set `board_build.build_system = espidf` to build \
             the project's own CMakeLists.txt with the pinned ESP-IDF release, or build this \
             environment with PlatformIO (see FastLED/fbuild#1664, #1971)"
        )));
    }
    if espidf {
        tracing::warn!(
            env = env_name,
            "framework = {framework}: building with the Arduino core and its precompiled ESP-IDF \
             libraries; this is not an ESP-IDF component (CMake/idf.py) build (FastLED/fbuild#1664)"
        );
    }
    Ok(())
}

/// Decide and validate how this environment is built (FastLED/fbuild#1971).
///
/// Read before anything Arduino-specific is rejected: the opt-in is what makes
/// a bare `framework = espidf` project buildable, and an opted-in environment
/// hands its own sdkconfig to IDF, so neither Arduino guard applies to it.
pub(super) fn prepare_build_system(
    config: &fbuild_config::PlatformIOConfig,
    env_name: &str,
) -> Result<EspBuildSystem> {
    let system = super::super::espidf_delegate::build_system(config, env_name)?;
    reject_unsupported_esp_framework(config, env_name, system)?;
    if system == EspBuildSystem::Native {
        reject_unsupported_sdkconfig_overlay(config, env_name)?;
    }
    Ok(system)
}

/// Arduino's packaged ESP-IDF libraries cannot reflect sdkconfig changes without
/// a hybrid IDF rebuild. Reject overlays before context setup has side effects.
pub(super) fn reject_unsupported_sdkconfig_overlay(
    config: &fbuild_config::PlatformIOConfig,
    env_name: &str,
) -> Result<()> {
    let env = config.get_env_config(env_name)?;
    if !env
        .get("framework")
        .is_some_and(|framework| framework.split(',').any(|part| part.trim() == "arduino"))
    {
        return Ok(());
    }
    for key in ["board_build.sdkconfig_defaults", "custom_sdkconfig"] {
        if env.get(key).is_some_and(|value| !value.trim().is_empty()) {
            return Err(fbuild_core::FbuildError::ConfigError(format!(
                "{key} is unsupported for ESP32 Arduino environment '{env_name}': fbuild cannot apply an sdkconfig overlay to precompiled ESP-IDF libraries (see FastLED/fbuild#1460)"
            )));
        }
    }
    Ok(())
}

/// Apply the effective `-D` / `-U` compiler flags used by library selection.
/// SDK flags are inherited before `build_unflags`; user flags apply afterward
/// unless an exact user token is also unflagged by the compiler.
pub(super) fn apply_effective_define_flags(
    defines: &mut HashMap<String, String>,
    sdk_flags: &[String],
    user_flags: &[String],
    build_unflags: &[String],
) {
    apply_define_flags(defines, sdk_flags, build_unflags);
    for flag in build_unflags {
        if let Some(name) = define_name(flag) {
            defines.remove(name);
        }
    }
    apply_define_flags(defines, user_flags, build_unflags);
}

fn apply_define_flags(
    defines: &mut HashMap<String, String>,
    flags: &[String],
    build_unflags: &[String],
) {
    for flag in flags {
        if build_unflags.contains(flag) {
            continue;
        }
        if let Some((name, value)) = define_value(flag) {
            defines.insert(name.to_string(), value.to_string());
        } else if let Some(name) = flag.strip_prefix("-U") {
            defines.remove(name.trim());
        }
    }
}

fn define_name(flag: &str) -> Option<&str> {
    let raw = flag.strip_prefix("-D")?;
    let name = raw.split_once('=').map_or(raw, |(name, _)| name).trim();
    (!name.is_empty()).then_some(name)
}

fn define_value(flag: &str) -> Option<(&str, &str)> {
    let raw = flag.strip_prefix("-D")?.trim();
    let (name, value) = raw.split_once('=').unwrap_or((raw, "1"));
    let name = name.trim();
    (!name.is_empty()).then_some((name, value))
}

pub(super) fn framework_failure_marker(build_dir: &Path, lib_name: &str) -> PathBuf {
    build_dir.join(format!(".{lib_name}.failed"))
}

pub(super) fn framework_signature(
    include_dirs: &[PathBuf],
    c_flags: &[String],
    cpp_flags: &[String],
) -> String {
    let mut parts = Vec::with_capacity(include_dirs.len() + c_flags.len() + cpp_flags.len() + 2);
    parts.push("i".to_string());
    parts.extend(
        include_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned()),
    );
    parts.push("c".to_string());
    parts.extend(c_flags.iter().cloned());
    parts.push("cxx".to_string());
    parts.extend(cpp_flags.iter().cloned());
    parts.join("\x1f")
}

pub(super) fn latest_mtime(paths: &[PathBuf]) -> Result<Option<std::time::SystemTime>> {
    let mut latest = None;
    for path in paths {
        let modified = std::fs::metadata(path)?.modified()?;
        latest = Some(match latest {
            Some(current) if current > modified => current,
            _ => modified,
        });
    }
    Ok(latest)
}

pub(super) fn should_skip_failed_framework_lib(
    marker_path: &Path,
    signature: &str,
    sources: &[PathBuf],
) -> Result<bool> {
    if !marker_path.exists() {
        return Ok(false);
    }

    let marker_text = std::fs::read_to_string(marker_path)?;
    let recorded_signature = marker_text.lines().next().unwrap_or_default();
    if recorded_signature != signature {
        return Ok(false);
    }

    let Some(latest_source_time) = latest_mtime(sources)? else {
        return Ok(false);
    };
    let marker_time = std::fs::metadata(marker_path)?.modified()?;
    Ok(marker_time >= latest_source_time)
}

pub(super) fn record_failed_framework_lib(marker_path: &Path, signature: &str, error: &str) {
    let _ = std::fs::write(marker_path, format!("{signature}\n{error}\n"));
}

pub(super) fn profile_label(profile: fbuild_core::BuildProfile) -> &'static str {
    match profile {
        fbuild_core::BuildProfile::Release => "release",
        fbuild_core::BuildProfile::Quick => "quick",
    }
}

pub(super) fn compile_db_is_current(build_dir: &Path, project_dir: &Path) -> bool {
    let build_copy = build_dir.join("compile_commands.json");
    if !build_copy.exists() {
        return false;
    }
    crate::compile_database::CompileDatabase::expected_output_path(build_dir, project_dir).exists()
}

/// `FBUILD_INCLUDE_FARM=0` keeps the plain SDK `-I` list: an escape hatch if
/// the farm ever resolves a header differently, and the baseline the
/// real-SDK parity test compares against (FastLED/fbuild#1588).
pub(super) fn farm_enabled() -> bool {
    std::env::var("FBUILD_INCLUDE_FARM").map_or(true, |v| v.trim() != "0")
}

/// The SDK `-I` block collapsed into a header farm for compiler argv
/// (FastLED/fbuild#1537). Library selection keeps the original list.
pub(super) struct SdkIncludeFarm {
    range: std::ops::Range<usize>,
    block: Vec<PathBuf>,
    farm: crate::include_farm::IncludeFarm,
}

impl SdkIncludeFarm {
    /// Farm `dirs[range]`, the SDK block; `None` (plain `-I`) on any failure.
    pub(super) async fn build(dirs: &[PathBuf], range: std::ops::Range<usize>) -> Option<Self> {
        if fbuild_core::platform::host::is_windows() || range.is_empty() || !farm_enabled() {
            return None;
        }
        let before: Vec<_> = dirs[..range.start]
            .iter()
            .map(fbuild_core::path::NormalizedPath::new)
            .collect();
        let block: Vec<_> = dirs[range.clone()]
            .iter()
            .map(fbuild_core::path::NormalizedPath::new)
            .collect();
        let farms_root = fbuild_paths::get_cache_root().join("include-farms");
        let planned = tokio::task::spawn_blocking(move || {
            crate::include_farm::ensure_farm(&farms_root, &before, &block)
        })
        .await;
        match planned {
            Ok(Ok(farm)) => {
                tracing::info!(
                    "SDK include farm: {} -I dirs -> {} at {}",
                    range.len(),
                    farm.kept.len() + 1,
                    farm.dir.display()
                );
                Some(Self {
                    block: dirs[range.clone()].to_vec(),
                    range,
                    farm,
                })
            }
            Ok(Err(error)) => {
                tracing::warn!("SDK include farm unavailable, keeping plain -I: {error}");
                None
            }
            Err(error) => {
                tracing::warn!("SDK include farm task failed, keeping plain -I: {error}");
                None
            }
        }
    }

    /// `-fmacro-prefix-map` for headers reached through the farm.
    pub(super) fn macro_prefix_map(&self) -> String {
        self.farm
            .macro_prefix_map("framework-arduinoespressif32/sdk")
    }
}

/// The `-I` list a compiler should receive: `dirs` with the SDK block swapped
/// for the farm. Lists are only appended to after the block, so it sits at the
/// recorded range; if it does not, the list is returned unchanged.
pub(super) fn compile_include_dirs(
    farm: Option<&SdkIncludeFarm>,
    dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let Some(farm) = farm else {
        return dirs.to_vec();
    };
    if dirs.get(farm.range.clone()) != Some(farm.block.as_slice()) {
        tracing::warn!("SDK include block moved; compiling with plain -I");
        return dirs.to_vec();
    }
    let mut out = dirs[..farm.range.start].to_vec();
    out.extend(
        farm.farm
            .replacement()
            .into_iter()
            .map(fbuild_core::path::NormalizedPath::into_path_buf),
    );
    out.extend_from_slice(&dirs[farm.range.end..]);
    out
}

/// `-fmacro-prefix-map` that shortens the framework's install root in `__FILE__`.
///
/// The core's log macros embed `__FILE__` in flash, so fbuild's long cache path
/// cost bytes PlatformIO's shorter package path did not (FastLED/fbuild#1432).
/// Only macros are remapped: debug info keeps absolute paths for addr2line.
/// `core_dir` is the framework's `cores/<core>` directory.
pub(super) fn framework_macro_prefix_map(core_dir: &Path) -> Option<String> {
    let root = core_dir.parent()?.parent()?;
    Some(format!(
        "-fmacro-prefix-map={}=framework-arduinoespressif32",
        root.display()
    ))
}

/// Download (or resolve) `lib_deps` and plan their compilation, without
/// compiling: library selection needs only their sources, and the compile
/// joins the build's shared job pool later (FastLED/fbuild#1559).
///
/// `include_dirs` is every bundled include root, since external libraries are
/// planned before their framework dependencies are selected. User build_flags
/// apply to library compilation, matching PlatformIO (e.g. `-std=gnu++2a`
/// replaces the MCU config's `-std=gnu++2b`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_lib_deps(
    params: &crate::BuildParams,
    lib_deps: &[String],
    lib_ignore: &[String],
    toolchain: &fbuild_packages::toolchain::Esp32Toolchain,
    mcu_config: &super::super::mcu_config::Esp32McuConfig,
    board: &fbuild_config::BoardConfig,
    build_unflags: &[String],
    eh_frame_policy: crate::eh_frame_policy::EhFramePolicy,
    include_dirs: &[PathBuf],
    user_overlay: &crate::flag_overlay::LanguageExtraFlags,
    build_dir: &Path,
    compiler_cache: Option<&Path>,
) -> Result<fbuild_packages::library::library_manager::ResolvedLibraries> {
    use fbuild_packages::Toolchain;

    let mut defines = board.get_defines();
    defines.extend(mcu_config.defines_map());
    let temp_compiler = super::super::esp32_compiler::Esp32Compiler::with_temp_dir(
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
        super::library_flags::library_compile_flags(&temp_compiler, user_overlay, build_unflags);

    // Use gcc-ar for LTO archives so the linker-plugin index is written.
    let ar_path = toolchain.get_ar_path();
    let gcc_ar_path = toolchain.get_gcc_ar_path();
    let archiver = crate::pipeline::pick_archiver(&ar_path, &gcc_ar_path, &c_flags, &cpp_flags);
    fbuild_packages::library::library_manager::resolve_libraries(
        lib_deps,
        lib_ignore,
        &toolchain.get_gcc_path(),
        &toolchain.get_gxx_path(),
        archiver,
        &c_flags,
        &cpp_flags,
        include_dirs,
        &params.project_dir,
        &build_dir.join("libs"),
        params.verbose,
        compiler_cache,
    )
    .await
}

/// Log the outcome of storing the framework core cache (one line per outcome,
/// shared with the orchestrator body so it keeps a single phase step).
pub(super) fn log_core_cache_store(
    core_cache: &crate::framework_core_cache::FrameworkCoreCache,
    outcome: &std::io::Result<crate::framework_core_cache::ArtifactCopyStats>,
) {
    match outcome {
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

/// Remove the framework core cache entry on `--clean-all` (extracted from
/// `build.rs` to keep the top-level orchestrator under the 1000-LOC gate).
pub(super) fn remove_core_cache_if_clean_all(
    clean_all: bool,
    perf: &mut crate::perf_log::PerfTimer,
    core_cache: &crate::framework_core_cache::FrameworkCoreCache,
) {
    if !clean_all {
        return;
    }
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

/// Complete a `--clean-only` invocation by removing `params.build_dir` and
/// returning the standard [`crate::BuildResult`].
pub(super) fn finish_clean_only(
    params: &crate::BuildParams,
    start: std::time::Instant,
    build_log: fbuild_core::BuildLog,
) -> Result<crate::BuildResult> {
    if params.build_dir.exists() {
        std::fs::remove_dir_all(&params.build_dir)?;
    }
    Ok(crate::BuildResult {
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
        build_log,
    })
}

/// Hydrate the framework core cache and record both build-log and tracing
/// summaries in one step.
pub(super) fn hydrate_core_cache(
    perf: &mut crate::perf_log::PerfTimer,
    core_cache: &crate::framework_core_cache::FrameworkCoreCache,
    core_build_dir: &Path,
    core_compiler: &dyn crate::compiler::Compiler,
    all_core_sources: &[PathBuf],
    core_user_overlay: &crate::flag_overlay::LanguageExtraFlags,
    build_log_mutex: &std::sync::Mutex<fbuild_core::BuildLog>,
) {
    let _g = perf.phase("core-cache-hydrate");
    let outcome = core_cache.hydrate(
        core_build_dir,
        core_compiler,
        all_core_sources,
        core_user_overlay,
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macro_prefix_map_names_the_framework_root() {
        let core_dir = Path::new("/cache/framework-arduinoespressif32/abc/3.3.5/esp32-3.3.5")
            .join("cores")
            .join("esp32");
        let flag = framework_macro_prefix_map(&core_dir).unwrap();
        let root = core_dir.parent().unwrap().parent().unwrap();
        assert_eq!(
            flag,
            format!(
                "-fmacro-prefix-map={}=framework-arduinoespressif32",
                root.display()
            )
        );
    }

    #[test]
    fn macro_prefix_map_needs_a_cores_parent() {
        assert_eq!(framework_macro_prefix_map(Path::new("esp32")), None);
    }
}
