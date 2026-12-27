//! A PC-relative literal load names the pool slot, not the value in the slot,
//! so ARM firmware lost the function or object whose address the pool holds
//! (FastLED/fbuild#2670).
//!
//! Real ARM firmware is only disassembled by the toolchain's own `objdump` in
//! CI, so these tests supply the disassembly text and read the slot back from
//! a stub or from a real linked image.

use std::collections::BTreeMap;

use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::{ReferenceKind, build_fine_grained_map};
use object::{Object, ObjectSection, ObjectSymbol};

use super::elf_image::{ElfImage, ImageWord};
use super::elf_references::read_vtable_references;
use super::reference_analysis::attribute_disassembly;

/// The words an image holds, without an ELF to read them from.
struct Words(BTreeMap<u64, u64>);

impl ImageWord for Words {
    fn word32(&self, at: u64) -> Option<u64> {
        self.0.get(&at).copied()
    }
}

fn symbols() -> (Vec<super::elf_image::SymbolRow>, Vec<String>) {
    (
        vec![
            (0x100, 16, 'T', "caller".into()),
            (0x200, 16, 'T', "pool_target".into()),
            (0x300, 8, 'r', "pool_slot".into()),
        ],
        vec!["caller".into(), "pool_target".into(), "pool_slot".into()],
    )
}

/// `ldr r3, [pc, #8]` loads the word in the slot at 0x300, whose owner is the
/// only thing the annotation names.
const DISASSEMBLY: &str = "00000100 <caller>:\n 100:\tldr\tr3, [pc, #8]\t; (300 <pool_slot>)\n";

fn unpack(dir: &tempfile::TempDir, board: &str) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/symbols")
        .join(format!("{board}.elf.zst"));
    let elf = NormalizedPath::new(dir.path().join(format!("{board}.elf")));
    let data = zstd::decode_all(std::fs::File::open(packed.as_path()).unwrap()).unwrap();
    std::fs::write(elf.as_path(), data).unwrap();
    elf
}

#[test]
fn a_thumb_literal_word_resolves_to_the_function_it_points_at() {
    // The Thumb bit marks the encoding, not a byte of the function.
    let image = Words(BTreeMap::from([(0x300, 0x201)]));
    let (rows, names) = symbols();
    let mut map = build_fine_grained_map("x".into(), None, rows, names, vec![]);
    assert_eq!(
        attribute_disassembly(&mut map, DISASSEMBLY, true, Some(&image)),
        1
    );
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.kind, ReferenceKind::LiteralPool);
    assert_eq!(edge.target.name, "pool_target");
    assert_eq!(edge.target.address, 0x200);
    assert_eq!(map.symbols[1].called_by, vec!["caller"]);
}

#[test]
fn a_literal_word_that_names_no_entry_is_not_a_target() {
    // An address inside a function is not its entry, and a data address that
    // is no symbol's start is not a symbol reference.
    let image = Words(BTreeMap::from([(0x300, 0x110)]));
    let (rows, names) = symbols();
    let mut map = build_fine_grained_map("x".into(), None, rows, names, vec![]);
    attribute_disassembly(&mut map, DISASSEMBLY, true, Some(&image));
    assert!(
        !map.reference_analysis
            .edges
            .iter()
            .any(|edge| edge.kind == ReferenceKind::LiteralPool)
    );
}

#[test]
fn the_word_reader_returns_the_bytes_a_real_arm_image_stores() {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(&dir, "rp2040_tls");
    let image = ElfImage::read(elf.as_path()).unwrap();
    let bytes = std::fs::read(elf.as_path()).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    for section in file.sections() {
        let Ok(data) = section.data() else { continue };
        if data.len() < 4 || section.address() == 0 {
            continue;
        }
        let expected = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as u64;
        assert_eq!(
            image.word32(section.address()),
            Some(expected),
            "{}",
            section.name().unwrap_or("?")
        );
        return;
    }
    panic!("no allocated section with contents");
}

/// Function-pointer tables are static data, not vtables: nothing in them is
/// address-shaped by accident, the pointer is the function's entry
/// (FastLED/fbuild#2670).
#[test]
fn a_real_arm_image_reports_the_function_pointer_tables_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(&dir, "teensy41");
    let bytes = std::fs::read(elf.as_path()).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    // The table's words are absolute entries; only the ELF can say so.
    let entries: std::collections::BTreeSet<u64> = file
        .symbols()
        .filter(|symbol| symbol.is_definition() && symbol.kind() == object::SymbolKind::Text)
        .map(|symbol| symbol.address() & !1)
        .collect();
    assert!(entries.len() > 100, "the fixture holds executables");

    let edges = read_vtable_references(elf.as_path()).unwrap();
    let pointers: Vec<_> = edges
        .iter()
        .filter(|edge| edge.kind == ReferenceKind::DataPointer)
        .collect();
    assert!(pointers.len() > 30, "found {}", pointers.len());
    assert!(
        pointers
            .iter()
            .all(|edge| entries.contains(&edge.target_address))
    );
    // The XIP boot header names the reset handler, and the vector element-ops
    // table names the constructors it dispatches through.
    let edge = |source: &str, offset: u64| {
        pointers
            .iter()
            .find(|edge| edge.source_name == source && edge.offset == offset)
            .map(|edge| &edge.target_name)
    };
    assert_eq!(
        edge("ImageVectorTable", 4),
        Some(&"ResetHandler".to_string())
    );
    assert_eq!(
        edge(
            "_ZZN2fl22vector_element_ops_forINS_10DriverInfoEEEPKNS_18vector_element_opsEvE3ops",
            0
        ),
        Some(&"_ZN2fl6detail21vector_copy_constructINS_10DriverInfoEEEvPvPKv".to_string())
    );
}
