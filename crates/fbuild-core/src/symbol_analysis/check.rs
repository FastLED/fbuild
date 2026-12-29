//! Rules every symbol report must satisfy (FastLED/fbuild#2664).
//!
//! `fbuild symbols --check` runs them on real firmware, so a wrong number is
//! a failure instead of something a reader has to notice.

use std::collections::BTreeMap;

use super::{FillSpan, FineGrainedSymbolMap, ImageSection, InputSectionRange};
use crate::MemoryRegion;

/// Preserve the map evidence while the checked linker input is available.
/// Check containment independently of the roll-up. The parser has already
/// settled overlapping rows; a merged extent belongs to its contributors,
/// not to the object on the first line. Never reread a serialized path.
pub(super) fn section_evidence(
    mut sections: Vec<ImageSection>,
    ranges: &[InputSectionRange],
    fills: &[FillSpan],
) -> Vec<ImageSection> {
    for section in &mut sections {
        section.contributions = Some(BTreeMap::new());
    }
    for range in ranges {
        if let Some(section) = sections.iter_mut().find(|s| {
            s.name == range.output_section
                && range
                    .addr
                    .checked_sub(s.addr)
                    .and_then(|offset| offset.checked_add(range.size))
                    .is_some_and(|end| end <= s.size)
        }) {
            let inputs = section.contributions.get_or_insert_default();
            if range.merged.is_empty() {
                let key = (range.archive.clone(), range.object.clone());
                *inputs.entry(key).or_default() += range.size;
            } else {
                for share in &range.merged {
                    let key = (share.archive.clone(), share.object.clone());
                    *inputs.entry(key).or_default() += share.bytes;
                }
            }
        }
    }
    fill_evidence(&mut sections, fills);
    sections
}

/// Record the linker's `*fill*` padding on the section it sits in, so
/// `attributed + fill_bytes + unattributed` adds up to its size
/// (FastLED/fbuild#2666). A fill that is not inside one of the section's own
/// extents is a `--gc-sections` tombstone and is dropped, like the rows.
pub(super) fn fill_evidence(sections: &mut [ImageSection], fills: &[FillSpan]) {
    for span in fills {
        let Some(section) = sections.iter_mut().find(|s| {
            s.name == span.output_section
                && span
                    .addr
                    .checked_sub(s.addr)
                    .and_then(|offset| offset.checked_add(span.size))
                    .is_some_and(|end| end <= s.size)
        }) else {
            continue;
        };
        section.fill_bytes = section.fill_bytes.saturating_add(span.size);
    }
}

fn check_contributions(map: &FineGrainedSymbolMap, broken: &mut Vec<String>) {
    let mut expected = BTreeMap::new();
    for section in &map.output_sections {
        let Some(inputs) = &section.contributions else {
            // JSON carries no raw linker evidence.
            return;
        };
        for ((archive, object), bytes) in inputs {
            *expected
                .entry((&section.name, archive, object))
                .or_insert(0u64) += bytes;
        }
    }
    for row in &map.sections {
        let key = (&row.output_section, &row.archive, &row.object);
        if expected.remove(&key) != Some(row.bytes) {
            broken.push(format!(
                "section contributions for {key:?} disagree with the map ({} B reported)",
                row.bytes
            ));
        }
    }
    for (key, bytes) in expected {
        broken.push(format!(
            "missing section contributions for {key:?}: {bytes} B"
        ));
    }
}

/// Every rule `map` breaks, one line each; empty for a sound report.
pub fn check_report(map: &FineGrainedSymbolMap) -> Vec<String> {
    let mut broken = Vec::new();
    let sum = |wanted: fn(&super::ImageSection) -> bool| -> u64 {
        map.output_sections
            .iter()
            .filter(|s| wanted(s))
            .map(|s| s.size)
            .sum()
    };
    for (name, value, sections) in [
        ("image_flash", map.image_flash, sum(|s| s.in_image)),
        ("static_ram", map.static_ram, sum(|s| s.in_ram)),
    ] {
        if value != Some(sections) {
            broken.push(format!(
                "{name} is {value:?}, its sections have {sections} B"
            ));
        }
    }
    let image = map.image_flash.unwrap_or_default();
    if map.total_flash > image {
        broken.push(format!(
            "total_flash {} B is more than the image, {image} B",
            map.total_flash
        ));
    }
    for section in &map.output_sections {
        let parts = section
            .attributed
            .checked_add(section.fill_bytes)
            .and_then(|attributed| attributed.checked_add(section.unattributed));
        if parts != Some(section.size) {
            broken.push(format!(
                "{}: {} B attributed + {} B padding + {} B unattributed is not its size, {} B",
                section.name,
                section.attributed,
                section.fill_bytes,
                section.unattributed,
                section.size
            ));
        }
    }
    check_rollups(map, &mut broken);
    check_placements(map, &mut broken);
    check_contributions(map, &mut broken);
    let attributed_ram: u64 = map
        .output_sections
        .iter()
        .filter(|s| s.in_ram)
        .map(|s| s.attributed)
        .sum();
    if map.total_ram > attributed_ram {
        broken.push(format!(
            "total_ram {} B exceeds attributed RAM {attributed_ram} B",
            map.total_ram
        ));
    }
    check_totals(map, &mut broken);
    broken
}

