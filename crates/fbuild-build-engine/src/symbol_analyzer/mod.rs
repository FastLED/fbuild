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

use fbuild_core::subprocess::run_command_with_stdin;
use fbuild_core::symbol_analysis::{
    FineGrainedSymbolMap, InputSectionRange, LoadedRegion, SymbolReference,
    build_fine_grained_map_with_synth, collect_map_derived_owners, parse_cref_table,
    parse_linker_map, parse_linker_script_symbols, parse_nm_output, retain_allocated_ranges,
    strip_linker_markers, strip_unsized_symbols,
};
use fbuild_core::{FbuildError, Result};

pub mod elf_references;
pub mod markdown;
mod reference_analysis;

#[cfg(test)]
mod tests;

// Re-export the markdown-side public surface so existing call sites
// (`fbuild_build::symbol_analyzer::format_markdown_report`, etc.)
// keep resolving unchanged after the split.
pub use markdown::{
    MarkdownGraphOptions, SidecarOptions, format_markdown_report,
    format_markdown_report_with_graphs, write_sidecar_dot_files,
};

/// Read the `PT_LOAD` program-header ranges from an ELF. These are the
/// regions that actually get programmed into the device's flash/RAM
/// image at boot — every other byte in the ELF (debug info,
/// `.ARM.attributes`, `.comment`, symbol tables) lives only in the
/// host-side file and never reaches the binary.
///
/// Used by [`analyze_elf`] to drop linker-script boundary symbols
/// (`__StackTop`, `__flash_arduino_end`, ...) that nm reports with
/// nonsense sizes computed from the gap to the next symbol — these
/// inflate the bloat report by gigabytes if not filtered.
pub fn read_pt_load_regions(elf_path: &Path) -> Result<Vec<LoadedRegion>> {
    use object::read::elf::{ElfFile32, ElfFile64, FileHeader, ProgramHeader};
    use object::{Endianness, FileKind};

    let bytes = std::fs::read(elf_path).map_err(|e| {
        FbuildError::BuildFailed(format!(
            "could not read ELF at {} for PT_LOAD probe: {e}",
            elf_path.display()
        ))
    })?;
    let kind = FileKind::parse(&bytes[..]).map_err(|e| {
        FbuildError::BuildFailed(format!(
            "could not identify file kind for {}: {e}",
            elf_path.display()
        ))
    })?;

    let mut regions = Vec::new();
    match kind {
        FileKind::Elf32 => {
            let elf = ElfFile32::<Endianness>::parse(&bytes[..])
                .map_err(|e| FbuildError::BuildFailed(format!("ELF32 parse failed: {e}")))?;
            let endian = elf
                .elf_header()
                .endian()
                .map_err(|e| FbuildError::BuildFailed(format!("ELF32 endian probe failed: {e}")))?;
            for ph in elf.elf_program_headers() {
                if ph.p_type(endian) != object::elf::PT_LOAD {
                    continue;
                }
                let start = u64::from(ph.p_vaddr(endian));
                let size = u64::from(ph.p_memsz(endian));
                if size == 0 {
                    continue;
                }
                regions.push(LoadedRegion {
                    start,
                    end: start.saturating_add(size),
                });
            }
        }
        FileKind::Elf64 => {
            let elf = ElfFile64::<Endianness>::parse(&bytes[..])
                .map_err(|e| FbuildError::BuildFailed(format!("ELF64 parse failed: {e}")))?;
            let endian = elf
                .elf_header()
                .endian()
                .map_err(|e| FbuildError::BuildFailed(format!("ELF64 endian probe failed: {e}")))?;
            for ph in elf.elf_program_headers() {
                if ph.p_type(endian) != object::elf::PT_LOAD {
                    continue;
                }
                let start = ph.p_vaddr(endian);
                let size = ph.p_memsz(endian);
                if size == 0 {
                    continue;
                }
                regions.push(LoadedRegion {
                    start,
                    end: start.saturating_add(size),
                });
            }
        }
        other => {
            return Err(FbuildError::BuildFailed(format!(
                "expected ELF, got {other:?} at {}",
                elf_path.display()
            )));
        }
    }
    Ok(regions)
}

