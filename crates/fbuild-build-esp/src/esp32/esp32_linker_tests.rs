use super::*;
use std::time::Duration;

use fbuild_core::subprocess::run_command_blocking;

use crate::esp32::mcu_config::get_mcu_config;

fn test_linker(mcu: &str) -> Esp32Linker {
    let config = get_mcu_config(mcu).unwrap();
    let prefix = config.toolchain_prefix();
    Esp32Linker::new(
        NormalizedPath::new(format!("/usr/bin/{}gcc", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}ar", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}objcopy", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}size", prefix)),
        config,
        vec![
            "-nostartfiles".to_string(),
            "-u".to_string(),
            "app_main".to_string(),
        ],
        vec![
            "-L/sdk/lib".to_string(),
            "-lfreertos".to_string(),
            "-lesp_system".to_string(),
        ],
        LinkerScripts::from_raw_flags(&[
            "-L/sdk/ld".to_string(),
            "-Tmemory.ld".to_string(),
            "-Tsections.ld".to_string(),
        ]),
        BuildProfile::Release,
        None,
        "80m",
        Some(3145728),
        Some(327680),
        None,
        false,
    )
}

#[test]
fn test_esp32_linker_creation() {
    let linker = test_linker("esp32c6");
    assert_eq!(linker.max_flash, Some(3145728));
    assert_eq!(linker.max_ram, Some(327680));
}

#[test]
fn pinned_esptool_v4_uses_underscore_elf2image_options() {
    let v4 = esptool_elf2image_argv(
        Some(Path::new("/cache/bin/esptool.py")),
        "esp32s3",
        "dio",
        "80m",
        "8MB",
        "firmware.elf",
        "firmware.bin",
    );
    assert!(v4.iter().any(|arg| arg == "--flash_mode"));
    assert!(v4.iter().any(|arg| arg == "--flash_freq"));
    assert!(v4.iter().any(|arg| arg == "--flash_size"));
    assert!(!v4.iter().any(|arg| arg == "--flash-mode"));

    let v5 = esptool_elf2image_argv(
        Some(Path::new("/cache/bin/esptool")),
        "esp32s3",
        "dio",
        "80m",
        "8MB",
        "firmware.elf",
        "firmware.bin",
    );
    assert!(v5.iter().any(|arg| arg == "--flash-mode"));
}

fn test_linker_with(
    esptool_bin: Option<NormalizedPath>,
    caller_path: Option<String>,
) -> Esp32Linker {
    let mut linker = test_linker("esp32c6");
    linker.esptool_bin = esptool_bin;
    linker.caller_path = caller_path;
    linker
}

/// FastLED/fbuild#1238: with a bare-name esptool, two requests with
/// different caller PATHs may resolve different esptool binaries —
/// they must never share a cached firmware.bin.
#[test]
fn bare_name_esptool_bin_reuse_is_keyed_by_caller_path() {
    let tmp = tempfile::TempDir::new().unwrap();
    let elf = tmp.path().join("firmware.elf");
    std::fs::write(&elf, b"elf").unwrap();

    let linker_a = test_linker_with(None, Some("C:\\venv-a\\Scripts".to_string()));
    let flash_size = linker_a.flash_size();

    // Simulate a successful conversion by linker A.
    std::fs::write(tmp.path().join("firmware.bin"), b"bin").unwrap();
    let cache = linker_a.current_bin_cache(&elf, &flash_size).unwrap();
    save_json(&linker_a.bin_cache_path(tmp.path()), &cache).unwrap();

    assert!(
        linker_a.can_reuse_bin(&elf, tmp.path(), &flash_size),
        "same caller PATH must reuse the cached bin"
    );

    let linker_b = test_linker_with(None, Some("C:\\venv-b\\Scripts".to_string()));
    assert!(
        !linker_b.can_reuse_bin(&elf, tmp.path(), &flash_size),
        "a different caller PATH must not reuse a bin produced by another PATH's esptool"
    );

    let linker_none = test_linker_with(None, None);
    assert!(
        !linker_none.can_reuse_bin(&elf, tmp.path(), &flash_size),
        "no caller PATH (daemon-ambient resolution) must not reuse a caller-PATH bin"
    );
}

