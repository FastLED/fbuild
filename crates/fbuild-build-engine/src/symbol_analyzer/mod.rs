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
    FillSpan, FineGrainedSymbol, FineGrainedSymbolMap, ImageSection, InputSectionRange,
    PlacementInput, Rollups, SymbolReference, build_fine_grained_map_with_synth,
    collect_map_derived_owners, parse_cref_table, parse_linker_layout,
    parse_linker_script_assignments, parse_linker_script_labels, parse_linker_script_symbols,
    parse_nm_output, retain_allocated_fills, retain_allocated_ranges, rollup, strip_linker_markers,
    strip_unsized_symbols,
};

use fbuild_core::{FbuildError, Result};
use inferred::infer_extents;

mod demangle;
mod elf_image;
pub mod elf_references;
mod inferred;
mod map_input;
pub mod markdown;
mod reference_analysis;

#[cfg(test)]
mod fixture_tests;
#[cfg(test)]
mod inferred_tests;
#[cfg(test)]
mod markdown_report_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_discovery;
#[cfg(test)]
mod warnings_tests;

#[cfg(test)]
mod literal_pool_tests;

#[cfg(test)]
mod alias_tests;

#[cfg(test)]
mod reference_analysis_tests;

#[cfg(test)]
mod evidence_tests;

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
    let arm = file.architecture() == object::Architecture::Arm;
    let mut zero_sized = std::collections::BTreeSet::new();
    let mut sized = std::collections::BTreeSet::new();
    for sym in file.symbols() {
        let Ok(name) = sym.name() else { continue };
        // Bit 0 marks Thumb code; it is not part of the address, and `nm`
        // prints the normalised one (FastLED/fbuild#2682).
        let at = if arm && sym.kind() == object::SymbolKind::Text {
            sym.address() & !1
        } else {
            sym.address()
        };
        let key = (at, name.to_string());
        if sym.size() == 0 {
            zero_sized.insert(key);
        } else {
            sized.insert(key);
        }
    }
    Ok(zero_sized.difference(&sized).cloned().collect())
}

/// Every name the ELF's symbol table defines, sized or not.
///
/// A platform's mandatory-symbol check has to see exactly what the linker
/// emitted, so it reads the table directly instead of the report, which drops
/// linker markers, unsized labels and unallocated rows on purpose
/// (FastLED/fbuild#2671).
pub fn read_defined_symbol_names(elf_path: &Path) -> Result<std::collections::BTreeSet<String>> {
    use object::{Object, ObjectSymbol};

    let bytes = std::fs::read(elf_path).map_err(|e| {
        FbuildError::BuildFailed(format!(
            "could not read ELF at {} for symbol-name probe: {e}",
            elf_path.display()
        ))
    })?;
    let file = object::File::parse(&bytes[..]).map_err(|e| {
        FbuildError::BuildFailed(format!("ELF parse failed for {}: {e}", elf_path.display()))
    })?;
    let mut names = std::collections::BTreeSet::new();
    for symbol in file.symbols() {
        if !symbol.is_definition() {
            continue;
        }
        if let Ok(name) = symbol.name() {
            names.insert(name.to_string());
        }
    }
    Ok(names)
}

/// Auto-detect the cross-toolchain prefix from the directory containing
/// an `nm` binary. e.g. `xtensa-esp32s3-elf-nm` → prefix
/// `xtensa-esp32s3-elf-`, so `xtensa-esp32s3-elf-c++filt` can be derived.
pub fn derive_cppfilt_path(nm_path: &Path) -> PathBuf {
    let parent = nm_path.parent().unwrap_or(Path::new("."));
    let stem = nm_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = nm_path
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_default();
    let cppfilt_stem = if let Some(prefix) = stem.strip_suffix("nm") {
        format!("{prefix}c++filt")
    } else {
        "c++filt".to_string()
    };
    if ext.is_empty() {
        parent.join(cppfilt_stem)
    } else {
        parent.join(format!("{cppfilt_stem}.{ext}"))
    }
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
    Vec<FillSpan>,
) {
    let Some(map) = map else {
        return Default::default();
    };
    let layout = parse_linker_layout(&map.text);
    let ranges = retain_allocated_ranges(layout.ranges, &map.allocated);
    let fills = retain_allocated_fills(layout.fills, &map.allocated);
    (ranges, parse_cref_table(&map.text), fills)
}