/// Sum the bytes the firmware image actually carries (FastLED/fbuild#1456):
/// `sh_size` of every section that is allocated (`SHF_ALLOC`) and has
/// file contents (not `SHT_NOBITS`). Debug info, symbol tables and
/// `.bss`-style sections are excluded. Unlike the attributed-symbol
/// `total_flash`, this comes straight from section headers, so it is
/// independent of which `nm` ran and how the map was attributed.
pub fn read_image_flash_bytes(elf_path: &Path) -> Result<u64> {
    use object::read::elf::{ElfFile32, ElfFile64, FileHeader, SectionHeader};
    use object::{Endianness, FileKind};

    fn sum<Elf: FileHeader<Endian = Endianness>>(
        elf: &object::read::elf::ElfFile<'_, Elf>,
    ) -> Result<u64> {
        let endian = elf
            .elf_header()
            .endian()
            .map_err(|e| FbuildError::BuildFailed(format!("ELF endian probe failed: {e}")))?;
        let mut total = 0u64;
        for sh in elf.elf_section_table().iter() {
            let flags: u64 = sh.sh_flags(endian).into();
            if flags & u64::from(object::elf::SHF_ALLOC) == 0
                || sh.sh_type(endian) == object::elf::SHT_NOBITS
            {
                continue;
            }
            total = total.saturating_add(sh.sh_size(endian).into());
        }
        Ok(total)
    }

    let bytes = std::fs::read(elf_path).map_err(|e| {
        FbuildError::BuildFailed(format!(
            "could not read ELF at {} for image-size probe: {e}",
            elf_path.display()
        ))
    })?;
    let kind = FileKind::parse(&bytes[..]).map_err(|e| {
        FbuildError::BuildFailed(format!(
            "could not identify file kind for {}: {e}",
            elf_path.display()
        ))
    })?;
    match kind {
        FileKind::Elf32 => sum(&ElfFile32::<Endianness>::parse(&bytes[..])
            .map_err(|e| FbuildError::BuildFailed(format!("ELF32 parse failed: {e}")))?),
        FileKind::Elf64 => sum(&ElfFile64::<Endianness>::parse(&bytes[..])
            .map_err(|e| FbuildError::BuildFailed(format!("ELF64 parse failed: {e}")))?),
        other => Err(FbuildError::BuildFailed(format!(
            "expected ELF, got {other:?} at {}",
            elf_path.display()
        ))),
    }
}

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

/// Demangle a list of mangled symbol names via `c++filt`.
///
/// Routes through `fbuild_core::subprocess::run_command_with_stdin`,
/// which uses `running_process::NativeProcess` under the hood. The
/// reader thread spawned by `NativeProcess::start()` drains stdout in
/// background while we feed stdin, avoiding the Windows pipe-buffer
/// deadlock that hits when ~3k mangled symbols saturate the 4-8 KB
/// stdout pipe before we finish writing stdin.
///
/// When c++filt can't decode a name it echoes it back unchanged, which
/// is the desired fallback. Output stays parallel to the input.
pub async fn demangle_batch(mangled: &[String], cppfilt_path: &Path) -> Result<Vec<String>> {
    if mangled.is_empty() {
        return Ok(Vec::new());
    }
    let stdin_data = mangled.join("\n");
    let cppfilt_s = cppfilt_path.to_string_lossy().to_string();
    let args = [cppfilt_s.as_str()];
    // FastLED/fbuild#809: bound the c++filt batch at 60s. Inputs are
    // hundreds of KB; a wedged child would freeze the symbol report.
    let result = run_command_with_stdin(
        &args,
        stdin_data.as_bytes(),
        None,
        None,
        Some(std::time::Duration::from_secs(60)),
    )
    .await
    .map_err(|e| {
        FbuildError::BuildFailed(format!(
            "failed to run c++filt at {}: {e}",
            cppfilt_path.display()
        ))
    })?;
    if !result.success() {
        return Err(FbuildError::BuildFailed(format!(
            "c++filt failed (exit={}): {}",
            result.exit_code, result.stderr
        )));
    }
    let mut demangled: Vec<String> = result.stdout.lines().map(|s| s.to_string()).collect();
    // Pad with the mangled name in case c++filt dropped trailing blanks.
    while demangled.len() < mangled.len() {
        demangled.push(mangled[demangled.len()].clone());
    }
    demangled.truncate(mangled.len());
    Ok(demangled)
}

