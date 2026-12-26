//! Address-qualified reference attribution; names alone cannot identify fragments.
use fbuild_core::symbol_analysis::*;
use fbuild_core::{FbuildError, MemoryRegion, Result};
use object::{Object, ObjectSection, ObjectSymbol};
use std::collections::BTreeSet;
use std::path::Path;

fn normalized(address: u64, arm: bool) -> u64 {
    if arm { address & !1 } else { address }
}

fn identity(map: &FineGrainedSymbolMap, name: &str, address: u64, arm: bool) -> SymbolIdentity {
    map.symbols
        .iter()
        .find(|s| s.source == "nm" && s.mangled == name && normalized(s.address, arm) == address)
        .map(SymbolIdentity::from)
        .unwrap_or_else(|| SymbolIdentity {
            name: name.into(),
            address,
            source: "external".into(),
        })
}

/// A symbol without a sized `nm` row, such as an assembly label.
fn external(name: String, address: u64) -> SymbolIdentity {
    SymbolIdentity {
        name,
        address,
        source: "external".into(),
    }
}

/// The code below one disassembly header.
struct Block {
    source: SymbolIdentity,
    /// First address behind the symbol; `None` for a label without a size.
    end: Option<u64>,
}

impl Block {
    /// Code behind a function, such as crt's `.init9`, has no symbol. Name it
    /// the way objdump would, so that it does not count as that function's.
    fn leave_symbol(&mut self, end: u64) {
        let offset = end - (self.source.address.min(end));
        self.source = external(format!("{}+{offset:#x}", self.source.name), end);
        self.end = None;
    }
}

/// A sized symbol of the ELF.
struct Row {
    id: SymbolIdentity,
    size: u64,
    is_code: bool,
}

/// The value of a `.word` line, which is how objdump prints a literal pool.
fn pool_word(instruction: &str) -> Option<u64> {
    let mut tokens = instruction.split_whitespace();
    if tokens.next()? != ".word" {
        return None;
    }
    u64::from_str_radix(tokens.next()?.trim_start_matches("0x"), 16).ok()
}

fn functions_at(
    by_address: &std::collections::BTreeMap<u64, Vec<&Row>>,
    address: u64,
) -> Vec<(SymbolIdentity, u64)> {
    by_address
        .get(&address)
        .into_iter()
        .flatten()
        .filter(|row| row.is_code)
        .map(|row| (row.id.clone(), 0))
        .collect()
}

/// What an ARM pool word points to: the Thumb functions that start there, or
/// the object that contains the address, with the offset into it.
///
/// With section anchors GCC loads the address of the first object of a block
/// and reaches its neighbours by offset; the edge then names that first object.
fn pool_targets(
    by_address: &std::collections::BTreeMap<u64, Vec<&Row>>,
    value: u64,
) -> Vec<(SymbolIdentity, u64)> {
    if value & 1 == 1 {
        let functions = functions_at(by_address, value & !1);
        if !functions.is_empty() {
            return functions;
        }
    }
    let Some((start, rows)) = by_address.range(..=value).next_back() else {
        return Vec::new();
    };
    let offset = value - start;
    rows.iter()
        .filter(|row| !row.is_code && offset < row.size)
        .map(|row| (row.id.clone(), offset))
        .collect()
}

/// The symbol objdump names at the end of an instruction line.
struct Annotation<'a> {
    name: &'a str,
    /// Address of the symbol itself, without the printed offset.
    base: u64,
    offset: u64,
}

