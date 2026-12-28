//! Address-qualified reference attribution; names alone cannot identify fragments.
use fbuild_core::symbol_analysis::*;
use fbuild_core::{FbuildError, Result};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol, SymbolSection};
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

/// True when `address` lies inside an allocated section that is programmed into
/// the image. Used to accept a disassembly header that owns no row.
fn in_image(map: &FineGrainedSymbolMap, address: u64) -> bool {
    map.output_sections.iter().any(|section| {
        section.in_image
            && address >= section.addr
            && address < section.addr.saturating_add(section.size)
    })
}

/// `nm` rows keyed by name and start address, so an annotation that names a
/// symbol at an interior offset can resolve to the row that covers it.
///
/// A constructor loads a vtable at its ABI address point (two pointer words
/// in), so the load is always interior and the vtable otherwise has no
/// incoming edge (FastLED/fbuild#2668).
struct NmRows {
    exact: std::collections::BTreeMap<(String, u64), SymbolIdentity>,
    ranges: std::collections::BTreeMap<String, Vec<(u64, u64, SymbolIdentity)>>,
    /// Rows by start address, executables first. A pointer word names no
    /// symbol, so only the address it holds can identify it
    /// (FastLED/fbuild#2670).
    by_address: std::collections::BTreeMap<u64, Vec<(u8, SymbolIdentity)>>,
}

impl NmRows {
    fn new(map: &FineGrainedSymbolMap, arm: bool) -> Self {
        let mut exact = std::collections::BTreeMap::new();
        let mut ranges: std::collections::BTreeMap<String, Vec<(u64, u64, SymbolIdentity)>> =
            std::collections::BTreeMap::new();
        let mut by_address: std::collections::BTreeMap<u64, Vec<(u8, SymbolIdentity)>> =
            std::collections::BTreeMap::new();
        for symbol in map.symbols.iter().filter(|s| s.source == "nm") {
            let start = normalized(symbol.address, arm);
            let row = SymbolIdentity::from(symbol);
            exact.insert((symbol.mangled.clone(), start), row.clone());
            if symbol.size > 0 {
                ranges.entry(symbol.mangled.clone()).or_default().push((
                    start,
                    start + symbol.size,
                    row.clone(),
                ));
            }
            let rank = if matches!(symbol.sym_type, 'T' | 't' | 'W' | 'w') {
                0
            } else {
                1
            };
            by_address
                .entry(start)
                .or_default()
                .push((rank, row.clone()));
        }
        for candidates in ranges.values_mut() {
            candidates.sort_by_key(|(start, _, _)| *start);
        }
        for candidates in by_address.values_mut() {
            candidates.sort_by_key(|(rank, _)| *rank);
        }
        Self {
            exact,
            ranges,
            by_address,
        }
    }

    /// The `nm` row a name is reported at, or an external identity.
    fn resolve(&self, name: &str, address: u64) -> SymbolIdentity {
        self.exact
            .get(&(name.to_string(), address))
            .cloned()
            .unwrap_or_else(|| SymbolIdentity {
                name: name.into(),
                address,
                source: "external".into(),
            })
    }

    /// The row that starts exactly at `address`, preferring an executable.
    fn at_address(&self, at: u64) -> Option<SymbolIdentity> {
        self.by_address
            .get(&at)
            .and_then(|rows| rows.first())
            .map(|(_, row)| row.clone())
    }

    /// The nearest row of `name` whose `[start, start + size)` covers `base`.
    fn covering(&self, name: &str, base: u64) -> Option<SymbolIdentity> {
        let candidates = self.ranges.get(name)?;
        let position = candidates.partition_point(|(start, _, _)| *start <= base);
        candidates[..position]
            .iter()
            .rev()
            .find(|(_, end, _)| base < *end)
            .map(|(_, _, id)| id.clone())
    }
}

/// An address-qualified annotation on a disassembly instruction, e.g.
/// `# 100cc <_ZTV7Derived+0x8>` or `l32r a8, 1f600 <_iram_text_start+0x1fc>`.
struct Annotation<'a> {
    name: &'a str,
    /// The `+0xN` interior offset the annotation names, when it carries one.
    offset: Option<u64>,
    address: u64,
}