/// Provisioned absolute-path esptool cannot drift with the caller's
/// PATH — caching must behave exactly as before, including across
/// requests with different caller PATHs.
#[test]
fn absolute_esptool_bin_reuse_ignores_caller_path() {
    let tmp = tempfile::TempDir::new().unwrap();
    let elf = tmp.path().join("firmware.elf");
    std::fs::write(&elf, b"elf").unwrap();

    let esptool = NormalizedPath::new("C:\\tools\\esptool.exe");
    let linker_a = test_linker_with(Some(esptool.clone()), Some("C:\\venv-a".to_string()));
    let flash_size = linker_a.flash_size();

    std::fs::write(tmp.path().join("firmware.bin"), b"bin").unwrap();
    let cache = linker_a.current_bin_cache(&elf, &flash_size).unwrap();
    assert!(
        cache.esptool_fingerprint.is_empty(),
        "absolute esptool must record the serde-default (empty) fingerprint"
    );
    save_json(&linker_a.bin_cache_path(tmp.path()), &cache).unwrap();

    let linker_b = test_linker_with(Some(esptool), Some("C:\\venv-b".to_string()));
    assert!(
        linker_b.can_reuse_bin(&elf, tmp.path(), &flash_size),
        "absolute-path esptool must keep reusing regardless of caller PATH"
    );
}