/// Parse an instruction (mnemonic and operands) into the reference it makes.
///
/// `None` for everything that names a symbol without referring to it: mapping
/// symbols, PLT stubs, bare addresses, literal-pool slots, and branches to the
/// inside of a function.
fn annotation(instruction: &str) -> Option<Annotation<'_>> {
    let instruction = instruction.trim();
    let mnemonic = instruction.split_whitespace().next()?;
    let close = instruction.rfind('>')?;
    let open = instruction[..close].rfind('<')?;
    let label = &instruction[open + 1..close];
    if label.contains("-0x")
        || label.ends_with("@plt")
        || label.starts_with('$')
        || label.starts_with("0x")
    {
        return None;
    }
    // The address stands before the label: after a space (`# 4200f008 <`),
    // a comma (`beqz a5,42000100 <`), or, for the value of an Xtensa `l32r`,
    // a parenthesis (`(4200cee4 <`).
    let address = instruction[..open]
        .trim_end()
        .rsplit([' ', '\t', ',', '('])
        .next()?;
    let address = u64::from_str_radix(address.trim_start_matches("0x"), 16).ok()?;
    let (name, offset) = match label.split_once("+0x") {
        Some((name, offset)) => (name, u64::from_str_radix(offset, 16).ok()?),
        None => (label, 0),
    };
    // The only label of a PC-relative load is the pool slot, not its value.
    let is_l32r_value = instruction[..open].contains("> (");
    if mnemonic.starts_with("l32r") && !is_l32r_value
        || mnemonic.starts_with("ldr") && instruction.contains("[pc")
    {
        return None;
    }
    // Only an operand can point into an object; a jump to an offset is a
    // branch inside a function, or data read as code.
    let is_data_operand = is_l32r_value
        || instruction[..open].contains(" # ") && !mnemonic.starts_with('j')
        || matches!(mnemonic, "lds" | "sts");
    if offset != 0 && !is_data_operand {
        return None;
    }
    Some(Annotation {
        name,
        base: address.checked_sub(offset)?,
        offset,
    })
}

pub(super) fn attribute_disassembly(
    map: &mut FineGrainedSymbolMap,
    text: &str,
    arm: bool,
) -> usize {
    let index: std::collections::BTreeMap<_, _> = map
        .symbols
        .iter()
        .filter(|s| s.source == "nm")
        .map(|s| {
            (
                (s.mangled.clone(), normalized(s.address, arm)),
                Row {
                    id: SymbolIdentity::from(s),
                    size: s.size,
                    is_code: matches!(s.sym_type, 'T' | 't' | 'W' | 'w'),
                },
            )
        })
        .collect();
    let row_at = |name: &str, address: u64| index.get(&(name.to_string(), address));
    let mut by_address = std::collections::BTreeMap::<u64, Vec<&Row>>::new();
    for ((_, address), row) in &index {
        by_address.entry(*address).or_default().push(row);
    }
    let mut current: Option<Block> = None;
    let mut seen = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Disassembly of section") {
            current = None;
            continue;
        }
        if let Some((address, name)) = header(trimmed) {
            let address = normalized(address, arm);
            current = Some(match row_at(name, address) {
                Some(row) => Block {
                    source: row.id.clone(),
                    end: Some(address + row.size),
                },
                None => Block {
                    source: external(name.into(), address),
                    end: None,
                },
            });
            continue;
        }
        let Some(block) = &mut current else {
            continue;
        };
        let Some((at, instruction)) = trimmed.split_once(':') else {
            continue;
        };
        if let (Some(end), Ok(at)) = (block.end, u64::from_str_radix(at, 16)) {
            if at >= end {
                block.leave_symbol(end);
            }
        }
        let source = &block.source;
        let is_label = block.end.is_none();
        if let Some(value) = pool_word(instruction) {
            let targets = if arm {
                pool_targets(&by_address, value)
            } else if is_label {
                functions_at(&by_address, value)
            } else {
                Vec::new()
            };
            for (target, offset) in targets {
                if *source != target && seen.insert((source.clone(), target.clone())) {
                    map.reference_analysis.edges.push(ReferenceEdge {
                        source: source.clone(),
                        target,
                        kind: if is_label {
                            ReferenceKind::DataPointer
                        } else {
                            ReferenceKind::LiteralPool
                        },
                        offset: (offset != 0).then_some(offset),
                    });
                }
            }
            continue;
        }
        let Some(annotation) = annotation(instruction) else {
            continue;
        };
        let base = normalized(annotation.base, arm);
        let row = row_at(annotation.name, base);
        let Some(target) = annotated_target(&annotation, base, row, instruction) else {
            continue;
        };
        if *source == target || !seen.insert((source.clone(), target.clone())) {
            continue;
        }
        map.reference_analysis.edges.push(ReferenceEdge {
            source: source.clone(),
            target,
            kind: ReferenceKind::Disassembly,
            offset: (annotation.offset != 0).then_some(annotation.offset),
        });
    }
    populate_legacy_lists(map);
    seen.len()
}

/// Parse `<address> <name>:`, the line above the code of a symbol.
fn header(line: &str) -> Option<(u64, &str)> {
    let (address, name) = line.strip_suffix(':')?.split_once(" <")?;
    let address = u64::from_str_radix(address.trim_start_matches("0x"), 16).ok()?;
    Some((address, name.strip_suffix('>')?))
}

