//! `fbuild symbols <elf> --output-dir <dir>` twice in a row: the second run's
//! `graphs/` describes the second report only (FastLED/fbuild#2660 item 6).
//!
//! Before the fix `graphs/` accumulated: a run over the same project left 158
//! of 161 `.dot` files from the previous one, and a reader cannot tell a stale
//! `<rank>_<symbol>.dot` from a current one — the ranks even collide.

use std::process::{Command, Output};

/// Decompress one of the analyzer's real firmware fixtures, so both runs have
/// actual symbols to graph.
fn firmware(tmp: &tempfile::TempDir) -> String {
    let compressed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let bytes = std::fs::read(&compressed).expect("fixture is in the tree");
    let elf = zstd::stream::decode_all(&bytes[..]).expect("fixture decompresses");
    let path = tmp.path().join("firmware.elf");
    std::fs::write(&path, elf).expect("write elf");
    path.to_string_lossy().into_owned()
}

/// `fbuild symbols <elf> --output-dir <dir> …` with `tmp` as the working
/// directory.
fn run(tmp: &tempfile::TempDir, elf: &str, args: &[&str]) -> Output {
    // allow-direct-spawn: CLI test driver checks a report directory the real binary wrote.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["symbols", elf])
        .args(args)
        .current_dir(tmp.path())
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

/// The `.dot` names directly under `<dir>/graphs/`, sorted.
fn dot_files(dir: &std::path::Path) -> Vec<String> {
    let graphs = dir.join("graphs");
    let mut names: Vec<String> = std::fs::read_dir(&graphs)
        .expect("graphs/ exists")
        .map(|entry| entry.expect("readable entry"))
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "dot"))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_second_report_into_the_same_dir_leaves_no_stale_graph() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let elf = firmware(&tmp);
    let out = tmp.path().join("report-dir");
    let out_arg = out.to_string_lossy().into_owned();

    // Run 1: every symbol gets a graph (threshold 0).
    let first = run(
        &tmp,
        &elf,
        &[
            "--output-dir",
            &out_arg,
            "--graph-min-bytes",
            "0",
            "--json",
            "-",
        ],
    );
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let after_first = dot_files(&out);
    assert!(
        !after_first.is_empty(),
        "the first run writes graphs: {:?}",
        after_first
    );
    // Atomic writers rename a finished temp file into place, so nothing
    // half-written survives them (FastLED/fbuild#2660 item 6).
    let leftovers: Vec<String> = std::fs::read_dir(out.join("graphs"))
        .expect("graphs/ exists")
        .map(|entry| {
            entry
                .expect("readable entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "a sidecar write left a temp file behind: {:?}",
        leftovers
    );

    // Run 2: a threshold no symbol clears, so it writes none of its own.
    let no_symbol = format!("{}", 1u64 << 40);
    let second = run(
        &tmp,
        &elf,
        &[
            "--output-dir",
            &out_arg,
            "--graph-min-bytes",
            &no_symbol,
            "--json",
            "-",
        ],
    );
    assert_eq!(
        second.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let after_second = dot_files(&out);
    assert!(
        after_second.is_empty(),
        "graphs/ still holds the first run's files: {:?}",
        after_second
    );
}
