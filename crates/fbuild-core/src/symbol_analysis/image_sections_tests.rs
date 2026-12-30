use super::*;

const X: u8 = 1;
const W: u8 = 2;
const NOBITS: u8 = 4;

fn section(name: &str, addr: u64, load_addr: u64, size: u64, flags: u8) -> ElfSection {
    ElfSection {
        name: name.to_string(),
        addr,
        load_addr,
        size,
        has_contents: flags & NOBITS == 0,
        writable: flags & W != 0,
        executable: flags & X != 0,
    }
}

fn placed(table: &SectionTable) -> Vec<(String, bool, bool)> {
    table
        .to_report()
        .into_iter()
        .map(|s| (s.name, s.in_image, s.in_ram))
        .collect()
}

fn expect(rows: &[(&str, bool, bool)]) -> Vec<(String, bool, bool)> {
    rows.iter()
        .map(|(name, image, ram)| ((*name).to_string(), *image, *ram))
        .collect()
}

#[test]
fn esp32s3_external_ram_window_is_not_static_ram() {
    let table = SectionTable::new(
        vec![
            section(".flash.text", 0x4200_0020, 0x4200_0020, 1024, X),
            section(
                ".ext_ram.dummy",
                0x3c00_0020,
                0x3c00_0020,
                2_097_120,
                W | NOBITS,
            ),
            section(".ext_ram.bss", 0x3c20_0000, 0x3c20_0000, 64, W | NOBITS),
        ],
        false,
    );
    assert_eq!(table.ram_bytes(), 64);
}

#[test]
fn map_only_reports_do_not_invent_physical_totals() {
    let report = crate::symbol_analysis::build_fine_grained_map(
        "fw".into(),
        None,
        vec![(0, 100, 'T', "entry".into())],
        vec!["entry".into()],
        Vec::new(),
    );
    assert_eq!(report.total_flash, 100);
    assert_eq!(report.image_flash, None);
    assert_eq!(report.static_ram, None);
}

#[test]
fn equal_load_and_run_addresses_do_not_hide_writable_data() {
    let table = SectionTable::new(
        vec![
            section(".init_array", 0x29ac, 0x29ac, 4, W),
            section(".ota", 0x1000_0100, 0x1000_0100, 16, W),
            section(".partition", 0x1000_28f4, 0x1000_28f4, 8, W),
            section(".data", 0x2000_0000, 0x2000_0000, 256, W),
            section(".text.headers", 0x6000_0000, 0x6000_0000, 64, W),
        ],
        false,
    );
    assert_eq!(table.ram_bytes(), 256);
    assert_eq!(table.image_bytes(), 348);
    assert_eq!(
        table.place_symbol(0x6000_0000, 'D').unwrap().region,
        MemoryRegion::Flash
    );
}

#[test]
fn writable_constructor_tables_in_sram_count_as_static_ram() {
    let table = SectionTable::new(
        vec![
            section(".data", 0x2000_0000, 0x2000_0000, 256, W),
            section(".init_array", 0x2000_0100, 0x2000_0100, 4, W),
            section(".preinit_array", 0x2000_0104, 0x2000_0104, 4, W),
            section(".fini_array", 0x2000_0108, 0x2000_0108, 4, W),
        ],
        false,
    );
    assert_eq!(table.ram_bytes(), 268);
    assert!(table.place_pool(".init_array").unwrap().in_ram);
}

#[test]
fn exhausted_overlay_binding_falls_back_to_address_placement() {
    let mut table = SectionTable::new(
        vec![
            section(".small", 64, 0, 64, X),
            section(".large", 64, 256, 256, X),
        ],
        false,
    );
    let row = (64, 8, 'T', "duplicate".into());
    table.bind_symbol(&row, 1);
    let placed = table.place_rows(&[row.clone(), row]);
    assert_eq!(
        placed[0].as_ref().unwrap().section.as_deref(),
        Some(".large")
    );
    assert_eq!(
        placed[1].as_ref().unwrap().section.as_deref(),
        Some(".small")
    );
}