#[test]
fn test_flash_size_uses_board_max_flash_for_elf2image_and_cache() {
    let config = get_mcu_config("esp32c6").unwrap();
    let prefix = config.toolchain_prefix();
    let linker = Esp32Linker::new(
        NormalizedPath::new(format!("/usr/bin/{}gcc", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}ar", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}objcopy", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}size", prefix)),
        config,
        vec![],
        vec![],
        LinkerScripts::new(),
        BuildProfile::Release,
        None,
        "80m",
        Some(4 * 1024 * 1024),
        Some(327680),
        None,
        false,
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let elf = tmp.path().join("firmware.elf");
    std::fs::write(&elf, b"elf").unwrap();

    let flash_size = linker.flash_size();
    let cache = linker.current_bin_cache(&elf, &flash_size).unwrap();

    assert_eq!(flash_size, "4MB");
    assert_eq!(cache.flash_size, "4MB");
}

/// Routine builds skip `-Wl,-Map=` and `--cref` (saving ~23 MB of map
/// formatting), while `bloat_analysis` or `emit_map` emits both next to
/// `firmware.elf` for `fbuild bloat` / `fbuild symbols` (FastLED/fbuild#2725).
#[test]
fn test_esp32_link_command_emits_linker_map_only_when_requested() {
    let linker = test_linker("esp32c6");
    let routine = linker.build_link_args(
        &[],
        &[],
        Path::new("/build/firmware.elf"),
        &LinkExtraArgs::default(),
    );
    assert!(
        !routine.iter().any(|a| a.starts_with("-Wl,-Map=")),
        "routine build should omit -Wl,-Map=. Args: {:?}",
        routine,
    );
    assert!(
        !routine.iter().any(|a| a == crate::linker::CREF_FLAG),
        "routine build should omit {}. Args: {:?}",
        crate::linker::CREF_FLAG,
        routine,
    );

    let bloat_args = linker.build_link_args(
        &[],
        &[],
        Path::new("/build/firmware.elf"),
        &LinkExtraArgs {
            bloat_analysis: true,
            ..Default::default()
        },
    );
    assert!(
        bloat_args
            .iter()
            .any(|a| a == "-Wl,-Map=/build/firmware.map"),
        "expected -Wl,-Map=/build/firmware.map when bloat_analysis=true. Args: {:?}",
        bloat_args,
    );
    assert!(
        bloat_args.iter().any(|a| a == crate::linker::CREF_FLAG),
        "expected {} when bloat_analysis=true. Args: {:?}",
        crate::linker::CREF_FLAG,
        bloat_args,
    );

    let map_args = linker.build_link_args(
        &[],
        &[],
        Path::new("/build/firmware.elf"),
        &LinkExtraArgs {
            emit_map: true,
            ..Default::default()
        },
    );
    assert!(map_args.iter().any(|a| a == "-Wl,-Map=/build/firmware.map"));
    assert!(map_args.iter().any(|a| a == crate::linker::CREF_FLAG));
}

#[test]
fn legacy_xtensa_linker_omits_unsupported_memory_report() {
    let args = test_linker("esp32")
        .with_memory_usage_reporting(false)
        .build_link_args(
            &[],
            &[],
            Path::new("/build/firmware.elf"),
            &LinkExtraArgs {
                emit_map: true,
                ..Default::default()
            },
        );
    assert!(!args.iter().any(|arg| arg == "-Wl,--print-memory-usage"));
    assert!(args.iter().any(|arg| arg == "-Wl,-Map=/build/firmware.map"));
}

#[test]
fn legacy_esp32s3_link_includes_cpp_runtime_once() {
    let mut linker = test_linker("esp32s3");
    linker.sdk_lib_flags.clear();
    let args = linker.build_link_args(
        &[],
        &[],
        Path::new("/build/firmware.elf"),
        &LinkExtraArgs::default(),
    );
    assert_eq!(args.iter().filter(|arg| *arg == "-lstdc++").count(), 1);
    let runtime = args.iter().position(|arg| arg == "-lstdc++").unwrap();
    let end_group = args
        .iter()
        .position(|arg| arg == "-Wl,--end-group")
        .unwrap();
    assert!(runtime < end_group);

    linker.sdk_lib_flags.push("-lstdc++".to_string());
    let args = linker.build_link_args(
        &[],
        &[],
        Path::new("/build/firmware.elf"),
        &LinkExtraArgs::default(),
    );
    assert_eq!(args.iter().filter(|arg| *arg == "-lstdc++").count(), 1);
}

#[test]
fn test_linker_flags_use_sdk_ld_flags() {
    let linker = test_linker("esp32c6");
    let flags = linker.linker_flags();
    // SDK ld_flags take priority — profile link flags are skipped
    assert!(flags.contains(&"-nostartfiles".to_string()));
    assert!(flags.contains(&"-u".to_string()));
    assert!(flags.contains(&"app_main".to_string()));
    assert!(flags.contains(&"-Wl,--gc-sections".to_string()));
    // Profile link flags should NOT be present when SDK flags are used
    assert!(!flags.contains(&"-flto=auto".to_string()));
}

#[test]
fn test_linker_flags_fallback_to_config() {
    let config = get_mcu_config("esp32c6").unwrap();
    let prefix = config.toolchain_prefix();
    // Empty sdk_ld_flags → falls back to MCU config
    let linker = Esp32Linker::new(
        NormalizedPath::new(format!("/usr/bin/{}gcc", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}ar", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}objcopy", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}size", prefix)),
        config,
        vec![],
        vec!["-lfreertos".to_string()],
        LinkerScripts::from_raw_flags(&["-Tmemory.ld".to_string()]),
        BuildProfile::Release,
        None,
        "80m",
        Some(3145728),
        Some(327680),
        None,
        false,
    );
    let flags = linker.linker_flags();
    assert!(flags.iter().any(|f| f.contains("IDF_TARGET_ESP32C6")));
    assert!(flags.contains(&"-fno-rtti".to_string()));
}

#[test]
fn test_sdk_script_flags() {
    let linker = test_linker("esp32c6");
    let args = linker.linker_scripts.to_args();
    assert!(args.iter().any(|f| f.starts_with("-L")));
    assert!(args.iter().any(|f| f == "-Tmemory.ld"));
    assert!(args.iter().any(|f| f == "-Tsections.ld"));
}

#[test]
fn test_sdk_lib_flags_stored() {
    let linker = test_linker("esp32c6");
    assert!(linker.sdk_lib_flags.iter().any(|f| f == "-lfreertos"));
    assert!(linker.sdk_lib_flags.iter().any(|f| f == "-lesp_system"));
    assert!(linker.sdk_lib_flags.iter().any(|f| f.starts_with("-L")));
}

#[test]
fn test_xtensa_linker_flags() {
    // Xtensa with SDK flags that include -mlongcalls
    let config = get_mcu_config("esp32").unwrap();
    let prefix = config.toolchain_prefix();
    let linker = Esp32Linker::new(
        NormalizedPath::new(format!("/usr/bin/{}gcc", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}ar", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}objcopy", prefix)),
        NormalizedPath::new(format!("/usr/bin/{}size", prefix)),
        config,
        vec!["-mlongcalls".to_string()],
        vec![],
        LinkerScripts::new(),
        BuildProfile::Release,
        None,
        "80m",
        Some(3145728),
        Some(327680),
        None,
        false,
    );
    let flags = linker.linker_flags();
    assert!(flags.contains(&"-mlongcalls".to_string()));
}

#[test]
fn test_bin_output_format() {
    // Verify convert_firmware produces .bin, not .hex
    let linker = test_linker("esp32c6");
    // We can't actually run objcopy, but we can verify the method exists
    // and the linker is properly configured
    assert!(
        linker
            .mcu_config
            .esptool
            .flash_offsets
            .firmware
            .starts_with("0x")
    );
}

