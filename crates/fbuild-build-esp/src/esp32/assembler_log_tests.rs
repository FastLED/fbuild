use super::*;

use fbuild_core::BuildLog;

/// A resolved assembler is a plain line, and the path is the driver's answer
/// verbatim -- nothing here invents or prettifies it (FastLED/fbuild#2556).
#[test]
fn a_resolved_assembler_reaches_the_build_log() {
    let tmp = tempfile::TempDir::new().unwrap();
    let assembler = tmp.path().join("as");
    std::fs::write(&assembler, b"").unwrap();
    let resolved = NormalizedPath::new(assembler.display().to_string());

    let mut log = BuildLog::new();
    record(Ok(resolved), "esp32s3-gcc", &mut log);

    assert_eq!(
        log.into_lines(),
        vec![format!("Assembler: esp32s3-gcc -> {}", assembler.display())]
    );
}

/// An unresolved assembler must say WHY in the same log, otherwise the failure
/// path is back to a bare `as: unrecognized option` (FastLED/fbuild#2556).
#[test]
fn an_unresolved_assembler_is_a_warning_naming_the_cause() {
    let mut log = BuildLog::new();
    record(
        Err(fbuild_core::FbuildError::PackageError(
            "ESP32 toolchain resolves its assembler to `as`, which is outside the toolchain".into(),
        )),
        "esp32s3-gcc",
        &mut log,
    );

    let lines = log.into_lines();
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].starts_with("Warning: ESP32 assembler unresolved: "),
        "{lines:?}"
    );
    assert!(
        lines[0].contains("ESP32 toolchain resolves its assembler"),
        "{lines:?}"
    );
    assert!(lines[0].contains("outside the toolchain"), "{lines:?}");
}