#[test]
fn elf_section_identity_beats_overlay_size_and_address() {
    use crate::symbol_analysis::{PlacementInput, build_fine_grained_map_with_synth, check_report};
    let mut table = SectionTable::new(
        vec![
            section(".small", 64, 0, 64, X),
            section(".large", 64, 256, 256, X),
        ],
        false,
    );
    let rows = vec![(64, 128, 'T', "wide".into()), (64, 8, 'T', "short".into())];
    for row in &rows {
        table.bind_symbol(row, 1);
    }
    let report = build_fine_grained_map_with_synth(
        "fw".into(),
        None,
        rows,
        vec!["wide".into(), "short".into()],
        PlacementInput {
            ranges: vec![],
            table: &table,
            synth_demangled: &[],
            cref: &BTreeMap::new(),
            fills: Vec::new(),
        },
    );
    assert!(
        report
            .symbols
            .iter()
            .all(|row| row.output_section.as_deref() == Some(".large"))
    );
    assert_eq!(check_report(&report), Vec::<String>::new());
}

#[test]
fn flash_config_does_not_turn_xip_code_into_ram() {
    let table = SectionTable::new(
        vec![
            section(".flash_config", 0, 0, 16, 0),
            section(".text", 16, 16, 512, X),
            section(".task_stacks", 1024, 1024, 64, W | NOBITS),
            section(".heap_storage", 2048, 2048, 32, W | NOBITS),
        ],
        false,
    );
    assert_eq!(table.ram_bytes(), 96);
}

#[test]
fn discarded_string_at_dram_end_is_not_a_live_contribution() {
    // ESP32-S3 ld lists a merged-away string at _data_end, outside .dram0.data.
    let table = SectionTable::new(
        vec![section(".dram0.data", 0x3fc9_dd00, 0x3fc9_dd00, 0x5c8c, W)],
        false,
    );
    let row = |addr, size| InputSectionRange {
        addr,
        size,
        output_section: ".dram0.data".into(),
        input_section: ".rodata.spi_flash_os_check_yield.str1.1".into(),
        merged: Vec::new(),
        archive: Some("libspi_flash.a".into()),
        object: "spi_flash_os_func_app.c.obj".into(),
    };
    let ranges = [
        row(0x3fc9_fd9c, 40),
        row(0x3fc9_fdc4, 20),
        row(0x3fca_398c, 68),
    ];
    let rows = crate::symbol_analysis::rollup_sections(&ranges, &table);
    assert_eq!(rows[0].bytes, 60);
}

#[test]
fn overlapping_tls_map_range_does_not_claim_bss() {
    use crate::symbol_analysis::{PlacementInput, build_fine_grained_map_with_synth, check_report};
    let table = SectionTable::new(
        vec![
            section(".tbss", 64, 64, 16, W | NOBITS),
            section(".bss", 64, 64, 32, W | NOBITS),
            section(".bss", 128, 128, 32, W | NOBITS),
        ],
        false,
    );
    let range = |name: &str, object: &str| InputSectionRange {
        addr: 64,
        size: 4,
        output_section: name.into(),
        input_section: name.into(),
        merged: Vec::new(),
        archive: None,
        object: object.into(),
    };
    let report = build_fine_grained_map_with_synth(
        "fw".into(),
        None,
        vec![(64, 4, 'B', "a".into()), (128, 4, 'B', "b".into())],
        vec!["a".into(), "b".into()],
        PlacementInput {
            ranges: vec![range(".bss", "a.o"), range(".tbss", "tls.o")],
            table: &table,
            synth_demangled: &[],
            cref: &BTreeMap::new(),
            fills: Vec::new(),
        },
    );
    assert_eq!(report.symbols[0].object.as_deref(), Some("a.o"));
    assert_eq!(report.output_sections[2].attributed, 4);
    assert_eq!(check_report(&report), Vec::<String>::new());
}

