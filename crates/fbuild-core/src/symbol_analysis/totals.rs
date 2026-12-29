//! Region totals for a symbol report (FastLED/fbuild#2615).
//!
//! Rows may share bytes: `nm` lists every alias of a function at the same
//! address and size, some symbols are nested inside another, and the map
//! lists merged string sections at one address. Summing row sizes counts
//! those bytes once per row, which made the attributed flash total larger
//! than the image. The totals are therefore the size of the union of the
//! rows' address ranges.

use super::{FineGrainedSymbol, FineGrainedSymbolMap, Rollups};
use crate::MemoryRegion;

impl FineGrainedSymbolMap {
    /// Set `total_flash` / `total_ram`, the roll-ups and the attributed bytes
    /// of each output section from the current rows. Call after removing rows or changing a
    /// row's region.
    pub fn recompute_totals(&mut self) {
        (self.total_flash, self.total_ram) = region_totals(&self.symbols);
        self.rollups = Rollups::of(self);
        for section in &mut self.output_sections {
            section.attributed = section_coverage(section, &self.symbols);
            // Padding is emitted, but no row explains it (FastLED/fbuild#2666).
            section.unattributed = section
                .size
                .saturating_sub(section.attributed.saturating_add(section.fill_bytes));
        }
    }

    /// Image bytes that no row explains.
    pub fn unattributed_flash(&self) -> u64 {
        self.output_sections
            .iter()
            .filter(|s| s.in_image)
            .map(|s| s.unattributed)
            .sum()
    }

    /// Static RAM bytes that no row explains.
    pub fn unattributed_ram(&self) -> u64 {
        self.output_sections
            .iter()
            .filter(|s| s.in_ram)
            .map(|s| s.unattributed)
            .sum()
    }
}

pub(super) fn section_coverage(
    section: &super::ImageSection,
    symbols: &[FineGrainedSymbol],
) -> u64 {
    // Linker scripts can emit multiple sections with the same name.
    let end = section.addr.saturating_add(section.size);
    covered(
        symbols
            .iter()
            .filter(|s| s.output_section.as_deref() == Some(section.name.as_str()))
            .map(|s| {
                (
                    s.address.max(section.addr),
                    s.address.saturating_add(s.size).min(end),
                )
            })
            .collect(),
    )
}

/// `(total_flash, total_ram)`: for each region, the number of distinct
/// addresses covered by at least one row.
pub(super) fn region_totals(symbols: &[FineGrainedSymbol]) -> (u64, u64) {
    let of = |region: MemoryRegion| {
        covered(
            symbols
                .iter()
                .filter(|s| s.region == region)
                .map(|s| (s.address, s.address.saturating_add(s.size)))
                .collect(),
        )
    };
    (of(MemoryRegion::Flash), of(MemoryRegion::Ram))
}

/// Size of the union of `(start, end)` spans.
pub(super) fn covered(mut spans: Vec<(u64, u64)>) -> u64 {
    spans.sort_unstable();
    let mut total = 0u64;
    let mut reached = 0u64;
    for (start, end) in spans {
        let start = start.max(reached);
        if end > start {
            total = total.saturating_add(end - start);
            reached = end;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use crate::symbol_analysis::{build_fine_grained_map, parse_linker_map};

    fn nm(addr: u64, size: u64, ty: char, name: &str) -> (u64, u64, char, String) {
        (addr, size, ty, name.to_string())
    }

    fn build(
        rows: Vec<(u64, u64, char, String)>,
        map_text: &str,
    ) -> crate::symbol_analysis::FineGrainedSymbolMap {
        let names = rows.iter().map(|r| r.3.clone()).collect();
        build_fine_grained_map(
            "firmware.elf".to_string(),
            None,
            rows,
            names,
            parse_linker_map(map_text),
        )
    }

    #[test]
    fn aliases_at_one_address_are_counted_once_and_both_listed() {
        // CH32V003 newlib-nano: two names for one 698-byte function.
        let map = build(
            vec![
                nm(0x1622, 698, 'T', "_vfprintf_r"),
                nm(0x1622, 698, 'T', "_vfiprintf_r"),
            ],
            "",
        );
        // One row for the bytes, the second name in `aliases` (#2683).
        assert_eq!(map.symbols.len(), 1);
        assert_eq!(map.symbols[0].aliases.len(), 1);
        assert_eq!(map.total_flash, 698);
    }

    #[test]
    fn a_symbol_nested_in_another_adds_nothing() {
        // `__udivsi3` and `__umodsi3` lie inside `__divsi3` (0xd14 + 88).
        let map = build(
            vec![
                nm(0xd14, 88, 'T', "__divsi3"),
                nm(0xd1c, 44, 'T', "__udivsi3"),
                nm(0xd48, 8, 'T', "__umodsi3"),
            ],
            "",
        );
        assert_eq!(map.total_flash, 88);
    }

    #[test]
    fn partial_overlap_and_separate_regions() {
        let map = build(
            vec![
                nm(0x100, 0x20, 'T', "a"),
                nm(0x110, 0x20, 'T', "b"),
                nm(0x200, 0x10, 'T', "c"),
                // RAM at the same numbers must not merge with flash.
                nm(0x100, 0x20, 'D', "d"),
                nm(0x100, 0x20, 'B', "d_alias"),
            ],
            "",
        );
        assert_eq!(map.total_flash, 0x30 + 0x10);
        assert_eq!(map.total_ram, 0x20);
    }

    #[test]
    fn merged_string_sections_listed_at_one_address_are_counted_once() {
        // From a CH32V003 map: the linker lists both merged string
        // sections at 0x2744, and the next section starts 0x110 later.
        let map = build(
            Vec::new(),
            "\
Linker script and memory map

.text           0x000000a0     0x290c
 .rodata.foo.str1.4
                0x00002744       0xd4 /tmp/cceMyB7Q.ltrans0.ltrans.o
 .rodata._printf_i.str1.4
                0x00002744      0x110 /tc/libc_nano.a(libc_a-nano-vfprintf_i.o)
 .rodata._printf_i
                0x00002854       0x58 /tc/libc_nano.a(libc_a-nano-vfprintf_i.o)
",
        );
        assert_eq!(map.symbols.len(), 2);
        assert_eq!(map.total_flash, 0x110 + 0x58);
    }

    #[test]
    fn retain_loaded_symbols_recomputes_the_union() {
        let mut map = build(
            vec![
                nm(0x1000, 0x40, 'T', "kept"),
                nm(0x1000, 0x40, 'T', "kept_alias"),
                nm(0x9000, 0x40, 'T', "outside"),
            ],
            "",
        );
        map.retain_loaded_symbols(&[crate::symbol_analysis::LoadedRegion {
            start: 0x1000,
            end: 0x2000,
        }]);
        // `kept_alias` was the same bytes as `kept` (#2683).
        assert_eq!(map.symbols.len(), 1);
        assert_eq!(map.symbols[0].aliases.len(), 1);
        assert_eq!(map.total_flash, 0x40);
    }

    #[test]
    fn recompute_totals_follows_a_region_change() {
        // The ELF probe reclassifies weak objects after the map is built.
        let mut map = build(
            vec![nm(0x100, 0x10, 'T', "code"), nm(0x200, 0x10, 'T', "moved")],
            "",
        );
        map.symbols[1].region = crate::MemoryRegion::Ram;
        map.recompute_totals();
        assert_eq!((map.total_flash, map.total_ram), (0x10, 0x10));
    }
}