/// Configuration for `analyze_elf`.
pub struct AnalyzeConfig<'a> {
    pub elf_path: &'a Path,
    pub map_path: Option<&'a Path>,
    pub nm_path: &'a Path,
    pub cppfilt_path: Option<&'a Path>,
    /// Optional objdump used to populate per-symbol forward refs
    /// (`references_to`). When absent, the analyzer skips the
    /// forward-call extraction and leaves `references_to` empty —
    /// existing backref-only consumers don't see a behaviour change.
    /// Wire from `build_info.json::objdump_path` (#428).
    pub objdump_path: Option<&'a Path>,
}

/// The linker map's input ranges and cross-reference table; both empty when
/// there is no readable map.
///
/// Only ranges of the ELF's allocated sections are returned. The map also
/// lists debug and metadata sections, at offsets from 0 that overlap real code
/// when flash starts at 0 (FastLED/fbuild#2613).
fn read_map_attribution(
    map_text: &Option<(&Path, std::io::Result<String>)>,
    elf_path: &Path,
) -> (
    Vec<InputSectionRange>,
    BTreeMap<String, Vec<SymbolReference>>,
) {
    let text = match map_text {
        Some((_, Ok(text))) => text,
        Some((map_path, Err(e))) => {
            tracing::warn!(
                "could not read map file {}: {e}; archive attribution and \
                 referenced_by will be unavailable",
                map_path.display()
            );
            return Default::default();
        }
        None => return Default::default(),
    };
    let ranges = parse_linker_map(text);
    let ranges = match crate::elf_size::read_elf_section_sizes(elf_path) {
        Ok(sections) => {
            let allocated = sections
                .into_iter()
                .filter(|section| section.alloc)
                .map(|section| section.name)
                .collect();
            retain_allocated_ranges(ranges, &allocated)
        }
        Err(e) => {
            tracing::warn!(
                "section probe failed for {} ({e}); archive attribution may name \
                 the wrong object",
                elf_path.display()
            );
            ranges
        }
    };
    (ranges, parse_cref_table(text))
}