fn check_rollups(map: &FineGrainedSymbolMap, broken: &mut Vec<String>) {
    // SectionBytes groups by name, including disjoint ELF extents with that name.
    let mut limits = BTreeMap::new();
    for section in &map.output_sections {
        *limits.entry(&section.name).or_insert(0u64) += section.size;
    }
    for (name, size) in limits {
        let bytes: u64 = map
            .sections
            .iter()
            .filter(|row| &row.output_section == name)
            .map(|row| row.bytes)
            .sum();
        if bytes > size {
            broken.push(format!(
                "{name}: its objects have {bytes} B, it has {size} B"
            ));
        }
    }
    // Overlay sections can share addresses. Check each physical view's union.
    let coverage = |wanted: fn(&super::FineGrainedSymbol) -> bool| {
        super::totals::covered(
            map.symbols
                .iter()
                .filter(|s| wanted(s))
                .map(|s| (s.address, s.address.saturating_add(s.size)))
                .collect(),
        )
    };
    let expected = (coverage(|s| s.in_image), coverage(|s| s.in_ram));
    for (name, rows) in [
        ("by_archive", &map.rollups.by_archive),
        ("by_object", &map.rollups.by_object),
    ] {
        let sums = (
            rows.iter().map(|row| row.flash).sum::<u64>(),
            rows.iter().map(|row| row.ram).sum::<u64>(),
        );
        if sums != expected {
            broken.push(format!(
                "{name} adds up to {sums:?} B of flash and RAM, the symbols cover {expected:?} B"
            ));
        }
    }
}

fn check_placements(map: &FineGrainedSymbolMap, broken: &mut Vec<String>) {
    for row in &map.symbols {
        let what = format!("{} at 0x{:x}", row.mangled, row.address);
        let mut named = map
            .output_sections
            .iter()
            .filter(|s| row.output_section.as_deref() == Some(s.name.as_str()))
            .peekable();
        let Some(first) = named.peek().copied() else {
            broken.push(format!(
                "{what} is in {:?}, which is not an allocated section",
                row.output_section
            ));
            continue;
        };
        let Some(section) = named.find(|s| {
            row.address
                .checked_sub(s.addr)
                .and_then(|offset| offset.checked_add(row.size))
                .is_some_and(|end| end <= s.size)
        }) else {
            broken.push(format!(
                "{what} ({} B) is not inside {}",
                row.size, first.name
            ));
            continue;
        };
        if (row.in_image, row.in_ram) != (section.in_image, section.in_ram) {
            broken.push(format!(
                "{what} is placed differently from {}",
                section.name
            ));
        }
        let valid = match row.region {
            MemoryRegion::Flash => section.in_image && !section.in_nvm,
            MemoryRegion::Ram => section.in_ram && !section.in_nvm,
            MemoryRegion::Nvm => section.in_nvm && !section.in_image && !section.in_ram,
        };
        if !valid {
            broken.push(format!(
                "{what} has invalid region {:?} for {}",
                row.region, section.name
            ));
        }
    }
}

fn check_totals(map: &FineGrainedSymbolMap, broken: &mut Vec<String>) {
    let (flash, ram) = super::totals::region_totals(&map.symbols);
    for (name, actual, expected) in [
        ("total_flash", map.total_flash, flash),
        ("total_ram", map.total_ram, ram),
    ] {
        if actual != expected {
            broken.push(format!(
                "{name} is {actual} B, symbol coverage is {expected} B"
            ));
        }
    }
    for section in &map.output_sections {
        let expected = super::totals::section_coverage(section, &map.symbols);
        if section.attributed != expected {
            broken.push(format!(
                "{} at 0x{:x}: {} B attributed, symbol coverage is {expected} B",
                section.name, section.addr, section.attributed
            ));
        }
    }
    if !map.symbols.is_sorted_by(|a, b| a.size >= b.size) {
        broken.push("symbols are not ordered by size".to_string());
    }
    if !map.sections.is_sorted_by(|a, b| a.bytes >= b.bytes) {
        broken.push("sections are not ordered by size".to_string());
    }
}
