//! Prepare bootloader.bin, partitions.bin and boot_app0.bin for deployment / emulation.

use std::path::Path;
use std::time::Instant;

use fbuild_core::Result;
use fbuild_core::path::NormalizedPath;

use super::super::mcu_config::Esp32McuConfig;

/// Stage boot/partition/boot_app0 binaries into `build_dir`. Logs warnings on
/// missing inputs but does not error — the linker output remains usable for
/// in-tree flows even when the boot artifacts cannot be produced. The one
/// exception: an explicitly configured `board_build.partitions` CSV that
/// resolves nowhere is a hard error (FastLED/fbuild#955) — silently flashing
/// a different partition table is worse than failing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_boot_artifacts(
    build_dir: &Path,
    project_dir: &Path,
    framework: &fbuild_packages::library::Esp32Framework,
    board: &fbuild_config::BoardConfig,
    mcu_config: &Esp32McuConfig,
    flash_freq: &str,
    esptool_bin: Option<&Path>,
    caller_path: Option<&str>,
) -> Result<std::time::Duration> {
    let cache_root = fbuild_paths::get_cache_root();
    prepare_boot_artifacts_with_cache_root(
        build_dir,
        project_dir,
        framework,
        board,
        mcu_config,
        flash_freq,
        esptool_bin,
        caller_path,
        &cache_root,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "baseline, zackees/ci.yml#229"
)]
async fn prepare_boot_artifacts_with_cache_root(
    build_dir: &Path,
    project_dir: &Path,
    framework: &fbuild_packages::library::Esp32Framework,
    board: &fbuild_config::BoardConfig,
    mcu_config: &Esp32McuConfig,
    flash_freq: &str,
    esptool_bin: Option<&Path>,
    caller_path: Option<&str>,
    cache_root: &Path,
) -> Result<std::time::Duration> {
    // FastLED/fbuild#1219: bare-name tool spawns below (`esptool` fallback,
    // python interpreter) resolve against the CLI caller's PATH when it was
    // forwarded; `None` keeps the daemon's spawn-time env.
    let spawn_env: Option<Vec<(&str, &str)>> = caller_path.map(|p| vec![("PATH", p)]);
    let boot_artifacts_started = Instant::now();
    // SDK directory selector matching the chip's ROM revision (e.g. `esp32p4_es`
    // for ESP32-P4 eco0–eco2). The bootloader ELF must come from the same SDK
    // variant the app is linked against, or the ROM jumps into an illegal
    // instruction at the bootloader entry point.
    let sdk_variant = board.sdk_variant();
    let boot_dst = build_dir.join("bootloader.bin");
    let boot_bin_src = framework.get_bootloader_bin(sdk_variant);
    if boot_bin_src.exists() {
        // Pre-built bootloader.bin available — just copy
        std::fs::copy(&boot_bin_src, &boot_dst)?;
        tracing::info!("copied bootloader.bin");
    } else {
        // Convert bootloader ELF to BIN using esptool elf2image.
        //
        // CRITICAL: The ESP32 ROM bootloader can only fetch the second-stage
        // bootloader from flash in DIO mode (or OPI mode for octal-SPI
        // boards). Even if the application is QIO, the bootloader itself
        // must be DIO — otherwise the ROM bootloader cannot read it and
        // the chip enters a watchdog reset loop with `Saved PC` pointing
        // into ROM (e.g. `0x400454d5` on ESP32-S3).
        //
        // The Arduino-ESP32 framework ships pre-built ELFs named
        // `bootloader_<mode>_<freq>.elf` for this exact reason; we pick
        // `bootloader_dio_80m.elf` for non-OPI boards and pass
        // `--flash-mode dio` to esptool so the resulting BIN header
        // (byte 0x02) has the correct mode. The application's flash
        // mode (which may be QIO/QOUT/etc) is unaffected — that mode
        // is encoded in the firmware.bin and applied later by the
        // second-stage bootloader.
        //
        // We treat the app's `flash_mode` as OPI iff it equals "opi";
        // every other value (qio, qout, dio, dout, undefined) maps to
        // a DIO bootloader. Frequency is taken as-is because the bootloader
        // ELFs only exist at 80m (and 120m for QIO chips), and the
        // ROM bootloader runs at the boot frequency anyway.
        let app_flash_mode = board
            .flash_mode
            .as_deref()
            .unwrap_or(mcu_config.default_flash_mode());
        let boot_flash_mode = if app_flash_mode == "opi" {
            "opi"
        } else {
            "dio"
        };
        let boot_elf = framework.get_bootloader_elf(sdk_variant, boot_flash_mode, flash_freq);
        if boot_elf.exists() {
            let boot_elf_str = boot_elf.to_string_lossy();
            let boot_dst_str = boot_dst.to_string_lossy();
            let flash_size = crate::esp32::mcu_config::bytes_to_flash_size(
                board.max_flash,
                mcu_config.default_flash_size(),
            );
            // A fresh project dir converts the same immutable framework ELF
            // with the same tool and parameters as every earlier project, so
            // reuse that output instead of spawning esptool again
            // (FastLED/fbuild#1414). The key is a bare-name tool's absence:
            // an unresolvable `esptool` on PATH cannot be stamped.
            let cache_key = bootloader_cache_key(
                esptool_bin,
                &boot_elf,
                board.mcu.as_str(),
                boot_flash_mode,
                flash_freq,
                flash_size,
            );
            let reused = cache_key
                .as_ref()
                .is_some_and(|key| key.materialize(cache_root, &boot_dst));
            if reused {
                tracing::info!("bootloader.bin: reused cached conversion");
            } else {
                // Prefer the provisioned standalone esptool binary; fall back to an
                // `esptool` on PATH (FastLED/fbuild#954).
                let argv = crate::esp32::esp32_linker::esptool_elf2image_argv(
                    esptool_bin,
                    &board.mcu,
                    boot_flash_mode,
                    flash_freq,
                    flash_size,
                    &boot_elf_str,
                    &boot_dst_str,
                );
                let args: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
                match fbuild_core::subprocess::run_command(
                    &args,
                    None,
                    spawn_env.as_deref(),
                    Some(std::time::Duration::from_secs(60)),
                )
                .await
                {
                    Ok(result) if result.success() => {
                        tracing::info!("converted bootloader ELF → bootloader.bin");
                        if let Some(key) = &cache_key {
                            key.store(cache_root, &boot_dst);
                        }
                    }
                    Ok(result) => {
                        tracing::warn!(
                            "bootloader elf2image failed: {}{}",
                            result.stderr,
                            result.stdout
                        );
                    }
                    Err(e) => {
                        tracing::warn!("esptool not found for bootloader conversion: {}", e);
                    }
                }
            }
        } else {
            tracing::warn!(
                "no bootloader found at {} or {}",
                boot_bin_src.display(),
                boot_elf.display()
            );
        }
    }

    let parts_dst = build_dir.join("partitions.bin");
    let parts_bin_src = framework.get_partitions_bin(sdk_variant);
    if board.partitions.is_none() && parts_bin_src.exists() {
        // Pre-built partitions.bin available and no explicit CSV configured — just copy
        std::fs::copy(&parts_bin_src, &parts_dst)?;
        tracing::info!("copied partitions.bin");
    } else {
        // Generate partitions.bin from CSV using gen_esp32part.py
        let partitions_name = board.partitions.as_deref().unwrap_or("default.csv");
        let parts_csv = resolve_partitions_csv(
            project_dir,
            framework.get_partitions_csv(partitions_name).into(),
            board.partitions.as_deref(),
        )?;
        let gen_tool = framework.get_gen_esp32part();
        if parts_csv.exists() && gen_tool.exists() {
            let gen_tool_str = gen_tool.to_string_lossy();
            let parts_csv_str = parts_csv.to_string_lossy();
            let parts_dst_str = parts_dst.to_string_lossy();
            // The generated table is a pure function of the CSV bytes and the
            // generator script, so a fresh project dir reuses the previous
            // output instead of spawning python (FastLED/fbuild#1414).
            let cache_key = super::boot_artifacts_cache::ArtifactKey::with_input_file(
                &gen_tool,
                parts_csv.as_path(),
                &[],
            );
            let reused = cache_key
                .as_ref()
                .is_some_and(|key| key.materialize(cache_root, &parts_dst));
            if reused {
                tracing::info!("partitions.bin: reused cached generation");
            } else {
                // `python` doesn't exist on modern distros (ubuntu 24.04 ships
                // only `python3`); resolve the interpreter the same way the
                // extra_scripts runtime does.
                let python = match managed_python(esptool_bin) {
                    Some(python) => vec![python.to_string_lossy().into_owned()],
                    None => crate::script_runtime::find_python_with_path(caller_path)
                        .await
                        .unwrap_or_else(|| vec!["python".to_string()]),
                };
                let mut args: Vec<&str> = python.iter().map(|s| s.as_str()).collect();
                args.extend([
                    gen_tool_str.as_ref(),
                    "-q",
                    parts_csv_str.as_ref(),
                    parts_dst_str.as_ref(),
                ]);
                match fbuild_core::subprocess::run_command(
                    &args,
                    None,
                    spawn_env.as_deref(),
                    Some(std::time::Duration::from_secs(10)),
                )
                .await
                {
                    Ok(result) if result.success() => {
                        tracing::info!("generated partitions.bin from {}", partitions_name);
                        if let Some(key) = &cache_key {
                            key.store(cache_root, &parts_dst);
                        }
                    }
                    Ok(result) => {
                        tracing::warn!("gen_esp32part.py failed: {}", result.stderr);
                    }
                    Err(e) => {
                        tracing::warn!("python not found for partitions generation: {}", e);
                    }
                }
            }
        } else {
            tracing::warn!(
                "no partitions source: csv={} gen_tool={}",
                parts_csv.display(),
                gen_tool.display()
            );
        }
    }

    let boot_app0_src = framework.get_boot_app0_bin();
    let boot_app0_dst = build_dir.join("boot_app0.bin");
    if boot_app0_src.exists() {
        std::fs::copy(&boot_app0_src, &boot_app0_dst)?;
        tracing::info!("copied boot_app0.bin");
    }
    Ok(boot_artifacts_started.elapsed())
}

