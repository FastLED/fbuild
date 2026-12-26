//! Code that the hardware or the C runtime starts without a call: the entry
//! point, vector tables, and the function arrays run before `main`.
//!
//! Sections kept only by the linker script's `KEEP` are not covered: neither
//! the ELF nor the linker map records it.
use object::{Object, ObjectSection, ObjectSymbol};

/// A root as the ELF names it. The address is not normalised for Thumb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub name: String,
    pub address: u64,
    pub kind: &'static str,
}

/// `(start label, end label, kind)` of the arrays the C runtime walks.
const FUNCTION_ARRAYS: [(&str, &str, &str); 6] = [
    ("__preinit_array_start", "__preinit_array_end", "init_array"),
    ("__init_array_start", "__init_array_end", "init_array"),
    ("__fini_array_start", "__fini_array_end", "fini_array"),
    ("__ctors_start", "__ctors_end", "ctors"),
    ("__dtors_start", "__dtors_end", "dtors"),
    // ESP-IDF: structs that start with a function pointer.
    (
        "_esp_system_init_fn_array_start",
        "_esp_system_init_fn_array_end",
        "init_array",
    ),
];

/// Tables whose address the startup code or linker script gives the hardware.
const VECTOR_TABLES: [&str; 5] = [
    "__vectors",
    "__VECTOR_TABLE",
    "_VectorsFlash",
    "_vector_base",
    "_vector_table",
];

/// Read all roots, in address order within each kind.
pub fn read_roots(file: &object::File<'_>) -> Vec<Root> {
    let symbols: Vec<_> = file
        .symbols()
        .filter(|s| {
            !s.is_undefined()
                && !matches!(
                    s.kind(),
                    object::SymbolKind::Section | object::SymbolKind::File
                )
        })
        .filter_map(|s| Some((s.name().ok()?.to_owned(), s)))
        .filter(|(name, _)| !name.is_empty() && !name.starts_with('$'))
        .collect();
    let mut roots = entry_roots(file, &symbols);
    for (name, symbol) in &symbols {
        let known = roots.iter().any(|r| r.address == symbol.address());
        if !known && VECTOR_TABLES.contains(&name.as_str()) {
            roots.push(Root {
                name: name.clone(),
                address: symbol.address(),
                kind: "vector_table",
            });
        }
    }
    for (start, end, kind) in FUNCTION_ARRAYS {
        let label = |wanted: &str| {
            symbols
                .iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, symbol)| symbol.address())
        };
        let (Some(start), Some(end)) = (label(start), label(end)) else {
            continue;
        };
        for pointer in pointers_between(file, start, end) {
            for (name, symbol) in &symbols {
                let is_target =
                    symbol.kind() == object::SymbolKind::Text && symbol.address() == pointer;
                let root = Root {
                    name: name.clone(),
                    address: pointer,
                    kind,
                };
                if is_target && !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
    }
    roots
}

/// The symbols at `e_entry`: functions if there are any, else objects, else
/// labels. Absolute symbols are numbers and only look like address 0.
fn entry_roots(file: &object::File<'_>, symbols: &[(String, object::Symbol<'_, '_>)]) -> Vec<Root> {
    let is_arm = file.architecture() == object::Architecture::Arm;
    let normalize = |address: u64| if is_arm { address & !1 } else { address };
    let rank = |symbol: &object::Symbol<'_, '_>| match symbol.kind() {
        object::SymbolKind::Text => 2,
        object::SymbolKind::Data => 1,
        _ => 0,
    };
    let at_entry: Vec<_> = symbols
        .iter()
        .filter(|(_, s)| {
            s.section_index().is_some() && normalize(s.address()) == normalize(file.entry())
        })
        .collect();
    let best = at_entry.iter().map(|(_, s)| rank(s)).max();
    at_entry
        .into_iter()
        .filter(|(_, s)| Some(rank(s)) == best)
        .map(|(name, s)| Root {
            name: name.clone(),
            address: s.address(),
            kind: "entry_point",
        })
        .collect()
}

