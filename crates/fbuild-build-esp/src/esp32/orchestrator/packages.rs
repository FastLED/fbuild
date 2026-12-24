//! Package resolution for pioarduino (platform.json, framework, toolchain).
//!
//! The build ([`resolve_pioarduino_packages`]) and `fbuild install`
//! ([`provision_esp32`]) construct packages through the same helpers, so they
//! always agree on what an env needs (FastLED/fbuild#1433).

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use fbuild_core::Result;
use fbuild_core::path::NormalizedPath;
use fbuild_core::platformio_package::{
    PackageKind as RegistryPackageKind, PackageSource, RegistrySpec, ResolvedPayload,
    parse_package_spec,
};
use fbuild_packages::PrebuiltLibsPolicy;
use sha2::{Digest, Sha256};

use super::super::mcu_config::{Esp32McuConfig, get_mcu_config};
use crate::provision::{
    PackageKind, ProvisionInputs, ProvisionMode, ProvisionStatus, ProvisionedPackage,
    provision_package,
};

/// Resolve the selected pioarduino framework and matching toolchain.
///
/// Downloads pioarduino platform.json, resolves unified toolchains via
/// metadata or older per-MCU toolchains via the PlatformIO registry, and
/// downloads the selected framework + libs packages.
///
/// `env_config` is the resolved `[env:<name>]` section from `platformio.ini`,
/// used to honor `platform_packages` overrides (FastLED/fbuild#672). Pass
/// `None` if no env is in scope — packages then use their pinned defaults.
///
/// `params` carries the project dir and the request's prebuilt-libs verdict
/// (decision 1), which decides whether the SDK libs download may be a per-chip
/// prebuilt slice (FastLED/fbuild#2196).
pub(super) async fn resolve_pioarduino_packages(
    params: &crate::BuildParams,
    board: &fbuild_config::BoardConfig,
    mcu_config: &Esp32McuConfig,
    env_config: Option<&HashMap<String, String>>,
) -> Result<(
    fbuild_packages::toolchain::Esp32Toolchain,
    fbuild_packages::library::Esp32Framework,
    Option<NormalizedPath>,
    fbuild_packages::PackageInfo,
)> {
    let project_dir = params.project_dir.as_path();
    // Decision 1: the request's prebuilt-libs verdict decides the SHAPE of the
    // SDK libs download -- a per-chip slice *is* the prebuilt artifact, so
    // `--no-prebuilt-libs` takes the whole published bundle (FastLED/fbuild#2196).
    let prebuilt_libs =
        PrebuiltLibsPolicy::from_fetches_libs(params.prebuilt_libs.fetches_prebuilt_libs());
    // `build.chip_variant` (e.g. `esp32p4_es`) needs its own per-chip libs tree.
    let mcu = board.mcu.as_str();
    let sdk_variant = board.sdk_variant();
    // Ensure pioarduino platform (contains platform.json with metadata URLs).
    let platform = pioarduino_platform(project_dir, env_config, true)
        .await?
        .ok_or_else(|| {
            fbuild_core::FbuildError::PackageError("ESP32 platform unavailable".into())
        })?;
    fbuild_packages::Package::ensure_installed(&platform).await?;
    let platform_info = fbuild_packages::Package::get_info(&platform);
    // Resolve the exact toolchain declared by the selected platform. Older
    // pioarduino releases name per-MCU registry packages, not metadata URLs.
    let toolchain = resolve_and_create_toolchain(&platform, project_dir, mcu_config).await?;

    // Opportunistically provision any helper toolchains listed in
    // `platform.json` alongside the MCU-primary toolchain — e.g.
    // `toolchain-riscv32-esp` on ESP32-S3 (Xtensa cores + RISC-V ULP
    // coprocessor). Best-effort: a missing helper isn't fatal because most
    // FastLED sketches don't compile ULP code, but eagerly caching the
    // helper means builds that DO need it never hit a cold-cache stall.
    // See fbuild#401.
    provision_helper_toolchains(&platform, project_dir, mcu_config);

    let framework = resolve_framework(&platform, project_dir, env_config, true)
        .await?
        .ok_or_else(|| {
            fbuild_core::FbuildError::PackageError("ESP32 framework unavailable".into())
        })?;

    // Download the GCC toolchain (~100+ MB) CONCURRENTLY with the framework +
    // SDK libs (~hundreds of MB). Once the platform's metadata URLs are
    // resolved, these are fully independent packages (different cache dirs,
    // different install locks), so overlapping their download+extract removes
    // the smaller of the two from the critical path instead of summing them —
    // the dominant slice of the cold `pioarduino-resolve` time
    // (FastLED/fbuild#953). The framework chain stays internally ordered:
    // the framework must be installed before its SDK libs extract into
    // `tools/`.
    let (libs_url, skeleton_url) = sdk_libs_urls(&platform, mcu);

    let toolchain_fut = fbuild_packages::Package::ensure_installed(&toolchain);
    let framework_fut = async {
        fbuild_packages::Package::ensure_installed(&framework).await?;
        ensure_sdk_libs(
            &framework,
            mcu,
            sdk_variant,
            libs_url.as_deref(),
            skeleton_url.as_deref(),
            prebuilt_libs,
        )
        .await
    };
    // Provision the managed `tool-esptoolpy` package CONCURRENTLY with the
    // toolchain + framework. esptool converts firmware.elf → firmware.bin at
    // link time (FastLED/fbuild#954); provisioning it removes the pristine-
    // machine "esptool not found — pip install esptool" failure. Best-effort:
    // a resolution miss is reported at error level and returns `None`, and the
    // linker falls back to an `esptool` on PATH. Only a bad
    // `FBUILD_ESPTOOL_PATH` is fatal (FastLED/fbuild#1220).
    let esptool_fut = resolve_esptool(&platform, project_dir);

    // The three futures run to completion; surface BOTH the toolchain and
    // framework errors if both fail so the framework/SDK-libs failure (often
    // the more actionable one) isn't dropped in favor of the toolchain error
    // (CodeRabbit review on #967).
    let (toolchain_res, framework_res, esptool_res) =
        tokio::join!(toolchain_fut, framework_fut, esptool_fut);
    match (toolchain_res, framework_res) {
        (Err(tc), Err(fw)) => {
            return Err(fbuild_core::FbuildError::BuildFailed(format!(
                "pioarduino package resolution failed — toolchain: {tc}; framework: {fw}"
            )));
        }
        (Err(e), _) | (_, Err(e)) => return Err(e),
        (Ok(_), Ok(_)) => {}
    }
    // Checked after the toolchain/framework errors so a genuine package
    // failure still wins over a misconfigured override.
    let esptool_py = esptool_res?;

    Ok((toolchain, framework, esptool_py, platform_info))
}

