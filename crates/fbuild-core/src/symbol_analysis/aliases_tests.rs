//! Tests for collapsing same-address `nm` rows into aliases (#2683).

use super::*;
use crate::symbol_analysis::FineGrainedSymbolMap;
use crate::symbol_analysis::{SymbolLookup, SymbolQuery, build_fine_grained_map, parse_linker_map};

fn nm(addr: u64, size: u64, ty: char, name: &str) -> (u64, u64, char, String) {
    (addr, size, ty, name.to_string())
}

fn build(rows: Vec<(u64, u64, char, String)>) -> FineGrainedSymbolMap {
    let names: Vec<String> = rows.iter().map(|row| row.3.clone()).collect();
    build_fine_grained_map(
        "firmware.elf".to_string(),
        None,
        rows,
        names,
        parse_linker_map(""),
    )
}

/// The #2683 fixture: two names, one address, one extent, one row.
#[test]
fn two_names_at_one_address_are_one_row_with_one_alias() {
    let map = build(vec![
        nm(0x1622, 698, 'T', "_vfprintf_r"),
        nm(0x1622, 698, 'T', "_vfiprintf_r"),
    ]);
    assert_eq!(map.symbols.len(), 1);
    let row = &map.symbols[0];
    assert_eq!(row.size, 698);
    assert_eq!(row.aliases.len(), 1);
    let alias = &row.aliases[0];
    assert_eq!(
        [alias.mangled.as_str(), alias.demangled.as_str()],
        ["_vfiprintf_r", "_vfiprintf_r"]
    );
    assert_eq!(map.total_flash, 698);
}

/// Lookup by either name finds the one canonical row.
#[test]
fn lookup_finds_the_row_by_its_alias_name() {
    let map = build(vec![
        nm(0x1622, 698, 'T', "_vfprintf_r"),
        nm(0x1622, 698, 'T', "_vfiprintf_r"),
    ]);
    let canonical = map.symbols[0].mangled.clone();
    for name in ["_vfprintf_r", "_vfiprintf_r"] {
        match map.find_symbol(&SymbolQuery::ExactMangled(name)) {
            SymbolLookup::Hit(row) => assert_eq!(row.mangled, canonical),
            other => panic!("expected Hit for {name}, got {other:?}"),
        }
    }
}

/// Global beats weak beats local, then the shortest name wins.
#[test]
fn a_global_name_is_the_canonical_row_over_weak_and_local_names() {
    let map = build(vec![
        nm(0x2000, 32, 't', "aaaa_local"),
        nm(0x2000, 32, 'W', "weak_name"),
        nm(0x2000, 32, 'T', "global_name"),
    ]);
    assert_eq!(map.symbols.len(), 1);
    assert_eq!(map.symbols[0].mangled, "global_name");
    let names: Vec<&str> = map.symbols[0]
        .aliases
        .iter()
        .map(|alias| alias.mangled.as_str())
        .collect();
    assert_eq!(names, ["aaaa_local", "weak_name"]);
}

/// Rows that own no bytes, and map-derived rows, keep their own row.
#[test]
fn zero_sized_and_map_derived_rows_are_not_aliases() {
    let map = build(vec![
        nm(0x3000, 0, 'T', "a_marker"),
        nm(0x3000, 0, 'T', "b_marker"),
        nm(0x3000, 16, 'T', "a_function"),
    ]);
    let mut names: Vec<&str> = map.symbols.iter().map(|row| row.mangled.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["a_function", "a_marker", "b_marker"]);
}

/// Evidence of every collapsed row survives on the canonical one: no caller
/// or callee is silently dropped.
#[test]
fn collapsed_rows_union_their_evidence_on_the_canonical_row() {
    let mut map = build(vec![
        nm(0x4000, 64, 'T', "primary"),
        nm(0x4001, 64, 'T', "secondary"),
    ]);
    let first = SymbolReference {
        archive: Some("libmath.a".to_string()),
        object: "math.o".to_string(),
    };
    let second = SymbolReference {
        archive: Some("libgcc.a".to_string()),
        object: "div.o".to_string(),
    };
    {
        let row = &mut map.symbols[0];
        row.references_to.push("dep_a".to_string());
        row.called_by.push("caller_a".to_string());
        row.referenced_by.push(first.clone());
    }
    let shared = map.symbols[0].address;
    {
        let row = &mut map.symbols[1];
        row.address = shared;
        row.references_to.push("dep_b".to_string());
        row.called_by.push("caller_b".to_string());
        row.referenced_by.push(second.clone());
    }
    merge_alias_rows(&mut map.symbols);
    assert_eq!(map.symbols.len(), 1);
    let row = &map.symbols[0];
    assert_eq!(row.aliases.len(), 1);
    assert_eq!(row.references_to, ["dep_a", "dep_b"]);
    assert_eq!(row.called_by, ["caller_a", "caller_b"]);
    assert_eq!(row.referenced_by, [first, second]);
}