/// Parse an instruction's trailing `<...>` annotation. `-0x`, `@plt` and
/// `$...` forms name no row they start inside and are dropped.
fn parse_annotation(instruction: &str) -> Option<Annotation<'_>> {
    let close = instruction.rfind('>')?;
    let open = instruction[..close].rfind('<')?;
    let annotation = &instruction[open + 1..close];
    if annotation.ends_with("@plt") || annotation.starts_with('$') {
        return None;
    }
    // `<name+0x8>` names a symbol at an interior offset: a vtable's ABI address
    // point, or a data row picked out of a larger object. Keep dropping `-0x`
    // annotations (a branch one byte back, or the end of a preceding function).
    let (name, offset) = match annotation.rsplit_once("+0x") {
        Some((name, offset)) => match u64::from_str_radix(offset, 16) {
            Ok(offset) => (name, Some(offset)),
            Err(_) => return None,
        },
        None if annotation.contains("-0x") => return None,
        None => (annotation, None),
    };
    let address_text = instruction[..open].split_whitespace().last()?;
    // Xtensa prints an `l32r` literal's value as `(4200cee4 <name>)`.
    let address_text = address_text
        .trim_start_matches('(')
        .trim_start_matches("0x");
    let address = u64::from_str_radix(address_text, 16).ok()?;
    Some(Annotation {
        name,
        offset,
        address,
    })
}

pub(super) fn attribute_disassembly(
    map: &mut FineGrainedSymbolMap,
    text: &str,
    arm: bool,
    image: Option<&dyn super::elf_image::ImageWord>,
) -> usize {
    let rows = NmRows::new(map, arm);
    let mut current: Option<SymbolIdentity> = None;
    let mut seen: BTreeSet<(SymbolIdentity, SymbolIdentity, Option<u64>)> = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Disassembly of section") {
            current = None;
            continue;
        }
        if let Some(header) = trimmed.strip_suffix(":").and_then(|h| h.split_once(" <")) {
            if let (Ok(address), Some(name)) = (
                u64::from_str_radix(header.0.trim_start_matches("0x"), 16),
                header.1.strip_suffix('>'),
            ) {
                let row = rows.resolve(name, normalized(address, arm));
                // A header that lands inside an image section but has no row is
                // still a real source: objdump names `__vectors`, `_reset_handler`
                // and a stripped `memset` there, and their bodies carry the only
                // edges to the reset handlers and the constructor lookups
                // (FastLED/fbuild#2669).
                current = Some(if row.source == "external" && in_image(map, address) {
                    SymbolIdentity {
                        name: name.into(),
                        address: normalized(address, arm),
                        source: "elf".into(),
                    }
                } else {
                    row
                });
                continue;
            }
        }
        let Some(source) = current.as_ref() else {
            continue;
        };
        if source.source == "external" {
            continue;
        }
        let Some((_, instruction)) = trimmed.split_once(':') else {
            continue;
        };
        let Some(annotation) = parse_annotation(instruction) else {
            continue;
        };
        // A PC-relative literal load (`ldr rX, [pc, #n]`) names the pool slot,
        // not the value in it, so the annotation's offset identifies the slot's
        // owner and the word read back from the image identifies the target
        // (FastLED/fbuild#2670).
        if instruction.contains("[pc,") {
            if let Some(target) = literal_pool_target(&rows, image, annotation.address, arm) {
                if source != &target && seen.insert((source.clone(), target.clone(), None)) {
                    map.reference_analysis.edges.push(ReferenceEdge {
                        source: source.clone(),
                        target,
                        kind: ReferenceKind::LiteralPool,
                        offset: None,
                    });
                }
                continue;
            }
        }
        let (target, offset) = match annotation.offset {
            Some(offset) => {
                // Only an offset landing inside a reported row is evidence; a
                // branch within the same function, or a linker marker without a
                // row, stays dropped.
                let Some(base) = annotation.address.checked_sub(offset) else {
                    continue;
                };
                let Some(target) = rows.covering(annotation.name, normalized(base, arm)) else {
                    continue;
                };
                (target, Some(offset))
            }
            None => (
                rows.resolve(annotation.name, normalized(annotation.address, arm)),
                None,
            ),
        };
        // A null pointer, printed with the name of a symbol whose value is 0.
        if target.address == 0 && target.source == "external" {
            continue;
        }
        if source == &target || !seen.insert((source.clone(), target.clone(), offset)) {
            continue;
        }
        // A relative branch inside the reporting function names no second row;
        // an interior offset into another row is a real reference.
        map.reference_analysis.edges.push(ReferenceEdge {
            source: source.clone(),
            target,
            kind: ReferenceKind::Disassembly,
            offset,
        });
    }
    populate_legacy_lists(map);
    seen.len()
}

