//! What produced the rows is part of the report (FastLED/fbuild#2680): rows
//! read from the ELF's own symbol table are not the same rows an external
//! `nm` printed, and a report that names neither cannot say which toolchain
//! measured the image.

use crate::symbol_analysis::{InputSectionRange, SYMBOL_SOURCE_ELF, build_fine_grained_map};

/// One 64-byte `.text` range holding one 64-byte function.
fn report() -> crate::symbol_analysis::FineGrainedSymbolMap {
    let ranges = vec![InputSectionRange {
        addr: 0x42000020,
        size: 0x40,
        output_section: ".flash.text".into(),
        input_section: ".text.show".into(),
        archive: Some("libFastLED.a".into()),
        object: "fl.channels.cpp.o".into(),
        merged: Vec::new(),
    }];
    build_fine_grained_map(
        "fw.elf".into(),
        None,
        vec![(0x42000020u64, 0x40u64, 'T', "show".to_string())],
        vec!["show".to_string()],
        ranges,
    )
}

/// An in-process ELF parse must not be reported as an `nm` run: the rows and
/// the header both say `elf`.
#[test]
fn rows_read_from_the_elf_symbol_table_are_named_elf() {
    let mut map = report();
    map.name_symbol_source(None);
    assert_eq!(map.symbol_source.as_deref(), Some(SYMBOL_SOURCE_ELF));
    assert_eq!(map.symbols.len(), 1);
    assert_eq!(map.symbols[0].source, SYMBOL_SOURCE_ELF);
}

/// An external `nm` is named by its path, so the report says which toolchain
/// measured the image.
#[test]
fn rows_parsed_from_an_nm_are_named_nm() {
    let mut map = report();
    map.name_symbol_source(Some("/opt/avr/bin/avr-nm"));
    assert_eq!(map.symbol_source.as_deref(), Some("/opt/avr/bin/avr-nm"));
    assert_eq!(map.symbols[0].source, "nm");
}

/// Map-derived rows describe the linker map, not the symbol table: naming the
/// source must not rewrite them.
#[test]
fn map_derived_rows_keep_their_own_source() {
    let mut map = report();
    map.symbols[0].source = "map-derived".to_string();
    map.name_symbol_source(None);
    assert_eq!(map.symbols[0].source, "map-derived");
}

/// An unnamed report serialises byte-identically to one written before the
/// field existed, so a diff of two runs does not move on the schema alone.
#[test]
fn an_unnamed_report_omits_the_field() {
    let json = serde_json::to_value(report()).unwrap();
    assert!(json.as_object().is_some(), "{json}");
    assert!(
        !json.as_object().unwrap().contains_key("symbol_source"),
        "{json}"
    );
}
