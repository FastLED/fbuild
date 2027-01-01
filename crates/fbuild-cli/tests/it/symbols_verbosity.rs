//! `fbuild symbols --quiet` / `--verbose`: the two flags the report command
//! did not have (FastLED/fbuild#2660, item 7).
//!
//! The report is the product, so neither flag touches it. What `--quiet` hides
//! is the run's own narration — here the stale `cppfilt_path` hint the resolver
//! otherwise prints, which was unsilenceable before — and what `--verbose`
//! adds is how the report was resolved. The assertions go through the real
//! binary in a real project directory, so they prove the wiring and not only
//! the flag parser.

use std::process::{Command, Output};

/// Decompress the analyzer's UNO firmware fixture into `tmp` as
/// `firmware.elf`, so the report has actual symbols.
fn firmware(tmp: &tempfile::TempDir) -> String {
    let compressed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let bytes = std::fs::read(&compressed).expect("fixture is in the tree");
    let elf = zstd::stream::decode_all(&bytes[..]).expect("fixture decompresses");
    let path = tmp.path().join("firmware.elf");
    std::fs::write(&path, elf).expect("write elf");
    path.to_string_lossy().into_owned()
}

/// A project whose `build_info.json` names a `c++filt` that is not on disk:
/// the resolver reports that as a notice, so there is something to silence.
fn project_with_a_stale_hint(tmp: &tempfile::TempDir) -> String {
    let elf = firmware(tmp);
    let stale = tmp.path().join("gone/uno-c++filt");
    let metadata = serde_json::json!({
        "uno": { "cppfilt_path": stale.to_string_lossy().into_owned() }
    });
    std::fs::write(tmp.path().join("build_info.json"), metadata.to_string())
        .expect("write build_info");
    elf
}

/// Run `fbuild symbols <elf> <args…>` in `tmp`.
fn run(tmp: &tempfile::TempDir, elf: &str, args: &[&str]) -> Output {
    // allow-direct-spawn: CLI test driver compares the run's own stderr/stdout.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["symbols", elf, "--no-graph"])
        .args(args)
        .current_dir(tmp.path())
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn quiet_hides_the_notices_and_keeps_the_report() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = project_with_a_stale_hint(&tmp);

    let loud = run(&tmp, &elf, &[]);
    assert!(loud.status.success(), "default run: {:?}", loud);
    assert!(
        stderr(&loud).contains("cppfilt_path") && stderr(&loud).contains("does not exist"),
        "the default run reports the stale hint: {}",
        stderr(&loud)
    );

    let quiet = run(&tmp, &elf, &["--quiet"]);
    assert!(quiet.status.success(), "quiet run: {:?}", quiet);
    assert!(
        !stderr(&quiet).contains("symbols:"),
        "--quiet must hide the run's notices: {}",
        stderr(&quiet)
    );

    // The report itself is untouched: the same table, minus the summary line
    // that describes the run rather than the image.
    assert!(
        stdout(&quiet).starts_with("=== Fine-grained symbol analysis:"),
        "the report still prints: {}",
        stdout(&quiet)
    );
    assert!(
        !stdout(&quiet).contains("Wrote "),
        "--quiet hides the write summary: {}",
        stdout(&quiet)
    );
    assert!(
        stdout(&loud).contains("Wrote "),
        "the default run keeps the write summary: {}",
        stdout(&loud)
    );

    let first_table = |text: &str| {
        let table: String = text.split("Wrote ").next().unwrap_or_default().to_string();
        table
    };
    assert_eq!(
        first_table(&stdout(&quiet)),
        first_table(&stdout(&loud)),
        "the report table is byte-identical with and without --quiet"
    );
}

#[test]
fn verbose_says_how_the_report_was_resolved() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = project_with_a_stale_hint(&tmp);

    let output = run(&tmp, &elf, &["--verbose"]);
    assert!(output.status.success(), "verbose run: {:?}", output);
    let text = stderr(&output);
    assert!(
        text.contains("symbols: verbose: elf:"),
        "the ELF is not named: {text}"
    );
    assert!(
        text.contains("symbols: verbose: environment:"),
        "the environment is not named: {text}"
    );
    assert!(
        text.contains("symbols: verbose: nm hint:"),
        "the nm hint is not named: {text}"
    );
    assert!(
        text.contains("symbols: verbose: linker map:"),
        "the linker map is not named: {text}"
    );
    assert!(
        stdout(&output).starts_with("=== Fine-grained symbol analysis:"),
        "--verbose does not disturb stdout: {}",
        stdout(&output)
    );

    let plain = run(&tmp, &elf, &[]);
    assert!(
        !stderr(&plain).contains("symbols: verbose:"),
        "the resolution block is opt-in: {}",
        stderr(&plain)
    );
}

#[test]
fn quiet_and_verbose_conflict() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = project_with_a_stale_hint(&tmp);

    let output = run(&tmp, &elf, &["--quiet", "--verbose"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "clap refuses the pair: {:?}",
        output
    );
    assert!(
        stderr(&output).contains("cannot be used with"),
        "the refusal names the conflict: {}",
        stderr(&output)
    );
}