/// The symbol whose entry address a literal-pool slot holds.
fn literal_pool_target(
    rows: &NmRows,
    image: Option<&dyn super::elf_image::ImageWord>,
    slot: u64,
    arm: bool,
) -> Option<SymbolIdentity> {
    let word = image.and_then(|image| image.word32(slot))?;
    rows.at_address(normalized(word, arm))
}

fn populate_legacy_lists(map: &mut FineGrainedSymbolMap) {
    // Legacy name lists retain instruction references only, including the
    // value a PC-relative literal load reached. Static pointer owners remain
    // separately typed so they are never advertised as callers.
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
    // A twin an instruction never named still holds the bytes that were
    // referenced, so it inherits its address siblings' evidence instead of
    // being reported as referring to nothing (FastLED/fbuild#2672).
    for rows in map.address_aliases().values() {
        let mut references = BTreeSet::new();
        let mut callers = BTreeSet::new();
        for &row in rows {
            let id = SymbolIdentity::from(row);
            if let Some(names) = forward.get(&id) {
                references.extend(names.iter().cloned());
            }
            if let Some(names) = backward.get(&id) {
                callers.extend(names.iter().cloned());
            }
        }
        for &row in rows {
            let id = SymbolIdentity::from(row);
            forward
                .entry(id.clone())
                .or_default()
                .extend(references.iter().cloned());
            backward
                .entry(id.clone())
                .or_default()
                .extend(callers.iter().cloned());
        }
    }
    let ambiguous = map.ambiguous_identities();
    for symbol in &mut map.symbols {
        let id = SymbolIdentity::from(&*symbol);
        if ambiguous.contains(&id) {
            symbol.references_to.clear();
            symbol.called_by.clear();
            continue;
        }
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

/// Names that identify a vector table. It is the image entry on AVR, CH32V and
/// Teensy, but `nm` types it `NOTYPE` or `OBJECT` rather than `Text`, so the
/// type-only rule found no root at all (FastLED/fbuild#2669).
const VECTOR_TABLE_NAMES: [&str; 6] = [
    "__vectors",
    "_vectors",
    "vector_table",
    "ImageVectorTable",
    "_xt_interrupt_table",
    "__isr_vector",
];

/// The C runtime's constructor arrays as the pair of linker-provided boundary
/// symbols around each one. Both ends are zero-sized in `nm`, and the linker
/// may fold the pointers into a code section (Teensy's `__init_array` lives in
/// `.text.code`), so the pair is the only evidence of where the words are.
const CONSTRUCTOR_ARRAYS: [(&str, &str, &str); 3] = [
    ("__init_array_start", "__init_array_end", "init_array"),
    ("__preinit_array_start", "__preinit_array_end", "init_array"),
    ("__ctors_start", "__ctors_end", "ctors"),
];

/// Defined, named, non-absolute ELF symbols with the Thumb-bit normalisation
/// applied to the address, so a lookup matches the rows built from `nm`.
fn defined_symbols(file: &object::File<'_>, arm: bool) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for symbol in file.symbols() {
        // A zero-size vector table is NOTYPE, so `object`'s `is_definition()`
        // rejects it. Any symbol bound to a section is a definition here.
        match symbol.section() {
            SymbolSection::Undefined | SymbolSection::Absolute | SymbolSection::Common => continue,
            _ => {}
        }
        let Ok(name) = symbol.name() else { continue };
        // `$d`, `$t` and `$x...` are compiler mapping symbols, not symbols.
        if name.is_empty() || name.starts_with('$') {
            continue;
        }
        out.push((normalized(symbol.address(), arm), name.to_string()));
    }
    out
}

/// The bytes at `[address, address + size)` of the loaded image, from a
/// segment or, failing that, a section.
fn image_bytes<'data>(
    file: &object::File<'data, &'data [u8]>,
    address: u64,
    size: u64,
) -> Option<&'data [u8]> {
    for segment in file.segments() {
        let Ok(data) = segment.data() else { continue };
        let start = segment.address();
        if address < start || address - start + size > data.len() as u64 {
            continue;
        }
        let offset = (address - start) as usize;
        return data.get(offset..offset + size as usize);
    }
    for section in file.sections() {
        let Ok(data) = section.data() else { continue };
        let start = section.address();
        if address < start || address - start + size > data.len() as u64 {
            continue;
        }
        let offset = (address - start) as usize;
        return data.get(offset..offset + size as usize);
    }
    None
}