/// Derive the cache key for `bootloader.bin` conversion from the esptool stamp,
/// the input `boot_elf` content hash, and every `elf2image` flag that affects
/// the produced image.
fn bootloader_cache_key(
    esptool_bin: Option<&Path>,
    boot_elf: &Path,
    mcu: &str,
    boot_flash_mode: &str,
    flash_freq: &str,
    flash_size: &str,
) -> Option<super::boot_artifacts_cache::ArtifactKey> {
    let bin = esptool_bin?;
    super::boot_artifacts_cache::ArtifactKey::with_input_file(
        bin,
        boot_elf,
        &[mcu, boot_flash_mode, flash_freq, flash_size],
    )
}

/// The interpreter inside the managed esptool's environment. fbuild installed
/// and verified it, and `gen_esp32part.py` needs only the standard library, so
/// it wins over PATH's `python`: a broken alias there (the Windows Store stub,
/// a session-bound shim) silently left the build without `partitions.bin`,
/// which kept the warm fast path from ever persisting (FastLED/fbuild#1542).
fn managed_python(esptool_bin: Option<&Path>) -> Option<NormalizedPath> {
    let dir = esptool_bin?.parent()?;
    ["python3", "python", "python.exe"]
        .into_iter()
        .map(|name| NormalizedPath::new(dir.join(name)))
        .find(|candidate| candidate.as_path().is_file())
}

