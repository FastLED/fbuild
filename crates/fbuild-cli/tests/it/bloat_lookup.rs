//! Ambiguous lookups return candidate rows even though the CLI exits with an error.

use std::process::Command;

use object::write::{Object, StandardSection, Symbol, SymbolSection};
use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

#[test]
fn ambiguous_lookup_keeps_json_stdout_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("firmware.elf");
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Riscv32, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0; 12], 4);
    // Two translation units can each define a local function with the same name.
    for value in [4, 8] {
        obj.add_symbol(Symbol {
            name: b"tcp_connect".to_vec(),
            value,
            size: 4,
            kind: SymbolKind::Text,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
    }
    std::fs::write(&elf, obj.write().unwrap()).unwrap();

    // allow-direct-spawn: CLI test driver checks raw JSON stdout separately from stderr and exit status.
    let output = Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .args(["bloat", "lookup"])
        .arg(&elf)
        .args(["-s", "tcp_connect", "--json"])
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .env("RUST_LOG", "error")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["address"], rows[1]["address"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ambiguous symbol query `tcp_connect`"),
        "{stderr}"
    );
}
