//! Objects that link-time optimisation creates (FastLED/fbuild#2678).
//!
//! With LTO, GCC compiles the whole program again at link time, in partitions
//! that it writes to temporary files (`ccA1b2C3.ltrans0.ltrans.o`). The map
//! names those, so the library a symbol came from is lost.

use super::FineGrainedSymbolMap;
use super::rollup::distinct_bytes;

const PREFIX: &str = "[LTO partition ";

/// `[LTO partition N]` for a temporary file of the LTO link, whose own name
/// changes with every link. `None` for any other object.
pub(super) fn partition_name(object: &str) -> Option<String> {
    let (_, rest) = object.split_once(".ltrans")?;
    let number = rest.strip_suffix(".ltrans.o")?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{PREFIX}{number}]"))
}

impl FineGrainedSymbolMap {
    /// One line that says how much of the image has lost its library to LTO,
    /// or `None` when nothing has.
    pub fn lto_note(&self) -> Option<String> {
        let is_lto = |object: &str| object.starts_with(PREFIX);
        let (mut all, mut lost) = (0u64, 0u64);
        for (symbol, bytes) in distinct_bytes(self.symbols.iter().filter(|s| s.in_image)) {
            all += bytes;
            if symbol.object.as_deref().is_some_and(is_lto) {
                lost += bytes;
            }
            for (share, amount) in super::merged_pools::apportioned(bytes, &symbol.shares) {
                if is_lto(&share.object) {
                    lost += amount;
                }
            }
        }
        (lost > 0).then(|| {
            // Rounded, but never 0% for a part that exists.
            let percent = ((lost * 100 + all / 2) / all).max(1);
            format!(
                "Link-time optimisation: the library of {lost} B ({percent}% of the attributed \
                 flash) is unknown. Build without -flto for numbers per library."
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol_analysis::{build_fine_grained_map, parse_linker_map};

    #[test]
    fn only_partition_files_are_renamed() {
        assert_eq!(
            partition_name("cck4EA2d.ltrans0.ltrans.o").as_deref(),
            Some("[LTO partition 0]")
        );
        assert_eq!(
            partition_name("firmware.elf.ltrans12.ltrans.o").as_deref(),
            Some("[LTO partition 12]")
        );
        for object in ["main.cpp.o", "my.ltrans.o", "a.ltransx.ltrans.o"] {
            assert_eq!(partition_name(object), None, "{object}");
        }
    }

    #[test]
    fn the_note_gives_the_share_of_the_image() {
        let report = |object: &str| {
            let map = format!(
                "Linker script and memory map\n\n\
                 .text           0x00001000      0x100\n \
                 .text.a         0x00001000       0xc0 {object}\n \
                 .text.b         0x000010c0       0x40 /b/libgcc.a(b.o)\n"
            );
            build_fine_grained_map(
                String::new(),
                None,
                Vec::new(),
                Vec::new(),
                parse_linker_map(&map),
            )
        };
        let lto = report("/tmp/ccA1b2C3.ltrans3.ltrans.o");
        assert_eq!(lto.symbols[0].object.as_deref(), Some("[LTO partition 3]"));
        let note = lto.lto_note().expect("a note");
        assert!(note.contains("192 B (75% of the attributed"), "{note}");
        assert_eq!(report("/b/main.cpp.o").lto_note(), None);
    }
}
