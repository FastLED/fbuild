//! Where each ELF section lives: in the flash image, in RAM, in both, or in
//! neither (FastLED/fbuild#2659, #2663, #2688).
//!
//! The section headers decide, not the `nm` type letter or a list of names.
//! Initialised data and code that runs from RAM take flash *and* RAM.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::InputSectionRange;
use crate::MemoryRegion;

/// Header facts of one allocated (`SHF_ALLOC`), non-empty ELF section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfSection {
    pub name: String,
    pub addr: u64,
    /// Address the bytes are stored at. Differs from `addr` when startup code
    /// copies them to RAM.
    pub load_addr: u64,
    pub size: u64,
    /// The file has bytes for it (not `SHT_NOBITS`).
    pub has_contents: bool,
    pub writable: bool,
    pub executable: bool,
}

/// One allocated output section in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSection {
    pub name: String,
    pub addr: u64,
    pub load_addr: u64,
    pub size: u64,
    /// Its bytes are programmed into flash.
    pub in_image: bool,
    /// It takes RAM while the program runs.
    pub in_ram: bool,
    /// AVR EEPROM, fuses, lock bits or signatures, programmed separately.
    #[serde(default)]
    pub in_nvm: bool,
    /// Bytes covered by at least one symbol row.
    pub attributed: u64,
    /// `*fill*` padding the linker inserted for alignment: emitted bytes that
    /// no input section and no symbol owns (FastLED/fbuild#2666). Zero until
    /// the linker map's fills are applied.
    #[serde(default)]
    pub fill_bytes: u64,
    /// `size - attributed - fill_bytes`: bytes neither a row nor padding
    /// explains, e.g. an unnamed literal pool.
    pub unattributed: u64,
    /// Independent evidence for --check, from input ranges inside this ELF
    /// extent. Not part of the serialized report.
    #[serde(skip)]
    pub(super) contributions: Option<BTreeMap<(Option<String>, String), u64>>,
}

/// First address of AVR's non-flash, non-RAM spaces: EEPROM, fuses, lock bits
/// and signatures are linked from 0x810000 up.
const AVR_NVM_START: u64 = 0x81_0000;
const AVR_DATA_START: u64 = 0x80_0000;

#[derive(Debug, Clone)]
struct Entry {
    ordinal: usize,
    section: ElfSection,
    in_image: bool,
    in_ram: bool,
    nvm: bool,
}

/// All allocated sections of one ELF, ordered by address.
#[derive(Debug, Clone, Default)]
pub struct SectionTable {
    entries: Vec<Entry>,
    // Only overlapping addresses need a tie-breaker. External nm may use
    // a different type letter for the same ELF symbol.
    bindings: BTreeMap<(u64, u64, String), Vec<usize>>,
}

/// True for the flash-mapped sections of an ESP32 link. ESP-IDF marks
/// `.flash.rodata` writable and gives RAM sections equal load and run
/// addresses, so neither tells flash from RAM there (FastLED/fbuild#1832).
fn is_esp_flash(name: &str) -> bool {
    name.starts_with(".flash.") || name.starts_with(".irom0.")
}

/// Space the linker script sets aside: heap, stack, and the address-window
/// fillers of ESP-IDF. No variable lives there. Nor in `.tbss`: it only gives
/// the size of each thread's zeroed copy, and `.bss` is laid over it.
fn is_reservation(section: &ElfSection) -> bool {
    !section.has_contents
        && matches!(
            section.name.as_str(),
            ".heap"
                | ".stack"
                | "._user_heap_stack"
                | ".stack_dummy"
                | ".stack1_dummy"
                | ".flash_rodata_dummy"
                | ".flash_text_dummy"
                | ".ext_ram.dummy"
                | ".dram0.dummy"
                | ".iram0.dummy"
                | ".rtc.dummy"
                | ".rtc.force_slow_dummy"
                | ".tbss"
        )
}

