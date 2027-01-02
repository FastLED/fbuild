//! Fine-grained per-symbol bloat analysis.
//!
//! Glues together three sources of truth to produce a single row per live
//! symbol in an ELF — *demangled name*, size, address, sym-type, region,
//! plus *which archive + object file + output section* the linker placed
//! it in. Designed for diffing two builds at the symbol level so growth
//! between releases can be pinpointed (e.g. "+74 KB came from
//! `libFastLED.a(fl.channels+.cpp.o):fl::Channel::showPixels`").
//!
//! Sources:
//! - `nm --print-size --size-sort --reverse-sort -S <elf>` → mangled name,
//!   address, size, sym-type. Pure address+size facts.
//! - `<linker>.map` → per-input-section ranges with the source archive
//!   and object. Carries the attribution information `nm` does not.
//! - `c++filt` → demangling (subprocess; not done in this module — the
//!   caller passes already-demangled names alongside mangled ones).
//!
//! The parsing in this file is intentionally **pure** (no subprocess,
//! no fs I/O for tool invocation) so it can be unit-tested without a
//! cross toolchain. Subprocess drivers live in `fbuild_build`.

mod aliases;
mod allocated;
pub mod check;
mod coverage;
mod cref;
pub mod evidence;
pub mod graph;
mod image_sections;
mod lookup;
mod lto;
mod map_check;
mod map_rows;
pub mod markers;
pub mod merged_pools;
mod owner;
pub mod references;
pub mod retained;
pub mod rollup;
mod totals;
pub use evidence::{PassEvidence, ReferenceEvidence};
pub use owner::{extract_owner_from_section, pool_name};
pub use references::*;
pub use retained::{
    RetainedCycle, RetainedGroup, RetainedReport, RetainedSymbol, analyze as retained_analysis,
};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use allocated::{retain_allocated_fills, retain_allocated_ranges};
pub use check::check_report;
#[cfg(test)]
use coverage::union_spans;
pub use coverage::{NmCoverage, nm_coverage};
use coverage::{nm_range_covers, placed_coverage};
pub use cref::{SymbolReference, parse_cref_table};
pub use graph::{
    BackrefGraph, GraphConfig, GraphDepth, GraphEdge, GraphNode, NodeKind, TuIndex,
    sanitize_filename, sanitize_id,
};
pub use image_sections::{ElfSection, ImageSection, Placement, SectionTable};
pub use lookup::{SymbolLookup, SymbolQuery};
pub use map_check::{
    MapFormatError, MapMismatch, SectionExtent, find_map_mismatch, parse_output_sections,
};
pub use map_rows::{FillSpan, LinkerLayout, parse_linker_layout, parse_linker_map};
pub use markers::{
    parse_linker_script_assignments, parse_linker_script_labels, parse_linker_script_symbols,
    strip_linker_markers, strip_unsized_symbols,
};
pub use merged_pools::MergedShare;
pub use rollup::{RollupRow, Rollups};

use crate::MemoryRegion;

/// Another name for the same bytes as a canonical row (FastLED/fbuild#2683).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SymbolAlias {
    /// Mangled name `nm` printed for this address.
    pub mangled: String,
    /// Demangled name (== mangled for C symbols).
    pub demangled: String,
}