/// Resolve the esptool executable a deploy should spawn: the same one the
/// build uses (`FBUILD_ESPTOOL_PATH` first, then the provisioned
/// `tool-esptoolpy` package from the env's `platform.json`), so deploy works
/// from a shell with no esptool on PATH and runs the build's esptool version
/// (FastLED/fbuild#1616).
///
/// `Ok(None)` means no usable resolved esptool; the deployer then falls back
/// to a bare `esptool` PATH lookup. That includes the v4 `esptool.py` source
/// package older pioarduino pins provision: the deployer speaks v5's
/// hyphenated CLI (`write-flash`, `default-reset`), which v4 rejects.
pub async fn resolve_deploy_esptool(
    project_dir: &Path,
    env_config: Option<&HashMap<String, String>>,
) -> Result<Option<NormalizedPath>> {
    // An explicit override is the user's choice and is used as-is, whatever
    // its file name (v5 still ships `esptool.py` entry points).
    if let Some(path) = fbuild_packages::library::esptool_path_override()? {
        return Ok(Some(path));
    }
    let Some(platform) = pioarduino_platform(project_dir, env_config, true).await? else {
        return Ok(None);
    };
    fbuild_packages::Package::ensure_installed(&platform).await?;
    let Some(path) = resolve_esptool(&platform, project_dir).await? else {
        return Ok(None);
    };
    // Ask the binary which CLI it speaks. The ENTRY-POINT NAME cannot answer
    // this: esptool 5.x still ships a deprecated `esptool.py` shim (the
    // `pioarduino-esptool` 5.4.0 package installs exactly that), so a v5
    // esptool named `esptool.py` used to be discarded as "v4" and deploy fell
    // back to a bare `esptool` that need not exist.
    let probed = probe_esptool_generation(&path).await;
    if deploy_esptool_usable(&path, probed) {
        return Ok(Some(path));
    }
    tracing::info!(
        "resolved esptool {} speaks the v4 CLI; deploy uses an `esptool` on PATH",
        path.display()
    );
    Ok(None)
}

/// The `esptool` CLI generation, which decides the flag spelling
/// (`--write-flash`-style hyphens for v5, underscores for v4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EsptoolGeneration {
    V4,
    V5,
}

