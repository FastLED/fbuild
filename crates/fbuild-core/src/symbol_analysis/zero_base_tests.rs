//! Rows placed at address 0 (FastLED/fbuild#2620). An output section that
//! itself starts at 0 holds real rows there; in any other section a row at
//! 0 is a `--gc-sections` tombstone (FastLED/fbuild#417).

use super::*;

/// Trimmed from a real Teensy 3.6 map: flash starts at 0 and the vector
/// table is the first row of `.text`.
const TEENSY36_MAP: &str = "\
Linker script and memory map

.text           0x0000000000000000    0x420c4
                0x0000000000000000                . = 0x0
 *(.vectors)
 .vectors       0x0000000000000000      0x1d0 /tmp/.lto-tmp/ccqXQeF5.ltrans0.ltrans.o
                0x0000000000000000                _VectorsFlash
 .text.startup  0x00000000000001d0      0x100 /tmp/.lto-tmp/ccqXQeF5.ltrans0.ltrans.o
";

#[test]
fn first_row_of_a_section_that_starts_at_zero_is_kept() {
    let ranges = parse_linker_map(TEENSY36_MAP);
    assert_eq!(ranges.len(), 2);
    assert_eq!((ranges[0].addr, ranges[0].size), (0, 0x1d0));
    assert_eq!(ranges[0].input_section, ".vectors");

    let map = build_fine_grained_map(
        "firmware.elf".to_string(),
        None,
        vec![(0, 0x1d0, 'T', "_VectorsFlash".to_string())],
        vec!["_VectorsFlash".to_string()],
        ranges,
    );
    let sym = &map.symbols[0];
    assert_eq!(sym.output_section.as_deref(), Some(".text"));
    assert_eq!(sym.object.as_deref(), Some("ccqXQeF5.ltrans0.ltrans.o"));
}

#[test]
fn wrapped_header_of_a_section_that_starts_at_zero_keeps_its_first_row() {
    let text = "\
Linker script and memory map

.text.progmem_and_vectors
                0x00000000      0x400
 .vectors       0x00000000       0x68 /avr/lib/avr5/crtatmega328p.o
";
    let ranges = parse_linker_map(text);
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].output_section, ".text.progmem_and_vectors");
}

#[test]
fn row_at_zero_larger_than_its_section_is_still_a_tombstone() {
    let text = "\
Linker script and memory map

.text           0x00000000      0x100
 .text.dead     0x00000000      0x800 path/libFastLED.a(dead.cpp.o)
 .text.live     0x00000000       0x40 path/libFastLED.a(live.cpp.o)
";
    let ranges = parse_linker_map(text);
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].input_section, ".text.live");
}

#[test]
fn row_at_zero_in_an_empty_section_at_zero_is_dropped() {
    let text = "\
Linker script and memory map

.rela.dyn       0x00000000        0x0
 .rela.text     0x00000000       0x10 path/main.cpp.o
";
    assert!(parse_linker_map(text).is_empty());
}

/// Some linkers list discarded rows in place. One that is smaller than the
/// section is told by its position: address 0 is taken (FastLED/fbuild#2653).
#[test]
fn discarded_row_after_the_first_one_is_dropped() {
    let text = "\
Linker script and memory map

.text           0x00000000     0x1000
 .vectors       0x00000000       0x68 crt.o
 .text.dead     0x00000000       0x20 path/libFastLED.a(dead.cpp.o)
 .text.live     0x00000068       0x40 path/libFastLED.a(live.cpp.o)
";
    let kept: Vec<_> = parse_linker_map(text)
        .into_iter()
        .map(|r| r.input_section)
        .collect();
    assert_eq!(kept, [".vectors", ".text.live"]);
}