/// A single live symbol with full attribution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FineGrainedSymbol {
    /// Mangled name as it appears in `nm` output (or, for map-derived
    /// rows, the mangled owner extracted from the input section name).
    pub mangled: String,
    /// Demangled name (== mangled for C symbols / when c++filt unavailable).
    pub demangled: String,
    /// Symbol load address (decimal).
    pub address: u64,
    /// Size in bytes. For `nm` rows this is the value from
    /// `--print-size`; for map-derived rows this is the size of the
    /// input section attributed to the owner.
    pub size: u64,
    /// nm type letter: T t W w R r D d B b ... For map-derived
    /// rodata rows this is set to `'r'` (read-only data, weak); for
    /// map-derived literal rows it's `'r'` as well; for `.text` and
    /// `.data` it follows the natural nm convention.
    pub sym_type: char,
    /// The size was inferred from the gap to the next address rather than
    /// read from the symbol table, because this symbol has none: assembly
    /// labels, vector tables and ISR stubs carry `st_size == 0`
    /// (FastLED/fbuild#2682).
    #[serde(default)]
    pub size_inferred: bool,
    /// Other names `nm` printed at this same address and size: one
    /// constructor under `C1`/`C2`, a newlib reentrant alias, a handler
    /// table entry many names point at (FastLED/fbuild#2683). The row
    /// itself is the canonical name; lookup searches the aliases too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<SymbolAlias>,
    /// The one region this row counts in for `total_flash` / `total_ram`,
    /// mostly from `sym_type`. Code that runs from RAM is `flash` and
    /// initialised data is `ram`; `in_image` and `in_ram` give both facts.
    pub region: MemoryRegion,
    /// The bytes are programmed into flash (FastLED/fbuild#2659).
    #[serde(default)]
    pub in_image: bool,
    /// The bytes take RAM while the program runs (FastLED/fbuild#2659).
    #[serde(default)]
    pub in_ram: bool,
    /// Source archive label (e.g. `"libFastLED.a"`) if attributable.
    pub archive: Option<String>,
    /// Object file member inside the archive (e.g.
    /// `"fl.channels+.cpp.o"`), or the bare object file when no
    /// archive is involved.
    pub object: Option<String>,
    /// For a merged string or constant pool, which has no `object`: what each
    /// object put in (FastLED/fbuild#2651). They add up to `size`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<MergedShare>,
    /// Output section the symbol lives in (e.g. `".flash.text"`).
    pub output_section: Option<String>,
    /// Provenance: `"nm"` for rows produced by parsing nm output,
    /// `"map-derived"` for rows synthesised from linker map input-
    /// section names that carry the owning symbol but aren't enumerated
    /// by nm (e.g. anonymous merged rodata string pools), and `"elf"` for
    /// a name that only the ELF symbol table (or a disassembly header)
    /// carries, e.g. a zero-size vector table or reset handler
    /// (FastLED/fbuild#2669). Default
    /// `"nm"` is used by `Deserialize` on JSON written by earlier
    /// versions of `fbuild symbols`.
    #[serde(default = "default_source_nm")]
    pub source: String,
    /// Translation units that *referenced* this symbol, as parsed from
    /// GNU ld's `Cross Reference Table` block in the map file.
    /// Excludes the defining TU (already on `archive` + `object`).
    /// Empty when the linker map lacks a cref block (older `ld`, or
    /// `-Wl,--no-cref`), or when nothing references the symbol — both
    /// cases are non-errors. Granularity is `(archive, object)`, not
    /// per-symbol; that's a property of `ld --cref` itself.
    #[serde(default)]
    pub referenced_by: Vec<SymbolReference>,
    /// Symbols that **this** symbol references — i.e. the callees of
    /// this function. Parsed from the textual disassembly emitted by
    /// `objdump -d` on the linked ELF; the strings here match the
    /// `mangled` name of another row in the same report. Empty when
    /// the analyzer didn't have an `objdump` to run, or when the
    /// symbol contains no recognised call instructions (data, weak
    /// references, indirect-only call sites, etc.). Per-symbol
    /// granularity, complementing `referenced_by` which is TU-level.
    /// See `fbuild_build::symbol_analyzer::reference_analysis`.
    #[serde(default)]
    pub references_to: Vec<String>,
    /// Symbols that **call into** this symbol — the per-symbol inverse
    /// of `references_to`. Populated by inverting the objdump-derived
    /// forward map with the same objdump pass that fills
    /// `references_to`, so one pass produces both directions. Strings match
    /// another row's `mangled`
    /// in the same report. Empty for the same reasons `references_to`
    /// would be empty (no objdump in the chain, indirect-only call
    /// sites, etc.). Complementary to `referenced_by`, which is
    /// TU-level — `called_by` answers "which specific *symbols* call
    /// me?" where `referenced_by` answers "which *TUs* reference me?".
    /// Per-symbol granularity is the AI-optimisation use-case (#478)
    /// that wants to distinguish `f()` calling `g()` from `f()`'s
    /// sibling-in-the-same-TU calling `g()`.
    #[serde(default)]
    pub called_by: Vec<String>,
}