/// Run nm + c++filt + map-file parse and return the fully-attributed
/// per-symbol map.
#[expect(
    clippy::too_many_lines,
    reason = "one pass over one ELF; each probe's degradations are a line here (FastLED/fbuild#2680)"
)]
pub async fn analyze_elf(cfg: AnalyzeConfig<'_>) -> Result<FineGrainedSymbolMap> {
    let checked_map = cfg
        .map_path
        .map(|path| map_input::read_checked_map(path, cfg.elf_path))
        .transpose()?;

    let elf = elf_image::ElfImage::read(cfg.elf_path)?;
    let elf_s = cfg.elf_path.to_string_lossy().to_string();
    let mut nm_rows = match cfg.nm_path {
        Some(nm) => {
            let mut rows = rows_from_nm(nm, cfg.elf_path, checked_map.as_ref()).await?;
            elf.normalize_tls(&mut rows);
            rows
        }
        None => elf.symbols.clone(),
    };
    let (ranges, cref_map, fills) = read_map_attribution(checked_map.as_ref());

    // A symbol with no size in the ELF still owns the bytes up to the next
    // address, so it gets a row instead of those bytes falling into the
    // unexplained gap (FastLED/fbuild#2682).
    let markers = checked_map
        .as_ref()
        .map(|map| parse_linker_script_assignments(&map.text))
        .unwrap_or_default();
    let inferred_rows = infer_extents(
        &elf.unsized_symbols,
        &nm_rows,
        &markers.keys().copied().collect(),
        &ranges,
        &fills,
        &elf.sections,
        &elf.loaded,
    );
    let inferred: BTreeMap<(u64, String), u64> = inferred_rows
        .iter()
        .map(|(addr, size, _, name)| ((*addr, name.clone()), *size))
        .collect();
    nm_rows.extend(inferred_rows);

    // Owners of map-derived rows (anonymous rodata, string pools) are
    // demangled together with the symbols.
    let nm_covered = fbuild_core::symbol_analysis::nm_coverage(&nm_rows, &elf.sections);
    let synth_owners = collect_map_derived_owners(&ranges, &nm_covered, &elf.sections);
    let names = nm_rows.iter().map(|row| &row.3);
    let names = names.chain(synth_owners.iter().map(|(_, owner, _)| owner));
    let mangled: Vec<String> = names.cloned().collect();
    let mut warnings: Vec<String> = Vec::new();
    let (mut demangled, demangler, demangle_warning) =
        demangle::demangle(&mangled, cfg.cppfilt_path).await;
    warnings.extend(demangle_warning);
    let synth_demangled = demangled.split_off(nm_rows.len());

    let mut map = build_fine_grained_map_with_synth(
        elf_s,
        cfg.map_path.map(|p| p.to_string_lossy().to_string()),
        nm_rows,
        demangled,
        PlacementInput {
            ranges,
            table: &elf.sections,
            synth_demangled: &synth_demangled,
            cref: &cref_map,
            fills,
        },
    );

    map.demangler = Some(demangler);
    for symbol in &mut map.symbols {
        if inferred.get(&(symbol.address, symbol.mangled.clone())) == Some(&symbol.size) {
            symbol.size_inferred = true;
        }
    }

    // Drop rows that take no bytes on the target: linker-script boundary
    // markers (`__StackTop`, `__flash_arduino_end`, ...) for which `nm` prints
    // the gap to the next symbol, up to gigabytes.
    if elf.loaded.is_empty() {
        warnings.push(
            "no PT_LOAD segments in the ELF; linker boundary labels with multi-GB sizes stay in the report"
                .to_string(),
        );
    }
    map.retain_loaded_symbols(&elf.loaded);

    use fbuild_core::symbol_analysis::{AnalysisPass, AnalysisStatus};
    map.attribution = match &checked_map {
        Some(_) => AnalysisPass {
            status: AnalysisStatus::Analyzed,
            ..Default::default()
        },
        None => AnalysisPass {
            reason: Some("No linker map supplied.".into()),
            ..Default::default()
        },
    };
    map.reference_analysis.object_references = match &checked_map {
        Some(map) if map.text.contains("Cross Reference Table") => AnalysisPass {
            status: AnalysisStatus::Analyzed,
            tool: None,
            reason: None,
        },
        Some(_) => AnalysisPass {
            reason: Some("Linker map has no Cross Reference Table.".into()),
            ..Default::default()
        },
        None => AnalysisPass {
            reason: Some("No linker map supplied.".into()),
            ..Default::default()
        },
    };
    let arm = match reference_analysis::probe_elf(&mut map, cfg.elf_path) {
        Ok(arm) => arm,
        Err(e) => {
            map.reference_analysis.limitations.push(e.to_string());
            false
        }
    };
    map.reference_analysis.disassembly.tool =
        cfg.objdump_path.map(|p| p.to_string_lossy().into_owned());
    // Boundary labels own no bytes, so `nm` never reports them: attribution is
    // told what the linker script assigns where (FastLED/fbuild#2673).
    let labels = checked_map
        .as_ref()
        .map(|map| parse_linker_script_labels(&map.text))
        .unwrap_or_default();
    if let Some(objdump_path) = cfg.objdump_path {
        match run_objdump_and_attribute(objdump_path, cfg.elf_path, &mut map, arm, &elf, &labels)
            .await
        {
            Ok(_) => map.reference_analysis.disassembly.status = AnalysisStatus::Analyzed,
            Err(e) => {
                map.reference_analysis.disassembly.status = AnalysisStatus::Error;
                map.reference_analysis.disassembly.reason = Some(e.to_string());
                warnings.push(format!("objdump could not attribute call edges: {e}"));
            }
        }
    } else {
        map.reference_analysis.disassembly.reason = Some("No objdump tool available.".into());
        warnings.push("no objdump available: references_to and called_by are empty".to_string());
    }
    reference_analysis::static_edges(&mut map, cfg.elf_path, arm);
    reference_analysis::finalize(&mut map);

    warnings.extend(coverage_warning(&map));
    // LTO loses the library of most of the image (FastLED/fbuild#2678), so the
    // note is a degradation: it has to reach `warnings` and not only the two
    // pretty printers, or a JSON consumer keeps saying nothing.
    warnings.extend(map.lto_note());
    map.warnings.extend(warnings);
    Ok(map)
}