/// Parse `<esptool> version` output.
///
/// v5 prints `esptool v5.4.0`; v4 prints `esptool.py v4.7.0`; the v5 shim also
/// prints a `WARNING: DEPRECATED` line first, so every line is considered.
pub(crate) fn esptool_generation_from_version(output: &str) -> Option<EsptoolGeneration> {
    output.lines().find_map(|line| {
        let rest = line.split("esptool").nth(1)?;
        let rest = rest.strip_prefix(".py").unwrap_or(rest).trim_start();
        // `esptool v5.4.0` / `esptool version 6.0.0` / `esptool.py v4.7.0`.
        let rest = rest.strip_prefix("version").unwrap_or(rest).trim_start();
        let rest = rest.strip_prefix('v').unwrap_or(rest);
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let major: u32 = digits.parse().ok()?;
        Some(if major >= 5 {
            EsptoolGeneration::V5
        } else {
            EsptoolGeneration::V4
        })
    })
}

/// Whether the deployer (which emits v5's hyphenated CLI) may spawn this
/// esptool. `probed` is what the binary reported for itself; only when it
/// could not be asked does the entry-point name decide, and then `esptool.py`
/// means the v4 source package (the same signal `esp32_linker` uses to pick
/// underscore flags for `elf2image`).
pub(crate) fn deploy_esptool_usable(esptool: &Path, probed: Option<EsptoolGeneration>) -> bool {
    let generation = probed.unwrap_or_else(|| {
        if speaks_v5_cli(esptool) {
            EsptoolGeneration::V5
        } else {
            EsptoolGeneration::V4
        }
    });
    generation == EsptoolGeneration::V5
}

/// Filename-only fallback for a binary that did not answer `<esptool> version`.
pub(super) fn speaks_v5_cli(esptool: &Path) -> bool {
    !esptool
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("esptool.py"))
}

/// Ask the resolved esptool which CLI it speaks, bounded so a wedged binary
/// cannot stall a deploy.
///
/// The answer is memoized per binary stamp (`esptool_generation_cache`): a
/// deploy resolves its esptool on every request and the spawn is ~0.18 s of a
/// ~4.8 s deploy, while the verdict only changes when the binary does.
pub(super) async fn probe_esptool_generation(esptool: &Path) -> Option<EsptoolGeneration> {
    if let Some(generation) = super::esptool_generation_cache::get(esptool) {
        return Some(generation);
    }
    let bin = esptool.to_string_lossy().to_string();
    match fbuild_core::subprocess::run_command(
        &[&bin, "version"],
        None,
        None,
        Some(std::time::Duration::from_secs(20)),
    )
    .await
    {
        Ok(output) => {
            let generation = esptool_generation_from_version(&output.stdout)
                .or_else(|| esptool_generation_from_version(&output.stderr));
            if let Some(generation) = generation {
                super::esptool_generation_cache::remember(esptool, generation);
            }
            generation
        }
        Err(error) => {
            tracing::info!(
                "could not probe esptool {} ({error}); falling back to its file name",
                esptool.display()
            );
            None
        }
    }
}

/// Provision what [`resolve_pioarduino_packages`] installs — platform,
/// MCU-primary toolchain, framework, SDK libs and esptool — one report row
/// each, for `fbuild install` (FastLED/fbuild#1433). Check and dry-run modes
/// resolve the toolchain from metadata already on disk and never download.
/// Helper toolchains are left out: the build only resolves their metadata and
/// never installs them.
pub(crate) async fn provision_esp32(
    inputs: &ProvisionInputs<'_>,
    mode: ProvisionMode,
) -> Result<Vec<ProvisionedPackage>> {
    let project_dir = inputs.project_dir;
    let env_config = Some(inputs.env_config);
    let mcu = inputs.board.mcu.as_str();
    let sdk_variant = inputs.board.sdk_variant();
    let mcu_config = get_mcu_config(mcu)?;
    let mut rows = Vec::new();

    let Some(platform) = pioarduino_platform(project_dir, env_config, mode.fetches()).await? else {
        return Ok(vec![ProvisionedPackage::new(
            PackageKind::Platform,
            "platform-espressif32",
            ProvisionStatus::WouldFetch,
        )]);
    };
    let platform_row = provision_package(PackageKind::Platform, &platform, mode).await;
    let platform_ready = is_installed(&platform_row);
    rows.push(platform_row);
    if !platform_ready {
        // Every other package is named by the platform's platform.json.
        return Ok(rows);
    }
    rows.push(provision_toolchain(&platform, project_dir, &mcu_config, mode).await);

    let Some(framework) =
        resolve_framework(&platform, project_dir, env_config, mode.fetches()).await?
    else {
        rows.push(ProvisionedPackage::new(
            PackageKind::Framework,
            "framework-arduinoespressif32",
            ProvisionStatus::WouldFetch,
        ));
        return Ok(rows);
    };
    let framework_row = provision_package(PackageKind::Framework, &framework, mode).await;
    let framework_ready = is_installed(&framework_row);
    rows.push(framework_row);

    let (libs_url, skeleton_url) = sdk_libs_urls(&platform, mcu);
    if libs_url.is_some() || skeleton_url.is_some() {
        rows.push(
            provision_sdk_libs(
                &framework,
                framework_ready,
                mcu,
                sdk_variant,
                libs_url.as_deref(),
                skeleton_url.as_deref(),
                mode,
            )
            .await,
        );
    }

    if let Some(row) = provision_esptool(&platform, project_dir, mode).await {
        rows.push(row);
    }
    Ok(rows)
}

