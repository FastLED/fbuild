//! Driver around `fbuild_core::symbol_analysis` — invokes the cross
//! toolchain (`nm`, `c++filt`) and the linker map alongside an ELF and
//! emits a fully-attributed `FineGrainedSymbolMap`.
//!
//! Designed to work on **any** ELF, including binaries produced by an
//! out-of-band builder (PlatformIO, esp-idf, manual). Drives the same
//! analysis the `fbuild build --symbol-analysis` flag invokes
//! post-link, but is also exposed via the standalone
//! `fbuild symbols <elf>` subcommand.

use std::path::{Path, PathBuf};

use std::collections::BTreeMap;

use fbuild_core::symbol_analysis::{
    FineGrainedSymbol, FineGrainedSymbolMap, InputSectionRange, PlacementInput, Rollups,
    SymbolReference, build_fine_grained_map_with_synth, collect_map_derived_owners,
    parse_cref_table, parse_linker_map, parse_linker_script_symbols, parse_nm_output,
    retain_allocated_ranges, rollup, strip_linker_markers, strip_unsized_symbols,
};
use fbuild_core::{FbuildError, Result};

mod demangle;
mod elf_image;
pub mod elf_references;
mod linked;
mod map_input;
pub mod markdown;
mod project;
mod reference_analysis;

#[cfg(test)]
pub(crate) mod fixture_tests;
#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod tests;

pub use linked::{analyze_linked_elf, linked_symbol_names};
pub use project::{BuildInfoFile, EnvMetadata, ProjectElf, find_build_info, find_project_elf};

// Re-export the markdown-side public surface so existing call sites
// (`fbuild_build::symbol_analyzer::format_markdown_report`, etc.)
// keep resolving unchanged after the split.
pub use markdown::{
    MarkdownGraphOptions, SidecarOptions, format_markdown_report,
    format_markdown_report_with_graphs, write_sidecar_dot_files,
};

/// Collect `(address, name)` of every ELF symbol-table entry with
/// `st_size == 0` that has no sized entry under the same address and
/// name (FastLED/fbuild#1456). Feeds
/// [`fbuild_core::symbol_analysis::strip_unsized_symbols`] so sizes
/// that `nm` synthesised for labels are not credited as code.
pub fn read_unsized_symbols(elf_path: &Path) -> Result<std::collections::BTreeSet<(u64, String)>> {
    use object::{Object, ObjectSymbol};

    let bytes = std::fs::read(elf_path).map_err(|e| {
        FbuildError::BuildFailed(format!(
            "could not read ELF at {} for symbol-size probe: {e}",
            elf_path.display()
        ))
    })?;
    let file = object::File::parse(&bytes[..]).map_err(|e| {
        FbuildError::BuildFailed(format!("ELF parse failed for {}: {e}", elf_path.display()))
    })?;
    let mut zero_sized = std::collections::BTreeSet::new();
    let mut sized = std::collections::BTreeSet::new();
    for sym in file.symbols() {
        let Ok(name) = sym.name() else { continue };
        let key = (sym.address(), name.to_string());
        if sym.size() == 0 {
            zero_sized.insert(key);
        } else {
            sized.insert(key);
        }
    }
    Ok(zero_sized.difference(&sized).cloned().collect())
}

/// Find the map file that matches an ELF. PlatformIO writes
/// `firmware.map` next to `firmware.elf`. fbuild's native linker writes
/// `<elf-stem>.map` alongside the ELF.
pub fn default_map_path(elf_path: &Path) -> Option<PathBuf> {
    let candidate = elf_path.with_extension("map");
    if candidate.exists() {
        return Some(candidate);
    }
    let parent = elf_path.parent()?;
    let firmware_map = parent.join("firmware.map");
    if firmware_map.exists() {
        return Some(firmware_map);
    }
    None
}

/// Configuration for `analyze_elf`.
pub struct AnalyzeConfig<'a> {
    pub elf_path: &'a Path,
    pub map_path: Option<&'a Path>,
    /// Take the symbols from this `nm` instead of the ELF's symbol table.
    pub nm_path: Option<&'a Path>,
    pub cppfilt_path: Option<&'a Path>,
    /// Optional objdump used to populate per-symbol forward refs
    /// (`references_to`). When absent, the analyzer skips the
    /// forward-call extraction and leaves `references_to` empty —
    /// existing backref-only consumers don't see a behaviour change.
    /// Wire from `build_info.json::objdump_path` (#428).
    pub objdump_path: Option<&'a Path>,
}