/// A report that explains almost none of the image is silently wrong rather
/// than obviously broken (FastLED/fbuild#2680): say so on the report.
fn coverage_warning(map: &FineGrainedSymbolMap) -> Option<String> {
    if map.symbols.is_empty() {
        return Some("the report has no symbol rows at all".to_string());
    }
    let Some(image) = map.image_flash.filter(|bytes| *bytes > 0) else {
        return Some(
            "the image size could not be read from the ELF, so no byte totals".to_string(),
        );
    };
    let percent = map.total_flash.saturating_mul(100) / image;
    (percent < 50).then(|| {
        format!("symbol rows explain only {percent}% of the {image} B image; most bytes are unattributed")
    })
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
    elf: &elf_image::ElfImage,
    labels: &BTreeMap<u64, String>,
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
    Ok(reference_analysis::attribute_disassembly_with(
        map,
        &result.stdout,
        arm,
        Some(elf),
        labels,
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
    for section in map.output_sections.iter().filter(|s| s.in_nvm) {
        bytes += section.size;
        let name = section.name.as_str();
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

/// `flash`, `ram`, `flash+ram` (initialised data and RAM code) or `nvm`.
pub fn layout_label(section: &ImageSection) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if section.in_image {
        parts.push("flash");
    }
    if section.in_ram {
        parts.push("ram");
    }
    if section.in_nvm {
        parts.push("nvm");
    }
    if parts.is_empty() {
        return "-".to_string();
    }
    parts.join("+")
}

/// One row per output section: its size, the bytes its rows explain, the
/// linker's padding, and the rest (FastLED/fbuild#2666). Without this table a
/// report that lost a quarter of the image reads like a complete one: the
/// summary lines only give totals.
pub fn section_table(map: &FineGrainedSymbolMap) -> Vec<String> {
    if map.output_sections.is_empty() {
        return Vec::new();
    }
    let mut sections: Vec<&ImageSection> = map.output_sections.iter().collect();
    sections.sort_by(|a, b| (b.size, &a.name).cmp(&(a.size, &b.name)));
    let mut lines = vec![
        "--- Image sections ---".to_string(),
        format!(
            "{:>9}  {:>10}  {:>8}  {:>12}  {:<11}  SECTION",
            "BYTES", "ATTRIBUTED", "PADDING", "UNATTRIBUTED", "LAYOUT"
        ),
    ];
    for section in sections {
        lines.push(format!(
            "{:>9}  {:>10}  {:>8}  {:>12}  {:<11}  {}",
            section.size,
            section.attributed,
            section.fill_bytes,
            section.unattributed,
            layout_label(section),
            section.name
        ));
    }
    lines
}

/// Emitted once per report when the linker map carries no `Cross Reference
/// Table` block, so `referenced_by` and the object-level back-reference graph
/// have no data (FastLED/fbuild#2657). Links built by fbuild pass `--cref`;
/// an out-of-band builder or an older `ld` may not.
pub const NO_CREF_TABLE_NOTICE: &str = "no cross-reference table in map: referenced_by unavailable";

/// True when a linker map was supplied but it has no `Cross Reference Table`
/// block, i.e. the link did not run with `--cref` (FastLED/fbuild#2657).
pub fn lacks_cross_reference_table(map: &FineGrainedSymbolMap) -> bool {
    map.map_path.is_some()
        && map.reference_analysis.object_references.status
            != fbuild_core::symbol_analysis::AnalysisStatus::Analyzed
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
    if lacks_cross_reference_table(map) {
        lines.push(NO_CREF_TABLE_NOTICE.to_string());
    }
    // A degradation that is not printed is what makes a report wrong
    // (FastLED/fbuild#2680): these change the numbers below.
    for warning in &map.warnings {
        lines.push(format!("WARNING: {warning}"));
    }
    lines.push(flash_summary(map));
    lines.push(ram_summary(map));
    lines.extend(nvm_summary(map));
    lines.push(String::new());
    lines.extend(section_table(map));
    lines.push(String::new());
    // An empty caller list must not read as dead code (FastLED/fbuild#2675).
    lines.extend(fbuild_core::symbol_analysis::ReferenceEvidence::measure(map).text());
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
            let mut name = truncate(&s.demangled, 100);
            if !s.aliases.is_empty() {
                // The row is canonical for these bytes; say the other names
                // exist so a reader does not take the list as complete
                // (FastLED/fbuild#2683).
                name.push_str(&format!(" (+{} aliases)", s.aliases.len()));
            }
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

/// Best-effort discovery of a `firmware.elf` (or any `.elf`) under
/// the given project directory. Looks in conventional locations in
/// priority order:
///   1. `<dir>/build_info.json` or `build_info_<env>.json` and read
///      `prog_path` (PIO / fbuild emitter convention).
///   2. `<dir>/.fbuild/build/**/firmware.elf` (fbuild native output).
///   3. `<dir>/.pio/build/**/firmware.elf` (PlatformIO output).
///   4. Any `*.elf` directly inside `<dir>`.
///
/// Returns the most recently-modified candidate when multiple match.
pub fn discover_elf_in_project(project_dir: &Path) -> Option<PathBuf> {
    discover_elf_in_project_for_environment(project_dir, None)
}

/// `discover_elf_in_project`, optionally scoped to one environment.
///
/// `environment` picks that environment's `prog_path` out of
/// `build_info.json` and its own `<env>` build subdirectory, instead of
/// letting the first entry in serde order (or the newest ELF under the
/// project) decide — FastLED/fbuild#2660 item 3.
///
/// A `prog_path` that names a file **outside** `project_dir` is ignored: the
/// path belongs to the tree the project was copied *from*, and analysing that
/// ELF silently reports on a different build (item 2). The project's own
/// output tree wins.
pub fn discover_elf_in_project_for_environment(
    project_dir: &Path,
    environment: Option<&str>,
) -> Option<PathBuf> {
    // 1. build_info.json (the environment's own sidecar first)
    let mut build_info_candidates: Vec<PathBuf> = vec![project_dir.join("build_info.json")];
    if let Ok(entries) = std::fs::read_dir(project_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.starts_with("build_info_") && name.ends_with(".json") {
                    build_info_candidates.push(p);
                }
            }
        }
    }
    if let Some(env) = environment {
        let own = project_dir.join(format!("build_info_{env}.json"));
        if own.is_file() {
            build_info_candidates.retain(|p| p != &own);
            build_info_candidates.insert(0, own);
        }
    }
    for bi in build_info_candidates {
        if let Some(elf) = elf_from_build_info(&bi, environment) {
            if elf.exists() {
                if !path_is_inside(project_dir, &elf) {
                    tracing::warn!(
                        "{} points prog_path at {} -- outside {}; ignoring it and \
                         analysing the ELF under the project (pass the ELF path itself \
                         to analyse another tree)",
                        bi.display(),
                        elf.display(),
                        project_dir.display()
                    );
                    continue;
                }
                return Some(elf);
            }
        }
    }
    // 2. .fbuild and 3. .pio output trees
    let fbuild_tree = format!(
        "{}/{}/",
        fbuild_paths::FBUILD_DIR_NAME,
        fbuild_paths::BUILD_DIR_NAME
    );
    let roots: Vec<PathBuf> = match environment {
        Some(env) => vec![
            project_dir.join(fbuild_tree).join(env),
            project_dir.join(".pio").join("build").join(env),
        ],
        None => vec![
            project_dir.join(fbuild_tree),
            project_dir.join(".pio/build"),
        ],
    };
    for root in roots {
        if let Some(elf) = newest_elf_under(&root) {
            return Some(elf);
        }
    }
    // 4. directly under project_dir
    newest_elf_under(project_dir)
}

/// True when `candidate` resolves inside `dir`.
///
/// Both sides go through `normalize_for_key` (slash-/case-normalized), and a
/// relative side is anchored at the current directory first, so a relative
/// `prog_path` and an absolute project directory still compare
/// (FastLED/fbuild#952 — a raw `Path::starts_with` silently mismatches).
fn path_is_inside(dir: &Path, candidate: &Path) -> bool {
    let dir = absolute_key(dir);
    let candidate = absolute_key(candidate);
    candidate == dir || candidate.starts_with(&format!("{dir}/"))
}

/// `normalize_for_key`, made absolute against the current directory when it is
/// relative — best effort, only used to tell one tree from another.
fn absolute_key(path: &Path) -> String {
    let key = fbuild_core::path::normalize_for_key(path);
    if key.starts_with('/') || key.contains(":/") {
        return key;
    }
    match std::env::current_dir() {
        Ok(cwd) => format!("{}/{key}", fbuild_core::path::normalize_for_key(&cwd)),
        Err(_) => key,
    }
}

/// Pull a candidate **ELF** path out of a PlatformIO-style
/// build_info.json. The outer object is keyed by env name; we accept the
/// first env that has a usable prog_path. Robust to fbuild's flat shape
/// too — if the top-level itself has `prog_path`, accept that.
///
/// `prog_path` is the *flashable image*, not the linked ELF: fbuild writes
/// `firmware.bin` there (`crates/fbuild-build-esp`'s artifact emitter), and
/// so do the PlatformIO tool chains whose shape this inherits. Handing that
/// path to `nm`/`gdb` fails with `file format not recognized` — the
/// reported symptom of FastLED/fbuild#1144 (`fbuild symbols <dir>` refused
/// every fbuild-built ESP32 project, and `fbuild debug` would have given
/// gdb a raw binary). A non-`.elf` `prog_path` is therefore mapped to the
/// ELF that is linked beside it (`<stem>.elf`, then `firmware.elf` in the
/// same directory). When neither exists, this step yields nothing and the
/// caller's `.fbuild/build/**` walk finds the ELF.
fn elf_from_build_info(path: &Path, environment: Option<&str>) -> Option<PathBuf> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    build_info_prog_paths(&v, environment)
        .into_iter()
        .find_map(|prog| elf_for_prog_path(Path::new(prog)))
}

/// Every `prog_path` the metadata offers, in file order.
///
/// `environment` restricts the list to that environment's entry; when the
/// file is the flat single-environment shape (`prog_path` at the top level)
/// and it carries no such key, the flat entry is still the answer.
fn build_info_prog_paths<'a>(
    v: &'a serde_json::Value,
    environment: Option<&'a str>,
) -> Vec<&'a str> {
    let mut prog_paths: Vec<&str> = Vec::new();
    let Some(object) = v.as_object() else {
        return prog_paths;
    };
    if environment.is_none() {
        if let Some(s) = object.get("prog_path").and_then(|x| x.as_str()) {
            prog_paths.push(s);
        }
    }
    for (name, inner) in object {
        if environment.is_some_and(|wanted| wanted != name) {
            continue;
        }
        if let Some(s) = inner.get("prog_path").and_then(|x| x.as_str()) {
            if !prog_paths.contains(&s) {
                prog_paths.push(s);
            }
        }
    }
    if let Some(wanted) = environment {
        if !object.contains_key(wanted) {
            if let Some(s) = object.get("prog_path").and_then(|x| x.as_str()) {
                prog_paths.push(s);
            }
        }
    }
    prog_paths
}