fn is_installed(row: &ProvisionedPackage) -> bool {
    matches!(
        row.status,
        ProvisionStatus::Present | ProvisionStatus::Fetched
    )
}

#[path = "packages_platform.rs"]
mod platform;
use platform::{
    ensure_sdk_libs, esptool_package, pioarduino_framework, pioarduino_platform, resolve_esptool,
    resolve_framework, sdk_libs_urls,
};

/// Provision toolchain-* packages listed in `platform.json` other than the
/// MCU-primary toolchain — e.g. `toolchain-riscv32-esp` on ESP32-S3 (Xtensa
/// cores + RISC-V ULP coprocessor). Cache-aware: a helper toolchain whose
/// cache directory already exists is skipped without touching the network,
/// so the steady-state cost on a warm cache is zero. Each resolution miss
/// is logged at warn level but never fails the caller. See fbuild#401.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
fn provision_helper_toolchains(
    platform: &fbuild_packages::library::Esp32Platform,
    project_dir: &Path,
    mcu_config: &Esp32McuConfig,
) {
    let primary = primary_toolchain_name(mcu_config.is_riscv());

    let entries = match platform.enumerate_packages() {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("could not enumerate platform.json packages: {}", e);
            return;
        }
    };

    let cache = fbuild_packages::Cache::new(project_dir);
    let toolchains_dir = cache.toolchains_dir();
    for (name, metadata_url) in entries {
        if name == primary || !name.starts_with("toolchain-") {
            continue;
        }
        if !metadata_url.starts_with("https://") && !metadata_url.starts_with("http://") {
            // Older manifests declare registry versions here. The primary
            // toolchain is resolved above; optional helpers are not metadata
            // archives and must not be handed to the URL downloader.
            continue;
        }
        let cache_dir = toolchains_dir.join(&name);
        if cache_dir.exists() {
            tracing::debug!("helper toolchain {} already cached, skipping", name);
            continue;
        }
        match fbuild_packages::toolchain::esp32_metadata::resolve_toolchain_url_sync(
            &metadata_url,
            &name,
            &cache_dir,
        ) {
            Ok(resolved) => {
                tracing::info!(
                    "provisioned helper toolchain {} from platform.json: {}",
                    name,
                    resolved.url
                );
            }
            Err(e) => {
                tracing::warn!(
                    "could not provision helper toolchain {} from {}: {} \
                     (builds that don't reference this toolchain will still work)",
                    name,
                    metadata_url,
                    e
                );
            }
        }
    }
}

fn primary_toolchain_name(is_riscv: bool) -> &'static str {
    if is_riscv {
        "toolchain-riscv32-esp"
    } else {
        "toolchain-xtensa-esp-elf"
    }
}

/// The MCU's own toolchain package. Each Xtensa MCU has one; RISC-V MCUs
/// share the unified package and have none.
fn per_mcu_toolchain_name(mcu_config: &Esp32McuConfig) -> Option<String> {
    (!mcu_config.is_riscv()).then(|| format!("toolchain-xtensa-{}", mcu_config.mcu))
}

/// The toolchain package the platform actually declares.
///
/// Prefer a declared per-MCU package for pioarduino 51.x and official 6.x/7.x.
/// Official 1.11.2 calls ESP32's package `toolchain-xtensa32`. Pioarduino
/// 53.x/54.x declare only a unified registry package, so a missing metadata
/// URL does not imply a per-MCU package.
fn platform_toolchain_name(
    platform: &fbuild_packages::library::Esp32Platform,
    mcu_config: &Esp32McuConfig,
) -> String {
    toolchain_name_for(mcu_config, |name| platform.get_package_url(name).is_ok())
}

fn toolchain_name_for(mcu_config: &Esp32McuConfig, declares: impl Fn(&str) -> bool) -> String {
    per_mcu_toolchain_name(mcu_config)
        .filter(|name| declares(name))
        .or_else(|| {
            (mcu_config.mcu == "esp32" && declares("toolchain-xtensa32"))
                .then(|| "toolchain-xtensa32".to_string())
        })
        .unwrap_or_else(|| primary_toolchain_name(mcu_config.is_riscv()).to_string())
}