/// Run nm + c++filt + map-file parse and return the fully-attributed
/// per-symbol map.
#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "baseline, zackees/ci.yml#229"
)]
pub async fn analyze_elf(cfg: AnalyzeConfig<'_>) -> Result<FineGrainedSymbolMap> {
    use fbuild_core::subprocess::run_command;

    let nm_path_s = cfg.nm_path.to_string_lossy().to_string();
    let elf_s = cfg.elf_path.to_string_lossy().to_string();
    let args = [
        nm_path_s.as_str(),
        "--print-size",
        "--size-sort",
        "--reverse-sort",
        "-S",
        elf_s.as_str(),
    ];
    // FastLED/fbuild#809: bound the symbol-analysis nm at 60s.
    let result = run_command(&args, None, None, Some(std::time::Duration::from_secs(60))).await?;
    if !result.success() {
        return Err(FbuildError::BuildFailed(format!(
            "nm failed: {}",
            result.stderr
        )));
    }

    let map_text = cfg.map_path.map(|p| (p, std::fs::read_to_string(p)));

    // #1456: drop linker-script labels (`_stext`, ...) before anything
    // else sees them. Some `nm` builds synthesise a size for them from
    // the gap to the next symbol, which credits real code to the label
    // and masks the map-derived owners behind it.
    let markers = match &map_text {
        Some((_, Ok(text))) => parse_linker_script_symbols(text),
        _ => Default::default(),
    };
    let nm_rows = strip_linker_markers(parse_nm_output(&result.stdout), &markers);
    // Likewise drop every symbol the ELF itself records as zero-sized
    // (assembly labels): a size on its nm row is nm-version dependent.
    let nm_rows = match read_unsized_symbols(cfg.elf_path) {
        Ok(zero_sized) => strip_unsized_symbols(nm_rows, &zero_sized),
        Err(e) => {
            tracing::warn!(
                "symbol-size probe failed for {} ({e}); nm-synthesised sizes kept",
                cfg.elf_path.display()
            );
            nm_rows
        }
    };
    let mangled: Vec<String> = nm_rows.iter().map(|r| r.3.clone()).collect();

    let demangled = if let Some(cppfilt) = cfg.cppfilt_path {
        match demangle_batch(&mangled, cppfilt).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("c++filt unavailable ({e}); falling back to mangled names");
                mangled.clone()
            }
        }
    } else {
        mangled.clone()
    };

    let (ranges, cref_map) = read_map_attribution(&map_text, cfg.elf_path);

    // Pre-walk the ranges to collect mangled owners for map-derived
    // synthetic symbols (anonymous rodata pools, etc.) and demangle
    // them in the same c++filt batch as the nm names — single
    // subprocess, single threaded-stdin pass.
    let mut nm_covered: BTreeMap<u64, u64> = BTreeMap::new();
    for (addr, size, _, _) in nm_rows.iter() {
        nm_covered.insert(*addr, *size);
    }
    let synth_owners = collect_map_derived_owners(&ranges, &nm_covered);
    let synth_mangled: Vec<String> = synth_owners.iter().map(|row| row.mangled.clone()).collect();
    let synth_demangled = if synth_mangled.is_empty() {
        Vec::new()
    } else if let Some(cppfilt) = cfg.cppfilt_path {
        match demangle_batch(&synth_mangled, cppfilt).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "c++filt unavailable for synthetic owners ({e}); falling back to mangled names"
                );
                synth_mangled.clone()
            }
        }
    } else {
        synth_mangled.clone()
    };

    let mut map = build_fine_grained_map_with_synth(
        elf_s,
        cfg.map_path.map(|p| p.to_string_lossy().to_string()),
        nm_rows,
        demangled,
        ranges,
        &synth_demangled,
        &cref_map,
    );

    // Strip symbols that nm enumerated but that don't actually consume
    // bytes in the final binary — most importantly linker-script
    // boundary markers (`__StackTop`, `__flash_arduino_end`, ...)
    // whose nm-reported "size" is the address gap to the next symbol
    // and can be multiple gigabytes. The PT_LOAD probe is best-effort;
    // when it fails (corrupt ELF, non-ELF input) we leave the map
    // unfiltered rather than poisoning the report with an error.
    match read_pt_load_regions(cfg.elf_path) {
        Ok(regions) if !regions.is_empty() => map.retain_loaded_symbols(&regions),
        Ok(_) => {
            tracing::warn!(
                "no PT_LOAD segments found in {}; emitting unfiltered symbol report",
                cfg.elf_path.display()
            );
        }
        Err(e) => {
            tracing::warn!(
                "PT_LOAD probe failed for {} ({e}); emitting unfiltered symbol report",
                cfg.elf_path.display()
            );
        }
    }

    match read_image_flash_bytes(cfg.elf_path) {
        Ok(bytes) => map.image_flash = Some(bytes),
        Err(e) => tracing::warn!(
            "image-size probe failed for {} ({e}); image_flash will be null",
            cfg.elf_path.display()
        ),
    }

    use fbuild_core::symbol_analysis::{AnalysisPass, AnalysisStatus};
    map.reference_analysis.object_references = match &map_text {
        Some((_, Ok(text))) if text.contains("Cross Reference Table") => AnalysisPass {
            status: AnalysisStatus::Analyzed,
            tool: None,
            reason: None,
        },
        Some((_, Ok(_))) => AnalysisPass {
            reason: Some("Linker map has no Cross Reference Table.".into()),
            ..Default::default()
        },
        Some((_, Err(e))) => AnalysisPass {
            status: AnalysisStatus::Error,
            reason: Some(e.to_string()),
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
    if let Some(objdump_path) = cfg.objdump_path {
        match run_objdump_and_attribute(objdump_path, cfg.elf_path, &mut map, arm).await {
            Ok(_) => map.reference_analysis.disassembly.status = AnalysisStatus::Analyzed,
            Err(e) => {
                map.reference_analysis.disassembly.status = AnalysisStatus::Error;
                map.reference_analysis.disassembly.reason = Some(e.to_string());
                tracing::warn!("objdump reference extraction failed: {e}");
            }
        }
    } else {
        map.reference_analysis.disassembly.reason = Some("No objdump tool available.".into());
    }
    reference_analysis::static_edges(&mut map, cfg.elf_path, arm);
    reference_analysis::finalize(&mut map);

    Ok(map)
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

/// Format a fine-grained per-symbol map as a human-readable text report
/// suitable for streaming to a terminal or stashing in a log artifact.
/// Shows the top `top_n` Flash symbols and top `top_n` Ram symbols with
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
    lines.push(format!(
        "Flash: {} B across {} sized symbols",
        map.total_flash,
        map.symbols
            .iter()
            .filter(|s| s.region == fbuild_core::MemoryRegion::Flash)
            .count()
    ));
    lines.push(format!(
        "RAM:   {} B across {} sized symbols",
        map.total_ram,
        map.symbols
            .iter()
            .filter(|s| s.region == fbuild_core::MemoryRegion::Ram)
            .count()
    ));
    lines.push(String::new());

    fn emit_region_block(
        lines: &mut Vec<String>,
        map: &FineGrainedSymbolMap,
        region: fbuild_core::MemoryRegion,
        top_n: usize,
        title: &str,
    ) {
        let mut syms: Vec<_> = map.symbols.iter().filter(|s| s.region == region).collect();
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
            let mut name = s.demangled.clone();
            if name.len() > 100 {
                name.truncate(97);
                name.push_str("...");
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

    emit_region_block(
        &mut lines,
        map,
        fbuild_core::MemoryRegion::Flash,
        top_n,
        "FLASH",
    );
    emit_region_block(
        &mut lines,
        map,
        fbuild_core::MemoryRegion::Ram,
        top_n,
        "RAM",
    );

    // Per-archive roll-ups (flash only — biggest leverage for bloat).
    let mut by_archive: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for s in &map.symbols {
        if s.region != fbuild_core::MemoryRegion::Flash {
            continue;
        }
        let key = s.archive.clone().unwrap_or_else(|| "(unattributed)".into());
        *by_archive.entry(key).or_insert(0) += s.size;
    }
    let mut rows: Vec<(String, u64)> = by_archive.into_iter().collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.1));
    lines.push("--- Flash bytes by archive ---".to_string());
    lines.push(format!("{:>10}  ARCHIVE", "BYTES"));
    for (archive, bytes) in rows.into_iter().take(top_n) {
        lines.push(format!("{:>10}  {archive}", bytes));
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
    // 1. build_info.json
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
    for bi in build_info_candidates {
        if let Some(elf) = elf_from_build_info(&bi) {
            if elf.exists() {
                return Some(elf);
            }
        }
    }
    // 2. .fbuild and 3. .pio output trees
    let fbuild_tree = format!(
        "{}/{}",
        fbuild_paths::FBUILD_DIR_NAME,
        fbuild_paths::BUILD_DIR_NAME
    );
    for relative in [fbuild_tree.as_str(), ".pio/build"] {
        let root = project_dir.join(relative);
        if root.exists() {
            if let Some(elf) = newest_elf_under(&root) {
                return Some(elf);
            }
        }
    }
    // 4. directly under project_dir
    newest_elf_under(project_dir)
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
fn elf_from_build_info(path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let mut prog_paths: Vec<&str> = Vec::new();
    if let Some(s) = v.get("prog_path").and_then(|x| x.as_str()) {
        prog_paths.push(s);
    }
    if let Some(obj) = v.as_object() {
        for (_, inner) in obj.iter() {
            if let Some(s) = inner.get("prog_path").and_then(|x| x.as_str()) {
                if !prog_paths.contains(&s) {
                    prog_paths.push(s);
                }
            }
        }
    }
    prog_paths
        .into_iter()
        .find_map(|prog| elf_for_prog_path(Path::new(prog)))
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
    if s.len() <= max {
        s.to_string()
    } else if max <= 3 {
        ".".repeat(max)
    } else {
        let mut t = s[..max - 3].to_string();
        t.push_str("...");
        t
    }
}
