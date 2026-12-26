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
        // FastLED/fbuild#2652: rows that overlap in the map were added up.
        let rows = map.sections.iter();
        let rolled_up: u64 = rows
            .filter(|row| row.output_section == section.name)
            .map(|row| row.bytes)
            .sum();
        if rolled_up > section.size {
            broken.push(format!(
                "{}: its objects have {rolled_up} B, it has {} B",
                section.name, section.size
            ));
        }
        if section.attributed + section.unattributed != section.size {
            broken.push(format!(
                "{}: {} B attributed + {} B unattributed is not its size, {} B",
                section.name, section.attributed, section.unattributed, section.size
            ));
        }
    }
    let attributed = |wanted: fn(&super::ImageSection) -> bool| -> u64 {
        let sections = map.output_sections.iter().filter(|s| wanted(s));
        sections.map(|s| s.attributed).sum()
    };
    let expected = (attributed(|s| s.in_image), attributed(|s| s.in_ram));
    for (name, rows) in [
        ("by_archive", &map.rollups.by_archive),
        ("by_object", &map.rollups.by_object),
    ] {
        let sums = (
            rows.iter().map(|row| row.flash).sum(),
            rows.iter().map(|row| row.ram).sum(),
        );
        if sums != expected {
            broken.push(format!(
                "{name} adds up to {sums:?} B of flash and RAM, the symbols cover {expected:?} B"
            ));
        }
    }
    for row in &map.symbols {
        let what = format!("{} at 0x{:x}", row.mangled, row.address);
        let section = row
            .output_section
            .as_ref()
            .and_then(|name| map.output_sections.iter().find(|s| &s.name == name));
        let Some(section) = section else {
            broken.push(format!(
                "{what} is in {:?}, which is not an allocated section",
                row.output_section
            ));
            continue;
        };
        if row.address < section.addr
            || row.address.saturating_add(row.size) > section.addr.saturating_add(section.size)
        {
            broken.push(format!(
                "{what} ({} B) is not inside {}",
                row.size, section.name
            ));
        }
        if (row.in_image, row.in_ram) != (section.in_image, section.in_ram) {
            broken.push(format!(
                "{what} is placed differently from {}",
                section.name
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