/// Arduino-Pico marks `.data` executable: functions in it run from RAM.
#[test]
fn rp2040_code_and_data_copied_to_ram_count_in_both() {
    let table = SectionTable::new(
        vec![
            section(".boot2", 0x1000_0000, 0x1000_0000, 256, X),
            section(".text", 0x1000_0100, 0x1000_0100, 60_000, X),
            section(".data", 0x2000_00c0, 0x1001_4000, 3_224, X | W),
            section(".bss", 0x2000_1000, 0x2000_1000, 2_000, W | NOBITS),
            section(".heap", 0x2000_2000, 0x2000_2000, 2_048, W | NOBITS),
            section(".stack1_dummy", 0x2004_0000, 0x2004_0000, 2_048, W | NOBITS),
        ],
        false,
    );
    assert_eq!(
        placed(&table),
        expect(&[
            (".boot2", true, false),
            (".text", true, false),
            (".data", true, true),
            (".bss", false, true),
            (".heap", false, false),
            (".stack1_dummy", false, false),
        ])
    );
    assert_eq!(table.image_bytes(), 256 + 60_000 + 3_224);
    assert_eq!(table.ram_bytes(), 3_224 + 2_000);
}

/// Teensy 4 flags its flash header writable and runs code from ITCM at 0.
#[test]
fn teensy4_header_is_flash_and_itcm_code_is_both() {
    let table = SectionTable::new(
        vec![
            section(".text.headers", 0x6000_0000, 0x6000_0000, 5_120, W),
            section(".text.itcm", 0, 0x6000_1a40, 28_740, X | W),
        ],
        false,
    );
    assert_eq!(
        placed(&table),
        expect(&[(".text.itcm", true, true), (".text.headers", true, false)])
    );
}

/// ESP32 RAM sections have equal load and run addresses, and `.flash.rodata`
/// is flagged writable (FastLED/fbuild#1832).
#[test]
fn esp32_flash_is_told_by_name_and_everything_else_is_ram() {
    let table = SectionTable::new(
        vec![
            section(".iram0.text", 0x4037_4000, 0x4037_4000, 60_000, X | W),
            section(".dram0.data", 0x3fc9_0000, 0x3fc9_0000, 14_776, W),
            section(
                ".flash_rodata_dummy",
                0x3c00_0000,
                0x3c00_0000,
                196_608,
                W | NOBITS,
            ),
            section(".flash.rodata", 0x3c03_0000, 0x3c03_0000, 68_944, W),
            section(".eh_frame", 0x3c04_0d50, 0x3c04_0d50, 2_748, 0),
            section(".flash.text", 0x4200_0020, 0x4200_0020, 100_000, X),
        ],
        false,
    );
    assert_eq!(
        placed(&table),
        expect(&[
            (".flash_rodata_dummy", false, false),
            (".flash.rodata", true, false),
            (".eh_frame", true, false),
            (".dram0.data", true, true),
            (".iram0.text", true, true),
            (".flash.text", true, false),
        ])
    );
    // Without a map: the letter `d` alone would say RAM.
    let msg = table.place_symbol(0x3c03_0010, 'd').unwrap();
    assert_eq!(
        (msg.region, msg.in_image, msg.in_ram),
        (MemoryRegion::Flash, true, false)
    );
}