/// The linker map's input ranges and cross-reference table; both empty when
/// there is no map.
///
/// Only ranges of the ELF's allocated sections are returned. The map also
/// lists debug and metadata sections, at offsets from 0 that overlap real code
/// when flash starts at 0 (FastLED/fbuild#2613).
fn read_map_attribution(
    map: Option<&map_input::CheckedMap>,
) -> (
    Vec<InputSectionRange>,
    BTreeMap<String, Vec<SymbolReference>>,
) {
    let Some(map) = map else {
        return Default::default();
    };
    let ranges = retain_allocated_ranges(parse_linker_map(&map.text), &map.allocated);
    (ranges, parse_cref_table(&map.text))
}

/// Read the ELF, its map and its disassembly into the fully attributed
/// per-symbol map. What a missing or failing part leaves out is in `warnings`.
pub async fn analyze_elf(cfg: AnalyzeConfig<'_>) -> Result<FineGrainedSymbolMap> {
    let elf = elf_image::ElfImage::read(cfg.elf_path)?;
    if elf.loaded.is_empty() {
        return Err(FbuildError::BuildFailed(format!(
            "cannot analyze {}: it has no segments to load; a linked ELF file is needed",
            cfg.elf_path.display()
        )));
    }
    let checked_map = cfg
        .map_path
        .map(|path| map_input::read_checked_map(path, cfg.elf_path))
        .transpose()?;

    let stripped = elf.symbols.is_empty();
    let nm_rows = match cfg.nm_path {
        Some(nm) => rows_from_nm(nm, cfg.elf_path, checked_map.as_ref()).await?,
        None => elf.symbols,
    };
    let (ranges, cref_map) = read_map_attribution(checked_map.as_ref());

    // Owners of map-derived rows (anonymous rodata, string pools) are
    // demangled together with the symbols.
    let mut nm_covered: BTreeMap<u64, u64> = BTreeMap::new();
    for (addr, size, _, _) in nm_rows.iter() {
        nm_covered.insert(*addr, *size);
    }
    let synth_owners = collect_map_derived_owners(&ranges, &nm_covered, &elf.sections);
    let names = nm_rows.iter().map(|row| &row.3);
    let names = names.chain(synth_owners.iter().map(|(_, owner, _)| owner));
    let mangled: Vec<String> = names.cloned().collect();
    let mut warnings = Vec::new();
    let (mut demangled, demangler) =
        demangle::demangle(&mangled, cfg.cppfilt_path, &mut warnings).await;
    let synth_demangled = demangled.split_off(nm_rows.len());

    let mut map = build_fine_grained_map_with_synth(
        cfg.elf_path.to_string_lossy().to_string(),
        cfg.map_path.map(|p| p.to_string_lossy().to_string()),
        nm_rows,
        demangled,
        PlacementInput {
            ranges,
            table: &elf.sections,
            synth_demangled: &synth_demangled,
            cref: &cref_map,
        },
    );
    map.warnings.append(&mut warnings);
    map.demangler = Some(demangler);

    // Drop rows that take no bytes on the target: linker-script boundary
    // markers (`__StackTop`, `__flash_arduino_end`, ...) for which `nm` prints
    // the gap to the next symbol, up to gigabytes.
    map.retain_loaded_symbols(&elf.loaded);
    // Largest first; the other keys only make two runs give the same report
    // (FastLED/fbuild#2674).
    map.symbols.sort_by(|a, b| {
        let key = |s: &FineGrainedSymbol| (s.address, s.mangled.clone(), s.source.clone());
        b.size.cmp(&a.size).then_with(|| key(a).cmp(&key(b)))
    });
    map.warnings.extend(coverage_warning(&map, stripped));
    map.warnings.extend(map.lto_note());

    record_map_passes(&mut map, checked_map.as_ref());
    let arm = match reference_analysis::probe_elf(&mut map, cfg.elf_path) {
        Ok(arm) => arm,
        Err(e) => {
            map.warnings.push(format!(
                "weak symbols and entry points are not checked: {e}"
            ));
            map.reference_analysis.limitations.push(e.to_string());
            false
        }
    };
    add_disassembly(&mut map, cfg.objdump_path, cfg.elf_path, arm).await;
    reference_analysis::static_edges(&mut map, cfg.elf_path, arm);
    reference_analysis::finalize(&mut map);

    Ok(map)
}

/// Says so when symbols explain less than half of the flash image: the
/// report then looks complete and is not.
fn coverage_warning(map: &FineGrainedSymbolMap, stripped: bool) -> Option<String> {
    let image = map.image_flash?;
    let known = image.saturating_sub(map.unattributed_flash());
    let why = if stripped {
        "the ELF has no symbol table (stripped?)"
    } else if known.saturating_mul(2) < image {
        "most of the image has no symbols"
    } else {
        return None;
    };
    Some(format!(
        "{why}: the report explains {known} of {image} B of flash"
    ))
}