/// FastLED/fbuild#1220: during the #1217 outage esptool 5.1.0 WAS
/// installed — it just wasn't on the daemon's PATH — and the build told
/// the user to `pip install esptool`. The message must never say that
/// again, in either branch.
#[test]
fn esptool_spawn_failure_never_recommends_pip_install() {
    let provisioned = esptool_spawn_failure_message(Some(Path::new("/cache/esptool")), "ENOENT");
    let fallback = esptool_spawn_failure_message(None, "ENOENT");

    for msg in [&provisioned, &fallback] {
        assert!(!msg.contains("pip install"), "{msg}");
        assert!(msg.contains("FBUILD_ESPTOOL_PATH"), "{msg}");
        assert!(msg.contains("ENOENT"), "{msg}");
    }
}

/// The provisioned branch is a *different fault* from the PATH-fallback
/// branch and must not claim provisioning failed.
#[test]
fn esptool_spawn_failure_distinguishes_provisioned_from_fallback() {
    let provisioned = esptool_spawn_failure_message(Some(Path::new("/cache/esptool")), "boom");
    assert!(provisioned.contains("/cache/esptool"), "{provisioned}");
    assert!(
        !provisioned.contains("provisioning failed"),
        "{provisioned}"
    );

    let fallback = esptool_spawn_failure_message(None, "boom");
    assert!(fallback.contains("provisioning failed"), "{fallback}");
    assert!(fallback.contains("on PATH"), "{fallback}");
}

#[test]
fn test_f_flash_to_esptool_freq_all_mappings() {
    assert_eq!(f_flash_to_esptool_freq(Some("80000000L"), "40m"), "80m");
    assert_eq!(f_flash_to_esptool_freq(Some("60000000L"), "40m"), "60m");
    assert_eq!(f_flash_to_esptool_freq(Some("40000000L"), "80m"), "40m");
    assert_eq!(f_flash_to_esptool_freq(Some("30000000L"), "80m"), "30m");
    assert_eq!(f_flash_to_esptool_freq(Some("26000000L"), "80m"), "26m");
    assert_eq!(f_flash_to_esptool_freq(Some("20000000L"), "80m"), "20m");
    assert_eq!(f_flash_to_esptool_freq(Some("15000000L"), "80m"), "15m");
    // Invalid esptool frequency falls back to default
    assert_eq!(f_flash_to_esptool_freq(Some("99000000L"), "40m"), "40m");
    assert_eq!(f_flash_to_esptool_freq(Some("64000000L"), "48m"), "48m");
    // Non-numeric falls back to default
    assert_eq!(f_flash_to_esptool_freq(Some("unknown"), "40m"), "40m");
    // None falls back to default
    assert_eq!(f_flash_to_esptool_freq(None, "60m"), "60m");
}

/// ESP32-C2 only supports 60m, 30m, 20m, 15m flash frequencies (not 80m).
/// The board config specifies f_flash=60000000L, so the resolved frequency
/// must be "60m", not "80m".
#[test]
fn test_esp32c2_flash_freq_not_80m() {
    let config = get_mcu_config("esp32c2").unwrap();
    // Default must not be 80m — ESP32-C2 doesn't support it
    assert_ne!(
        config.default_flash_freq(),
        "80m",
        "ESP32-C2 does not support 80m flash frequency"
    );
    assert_eq!(config.default_flash_freq(), "60m");

    // Simulate what the orchestrator does: board has f_flash=60000000L
    let freq = f_flash_to_esptool_freq(Some("60000000L"), config.default_flash_freq());
    assert_eq!(freq, "60m");
}

/// ESP32-H2 board has f_flash=64000000L, but 64m is not a valid esptool frequency.
/// Must fall back to the MCU default of 48m.
#[test]
fn test_esp32h2_flash_freq_not_64m() {
    let config = get_mcu_config("esp32h2").unwrap();
    assert_eq!(config.default_flash_freq(), "48m");

    // Board has f_flash=64000000L → 64m is invalid → falls back to 48m
    let freq = f_flash_to_esptool_freq(Some("64000000L"), config.default_flash_freq());
    assert_eq!(freq, "48m");
}

/// The link runs under the C locale; see [`super::LINK_ENV`].
#[tokio::test]
async fn link_runs_the_linker_under_the_c_locale() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let recorded = tmp.path().join("lc_all");
    let fake_gcc = tmp.path().join("fake-gcc");
    // Staged and renamed into place: exec'ing a file another thread's fork
    // may still hold open for writing fails with ETXTBSY.
    let staging = tmp.path().join("fake-gcc.staging");
    std::fs::write(
        &staging,
        format!(
            "#!/bin/sh\nprintf '%s' \"$LC_ALL\" > '{}'\n",
            recorded.display()
        ),
    )
    .unwrap();
    fbuild_core::platform::fs::set_executable(&staging).unwrap();
    std::fs::rename(&staging, &fake_gcc).unwrap();
    let mut linker = test_linker("esp32s3");
    linker.gcc_path = fake_gcc.into();

    linker
        .link(&[], &[], &tmp.path().join("out"), &LinkExtraArgs::default())
        .await
        .unwrap();

    assert_eq!(std::fs::read_to_string(&recorded).unwrap(), "C");
}