/// EEPROM, fuses and lock bits are neither flash nor RAM (FastLED/fbuild#2688).
#[test]
fn avr_eeprom_fuses_and_lock_bits_are_neither_flash_nor_ram() {
    let table = SectionTable::new(
        vec![
            section(".text", 0, 0, 258, X),
            section(".data", 0x80_0100, 0x102, 40, W),
            section(".bss", 0x80_0128, 0x80_0128, 10, W | NOBITS),
            // megaAVR 0-series: flash seen through the data space.
            section(".rodata", 0x80_8000, 0x8000, 64, 0),
            section(".eeprom", 0x81_0000, 0x81_0000, 64, W),
            section(".fuse", 0x82_0000, 0x82_0000, 3, W),
            section(".lock", 0x83_0000, 0x83_0000, 1, W),
        ],
        true,
    );
    assert_eq!(table.image_bytes(), 258 + 40 + 64);
    assert_eq!(table.ram_bytes(), 50);
    let fuse = table.place_symbol(0x82_0000, 'D').unwrap();
    assert_eq!(
        (fuse.region, fuse.in_image, fuse.in_ram),
        (MemoryRegion::Nvm, false, false)
    );
    assert_eq!(fuse.section.as_deref(), Some(".fuse"));
}

/// RISC-V puts small data in its own addressing space and `nm` prints it with
/// its own letters; a report that did not know them dropped the row
/// (FastLED/fbuild#2680).
#[test]
fn risc_v_small_data_letters_are_placed_not_dropped() {
    let table = SectionTable::new(
        vec![
            section(".sdata", 0x80_1000, 0x80_1000, 64, W),
            section(".sbss", 0x80_1040, 0x80_1040, 64, W | NOBITS),
            section(".srodata", 0x80_1080, 0x80_1080, 64, 0),
        ],
        true,
    );
    for (letter, region) in [
        ('G', MemoryRegion::Ram),
        ('g', MemoryRegion::Ram),
        ('S', MemoryRegion::Ram),
        ('s', MemoryRegion::Ram),
        ('n', MemoryRegion::Flash),
    ] {
        let addr = if letter == 'n' { 0x80_1080 } else { 0x80_1000 };
        let place = table.place_symbol(addr, letter).unwrap();
        assert_eq!(place.region, region, "{letter}");
        // Initialised data lives in the image and takes RAM (FastLED/fbuild#2659).
        assert_eq!(place.in_ram, region == MemoryRegion::Ram, "{letter}");
    }
}

/// Rows made from a map range follow the kind of their output section.
#[test]
fn pools_are_placed_by_their_section() {
    let table = SectionTable::new(
        vec![
            section(".flash.text", 0x4200_0020, 0x4200_0020, 64, X),
            section(".flash.rodata", 0x3c00_0000, 0x3c00_0000, 64, W),
            section(".iram0.text", 0x4037_4000, 0x4037_4000, 64, X | W),
            section(".dram0.data", 0x3fc9_0000, 0x3fc9_0000, 64, W),
            section(".dram0.bss", 0x3fc9_1000, 0x3fc9_1000, 64, W | NOBITS),
        ],
        false,
    );
    for (name, region, sym_type) in [
        (".flash.text", MemoryRegion::Flash, 'r'),
        (".flash.rodata", MemoryRegion::Flash, 'r'),
        (".iram0.text", MemoryRegion::Flash, 'W'),
        (".dram0.data", MemoryRegion::Ram, 'd'),
        (".dram0.bss", MemoryRegion::Ram, 'b'),
    ] {
        let place = table.place_pool(name).unwrap();
        assert_eq!((place.region, place.sym_type), (region, sym_type), "{name}");
    }
    assert_eq!(table.place_pool(".debug_info"), None);
}

/// ESP8266 keeps constants in RAM; only `.irom0.text` stays in flash.
#[test]
fn esp8266_rodata_takes_ram() {
    let table = SectionTable::new(
        vec![
            section(".rodata", 0x3ffe_8400, 0x3ffe_8400, 1_000, 0),
            section(".text1", 0x4010_0000, 0x4010_0000, 26_000, X),
            section(".irom0.text", 0x4020_1010, 0x4020_1010, 234_973, X),
        ],
        false,
    );
    assert_eq!(
        placed(&table),
        expect(&[
            (".rodata", true, true),
            (".text1", true, true),
            (".irom0.text", true, false),
        ])
    );
}

