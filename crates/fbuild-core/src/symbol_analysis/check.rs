//! Rules every symbol report must satisfy (FastLED/fbuild#2664).
//!
//! `fbuild symbols --check` runs them on real firmware, so a wrong number is
//! a failure instead of something a reader has to notice.

use super::FineGrainedSymbolMap;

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
        if section.attributed.checked_add(section.unattributed) != Some(section.size) {
            broken.push(format!(
                "{}: {} B attributed + {} B unattributed is not its size, {} B",
                section.name, section.attributed, section.unattributed, section.size
            ));
        }
    }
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
    }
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
    broken
}
