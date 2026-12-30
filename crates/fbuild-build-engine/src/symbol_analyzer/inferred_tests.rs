//! Symbols the ELF gives no size still own bytes (FastLED/fbuild#2682).

use object::write::{Object, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
};

use fbuild_core::symbol_analysis::{
    ElfSection, FillSpan, InputSectionRange, LoadedRegion, SectionTable,
};

use super::inferred::infer_extents;
use super::{AnalyzeConfig, analyze_elf, read_unsized_symbols};

/// An ELF with one `.text` of `bytes` and the given `(name, value, size)` rows.
fn write_elf(path: &std::path::Path, arch: Architecture, bytes: usize, rows: &[(&str, u64, u64)]) {
    let mut obj = Object::new(BinaryFormat::Elf, arch, Endianness::Little);
    let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
    obj.append_section_data(text, &vec![0u8; bytes], 2);
    for &(name, value, size) in rows {
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value,
            size,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
    }
    std::fs::write(path, obj.write().unwrap()).unwrap();
}

async fn analyze(path: &std::path::Path) -> fbuild_core::symbol_analysis::FineGrainedSymbolMap {
    analyze_elf(AnalyzeConfig {
        elf_path: path,
        map_path: None,
        nm_path: None,
        cppfilt_path: None,
        objdump_path: None,
    })
    .await
    .unwrap()
}

/// The AVR vector table: `__vectors` is a label with no `.size`, and the 104
/// bytes up to `__init` are its extent (FastLED/fbuild#2682).
#[tokio::test]
async fn a_vector_table_without_a_size_gets_an_inferred_row() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("fw.elf");
    write_elf(
        &elf,
        Architecture::Avr,
        0x68 + 4,
        &[
            ("__vectors", 0, 0),
            // A second label for the same extent: one row, not two.
            ("__vector_default", 0, 0),
            ("__init", 0x68, 4),
        ],
    );
    let report = analyze(&elf).await;
    let table = report
        .symbols
        .iter()
        .find(|s| s.mangled == "__vectors")
        .expect("__vectors must have a row");
    assert_eq!(table.size, 0x68);
    assert!(table.size_inferred);
    assert!(
        !report
            .symbols
            .iter()
            .any(|s| s.mangled == "__vector_default"),
        "one row per extent"
    );
    let init = report
        .symbols
        .iter()
        .find(|s| s.mangled == "__init")
        .unwrap();
    assert_eq!((init.size, init.size_inferred), (4, false));
    assert_eq!(report.total_flash, 0x68 + 4);
}

/// An extent never runs past the next label, so a stub reports only its own
/// byte, and a symbol the linker script names stops it (FastLED/fbuild#2682).
#[tokio::test]
async fn an_extent_stops_at_the_next_label() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("fw.elf");
    write_elf(
        &elf,
        Architecture::Avr,
        0x20,
        &[("__bad_interrupt", 4, 0), ("__izero", 8, 0)],
    );
    let report = analyze(&elf).await;
    let row = |name: &str| report.symbols.iter().find(|s| s.mangled == name).unwrap();
    assert_eq!(row("__bad_interrupt").size, 4);
    assert_eq!(row("__izero").size, 0x20 - 8);
    assert!(row("__izero").size_inferred);
}

/// ARM sets bit 0 of a Thumb function's `st_value`; `nm` prints the even
/// address, so the two lists must agree on it (FastLED/fbuild#2682).
#[test]
fn a_thumb_function_is_keyed_by_its_even_address() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("fw.elf");
    write_elf(&elf, Architecture::Arm, 0x20, &[("thumb_stub", 0x11, 0)]);
    let zero_sized = read_unsized_symbols(&elf).unwrap();
    assert_eq!(
        zero_sized,
        [("thumb_stub".to_string(), 0x10u64)]
            .iter()
            .map(|(name, at)| (*at, name.clone()))
            .collect()
    );
}

/// A linker-script reservation (`.heap_stack`) is `*fill*` padding: the label
/// the linker places on it owns nothing, and an extent next to padding stops
/// at it, so the report never counts the same bytes twice
/// (FastLED/fbuild#2666, #2710).
#[test]
fn an_extent_never_covers_linker_padding() {
    let section = ElfSection {
        name: ".heap_stack".to_string(),
        addr: 0x1000_0028,
        load_addr: 0x4d0,
        size: 0x500,
        has_contents: false,
        writable: true,
        executable: false,
    };
    let table = SectionTable::new(vec![section], false);
    let loaded = [LoadedRegion {
        start: 0x1000_0000,
        end: 0x1000_0528,
    }];
    let padding = FillSpan {
        output_section: ".heap_stack".to_string(),
        addr: 0x1000_0028,
        size: 0x500,
    };
    // `__HeapBase` sits exactly on the padding: no row.
    let rows = infer_extents(
        &[(0x1000_0028, 0, 'B', "__HeapBase".to_string())],
        &[],
        &Default::default(),
        &[] as &[InputSectionRange],
        std::slice::from_ref(&padding),
        &table,
        &loaded,
    );
    assert!(rows.is_empty(), "{rows:?}");

    // A label before the padding keeps only the bytes up to it.
    let rows = infer_extents(
        &[(0x1000_0030, 0, 'B', "__vectors".to_string())],
        &[],
        &Default::default(),
        &[] as &[InputSectionRange],
        &[FillSpan {
            output_section: ".heap_stack".to_string(),
            addr: 0x1000_0040,
            size: 0x4e8,
        }],
        &table,
        &loaded,
    );
    assert_eq!(rows, [(0x1000_0030, 0x10, 'B', "__vectors".to_string())]);
}
