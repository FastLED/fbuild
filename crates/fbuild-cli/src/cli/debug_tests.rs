//! Unit tests for `cli::debug` and its gdb-resolution ladder.
//!
//! Split into a sibling file (not an inline `mod tests`) so the module
//! itself stays inside the LOC gate's per-file budget; `#[path]` in
//! `debug.rs` keeps it in the same module scope.

use super::*;

/// Fixture ELF path, built from the canonical segments so it cannot
/// drift from the layout the resolver actually walks
/// (FastLED/fbuild#1349).
fn fixture_elf_path() -> String {
    format!(
        "/proj/{}/{}/esp32dev/release/firmware.elf",
        fbuild_paths::FBUILD_DIR_NAME,
        fbuild_paths::BUILD_DIR_NAME
    )
}

// ---------- capability matrix ----------

#[test]
fn esp32_family_gets_native_gdbstub() {
    assert_eq!(
        debug_support_for_platform(Platform::Espressif32),
        DebugSupport::NativeGdbStub
    );
}

#[test]
fn ch32v_gets_injected_planned() {
    assert_eq!(
        debug_support_for_platform(Platform::Ch32v),
        DebugSupport::Injected
    );
}

#[test]
fn avr_family_gets_unsupported() {
    assert_eq!(
        debug_support_for_platform(Platform::AtmelAvr),
        DebugSupport::Unsupported
    );
    assert_eq!(
        debug_support_for_platform(Platform::AtmelMegaAvr),
        DebugSupport::Unsupported
    );
}

#[test]
fn unevaluated_platforms_default_unsupported() {
    for p in [
        Platform::Ststm32,
        Platform::Teensy,
        Platform::NordicNrf52,
        Platform::RaspberryPi,
    ] {
        assert_eq!(debug_support_for_platform(p), DebugSupport::Unsupported);
    }
}

#[test]
fn ch32v_message_mentions_planned_and_issue_link_and_soundwave() {
    let msg = debug_support_message(Platform::Ch32v, "ch32v203c8t6", DebugSupport::Injected);
    assert!(msg.contains("planned"));
    assert!(msg.contains("ch32v203c8t6"));
    assert!(msg.contains("soundwave#38"));
    assert!(msg.contains(ISSUE_URL));
}

#[test]
fn avr_message_explains_no_trap_architecture() {
    let msg = debug_support_message(Platform::AtmelAvr, "atmega328p", DebugSupport::Unsupported);
    assert!(msg.contains("atmega328p"));
    assert!(msg.contains("no trap architecture"));
    assert!(msg.contains(ISSUE_URL));
}

#[test]
fn generic_unsupported_message_names_target() {
    let msg = debug_support_message(Platform::Ststm32, "stm32f103c8", DebugSupport::Unsupported);
    assert!(msg.contains("stm32f103c8"));
    assert!(msg.contains(ISSUE_URL));
}

// ---------- gdbstub readiness note ----------

#[test]
fn readiness_note_reports_enabled() {
    let summary = SdkConfigSummary {
        panic_gdbstub: true,
        ..Default::default()
    };
    let note = gdbstub_readiness_note(&summary);
    assert!(note.contains("ENABLED"));
}

#[test]
fn readiness_note_reports_disabled_with_guidance() {
    let summary = SdkConfigSummary::default();
    let note = gdbstub_readiness_note(&summary);
    assert!(note.contains("NOT enabled"));
    assert!(note.contains("CONFIG_ESP_SYSTEM_PANIC_GDBSTUB"));
    assert!(note.contains("docs/sdkconfig.md"));
}

// ---------- honesty of the measured 2026-11-30 claims ----------
// An ESP32-C6 run (FastLED/fbuild#1144) proved two of this module's
// user-facing claims false: fbuild's own downloaded ESP32 toolchain
// contains no gdb at all (33 binaries, zero gdb), and
// `-D CONFIG_ESP_SYSTEM_PANIC_GDBSTUB=1` in build_flags is inert
// (identical firmware byte size, abort still panic=print). The
// messages below must not repeat them.