fn default_source_nm() -> String {
    "nm".to_string()
}

/// Per `(archive, object, output_section)` byte roll-up taken straight
/// from the linker map. Captures bytes that **don't** appear as named
/// symbols in `nm`, in particular the merged `.flash.rodata` string
/// pool (anonymous `.rodata.<func>.str1.1` sub-sections that hold all
/// the `FL_WARN`/`FL_LOG`/format strings emitted by the TU). Without
/// this view the diff misses substantial rodata bloat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionBytes {
    pub archive: Option<String>,
    pub object: String,
    pub output_section: String,
    pub bytes: u64,
}

/// The complete per-symbol view of a single binary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FineGrainedSymbolMap {
    /// Versioned, address-qualified final-image reference evidence (#1661).
    #[serde(default)]
    pub reference_analysis: ReferenceAnalysis,
    /// Whether archive and object names come from a linker map that was
    /// checked against the ELF (FastLED/fbuild#2679).
    #[serde(default)]
    pub attribution: AnalysisPass,
    /// What made the readable names: the path of a `c++filt`, or `built-in`
    /// (FastLED/fbuild#2687).
    #[serde(default)]
    pub demangler: Option<String>,
    pub elf_path: String,
    pub map_path: Option<String>,
    pub total_flash: u64,
    pub total_ram: u64,
    /// Physical firmware-image bytes (FastLED/fbuild#1456): the sum of
    /// `sh_size` over ELF sections that are allocated (`SHF_ALLOC`) and
    /// carry file contents (not `SHT_NOBITS`), without AVR EEPROM, fuses and
    /// lock bits (FastLED/fbuild#2688), i.e. every byte that is
    /// programmed into flash, including initialised RAM data loaded from
    /// flash. Read from section headers, so it does not depend on `nm`,
    /// the map, or symbol attribution. Prefer it over `total_flash` for
    /// cross-machine size gates: `total_flash` is the number of flash
    /// addresses covered by at least one symbol row. It is a diagnostic
    /// breakdown, not the image size, and it is not the sum of the rows:
    /// aliases and nested symbols share bytes (FastLED/fbuild#2615).
    /// `None` when the ELF section headers could not be read.
    #[serde(default)]
    pub image_flash: Option<u64>,
    /// RAM taken by code and variables, from the ELF section headers, without
    /// heap and stack (FastLED/fbuild#2659). `total_ram` is only the part of
    /// it that rows with `region: ram` cover.
    #[serde(default)]
    pub static_ram: Option<u64>,
    /// Every allocated ELF section, with the bytes that rows explain and the
    /// bytes they do not (FastLED/fbuild#2666).
    #[serde(default)]
    pub output_sections: Vec<ImageSection>,
    /// Bytes per archive and per object; each list adds up to the union of the
    /// rows in `symbols` (FastLED/fbuild#2655).
    #[serde(default)]
    pub rollups: Rollups,
    /// What produced the symbol rows (FastLED/fbuild#2680): the `nm` path a
    /// caller parsed, or [`SYMBOL_SOURCE_ELF`] when they came from the ELF's
    /// own symbol table. The two paths do not give the same rows for the same
    /// image, so a report that names neither cannot say which toolchain
    /// measured it. `None` on a report built without saying, and omitted from
    /// JSON so an unnamed report serialises byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_source: Option<String>,
    /// Degradations that changed the numbers below (FastLED/fbuild#2680): a
    /// probe that failed and was worked around, or rows the report had to
    /// drop. `fbuild symbols`\/`bloat` print each on stderr and echo them in
    /// the text and markdown headers, because a report that silently lost
    /// attribution is worse than one that says it did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub symbols: Vec<FineGrainedSymbol>,
    /// Per-`(archive, object, output_section)` byte totals from the map.
    /// Empty when no map file was supplied. Complements `symbols` by
    /// covering bytes that don't have a named `nm` entry (e.g. merged
    /// rodata string pools).
    #[serde(default)]
    pub sections: Vec<SectionBytes>,
}