/// Record what the linker map contributed.
fn record_map_passes(map: &mut FineGrainedSymbolMap, checked: Option<&map_input::CheckedMap>) {
    use fbuild_core::symbol_analysis::{AnalysisPass, AnalysisStatus};

    let analyzed = || AnalysisPass {
        status: AnalysisStatus::Analyzed,
        ..Default::default()
    };
    let unavailable = |reason: &str| AnalysisPass {
        reason: Some(reason.into()),
        ..Default::default()
    };
    let Some(checked) = checked else {
        map.attribution = unavailable("No linker map supplied.");
        map.reference_analysis.object_references = unavailable("No linker map supplied.");
        return;
    };
    map.attribution = analyzed();
    map.reference_analysis.object_references = if checked.text.contains("Cross Reference Table") {
        analyzed()
    } else {
        map.warnings.push(
            "the linker map has no cross-reference table: `referenced_by` is empty; \
             link with -Wl,--cref"
                .into(),
        );
        unavailable("Linker map has no Cross Reference Table.")
    };
}

/// Add the calls and references that `objdump` shows, or say why there are
/// none.
async fn add_disassembly(
    map: &mut FineGrainedSymbolMap,
    objdump: Option<&Path>,
    elf_path: &Path,
    arm: bool,
) {
    use fbuild_core::symbol_analysis::AnalysisStatus;

    let pass = &mut map.reference_analysis.disassembly;
    pass.tool = objdump.map(|p| p.to_string_lossy().into_owned());
    let Some(objdump) = objdump else {
        pass.reason = Some("No objdump tool available.".into());
        map.warnings
            .push("no objdump of the toolchain: callers and callees are incomplete".into());
        return;
    };
    let result = run_objdump_and_attribute(objdump, elf_path, map, arm).await;
    let pass = &mut map.reference_analysis.disassembly;
    match result {
        Ok(_) => pass.status = AnalysisStatus::Analyzed,
        Err(e) => {
            pass.status = AnalysisStatus::Error;
            pass.reason = Some(e.to_string());
            map.warnings.push(format!(
                "callers and callees are incomplete: {} failed: {e}",
                objdump.display()
            ));
        }
    }
}

/// Symbols as printed by an external `nm`, for `--nm`.
///
/// Some builds print a size for symbols that have none, taken from the gap to
/// the next symbol. Those rows would credit real code to a label
/// (FastLED/fbuild#1456), so they are dropped by the ELF's own size and by the
/// names the linker script assigns.
async fn rows_from_nm(
    nm: &Path,
    elf_path: &Path,
    map: Option<&map_input::CheckedMap>,
) -> Result<Vec<elf_image::SymbolRow>> {
    let nm_s = nm.to_string_lossy();
    let elf_s = elf_path.to_string_lossy();
    let args = [
        &*nm_s,
        "--print-size",
        "--size-sort",
        "--reverse-sort",
        "-S",
        &*elf_s,
    ];
    // FastLED/fbuild#809: bound the symbol-analysis nm at 60s.
    let limit = std::time::Duration::from_secs(60);
    let result = fbuild_core::subprocess::run_command(&args, None, None, Some(limit)).await?;
    if !result.success() {
        return Err(FbuildError::BuildFailed(format!(
            "nm failed: {}",
            result.stderr
        )));
    }
    let markers = map
        .map(|map| parse_linker_script_symbols(&map.text))
        .unwrap_or_default();
    let rows = strip_linker_markers(parse_nm_output(&result.stdout), &markers);
    Ok(strip_unsized_symbols(
        rows,
        &read_unsized_symbols(elf_path)?,
    ))
}

/// Run `objdump -d --no-show-raw-insn <elf>` and populate
/// `references_to` on every symbol in `map` that the parser found
/// outgoing call edges for. Returns the total edge count surfaced
/// (across all symbols) so the caller can log a one-liner.
async fn run_objdump_and_attribute(
    objdump_path: &Path,
    elf_path: &Path,
    map: &mut FineGrainedSymbolMap,
    arm: bool,
) -> Result<usize> {
    use fbuild_core::subprocess::run_command;

    let objdump_s = objdump_path.to_string_lossy().to_string();
    let elf_s = elf_path.to_string_lossy().to_string();
    let args = [
        objdump_s.as_str(),
        "-d",
        "--no-show-raw-insn",
        elf_s.as_str(),
    ];
    // FastLED/fbuild#809: `objdump -d` on a large ESP32 ELF can emit
    // 100+ MB; bound to 2 min so a wedge cannot stall the post-link
    // analysis step (which is off the critical build path).
    let result = run_command(&args, None, None, Some(std::time::Duration::from_secs(120))).await?;
    if !result.success() {
        return Err(FbuildError::BuildFailed(format!(
            "objdump exit={}: {}",
            result.exit_code, result.stderr
        )));
    }

    if map
        .symbols
        .iter()
        .any(|s| matches!(s.sym_type, 'T' | 't' | 'W' | 'w'))
        && !result
            .stdout
            .lines()
            .any(|line| line.contains(" <") && line.ends_with(">:"))
    {
        return Err(FbuildError::BuildFailed(
            "objdump emitted no function headers for a report containing executable symbols".into(),
        ));
    }
    Ok(reference_analysis::attribute_disassembly(
        map,
        &result.stdout,
        arm,
    ))
}

