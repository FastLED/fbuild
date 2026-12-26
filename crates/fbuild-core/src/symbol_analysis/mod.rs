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

mod allocated;
pub mod callgraph;
pub mod cref;
pub mod graph;
mod map_check;
mod map_rows;
pub mod markers;
pub mod references;
mod totals;
pub use references::*;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use map_rows::{OutputSection, PendingRow, parse_addr_size, push_range, push_row};

pub use allocated::retain_allocated_ranges;
pub use cref::{SymbolReference, parse_cref_table};
pub use graph::{
    BackrefGraph, GraphConfig, GraphDepth, GraphEdge, GraphNode, NodeKind, TuIndex,
    sanitize_filename, sanitize_id,
};
pub use map_check::{
    MapFormatError, MapMismatch, SectionExtent, find_map_mismatch, parse_output_sections,
};
pub use markers::{parse_linker_script_symbols, strip_linker_markers, strip_unsized_symbols};

use crate::MemoryRegion;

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
    /// Flash vs Ram, derived from sym_type or the output section.
    pub region: MemoryRegion,
    /// Source archive label (e.g. `"libFastLED.a"`) if attributable.
    pub archive: Option<String>,
    /// Object file member inside the archive (e.g.
    /// `"fl.channels+.cpp.o"`), or the bare object file when no
    /// archive is involved.
    pub object: Option<String>,
    /// Output section the symbol lives in (e.g. `".flash.text"`).
    pub output_section: Option<String>,
    /// Provenance: `"nm"` for rows produced by parsing nm output,
    /// `"map-derived"` for rows synthesised from linker map input-
    /// section names that carry the owning symbol but aren't enumerated
    /// by nm (e.g. anonymous merged rodata string pools). Default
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
    /// See `symbol_analysis::callgraph`.
    #[serde(default)]
    pub references_to: Vec<String>,
    /// Symbols that **call into** this symbol — the per-symbol inverse
    /// of `references_to`. Populated by inverting the objdump-derived
    /// forward map (`callgraph::invert`) so a single objdump pass
    /// produces both directions. Strings match another row's `mangled`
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
    pub elf_path: String,
    pub map_path: Option<String>,
    pub total_flash: u64,
    pub total_ram: u64,
    /// Physical firmware-image bytes (FastLED/fbuild#1456): the sum of
    /// `sh_size` over ELF sections that are allocated (`SHF_ALLOC`) and
    /// carry file contents (not `SHT_NOBITS`), i.e. every byte that is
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

