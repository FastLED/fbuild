//! Rows recognised by their shape, not by their name (FastLED/fbuild#2685).

use super::*;

fn rows(map: &str) -> Vec<(String, String, u64, u64)> {
    parse_linker_map(&format!("Linker script and memory map\n\n{map}"))
        .into_iter()
        .map(|r| (r.output_section, r.input_section, r.addr, r.size))
        .collect()
}

fn row(output: &str, input: &str, addr: u64, size: u64) -> (String, String, u64, u64) {
    (output.to_string(), input.to_string(), addr, size)
}

#[test]
fn common_rows_are_attributed() {
    let map = "\
.bss            0x00800200      0x11d
 *(.bss)
 .bss.a         0x00800200       0x10 main.o
 *fill*         0x00800210        0x1
 COMMON         0x00800211        0x4 /avr/libc.a(malloc.o)
                0x00800211                __flp
";
    assert_eq!(
        rows(map),
        [
            row(".bss", ".bss.a", 0x80_0200, 0x10),
            row(".bss", "COMMON", 0x80_0211, 4),
        ]
    );
}

#[test]
fn sections_without_a_leading_dot_keep_their_name() {
    let map = "\
LOAD /tc/crt1.o
.text           0x42000000       0x20
 .text          0x42000000       0x20 a.o
rom_start       0x42000020       0x40
 .vectors       0x42000020       0x40 b.o
a_very_long_section_name
                0x42000060       0x10
 text           0x42000060       0x10 c.o
OUTPUT(firmware.elf elf32-littleriscv)
";
    assert_eq!(
        rows(map),
        [
            row(".text", ".text", 0x4200_0000, 0x20),
            row("rom_start", ".vectors", 0x4200_0020, 0x40),
            row("a_very_long_section_name", "text", 0x4200_0060, 0x10),
        ]
    );
}

/// Padding is emitted like a row but owns no object (FastLED/fbuild#2666).
#[test]
fn linker_padding_is_reported_with_its_output_section() {
    let map = "\
.text           0xa0     0x40
 .text          0xa0      0x2a a.o
 *fill*         0xca        0x2
 .text          0xcc      0x14 b.o
";
    let layout = parse_linker_layout(&format!("Linker script and memory map\n\n{map}"));
    assert_eq!(
        layout.fills,
        [FillSpan {
            output_section: ".text".to_string(),
            addr: 0xca,
            size: 2,
        }]
    );
    // The ranges still cut the row before the padding.
    assert_eq!(layout.ranges.len(), 2);
    assert_eq!((layout.ranges[0].addr, layout.ranges[0].size), (0xa0, 0x2a));
}

/// A fill outside its own section is a `--gc-sections` tombstone.
#[test]
fn padding_outside_the_section_is_dropped() {
    let map = "\
.text           0x4000     0x40
 *fill*         0x0          0x8
 .text          0x4000     0x40 a.o
.bss            0x800000   0x10
 *fill*         0x900000   0x4
 .bss           0x800000   0x10 a.o
";
    assert!(
        parse_linker_layout(&format!("Linker script and memory map\n\n{map}"))
            .fills
            .is_empty()
    );
}

#[test]
fn discarded_input_sections_belong_to_no_output_section() {
    let map = "\
.data           0x20000000       0x10
 .data          0x20000000       0x10 a.o

/DISCARD/
 .note          0x20000010       0x24 b.o
";
    assert_eq!(rows(map), [row(".data", ".data", 0x2000_0000, 0x10)]);
}