/// The toolchain package for a PlatformIO-registry payload, scoped to the MCU
/// it was resolved for.
///
/// The chip is what lets [`fbuild_packages::PackageBase`] prefer a published
/// per-chip slice of the unified Xtensa toolchain. Without it the package has
/// no `slice_chip`, so `published_slice` returns before it ever looks at the
/// mirror manifest and every build downloads the whole 168 MB archive -- a
/// manifest override cannot help, because nothing asks the manifest
/// (FastLED/fbuild#1961). RISC-V toolchains are never sliced, so they keep the
/// shared directory.
fn registry_toolchain(
    project_dir: &Path,
    payload: &fbuild_core::platformio_package::ResolvedPayload,
    prefix: &str,
    mcu_config: &Esp32McuConfig,
) -> fbuild_packages::toolchain::Esp32Toolchain {
    let toolchain = fbuild_packages::toolchain::Esp32Toolchain::from_registry_payload(
        project_dir,
        payload,
        prefix,
    );
    if mcu_config.is_riscv() {
        toolchain
    } else {
        toolchain.with_slice_variant(&mcu_config.mcu)
    }
}

/// The error a build reports when a platform declares a toolchain metadata
/// package that could not be resolved.
///
/// The platform knows *which* toolchain it wants, so the failure must name
/// that metadata URL and the cause. Substituting the hard-coded legacy
/// package instead pinned an unrelated compiler and, because its asset names
/// were wrong, surfaced as `HTTP 404 Not Found` on a URL nobody had asked
/// for -- a transient metadata fetch failure read as permanent trunk
/// breakage.
fn metadata_unresolved_error(
    toolchain_name: &str,
    metadata_url: &str,
    cause: &str,
) -> fbuild_core::FbuildError {
    fbuild_core::FbuildError::PackageError(format!(
        "could not resolve the {toolchain_name} toolchain from its metadata package \
         {metadata_url}: {cause}"
    ))
}

#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
async fn resolve_and_create_toolchain(
    platform: &fbuild_packages::library::Esp32Platform,
    project_dir: &Path,
    mcu_config: &Esp32McuConfig,
) -> Result<fbuild_packages::toolchain::Esp32Toolchain> {
    let is_riscv = mcu_config.is_riscv();
    let prefix = mcu_config.toolchain_prefix();

    if !platform.has_unified_toolchain(is_riscv) {
        let name = platform_toolchain_name(platform, mcu_config);
        let requirement = platform.get_package_requirement(&name)?;
        let registry = requirement.spec.registry().ok_or_else(|| {
            fbuild_core::FbuildError::PackageError(format!(
                "{name} is not a PlatformIO registry toolchain"
            ))
        })?;
        let host =
            fbuild_core::platformio_package::host_system(fbuild_core::platform::host::current())
                .ok_or_else(|| {
                    fbuild_core::FbuildError::PackageError("unsupported PlatformIO host".into())
                })?;
        let cache_root = fbuild_packages::Cache::new(project_dir).toolchains_dir();
        let payload = match cached_registry_payload(&cache_root, registry, host)? {
            Some(payload) => payload,
            None => fbuild_packages::platformio_registry::RegistryClient::default()
                .resolve_cached(
                    registry,
                    fbuild_core::platformio_package::PackageKind::Tool,
                    host,
                    &cache_root,
                    true,
                )
                .await
                .map_err(|error| fbuild_core::FbuildError::PackageError(error.to_string()))?
                .ok_or_else(|| {
                    fbuild_core::FbuildError::PackageError("ESP32 toolchain unavailable".into())
                })?,
        };
        cache_registry_payload(&cache_root, registry, host, &payload)?;
        tracing::info!(
            "resolved ESP32 toolchain {}@{} for {}: {} (sha256 {})",
            payload.name,
            payload.version,
            payload.system,
            payload.url,
            payload.sha256
        );
        return Ok(registry_toolchain(
            project_dir,
            &payload,
            &prefix,
            mcu_config,
        ));
    }

    // Try metadata-based resolution
    match platform.get_toolchain_metadata_url(is_riscv) {
        Ok(metadata_url) => {
            let toolchain_name = primary_toolchain_name(is_riscv);

            let cache = fbuild_packages::Cache::new(project_dir);
            let cache_dir = cache.toolchains_dir().join(toolchain_name);

            match fbuild_packages::toolchain::esp32_metadata::resolve_toolchain_url_sync(
                &metadata_url,
                toolchain_name,
                &cache_dir,
            ) {
                Ok(resolved) => {
                    tracing::info!("resolved {} toolchain URL from metadata", toolchain_name);
                    Ok(fbuild_packages::toolchain::Esp32Toolchain::from_resolved(
                        project_dir,
                        &resolved.url,
                        resolved.sha256.as_deref(),
                        is_riscv,
                        &prefix,
                    )
                    .with_slice_variant(&mcu_config.mcu))
                }
                Err(e) => Err(metadata_unresolved_error(
                    toolchain_name,
                    &metadata_url,
                    &e.to_string(),
                )),
            }
        }
        Err(e) => {
            tracing::warn!(
                "could not read platform.json, using legacy toolchain URLs: {}",
                e
            );
            Ok(fbuild_packages::toolchain::Esp32Toolchain::new(
                project_dir,
                is_riscv,
                &prefix,
            ))
        }
    }
}

