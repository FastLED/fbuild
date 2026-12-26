//! `ld` folds every `SHF_MERGE` string/constant section of an output
//! section into the first contributing input section and prints the folded
//! rows at size 0 with their real size on a `(size before relaxing)` line
//! (FastLED/fbuild#2651). The map row is therefore the string pool of the
//! whole image, not the bytes of the function named in the section name.

use super::*;

/// Trimmed from a real `ld --print-map` link (gcc 15.2, `-O1
/// -fdata-sections`): `fa.o`'s 63-byte string pool absorbs `fb.o`'s 53
/// bytes; `fb2.o`'s 2-byte pool absorbs `main.o`'s 10 bytes. The pool
/// rows are 0x75 and 0xc; every absorbed row prints size 0x0.
const MERGED_STRING_MAP: &str = "\
Linker script and memory map

.rodata         0x0000000000002000       0x81
 *(.rodata .rodata.* .gnu.linkonce.r.*)
 .rodata.fa.str1.8
                0x0000000000002000       0x75 a.o
                                         0x3f (size before relaxing)
 .rodata.fb.str1.8
                0x0000000000002075        0x0 b.o
                                         0x35 (size before relaxing)
 .rodata.fb2.str1.1
                0x0000000000002075        0xc b.o
                                          0x2 (size before relaxing)
 .rodata.main.str1.1
                0x0000000000002081        0x0 main.o
                                          0xa (size before relaxing)
";

#[test]
fn overlay_coverage_only_suppresses_the_bound_sections_pool() {
    let mut ranges = parse_linker_map(MERGED_STRING_MAP);
    ranges.truncate(1);
    let mut other = ranges[0].clone();
    other.output_section = ".large".into();
    other.object = "large.o".into();
    other.merged.clear();
    ranges.push(other);
    let section = |name: &str, size| ElfSection {
        name: name.into(),
        addr: 0x2000,
        load_addr: 0x2000,
        size,
        has_contents: true,
        writable: false,
        executable: false,
    };
    let mut table = SectionTable::new(
        vec![section(".rodata", 0x75), section(".large", 0x100)],
        false,
    );
    let row = (0x2000, 0x75, 'R', "bound".into());
    table.bind_symbol(&row, 1);
    let report = build_fine_grained_map_with_synth(
        "fw".into(),
        None,
        vec![row],
        vec!["bound".into()],
        PlacementInput {
            ranges,
            table: &table,
            synth_demangled: &[],
            cref: &BTreeMap::new(),
        },
    );
    assert_eq!(report.symbols.len(), 2);
    let bound = report
        .symbols
        .iter()
        .find(|s| s.mangled == "bound")
        .unwrap();
    assert_eq!(bound.object.as_deref(), Some("large.o"));
    let pool = report
        .symbols
        .iter()
        .find(|s| s.source == "map-derived")
        .unwrap();
    assert_eq!(pool.output_section.as_deref(), Some(".rodata"));
    assert_eq!(pool.shares.len(), 2);
}

#[test]
fn map_only_pool_omits_zero_byte_shares_before_the_next_range() {
    let ranges = parse_linker_map(
        "Linker script and memory map

.rodata 0x2000 0xe
 .rodata.fa.str1.1 0x2000 0x2 a.o
  0x1 (size before relaxing)
 .rodata.fb.str1.1 0x2002 0x0 b.o
  0x1 (size before relaxing)
 .rodata.fc.str1.1 0x2002 0x0 c.o
  0x1 (size before relaxing)
 .rodata.next 0x2002 0xc next.o
",
    );
    let map = build_fine_grained_map("fw".into(), None, vec![], vec![], ranges);
    assert_eq!(map.symbols.len(), 2);
    let pool = map.symbols.iter().find(|s| s.address == 0x2000).unwrap();
    assert_eq!(pool.shares.len(), 2);
    assert!(pool.shares.iter().all(|s| s.bytes == 1));
    assert_eq!(map.total_flash, 14);
}

#[test]
fn merged_string_pool_is_apportioned_across_its_contributors() {
    let ranges = parse_linker_map(MERGED_STRING_MAP);
    let map = build_fine_grained_map(
        "firmware.elf".to_string(),
        None,
        Vec::<(u64, u64, char, String)>::new(),
        Vec::<String>::new(),
        ranges,
    );

    // No row may be named after the function whose section name ld kept.
    for sym in &map.symbols {
        assert_ne!(sym.mangled, "fa");
        assert_ne!(sym.mangled, "fb");
        assert!(
            sym.mangled.starts_with("[merged strings] "),
            "unexpected pool row name: {sym:?}"
        );
        assert_eq!(sym.output_section.as_deref(), Some(".rodata"));
    }

    // 0x75 pool = 0x3f (a.o) + 0x35 (b.o) + 1 byte of alignment padding,
    // apportioned by cumulative rounding: a.o 0x3f, b.o 0x36.
    // 0xc pool = 0x2 (b.o) + 0xa (main.o), exact.
    let credited = |object: &str| -> u64 {
        map.symbols
            .iter()
            .flat_map(|s| &s.shares)
            .filter(|s| s.object == object)
            .map(|s| s.bytes)
            .sum()
    };
    assert_eq!(credited("a.o"), 0x3f);
    assert_eq!(credited("b.o"), 0x36 + 0x2);
    assert_eq!(credited("main.o"), 0xa);

    // The shares of a pool sum to the pool row's size.
    assert_eq!(map.total_flash, 0x75 + 0xc);
    assert_eq!(map.symbols.iter().map(|s| s.size).sum::<u64>(), 0x75 + 0xc);

    // No contributor is credited more than its own bytes plus the
    // apportioned padding of the pool it lives in.
    for sym in &map.symbols {
        assert_eq!(sym.object, None);
        assert_eq!(sym.shares.iter().map(|s| s.bytes).sum::<u64>(), sym.size);
        for share in &sym.shares {
            let own = match (sym.address, share.object.as_str()) {
                (0x2000, "a.o") => 0x3f,
                (0x2000, "b.o") => 0x35,
                (0x2075, "b.o") => 0x2,
                (0x2075, "main.o") => 0xa,
                _ => panic!("unexpected contributor: {share:?}"),
            };
            assert!(share.bytes <= own + 1, "over-credited row: {share:?}");
        }
        assert_eq!(sym.source, "map-derived");
        assert_eq!(sym.archive, None);
    }
}

#[test]
fn a_string_pool_with_one_contributor_keeps_its_owner_row() {
    // size == (size before relaxing): nothing was folded, so the row is
    // still the function's own bytes and keeps the owner attribution.
    let text = "\
Linker script and memory map

.flash.rodata   0x3c050000       0x10
 .rodata.foo.str1.1
                0x3c050000       0x10 fl.foo.cpp.o
                                         0x10 (size before relaxing)
";
    let ranges = parse_linker_map(text);
    let map = build_fine_grained_map(
        "firmware.elf".to_string(),
        None,
        Vec::<(u64, u64, char, String)>::new(),
        Vec::<String>::new(),
        ranges,
    );
    assert_eq!(map.symbols.len(), 1);
    assert_eq!(map.symbols[0].mangled, "foo");
    assert_eq!(map.symbols[0].size, 0x10);
    assert_eq!(map.symbols[0].object.as_deref(), Some("fl.foo.cpp.o"));
}
