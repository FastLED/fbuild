//! `fbuild bloat lookup` / `fbuild bloat graph` machine output.
//!
//! Both subcommands are for scripts: stdout must hold exactly one JSON
//! envelope (or the `.dot` text for `graph`) and nothing else, and the exit
//! code must say which outcome happened — 0 hit, 1 miss, 2 ambiguous
//! (FastLED/fbuild#2658).

use std::process::{Command, Output};

use object::write::{Object, StandardSection, Symbol, SymbolSection};
use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

/// Write a tiny ELF that defines each `(name, value)` pair. Two rows sharing a
/// name (as `static` functions in two TUs do) are what makes a query
/// ambiguous.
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

/// Run `fbuild bloat <action> …` and keep stdout, stderr and the exit code
/// apart — that separation is the whole point of the fix.
fn run(action: &[&str], elf: &str) -> Output {
    // allow-direct-spawn: CLI test driver checks raw JSON stdout separately from stderr and exit status.
    Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["bloat"])
        .args(action)
        .arg(elf)
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .unwrap()
}

fn envelope(output: &Output) -> serde_json::Value {
    // Strict parse: anything logged onto stdout after the envelope fails here.
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document: {error}\nstdout: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn hit_exits_zero_with_one_row() {
    let (_tmp, elf) = firmware(&[("tcp_connect", 4)]);
    let output = run(&["lookup", "-s", "tcp_connect", "--json"], elf.as_str());
    assert_eq!(output.status.code(), Some(0));
    let body = envelope(&output);
    assert_eq!(body["status"], "hit");
    assert_eq!(body["matches"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["matches"][0]["demangled"], "tcp_connect");
}

#[test]
fn ambiguous_exits_two_but_still_parses() {
    let (_tmp, elf) = firmware(&[("tcp_connect", 4), ("tcp_connect", 8)]);
    let output = run(&["lookup", "-s", "tcp_connect", "--json"], elf.as_str());
    assert_eq!(output.status.code(), Some(2));
    let body = envelope(&output);
    assert_eq!(body["status"], "ambiguous");
    let matches = body["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_ne!(matches[0]["address"], matches[1]["address"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ambiguous symbol query `tcp_connect`"),
        "{stderr}"
    );
}

#[test]
fn miss_exits_one_by_default_and_with_json() {
    let (_tmp, elf) = firmware(&[("tcp_connect", 4)]);
    // Text output
    let text = run(&["lookup", "-s", "nosuchsym"], elf.as_str());
    assert_eq!(text.status.code(), Some(1));
    assert!(
        text.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    // JSON output: empty matches, still one parseable document.
    let output = run(&["lookup", "-s", "nosuchsym", "--json"], elf.as_str());
    assert_eq!(output.status.code(), Some(1));
    let body = envelope(&output);
    assert_eq!(body["status"], "miss");
    assert_eq!(body["matches"].as_array().map(Vec::len), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no symbol matched `nosuchsym`"), "{stderr}");
}

#[test]
fn graph_fails_on_an_unknown_symbol() {
    let (_tmp, elf) = firmware(&[("tcp_connect", 4)]);
    let output = run(&["graph", "-s", "nosuchsym"], elf.as_str());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "a miss must not render a graph: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no symbol matched `nosuchsym`"), "{stderr}");
}

#[test]
fn lookup_requires_a_symbol_argument() {
    let (_tmp, elf) = firmware(&[("tcp_connect", 4)]);
    // allow-direct-spawn: CLI test driver asserts clap rejects the invocation.
    let output = Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["bloat", "lookup"])
        .arg(elf.as_str())
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--symbol <SYMBOL>|--symbol-mangled"),
        "{stderr}"
    );
}

/// The text block closes with the report's own reference evidence, so an empty
/// neighbourhood reads as missing evidence rather than a finding
/// (FastLED/fbuild#2675).
#[test]
fn text_block_names_the_missing_reference_evidence() {
    let (_tmp, elf) = firmware(&[("lonely", 4)]);
    let output = run(&["lookup", "-s", "lonely"], elf.as_str());
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("No direct reference edges resolved for this symbol"),
        "{text}"
    );
    assert!(text.contains("Reference evidence:"), "{text}");
    assert!(text.contains("unexplained symbols"), "{text}");
}