/// The daemon does not run in the project, so a relative path in the project's
/// link flags only resolves when the linker does (FastLED/fbuild#2638).
#[tokio::test]
async fn link_runs_in_the_project_directory() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("custom.ld"), "").unwrap();
    let fake_gcc = tmp.path().join("fake-gcc");
    let staging = tmp.path().join("fake-gcc.staging");
    std::fs::write(&staging, "#!/bin/sh\ntest -f custom.ld\n").unwrap();
    fbuild_core::platform::fs::set_executable(&staging).unwrap();
    std::fs::rename(&staging, &fake_gcc).unwrap();
    let mut linker = test_linker("esp32s3");
    linker.gcc_path = fake_gcc.into();

    let extra = LinkExtraArgs {
        flags: vec!["-Tcustom.ld".to_string()],
        project_dir: project.clone(),
        ..Default::default()
    };
    let linked = linker.link(&[], &[], &project.join("out"), &extra).await;
    assert!(linked.is_ok(), "{linked:?}");
}

#[test]
fn a_full_volume_turns_the_link_failure_into_the_disk_message() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("platforms")).unwrap();
    let message =
        link_failure_in("ld: final link failed: No space left on device", dir.path()).to_string();
    assert!(message.contains("insufficient disk space"), "{message}");
    assert!(message.contains("ESP32 link failed"), "{message}");
    assert!(
        message.contains("FBUILD_MIN_DISK_BYTES=0"),
        "the way out must be named: {message}"
    );
}

#[test]
fn an_ordinary_link_error_keeps_its_original_text() {
    let dir = tempfile::tempdir().unwrap();
    let message = link_failure_in("undefined reference to `setup()'", dir.path()).to_string();
    assert!(message.contains("ESP32 link failed"), "{message}");
    assert!(message.contains("undefined reference"), "{message}");
    assert!(!message.contains("insufficient disk space"), "{message}");
}

#[test]
fn a_full_volume_turns_the_elf2image_failure_into_the_disk_message() {
    let dir = tempfile::tempdir().unwrap();
    let message = convert_failure_in(
        1,
        "A fatal error occurred: could not write: ENOSPC",
        "",
        dir.path(),
    )
    .to_string();
    assert!(message.contains("insufficient disk space"), "{message}");
    assert!(message.contains("esptool elf2image failed"), "{message}");
    assert!(
        !message.contains("exit=1"),
        "the disk message replaces the raw text: {message}"
    );
}

#[test]
fn an_ordinary_elf2image_error_keeps_its_original_text() {
    let dir = tempfile::tempdir().unwrap();
    let message = convert_failure_in(
        2,
        "A fatal error occurred: invalid chip",
        "stdout line",
        dir.path(),
    )
    .to_string();
    assert!(
        message.contains("esptool elf2image failed (exit=2)"),
        "{message}"
    );
    assert!(message.contains("invalid chip"), "{message}");
    assert!(!message.contains("insufficient disk space"), "{message}");
}

// ---------------------------------------------------------------------------
// Cross-project `elf2image` reuse (FastLED/fbuild#1894)
// ---------------------------------------------------------------------------

use crate::esp32::firmware_bin_cache;

fn linker_with_bin_cache(root: &Path) -> Esp32Linker {
    let mut linker = test_linker("esp32s3");
    linker.link_output_cache_dir = Some(NormalizedPath::new(root));
    // A converter that cannot possibly run: any spawn is a hard error, so a
    // green `convert_firmware` on the reuse path proves esptool never ran.
    linker.esptool_bin = Some(NormalizedPath::new("/nonexistent/esptool-elf2image"));
    linker
}

