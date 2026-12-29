//! One read of the ELF for everything the symbol report needs from it: the
//! section table, the loaded address ranges and the symbols
//! (FastLED/fbuild#2659, #2686).

use std::collections::BTreeMap;
use std::path::Path;

use fbuild_core::symbol_analysis::{ElfSection, LoadedRegion, SectionTable};
use fbuild_core::{FbuildError, Result};
use object::read::elf::{ElfFile, FileHeader, ProgramHeader, Sym};
use object::{Endianness, FileKind, Object, ObjectSection, ObjectSymbol, SectionFlags};

/// `(address, size, nm type letter, mangled name)`, as `nm -S` prints it.
pub(super) type SymbolRow = (u64, u64, char, String);

/// Raw TLS offset, size and name -> template address, or no storage for `.tbss`.
type TlsAddresses = BTreeMap<(u64, u64, String), Option<u64>>;

pub(super) struct ElfImage {
    pub sections: SectionTable,
    /// `PT_LOAD` ranges: what is in the target's memory.
    pub loaded: Vec<LoadedRegion>,
    /// Defined symbols that have a size and a type letter.
    pub symbols: Vec<SymbolRow>,
    /// Defined symbols in an allocated section that have no size, as
    /// `(address, 0, letter, name)`; the bytes they own are inferred
    /// (FastLED/fbuild#2682).
    pub unsized_symbols: Vec<SymbolRow>,
    tls: TlsAddresses,
    /// Backing bytes plus the address range each one is stored at, so a word a
    /// machine instruction loads from the image can be read back
    /// (FastLED/fbuild#2670).
    image: ImageBytes,
}

/// The ELF's bytes and the `[address, file offset)` ranges that hold them.
struct ImageBytes {
    data: Vec<u8>,
    spans: Vec<FileSpan>,
    little_endian: bool,
}

struct FileSpan {
    addr: u64,
    offset: u64,
    len: u64,
}

impl ImageBytes {
    /// The 32-bit word the image holds at `address`, when it holds one.
    fn word32(&self, at: u64) -> Option<u64> {
        let span = self
            .spans
            .iter()
            .find(|span| at >= span.addr && at - span.addr + 4 <= span.len)?;
        let start = span.offset + (at - span.addr);
        let bytes = self.data.get(start as usize..(start + 4) as usize)?;
        Some(if self.little_endian {
            bytes.iter().rev().fold(0, |n, b| (n << 8) | u64::from(*b))
        } else {
            bytes.iter().fold(0, |n, b| (n << 8) | u64::from(*b))
        })
    }
}

struct Segment {
    offset: u64,
    file_size: u64,
    virt: u64,
    phys: u64,
}

impl ElfImage {
    /// `nm` reports TLS offsets with ordinary data letters. Address alone
    /// cannot distinguish them from symbols in zero-based flash.
    pub fn normalize_tls(&self, rows: &mut Vec<SymbolRow>) {
        if self.tls.is_empty() {
            return;
        }
        rows.retain_mut(|(addr, size, _, name)| {
            match self.tls.get(&(*addr, *size, name.clone())) {
                Some(Some(target)) => *addr = *target,
                Some(None) => return false,
                None => (),
            }
            true
        });
    }

    pub fn read(elf_path: &Path) -> Result<Self> {
        let fail = |e: String| {
            FbuildError::BuildFailed(format!(
                "cannot analyze {}: {e}; an ELF file is needed",
                elf_path.display()
            ))
        };
        let bytes = std::fs::read(elf_path).map_err(|e| fail(e.to_string()))?;
        let parse = |e: object::Error| fail(e.to_string());
        match FileKind::parse(&bytes[..]).map_err(parse)? {
            FileKind::Elf32 => Self::from_elf(
                &object::read::elf::ElfFile32::<Endianness>::parse(&bytes[..]).map_err(parse)?,
                &bytes,
            )
            .map_err(parse),
            FileKind::Elf64 => Self::from_elf(
                &object::read::elf::ElfFile64::<Endianness>::parse(&bytes[..]).map_err(parse)?,
                &bytes,
            )
            .map_err(parse),
            other => Err(fail(format!("it is {other:?}"))),
        }
    }

