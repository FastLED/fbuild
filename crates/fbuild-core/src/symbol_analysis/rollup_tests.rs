use super::*;
use crate::symbol_analysis::{
    ElfSection, PlacementInput, SectionTable, build_fine_grained_map_with_synth, check_report,
    parse_linker_map,
};

const MAP: &str = "\
Linker script and memory map

.text           0x00001000      0x200
 .text.f        0x00001000       0x80 /b/libgcc.a(sub.o)
 .text.main     0x00001080       0x40 /b/main.cpp.o
 .rodata.str1.4
                0x000010c0       0x40 /b/main.cpp.o
                                 0x20 (size before relaxing)
 .rodata.str1.4
                0x00001100        0x0 /b/libnet.a(net.o)
                                 0x20 (size before relaxing)
";

fn report() -> FineGrainedSymbolMap {
    let rows = vec![
        (0x1000, 0x80, 'T', "__subdf3".to_string()),
        (0x1000, 0x80, 'T', "__aeabi_dsub".to_string()),
        (0x1040, 0x10, 'T', "nested".to_string()),
        (0x1080, 0x40, 'T', "main".to_string()),
        (0x1180, 0x10, 'T', "from_nowhere".to_string()),
    ];
    let names = rows.iter().map(|r| r.3.clone()).collect();
    let table = SectionTable::new(
        vec![ElfSection {
            name: ".text".into(),
            addr: 0x1000,
            load_addr: 0x1000,
            size: 0x200,
            has_contents: true,
            writable: false,
            executable: true,
        }],
        false,
    );
    build_fine_grained_map_with_synth(
        String::new(),
        None,
        rows,
        names,
        PlacementInput {
            ranges: parse_linker_map(MAP),
            table: &table,
            synth_demangled: &[],
            cref: &BTreeMap::new(),
            fills: Vec::new(),
        },
    )
}

fn row(name: &str, flash: u64) -> RollupRow {
    RollupRow {
        name: name.to_string(),
        flash,
        ram: 0,
    }
}

#[test]
fn archives_add_up_to_the_total() {
    let FineGrainedSymbolMap {
        rollups,
        total_flash,
        ..
    } = report();
    assert_eq!(
        rollups.by_archive,
        [
            row("libgcc.a", 0x80),
            row(NO_ARCHIVE, 0x60),
            row("libnet.a", 0x20),
            row(UNATTRIBUTED, 0x10),
        ]
    );
    let sum: u64 = rollups.by_archive.iter().map(|row| row.flash).sum();
    assert_eq!(sum, total_flash);
}

#[test]
fn objects_are_named_with_their_archive() {
    let rollups = report().rollups;
    let names: Vec<_> = rollups.by_object.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "libgcc.a:sub.o",
            "main.cpp.o",
            "libnet.a:net.o",
            UNATTRIBUTED
        ]
    );
}

#[test]
fn a_cut_table_still_shows_the_rest_and_the_total() {
    let rollups = report().rollups;
    assert_eq!(
        table(&rollups.by_archive, 1),
        [
            row("libgcc.a", 0x80),
            row("(3 more)", 0x90),
            row("Total", 0x110),
        ]
    );
    assert_eq!(table(&rollups.by_archive, 9).len(), 5);
}

#[test]
fn the_check_finds_sums_that_are_too_large() {
    let mut map = report();
    assert_eq!(check_report(&map), Vec::<String>::new());
    map.sections[0].bytes += 0x1000;
    map.rollups.by_object[0].flash += 1;
    let broken = check_report(&map);
    assert_eq!(broken.len(), 3, "{broken:?}");
    assert!(broken[2].contains("section contributions"), "{broken:?}");
    assert!(broken[0].contains("its objects have"), "{broken:?}");
    assert!(broken[1].contains("by_object adds up to"), "{broken:?}");
}