impl SectionTable {
    /// Place every section. `avr` selects AVR's separate address spaces.
    pub fn new(sections: Vec<ElfSection>, avr: bool) -> Self {
        let esp = sections.iter().any(|s| {
            matches!(
                s.name.as_str(),
                ".flash.text" | ".flash.rodata" | ".irom0.text"
            )
        });
        // ESP8266 has no flash-mapped constants: its `.rodata` is in RAM.
        let flash_rodata = sections.iter().any(|s| s.name.starts_with(".flash."));
        let mut entries: Vec<Entry> = sections
            .into_iter()
            .enumerate()
            .filter(|(_, s)| s.size > 0)
            .map(|(ordinal, section)| {
                let nvm = avr && section.addr >= AVR_NVM_START;
                let in_ram = if nvm || is_reservation(&section) {
                    false
                } else if avr {
                    // Newer parts also map flash into the data space, for
                    // constants; those sections are read-only.
                    section.addr >= AVR_DATA_START && (section.writable || !section.has_contents)
                } else if esp {
                    // `.eh_frame` has no `.flash` name but follows
                    // `.flash.rodata`; every RAM section is writable or code.
                    !is_esp_flash(&section.name)
                        && (section.writable || section.executable || !flash_rodata)
                } else {
                    // Teensy and Pico boot metadata and CH32 constructor
                    // tables carry SHF_WRITE even when linked in place in flash.
                    // Limit the constructor exception to the CH32 low flash
                    // alias. RAM-linked images also have matching LMAs and VMAs.
                    let flash_metadata = match section.name.as_str() {
                        ".text.headers" | ".ota" | ".partition" => true,
                        ".init_array" | ".preinit_array" | ".fini_array" => {
                            section.addr < 0x0010_0000
                        }
                        _ => false,
                    };
                    !section.has_contents
                        || section.load_addr != section.addr
                        || (section.writable && !flash_metadata)
                };
                Entry {
                    ordinal,
                    in_image: section.has_contents && !nvm,
                    in_ram,
                    nvm,
                    section,
                }
            })
            .collect();
        entries.sort_by(|a, b| {
            (a.section.addr, &a.section.name).cmp(&(b.section.addr, &b.section.name))
        });
        Self {
            entries,
            bindings: BTreeMap::new(),
        }
    }

    /// Preserve the defining section (its position in the vector passed to
    /// `new`) when an address alone cannot identify it.
    pub fn bind_symbol(&mut self, row: &(u64, u64, char, String), ordinal: usize) {
        if self.entries.iter().any(|e| {
            e.ordinal != ordinal
                && row.0 >= e.section.addr
                && row.0 - e.section.addr < e.section.size
        }) {
            self.bindings
                .entry((row.0, row.1, row.3.clone()))
                .or_default()
                .push(ordinal);
        }
    }

    pub(super) fn place_rows(&self, rows: &[(u64, u64, char, String)]) -> Vec<Option<Placement>> {
        let mut used = BTreeMap::new();
        rows.iter()
            .map(|(addr, size, letter, name)| {
                if !self.bindings.is_empty() {
                    let key = (*addr, *size, name.clone());
                    if let Some(indices) = self.bindings.get(&key) {
                        let next = used.entry(key).or_insert(0usize);
                        if let Some(&ordinal) = indices.get(*next) {
                            *next += 1;
                            let entry = self.entries.iter().find(|e| e.ordinal == ordinal)?;
                            return Self::place_entry(Some(entry), *letter);
                        }
                    }
                }
                self.place_symbol(*addr, *letter)
            })
            .collect()
    }

    /// Sections guessed from the names in a map, for callers without the ELF.
    pub fn from_names(ranges: &[InputSectionRange]) -> Self {
        let mut spans: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
        for range in ranges {
            let end = range.addr.saturating_add(range.size);
            let span = spans
                .entry(&range.output_section)
                .or_insert((range.addr, end));
            *span = (span.0.min(range.addr), span.1.max(end));
        }
        let starts = |name: &str, prefixes: &[&str]| prefixes.iter().any(|p| name.starts_with(p));
        let sections = spans
            .into_iter()
            .filter(|(name, _)| {
                starts(
                    name,
                    &[
                        ".flash", ".iram", ".dram", ".rtc", ".rodata", ".text", ".data", ".bss",
                    ],
                )
            })
            .map(|(name, (addr, end))| ElfSection {
                name: name.to_string(),
                addr,
                load_addr: addr,
                size: end - addr,
                has_contents: !name.contains("bss"),
                writable: name.contains("data") && !name.contains("rodata") || name.contains("bss"),
                executable: name.contains("text"),
            })
            .collect();
        Self::new(sections, false)
    }