    fn from_elf<Elf: FileHeader<Endian = Endianness>>(
        elf: &ElfFile<'_, Elf>,
        bytes: &[u8],
    ) -> object::Result<Self> {
        let endian = elf.endian();
        let mut segments = Vec::new();
        let mut loaded = Vec::new();
        for header in elf.elf_program_headers() {
            if header.p_type(endian) != object::elf::PT_LOAD {
                continue;
            }
            let virt: u64 = header.p_vaddr(endian).into();
            let memory: u64 = header.p_memsz(endian).into();
            segments.push(Segment {
                offset: header.p_offset(endian).into(),
                file_size: header.p_filesz(endian).into(),
                virt,
                phys: header.p_paddr(endian).into(),
            });
            if memory > 0 {
                loaded.push(LoadedRegion {
                    start: virt,
                    end: virt.saturating_add(memory),
                });
            }
        }

        let mut sections = Vec::new();
        let mut spans = Vec::new();
        let mut ordinals = BTreeMap::new();
        let mut thread_local_base = None;
        for section in elf.sections() {
            let SectionFlags::Elf { sh_flags } = section.flags() else {
                continue;
            };
            let has = |flag: u32| sh_flags & u64::from(flag) != 0;
            if !has(object::elf::SHF_ALLOC) || section.size() == 0 {
                continue;
            }
            let addr = section.address();
            if has(object::elf::SHF_TLS) {
                let base = thread_local_base.get_or_insert(addr);
                *base = addr.min(*base);
            }
            let contents = section.file_range();
            let load_addr = contents
                .and_then(|(offset, _)| {
                    segments.iter().find(|s| {
                        offset >= s.offset
                            && offset - s.offset < s.file_size
                            && addr.wrapping_sub(s.virt) == offset - s.offset
                    })
                })
                .map_or(addr, |s| s.phys.wrapping_add(addr.wrapping_sub(s.virt)));
            if let Some((offset, len)) = contents {
                // Startup code copies some sections to a second address; a
                // literal slot is named at whichever one objdump prints.
                spans.push(FileSpan { addr, offset, len });
                if load_addr != addr {
                    spans.push(FileSpan {
                        addr: load_addr,
                        offset,
                        len,
                    });
                }
            }
            ordinals.insert(section.index().0, sections.len());
            sections.push(ElfSection {
                name: String::from_utf8_lossy(section.name_bytes()?).into_owned(),
                addr,
                load_addr,
                size: section.size(),
                has_contents: contents.is_some(),
                writable: has(object::elf::SHF_WRITE),
                executable: has(object::elf::SHF_EXECINSTR),
            });
        }
        let avr = elf.architecture() == object::Architecture::Avr;
        let mut tls = TlsAddresses::new();
        let mut sections = SectionTable::new(sections, avr);
        let image = ImageBytes {
            data: bytes.to_vec(),
            spans,
            little_endian: endian == Endianness::Little,
        };
        let (symbols, unsized_symbols) = symbol_rows(
            elf,
            thread_local_base.unwrap_or(0),
            &mut tls,
            &ordinals,
            &mut sections,
        );
        Ok(Self {
            image,
            symbols,
            unsized_symbols,
            tls,
            sections,
            loaded,
        })
    }
}

/// Where the word a machine instruction loads from the image is read back
/// from: `ElfImage` for a real build, a stub where no ELF is at hand
/// (FastLED/fbuild#2670).
pub(super) trait ImageWord {
    fn word32(&self, at: u64) -> Option<u64>;
}

impl ImageWord for ElfImage {
    fn word32(&self, at: u64) -> Option<u64> {
        self.image.word32(at)
    }
}

fn symbol_rows<Elf: FileHeader<Endian = Endianness>>(
    elf: &ElfFile<'_, Elf>,
    thread_local_base: u64,
    tls: &mut TlsAddresses,
    ordinals: &BTreeMap<usize, usize>,
    sections: &mut SectionTable,
) -> (Vec<SymbolRow>, Vec<SymbolRow>) {
    let arm = elf.architecture() == object::Architecture::Arm;
    let mut sized: Vec<SymbolRow> = Vec::new();
    let mut no_size: Vec<SymbolRow> = Vec::new();
    for symbol in elf.symbols() {
        let row = (|| {
            let raw = symbol.elf_symbol();
            let kind = raw.st_type();
            let section = elf.section_by_index(symbol.section_index()?).ok()?;
            let letter = type_letter(raw.st_bind(), kind, &section)?;
            let name = String::from_utf8_lossy(symbol.name_bytes().ok()?).into_owned();
            let address = match kind {
                // Bit 0 marks Thumb code; it is not a part of the address.
                object::elf::STT_FUNC if arm => symbol.address() & !1,
                // The value is an offset into the thread-local segment.
                object::elf::STT_TLS => {
                    let target = section
                        .file_range()
                        .map(|_| symbol.address().wrapping_add(thread_local_base));
                    tls.insert((symbol.address(), symbol.size(), name.clone()), target);
                    target?
                }
                _ => symbol.address(),
            };
            let row = (address, symbol.size(), letter, name);
            sections.bind_symbol(&row, *ordinals.get(&section.index().0)?);
            Some(row)
        })();
        let Some(row) = row else { continue };
        if row.1 > 0 {
            sized.push(row);
        } else {
            no_size.push(row);
        }
    }
    (sized, no_size)
}

/// The letter `nm` prints for a defined symbol.
fn type_letter<'d>(bind: u8, kind: u8, section: &impl ObjectSection<'d>) -> Option<char> {
    use object::elf;

    let SectionFlags::Elf { sh_flags } = section.flags() else {
        return None;
    };
    let has = |flag: u32| sh_flags & u64::from(flag) != 0;
    if matches!(kind, elf::STT_SECTION | elf::STT_FILE) || !has(elf::SHF_ALLOC) {
        return None;
    }
    if bind == elf::STB_WEAK {
        return Some(if kind == elf::STT_OBJECT { 'V' } else { 'W' });
    }
    let letter = if has(elf::SHF_EXECINSTR) {
        't'
    } else if section.file_range().is_none() {
        'b'
    } else if has(elf::SHF_WRITE) {
        'd'
    } else {
        'r'
    };
    Some(if bind == elf::STB_LOCAL {
        letter
    } else {
        letter.to_ascii_uppercase()
    })
}
