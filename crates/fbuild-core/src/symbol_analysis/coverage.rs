//! Section-specific coverage of the symbol table.

use std::collections::BTreeMap;

use super::{Placement, SectionTable};

/// Disjoint start -> length intervals keyed by output section.
pub type NmCoverage = BTreeMap<String, BTreeMap<u64, u64>>;

/// Only suppress map owners in the section that defines the nm symbol.
pub fn nm_coverage(rows: &[(u64, u64, char, String)], table: &SectionTable) -> NmCoverage {
    placed_coverage(rows, &table.place_rows(rows))
}

pub(super) fn placed_coverage(
    rows: &[(u64, u64, char, String)],
    placements: &[Option<Placement>],
) -> NmCoverage {
    let mut groups = BTreeMap::<&str, Vec<_>>::new();
    for ((addr, size, _, _), place) in rows.iter().zip(placements) {
        let Some(name) = place.as_ref().and_then(|p| p.section.as_deref()) else {
            continue;
        };
        if *size != 0 {
            groups
                .entry(name)
                .or_default()
                .push((*addr, addr.saturating_add(*size)));
        }
    }
    groups
        .into_iter()
        .map(|(name, spans)| (name.to_owned(), union_spans(spans)))
        .collect()
}

/// Nested symbols and shorter aliases must never shorten the covered prefix.
pub(super) fn union_spans(mut spans: Vec<(u64, u64)>) -> BTreeMap<u64, u64> {
    spans.sort_unstable();
    let mut covered = BTreeMap::<u64, u64>::new();
    for (start, end) in spans {
        if let Some(mut last) = covered.last_entry() {
            let base = *last.key();
            if start - base <= *last.get() {
                let length = (*last.get()).max(end - base);
                last.insert(length);
                continue;
            }
        }
        covered.insert(start, end - start);
    }
    covered
}

/// Return true when any nm-listed symbol's address range overlaps
/// `[addr, addr + size)`.
pub(super) fn nm_range_covers(nm_covered: &BTreeMap<u64, u64>, addr: u64, size: u64) -> bool {
    if size == 0 {
        return false;
    }
    let end = addr.saturating_add(size);
    nm_covered
        .range(..end)
        .next_back()
        .is_some_and(|(&start, &length)| start.saturating_add(length) > addr)
}