/// One contiguous loadable region of the final binary.
///
/// Conceptually this is one `PT_LOAD` program-header range (`addr`
/// inclusive, `end` exclusive). A symbol is considered to be "in the
/// binary" only when its `[address, address + size)` interval fits
/// entirely inside one of these regions. Boundary symbols emitted by
/// the linker script (`__StackTop`, `__flash_arduino_end`, ...) point
/// just past the end of their region or have nonsense sizes that nm
/// computes as the address gap to the next symbol — neither case
/// satisfies strict containment, so the filter drops them. See
/// `FineGrainedSymbolMap::retain_loaded_symbols`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LoadedRegion {
    /// First byte of the region (inclusive).
    pub start: u64,
    /// One past the last byte of the region (exclusive).
    pub end: u64,
}

impl LoadedRegion {
    /// True when `[addr, addr + size)` is fully contained in this region.
    ///
    /// The lower bound is *strict*: `addr` must be strictly less than
    /// `self.end`. This excludes the linker-script boundary-marker
    /// case (`__StackTop` at `end-of-RAM` with `size = 0`) — such a
    /// symbol points one past the last loaded byte and is metadata,
    /// not binary content.
    pub fn contains_range(&self, addr: u64, size: u64) -> bool {
        if addr < self.start || addr >= self.end {
            return false;
        }
        let end = match addr.checked_add(size) {
            Some(e) => e,
            None => return false,
        };
        end <= self.end
    }
}

/// `symbols[].source` for rows read from the ELF's own symbol table rather
/// than from `nm` output (FastLED/fbuild#2680).
pub const SYMBOL_SOURCE_ELF: &str = "elf";

impl FineGrainedSymbolMap {
    /// Name where the symbol rows came from, and relabel them to match
    /// (FastLED/fbuild#2680): `nm` is the path of an `nm` whose output was
    /// parsed, `None` means the rows were read from the ELF's own symbol
    /// table. The rows carry the same distinction in their `source` field,
    /// so a JSON reader does not have to infer a toolchain from the header.
    pub fn name_symbol_source(&mut self, nm: Option<&str>) {
        // The header names the tool (its path, or the ELF it was read from);
        // a row only says which of the two it is.
        let row_source = match nm {
            Some(_) => "nm",
            None => SYMBOL_SOURCE_ELF,
        };
        self.symbol_source = Some(nm.unwrap_or(SYMBOL_SOURCE_ELF).to_string());
        for symbol in &mut self.symbols {
            if symbol.source == "nm" || symbol.source == SYMBOL_SOURCE_ELF {
                symbol.source = row_source.to_string();
            }
        }
    }

    /// Drop symbols that did not land in any loaded region of the final
    /// binary, then recompute `total_flash` / `total_ram` from the
    /// surviving rows.
    ///
    /// Loaded regions are the `PT_LOAD` program-header ranges (caller
    /// extracts them from the ELF, since this crate intentionally has
    /// no ELF-parsing dep — see the module-level docs).
    ///
    /// This is the single point that turns "every sized symbol nm
    /// enumerates" (which includes linker-script boundary markers like
    /// `__StackTop` with multi-GB nonsense sizes) into "only symbols
    /// that actually consume bytes in the final binary."
    pub fn retain_loaded_symbols(&mut self, regions: &[LoadedRegion]) {
        if regions.is_empty() {
            return;
        }
        self.symbols
            .retain(|s| regions.iter().any(|r| r.contains_range(s.address, s.size)));
        self.recompute_totals();
    }
}