/// How wide a pointer is on this image. AVR code and data pointers are two
/// bytes.
fn pointer_width(file: &object::File<'_>) -> u64 {
    if file.architecture() == object::Architecture::Avr {
        2
    } else if file.is_64() {
        8
    } else {
        4
    }
}

/// One constructor-array word as an address. AVR's `__do_global_ctors` walks
/// program-memory *word* addresses: the uno fixture stores 0x5a1 for the
/// constructor at 0xb42.
fn constructor_pointer(bytes: &[u8], width: u64) -> u64 {
    let mut value = 0u64;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u64::from(*byte) << (8 * index as u64);
    }
    if width == 2 { value * 2 } else { value }
}

/// A root's identity: the existing report row when the symbol is sized, and an
/// `elf`-provenance identity otherwise, because a zero-size symbol owns no
/// bytes and is not in the byte tables (FastLED/fbuild#2669).
fn root_identity(
    map: &FineGrainedSymbolMap,
    name: &str,
    address: u64,
    arm: bool,
) -> SymbolIdentity {
    map.symbols
        .iter()
        .find(|s| s.source == "nm" && s.mangled == name && normalized(s.address, arm) == address)
        .map(SymbolIdentity::from)
        .unwrap_or_else(|| SymbolIdentity {
            name: name.into(),
            address,
            source: "elf".into(),
        })
}