/// The symbol an annotation refers to, or `None` if it only looks like one.
fn annotated_target(
    annotation: &Annotation<'_>,
    base: u64,
    row: Option<&Row>,
    instruction: &str,
) -> Option<SymbolIdentity> {
    let Some(row) = row else {
        // An offset from a label without a size says nothing. Address 0 is a
        // null pointer with the name of a symbol whose value is 0.
        let is_reference = annotation.offset == 0 && base != 0;
        return is_reference.then(|| external(annotation.name.into(), base));
    };
    // objdump names the nearest symbol below, however far away.
    let is_behind = annotation.offset != 0 && annotation.offset >= row.size;
    // A store cannot target code: objdump printed the address a base register
    // held earlier.
    let is_stale = row.is_code && is_store(instruction);
    (!is_behind && !is_stale).then(|| row.id.clone())
}

/// RISC-V stores, the ones objdump annotates from a tracked register.
fn is_store(instruction: &str) -> bool {
    matches!(
        instruction.split_whitespace().next(),
        Some("sb" | "sh" | "sw" | "sd" | "fsw" | "fsd")
    )
}

fn populate_legacy_lists(map: &mut FineGrainedSymbolMap) {
    // Legacy name lists retain instruction references only. Static pointer
    // owners remain separately typed so they are never advertised as callers.
    let mut forward = std::collections::BTreeMap::<SymbolIdentity, BTreeSet<String>>::new();
    let mut backward = std::collections::BTreeMap::<SymbolIdentity, BTreeSet<String>>::new();
    for edge in &map.reference_analysis.edges {
        if !matches!(
            edge.kind,
            ReferenceKind::Disassembly | ReferenceKind::LiteralPool
        ) {
            continue;
        }
        forward
            .entry(edge.source.clone())
            .or_default()
            .insert(edge.target.name.clone());
        backward
            .entry(edge.target.clone())
            .or_default()
            .insert(edge.source.name.clone());
    }
    for symbol in &mut map.symbols {
        let id = SymbolIdentity::from(&*symbol);
        symbol.references_to = forward
            .remove(&id)
            .unwrap_or_default()
            .into_iter()
            .collect();
        symbol.called_by = backward
            .remove(&id)
            .unwrap_or_default()
            .into_iter()
            .collect();
    }
}

pub(super) fn probe_elf(map: &mut FineGrainedSymbolMap, path: &Path) -> Result<bool> {
    let bytes = std::fs::read(path).map_err(FbuildError::Io)?;
    let file = object::File::parse(bytes.as_slice())
        .map_err(|e| FbuildError::BuildFailed(format!("reference ELF probe: {e}")))?;
    if !matches!(
        file.kind(),
        object::ObjectKind::Executable | object::ObjectKind::Dynamic
    ) {
        return Err(FbuildError::BuildFailed(
            "Reference roots require a final executable/shared ELF, not a relocatable object."
                .into(),
        ));
    }
    let arm = file.architecture() == object::Architecture::Arm;
    // nm's weak-object V/v does not encode its storage region. Use the
    // allocated ELF section, not a Flash guess or a mangled-name heuristic.
    let mut weak = std::collections::BTreeMap::new();
    for symbol in file.symbols() {
        let (Ok(name), Some(section_index)) = (symbol.name(), symbol.section_index()) else {
            continue;
        };
        let section = file
            .section_by_index(section_index)
            .map_err(|e| FbuildError::BuildFailed(e.to_string()))?;
        if !matches!(section.flags(), object::SectionFlags::Elf {sh_flags} if sh_flags & u64::from(object::elf::SHF_ALLOC) != 0)
        {
            continue;
        }
        let section_name = section.name().unwrap_or("");
        // Placement in a flash-mapped output section wins over the
        // writable flag: `.data.rel.ro` vtables/typeinfo are SHF_WRITE
        // before relocation, yet the linker lands them in
        // `.flash.rodata`, where they are read-only bytes of the image
        // (FastLED/fbuild#1832).
        let region = if is_flash_mapped_output_section(section_name) {
            MemoryRegion::Flash
        } else if section.kind() == object::SectionKind::UninitializedData
            || matches!(section.flags(), object::SectionFlags::Elf {sh_flags} if sh_flags & u64::from(object::elf::SHF_WRITE) != 0)
        {
            MemoryRegion::Ram
        } else {
            MemoryRegion::Flash
        };
        weak.insert(
            (name.to_string(), symbol.address()),
            (region, section_name.to_string()),
        );
    }
    map.symbols.retain_mut(|symbol| {
        if !matches!(symbol.sym_type, 'V' | 'v') {
            return true;
        }
        let Some((region, section)) = weak.get(&(symbol.mangled.clone(), symbol.address)) else {
            return false;
        };
        symbol.region = *region;
        symbol.output_section = Some(section.clone());
        true
    });
    map.recompute_totals();
    for root in super::retention_roots::read_roots(&file) {
        let symbol = identity(map, &root.name, normalized(root.address, arm), arm);
        map.reference_analysis.roots.push(RetentionRoot {
            symbol,
            kind: root.kind.into(),
        });
    }
    Ok(arm)
}