/// The MCU-primary toolchain row. Install resolves metadata exactly as the
/// build does; a check or dry run reads only metadata already on disk and
/// reports a would-fetch row when it has never been downloaded.
async fn provision_toolchain(
    platform: &fbuild_packages::library::Esp32Platform,
    project_dir: &Path,
    mcu_config: &Esp32McuConfig,
    mode: ProvisionMode,
) -> ProvisionedPackage {
    let is_riscv = mcu_config.is_riscv();
    let name = platform_toolchain_name(platform, mcu_config);
    let toolchain = if mode.fetches() {
        resolve_and_create_toolchain(platform, project_dir, mcu_config)
            .await
            .map(Some)
    } else {
        cached_toolchain(platform, project_dir, mcu_config)
    };
    match toolchain {
        Ok(Some(toolchain)) => provision_package(PackageKind::Toolchain, &toolchain, mode).await,
        Ok(None) => {
            let requested = platform
                .get_package_requirement(&name)
                .ok()
                .and_then(|entry| entry.spec.registry().cloned());
            let version = requested
                .as_ref()
                .and_then(|registry| registry.requirement.clone())
                .unwrap_or_default();
            let url = requested.map_or_else(
                || {
                    platform
                        .get_toolchain_metadata_url(is_riscv)
                        .unwrap_or_default()
                },
                |registry| {
                    format!(
                        "{}/tool/{}@{}",
                        registry.owner.as_deref().unwrap_or("<registry-owner>"),
                        registry.name,
                        registry.requirement.as_deref().unwrap_or("*")
                    )
                },
            );
            ProvisionedPackage {
                version,
                url,
                ..ProvisionedPackage::new(
                    PackageKind::Toolchain,
                    &name,
                    ProvisionStatus::WouldFetch,
                )
            }
        }
        Err(error) => ProvisionedPackage {
            error: Some(error.to_string()),
            ..ProvisionedPackage::new(PackageKind::Toolchain, &name, ProvisionStatus::Failed)
        },
    }
}

/// [`resolve_and_create_toolchain`] without the network: `Ok(None)` when the
/// toolchain metadata has not been downloaded yet.
fn cached_toolchain(
    platform: &fbuild_packages::library::Esp32Platform,
    project_dir: &Path,
    mcu_config: &Esp32McuConfig,
) -> Result<Option<fbuild_packages::toolchain::Esp32Toolchain>> {
    let is_riscv = mcu_config.is_riscv();
    let prefix = mcu_config.toolchain_prefix();
    if !platform.has_unified_toolchain(is_riscv) {
        let name = platform_toolchain_name(platform, mcu_config);
        let requirement = platform.get_package_requirement(&name)?;
        let registry = requirement.spec.registry().ok_or_else(|| {
            fbuild_core::FbuildError::PackageError(format!(
                "{name} is not a PlatformIO registry toolchain"
            ))
        })?;
        let host =
            fbuild_core::platformio_package::host_system(fbuild_core::platform::host::current())
                .ok_or_else(|| {
                    fbuild_core::FbuildError::PackageError("unsupported PlatformIO host".into())
                })?;
        let cache_root = fbuild_packages::Cache::new(project_dir).toolchains_dir();
        return Ok(cached_registry_payload(&cache_root, registry, host)?
            .map(|payload| registry_toolchain(project_dir, &payload, &prefix, mcu_config)));
    }
    let name = primary_toolchain_name(is_riscv);
    let metadata_url = platform.get_toolchain_metadata_url(is_riscv)?;
    let cache_dir = fbuild_packages::Cache::new(project_dir)
        .toolchains_dir()
        .join(name);
    let resolved = fbuild_packages::toolchain::esp32_metadata::resolve_toolchain_url_cached(
        &metadata_url,
        name,
        &cache_dir,
    )?;
    Ok(resolved.map(|resolved| {
        fbuild_packages::toolchain::Esp32Toolchain::from_resolved(
            project_dir,
            &resolved.url,
            resolved.sha256.as_deref(),
            is_riscv,
            &prefix,
        )
        .with_slice_variant(&mcu_config.mcu)
    }))
}