/// One address range placed by the linker into an output section.
#[derive(Debug, Clone)]
pub struct InputSectionRange {
    pub addr: u64,
    pub size: u64,
    pub output_section: String,
    /// e.g. `".flash.text"`. Inherited from the enclosing output section
    /// listing in the map file.
    pub input_section: String,
    /// e.g. `".text._ZN2fl7ChannelXXX"` — the per-symbol input section
    /// name. Used as a fallback when `nm`'s symbol address doesn't fall
    /// neatly inside any range (relaxed sections, weak collapses).
    pub archive: Option<String>,
    pub object: String,
    /// For a merged string or constant pool: what each object put in. Empty
    /// for any other range.
    pub merged: Vec<MergedShare>,
}

/// Parse one line of `nm --print-size --size-sort --reverse-sort -S` output.
///
/// Format: `<addr-hex> <size-hex> <type> <name>` where address and size
/// are hexadecimal (no `0x` prefix), type is a single letter, and name
/// may contain spaces for C++ templates. Returns `None` for lines that
/// don't carry a sized symbol (the `nm` "no size" output is filtered
/// out — those rows have only 3 whitespace fields).
pub fn parse_nm_line(line: &str) -> Option<(u64, u64, char, String)> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let addr = u64::from_str_radix(parts[0], 16).ok()?;
    let size = u64::from_str_radix(parts[1], 16).ok()?;
    let ch = parts[2].chars().next()?;
    let name = parts[3..].join(" ");
    Some((addr, size, ch, name))
}

/// Parse the body of `nm --print-size --size-sort --reverse-sort -S <elf>`.
pub fn parse_nm_output(output: &str) -> Vec<(u64, u64, char, String)> {
    output
        .lines()
        .filter_map(parse_nm_line)
        .filter(|(_, sz, _, _)| *sz > 0)
        .collect()
}

/// Extract `"libFastLED.a"` from a path like
/// `.pio/build/esp32s3/lib0d9/libFastLED.a(fl.channels+.cpp.o)`. Also
/// supports bare object files like `.pio/build/esp32s3/src/main.cpp.o`,
/// in which case the archive is `None` and the object is the basename. A
/// temporary file of an LTO link becomes `[LTO partition N]`.
pub fn extract_archive_and_object(src: &str) -> (Option<String>, String) {
    let trimmed = src.trim();
    // Form A: ".../<archive>.a(<object>)"
    if let Some(open) = trimmed.find(".a(") {
        let archive_end = open + 2; // include ".a"
        let archive_path = &trimmed[..archive_end];
        let archive = archive_path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(archive_path)
            .to_string();
        let object_start = open + 3;
        let object_end = trimmed[object_start..]
            .find(')')
            .map(|p| object_start + p)
            .unwrap_or(trimmed.len());
        let object = trimmed[object_start..object_end].to_string();
        return (Some(archive), object);
    }
    // Form B: ".../<file>.o" — no archive, just an object on disk.
    let basename = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let object = lto::partition_name(basename).unwrap_or_else(|| basename.to_string());
    (None, object)
}

/// Build an address-indexed lookup over input section ranges so we can
/// attribute every nm symbol to the range containing it in O(log n).
pub struct InputSectionIndex {
    /// Sorted-by-address map: start_addr → range index.
    by_start: BTreeMap<u64, usize>,
    ranges: Vec<InputSectionRange>,
}

impl InputSectionIndex {
    pub fn build(mut ranges: Vec<InputSectionRange>) -> Self {
        ranges.sort_by_key(|r| r.addr);
        let mut by_start = BTreeMap::new();
        for (idx, r) in ranges.iter().enumerate() {
            by_start.insert(r.addr, idx);
        }
        Self { by_start, ranges }
    }

    /// Find the range whose [addr, addr+size) contains the given address.
    /// Picks the largest start_addr ≤ addr, then verifies containment.
    pub fn lookup(&self, addr: u64) -> Option<&InputSectionRange> {
        let (_, &idx) = self.by_start.range(..=addr).next_back()?;
        let r = &self.ranges[idx];
        if addr < r.addr.saturating_add(r.size) {
            Some(r)
        } else {
            None
        }
    }
}

