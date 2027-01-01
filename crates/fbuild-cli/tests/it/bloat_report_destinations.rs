//! Where a `fbuild symbols` / `fbuild bloat graph` destination ends up
//! (FastLED/fbuild#2660 item 6).
//!
//! Two sharp edges, both about the file the user named:
//! - `--raw-json <missing dir>/y.json` failed while `--output-dir` created the
//!   directory it was handed, so one destination flag was stricter than the
//!   other about its own parent;
//! - `fbuild bloat graph -o <path>` wrote the `.dot` with a plain
//!   `std::fs::write`, so an interrupted write truncated the file a previous
//!   run left behind. The atomic writer renames a finished temp file into
//!   place instead, which is what the symlink case below observes: the link is
//!   replaced, the file it pointed at is untouched.

use std::process::{Command, Output};

use object::write::{Object, StandardSection, Symbol, SymbolSection};
use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

/// A tiny ELF defining `(name, value)` rows, so both subcommands have a real
/// fixture without a firmware download.
fn firmware(symbols: &[(&str, u64)]) -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("firmware.elf");
    let elf = elf.to_string_lossy().into_owned();
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Riscv32, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0; 16], 4);
    for (name, value) in symbols {
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value: *value,
            size: 4,
            kind: SymbolKind::Text,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
    }
    std::fs::write(&elf, obj.write().unwrap()).unwrap();
    (tmp, elf)
}

fn run(args: &[&str], cwd: &std::path::Path) -> Output {
    // allow-direct-spawn: CLI test driver checks the files a destination flag wrote.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(args)
        .current_dir(cwd)
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .expect("run fbuild")
}

/// `--raw-json <missing dir>/y.json` creates the directory it names, exactly as
/// `--output-dir <missing dir>` does.
#[test]
fn a_json_destination_creates_the_directory_it_names() {
    let (tmp, elf) = firmware(&[("tcp_connect", 4)]);
    let nested = tmp.path().join("fresh").join("deeper");
    let json = nested.join("y.json");

    let output = run(
        &["symbols", &elf, "--json", &json.to_string_lossy()],
        tmp.path(),
    );

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = std::fs::read_to_string(&json).expect("the report was written");
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("the report is JSON");
    assert!(parsed["symbols"].is_array(), "report body: {text}");
}

/// `fbuild bloat graph -o <path>` replaces its destination atomically: a
/// symlink there is renamed over (and the file it pointed at keeps its old
/// bytes) instead of being written through.
#[test]
fn a_graph_destination_is_replaced_not_written_through() {
    // Atomic-rename semantics differ only on POSIX-ish rename semantics; the
    // Windows temp-filter is the same contract, but symlink creation needs a
    // privilege this test suite does not assume.
    if !fbuild_core::platform::host::current().is_unix() {
        return;
    }

    let (tmp, elf) = firmware(&[("tcp_connect", 4)]);
    let elsewhere = tmp.path().join("elsewhere.dot");
    std::fs::write(&elsewhere, b"a previous run's graph\n").unwrap();
    let destination = tmp.path().join("graph.dot");
    fbuild_core::platform::fs::symlink_file(&elsewhere, &destination).unwrap();

    let output = run(
        &[
            "bloat",
            "graph",
            "-s",
            "tcp_connect",
            "-o",
            &destination.to_string_lossy(),
            &elf,
        ],
        tmp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let meta = std::fs::symlink_metadata(&destination).expect("destination exists");
    assert!(
        meta.file_type().is_file(),
        "the destination is still a symlink, so it was written through"
    );
    assert_eq!(
        std::fs::read_to_string(&elsewhere).unwrap(),
        "a previous run's graph\n",
        "the atomic rename must not touch the file the link pointed at"
    );
    let written = std::fs::read_to_string(&destination).unwrap();
    assert!(written.contains("digraph"), "graph body: {written}");
}