fn push_root(roots: &mut Vec<RetentionRoot>, root: RetentionRoot) {
    let duplicate = roots.iter().any(|seen| {
        seen.kind == root.kind
            && seen.symbol.name == root.symbol.name
            && seen.symbol.address == root.symbol.address
    });
    if !duplicate {
        roots.push(root);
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
    let entry = normalized(file.entry(), arm);
    let defined = defined_symbols(&file, arm);
    let mut roots: Vec<RetentionRoot> = Vec::new();
    // The image entry is a root whatever the ELF types the symbol as: AVR
    // `__vectors` and CH32V `_start` are NOTYPE, Teensy's `ImageVectorTable`
    // is OBJECT (FastLED/fbuild#2669).
    for (address, name) in &defined {
        if *address == entry {
            push_root(
                &mut roots,
                RetentionRoot {
                    symbol: root_identity(map, name, *address, arm),
                    kind: "entry_point".into(),
                },
            );
        }
    }
    for (address, name) in &defined {
        if VECTOR_TABLE_NAMES.contains(&name.as_str()) {
            push_root(
                &mut roots,
                RetentionRoot {
                    symbol: root_identity(map, name, *address, arm),
                    kind: "vector_table".into(),
                },
            );
        }
    }
    // Static constructors are only reachable through these arrays.
    let width = pointer_width(&file);
    for (start_name, end_name, kind) in CONSTRUCTOR_ARRAYS {
        let boundary = |wanted: &str| {
            defined
                .iter()
                .find(|(_, name)| name == wanted)
                .map(|(address, _)| *address)
        };
        let (Some(start), Some(end)) = (boundary(start_name), boundary(end_name)) else {
            continue;
        };
        if end <= start {
            continue;
        }
        let Some(data) = image_bytes(&file, start, end - start) else {
            continue;
        };
        for word in data.chunks_exact(width as usize) {
            let pointer = constructor_pointer(word, width);
            if pointer == 0 {
                continue;
            }
            let address = normalized(pointer, arm);
            if let Some((_, name)) = defined.iter().find(|(start, _)| *start == address) {
                push_root(
                    &mut roots,
                    RetentionRoot {
                        symbol: root_identity(map, name, address, arm),
                        kind: kind.into(),
                    },
                );
            }
        }
    }
    map.reference_analysis.roots.extend(roots);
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
    // Every name at one address covers the same bytes, so an edge or a root
    // that names one of them explains all of them (FastLED/fbuild#2672).
    let mut explained: BTreeSet<_> = incoming.union(&roots).cloned().collect();
    for rows in map.address_aliases().values() {
        let ids: BTreeSet<SymbolIdentity> =
            rows.iter().map(|row| SymbolIdentity::from(*row)).collect();
        if ids.iter().any(|id| explained.contains(id)) {
            explained.extend(ids);
        }
    }
    map.reference_analysis.unexplained = map
        .symbols
        .iter()
        .filter(|s| {
            s.size > 0
                && s.referenced_by.is_empty()
                && !explained.contains(&SymbolIdentity::from(*s))
        })
        .map(SymbolIdentity::from)
        .collect();
    let unresolved: BTreeSet<_> = map
        .reference_analysis
        .edges
        .iter()
        .flat_map(|e| [&e.source, &e.target])
        .filter(|id| id.source == "external")
        .map(|id| (id.name.clone(), id.address))
        .collect();
    map.reference_analysis.unresolved = unresolved
        .into_iter()
        .map(|(name, address)| UnresolvedReference { name, address })
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vtable_at_its_abi_address_point_is_a_reference() {
        // A constructor loads a vtable at `_ZTV...+2*pointer size`, i.e. at an
        // interior offset, so this annotation is the only edge the vtable gets
        // (FastLED/fbuild#2668).
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![
                (0x100, 32, 'T', "ctor".into()),
                (0x1f000, 0x10, 'r', "_ZTV1A".into()),
            ],
            vec!["ctor".into(), "_ZTV1A".into()],
            vec![],
        );
        let disassembly = "00000100 <ctor>:\n\
            100:\taddi\ta5,a5,-248 # 1f008 <_ZTV1A+0x8>\n";
        assert_eq!(attribute_disassembly(&mut map, disassembly, false, None), 1);
        let edge = &map.reference_analysis.edges[0];
        assert_eq!(edge.kind, ReferenceKind::Disassembly);
        assert_eq!(edge.target.name, "_ZTV1A");
        assert_eq!(edge.target.address, 0x1f000);
        assert_eq!(edge.offset, Some(8));
    }

    #[test]
    fn an_interior_offset_outside_a_reported_row_is_still_dropped() {
        // `caller+0x2` is a relative branch inside the reporting function and
        // `_iram_text_start+0x1fc` names a linker marker without a row: neither
        // may invent an edge.
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![(0x100, 0x20, 'T', "caller".into())],
            vec!["caller".into()],
            vec![],
        );
        for line in [
            "call\t102 <caller+0x2>",
            "l32r\ta8, 1f600 <_iram_text_start+0x1fc>",
        ] {
            let text = format!("00000100 <caller>:\n 100:\t{line}\n");
            assert_eq!(
                attribute_disassembly(&mut map, &text, false, None),
                0,
                "{line}"
            );
        }
    }
    #[test]
    fn legacy_lists_do_not_bind_an_overlay_by_input_order() {
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![
                (0x100, 16, 'T', "caller".into()),
                (0x200, 8, 'B', "state".into()),
            ],
            vec!["caller".into(), "state".into()],
            vec![],
        );
        map.symbols.push(map.symbols[1].clone());
        map.symbols[1].output_section = Some(".bss".into());
        map.symbols[2].output_section = Some(".tbss".into());
        attribute_disassembly(
            &mut map,
            "100 <caller>:\n 100: load 200 <state>\n",
            false,
            None,
        );
        assert!(map.symbols.iter().all(|s| s.called_by.is_empty()));
        assert_eq!(map.symbols[0].references_to, ["state"]);
    }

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
                false,
                None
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
                false,
                None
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
            403763fa:\tffc881        \tl32r\ta8, 40374600 <_iram_text_start+0x1fc> (4200cee4 <system_early_init>)\n\
            403763fd:\t0008e0        \tcallx8\ta8\n";
        assert_eq!(attribute_disassembly(&mut map, disassembly, false, None), 1);
        let target = map
            .symbols
            .iter()
            .find(|s| s.address == 0x4200cee4 && s.mangled == "system_early_init")
            .unwrap();
        assert_eq!(target.called_by, vec!["call_start_cpu0"]);
        let edge = &map.reference_analysis.edges[0];
        assert_eq!(edge.target.address, target.address);
        assert_eq!(edge.target.source, "nm");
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
            assert_eq!(
                attribute_disassembly(&mut map, &text, false, None),
                0,
                "{line}"
            );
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
        assert_eq!(attribute_disassembly(&mut map, text, true, None), 1);
    }
    #[test]
    fn a_disassembly_header_inside_the_image_is_a_source_without_a_row() {
        // `objdump` prints `__vectors` at 0: the ELF types it NOTYPE and gives
        // it no size, so it is stripped from the byte tables, but its body holds
        // the only edge to the AVR reset handler (FastLED/fbuild#2669).
        let ranges = parse_linker_map(
            "\
Linker script and memory map

.text           0x00000000       0xde0
 .vectors       0x00000000       0x68 crtatmega328p.o
 .text          0x00000068       0x2 ltrans0.o
",
        );
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![(0xaae, 148, 'T', "__vector_16".into())],
            vec!["__vector_16".into()],
            ranges,
        );
        let text = "00000000 <__vectors>:\n 0:\tjmp\t0xaae <__vector_16>\n";
        assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
        let edge = &map.reference_analysis.edges[0];
        assert_eq!(edge.source.name, "__vectors");
        assert_eq!(edge.source.source, "elf");
        assert_eq!(edge.target.name, "__vector_16");
    }

    #[test]
    fn a_disassembly_header_outside_the_image_stays_unresolved() {
        // A header objdump synthesised for a linker marker names no section in
        // the image, so it must not become a source (FastLED/fbuild#2669).
        let ranges = parse_linker_map(
            "\
Linker script and memory map

.text           0x00000000       0xde0
 .text          0x00000068       0x2 ltrans0.o
",
        );
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![(0xaae, 148, 'T', "__vector_16".into())],
            vec!["__vector_16".into()],
            ranges,
        );
        let text = "000f000 <stray>:\n f000:\tjmp\t0xaae <__vector_16>\n";
        assert_eq!(attribute_disassembly(&mut map, text, false, None), 0);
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

    #[test]
    fn merged_string_pool_gets_no_fragment_owner_edge() {
        // `ld` keeps the first contributor's function name on the row of a
        // string pool that folded every other object's strings into it
        // (FastLED/fbuild#2651). That function owns none of those bytes, so
        // the pool must not become one of its fragments.
        let ranges = parse_linker_map(
            "\
Linker script and memory map

.flash.text     0x3c000100       0x10
 .text.fa
                0x3c000100       0x10 a.o
.flash.rodata   0x3c030000       0x40
 .rodata.fa.str1.1
                0x3c030000       0x40 a.o
                                         0x10 (size before relaxing)
 .rodata.fb.str1.1
                0x3c030010        0x0 b.o
                                         0x30 (size before relaxing)
",
        );
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![(0x3c000100, 0x10, 'T', "fa".into())],
            vec!["fa".into()],
            ranges,
        );
        finalize(&mut map);
        assert!(
            map.symbols
                .iter()
                .any(|s| s.mangled.starts_with("[merged strings] ")),
            "the pool must be reported as a pool: {:?}",
            map.symbols
        );
        assert!(
            map.reference_analysis
                .edges
                .iter()
                .all(|e| e.kind != ReferenceKind::FragmentOwner),
            "no function may own the merged pool: {:?}",
            map.reference_analysis.edges
        );
    }
}
