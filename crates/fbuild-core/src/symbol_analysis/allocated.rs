//! Keep only the map ranges that occupy target memory (FastLED/fbuild#2613).

use std::collections::BTreeSet;

use super::InputSectionRange;

/// Drop ranges whose output section is not in `allocated`, the names of the
/// ELF's `SHF_ALLOC` sections.
///
/// `.debug_*`, `.comment` and `.riscv.attributes` have no address: the map
/// lists their file offsets, counted from 0. On a chip whose flash also starts
/// at 0 those offsets overlap real code and would win the address lookup. The
/// map has no section flags, so the ELF has to say which sections are real.
pub fn retain_allocated_ranges(
    mut ranges: Vec<InputSectionRange>,
    allocated: &BTreeSet<String>,
) -> Vec<InputSectionRange> {
    ranges.retain(|range| allocated.contains(&range.output_section));
    ranges
}

/// Drop fills whose output section is not in `allocated`, for the same reason
/// as [`retain_allocated_ranges`]: a `.debug_*` section's padding is not part
/// of the image whatever its addresses look like (FastLED/fbuild#2666).
pub fn retain_allocated_fills(
    mut fills: Vec<super::FillSpan>,
    allocated: &BTreeSet<String>,
) -> Vec<super::FillSpan> {
    fills.retain(|fill| allocated.contains(&fill.output_section));
    fills
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol_analysis::{build_fine_grained_map, parse_linker_map};

    /// From a CH32V003 map; `.debug_info` is shaped like the AVR ones.
    const MAP: &str = "\
Linker script and memory map

.text           0x000000a0     0x290c
 .text          0x000000a0      0xc4a cceMyB7Q.ltrans0.ltrans.o
 .text          0x00000cea       0x20 /tc/rv32ec/ilp32e/libgcc.a(save-restore.o)

.comment        0x00000000       0x2a
 .comment       0x0000000c       0x2a cceMyB7Q.ltrans0.ltrans.o

.riscv.attributes
                0x00000000       0x2e
 .riscv.attributes
                0x00000453       0x21 /tc/rv32ec/ilp32e/libnosys.a(read.o)

.debug_info     0x00000000      0x900
 .debug_info    0x00000200      0x100 /tc/avr5/libgcc.a(_exit.o)
";

    fn allocated(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn flash_at_zero_symbols_keep_their_text_object() {
        let ranges = retain_allocated_ranges(parse_linker_map(MAP), &allocated(&[".text"]));
        let rows = vec![
            // Inside the `.riscv.attributes` offsets.
            (0x45a, 0x10, 'T', "pinmap_pinout".to_string()),
            // Inside the `.debug_info` offsets.
            (0x210, 0x40, 'T', "in_debug_info".to_string()),
            // Past the end of both: the lookup used to return nothing.
            (0x800, 0x40, 'T', "after_metadata".to_string()),
        ];
        let names = rows.iter().map(|row| row.3.clone()).collect();
        let map = build_fine_grained_map("fw.elf".into(), None, rows, names, ranges);
        assert_eq!(map.symbols.len(), 3);
        for symbol in &map.symbols {
            assert_eq!(
                (
                    symbol.archive.as_deref(),
                    symbol.object.as_deref(),
                    symbol.output_section.as_deref()
                ),
                (None, Some("[LTO partition 0]"), Some(".text")),
                "{}",
                symbol.mangled
            );
        }
    }

    /// An unknown name is judged by the flag, not by what it looks like.
    #[test]
    fn allocation_decides_not_the_section_name() {
        let map = "\
Linker script and memory map
.highcode       0x20000000       0x10
 .highcode      0x20000000       0x10 fast.o
.vendor_info    0x00000000       0x10
 .vendor_info   0x00000004       0x0c meta.o
";
        let kept = retain_allocated_ranges(parse_linker_map(map), &allocated(&[".highcode"]));
        let objects: Vec<&str> = kept.iter().map(|range| range.object.as_str()).collect();
        assert_eq!(objects, ["fast.o"]);
    }

    /// ld puts the address on its own line after a name of 15 or more
    /// characters.
    #[test]
    fn wrapped_output_section_header_starts_a_new_section() {
        let ranges = parse_linker_map(MAP);
        let read = ranges
            .iter()
            .find(|range| range.object == "read.o")
            .expect("the .riscv.attributes row");
        assert_eq!(read.output_section, ".riscv.attributes");
        assert_eq!(read.archive.as_deref(), Some("libnosys.a"));
    }

    /// From an ESP32-S3 map: `.rtc_noinit` is empty and not allocated, so a
    /// row left under that name would lose its attribution in the filter.
    #[test]
    fn row_under_a_wrapped_header_survives_the_filter() {
        let map = "\
Linker script and memory map
.rtc_noinit     0x50000200        0x0
                0x50000200                        . = ALIGN (0x4)

.rtc.force_slow
                0x50000200       0x20
                0x50000200                        . = ALIGN (0x4)
 .rtc.force_slow.0
                0x50000200       0x20 /sdk/libesp_hw_support.a(sleep_modes.c.obj)
";
        let kept = retain_allocated_ranges(parse_linker_map(map), &allocated(&[".rtc.force_slow"]));
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].output_section, ".rtc.force_slow");
        assert_eq!(kept[0].object, "sleep_modes.c.obj");
    }
}