/// The image is reused across directories, so its key must ignore the path and
/// follow exactly the inputs that change the bytes.
#[test]
fn firmware_bin_key_ignores_path_and_follows_inputs() {
    let first = tempfile::TempDir::new().unwrap();
    let second = tempfile::TempDir::new().unwrap();
    let elf_a = first.path().join("firmware.elf");
    let elf_b = second.path().join("firmware.elf");
    std::fs::write(&elf_a, b"elf-bytes").unwrap();
    std::fs::write(&elf_b, b"elf-bytes").unwrap();

    let identity = ["chip=esp32s3", "mode=qio"];
    let key_a = firmware_bin_cache::content_key(&elf_a, &identity).unwrap();
    let key_b = firmware_bin_cache::content_key(&elf_b, &identity).unwrap();
    assert_eq!(
        key_a, key_b,
        "same bytes in another directory must share a key"
    );

    std::fs::write(&elf_b, b"elf-bytez").unwrap();
    let key_changed_elf = firmware_bin_cache::content_key(&elf_b, &identity).unwrap();
    assert_ne!(
        key_a, key_changed_elf,
        "different ELF bytes must not share a key"
    );

    let other_identity = ["chip=esp32s3", "mode=dio"];
    let key_changed_flash = firmware_bin_cache::content_key(&elf_a, &other_identity).unwrap();
    assert_ne!(
        key_a, key_changed_flash,
        "different flash parameters must not share a key"
    );

    assert!(
        firmware_bin_cache::content_key(&second.path().join("absent.elf"), &identity).is_none(),
        "an unreadable ELF is a miss, never a panic"
    );
}

#[test]
fn firmware_bin_round_trip_across_directories() {
    let cache = tempfile::TempDir::new().unwrap();
    let built = tempfile::TempDir::new().unwrap();
    let fresh = tempfile::TempDir::new().unwrap();

    let image = built.path().join("firmware.bin");
    std::fs::write(&image, b"converted-image").unwrap();
    firmware_bin_cache::store(cache.path(), "deadbeef", &image);

    let dest = fresh.path().join("firmware.bin");
    assert!(
        firmware_bin_cache::restore(cache.path(), "deadbeef", &dest),
        "a stored image must restore into another directory"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"converted-image");

    let missing = fresh.path().join("missing.bin");
    assert!(
        !firmware_bin_cache::restore(cache.path(), "cafebabe", &missing),
        "an unknown key is a miss"
    );
    assert!(!missing.exists(), "a miss must not create the destination");
}

#[test]
fn firmware_bin_prune_keeps_the_newest_images() {
    let cache = tempfile::TempDir::new().unwrap();
    for key in ["older", "newest"] {
        let source = cache.path().join(format!("{key}-source"));
        std::fs::write(&source, vec![0u8; 10]).unwrap();
        firmware_bin_cache::store(cache.path(), key, &source);
        std::fs::remove_file(&source).unwrap();
        // Distinct mtimes decide the eviction order. A 30 ms step is far above
        // the timestamp granularity of every filesystem CI runs on.
        std::thread::sleep(std::time::Duration::from_millis(30));
    }

    firmware_bin_cache::prune_to(cache.path(), 10);
    assert!(
        !cache.path().join("older.bin").exists(),
        "the oldest image must be evicted first"
    );
    assert!(
        cache.path().join("newest.bin").exists(),
        "the newest image must survive the prune"
    );
}

/// The whole point: a fresh directory whose ELF came from the link cache must
/// not spawn esptool at all, and must still produce the cached bytes.
#[tokio::test]
async fn converted_firmware_is_reused_without_running_esptool() {
    let cache = tempfile::TempDir::new().unwrap();
    let out = tempfile::TempDir::new().unwrap();
    let linker = linker_with_bin_cache(cache.path());
    let flash_size = linker.flash_size();

    let elf = out.path().join("firmware.elf");
    std::fs::write(&elf, b"elf-payload").unwrap();
    let (root, key) = linker.firmware_bin_entry(&elf, &flash_size).unwrap();
    let prebuilt = cache.path().join("prebuilt.bin");
    std::fs::write(&prebuilt, b"image-from-a-previous-project").unwrap();
    firmware_bin_cache::store(root.as_path(), &key, &prebuilt);

    let converted = linker.convert_firmware(&elf, out.path()).await.unwrap();
    assert_eq!(
        std::fs::read(&converted).unwrap(),
        b"image-from-a-previous-project",
        "the cached image must be what the build ships"
    );

    // The restore also records the per-project cache, so the next build in
    // this directory never even consults the shared cache.
    let local = out.path().join(".firmware_bin_cache.json");
    assert!(local.exists(), "a restore must record the local bin cache");
    let again = linker.convert_firmware(&elf, out.path()).await.unwrap();
    assert_eq!(
        std::fs::read(&again).unwrap(),
        b"image-from-a-previous-project"
    );
}

