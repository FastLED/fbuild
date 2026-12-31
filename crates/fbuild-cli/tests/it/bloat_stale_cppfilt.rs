//! `fbuild symbols` / `fbuild bloat graph` toolchain resolution: a
//! `cppfilt_path` in `build_info.json` that is no longer on disk says the
//! toolchain cache moved, so it is a hint -- never a path handed to the
//! analyzer, and never an error (FastLED/fbuild#2660 item 4).
//!
//! Before the fix the stale name shadowed the `c++filt` that really sits
//! beside the resolved `nm`, so a moved toolchain lost its demangler even
//! though one was on disk, and nothing said the path was stale.

use std::process::{Command, Output};

/// Decompress one of the analyzer's real firmware fixtures, so the report has
/// actual symbols.
fn firmware(tmp: &tempfile::TempDir) -> String {
    let compressed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let bytes = std::fs::read(&compressed).expect("fixture is in the tree");
    let elf = zstd::stream::decode_all(&bytes[..]).expect("fixture decompresses");
    let path = tmp.path().join("firmware.elf");
    std::fs::write(&path, elf).expect("write elf");
    path.to_string_lossy().into_owned()
}

/// `build_info.json` naming `nm` and `cppfilt` exactly as given.
fn build_info(tmp: &tempfile::TempDir, nm: &str, cppfilt: &str) {
    let metadata = format!(
        r#"{{"uno":{{"nm_path":{},"cppfilt_path":{}}}}}"#,
        quoted(nm),
        quoted(cppfilt)
    );
    std::fs::write(tmp.path().join("build_info.json"), metadata).expect("write build_info");
}

/// A JSON string literal, so a path with a quote or a backslash stays valid.
fn quoted(value: &str) -> String {
    serde_json::Value::String(value.to_string()).to_string()
}

/// Run `fbuild symbols <elf>` with `tmp` as the working directory.
fn run(tmp: &tempfile::TempDir, elf: &str) -> Output {
    // allow-direct-spawn: CLI test driver reads the resolver's own warning off stderr.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["symbols", elf])
        .current_dir(tmp.path())
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_stale_cppfilt_path_is_reported_and_the_built_in_demangler_stands_in() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);
    let nm = tmp.path().join("toolchain/uno-nm");
    std::fs::create_dir_all(tmp.path().join("toolchain")).expect("mkdir toolchain");
    std::fs::write(&nm, b"#!/bin/false\n").expect("write nm");
    let stale = tmp.path().join("gone/uno-c++filt");
    build_info(&tmp, &nm.to_string_lossy(), &stale.to_string_lossy());

    let output = run(&tmp, &elf);
    assert!(
        output.status.success(),
        "symbols must not abort: {:?}",
        output
    );
    assert!(
        !output.stdout.is_empty(),
        "the report is still written: {:?}",
        output
    );
    let stderr = stderr(&output);
    assert!(
        stderr.contains("cppfilt_path") && stderr.contains("does not exist"),
        "the stale path is not named: {stderr}"
    );
    assert!(
        stderr.contains("built-in demangler"),
        "the stand-in is not named: {stderr}"
    );
}

#[test]
fn a_stale_cppfilt_path_yields_to_the_cppfilt_beside_the_resolved_nm() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);
    let toolchain = tmp.path().join("toolchain");
    std::fs::create_dir_all(&toolchain).expect("mkdir toolchain");
    let nm = toolchain.join("uno-nm");
    std::fs::write(&nm, b"#!/bin/false\n").expect("write nm");
    let sibling = toolchain.join("uno-c++filt");
    std::fs::write(&sibling, b"#!/bin/false\n").expect("write sibling");
    let stale = tmp.path().join("gone/uno-c++filt");
    build_info(&tmp, &nm.to_string_lossy(), &stale.to_string_lossy());

    let output = run(&tmp, &elf);
    assert!(
        output.status.success(),
        "symbols must not abort: {:?}",
        output
    );
    let stderr = stderr(&output);
    assert!(
        stderr.contains(&sibling.to_string_lossy().into_owned()) && stderr.contains("instead"),
        "the toolchain that IS on disk is not named: {stderr}"
    );
    // The moved name is a hint: nothing is spawned at a path that is gone.
    assert!(
        !stderr.contains(&format!("cannot run {}", stale.to_string_lossy())),
        "the stale path was still run: {stderr}"
    );
}