    fn entry_at(&self, addr: u64) -> Option<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.section.addr <= addr && addr - e.section.addr < e.section.size)
            // A reservation can overlap a real section.
            .min_by_key(|e| {
                (
                    is_reservation(&e.section),
                    !e.section.has_contents,
                    e.section.size,
                )
            })
    }

    fn entry_named(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.section.name == name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entry_named(name).is_some()
    }

    /// ld can list merged-away inputs at the end of their output section.
    pub(super) fn contains_range(&self, range: &InputSectionRange) -> bool {
        self.entries.iter().any(|e| {
            e.section.name == range.output_section
                && range
                    .addr
                    .checked_sub(e.section.addr)
                    .and_then(|offset| offset.checked_add(range.size))
                    .is_some_and(|end| end <= e.section.size)
        })
    }

    /// Placement of the symbol at `addr` with `nm` letter `sym_type`; `None`
    /// when it is not a part of the image or of RAM.
    pub fn place_symbol(&self, addr: u64, sym_type: char) -> Option<Placement> {
        Self::place_entry(self.entry_at(addr), sym_type)
    }

    /// The allocated section holding `addr`: its name and `[start, end)`.
    ///
    /// A symbol the ELF gives no size still sits somewhere, and inferring its
    /// extent needs the bound it may never pass (FastLED/fbuild#2682).
    pub fn extent_at(&self, addr: u64) -> Option<(&str, u64, u64)> {
        let entry = self.entry_at(addr)?;
        let start = entry.section.addr;
        Some((
            entry.section.name.as_str(),
            start,
            start.saturating_add(entry.section.size),
        ))
    }

    fn place_entry(entry: Option<&Entry>, sym_type: char) -> Option<Placement> {
        if entry.is_some_and(|e| !e.in_image && !e.in_ram && !e.nvm) {
            return None;
        }
        let by_letter = match sym_type {
            'T' | 't' | 'R' | 'r' | 'W' | 'w' | 'i' => MemoryRegion::Flash,
            'D' | 'd' | 'B' | 'b' => MemoryRegion::Ram,
            // RISC-V small data: initialized, uninitialized, read-only
            // (FastLED/fbuild#2680).
            'G' | 'g' | 'S' | 's' => MemoryRegion::Ram,
            'n' => MemoryRegion::Flash,
            // Weak or GNU unique object: the letter does not say which.
            'V' | 'v' | 'u' => match entry {
                Some(e) if e.section.writable || !e.section.has_contents => MemoryRegion::Ram,
                _ => MemoryRegion::Flash,
            },
            _ => return None,
        };
        Some(
            match entry {
                Some(entry) => entry.placement(by_letter),
                None => Placement {
                    section: None,
                    region: by_letter,
                    in_image: by_letter == MemoryRegion::Flash,
                    in_ram: by_letter == MemoryRegion::Ram,
                    sym_type,
                },
            }
            .with_letter(sym_type),
        )
    }

    /// Placement of a row made from a map range of output section `name`,
    /// with the `nm` letter that fits the section.
    pub fn place_pool(&self, name: &str) -> Option<Placement> {
        self.place_pool_at(name, self.entry_named(name)?.section.addr)
    }

    pub(super) fn place_pool_at(&self, name: &str, addr: u64) -> Option<Placement> {
        let entry = self.entries.iter().find(|e| {
            e.section.name == name
                && e.section.addr <= addr
                && addr - e.section.addr < e.section.size
        })?;
        if !entry.in_image && !entry.in_ram && !entry.nvm {
            return None;
        }
        let s = &entry.section;
        // Arduino-Pico flags `.data` as code and not as writable.
        let data = name.starts_with(".data");
        let (region, sym_type) = if is_esp_flash(name) {
            (MemoryRegion::Flash, 'r')
        } else if !s.has_contents {
            (MemoryRegion::Ram, 'b')
        } else if s.executable && !data {
            (MemoryRegion::Flash, 'W')
        } else if s.writable || data {
            (MemoryRegion::Ram, 'd')
        } else {
            (MemoryRegion::Flash, 'r')
        };
        Some(entry.placement(region).with_letter(sym_type))
    }

    /// Bytes programmed into flash.
    pub fn image_bytes(&self) -> u64 {
        self.sum(|e| e.in_image)
    }

    /// Bytes of RAM taken by code and variables, without heap and stack.
    pub fn ram_bytes(&self) -> u64 {
        self.sum(|e| e.in_ram)
    }

    fn sum(&self, wanted: impl Fn(&Entry) -> bool) -> u64 {
        self.entries
            .iter()
            .filter(|e| wanted(e))
            .map(|e| e.section.size)
            .sum()
    }

    /// The report rows, with nothing attributed yet.
    pub fn to_report(&self) -> Vec<ImageSection> {
        self.entries
            .iter()
            .map(|e| ImageSection {
                name: e.section.name.clone(),
                addr: e.section.addr,
                load_addr: e.section.load_addr,
                size: e.section.size,
                in_image: e.in_image,
                in_ram: e.in_ram,
                in_nvm: e.nvm,
                attributed: 0,
                fill_bytes: 0,
                unattributed: e.section.size,
                contributions: None,
            })
            .collect()
    }
}

/// Where one row belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// Name of the ELF section, when the address is in one.
    pub section: Option<String>,
    /// The single region of `total_flash` / `total_ram`.
    pub region: MemoryRegion,
    pub in_image: bool,
    pub in_ram: bool,
    pub sym_type: char,
}

impl Placement {
    fn with_letter(mut self, sym_type: char) -> Self {
        self.sym_type = sym_type;
        self
    }
}

impl Entry {
    fn placement(&self, region: MemoryRegion) -> Placement {
        let region = if self.nvm {
            MemoryRegion::Nvm
        } else if !self.in_ram {
            MemoryRegion::Flash
        } else if !self.in_image {
            MemoryRegion::Ram
        } else {
            region
        };
        Placement {
            section: Some(self.section.name.clone()),
            region,
            in_image: self.in_image,
            in_ram: self.in_ram,
            sym_type: '?',
        }
    }
}

#[cfg(test)]
#[path = "image_sections_tests.rs"]
mod tests;