/// FastLED/fbuild#2013: a per-project report written by the old classifier
/// (version = `BUILD_FINGERPRINT_VERSION`, which counted `.dram0.dummy`) must
/// not be served for an unchanged ELF after an upgrade.
#[test]
fn size_cache_from_older_classifier_is_ignored() {
    let out = tempfile::TempDir::new().unwrap();
    let linker = test_linker("esp32s3");
    let elf = out.path().join("firmware.elf");
    std::fs::write(&elf, b"elf-payload").unwrap();
    let stale = SizeArtifactCache {
        version: BUILD_FINGERPRINT_VERSION,
        elf_stamp: FileStamp::from_path(&elf).unwrap(),
        size_info: SizeInfo {
            text: 1,
            data: 2,
            bss: 3,
            total_flash: 3,
            total_ram: 5,
            max_flash: None,
            max_ram: None,
            ram_warning: None,
        },
    };
    save_json(&linker.size_cache_path(out.path()), &stale).unwrap();
    assert!(linker.load_cached_size(&elf).is_none());

    linker.save_size_cache(&elf, &stale.size_info);
    let fresh = linker.load_cached_size(&elf).unwrap();
    assert_eq!((fresh.total_flash, fresh.total_ram), (3, 5));
}

/// A linker wired to the host's real RISC-V toolchain, with the SDK link flags
/// a framework would hand it.
fn linker_with_real_gcc(mcu: &str, gcc: NormalizedPath, sdk_ld_flags: Vec<String>) -> Esp32Linker {
    let config = get_mcu_config(mcu).unwrap();
    Esp32Linker::new(
        gcc,
        NormalizedPath::new("/usr/bin/ar"),
        NormalizedPath::new("/usr/bin/objcopy"),
        NormalizedPath::new("/usr/bin/size"),
        config,
        sdk_ld_flags,
        Vec::new(),
        LinkerScripts::from_raw_flags(&[]),
        BuildProfile::Release,
        None,
        "80m",
        Some(3145728),
        Some(327680),
        None,
        false,
    )
}

fn run_tool(argv: &[String], purpose: &str) {
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let output = run_command_blocking(&refs, None, None, Some(Duration::from_secs(120)))
        .unwrap_or_else(|error| panic!("{purpose} did not run: {error}"));
    assert!(output.success(), "{purpose} failed: {}", output.stderr);
}

/// End-to-end gate for FastLED/fbuild#2264: what a C6 build links must be the
/// chip's own soft-float libraries, so the linked ELF's own `Tag_RISCV_arch`
/// names no F/D extension. The reporter's 14.x-era flags still select the
/// default F/D multilib on a 15.x toolchain, which is the RED half.
#[test]
fn c6_link_merges_only_soft_float_libraries() {
    let Some(gcc) = crate::esp32::riscv_multilib::cached_riscv_gcc() else {
        eprintln!("skipped: no riscv32-esp-elf toolchain in the fbuild cache");
        return;
    };
    let work = NormalizedPath::new(std::env::temp_dir()).join(format!(
        "fbuild-c6-elf-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("t")
    ));
    std::fs::create_dir_all(work.as_path()).expect("scratch dir");
    let source = work.join("soft_float.c");
    std::fs::write(
        source.as_path(),
        "#include <math.h>\n\
         float f(float x) { return sinf(x) + cosf(x * 0.5f); }\n\
         void _start(void) { volatile float y = f(0.5f); (void)y; for (;;) {} }\n",
    )
    .unwrap();
    let object = work.join("soft_float.o");
    let compile_argv = vec![
        gcc.to_string_lossy().to_string(),
        "-march=rv32imac_zicsr_zifencei".to_string(),
        "-mabi=ilp32".to_string(),
        "-O2".to_string(),
        "-c".to_string(),
        source.to_string_lossy().to_string(),
        "-o".to_string(),
        object.to_string_lossy().to_string(),
    ];
    run_tool(&compile_argv, "object compile");

    // The flags the reporter's framework supplies: the 14.x-era `-march`.
    let reported = vec![
        "-nostartfiles".to_string(),
        "-march=rv32imac_zicsr_zifencei".to_string(),
        "-fno-rtti".to_string(),
    ];
    let gated = linker_with_real_gcc("esp32c6", gcc.clone(), reported.clone()).linker_flags();

    let mut linked = Vec::new();
    for (name, flags) in [("raw", &reported), ("gated", &gated)] {
        let elf = work.join(format!("{name}.elf"));
        let mut argv = vec![gcc.to_string_lossy().to_string()];
        argv.extend(flags.iter().cloned());
        argv.extend([
            "-o".to_string(),
            elf.to_string_lossy().to_string(),
            object.to_string_lossy().to_string(),
            "-lm".to_string(),
        ]);
        run_tool(&argv, "link");
        linked.push((name, elf));
    }

    let raw_arch =
        crate::esp32::riscv_multilib::elf_riscv_arch(&linked[0].1).expect("raw ELF arch");
    let gated_arch =
        crate::esp32::riscv_multilib::elf_riscv_arch(&linked[1].1).expect("gated ELF arch");
    let march = |flags: &[String]| -> Option<String> {
        flags
            .iter()
            .find_map(|flag| flag.strip_prefix("-march=").map(str::to_string))
    };
    if march(&gated) == march(&reported) {
        // A 14.x toolchain ships the plain `-march` as a real multilib, so the
        // gate has nothing to correct and nothing can be distinguished here.
        eprintln!("skipped: this toolchain already links a soft-float multilib ({raw_arch})");
        let _ = std::fs::remove_dir_all(work.as_path());
        return;
    }
    assert!(
        raw_arch.contains("f2p2") && raw_arch.contains("d2p2"),
        "the reporter's flags must select the default F/D libraries, got {raw_arch}"
    );
    assert!(
        !gated_arch.contains("f2p2") && !gated_arch.contains("d2p2"),
        "the gated link must carry no F/D extension, got {gated_arch}"
    );
    let _ = std::fs::remove_dir_all(work.as_path());
}