/// Size of the app partition the firmware is flashed into, which is what an
/// ESP32 image has to fit — not the chip's flash size that most ESP32 board
/// JSONs carry as `upload.maximum_size`. PlatformIO's espressif32 builder
/// overwrites that value the same way (FastLED/fbuild#1409). `None` when the
/// partition table cannot be read; the caller keeps the board value.
pub(super) fn app_partition_limit(
    project_dir: &Path,
    framework: &fbuild_packages::library::Esp32Framework,
    board: &fbuild_config::BoardConfig,
) -> Option<u64> {
    let partitions_name = board.partitions.as_deref().unwrap_or("default.csv");
    let csv = resolve_partitions_csv(
        project_dir,
        framework.get_partitions_csv(partitions_name).into(),
        board.partitions.as_deref(),
    )
    .ok()?;
    parse_app_partition_size(&std::fs::read_to_string(csv.as_path()).ok()?)
}

/// The `factory` app partition's size, else `ota_0`'s — PlatformIO's choice.
fn parse_app_partition_size(csv: &str) -> Option<u64> {
    let mut factory = None;
    let mut ota_0 = None;
    for line in csv.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() < 5 || !matches!(cols[1], "app" | "0" | "0x00" | "0x0") {
            continue;
        }
        let size = parse_partition_size(cols[4]);
        match cols[2] {
            "factory" => factory = factory.or(size),
            "ota_0" => ota_0 = ota_0.or(size),
            _ => {}
        }
    }
    factory.or(ota_0)
}

