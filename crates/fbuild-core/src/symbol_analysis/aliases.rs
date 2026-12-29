//! One canonical row per address and extent (FastLED/fbuild#2683).
//!
//! `nm` prints every name that lands on one start address with one size as
//! its own row: a C++ constructor is both `C1` and `C2`, a newlib function
//! has a reentrant alias (`_vfprintf_r` / `_vfiprintf_r`), and a single
//! handler table entry can carry hundreds of names. Those names describe the
//! *same bytes*, not separate allocations, so the report keeps one canonical
//! row and lists the remaining names in `aliases`. Totals already counted
//! them once (FastLED/fbuild#2615); this makes the row list agree.

use std::collections::{BTreeMap, BTreeSet};

use super::{FineGrainedSymbol, SymbolAlias, SymbolReference};
use crate::MemoryRegion;

/// Global first, then weak, then local: the name a caller would use.
fn linkage_rank(sym_type: char) -> u8 {
    match sym_type {
        'W' | 'V' | 'w' | 'v' => 1,
        t if t.is_ascii_uppercase() => 0,
        _ => 2,
    }
}

/// Rows of one group: same start, same extent, same region, same placement,
/// same source. The region matters: address 0x100 in flash `.text` and address
/// 0x100 in RAM are different bytes that only share a number.
fn group_key(s: &FineGrainedSymbol) -> (u64, u64, u8, String, String) {
    (
        s.address,
        s.size,
        region_rank(s.region),
        s.output_section.clone().unwrap_or_default(),
        s.source.clone(),
    )
}

/// `MemoryRegion` has no `Ord`; the report only needs a stable grouping rank.
fn region_rank(region: MemoryRegion) -> u8 {
    match region {
        MemoryRegion::Flash => 0,
        MemoryRegion::Ram => 1,
        MemoryRegion::Nvm => 2,
    }
}

/// Which row of a group stays: strongest linkage, then the shortest name.
fn canonical_key(s: &FineGrainedSymbol) -> (u8, usize, String, String) {
    (
        linkage_rank(s.sym_type),
        s.demangled.len(),
        s.demangled.clone(),
        s.mangled.clone(),
    )
}

/// Collapse `nm` rows that name the same address and extent into one row
/// plus its `aliases` (FastLED/fbuild#2683).
///
/// Only sized `nm` rows are grouped: a map-derived row describes an input
/// section, and a zero-size row owns no bytes to share. Evidence from the
/// collapsed rows is unioned onto the canonical row so no caller or callee
/// is silently dropped.
pub(super) fn merge_alias_rows(symbols: &mut Vec<FineGrainedSymbol>) {
    let mut groups: BTreeMap<(u64, u64, u8, String, String), Vec<usize>> = BTreeMap::new();
    for (index, symbol) in symbols.iter().enumerate() {
        if symbol.source != "nm" || symbol.size == 0 {
            continue;
        }
        groups.entry(group_key(symbol)).or_default().push(index);
    }
    let mut keep = vec![true; symbols.len()];
    for group in groups.values().filter(|rows| rows.len() > 1) {
        let canonical = group
            .iter()
            .copied()
            .min_by_key(|&index| canonical_key(&symbols[index]))
            .expect("a group is never empty");
        merge_into(symbols, group, canonical, &mut keep);
    }
    if keep.iter().all(|row| *row) {
        return;
    }
    let mut index = 0;
    symbols.retain(|_| {
        let keep_row = keep[index];
        index += 1;
        keep_row
    });
}

/// Fold one group's non-canonical rows into `symbols[canonical]`.
fn merge_into(
    symbols: &mut [FineGrainedSymbol],
    group: &[usize],
    canonical: usize,
    keep: &mut [bool],
) {
    let mut aliases: Vec<SymbolAlias> = Vec::new();
    let mut referenced_by = symbols[canonical].referenced_by.clone();
    let mut references_to: BTreeSet<String> =
        symbols[canonical].references_to.iter().cloned().collect();
    let mut called_by: BTreeSet<String> = symbols[canonical].called_by.iter().cloned().collect();
    let mut size_inferred = symbols[canonical].size_inferred;
    for &index in group {
        if index == canonical {
            continue;
        }
        keep[index] = false;
        let row = &symbols[index];
        aliases.push(SymbolAlias {
            mangled: row.mangled.clone(),
            demangled: row.demangled.clone(),
        });
        size_inferred |= row.size_inferred;
        for reference in &row.referenced_by {
            push_reference(&mut referenced_by, reference);
        }
        references_to.extend(row.references_to.iter().cloned());
        called_by.extend(row.called_by.iter().cloned());
    }
    aliases.sort_by(|a, b| {
        (a.demangled.as_str(), a.mangled.as_str()).cmp(&(b.demangled.as_str(), b.mangled.as_str()))
    });
    symbols[canonical].aliases = aliases;
    symbols[canonical].referenced_by = referenced_by;
    symbols[canonical].references_to = references_to.into_iter().collect();
    symbols[canonical].called_by = called_by.into_iter().collect();
    symbols[canonical].size_inferred = size_inferred;
}

/// Append `reference` unless an equal one is already listed.
fn push_reference(list: &mut Vec<SymbolReference>, reference: &SymbolReference) {
    if !list.contains(reference) {
        list.push(reference.clone());
    }
}

#[cfg(test)]
#[path = "aliases_tests.rs"]
mod tests;
