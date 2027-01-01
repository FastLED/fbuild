//! `fbuild symbols <elf> --json -`: the report as ONE JSON document on stdout,
//! and no file called `-` in the working directory (FastLED/fbuild#2660 item
//! 5). Before the fix the flag wrote a file literally named `-` and printed
//! "Wrote N symbols to -", so nothing could consume the report from a pipe.

use std::process::{Command, Output};

use serde_json::Value;

/// Decompress one of the analyzer's real firmware fixtures, so the report has
/// actual symbols to stream.
fn firmware(tmp: &tempfile::TempDir) -> String {
    let compressed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let bytes = std::fs::read(&compressed).expect("fixture is in the tree");
    let elf = zstd::stream::decode_all(&bytes[..]).expect("fixture decompresses");
    let path = tmp.path().join("firmware.elf");
    std::fs::write(&path, elf).expect("write elf");
    path.to_string_lossy().into_owned()
}

/// Run `fbuild symbols <elf> …` with `tmp` as the working directory, so any
/// output file lands where this test can see it.
fn run(tmp: &tempfile::TempDir, elf: &str, args: &[&str]) -> Output {
    // allow-direct-spawn: CLI test driver checks raw JSON stdout separately from stderr and exit status.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["symbols", elf])
        .args(args)
        .current_dir(tmp.path())
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

fn document(stdout: &[u8]) -> Value {
    // Strict parse: anything else on stdout (a count, a warning) fails here.
    serde_json::from_slice(stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document: {error}\nstdout: {}",
            String::from_utf8_lossy(stdout)
        )
    })
}

#[test]
fn json_dash_streams_the_report_and_creates_no_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);

    let output = run(&tmp, &elf, &["--json", "-", "--no-graph"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = document(&output.stdout);
    assert!(
        body["symbols"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "the streamed report lists symbols: {body}"
    );
    assert!(
        !tmp.path().join("-").exists(),
        "`--json -` must not create a file called `-`"
    );
}

#[test]
fn json_dash_is_the_same_document_the_file_writer_produces() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);

    let streamed = run(&tmp, &elf, &["--json", "-", "--no-graph"]);
    assert_eq!(
        streamed.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&streamed.stderr)
    );
    let on_disk = run(&tmp, &elf, &["--json", "report.json", "--no-graph"]);
    assert_eq!(
        on_disk.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&on_disk.stderr)
    );
    let written =
        std::fs::read(tmp.path().join("report.json")).expect("the file writer wrote report.json");

    assert_eq!(
        document(&streamed.stdout),
        document(&written),
        "stdout and the file carry the same report"
    );
}

/// The streamed document says which schema it is and what wrote it, and the
/// analyzer's own fields are untouched at the top level (FastLED/fbuild#2660
/// item 7).
#[test]
fn json_dash_names_the_schema_version_the_binary_and_the_tools() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);

    let output = run(&tmp, &elf, &["--json", "-", "--no-graph"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = document(&output.stdout);

    assert_eq!(
        body["schema_version"].as_u64(),
        Some(1),
        "the document names its schema: {body}"
    );
    let version = body["fbuild_version"].as_str().unwrap_or_default();
    assert!(
        version.starts_with(env!("CARGO_PKG_VERSION")),
        "fbuild_version names the binary that wrote the report ({version})"
    );
    let tools = body["tools"].as_object().expect("tools is an object");
    assert_eq!(
        tools.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["cppfilt", "nm", "objdump"],
        "the provenance names every tool the analyzer can run"
    );
    // No `--nm` and no build_info.json: the table came from the ELF.
    assert!(body["tools"]["nm"].is_null(), "no external nm ran: {body}");
    assert!(
        body["symbols"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "the analyzer's own fields stay at the top level: {body}"
    );
}