/// `gen_esp32part.py` size syntax: decimal, `0x` hex, or a `K`/`M` suffix.
fn parse_partition_size(value: &str) -> Option<u64> {
    let value = value.trim();
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok();
    }
    let (digits, scale) = match value.char_indices().last()? {
        (i, 'k' | 'K') => (&value[..i], 1024),
        (i, 'm' | 'M') => (&value[..i], 1024 * 1024),
        _ => (value, 1),
    };
    digits.trim().parse::<u64>().ok().map(|n| n * scale)
}

/// Resolve the partitions CSV with PlatformIO semantics
/// (FastLED/fbuild#955): an explicitly configured `board_build.partitions`
/// path is project-relative first; the framework `tools/partitions/`
/// directory serves built-in names (`default.csv`, `huge_app.csv`, ...).
/// An explicit CSV that resolves nowhere is a hard error. When nothing was
/// configured, the framework default is returned as-is and the caller's
/// existence check keeps the historical warn-and-continue behavior.
fn resolve_partitions_csv(
    project_dir: &Path,
    framework_candidate: NormalizedPath,
    configured: Option<&str>,
) -> Result<NormalizedPath> {
    let Some(name) = configured else {
        return Ok(framework_candidate);
    };
    let project_candidate = NormalizedPath::new(project_dir.join(name));
    if project_candidate.exists() {
        return Ok(project_candidate);
    }
    if framework_candidate.exists() {
        return Ok(framework_candidate);
    }
    Err(fbuild_core::FbuildError::BuildFailed(format!(
        "board_build.partitions = {} not found: checked {} and {}",
        name,
        project_candidate.display(),
        framework_candidate.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_python_is_the_interpreter_beside_esptool() {
        let tmp = tempfile::TempDir::new().unwrap();
        let esptool = tmp.path().join("esptool.py");
        std::fs::write(&esptool, "").unwrap();
        assert_eq!(managed_python(Some(&esptool)), None);

        std::fs::write(tmp.path().join("python3"), "").unwrap();
        assert_eq!(
            managed_python(Some(&esptool)),
            Some(NormalizedPath::new(tmp.path().join("python3")))
        );
    }

    #[test]
    fn no_managed_esptool_means_no_managed_python() {
        assert_eq!(managed_python(None), None);
    }

    /// Arduino-ESP32's `default.csv`: two OTA slots, no factory.
    const DEFAULT_CSV: &str = "# Name,   Type, SubType, Offset,  Size, Flags
nvs,      data, nvs,     0x9000,  0x5000,
otadata,  data, ota,     0xe000,  0x2000,
app0,     app,  ota_0,   0x10000, 0x140000,
app1,     app,  ota_1,   0x150000,0x140000,
spiffs,   data, spiffs,  0x290000,0x160000,
coredump, data, coredump,0x3F0000,0x10000,
";

    #[test]
    fn app_limit_is_ota_0_without_a_factory_partition() {
        assert_eq!(parse_app_partition_size(DEFAULT_CSV), Some(0x140000));
    }

    #[test]
    fn app_limit_prefers_factory_and_reads_suffixed_sizes() {
        let csv = "nvs, data, nvs, 0x9000, 20K,\nfactory, app, factory, 0x10000, 3M,\n";
        assert_eq!(parse_app_partition_size(csv), Some(3 * 1024 * 1024));
    }

    #[test]
    fn app_limit_is_none_without_an_app_partition() {
        assert_eq!(
            parse_app_partition_size("nvs, data, nvs, 0x9000, 0x5000,"),
            None
        );
    }

    #[test]
    fn explicit_partitions_csv_resolves_project_relative_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path();
        std::fs::create_dir_all(project.join("config")).unwrap();
        std::fs::write(project.join("config/custom.csv"), "csv").unwrap();

        let resolved = resolve_partitions_csv(
            project,
            project
                .join("framework/tools/partitions/config/custom.csv")
                .into(),
            Some("config/custom.csv"),
        )
        .unwrap();
        assert_eq!(resolved.as_path(), project.join("config/custom.csv"));
    }

    #[test]
    fn explicit_builtin_name_falls_back_to_framework_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path();
        let fw_dir = project.join("framework/tools/partitions");
        std::fs::create_dir_all(&fw_dir).unwrap();
        std::fs::write(fw_dir.join("huge_app.csv"), "csv").unwrap();

        let resolved = resolve_partitions_csv(
            project,
            fw_dir.join("huge_app.csv").into(),
            Some("huge_app.csv"),
        )
        .unwrap();
        assert_eq!(resolved.as_path(), fw_dir.join("huge_app.csv"));
    }

    #[test]
    fn explicit_partitions_csv_missing_everywhere_is_a_hard_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path();

        let err = resolve_partitions_csv(
            project,
            project.join("framework/tools/partitions/nope.csv").into(),
            Some("nope.csv"),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("board_build.partitions = nope.csv")
        );
    }

    #[test]
    fn unconfigured_default_keeps_warn_and_continue_semantics() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing_default = tmp.path().join("framework/tools/partitions/default.csv");
        let resolved =
            resolve_partitions_csv(tmp.path(), missing_default.clone().into(), None).unwrap();
        assert_eq!(resolved.as_path(), missing_default.as_path());
    }

    #[test]
    fn bootloader_cache_key_distinguishes_distinct_bootloader_elf_contents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let esptool = tmp.path().join("esptool");
        std::fs::write(&esptool, b"esptool-binary").unwrap();

        let rev3_dir = tmp.path().join("esp32p4/bin");
        let es_dir = tmp.path().join("esp32p4_es/bin");
        let dup_dir = tmp.path().join("esp32p4_copy/bin");
        std::fs::create_dir_all(&rev3_dir).unwrap();
        std::fs::create_dir_all(&es_dir).unwrap();
        std::fs::create_dir_all(&dup_dir).unwrap();

        let rev3_elf = rev3_dir.join("bootloader_dio_80m.elf");
        let es_elf = es_dir.join("bootloader_dio_80m.elf");
        let dup_elf = dup_dir.join("bootloader_dio_80m.elf");
        std::fs::write(&rev3_elf, b"elf-bytes-esp32p4-rev3").unwrap();
        std::fs::write(&es_elf, b"elf-bytes-esp32p4-es-pre-rev3").unwrap();
        std::fs::write(&dup_elf, b"elf-bytes-esp32p4-rev3").unwrap();

        let key_rev3 =
            bootloader_cache_key(Some(&esptool), &rev3_elf, "esp32p4", "dio", "80m", "16MB")
                .unwrap();
        let key_es =
            bootloader_cache_key(Some(&esptool), &es_elf, "esp32p4", "dio", "80m", "16MB").unwrap();
        let key_dup =
            bootloader_cache_key(Some(&esptool), &dup_elf, "esp32p4", "dio", "80m", "16MB")
                .unwrap();

        assert_ne!(
            key_rev3, key_es,
            "distinct bootloader_dio_80m.elf contents must not collide on the same cache key"
        );
        assert_eq!(
            key_rev3, key_dup,
            "identical bootloader_dio_80m.elf contents at different paths should share a cache key"
        );
        assert!(
            bootloader_cache_key(
                Some(&esptool),
                &tmp.path().join("missing.elf"),
                "esp32p4",
                "dio",
                "80m",
                "16MB",
            )
            .is_none(),
            "unreadable bootloader ELF must disable caching"
        );
    }

    struct Esp32PartitionsFixture {
        _tmp: tempfile::TempDir,
        project_dir: NormalizedPath,
        build_dir: NormalizedPath,
        fw_dir: NormalizedPath,
        cache_root: NormalizedPath,
        framework: fbuild_packages::library::Esp32Framework,
        board: fbuild_config::BoardConfig,
        mcu_config: Esp32McuConfig,
    }

    fn esp32_test_fixture(partitions: Option<&str>) -> Esp32PartitionsFixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let project_dir = NormalizedPath::new(tmp.path().join("project"));
        let build_dir = NormalizedPath::new(tmp.path().join("build"));
        let fw_dir = NormalizedPath::new(tmp.path().join("framework"));
        let cache_root = NormalizedPath::new(tmp.path().join("cache"));
        std::fs::create_dir_all(project_dir.as_path()).unwrap();
        std::fs::create_dir_all(build_dir.as_path()).unwrap();
        std::fs::create_dir_all(fw_dir.as_path().join("tools/sdk/esp32/bin")).unwrap();
        std::fs::write(
            fw_dir.as_path().join("tools/sdk/esp32/bin/partitions.bin"),
            b"PREBUILT_PARTITIONS",
        )
        .unwrap();

        let framework =
            fbuild_packages::library::Esp32Framework::new(project_dir.as_path(), "esp32")
                .with_install_dir(fw_dir.as_path());
        let mut board = fbuild_config::BoardConfig::from_board_id(
            "esp32dev",
            &std::collections::HashMap::new(),
        )
        .unwrap();
        board.partitions = partitions.map(str::to_string);
        let mcu_config = crate::esp32::mcu_config::get_mcu_config("esp32").unwrap();

        Esp32PartitionsFixture {
            _tmp: tmp,
            project_dir,
            build_dir,
            fw_dir,
            cache_root,
            framework,
            board,
            mcu_config,
        }
    }

    #[tokio::test]
    async fn explicit_missing_partitions_csv_errors_even_when_prebuilt_partitions_bin_exists() {
        let fx = esp32_test_fixture(Some("missing.csv"));

        let err = prepare_boot_artifacts_with_cache_root(
            fx.build_dir.as_path(),
            fx.project_dir.as_path(),
            &fx.framework,
            &fx.board,
            &fx.mcu_config,
            "40m",
            None,
            None,
            fx.cache_root.as_path(),
        )
        .await
        .expect_err("explicit missing.csv must fail instead of copying prebuilt partitions.bin");

        assert!(
            err.to_string().contains("missing.csv"),
            "error should name missing.csv, got: {err}"
        );
        assert!(
            !fx.build_dir.as_path().join("partitions.bin").exists(),
            "prebuilt partitions.bin must not be copied when explicit partitions CSV is missing"
        );
    }

    #[tokio::test]
    async fn explicit_custom_partitions_csv_wins_over_prebuilt_partitions_bin() {
        let fx = esp32_test_fixture(Some("custom.csv"));

        std::fs::write(
            fx.project_dir.as_path().join("custom.csv"),
            b"custom-partition-table",
        )
        .unwrap();
        std::fs::write(
            fx.fw_dir.as_path().join("tools/gen_esp32part.py"),
            "import sys\nwith open(sys.argv[2], 'rb') as s, open(sys.argv[3], 'wb') as d:\n    d.write(b'GENERATED:' + s.read())\n",
        )
        .unwrap();

        prepare_boot_artifacts_with_cache_root(
            fx.build_dir.as_path(),
            fx.project_dir.as_path(),
            &fx.framework,
            &fx.board,
            &fx.mcu_config,
            "40m",
            None,
            None,
            fx.cache_root.as_path(),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(fx.build_dir.as_path().join("partitions.bin")).unwrap(),
            b"GENERATED:custom-partition-table",
            "explicit custom.csv must be generated rather than copying prebuilt partitions.bin"
        );
    }

    #[tokio::test]
    async fn unconfigured_partitions_preserves_prebuilt_partitions_bin_fast_path() {
        let fx = esp32_test_fixture(None);

        prepare_boot_artifacts_with_cache_root(
            fx.build_dir.as_path(),
            fx.project_dir.as_path(),
            &fx.framework,
            &fx.board,
            &fx.mcu_config,
            "40m",
            None,
            None,
            fx.cache_root.as_path(),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(fx.build_dir.as_path().join("partitions.bin")).unwrap(),
            b"PREBUILT_PARTITIONS"
        );
    }
}