/// The layout Arduino-Pico links for thread-local variables: `.bss` starts
/// inside `.tbss` (FastLED/fbuild#2688).
#[test]
fn tbss_takes_no_ram_and_hides_no_bss_variable() {
    let table = SectionTable::new(
        vec![
            section(".tdata", 0x2000_12f8, 0x1001_4510, 4, W),
            section(".tbss", 0x2000_12fc, 0x2000_12fc, 16, W | NOBITS),
            section(".bss", 0x2000_1300, 0x2000_1300, 5_124, W | NOBITS),
        ],
        false,
    );
    assert_eq!(
        placed(&table),
        expect(&[
            (".tdata", true, true),
            (".tbss", false, false),
            (".bss", false, true),
        ])
    );
    let first = table.place_symbol(0x2000_1300, 'B').unwrap();
    assert_eq!(first.section.as_deref(), Some(".bss"));
}

/// Equal byte counts must not reorder between runs (FastLED/fbuild#2674):
/// the same rows fed in a different order roll up identically, and ties land
/// in `(archive, object, output_section)` order, so two `report.json` files
/// of the same build diff cleanly instead of shuffling tied entries.
#[test]
fn equal_byte_counts_roll_up_in_one_order_whatever_the_input_order() {
    let table = SectionTable::new(
        vec![
            section(".text", 0x1000, 0x1000, 0x400, X),
            section(".rodata", 0x2000, 0x2000, 0x100, X),
        ],
        false,
    );
    let row =
        |archive: Option<&str>, object: &str, addr: u64, bytes: u64, out: &str| InputSectionRange {
            addr,
            size: bytes,
            output_section: out.to_string(),
            input_section: format!("{out}.{object}"),
            merged: Vec::new(),
            archive: archive.map(|a| a.to_string()),
            object: object.to_string(),
        };
    // Five buckets tie at 0x40 and one does not, so a size-only sort is free
    // to shuffle the five however it likes.
    let rows = vec![
        row(Some("libb.a"), "b.o", 0x1000, 0x40, ".text"),
        row(None, "sketch.cpp.o", 0x1040, 0x40, ".text"),
        row(Some("liba.a"), "z.o", 0x1080, 0x40, ".text"),
        row(Some("liba.a"), "a.o", 0x10c0, 0x40, ".text"),
        row(Some("liba.a"), "a.o", 0x2000, 0x40, ".rodata"),
        row(Some("libc.a"), "c.o", 0x2040, 0x80, ".rodata"),
    ];
    let rolled = |rows: &[InputSectionRange]| {
        crate::symbol_analysis::rollup_sections(rows, &table)
            .into_iter()
            .map(|s| (s.archive, s.object, s.output_section, s.bytes))
            .collect::<Vec<_>>()
    };
    let expected = vec![
        (
            Some("libc.a".to_string()),
            "c.o".to_string(),
            ".rodata".to_string(),
            0x80,
        ),
        (None, "sketch.cpp.o".to_string(), ".text".to_string(), 0x40),
        (
            Some("liba.a".to_string()),
            "a.o".to_string(),
            ".rodata".to_string(),
            0x40,
        ),
        (
            Some("liba.a".to_string()),
            "a.o".to_string(),
            ".text".to_string(),
            0x40,
        ),
        (
            Some("liba.a".to_string()),
            "z.o".to_string(),
            ".text".to_string(),
            0x40,
        ),
        (
            Some("libb.a".to_string()),
            "b.o".to_string(),
            ".text".to_string(),
            0x40,
        ),
    ];
    assert_eq!(rolled(&rows), expected);
    let reversed: Vec<_> = rows.iter().cloned().rev().collect();
    assert_eq!(rolled(&reversed), expected);
    let interleaved: Vec<_> = [5, 2, 0, 4, 1, 3]
        .into_iter()
        .map(|i| rows[i].clone())
        .collect();
    assert_eq!(rolled(&interleaved), expected);
}
