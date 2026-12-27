//! Does a linker map describe a given ELF? (FastLED/fbuild#2679)
//!
//! The analyzer picks up any `firmware.map` beside the ELF. A map of another
//! build parses without complaint and credits symbols to that build's
//! objects, so the map's output sections are compared with the ELF's.

use super::map_rows::parse_addr_size;

/// Name, address and size of one output section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionExtent {
    pub name: String,
    pub addr: u64,
    pub size: u64,
}

/// Why a file is not a map this module can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MapFormatError {
    #[error("the file is empty")]
    Empty,
    #[error("it is an lld map; only GNU ld maps are supported")]
    Lld,
    #[error("it has no \"Linker script and memory map\" section, so it is not a GNU ld map")]
    NoLinkView,
}

/// First ELF section the map disagrees with. `in_map` is `None` when the map
/// does not list the section at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapMismatch {
    pub in_elf: SectionExtent,
    pub in_map: Option<SectionExtent>,
}

impl std::fmt::Display for MapMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let SectionExtent { name, addr, size } = &self.in_elf;
        write!(f, "{name} is 0x{size:x} bytes at 0x{addr:x} in the ELF, ")?;
        match &self.in_map {
            Some(map) => write!(f, "0x{:x} bytes at 0x{:x} in the map", map.size, map.addr),
            None => write!(f, "missing in the map"),
        }
    }
}

/// Output sections listed in the map's link view, in map order.
///
/// A header starts at column 0. ld puts address and size on the next line
/// when the name has 15 or more characters.
pub fn parse_output_sections(map_text: &str) -> Result<Vec<SectionExtent>, MapFormatError> {
    if map_text.trim().is_empty() {
        return Err(MapFormatError::Empty);
    }
    let mut lines = map_text.lines();
    if !lines.any(|line| line.starts_with("Linker script and memory map")) {
        let header = map_text.lines().find(|line| !line.trim().is_empty());
        let is_lld = header.is_some_and(|line| {
            line.split_whitespace()
                .eq(["VMA", "LMA", "Size", "Align", "Out", "In", "Symbol"])
        });
        return Err(if is_lld {
            MapFormatError::Lld
        } else {
            MapFormatError::NoLinkView
        });
    }
    let mut sections = Vec::new();
    let mut wrapped: Option<&str> = None;
    for line in lines {
        let mut tokens = line.split_whitespace();
        let name = if line.starts_with(|c: char| !c.is_whitespace()) {
            tokens.next()
        } else {
            wrapped.take()
        };
        wrapped = None;
        let Some(name) = name else { continue };
        if let Some((addr, size)) = parse_addr_size(&mut tokens) {
            sections.push(SectionExtent {
                name: name.to_string(),
                addr,
                size,
            });
        } else if line.trim_end() == name {
            wrapped = Some(name);
        }
    }
    Ok(sections)
}

/// Compare the map's output sections with `in_elf`, the ELF's allocated
/// sections. Empty sections are skipped: ld drops or keeps them freely.
pub fn find_map_mismatch(
    in_map: &[SectionExtent],
    in_elf: &[SectionExtent],
) -> Option<MapMismatch> {
    in_elf
        .iter()
        .find(|section| section.size > 0 && !in_map.contains(section))
        .map(|section| MapMismatch {
            in_elf: section.clone(),
            in_map: in_map.iter().find(|m| m.name == section.name).cloned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAP: &str = "\
Archive member included to satisfy reference by file (symbol)

Linker script and memory map

LOAD /tc/crt1.o
.text           0x42000020      0x100
 .text          0x42000020      0x100 main.o
                0x42000020                _stext = .
.rtc.force_slow
                0x50000200       0x20
rom_start       0x42000200       0x40
.empty          0x42000300        0x0
";

    fn extent(name: &str, addr: u64, size: u64) -> SectionExtent {
        SectionExtent {
            name: name.to_string(),
            addr,
            size,
        }
    }

    #[test]
    fn output_sections_are_read_with_wrapped_and_dotless_names() {
        assert_eq!(
            parse_output_sections(MAP).unwrap(),
            [
                extent(".text", 0x4200_0020, 0x100),
                extent(".rtc.force_slow", 0x5000_0200, 0x20),
                extent("rom_start", 0x4200_0200, 0x40),
                extent(".empty", 0x4200_0300, 0),
            ]
        );
    }

    #[test]
    fn files_that_are_not_gnu_maps_are_named() {
        let lld = "     VMA      LMA     Size Align Out     In      Symbol\n\
                   10000   10000      100     4 .text\n";
        for (text, expected) in [
            ("", MapFormatError::Empty),
            (" \n\n", MapFormatError::Empty),
            (lld, MapFormatError::Lld),
            ("# Path: a.out\n", MapFormatError::NoLinkView),
        ] {
            assert_eq!(parse_output_sections(text), Err(expected), "{text:?}");
        }
    }

    #[test]
    fn a_moved_resized_or_unknown_section_is_a_mismatch() {
        let map = parse_output_sections(MAP).unwrap();
        let same = [extent(".text", 0x4200_0020, 0x100), extent(".gone", 0, 0)];
        assert_eq!(find_map_mismatch(&map, &same), None);

        let shifted = [extent(".text", 0x4200_0040, 0x100)];
        assert_eq!(
            find_map_mismatch(&map, &shifted).unwrap().to_string(),
            ".text is 0x100 bytes at 0x42000040 in the ELF, 0x100 bytes at 0x42000020 in the map"
        );
        let resized = [extent(".text", 0x4200_0020, 0x104)];
        assert!(find_map_mismatch(&map, &resized).is_some());
        let unknown = [extent(".data", 0x80_0100, 4)];
        assert_eq!(
            find_map_mismatch(&map, &unknown).unwrap().to_string(),
            ".data is 0x4 bytes at 0x800100 in the ELF, missing in the map"
        );
    }
}