/// Stitch nm output + map file ranges + demangled-names into a final
/// per-symbol view. Takes already-demangled names so this function stays
/// free of subprocess invocations (and easily unit-testable).
/// Aggregate raw map ranges into `(archive, object, output_section)`
/// byte buckets. Filters out ELF-metadata sections (`.debug_*`, `.xt.*`,
/// `.comment`, `.note*`) that live in the ELF but never make it into
/// the firmware image — counting them would dwarf the real bytes and
/// mislead diffs. Stable sort by bytes-descending so consumers can
/// stream the top contributors without re-sorting.
pub fn rollup_sections(ranges: &[InputSectionRange], table: &SectionTable) -> Vec<SectionBytes> {
    let mut acc: BTreeMap<(Option<String>, String, String), u64> = BTreeMap::new();
    for r in ranges {
        if !table.contains_range(r) {
            continue;
        }
        let mut add = |archive: &Option<String>, object: &str, bytes: u64| {
            let key = (
                archive.clone(),
                object.to_string(),
                r.output_section.clone(),
            );
            *acc.entry(key).or_insert(0) += bytes;
        };
        if r.merged.is_empty() {
            add(&r.archive, &r.object, r.size);
        }
        for share in &r.merged {
            add(&share.archive, &share.object, share.bytes);
        }
    }
    let mut out: Vec<SectionBytes> = acc
        .into_iter()
        .map(|((archive, object, output_section), bytes)| SectionBytes {
            archive,
            object,
            output_section,
            bytes,
        })
        .collect();
    // Stable: equal sizes keep the map's key order (FastLED/fbuild#2674).
    out.sort_by_key(|symbol| std::cmp::Reverse(symbol.bytes));
    out
}

/// [`build_fine_grained_map_with_synth`] without the ELF: sections are placed
/// by the names in the map.
pub fn build_fine_grained_map(
    elf_path: String,
    map_path: Option<String>,
    nm_rows: Vec<(u64, u64, char, String)>,
    demangled: Vec<String>,
    ranges: Vec<InputSectionRange>,
) -> FineGrainedSymbolMap {
    let table = SectionTable::from_names(&ranges);
    let mut report = build_fine_grained_map_with_synth(
        elf_path,
        map_path,
        nm_rows,
        demangled,
        PlacementInput {
            ranges,
            table: &table,
            synth_demangled: &[],
            cref: &BTreeMap::new(),
            fills: Vec::new(),
        },
    );
    // Linker-map ranges support attribution, not physical ELF measurements.
    report.image_flash = None;
    report.static_ram = None;
    report
}

fn index_ranges_by_section<'a>(
    ranges: &'a [InputSectionRange],
    table: &SectionTable,
) -> BTreeMap<&'a str, BTreeMap<u64, &'a InputSectionRange>> {
    let mut index: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for range in ranges.iter().filter(|r| table.contains_range(r)) {
        index
            .entry(range.output_section.as_str())
            .or_default()
            .insert(range.addr, range);
    }
    index
}

/// What [`build_fine_grained_map_with_synth`] knows about the link.
pub struct PlacementInput<'a> {
    /// Input sections from the linker map; empty without a map.
    pub ranges: Vec<InputSectionRange>,
    /// The ELF's allocated sections.
    pub table: &'a SectionTable,
    pub synth_demangled: &'a [String],
    pub cref: &'a BTreeMap<String, Vec<SymbolReference>>,
    /// The map's `*fill*` padding, recorded on the sections it sits in
    /// (FastLED/fbuild#2666); empty without a map.
    pub fills: Vec<FillSpan>,
}