/// The ELF behind one `prog_path`: the path itself when it already names an
/// ELF, else the linked ELF sitting beside the flashable image.
fn elf_for_prog_path(prog: &Path) -> Option<PathBuf> {
    if is_elf_file_name(prog) {
        return Some(prog.to_path_buf());
    }
    let sibling = prog.with_extension("elf");
    if sibling.exists() {
        return Some(sibling);
    }
    let firmware_elf = prog.parent()?.join("firmware.elf");
    if firmware_elf.exists() {
        return Some(firmware_elf);
    }
    None
}

fn is_elf_file_name(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("elf"))
}

fn newest_elf_under(root: &Path) -> Option<PathBuf> {
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    walk_for_elf(root, &mut newest, 0);
    newest.map(|(_, p)| p)
}

fn walk_for_elf(dir: &Path, newest: &mut Option<(std::time::SystemTime, PathBuf)>, depth: usize) {
    // Don't recurse forever — 6 levels is enough for both
    // PIO (.pio/build/<env>/firmware.elf) and fbuild
    // (.fbuild/build/<env>/firmware.elf) layouts.
    if depth > 6 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            walk_for_elf(&p, newest, depth + 1);
        } else if p.extension().and_then(|e| e.to_str()) == Some("elf") {
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    match newest {
                        Some((cur, _)) if *cur >= mtime => {}
                        _ => *newest = Some((mtime, p)),
                    }
                }
            }
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}{}", ".".repeat(max.min(3)))
}