/// FastLED/fbuild#2656: `--bloat-analysis` keeps an over-budget ELF, which
/// needs `-Wl,--noinhibit-exec` on this platform's argv too — it used to be
/// pushed by the generic ARM linker alone.
#[test]
fn bloat_analysis_appends_noinhibit_exec_flag() {
    let linker = test_linker("esp32c6");
    let args = linker.link_command(
        &[],
        &[],
        Path::new("out"),
        &LinkExtraArgs {
            bloat_analysis: true,
            ..Default::default()
        },
    );
    assert!(
        args.iter().any(|arg| arg == crate::linker::NOINHIBIT_EXEC),
        "{args:?}"
    );
    let args = linker.link_command(&[], &[], Path::new("out"), &LinkExtraArgs::default());
    assert!(
        !args.iter().any(|arg| arg == crate::linker::NOINHIBIT_EXEC),
        "{args:?}"
    );
}

#[test]
fn deduplicates_repeated_libs_inside_start_group() {
    let mut linker = test_linker("esp32c6");
    linker.sdk_lib_flags = vec![
        "-lphy".to_string(),
        "-lnet80211".to_string(),
        "-lphy".to_string(),
        "-lnet80211".to_string(),
        "-lstdc++".to_string(),
    ];
    let args = linker.link_command(
        &[],
        &[],
        Path::new("out"),
        &LinkExtraArgs {
            libs: vec!["-lphy".to_string(), "-lcustom".to_string()],
            ..Default::default()
        },
    );
    let group_start = args.iter().position(|a| a == "-Wl,--start-group").unwrap();
    let group_end = args.iter().position(|a| a == "-Wl,--end-group").unwrap();
    let group_libs: Vec<&str> = args[group_start + 1..group_end]
        .iter()
        .filter(|a| a.starts_with("-l"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        group_libs,
        vec!["-lphy", "-lnet80211", "-lstdc++", "-lcustom"]
    );
}

#[test]
fn quick_profile_adds_no_relax_only_for_riscv() {
    let mut c6_quick = test_linker("esp32c6");
    c6_quick.profile = BuildProfile::Quick;
    let c6_quick_args =
        c6_quick.link_command(&[], &[], Path::new("out"), &LinkExtraArgs::default());
    assert!(
        c6_quick_args.iter().any(|a| a == "-Wl,--no-relax"),
        "RISC-V quick build should pass -Wl,--no-relax: {c6_quick_args:?}"
    );

    let c6_release = test_linker("esp32c6");
    let c6_release_args =
        c6_release.link_command(&[], &[], Path::new("out"), &LinkExtraArgs::default());
    assert!(
        !c6_release_args.iter().any(|a| a == "-Wl,--no-relax"),
        "RISC-V release build must not pass -Wl,--no-relax: {c6_release_args:?}"
    );

    let mut s3_quick = test_linker("esp32s3");
    s3_quick.profile = BuildProfile::Quick;
    let s3_quick_args =
        s3_quick.link_command(&[], &[], Path::new("out"), &LinkExtraArgs::default());
    assert!(
        !s3_quick_args.iter().any(|a| a == "-Wl,--no-relax"),
        "Xtensa quick build must not pass -Wl,--no-relax: {s3_quick_args:?}"
    );
}