/// Build a per-symbol view, optionally consuming pre-demangled names
/// for map-derived synthetic symbols.
///
/// `synth_demangled` is a parallel slice to `synth_owners()` (the
/// caller-collected owners, in iteration order matching what
/// [`collect_map_derived_owners`] returns). When empty, synthetic
/// rows carry their mangled name in the `demangled` field; callers
/// who want demangled C++ names should pass the c++filt output.
///
/// `cref` maps mangled-symbol-name → referencer list (see
/// [`parse_cref_table`]). Empty when the map file has no cref block;
/// in that case every row's `referenced_by` field is `[]`.
#[expect(
    clippy::too_many_lines,
    reason = "one row literal per source; the field list is the struct (FastLED/fbuild#2682)"
)]
pub fn build_fine_grained_map_with_synth(
    elf_path: String,
    map_path: Option<String>,
    nm_rows: Vec<(u64, u64, char, String)>,
    demangled: Vec<String>,
    placement: PlacementInput<'_>,
) -> FineGrainedSymbolMap {
    let PlacementInput {
        ranges,
        table,
        synth_demangled,
        cref,
        fills,
    } = placement;
    assert_eq!(
        nm_rows.len(),
        demangled.len(),
        "nm_rows and demangled must be parallel"
    );
    let sections = rollup_sections(&ranges, table);

    // TLS and ordinary storage can share the same address. Use the same
    // placement for both map suppression and object attribution.
    let placements = table.place_rows(&nm_rows);
    let nm_covered = placed_coverage(&nm_rows, &placements);
    let total_rows = nm_rows.len();
    let mut dropped_rows = 0usize;
    let index = index_ranges_by_section(&ranges, table);
    let mut symbols = Vec::with_capacity(nm_rows.len());
    for (((addr, size, sym_type, mangled), demangled), place) in
        nm_rows.into_iter().zip(demangled).zip(placements)
    {
        let Some(place) = place else {
            dropped_rows += 1;
            continue;
        };
        let referenced_by = cross_referencing_tu(cref, &mangled, sym_type);
        let attribution = attributed_range(&index, &place, addr);
        symbols.push(FineGrainedSymbol {
            aliases: Vec::new(),
            mangled,
            demangled,
            address: addr,
            size,
            size_inferred: false,
            sym_type,
            region: place.region,
            in_image: place.in_image,
            in_ram: place.in_ram,
            archive: attribution.and_then(|r| r.archive.clone()),
            object: attribution.map(|r| r.object.clone()),
            shares: Vec::new(),
            output_section: place.section,
            source: "nm".to_string(),
            referenced_by,
            references_to: Vec::new(),
            called_by: Vec::new(),
        });
    }

    // Synthesise rows from map ranges whose input-section name carries
    // an extractable owner but where nm produced no symbol covering
    // those bytes (the merged rodata string pool case).
    let owners = collect_map_derived_owners(&ranges, &nm_covered, table);
    let names = (synth_demangled.len() == owners.len()).then_some(synth_demangled);
    for (i, (range_idx, mangled, owner_size)) in owners.iter().enumerate() {
        let demangled = names.map_or(mangled, |names| &names[i]);
        let r = &ranges[*range_idx];
        let Some(place) = table.place_pool_at(&r.output_section, r.addr) else {
            continue;
        };
        let referenced_by = cref.get(mangled).cloned().unwrap_or_default();
        symbols.push(FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: mangled.clone(),
            demangled: demangled.clone(),
            address: r.addr,
            size: *owner_size,
            size_inferred: false,
            sym_type: place.sym_type,
            region: place.region,
            in_image: place.in_image,
            in_ram: place.in_ram,
            // A merged pool belongs to many objects.
            archive: r.archive.clone().filter(|_| r.merged.is_empty()),
            object: r.merged.is_empty().then(|| r.object.clone()),
            shares: r.merged.clone(),
            output_section: Some(r.output_section.clone()),
            source: "map-derived".to_string(),
            referenced_by,
            references_to: Vec::new(),
            called_by: Vec::new(),
        });
    }
    aliases::merge_alias_rows(&mut symbols);
    symbols.sort_by(report_order);
    let mut map = FineGrainedSymbolMap {
        reference_analysis: ReferenceAnalysis::default(),
        attribution: AnalysisPass::default(),
        demangler: None,
        elf_path,
        map_path,
        total_flash: 0,
        total_ram: 0,
        image_flash: Some(table.image_bytes()),
        static_ram: Some(table.ram_bytes()),
        output_sections: check::section_evidence(table.to_report(), &ranges, &fills),
        rollups: Rollups::default(),
        warnings: Vec::new(),
        symbol_source: None,
        symbols,
        sections,
    };
    map.recompute_totals();
    map.warnings = dropped_rows_warning(dropped_rows, total_rows);
    if map.symbols.is_empty() {
        map.warnings
            .push("the report has no symbol rows at all".to_string());
    }
    map
}

