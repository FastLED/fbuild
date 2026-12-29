use crate::symbol_analysis::{
    ElfSection, PlacementInput, SectionTable, build_fine_grained_map,
    build_fine_grained_map_with_synth, check_report, parse_linker_map, rollup_sections,
};

/// From an ESP32-C6 map (GNU ld 2.45): the first row has the whole pool.
const NEW_LD: &str = "\
Linker script and memory map

.flash.rodata   0x42000000     0x1020
 .rodata._ZN2fl3fooEv.str1.4
                0x42000000     0x1000 /b/main.cpp.o
                                 0x40 (size before relaxing)
 .rodata.table  0x42001000       0x20 /b/main.cpp.o
 .rodata.str1.4
                0x42001020        0x0 /b/libwifi.a(wifi.o)
                               0x1000 (size before relaxing)
 .rodata.bar.str1.4
                0x42001020        0x0 /b/libnet.a(net.o)
                                0xfc0 (size before relaxing)
 .rodata.cst4   0x42001020        0x0 /b/libnet.a(net.o)
                                  0x8 (size before relaxing)
";

/// From an ESP32-S3 map (GNU ld 2.43): the rows of merged strings overlap
/// each other and the row that follows.
const OLD_LD: &str = "\
Linker script and memory map

.dram0.data     0x3fc96f20      0x100
 .rodata.a.str1.1
                0x3fc96f20       0x46 /b/libx.a(a.o)
 .rodata.b.str1.1
                0x3fc96f20       0x52 /b/libx.a(b.o)
 .rodata.__func__$0
                0x3fc96f20       0x20 /b/libx.a(b.o)
 *fill*         0x3fc96f40        0x4
 .rodata.c.str1.1
                0x3fc96f44       0xdc /b/liby.a(c.o)
                                 0x18 (size before relaxing)
";

#[test]
fn same_suffix_pools_keep_their_own_contributors() {
    let ranges = parse_linker_map(
        "Linker script and memory map
.rodata 0x1000 0x30
 .rodata.str1.1 0x1000 0x10 a.o
  0x8 (size before relaxing)
 .rodata.str1.1 0x1000 0x8 b.o
 .rodata.str1.1 0x1010 0x20 c.o
  0x10 (size before relaxing)
 .rodata.str1.1 0x1030 0x0 d.o
  0x10 (size before relaxing)
",
    );
    assert_eq!(ranges.len(), 2);
    let shares = |i: usize| {
        ranges[i]
            .merged
            .iter()
            .map(|s| (s.object.clone(), s.bytes))
            .collect::<Vec<_>>()
    };
    assert_eq!(shares(0), [("a.o".into(), 8), ("b.o".into(), 8)]);
    assert_eq!(shares(1), [("c.o".into(), 16), ("d.o".into(), 16)]);
}

#[test]
fn identical_inputs_can_fold_without_leader_growth_at_zero() {
    let ranges = parse_linker_map(
        "Linker script and memory map
.rodata 0x0 0x8
 .rodata.str1.1 0x0 0x8 a.o
 .rodata.str1.1 0x0 0x0 b.o
  0x8 (size before relaxing)
 .rodata.str1.1 0x0 0x8 dead.o
",
    );
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].merged.len(), 2);
    assert_eq!(ranges[0].merged[1].object, "b.o");
    assert_eq!(ranges[0].merged[1].bytes, 4);
}

#[test]
fn code_named_like_a_pool_stays_a_function() {
    let map = build_fine_grained_map(
        String::new(),
        None,
        vec![],
        vec![],
        parse_linker_map(
            "Linker script and memory map
.text 0x1000 0x20
 .text.cst4 0x1000 0x20 main.o
",
        ),
    );
    assert_eq!(map.symbols[0].mangled, "cst4");
}

fn rolled_up(map: &str) -> Vec<(String, u64)> {
    let ranges = parse_linker_map(map);
    let table = SectionTable::from_names(&ranges);
    rollup_sections(&ranges, &table)
        .into_iter()
        .map(|s| (s.object, s.bytes))
        .collect()
}

#[test]
fn a_pool_is_shared_by_what_each_object_put_in() {
    // 0x1000 bytes from 0x40 + 0x1000 + 0xfc0, and 0x20 of its own.
    let shares = rolled_up(NEW_LD);
    let bytes = |object: &str| shares.iter().find(|(o, _)| o == object).unwrap().1;
    assert_eq!(bytes("main.cpp.o"), 0x20 + 0x20);
    assert_eq!(bytes("wifi.o"), 0x800);
    assert_eq!(bytes("net.o"), 0x7e0);
}

#[test]
fn a_pool_is_not_named_after_a_function() {
    let map = build_fine_grained_map(
        String::new(),
        None,
        Vec::new(),
        Vec::new(),
        parse_linker_map(NEW_LD),
    );
    let pool = &map.symbols[0];
    assert_eq!(pool.mangled, "[merged strings] .flash.rodata");
    assert_eq!((pool.size, pool.object.as_deref()), (0x1000, None));
}

#[test]
fn overlapping_pool_checks_each_contributor_even_when_the_total_is_right() {
    let table = SectionTable::new(
        vec![ElfSection {
            name: ".dram0.data".into(),
            addr: 0x3fc96f20,
            load_addr: 0x3c000000,
            size: 0x100,
            has_contents: true,
            writable: true,
            executable: false,
        }],
        false,
    );
    let mut report = build_fine_grained_map_with_synth(
        String::new(),
        None,
        Vec::new(),
        Vec::new(),
        PlacementInput {
            ranges: parse_linker_map(OLD_LD),
            table: &table,
            synth_demangled: &[],
            cref: &Default::default(),
            fills: Vec::new(),
        },
    );
    assert_eq!(report.output_sections[0].attributed, 0xfc);
    assert_eq!(check_report(&report), Vec::<String>::new());
    report.sections[0].bytes += 1;
    report.sections[1].bytes -= 1;
    let broken = check_report(&report);
    assert_eq!(broken.len(), 2, "{broken:?}");
    assert!(broken.iter().all(|s| s.contains("section contributions")));
}

#[test]
fn overlapping_rows_add_up_to_no_more_than_the_section() {
    let shares = rolled_up(OLD_LD);
    assert_eq!(shares.iter().map(|(_, bytes)| bytes).sum::<u64>(), 0xfc);
    let bytes = |object: &str| shares.iter().find(|(o, _)| o == object).unwrap().1;
    // 0xdc bytes from 0x46 + 0x52 + 0x18.
    assert_eq!(bytes("c.o"), 0xdc - 0xdc * (0x46 + 0x52) / 0xb0);
    assert_eq!(bytes("a.o"), 0xdc * 0x46 / 0xb0);
}
