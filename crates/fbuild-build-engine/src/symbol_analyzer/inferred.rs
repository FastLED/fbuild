//! A row for every symbol the ELF gives no size (FastLED/fbuild#2682).
//!
//! Assembly code declares its labels without telling the assembler how long
//! they are: vector tables, ISR stubs, startup code and libgcc routines carry
//! `st_size == 0`. `nm` sometimes prints the gap to the next symbol as their
//! size (up to gigabytes for a linker boundary label), and the report used to
//! drop those rows outright, so the bytes had no row and landed in the
//! unexplained gap between rows.
//!
//! The bytes between such a label and the next thing that has an address *are*
//! its extent. Bounding the gap by the next address the ELF or the linker
//! script names (never by a linker boundary label it must not cross), by the
//! input section the linker map places it in, and by the end of its section and
//! load segment turns the gap into a measurement, and the row says so:
//! `size_inferred: true`.

use std::collections::{BTreeMap, BTreeSet};

use fbuild_core::symbol_analysis::{FillSpan, InputSectionRange, LoadedRegion, SectionTable};

use super::elf_image::SymbolRow;

/// Rows for `no_size` (ELF symbols with `st_size == 0`).
///
/// `sized` are the rows that already carry a size, `marker_addresses` every
/// address the linker script assigns (a boundary label owns no bytes, so an
/// extent must stop there), `ranges` the linker map's input sections, `fills`
/// the linker's `*fill*` padding and `loaded` the `PT_LOAD` segments.
///
/// One row per extent: several labels can share an address (`__trampolines_start`
/// and `__ctors_start`), and a label whose extent a sized row already reports
/// is an alias, not news.
pub(super) fn infer_extents(
    no_size: &[SymbolRow],
    sized: &[SymbolRow],
    marker_addresses: &BTreeSet<u64>,
    ranges: &[InputSectionRange],
    fills: &[FillSpan],
    sections: &SectionTable,
    loaded: &[LoadedRegion],
) -> Vec<SymbolRow> {
    let mut starts: BTreeSet<u64> = BTreeSet::new();
    starts.extend(sized.iter().map(|row| row.0));
    starts.extend(no_size.iter().map(|row| row.0));
    starts.extend(marker_addresses.iter().copied());
    let taken: BTreeSet<(u64, u64)> = sized.iter().map(|row| (row.0, row.1)).collect();
    let mut rows: BTreeMap<(u64, u64), SymbolRow> = BTreeMap::new();
    for (addr, _, letter, name) in no_size {
        // ARM mapping symbols (`$a`, `$d`, `$t`, `$x`) mark where code stops
        // and data starts for the disassembler: they are not symbols of the
        // program, and every one of them sits at another symbol's address.
        if name.is_empty() || name.starts_with('$') || *letter == '?' {
            continue;
        }
        let Some((_, _, section_end)) = sections.extent_at(*addr) else {
            continue;
        };
        // `*fill*` bytes are the linker's padding, not a label's extent: a
        // label the linker script places on padding (`.heap_stack`,
        // `.vector_table` and `.partition` all have one) owns nothing, and no
        // extent may run into padding the report counts as `fill_bytes`
        // (FastLED/fbuild#2666, #2710).
        if fills
            .iter()
            .any(|fill| fill.addr <= *addr && *addr < fill.addr.saturating_add(fill.size))
        {
            continue;
        }
        let mut end = section_end;
        if let Some(next) = starts.range(*addr + 1..).next() {
            end = end.min(*next);
        }
        if let Some(next) = fills
            .iter()
            .map(|fill| fill.addr)
            .filter(|at| *at > *addr)
            .min()
        {
            end = end.min(next);
        }
        end = end.min(range_end(ranges, *addr));
        end = end.min(loaded_end(loaded, *addr));
        if end <= *addr || taken.contains(&(*addr, end - *addr)) {
            continue;
        }
        // Same address and extent: the first name in ELF order wins, so a
        // report never lists the same bytes twice under two labels.
        rows.entry((*addr, end - *addr))
            .or_insert_with(|| (*addr, end - *addr, *letter, name.clone()));
    }
    rows.into_values().collect()
}

/// One past the last byte of the input section range holding `addr`, or
/// `u64::MAX` when the map places nothing there.
fn range_end(ranges: &[InputSectionRange], addr: u64) -> u64 {
    ranges
        .iter()
        .filter(|range| range.addr <= addr && addr - range.addr < range.size)
        .map(|range| range.addr.saturating_add(range.size))
        .min()
        .unwrap_or(u64::MAX)
}

/// One past the last byte of the load segment holding `addr`, or `u64::MAX`
/// when no segment does (the row is then dropped as not in the binary).
fn loaded_end(loaded: &[LoadedRegion], addr: u64) -> u64 {
    loaded
        .iter()
        .filter(|region| region.start <= addr && addr < region.end)
        .map(|region| region.end)
        .min()
        .unwrap_or(u64::MAX)
}