pub(super) fn static_edges(map: &mut FineGrainedSymbolMap, path: &Path, arm: bool) {
    match super::elf_references::read_vtable_references(path) {
        Ok(edges) => {
            map.reference_analysis.static_data.status = AnalysisStatus::Analyzed;
            for edge in edges {
                let source = identity(map, &edge.source_name, edge.source_address, arm);
                let target = identity(map, &edge.target_name, edge.target_address, arm);
                map.reference_analysis.edges.push(ReferenceEdge {
                    source,
                    target,
                    kind: edge.kind,
                    offset: Some(edge.offset),
                });
            }
        }
        Err(e) => {
            map.reference_analysis.static_data.status = AnalysisStatus::Error;
            map.reference_analysis.static_data.reason = Some(e.to_string());
        }
    }
}

pub(super) fn finalize(map: &mut FineGrainedSymbolMap) {
    // Map-derived pools carry a compiler-provided owning function name.
    // Keep ownership separate from a machine instruction or pointer edge.
    let mut owners = std::collections::BTreeMap::<_, Vec<&FineGrainedSymbol>>::new();
    for owner in &map.symbols {
        if owner.source != "nm" || !matches!(owner.sym_type, 'T' | 't' | 'W' | 'w') {
            continue;
        }
        if let Some(object) = owner.object.as_deref() {
            owners
                .entry((owner.mangled.as_str(), owner.archive.as_deref(), object))
                .or_default()
                .push(owner);
        }
    }
    for fragment in &map.symbols {
        if fragment.source != "map-derived" {
            continue;
        }
        let Some(object) = fragment.object.as_deref() else {
            continue;
        };
        let Some(candidates) = owners.get(&(
            fragment.mangled.as_str(),
            fragment.archive.as_deref(),
            object,
        )) else {
            continue;
        };
        if let [owner] = candidates.as_slice() {
            map.reference_analysis.edges.push(ReferenceEdge {
                source: (*owner).into(),
                target: fragment.into(),
                kind: ReferenceKind::FragmentOwner,
                offset: None,
            });
        }
    }
    let incoming: BTreeSet<_> = map
        .reference_analysis
        .edges
        .iter()
        .map(|e| e.target.clone())
        .collect();
    let roots: BTreeSet<_> = map
        .reference_analysis
        .roots
        .iter()
        .map(|r| r.symbol.clone())
        .collect();
    map.reference_analysis.unexplained = map
        .symbols
        .iter()
        .filter(|s| {
            s.size > 0
                && s.referenced_by.is_empty()
                && !incoming.contains(&SymbolIdentity::from(*s))
                && !roots.contains(&SymbolIdentity::from(*s))
        })
        .map(SymbolIdentity::from)
        .collect();
    let unresolved: BTreeSet<_> = map
        .reference_analysis
        .edges
        .iter()
        .map(|e| &e.target)
        .filter(|id| id.source == "external")
        .map(|id| (id.name.clone(), id.address))
        .collect();
    map.reference_analysis.unresolved = unresolved
        .into_iter()
        .map(|(name, address)| UnresolvedReference { name, address })
        .collect();
}