/// The non-zero pointers stored in `start..end`, as byte addresses.
fn pointers_between(file: &object::File<'_>, start: u64, end: u64) -> Vec<u64> {
    let is_avr = file.architecture() == object::Architecture::Avr;
    let width = match (is_avr, file.is_64()) {
        (true, _) => 2,
        (false, true) => 8,
        (false, false) => 4,
    };
    let Some(size) = end.checked_sub(start).filter(|size| *size > 0) else {
        return Vec::new();
    };
    file.sections()
        .find_map(|section| section.data_range(start, size).ok().flatten())
        .unwrap_or_default()
        .chunks_exact(width)
        .map(|word| {
            let pointer = if file.is_little_endian() {
                word.iter().rev().fold(0, |n, b| (n << 8) | u64::from(*b))
            } else {
                word.iter().fold(0, |n, b| (n << 8) | u64::from(*b))
            };
            // AVR program pointers count 16-bit words.
            if is_avr { pointer * 2 } else { pointer }
        })
        .filter(|pointer| *pointer != 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::write::{Object as WriteObject, Symbol, SymbolSection};
    use object::{
        Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
    };

    /// `.text` at address 0 with `data` in it, and `symbols` as
    /// `(name, address, size, kind)`; `entry` is `e_entry`.
    fn roots_of(
        architecture: Architecture,
        data: &[u8],
        symbols: &[(&str, u64, u64, SymbolKind)],
        entry: u32,
    ) -> Vec<(String, u64, &'static str)> {
        let mut elf = WriteObject::new(BinaryFormat::Elf, architecture, Endianness::Little);
        let text = elf.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
        elf.append_section_data(text, data, 4);
        for (name, value, size, kind) in symbols {
            elf.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: *value,
                size: *size,
                kind: *kind,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Section(text),
                flags: if *kind == SymbolKind::Unknown {
                    // The writer has no default for STT_NOTYPE.
                    SymbolFlags::Elf {
                        st_info: object::elf::STB_GLOBAL << 4,
                        st_other: 0,
                    }
                } else {
                    SymbolFlags::None
                },
            });
        }
        let mut image = elf.write().unwrap();
        image[16..18].copy_from_slice(&[2, 0]);
        image[24..28].copy_from_slice(&entry.to_le_bytes());
        let file = object::File::parse(image.as_slice()).unwrap();
        read_roots(&file)
            .into_iter()
            .map(|r| (r.name, r.address, r.kind))
            .collect()
    }

    #[test]
    fn the_entry_symbol_is_a_root_whatever_its_type() {
        // uno: `__vectors` without a type; teensy41: an object; ESP32: a function.
        for kind in [SymbolKind::Unknown, SymbolKind::Data, SymbolKind::Text] {
            assert_eq!(
                roots_of(
                    Architecture::Riscv32,
                    &[0; 64],
                    &[("start", 16, 0, kind), ("other", 32, 8, SymbolKind::Text)],
                    16
                ),
                vec![("start".to_string(), 16, "entry_point")]
            );
        }
    }

    #[test]
    fn a_known_vector_table_is_a_root() {
        assert_eq!(
            roots_of(
                Architecture::Riscv32,
                &[0; 64],
                &[("_vector_base", 4, 0, SymbolKind::Unknown)],
                0
            ),
            vec![("_vector_base".to_string(), 4, "vector_table")]
        );
    }

    #[test]
    fn functions_in_an_init_array_are_roots() {
        let mut data = vec![0; 64];
        data[8..12].copy_from_slice(&33_u32.to_le_bytes());
        data[12..16].copy_from_slice(&34_u32.to_le_bytes());
        assert_eq!(
            roots_of(
                Architecture::Arm,
                &data,
                &[
                    ("__init_array_start", 8, 0, SymbolKind::Unknown),
                    ("__init_array_end", 16, 0, SymbolKind::Unknown),
                    ("ctor", 33, 8, SymbolKind::Text),
                    ("not_listed", 49, 8, SymbolKind::Text),
                ],
                0
            ),
            vec![("ctor".to_string(), 33, "init_array")]
        );
    }

    #[test]
    fn avr_constructor_lists_hold_word_addresses() {
        let mut data = vec![0; 64];
        data[8..10].copy_from_slice(&16_u16.to_le_bytes());
        assert_eq!(
            roots_of(
                Architecture::Avr,
                &data,
                &[
                    ("__ctors_start", 8, 0, SymbolKind::Unknown),
                    ("__ctors_end", 10, 0, SymbolKind::Unknown),
                    ("ctor", 32, 8, SymbolKind::Text),
                ],
                0
            ),
            vec![("ctor".to_string(), 32, "ctors")]
        );
    }
}
