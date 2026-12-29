//! `fbuild symbols --max-image-flash` / `--max-image-ram`: the CI size gate.
//!
//! The unit tests in `cli/bloat_budget.rs` prove the comparison; this proves the
//! WIRING — that a budget under the measured image really does exit non-zero and
//! that the boundary passes, through the real binary (FastLED/fbuild#2661).

use std::process::{Command, Output};

use serde_json::Value;

/// Decompress one of the analyzer's real firmware fixtures, so the measured
/// `image_flash` / `static_ram` come from actual ELF section headers.
fn firmware(tmp: &tempfile::TempDir) -> String {
    let compressed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let bytes = std::fs::read(&compressed).expect("fixture is in the tree");
    let elf = zstd::stream::decode_all(&bytes[..]).expect("fixture decompresses");
    let path = tmp.path().join("firmware.elf");
    std::fs::write(&path, elf).expect("write elf");
    path.to_string_lossy().into_owned()
}

/// Run `fbuild symbols <elf> …`, keeping stdout, stderr and the exit code apart.
fn run(args: &[&str]) -> Output {
    // allow-direct-spawn: CLI test driver checks the exit status the gate sets.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(args)
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

/// The report's own measurements, so the budgets below are derived from the
/// binary under test rather than hard-coded per fixture.
fn measured(elf: &str, json: &str) -> (u64, u64) {
    let output = run(&["symbols", elf, "--json", json, "--no-graph"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_str(&std::fs::read_to_string(json).expect("report written"))
            .expect("report is JSON");
    let flash = report["image_flash"]
        .as_u64()
        .expect("section headers readable");
    assert!(flash > 0, "the fixture has programmed bytes to gate on");
    let ram = report["static_ram"].as_u64().unwrap_or_default();
    (flash, ram)
}

#[test]
fn a_budget_at_the_measurement_passes_and_one_byte_less_fails() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);
    let json = tmp
        .path()
        .join("report.json")
        .to_string_lossy()
        .into_owned();
    let (flash, _ram) = measured(&elf, &json);

    let at_budget = flash.to_string();
    let ok = run(&[
        "symbols",
        &elf,
        "--max-image-flash",
        &at_budget,
        "--no-graph",
    ]);
    assert_eq!(
        ok.status.code(),
        Some(0),
        "equal to the budget passes: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let under = (flash - 1).to_string();
    let over = run(&["symbols", &elf, "--max-image-flash", &under, "--no-graph"]);
    assert_eq!(
        over.status.code(),
        Some(1),
        "over budget must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&over.stderr);
    assert!(
        stderr.contains("image_flash is ") && stderr.contains(&under),
        "the failure names the measurement and the budget: {stderr}"
    );
}

#[test]
fn the_ram_budget_is_wired_too() {
    // Both regions are gated, not just flash: an over-budget RAM has to exit
    // non-zero too (the unmeasurable case is unit-tested in bloat_budget.rs).
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);
    let output = run(&["symbols", &elf, "--max-image-ram", "1", "--no-graph"]);
    // `uno` carries static RAM, so this instead proves the RAM budget is wired:
    // it must exit non-zero when the fixture's RAM exceeds one byte.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let ram = measured(&elf, tmp.path().join("r.json").to_string_lossy().as_ref()).1;
    if ram > 1 {
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("static_ram is "), "{stderr}");
    } else {
        assert_eq!(output.status.code(), Some(0), "{stderr}");
    }
}