#[cfg(test)]
#[path = "disassembly_tests.rs"]
mod disassembly_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disassembly_edges_do_not_leak_into_same_name_rodata_fragments() {
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![
                (0x100, 16, 'T', "caller".into()),
                (0x200, 16, 'T', "target".into()),
                (0x300, 8, 'r', "target".into()),
            ],
            vec!["caller".into(), "target".into(), "target".into()],
            vec![],
        );
        map.symbols[2].source = "map-derived".into();
        assert_eq!(
            attribute_disassembly(
                &mut map,
                "00000100 <caller>:\n 100: call 200 <target>\n",
                false
            ),
            1
        );
        assert_eq!(map.symbols[1].called_by, vec!["caller"]);
        assert!(map.symbols[2].called_by.is_empty());
        assert_eq!(map.reference_analysis.edges[0].target.address, 0x200);
    }
    #[test]
    fn missing_local_or_rom_symbols_remain_addressed_external_targets() {
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![(0x100, 16, 'T', "caller".into())],
            vec!["caller".into()],
            vec![],
        );
        assert_eq!(
            attribute_disassembly(
                &mut map,
                "00000100 <caller>:\n 100: call 400 <rom_func>\n",
                false
            ),
            1
        );
        let edge = &map.reference_analysis.edges[0];
        assert_eq!(edge.target.source, "external");
        assert_eq!(edge.target.address, 0x400);
    }
    #[test]
    fn xtensa_l32r_literal_value_is_a_reference() {
        // -mlongcalls: objdump prints the literal's value in parentheses,
        // and `callx8` itself has no annotation (FastLED/fbuild#2667).
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![
                (0x403763f4, 32, 'T', "call_start_cpu0".into()),
                (0x4200cee4, 619, 'T', "system_early_init".into()),
            ],
            vec!["call_start_cpu0".into(), "system_early_init".into()],
            vec![],
        );
        let disassembly = "403763f4 <call_start_cpu0>:\n\
            403763fa:\tl32r\ta8, 40374600 <_iram_text_start+0x1fc> (4200cee4 <system_early_init>)\n\
            403763fd:\tcallx8\ta8\n";
        assert_eq!(attribute_disassembly(&mut map, disassembly, false), 1);
        assert_eq!(map.symbols[1].called_by, vec!["call_start_cpu0"]);
        assert_eq!(map.reference_analysis.edges[0].target.source, "nm");
    }
    #[test]
    fn a_null_value_is_no_reference_to_the_symbol_at_address_zero() {
        // An l32r of the constant 0, and an AVR call to an undefined weak
        // function: objdump names whatever symbol has the value 0.
        for line in [
            "l32r\ta8, 40375164 <_iram_text_start+0xd60> (0 <IDF_TARGET_ESP32S3>)",
            "call\t0\t; 0x0 <__vectors>",
        ] {
            let mut map = build_fine_grained_map(
                "x".into(),
                None,
                vec![(0x100, 16, 'T', "caller".into())],
                vec!["caller".into()],
                vec![],
            );
            let text = format!("00000100 <caller>:\n 100:\t{line}\n");
            assert_eq!(attribute_disassembly(&mut map, &text, false), 0, "{line}");
        }
    }
    #[test]
    fn a_sized_function_at_address_zero_is_still_a_target() {
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![
                (0x0, 16, 'T', "itcm_first".into()),
                (0x100, 16, 'T', "caller".into()),
            ],
            vec!["itcm_first".into(), "caller".into()],
            vec![],
        );
        let text = "00000100 <caller>:\n 100:\tbl\t0 <itcm_first>\n";
        assert_eq!(attribute_disassembly(&mut map, text, true), 1);
    }
    #[test]
    fn same_name_local_fragment_owners_require_matching_object_provenance() {
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![
                (0x100, 16, 'T', "local_fn".into()),
                (0x200, 16, 'T', "local_fn".into()),
                (0x300, 8, 'r', "local_fn".into()),
                (0x400, 8, 'r', "local_fn".into()),
            ],
            vec!["local_fn".into(); 4],
            vec![],
        );
        for (i, symbol) in map.symbols.iter_mut().enumerate() {
            symbol.object = Some(if i % 2 == 0 { "first.o" } else { "second.o" }.into());
            if i >= 2 {
                symbol.source = "map-derived".into();
            }
        }
        finalize(&mut map);
        assert_eq!(map.reference_analysis.edges.len(), 2);
        assert!(
            map.reference_analysis
                .edges
                .iter()
                .all(|e| (e.source.address == 0x100 && e.target.address == 0x300)
                    || (e.source.address == 0x200 && e.target.address == 0x400))
        );
    }
}