#[test]
fn gdb_not_found_message_names_a_separate_package_not_a_toolchain_claim() {
    let names = gdb_candidate_names("riscv32-esp-elf-");
    let msg = gdb_not_found_message("riscv32-esp-elf-", &names);
    // Names what was searched, so the user can check by hand.
    assert!(msg.contains("riscv32-esp-elf-gdb"));
    // The measured install path: gdb is its own Espressif package.
    assert!(msg.contains("separate"));
    assert!(msg.contains("esp-elf-gdb"));
    // The retracted claim must not come back.
    assert!(
        !msg.contains("ships gdb alongside gcc"),
        "message repeats the retracted \"ships gdb alongside gcc\" claim: {msg}"
    );
}

#[test]
fn gdb_not_found_message_names_the_host_fallback_and_its_probe() {
    let names = gdb_candidate_names("riscv32-esp-elf-");
    let msg = gdb_not_found_message("riscv32-esp-elf-", &names);
    // The third rung is stated with the exact thing it must prove.
    assert!(msg.contains("host gdb"), "msg: {msg}");
    assert!(msg.contains("set architecture riscv:rv32"), "msg: {msg}");
}

#[test]
fn host_fallback_hint_refuses_to_invent_an_architecture() {
    let hint = host_fallback_hint("arm-none-eabi-");
    assert!(hint.contains("No host-gdb fallback"), "hint: {hint}");
    assert!(!hint.contains("set architecture"), "hint: {hint}");
}

#[test]
fn host_fallback_origin_never_claims_a_validated_attach() {
    let text = GdbOrigin::HostFallback.describe();
    assert!(text.contains("unvalidated"), "text: {text}");
    assert!(!text.contains("validated debugging"), "text: {text}");
    assert_ne!(text, GdbOrigin::BuildToolchain.describe());
}

#[test]
fn readiness_note_disabled_does_not_offer_the_inert_build_flags_shortcut() {
    let note = gdbstub_readiness_note(&SdkConfigSummary::default());
    assert!(note.contains("NOT enabled"));
    assert!(note.contains("CONFIG_ESP_SYSTEM_PANIC_GDBSTUB"));
    // Names the real reason it cannot be flipped from platformio.ini.
    assert!(note.contains("libesp_system.a"));
    assert!(note.contains("docs/sdkconfig.md"));
    // The retracted remedy: "to make panics themselves stop in gdb, add
    // build_flags = -D ..." was measured inert, so it is gone.
    assert!(
        !note.contains("to make panics themselves stop in gdb"),
        "note still offers the inert build_flags shortcut: {note}"
    );
}

#[test]
fn readiness_note_disabled_marks_live_break_as_unvalidated() {
    // 2026-11-30 ESP32-C6: host gdb's `target remote` got only console
    // text, no stub handshake. The note must not promise a live break.
    let note = gdbstub_readiness_note(&SdkConfigSummary::default());
    assert!(note.contains("unvalidated"), "note: {note}");
    assert!(!note.contains("gdb can still"), "note: {note}");
}

// ---------- gdb path derivation ----------

#[test]
fn derive_gdb_path_swaps_gcc_suffix() {
    let gcc = Path::new("/opt/toolchain/bin/xtensa-esp32-elf-gcc");
    assert_eq!(
        derive_gdb_path(gcc),
        NormalizedPath::from("/opt/toolchain/bin/xtensa-esp32-elf-gdb")
    );
}

#[test]
fn derive_gdb_path_preserves_windows_exe_extension() {
    let gcc = Path::new(r"C:\toolchain\bin\riscv32-esp-elf-gcc.exe");
    assert_eq!(
        derive_gdb_path(gcc),
        NormalizedPath::from(r"C:\toolchain\bin\riscv32-esp-elf-gdb.exe")
    );
}

#[test]
fn gdb_candidate_names_riscv() {
    let names = gdb_candidate_names("riscv32-esp-elf-");
    assert!(names.contains(&"riscv32-esp-elf-gdb".to_string()));
}

#[test]
fn gdb_candidate_names_xtensa_includes_generic_fallback() {
    let names = gdb_candidate_names("xtensa-esp32s3-elf-");
    assert!(names.contains(&"xtensa-esp32s3-elf-gdb".to_string()));
    assert!(names.contains(&"xtensa-esp32-elf-gdb".to_string()));
}

// ---------- gdb binary resolution over a fake toolchain dir ----------