/// Persist registry selection so `fbuild install --check` can reconstruct the
/// same toolchain offline. The archive itself remains SHA-256-verified by the
/// package installer; this sidecar is only a host-specific resolution record.
fn registry_payload_path(
    cache_root: &Path,
    registry: &RegistrySpec,
    host: &str,
) -> Result<NormalizedPath> {
    let request = serde_json::to_vec(&(registry, host)).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!("cannot encode registry request: {error}"))
    })?;
    let key = format!("{:x}", Sha256::digest(request));
    Ok(NormalizedPath::new(
        cache_root
            .join("platformio-registry-resolutions")
            .join(format!("{key}.json")),
    ))
}

fn cache_registry_payload(
    cache_root: &Path,
    registry: &RegistrySpec,
    host: &str,
    payload: &ResolvedPayload,
) -> Result<()> {
    let path = registry_payload_path(cache_root, registry, host)?;
    let directory = cache_root.join("platformio-registry-resolutions");
    std::fs::create_dir_all(&directory).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!("cannot create registry cache: {error}"))
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(&directory).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!("cannot stage registry cache: {error}"))
    })?;
    let bytes = serde_json::to_vec(payload).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!("cannot encode registry payload: {error}"))
    })?;
    temporary.write_all(&bytes).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!("cannot write registry cache: {error}"))
    })?;
    temporary.persist(&path).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!(
            "cannot publish registry cache: {}",
            error.error
        ))
    })?;
    Ok(())
}

fn cached_registry_payload(
    cache_root: &Path,
    registry: &RegistrySpec,
    host: &str,
) -> Result<Option<ResolvedPayload>> {
    let path = registry_payload_path(cache_root, registry, host)?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(fbuild_core::FbuildError::PackageError(format!(
                "cannot read registry cache {}: {error}",
                path.display()
            )));
        }
    };
    let payload: ResolvedPayload = serde_json::from_slice(&bytes).map_err(|error| {
        fbuild_core::FbuildError::PackageError(format!(
            "invalid registry cache {}: {error}",
            path.display()
        ))
    })?;
    // A shard publishes canonical casing while a `platform.json` spec may be
    // lowercase, so compare names/owners case-insensitively; `system` stays exact.
    if !payload.name.eq_ignore_ascii_case(&registry.name)
        || payload.system != host
        || registry
            .owner
            .as_deref()
            .is_some_and(|owner| !owner.eq_ignore_ascii_case(&payload.owner))
    {
        return Err(fbuild_core::FbuildError::PackageError(format!(
            "registry cache {} does not match requested package or host",
            path.display()
        )));
    }
    Ok(Some(payload))
}

/// The SDK libs row. They extract into the framework's `tools/` dir rather
/// than being a `Package`, so presence is the framework's own completeness
/// check.
async fn provision_sdk_libs(
    framework: &fbuild_packages::library::Esp32Framework,
    framework_ready: bool,
    mcu: &str,
    sdk_variant: &str,
    libs_url: Option<&str>,
    skeleton_url: Option<&str>,
    mode: ProvisionMode,
) -> ProvisionedPackage {
    let started = Instant::now();
    let url = libs_url.or(skeleton_url).unwrap_or_default();
    let mut row = ProvisionedPackage {
        version: url.rsplit('/').next().unwrap_or_default().to_string(),
        url: url.to_string(),
        ..ProvisionedPackage::new(
            PackageKind::SdkLibs,
            format!("framework-arduinoespressif32-libs ({mcu})"),
            ProvisionStatus::WouldFetch,
        )
    };
    if framework_ready && framework.sdk_libs_installed(mcu, sdk_variant) {
        row.status = ProvisionStatus::Present;
    } else if mode.fetches() {
        if framework_ready {
            match ensure_sdk_libs(
                framework,
                mcu,
                sdk_variant,
                libs_url,
                skeleton_url,
                // `fbuild install` provisions exactly what a default build
                // fetches; the opt-out is a per-build decision.
                PrebuiltLibsPolicy::default(),
            )
            .await
            {
                Ok(()) => row.status = ProvisionStatus::Fetched,
                Err(error) => {
                    row.status = ProvisionStatus::Failed;
                    row.error = Some(error.to_string());
                }
            }
        } else {
            row.status = ProvisionStatus::Failed;
            row.error = Some("the framework is not installed".to_string());
        }
    }
    row.duration_ms = started.elapsed().as_millis() as u64;
    row
}

