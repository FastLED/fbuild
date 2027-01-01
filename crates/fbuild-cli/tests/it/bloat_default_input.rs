//! `fbuild symbols` with no positional reports on the project in the current
//! directory, the way `fbuild build` does (FastLED/fbuild#2660). Before the
//! fix, a missing `<input>` was a clap usage error, so the only command that
//! needs no argument for a build needed one for its report.

use std::process::{Command, Output};

/// The analyzer's packaged UNO firmware, unpacked into `tmp` as
/// `firmware.elf`: a directory holding a loose `.elf` is a project the
/// report command resolves on its own.
fn firmware(tmp: &tempfile::TempDir) -> String {
    let compressed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let bytes = std::fs::read(&compressed).expect("fixture is in the tree");
    let elf = zstd::stream::decode_all(&bytes[..]).expect("fixture decompresses");
    let path = tmp.path().join("firmware.elf");
    std::fs::write(&path, elf).expect("write elf");
    path.to_string_lossy().into_owned()
}

/// Run `fbuild symbols …` in `tmp` with no positional: the input has to come
/// from the working directory.
fn run(tmp: &tempfile::TempDir, args: &[&str]) -> Output {
    // allow-direct-spawn: CLI test driver checks the report and exit status separately from stderr.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .arg("symbols")
        .args(args)
        .current_dir(tmp.path())
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

#[test]
fn no_input_reports_on_the_elf_in_the_current_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    firmware(&tmp);

    let output = run(&tmp, &["--no-graph"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("=== Fine-grained symbol analysis:"),
        "the default input produced a report: {stdout}"
    );
    assert!(
        stdout.contains("=== Fine-grained symbol analysis: ./firmware.elf"),
        "the report names the ELF the default `.` found: {stdout}"
    );
    assert!(
        stdout.contains("flash"),
        "the report carries the region summaries: {stdout}"
    );
}

#[test]
fn a_directory_without_an_elf_still_fails_and_names_the_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // The default is `.`, not a silent "no input": an empty project must say
    // which directory it looked in rather than report on nothing.
    let output = run(&tmp, &["--no-graph"]);
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no ELF found under"),
        "the empty project names the search: {stderr}"
    );
}