#[test]
fn find_gdb_in_dirs_finds_first_match() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = NormalizedPath::from(tmp.path().join("toolchain").join("bin"));
    std::fs::create_dir_all(&bin_dir).unwrap();
    let gdb_name = exe_name("xtensa-esp32-elf-gdb");
    std::fs::write(bin_dir.join(&gdb_name), b"").unwrap();

    let found = find_gdb_in_dirs(
        std::slice::from_ref(&bin_dir),
        &gdb_candidate_names("xtensa-esp32-elf-"),
    );
    assert_eq!(found, Some(bin_dir.join(gdb_name)));
}

#[test]
fn find_gdb_in_dirs_returns_none_when_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = NormalizedPath::from(tmp.path().join("empty-bin"));
    std::fs::create_dir_all(&bin_dir).unwrap();
    let found = find_gdb_in_dirs(&[bin_dir], &gdb_candidate_names("riscv32-esp-elf-"));
    assert_eq!(found, None);
}

#[test]
fn find_gdb_in_dirs_searches_dirs_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_a = NormalizedPath::from(tmp.path().join("a"));
    let dir_b = NormalizedPath::from(tmp.path().join("b"));
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let names = gdb_candidate_names("riscv32-esp-elf-");
    std::fs::write(dir_b.join(exe_name(&names[0])), b"").unwrap();

    let found = find_gdb_in_dirs(&[dir_a.clone(), dir_b.clone()], &names);
    assert_eq!(found, Some(dir_b.join(exe_name(&names[0]))));
}

// ---------- the three-rung resolution ladder, end to end ----------

/// Writes an executable `gdb` shell script into `dir` (POSIX only —
/// callers skip on Windows) and returns its path.
fn write_fake_gdb(dir: &NormalizedPath, body: &str) -> NormalizedPath {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(fbuild_core::platform::executable::native_name("gdb"));
    std::fs::write(&path, body).unwrap();
    fbuild_core::platform::fs::set_executable(path.as_path()).unwrap();
    path
}

const FAKE_GDB_ACCEPTS_RISCV: &str = "#!/bin/sh\n\
     printf 'The target architecture is set to \"%s\".\\n' riscv:rv32\n";

#[test]
fn resolve_gdb_path_falls_back_to_a_verified_host_gdb() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = NormalizedPath::from(tmp.path().join("bin"));
    let gdb = write_fake_gdb(&dir, FAKE_GDB_ACCEPTS_RISCV);
    let elf = tmp.path().join("proj").join("firmware.elf");

    let resolved = resolve_gdb_path_in(&elf, "riscv32-esp-elf-", std::slice::from_ref(&dir))
        .expect("a verified host gdb is the third rung");
    assert_eq!(resolved.path, gdb);
    assert_eq!(resolved.origin, GdbOrigin::HostFallback);
}

#[test]
fn resolve_gdb_path_refuses_an_unproven_host_gdb() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = NormalizedPath::from(tmp.path().join("bin"));
    // Real gdb's rejection text, which it prints while still exiting 0.
    write_fake_gdb(&dir, "#!/bin/sh\necho 'Undefined item: \"riscv:rv32\".'\n");
    let elf = tmp.path().join("proj").join("firmware.elf");

    let err = resolve_gdb_path_in(&elf, "riscv32-esp-elf-", &[dir])
        .expect_err("an unproven host gdb must not be used");
    let msg = err.to_string();
    assert!(msg.contains("host gdb"), "msg: {msg}");
    assert!(msg.contains("set architecture riscv:rv32"), "msg: {msg}");
}

#[test]
fn resolve_gdb_path_prefers_a_toolchain_named_binary_and_skips_the_probe() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = NormalizedPath::from(tmp.path().join("bin"));
    std::fs::create_dir_all(&dir).unwrap();
    let prefixed = dir.join(fbuild_core::platform::executable::native_name(
        "riscv32-esp-elf-gdb",
    ));
    std::fs::write(&prefixed, b"").unwrap();
    // If the host rung were reached this script would run and leave a
    // marker; the rung order says it must not.
    let marker = tmp.path().join("host-probe-ran");
    let script = format!(
        "#!/bin/sh\ntouch '{}'\necho 'The target architecture is set to \"riscv:rv32\".'\n",
        marker.display()
    );
    write_fake_gdb(&dir, &script);
    let elf = tmp.path().join("proj").join("firmware.elf");

    let resolved =
        resolve_gdb_path_in(&elf, "riscv32-esp-elf-", &[dir]).expect("prefixed gdb exists");
    assert_eq!(resolved.path, prefixed);
    assert_eq!(resolved.origin, GdbOrigin::Path);
    assert!(
        !marker.exists(),
        "the host-gdb probe ran even though a toolchain-named gdb resolved first"
    );
}