/// Rows that took no bytes in the image are not in the report, and a report
/// that does not say so reads as a complete one (FastLED/fbuild#2680): the
/// `nm` letter or the section they sat in is outside what the region table
/// knows, e.g. a debug symbol, or a RISC-V small-data letter.
fn dropped_rows_warning(dropped: usize, total: usize) -> Vec<String> {
    if dropped == 0 {
        return Vec::new();
    }
    vec![format!(
        "{dropped} of {total} symbol rows take no bytes in the image and are not in the report"
    )]
}

/// The map's cross-reference entries for `mangled`; the table lists global
/// symbols only, so a local symbol of the same name gets none
/// (FastLED/fbuild#2681).
fn cross_referencing_tu(
    cref: &BTreeMap<String, Vec<SymbolReference>>,
    mangled: &str,
    sym_type: char,
) -> Vec<SymbolReference> {
    match cref.get(mangled) {
        // GNU nm also uses lowercase for unique globals and indirect functions.
        Some(references) if !sym_type.is_ascii_lowercase() || matches!(sym_type, 'u' | 'i') => {
            references.clone()
        }
        _ => Vec::new(),
    }
}

/// The map's input section holding `addr`, when it belongs to one object.
fn attributed_range<'a>(
    index: &BTreeMap<&'a str, BTreeMap<u64, &'a InputSectionRange>>,
    place: &Placement,
    addr: u64,
) -> Option<&'a InputSectionRange> {
    place
        .section
        .as_deref()
        .and_then(|name| index.get(name))
        .and_then(|ranges| ranges.range(..=addr).next_back())
        .map(|(_, &range)| range)
        .filter(|range| addr - range.addr < range.size && range.merged.is_empty())
}

/// Largest first, with deterministic tie breakers for repeated reports.
fn report_order(a: &FineGrainedSymbol, b: &FineGrainedSymbol) -> std::cmp::Ordering {
    b.size
        .cmp(&a.size)
        .then_with(|| a.address.cmp(&b.address))
        .then_with(|| a.mangled.cmp(&b.mangled))
        .then_with(|| a.source.cmp(&b.source))
}

/// Walk map ranges and return `(range_index, mangled_owner, size)` for
/// every range that:
/// 1. lives in a firmware-image section,
/// 2. has an extractable owner from its input section name, or is a string or
///    constant pool of its object, and
/// 3. is a merged pool or does not overlap any nm-listed symbol.
///
/// Sizes are accumulated per `(range_idx, owner)` — when several
/// input sections share an owner (e.g. `.rodata.foo` and
/// `.rodata.foo.str1.1`) the caller sees them as separate rows; this
/// is the right granularity because each landed at its own address.
pub fn collect_map_derived_owners(
    ranges: &[InputSectionRange],
    nm_covered: &NmCoverage,
    table: &SectionTable,
) -> Vec<(usize, String, u64)> {
    let mut out = Vec::new();
    for (idx, r) in ranges.iter().enumerate() {
        if !table.contains_range(r) {
            continue;
        }
        // A nested nm label names bytes but cannot identify their contributors.
        // Keep the merged extent as the canonical row; totals union aliases.
        if r.merged.is_empty()
            && nm_covered
                .get(&r.output_section)
                .is_some_and(|covered| nm_range_covers(covered, r.addr, r.size))
        {
            continue;
        }
        let Some(owner) = r
            .merged_pool_name()
            .or_else(|| extract_owner_from_section(&r.input_section))
            .or_else(|| pool_name(&r.input_section, &r.object))
        else {
            continue;
        };
        out.push((idx, owner, r.size));
    }
    out
}
#[cfg(test)]
mod merged_pool_tests;
#[cfg(test)]
mod retained_tests;
#[cfg(test)]
mod symbol_source_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod warnings_tests;
#[cfg(test)]
mod zero_base_tests;
