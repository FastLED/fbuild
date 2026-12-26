use crate::symbol_analysis::{
    SectionTable, build_fine_grained_map, parse_linker_map, rollup_sections,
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
fn overlapping_rows_add_up_to_no_more_than_the_section() {
    let shares = rolled_up(OLD_LD);
    assert_eq!(shares.iter().map(|(_, bytes)| bytes).sum::<u64>(), 0xfc);
    let bytes = |object: &str| shares.iter().find(|(o, _)| o == object).unwrap().1;
    // 0xdc bytes from 0x46 + 0x52 + 0x18.
    assert_eq!(bytes("c.o"), 0xdc - 0xdc * (0x46 + 0x52) / 0xb0);
    assert_eq!(bytes("a.o"), 0xdc * 0x46 / 0xb0);
}