/// A symbol-lookup query passed to [`FineGrainedSymbolMap::find_symbol`].
///
/// Three dispatch modes; the variant carries the precedence rules the
/// `fbuild bloat lookup --symbol` CLI surface relies on:
///
/// - `ExactDemangled` — case-sensitive full-string match on `demangled`.
///   Wins over substring matching because operator-overloads and templated
///   functions are uniquely identified by their full demangled form.
/// - `SubstringDemangled` — case-sensitive `contains()` match. Useful for
///   one-shot queries from a human ("just give me the `ClocklessIdf5`
///   row"); ambiguous matches return all hits so the caller can refine.
/// - `ExactMangled` — case-sensitive full-string match on `mangled`.
///   Never falls back to substring matching: mangled names are
///   unambiguous by construction, so a substring match would just
///   surface noise.
#[derive(Debug, Clone)]
pub enum SymbolQuery<'a> {
    ExactDemangled(&'a str),
    SubstringDemangled(&'a str),
    ExactMangled(&'a str),
}

/// Outcome of a single-symbol lookup against [`FineGrainedSymbolMap`].
///
/// Distinguishes the three outcomes the AI / human caller actually
/// wants to fork on:
///   - `Hit` — exactly one symbol matched; render the focused per-symbol
///     block straight from the contained row.
///   - `Ambiguous` — multiple symbols matched (only possible from
///     `SubstringDemangled`); the caller surfaces the candidates so
///     the user can re-query with a more specific name.
///   - `Miss` — no rows matched; the caller emits a "not found" message
///     and suggests trying a substring search.
#[derive(Debug)]
pub enum SymbolLookup<'a> {
    Hit(&'a FineGrainedSymbol),
    Ambiguous(Vec<&'a FineGrainedSymbol>),
    Miss,
}

impl FineGrainedSymbolMap {
    /// Resolve a single-symbol query against this map.
    ///
    /// Lookup order for `SubstringDemangled` is: exact-demangled match
    /// first (so `--symbol 'fl::ChannelXYZ::show()'` always picks the
    /// exact row even if a longer demangled name also contains it as
    /// a substring); if no exact hit, fall back to all rows whose
    /// `demangled` contains the query as a substring. Multi-hit
    /// substring matches return [`SymbolLookup::Ambiguous`] so the
    /// caller can list candidates rather than guessing.
    ///
    /// `ExactDemangled` and `ExactMangled` skip the substring fallback
    /// — for those modes a miss is a miss.
    #[must_use]
    pub fn find_symbol(&self, query: &SymbolQuery<'_>) -> SymbolLookup<'_> {
        match query {
            SymbolQuery::ExactDemangled(name) => self
                .symbols
                .iter()
                .find(|s| s.demangled == *name)
                .map(SymbolLookup::Hit)
                .unwrap_or(SymbolLookup::Miss),
            SymbolQuery::ExactMangled(name) => self
                .symbols
                .iter()
                .find(|s| s.mangled == *name)
                .map(SymbolLookup::Hit)
                .unwrap_or(SymbolLookup::Miss),
            SymbolQuery::SubstringDemangled(needle) => {
                if let Some(exact) = self.symbols.iter().find(|s| s.demangled == *needle) {
                    return SymbolLookup::Hit(exact);
                }
                let mut hits: Vec<&FineGrainedSymbol> = self
                    .symbols
                    .iter()
                    .filter(|s| s.demangled.contains(needle))
                    .collect();
                match hits.len() {
                    0 => SymbolLookup::Miss,
                    1 => SymbolLookup::Hit(hits.remove(0)),
                    _ => SymbolLookup::Ambiguous(hits),
                }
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
    /// Set when `ld` relaxed this row into a `SHF_MERGE` pool that absorbed
    /// sibling input sections (FastLED/fbuild#2651). `None` otherwise.
    pub merged: Option<MergedPool>,
}

impl InputSectionRange {
    /// Add one absorbed contributor to this row's merge pool. `ld` always
    /// prints the row's own `(size before relaxing)` for a relaxed section;
    /// the synthesised first contribution is only a defensive fallback for
    /// a map that omitted it.
    fn absorb(&mut self, contribution: MergedContribution) {
        match &mut self.merged {
            Some(pool) => pool.contributions.push(contribution),
            None => {
                self.merged = Some(MergedPool {
                    contributions: vec![
                        MergedContribution {
                            addr: self.addr,
                            size: self.size.saturating_sub(contribution.size),
                            archive: self.archive.clone(),
                            object: self.object.clone(),
                        },
                        contribution,
                    ],
                });
            }
        }
    }
}

/// One contributor of a linker-merged string/constant pool.
#[derive(Debug, Clone)]
pub struct MergedContribution {
    /// Where the contributor's bytes start: the pool row's own address for
    /// the first contributor, else the frontier `ld` folded it in at.
    pub addr: u64,
    /// The contributor's real size, from `(size before relaxing)`.
    pub size: u64,
    pub archive: Option<String>,
    pub object: String,
}

/// A `SHF_MERGE` pool: one map row carries every contributor's bytes.
/// `ld` prints the folded rows at size 0 with their real size on a
/// `(size before relaxing)` line, so the row's size is the size of the
/// whole pool, not the bytes of the function named in its section name.
#[derive(Debug, Clone)]
pub struct MergedPool {
    /// Contributors in map order; the first entry is the row itself.
    pub contributions: Vec<MergedContribution>,
}

impl MergedPool {
    /// Split `total` bytes across the contributors in proportion to their
    /// real sizes, largest remainder first, so the shares sum to `total`
    /// exactly. The remainder (linker alignment padding) never inflates a
    /// contributor by more than one byte.
    pub fn apportion(&self, total: u64) -> Vec<u64> {
        let weights: Vec<u64> = self.contributions.iter().map(|c| c.size).collect();
        let sum: u64 = weights.iter().sum();
        if weights.is_empty() {
            return Vec::new();
        }
        if sum == 0 {
            let mut shares = vec![0u64; weights.len()];
            shares[0] = total;
            return shares;
        }
        let mut shares = Vec::with_capacity(weights.len());
        let mut remainders = Vec::with_capacity(weights.len());
        let mut assigned = 0u64;
        for (idx, weight) in weights.iter().enumerate() {
            let scaled = u128::from(total) * u128::from(*weight);
            let share = (scaled / u128::from(sum)) as u64;
            assigned += share;
            shares.push(share);
            remainders.push((scaled % u128::from(sum), idx));
        }
        let mut leftover = total.saturating_sub(assigned);
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, idx) in remainders {
            if leftover == 0 {
                break;
            }
            shares[idx] += 1;
            leftover -= 1;
        }
        shares
    }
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
/// in which case the archive is `None` and the object is the basename.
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
    let basename = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string();
    (None, basename)
}

/// Parse a PIO-style GNU `ld --print-map` output and return the per-input-section
/// ranges that contain live bytes (size > 0 AND address != 0).
///
/// The map file has two large views: the per-archive *input* view (mostly
/// tombstones at address 0x00000000 after `--gc-sections` strips dead
/// sections) and the per-output-section *layout* view, which is what we
/// care about. Output sections look like:
///
/// ```text
/// .flash.text     0x42000020    0x4026c
///  .literal._ZN...
///                 0x42000020       0x10 .pio/build/esp32s3/lib0d9/libFastLED.a(fl.foo+.cpp.o)
///  .text.startup.main
///                 0x42000030       0x40 .pio/build/esp32s3/src/main.cpp.o
/// ```
///
/// This parser walks every output section whose header looks like
/// `.<name>  0x<addr>  0x<size>` at column 0 and harvests the input section
/// rows nested under it. A long name has its address on the next line.
///
/// Sections that never load (`.debug_*`, `.comment`) are included; see
/// [`retain_allocated_ranges`].
pub fn parse_linker_map(map_text: &str) -> Vec<InputSectionRange> {
    // First pass: every row the map printed, in order, with the
    // `(size before relaxing)` line `ld` prints under a mergeable row
    // attached to it. The second pass drops tombstones and folds the
    // absorbed merge-pool rows into the pool row above them
    // (FastLED/fbuild#2651).
    let mut rows: Vec<PendingRow> = Vec::new();
    let mut in_link_view = false;
    let mut current_output: Option<OutputSection> = None;
    let mut pending_output: Option<String> = None;
    let mut pending_input_section: Option<String> = None;
    let mut last_row: Option<usize> = None;

    for raw in map_text.lines() {
        if !in_link_view {
            if raw.starts_with("Linker script and memory map") {
                in_link_view = true;
            }
            continue;
        }

        let wrapped_output = pending_output.take();

        // Output section header: starts at column 0 with a dot, has addr+size.
        if raw.starts_with('.') {
            // Parse "<sect> 0x<addr> 0x<size>" (anything after is ignored).
            let mut it = raw.split_whitespace();
            let sect = it.next().unwrap_or("");
            if let (Some(addr_s), Some(size_s)) = (it.next(), it.next()) {
                if addr_s.starts_with("0x") {
                    current_output = Some(OutputSection::new(sect, addr_s, size_s));
                    pending_input_section = None;
                    last_row = None;
                    continue;
                }
            } else if sect.len() > 1 {
                pending_output = Some(sect.to_string());
            }
            // Some lines starting with '.' are linker keywords ('.' at col 0
            // with no addr+size). Ignore.
            continue;
        }

        // Lines inside an output section. Two sub-formats:
        //   A:  " .input.section 0x<addr> 0x<size> <source>"
        //   B:  " .input.section"  (name on its own line)
        //       "                0x<addr> 0x<size> <source>"
        let stripped = raw.trim_start();
        if let (Some(sect), true) = (&wrapped_output, stripped.starts_with("0x")) {
            let mut it = stripped.split_whitespace();
            let (addr_s, size_s) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            current_output = Some(OutputSection::new(sect, addr_s, size_s));
            pending_input_section = None;
            last_row = None;
            continue;
        }

        // `0x<size> (size before relaxing)`: the real size of the row
        // above it. `ld` prints one for every `SHF_MERGE` string/constant
        // contributor, the absorbed ones at size 0x0.
        if stripped.starts_with("0x") {
            let mut it = stripped.split_whitespace();
            let size_s = it.next().unwrap_or("");
            if it.next() == Some("(size") && it.next() == Some("before") {
                if let Some(idx) = last_row {
                    rows[idx].before_relaxing =
                        u64::from_str_radix(size_s.trim_start_matches("0x"), 16).ok();
                }
                pending_input_section = None;
                continue;
            }
        }
        if !stripped.starts_with('.') && !stripped.starts_with("0x") {
            // Filler — symbol pinning, fill bytes, etc. Skip.
            pending_input_section = None;
            continue;
        }

        // Try form A: section + addr + size + source.
        if stripped.starts_with('.') {
            let mut it = stripped.split_whitespace();
            let sect = it.next().unwrap_or("").to_string();
            if let Some((addr, size)) = parse_addr_size(&mut it) {
                pending_input_section = None;
                last_row = push_row(&mut rows, current_output.as_ref(), sect, addr, size, it);
                continue;
            }
            // It's just the input section name; stash for the next line.
            pending_input_section = Some(sect);
            continue;
        }

        // Form B continuation: addr + size + source.
        if let Some(name) = pending_input_section.take() {
            let mut it = stripped.split_whitespace();
            if let Some((addr, size)) = parse_addr_size(&mut it) {
                last_row = push_row(&mut rows, current_output.as_ref(), name, addr, size, it);
            }
        }
    }

    let mut out = Vec::new();
    for row in rows {
        push_range(&mut out, row);
    }
    out
}

/// Extract the mangled owner symbol from a per-symbol input-section
/// name. Returns `None` when the section doesn't carry an owner
/// (typically: catch-all `.rodata` blocks, compiler-generated runtime
/// helper sections without `-fdata-sections` granularity).
///
/// Recognised forms:
/// - `.text.<owner>` / `.literal.<owner>` — code + Xtensa literal pool
/// - `.rodata.<owner>` / `.rodata.<owner>.str1.<N>` / `.rodata.<owner>.cst<N>`
/// - `.data.<owner>` / `.bss.<owner>` / `.data.rel.ro.<owner>`
/// - `.gnu.linkonce.t.<owner>` / `.gnu.linkonce.r.<owner>` /
///   `.gnu.linkonce.d.<owner>` (COMDAT)
///
/// `<owner>` is whatever non-empty token follows the recognised
/// prefix once any sub-section suffix (`.str1.<N>`, `.cst<N>`) is
/// trimmed. Compiler-emitted owners virtually always begin with `_Z`
/// (C++ mangled) or are plain C identifiers — both are returned
/// verbatim so the caller can demangle.
pub fn extract_owner_from_section(input_section: &str) -> Option<String> {
    // Try each prefix in turn; the first match wins. `.data.rel.ro.`
    // and `.gnu.linkonce.*.` must come before their shorter prefixes
    // so the longer match takes precedence.
    const PREFIXES: &[&str] = &[
        ".data.rel.ro.",
        ".gnu.linkonce.t.",
        ".gnu.linkonce.r.",
        ".gnu.linkonce.d.",
        ".gnu.linkonce.b.",
        ".text.",
        ".literal.",
        ".rodata.",
        ".data.",
        ".bss.",
    ];

    let mut owner: Option<&str> = None;
    for prefix in PREFIXES {
        if let Some(rest) = input_section.strip_prefix(prefix) {
            owner = Some(rest);
            break;
        }
    }
    let owner = owner?;
    if owner.is_empty() {
        return None;
    }

    // Strip trailing sub-section suffixes that appear on string and
    // constant pools attached to the owner. Examples:
    //   _ZN...getNameEv.str1.1   -> _ZN...getNameEv
    //   foo.cst4                  -> foo
    //   foo.cst16                 -> foo
    // We strip only the *last* suffix we recognise; the owner itself
    // may contain dots (rare but legal in templated names emitted by
    // some toolchains), and over-stripping would corrupt it.
    let trimmed = trim_pool_suffix(owner);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Trim a single `.str1.<N>` or `.cst<N>` suffix if present.
fn trim_pool_suffix(s: &str) -> &str {
    // .str1.<digits> at the end
    if let Some(idx) = s.rfind(".str1.") {
        let tail = &s[idx + ".str1.".len()..];
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            return &s[..idx];
        }
    }
    // .cst<digits> at the end
    if let Some(idx) = s.rfind(".cst") {
        let tail = &s[idx + ".cst".len()..];
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            return &s[..idx];
        }
    }
    s
}

/// Classify the firmware region (Flash vs Ram) from an output section
/// name. Used for map-derived symbols where `nm` type letters aren't
/// available.
pub fn region_from_output_section(name: &str) -> Option<MemoryRegion> {
    if name.starts_with(".flash") || name.starts_with(".rodata") || name.starts_with(".text") {
        Some(MemoryRegion::Flash)
    } else if name.starts_with(".iram") {
        // IRAM is internal SRAM that the firmware image populates at
        // boot — counts as Flash from a "in the binary image" POV.
        Some(MemoryRegion::Flash)
    } else if name.starts_with(".dram") || name.starts_with(".data") || name.starts_with(".bss") {
        Some(MemoryRegion::Ram)
    } else {
        None
    }
}

/// True when an output section lives in the flash-mapped image region
/// (`.flash.text`, `.flash.rodata`, `.flash.appdesc`, `.flash.data`).
/// Placement there is physical: the linker folded those input bytes
/// into the image, so nm's `d`/`b` letter is misleading — ESP-IDF
/// `__func__` string literals are `d` but land in `.flash.rodata`
/// (FastLED/fbuild#1832).
pub fn is_flash_mapped_output_section(name: &str) -> bool {
    name.starts_with(".flash")
}

/// Classify an nm type letter into Flash vs Ram. Matches the existing
/// `SymbolMap::classify` logic so reports compare apples-to-apples.
pub fn classify_region(sym_type: char) -> Option<MemoryRegion> {
    match sym_type {
        'T' | 't' | 'R' | 'r' | 'W' | 'w' => Some(MemoryRegion::Flash),
        'V' | 'v' => Some(MemoryRegion::Flash),
        'D' | 'd' | 'B' | 'b' => Some(MemoryRegion::Ram),
        _ => None,
    }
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
pub fn rollup_sections(ranges: &[InputSectionRange]) -> Vec<SectionBytes> {
    let mut acc: std::collections::HashMap<(Option<String>, String, String), u64> =
        std::collections::HashMap::new();
    for r in ranges {
        if !is_firmware_section(&r.output_section) {
            continue;
        }
        let key = (
            r.archive.clone(),
            r.object.clone(),
            r.output_section.clone(),
        );
        *acc.entry(key).or_insert(0) += r.size;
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
    out.sort_by_key(|symbol| std::cmp::Reverse(symbol.bytes));
    out
}

/// True for output sections whose bytes end up in the firmware image
/// (text, rodata, IRAM, DRAM, RTC). Excludes ELF metadata that lives
/// in the file but is stripped at flash time (debug info, Xtensa
/// scratch sections, `.comment`, etc.).
pub fn is_firmware_section(name: &str) -> bool {
    let n = name;
    if n.starts_with(".debug")
        || n.starts_with(".xt.")
        || n.starts_with(".xtensa")
        || n.starts_with(".comment")
        || n.starts_with(".note")
        || n.starts_with(".group")
        || n.starts_with(".dynsym")
        || n.starts_with(".strtab")
        || n.starts_with(".symtab")
    {
        return false;
    }
    n.starts_with(".flash")
        || n.starts_with(".iram")
        || n.starts_with(".dram")
        || n.starts_with(".rtc")
        || n.starts_with(".rodata")
        || n.starts_with(".text")
        || n.starts_with(".data")
        || n.starts_with(".bss")
}

pub fn build_fine_grained_map(
    elf_path: String,
    map_path: Option<String>,
    nm_rows: Vec<(u64, u64, char, String)>,
    demangled: Vec<String>,
    ranges: Vec<InputSectionRange>,
) -> FineGrainedSymbolMap {
    build_fine_grained_map_with_synth(
        elf_path,
        map_path,
        nm_rows,
        demangled,
        ranges,
        &[],
        &BTreeMap::new(),
    )
}

/// Build a per-symbol view, optionally consuming pre-demangled names
/// for map-derived synthetic symbols.
///
/// `synth_demangled` is a parallel slice to the rows
/// [`collect_map_derived_owners`] returns, in the same iteration order. When empty, synthetic
/// rows carry their mangled name in the `demangled` field; callers
/// who want demangled C++ names should pass the c++filt output.
///
/// `cref` maps mangled-symbol-name → referencer list (see
/// [`parse_cref_table`]). Empty when the map file has no cref block;
/// in that case every row's `referenced_by` field is `[]`.
pub fn build_fine_grained_map_with_synth(
    elf_path: String,
    map_path: Option<String>,
    nm_rows: Vec<(u64, u64, char, String)>,
    demangled: Vec<String>,
    ranges: Vec<InputSectionRange>,
    synth_demangled: &[String],
    cref: &BTreeMap<String, Vec<SymbolReference>>,
) -> FineGrainedSymbolMap {
    assert_eq!(
        nm_rows.len(),
        demangled.len(),
        "nm_rows and demangled must be parallel"
    );
    let sections = rollup_sections(&ranges);

    // Track addresses that nm covers so map-derived rows don't double-
    // count text bytes that nm already enumerated. Map ranges that
    // overlap an nm-covered range are skipped from synthesis.
    let mut nm_covered: BTreeMap<u64, u64> = BTreeMap::new(); // addr -> size
    for (addr, size, _, _) in nm_rows.iter() {
        nm_covered.insert(*addr, *size);
    }

    let index = InputSectionIndex::build(ranges.clone());
    let mut symbols = Vec::with_capacity(nm_rows.len());
    for ((addr, size, sym_type, mangled), demangled) in nm_rows.into_iter().zip(demangled) {
        let attribution = index.lookup(addr);
        // A `.flash*` output section is physical ground truth: those bytes
        // are in the image, so a `d`/`b` type letter must not be counted as
        // DRAM (#1832). Everything else stays type-letter driven — `.iram*`
        // storage is loaded from flash yet still consumes RAM, so the letter
        // must keep winning there.
        let region =
            if attribution.is_some_and(|r| is_flash_mapped_output_section(&r.output_section)) {
                Some(MemoryRegion::Flash)
            } else if matches!(sym_type, 'V' | 'v') {
                attribution
                    .and_then(|r| region_from_output_section(&r.output_section))
                    .or_else(|| classify_region(sym_type))
            } else {
                classify_region(sym_type)
            };
        let Some(region) = region else {
            continue;
        };
        let referenced_by = cref.get(&mangled).cloned().unwrap_or_default();
        symbols.push(FineGrainedSymbol {
            mangled,
            demangled,
            address: addr,
            size,
            sym_type,
            region,
            archive: attribution.and_then(|r| r.archive.clone()),
            object: attribution.map(|r| r.object.clone()),
            output_section: attribution.map(|r| r.output_section.clone()),
            source: "nm".to_string(),
            referenced_by,
            references_to: Vec::new(),
            called_by: Vec::new(),
        });
    }

    // Synthesise rows from map ranges whose input-section name carries
    // an extractable owner but where nm produced no symbol covering
    // those bytes (the merged rodata string pool case). A pool row is
    // apportioned across the objects that contributed to it.
    let owners = collect_map_derived_owners(&ranges, &nm_covered);
    let resolved_synth: Vec<String> = if synth_demangled.len() == owners.len() {
        synth_demangled.to_vec()
    } else {
        owners.iter().map(|row| row.mangled.clone()).collect()
    };
    for (owner, demangled) in owners.iter().zip(resolved_synth.iter()) {
        let r = &ranges[owner.range_index];
        let Some(region) = region_from_output_section(&r.output_section) else {
            continue;
        };
        // Pick a sym_type letter that matches the output section's
        // nature so existing aggregators that classify by letter still
        // make sense. Text → 'W' (weak text, since the owner has its
        // canonical 'T' from nm if anywhere). Rodata/literal → 'r'.
        // Data → 'd'. BSS → 'b'.
        let sym_type = sym_type_for_synth(&r.output_section);
        let referenced_by = cref.get(&owner.mangled).cloned().unwrap_or_default();
        symbols.push(FineGrainedSymbol {
            mangled: owner.mangled.clone(),
            demangled: demangled.clone(),
            address: owner.address,
            size: owner.size,
            sym_type,
            region,
            archive: owner.archive.clone(),
            object: Some(owner.object.clone()),
            output_section: Some(r.output_section.clone()),
            source: "map-derived".to_string(),
            referenced_by,
            references_to: Vec::new(),
            called_by: Vec::new(),
        });
    }
    let (total_flash, total_ram) = totals::region_totals(&symbols);
    FineGrainedSymbolMap {
        reference_analysis: ReferenceAnalysis::default(),
        attribution: AnalysisPass::default(),
        elf_path,
        map_path,
        total_flash,
        total_ram,
        image_flash: None,
        symbols,
        sections,
    }
}

/// One synthetic (map-derived) row: live bytes `nm` did not enumerate,
/// which the map attributes either to an input-section owner or to one
/// object's share of a linker-merged string pool.
#[derive(Debug, Clone)]
pub struct MapDerivedRow {
    /// Index into the `ranges` slice the caller passed.
    pub range_index: usize,
    pub mangled: String,
    pub size: u64,
    pub address: u64,
    pub archive: Option<String>,
    pub object: String,
}

/// Walk map ranges and return the [`MapDerivedRow`]s for every set of
/// bytes that:
/// 1. lives in a firmware-image section,
/// 2. is not covered by any nm-listed symbol's address range, and
/// 3. either has an extractable owner in its input-section name, or is a
///    linker-merged string pool (`FastLED/fbuild#2651`) — such a pool is
///    apportioned across the objects that contributed to it instead of
///    being credited to the function whose section name `ld` kept.
pub fn collect_map_derived_owners(
    ranges: &[InputSectionRange],
    nm_covered: &BTreeMap<u64, u64>,
) -> Vec<MapDerivedRow> {
    let mut out = Vec::new();
    for (idx, r) in ranges.iter().enumerate() {
        if !is_firmware_section(&r.output_section) {
            continue;
        }
        if nm_range_covers(nm_covered, r.addr, r.size) {
            continue;
        }
        if let Some(pool) = &r.merged {
            let name = merged_pool_row_name(&r.output_section);
            // Shares tile the pool row's own address span, so the region
            // totals (a union of spans) still count the pool once.
            let shares = pool.apportion(r.size);
            let spread_start = r.addr;
            let mut offset = 0u64;
            for (contribution, share) in pool.contributions.iter().zip(shares) {
                out.push(MapDerivedRow {
                    range_index: idx,
                    mangled: name.clone(),
                    size: share,
                    address: spread_start + offset,
                    archive: contribution.archive.clone(),
                    object: contribution.object.clone(),
                });
                offset += share;
            }
            continue;
        }
        let Some(owner) = extract_owner_from_section(&r.input_section) else {
            continue;
        };
        out.push(MapDerivedRow {
            range_index: idx,
            mangled: owner,
            size: r.size,
            address: r.addr,
            archive: r.archive.clone(),
            object: r.object.clone(),
        });
    }
    out
}

/// Name of a row apportioned out of a linker-merged string pool.
/// Deliberately not the function whose section name `ld` kept, so no
/// function owner is implied for bytes it did not contribute
/// (FastLED/fbuild#2651).
pub fn merged_pool_row_name(output_section: &str) -> String {
    format!("[merged strings] {output_section}")
}

/// Return true when any nm-listed symbol's address range overlaps
/// `[addr, addr + size)`.
fn nm_range_covers(nm_covered: &BTreeMap<u64, u64>, addr: u64, size: u64) -> bool {
    if size == 0 {
        return false;
    }
    let end = addr.saturating_add(size);
    // Check the largest nm symbol whose start ≤ end-1, then walk back
    // far enough to catch any whose start+size overlaps.
    let mut cur = nm_covered.range(..end).next_back();
    while let Some((&start, &nsize)) = cur {
        let nend = start.saturating_add(nsize);
        if nend <= addr {
            // This symbol ends before our range; earlier symbols only
            // end even sooner. Done.
            return false;
        }
        if start < end && nend > addr {
            return true;
        }
        cur = nm_covered.range(..start).next_back();
    }
    false
}

/// Map an output section to the sym_type letter we attach to a
/// synthetic row so downstream classifiers that key off the letter
/// still bucket it correctly.
fn sym_type_for_synth(output_section: &str) -> char {
    if output_section.starts_with(".dram") || output_section.starts_with(".data") {
        'd'
    } else if output_section.starts_with(".bss") {
        'b'
    } else if output_section.starts_with(".iram") || output_section.starts_with(".text") {
        // Text without an nm anchor is unusual but possible for
        // linkonce/COMDAT collapses. Mark weak so it doesn't pretend
        // to be a canonical strong symbol.
        'W'
    } else {
        // .flash.rodata, .rodata, .literal — all rodata.
        'r'
    }
}

#[cfg(test)]
mod merged_pool_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod zero_base_tests;