/// "Flash: <image> B, <n> B in <count> symbols, <rest> B without a symbol".
fn flash_summary(map: &FineGrainedSymbolMap) -> String {
    let count = map.symbols.iter().filter(|s| s.in_image).count();
    summary("Flash", map.image_flash, map.unattributed_flash(), count)
}

/// The same for RAM; heap and stack are not in it.
fn ram_summary(map: &FineGrainedSymbolMap) -> String {
    let count = map.symbols.iter().filter(|s| s.in_ram).count();
    summary("Static RAM", map.static_ram, map.unattributed_ram(), count)
}

/// AVR EEPROM, fuses and lock bits, which are neither flash nor RAM; `None`
/// when there are none.
fn nvm_summary(map: &FineGrainedSymbolMap) -> Option<String> {
    let mut sections: Vec<&str> = Vec::new();
    let mut bytes = 0;
    for row in map
        .symbols
        .iter()
        .filter(|s| s.region == fbuild_core::MemoryRegion::Nvm)
    {
        bytes += row.size;
        let name = row.output_section.as_deref().unwrap_or("-");
        if !sections.contains(&name) {
            sections.push(name);
        }
    }
    (bytes > 0).then(|| format!("Other memory: {bytes} B in {}", sections.join(", ")))
}

fn summary(what: &str, total: Option<u64>, unattributed: u64, count: usize) -> String {
    match total {
        Some(total) => format!(
            "{what}: {total} B, {} B in {count} symbols, {unattributed} B without a symbol",
            total.saturating_sub(unattributed)
        ),
        None => format!("{what}: {count} symbols"),
    }
}

/// Format a fine-grained per-symbol map as a human-readable text report
/// suitable for streaming to a terminal or stashing in a log artifact.
/// Shows the top `top_n` symbols in the flash image and the top `top_n` in RAM
/// (initialised data and RAM code are in both) with
/// archive + object + section attribution and demangled names.
pub fn format_text_report(map: &FineGrainedSymbolMap, top_n: usize) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "=== Fine-grained symbol analysis: {} ===",
        map.elf_path
    ));
    if let Some(ref m) = map.map_path {
        lines.push(format!("Map file: {m}"));
    }
    lines.push(flash_summary(map));
    lines.push(ram_summary(map));
    lines.extend(nvm_summary(map));
    lines.extend(map.warnings.iter().map(|w| format!("Warning: {w}")));
    lines.push(String::new());

    fn emit_region_block(
        lines: &mut Vec<String>,
        map: &FineGrainedSymbolMap,
        wanted: fn(&FineGrainedSymbol) -> bool,
        top_n: usize,
        title: &str,
    ) {
        let mut syms: Vec<_> = map.symbols.iter().filter(|s| wanted(s)).collect();
        syms.sort_by_key(|symbol| std::cmp::Reverse(symbol.size));
        lines.push(format!(
            "--- Top {} {title} symbols ---",
            top_n.min(syms.len())
        ));
        lines.push(format!(
            "{:>8}  {:<24}  {:<28}  {:<14}  symbol",
            "BYTES", "ARCHIVE", "OBJECT", "SECTION"
        ));
        for s in syms.into_iter().take(top_n) {
            let archive = s.archive.as_deref().unwrap_or("-");
            let object = s.object.as_deref().unwrap_or("-");
            let sect = s.output_section.as_deref().unwrap_or("-");
            // Truncate long demangled names so the table stays scannable.
            let name = truncate(&s.demangled, 100);
            lines.push(format!(
                "{:>8}  {:<24}  {:<28}  {:<14}  {}",
                s.size,
                truncate(archive, 24),
                truncate(object, 28),
                truncate(sect, 14),
                name
            ));
        }
        lines.push(String::new());
    }

    emit_region_block(&mut lines, map, |s| s.in_image, top_n, "FLASH");
    emit_region_block(&mut lines, map, |s| s.in_ram, top_n, "RAM");

    // Per-archive roll-ups (flash only — biggest leverage for bloat).
    lines.push("--- Bytes by archive ---".to_string());
    lines.push(format!("{:>10}  {:>10}  ARCHIVE", "FLASH", "RAM"));
    for row in rollup::table(&Rollups::of(map).by_archive, top_n) {
        lines.push(format!("{:>10}  {:>10}  {}", row.flash, row.ram, row.name));
    }

    lines.join("\n")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}{}", ".".repeat(max.min(3)))
}