// ---------- gdb argv construction ----------

#[test]
fn build_gdb_argv_orders_baud_before_target_remote() {
    let elf_path = fixture_elf_path();
    let elf = Path::new(&elf_path);
    let argv = build_gdb_argv(elf, "COM5", 115_200);
    assert_eq!(
        argv,
        vec![
            "-ex".to_string(),
            "set serial baud 115200".to_string(),
            "-ex".to_string(),
            "target remote COM5".to_string(),
            fixture_elf_path(),
        ]
    );
}

#[test]
fn windows_gdb_serial_target_leaves_unix_paths_alone() {
    assert_eq!(windows_gdb_serial_target("/dev/ttyUSB0"), "/dev/ttyUSB0");
}

#[test]
fn windows_gdb_serial_target_branches_on_the_host_os_facade() {
    if fbuild_core::platform::host::is_windows() {
        // COM5 works bare on Windows but the \\.\ escape hatch is
        // accepted for any COM name, so prefixing is always safe.
        assert_eq!(windows_gdb_serial_target("COM5"), r"\\.\COM5");
        // Already prefixed — idempotent.
        assert_eq!(windows_gdb_serial_target(r"\\.\COM5"), r"\\.\COM5");
    } else {
        // No-op off Windows: gdb opens POSIX devnodes verbatim.
        assert_eq!(windows_gdb_serial_target("COM5"), "COM5");
        assert_eq!(windows_gdb_serial_target(r"\\.\COM5"), r"\\.\COM5");
    }
}

// ---------- ELF resolution against a tempdir fixture ----------

#[test]
fn resolve_debug_elf_finds_loose_elf_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("firmware.elf"), b"\x7fELF").unwrap();
    let resolved = resolve_debug_elf(tmp.path()).unwrap();
    assert_eq!(
        resolved,
        NormalizedPath::from(tmp.path().join("firmware.elf"))
    );
}

#[test]
fn resolve_debug_elf_errors_with_actionable_message_when_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let err = resolve_debug_elf(tmp.path()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("--no-flash") || msg.contains("fbuild build"));
}

// ---------- env/platform/mcu resolution ----------

#[test]
fn resolve_debug_target_reads_platform_and_mcu() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("platformio.ini"),
        "[env:esp32dev]\nplatform = espressif32\nboard = esp32dev\n",
    )
    .unwrap();
    let target = resolve_debug_target(tmp.path(), Some("esp32dev")).unwrap();
    assert_eq!(target.env_name, "esp32dev");
    assert_eq!(target.platform, Platform::Espressif32);
    assert_eq!(target.mcu, "esp32");
}

#[test]
fn resolve_debug_target_errors_on_unknown_env() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("platformio.ini"),
        "[env:esp32dev]\nplatform = espressif32\nboard = esp32dev\n",
    )
    .unwrap();
    assert!(resolve_debug_target(tmp.path(), Some("nope")).is_err());
}

// ---------- CLI shape ----------
// See crate-level `cli::tests` for `Cli::try_parse_from` coverage of
// `Commands::Debug` (project_dir/environment/no_flash/port wiring).

// ---------- port discovery (FastLED/fbuild#1144) ----------
//
// The selection *rules* are tested in `fbuild_serial::port_selector`; these
// tests pin the WIRING — that `fbuild debug` goes through that selector and
// therefore inherits its behaviour, including the two defects it fixes: a
// bridge-only board must be selectable, and `--port` in the `ser=` form must
// resolve against the live enumeration before the health/exclusivity rules.

fn debug_port(
    name: &str,
    vid: u16,
    pid: u16,
    serial: Option<&str>,
    health: fbuild_serial::ports::PortHealth,
) -> fbuild_serial::ports::DetectedPort {
    fbuild_serial::ports::DetectedPort {
        info: serialport::SerialPortInfo {
            port_name: name.to_string(),
            port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid,
                pid,
                serial_number: serial.map(str::to_string),
                manufacturer: None,
                product: None,
                interface: None,
            }),
        },
        health,
        instance_id: None,
        parent_instance_id: None,
        ancestor_instance_ids: Vec::new(),
        location_paths: Vec::new(),
    }
}