/// The esptool row, or `None` when `platform.json` names no esptool (the build
/// then relies on an `esptool` on PATH).
///
/// `FBUILD_ESPTOOL_PATH` is checked first, as `resolve_esptool` does: a valid
/// override is the tool, and an invalid one fails the build before any
/// metadata is read.
async fn provision_esptool(
    platform: &fbuild_packages::library::Esp32Platform,
    project_dir: &Path,
    mode: ProvisionMode,
) -> Option<ProvisionedPackage> {
    let override_row =
        |status| ProvisionedPackage::new(PackageKind::Tool, "tool-esptoolpy", status);
    match fbuild_packages::library::esptool_path_override() {
        Ok(Some(path)) => {
            return Some(ProvisionedPackage {
                install_path: Some(path.display().to_string()),
                ..override_row(ProvisionStatus::Present)
            });
        }
        Err(error) => {
            return Some(ProvisionedPackage {
                error: Some(error.to_string()),
                ..override_row(ProvisionStatus::Failed)
            });
        }
        Ok(None) => {}
    }
    let requirement = platform.get_package_requirement("tool-esptoolpy").ok()?;
    let esptool = match esptool_package(&requirement, project_dir, mode.fetches()).await {
        Ok(Some(esptool)) => esptool,
        Ok(None) => return Some(override_row(ProvisionStatus::WouldFetch)),
        Err(error) => {
            return Some(ProvisionedPackage {
                error: Some(error.to_string()),
                ..override_row(ProvisionStatus::Failed)
            });
        }
    };
    let started = Instant::now();
    let mut row = ProvisionedPackage {
        version: esptool.version().to_string(),
        url: esptool.download_url().unwrap_or_default(),
        ..ProvisionedPackage::new(
            PackageKind::Tool,
            "tool-esptoolpy",
            ProvisionStatus::WouldFetch,
        )
    };
    match esptool.installed_binary() {
        Ok(Some(binary)) => {
            row.status = ProvisionStatus::Present;
            row.install_path = Some(binary.display().to_string());
        }
        Ok(None) if mode.fetches() => match esptool.ensure_installed().await {
            Ok(binary) => {
                row.status = ProvisionStatus::Fetched;
                row.install_path = Some(binary.display().to_string());
            }
            Err(error) => {
                row.status = ProvisionStatus::Failed;
                row.error = Some(error.to_string());
            }
        },
        Ok(None) => {}
        Err(error) => {
            row.status = ProvisionStatus::Failed;
            row.error = Some(error.to_string());
        }
    }
    row.duration_ms = started.elapsed().as_millis() as u64;
    Some(row)
}

/// Drop `lib_deps` entries the installed Arduino core bundles (`FS`,
/// `ArduinoOTA`, `ESPmDNS`, ...), exactly as the build does, so `fbuild
/// install` does not send them to the registry (FastLED/fbuild#1442).
/// Without an installed platform and framework there is nothing to compare
/// against, and every entry is returned.
pub(crate) fn downloadable_lib_deps(
    inputs: &ProvisionInputs<'_>,
    lib_deps: Vec<String>,
) -> Vec<String> {
    use fbuild_packages::Framework as _;
    let Some(framework) = installed_framework(inputs.project_dir, inputs.env_config) else {
        return lib_deps;
    };
    fbuild_library_select::external_declared_deps(
        &lib_deps,
        &fbuild_packages::library::framework_library::discover_framework_libraries(
            &framework.get_libraries_dir(),
        ),
    )
}

/// The Arduino core a build of this environment uses, if it is on disk.
///
/// Never touches the network. `None` also covers a registry-pinned platform or
/// framework: its version is only known to the async registry resolver, and the
/// default pioarduino core is not what such an environment builds against.
pub fn installed_framework(
    project_dir: &Path,
    env_config: &HashMap<String, String>,
) -> Option<fbuild_packages::library::Esp32Framework> {
    use fbuild_packages::Package as _;
    let registry_pinned = env_config
        .get("platform")
        .is_some_and(|value| value.contains('@'))
        || env_config.get("platform_packages").is_some_and(|raw| {
            fbuild_config::parse_platform_packages_spec(raw, "framework-arduinoespressif32")
                .ok()
                .flatten()
                .is_some_and(|spec| spec.registry().is_some())
        });
    if registry_pinned {
        return None;
    }
    let platform_override =
        crate::package_override::resolve_platform_override(env_config, "platform-espressif32");
    let platform = match platform_override {
        Some(override_package) => {
            fbuild_packages::library::Esp32Platform::with_override(project_dir, override_package)
        }
        None => fbuild_packages::library::Esp32Platform::new(project_dir),
    };
    if !platform.is_installed() {
        return None;
    }
    pioarduino_framework(&platform, project_dir, Some(env_config))
        .ok()
        .filter(|framework| framework.is_installed())
}

#[cfg(test)]
#[path = "packages_registry_toolchain_tests.rs"]
mod registry_toolchain_tests;

#[cfg(test)]
#[path = "packages_legacy_tests.rs"]
mod legacy_tests;