#[test]
fn debug_port_discovery_selects_a_bridge_only_board() {
    // A CH340-style USB-UART bridge: `is_cdc == false` on the daemon's
    // classification. The pre-#1144 code filtered to CDC-ACM endpoints and
    // reported "no serial devices found" for exactly this board, although
    // gdb's `target remote` opens a bridge node the same way.
    let ports = [debug_port(
        "/dev/ttyUSB0",
        0x1a86,
        0x7523,
        Some("BRIDGE01"),
        fbuild_serial::ports::PortHealth::Unknown,
    )];
    assert_eq!(resolve_debug_port(&ports, None).unwrap(), "/dev/ttyUSB0");
}

fn plain_uart(name: &str) -> fbuild_serial::ports::DetectedPort {
    fbuild_serial::ports::DetectedPort::unknown(serialport::SerialPortInfo {
        port_name: name.to_string(),
        port_type: serialport::SerialPortType::Unknown,
    })
}

#[test]
fn debug_port_discovery_ignores_motherboard_uarts() {
    // Measured 2026-12-01 on the steward host: /dev/ttyS0..3 are always
    // enumerated, and counting them made auto-selection unusable with a
    // single board attached.
    let ports = [
        plain_uart("/dev/ttyS0"),
        plain_uart("/dev/ttyS1"),
        plain_uart("/dev/ttyS2"),
        plain_uart("/dev/ttyS3"),
        debug_port(
            "/dev/ttyACM1",
            0x303a,
            0x1001,
            Some("8C:BF:EA:CF:87:B4"),
            fbuild_serial::ports::PortHealth::Unknown,
        ),
    ];
    assert_eq!(resolve_debug_port(&ports, None).unwrap(), "/dev/ttyACM1");
}

#[test]
fn debug_port_discovery_lists_both_candidates_with_serial_hints() {
    let ports = [
        debug_port(
            "/dev/ttyACM1",
            0x303a,
            0x1001,
            Some("8C:BF:EA:CF:87:B4"),
            fbuild_serial::ports::PortHealth::Unknown,
        ),
        debug_port(
            "/dev/ttyUSB0",
            0x1a86,
            0x7523,
            Some("BRIDGE01"),
            fbuild_serial::ports::PortHealth::Unknown,
        ),
    ];
    let err = resolve_debug_port(&ports, None).unwrap_err().to_string();
    assert!(
        err.contains("/dev/ttyACM1 (ser=8C:BF:EA:CF:87:B4)"),
        "{err}"
    );
    assert!(err.contains("/dev/ttyUSB0 (ser=BRIDGE01)"), "{err}");
    assert!(err.contains("--port"), "{err}");
}

#[test]
fn debug_port_discovery_honours_an_explicit_port() {
    let ports = [debug_port(
        "/dev/ttyACM1",
        0x303a,
        0x1001,
        Some("8C:BF:EA:CF:87:B4"),
        fbuild_serial::ports::PortHealth::Unknown,
    )];
    assert_eq!(
        resolve_debug_port(&ports, Some("/dev/ttyACM9".to_string())).unwrap(),
        "/dev/ttyACM9"
    );
}

#[test]
fn debug_port_discovery_refuses_an_unhealthy_endpoint() {
    let phantom = fbuild_serial::ports::PortHealth::Phantom {
        problem_code: Some(45),
        status: Some(0),
    };
    let ports = [debug_port("COM12", 0x1a86, 0x7523, None, phantom)];
    let auto = resolve_debug_port(&ports, None).unwrap_err().to_string();
    assert!(auto.contains("no selectable serial ports"), "{auto}");
    let explicit = resolve_debug_port(&ports, Some("COM12".to_string()))
        .unwrap_err()
        .to_string();
    assert!(explicit.contains("refusing to debug COM12"), "{explicit}");
}

#[test]
fn debug_port_discovery_says_what_to_do_with_nothing_attached() {
    let err = resolve_debug_port(&[], None).unwrap_err().to_string();
    assert!(err.contains("no serial ports detected"), "{err}");
    assert!(err.contains("--port"), "{err}");
}
