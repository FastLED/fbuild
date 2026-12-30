//! `fbuild bloat diff <a> <b>` — per-symbol delta between two bloat
//! reports.
//!
//! Each input may be a `report.json` written by `fbuild symbols --json`,
//! an ELF, or a project directory — the same resolution as `fbuild bloat`
//! (FastLED/fbuild#2654, phase 4 of #434, issue #440).
//!
//! Symbol identity is `(demangled, archive, object)`, so two symbols that
//! share a fully-qualified name in different archives stay distinct. Every
//! row is categorised `added` / `removed` / `grew` / `shrunk`; a row whose
//! size did not change is not listed at all.

use std::collections::BTreeMap;
use std::path::Path;

use fbuild_build::symbol_analyzer::{
    AnalyzeConfig, analyze_elf, discover_elf_in_project_for_environment,
};
use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap};
use fbuild_core::{FbuildError, MemoryRegion, Result};
use serde::{Deserialize, Serialize};

use crate::output;

use super::map_source::MapSource;
use super::symbols_cmd::resolve_tool_paths_public;

/// What happened to one symbol between the two reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeltaKind {
    /// Only in B.
    Added,
    /// Only in A.
    Removed,
    /// In both, and larger in B.
    Grew,
    /// In both, and smaller in B.
    Shrunk,
}

impl std::fmt::Display for DeltaKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            DeltaKind::Added => "added",
            DeltaKind::Removed => "removed",
            DeltaKind::Grew => "grew",
            DeltaKind::Shrunk => "shrunk",
        };
        f.write_str(name)
    }
}

/// One row of the per-symbol delta.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolDelta {
    /// `added` / `removed` / `grew` / `shrunk`, so a JSON consumer can
    /// filter without recomputing the diff.
    pub kind: DeltaKind,
    /// The symbol's readable name (== mangled for C symbols).
    pub demangled: String,
    /// Source archive label, when the report had one.
    pub archive: Option<String>,
    /// Object file member inside the archive, when the report had one.
    pub object: Option<String>,
    /// The region the row counts in, taken from the report that still has
    /// the row (B for added/grew, A for removed/shrunk).
    pub region: MemoryRegion,
    /// Size in A. `None` for an added symbol.
    pub size_a: Option<u64>,
    /// Size in B. `None` for a removed symbol.
    pub size_b: Option<u64>,
    /// `size_b - size_a`: positive for grew/added, negative for
    /// shrunk/removed.
    pub delta: i64,
}

/// The whole comparison, as written by `fbuild bloat diff --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffReport {
    /// The inputs as the user passed them.
    pub input_a: String,
    pub input_b: String,
    /// Physical image bytes in each report (ELF section headers).
    pub image_flash_a: Option<u64>,
    pub image_flash_b: Option<u64>,
    /// Static RAM in each report (ELF section headers).
    pub static_ram_a: Option<u64>,
    pub static_ram_b: Option<u64>,
    /// Signed sum over the `flash` deltas.
    pub net_flash: i64,
    /// Signed sum over the `ram` deltas.
    pub net_ram: i64,
    /// Row counts per category.
    pub added: usize,
    pub removed: usize,
    pub grew: usize,
    pub shrunk: usize,
    /// Every changed row, largest absolute change first.
    pub deltas: Vec<SymbolDelta>,
}

/// Symbol identity: two rows with the same name in different archives are
/// different symbols.
type Identity = (String, Option<String>, Option<String>);

fn identity_of(symbol: &FineGrainedSymbol) -> Identity {
    (
        symbol.demangled.clone(),
        symbol.archive.clone(),
        symbol.object.clone(),
    )
}

fn delta_of(
    kind: DeltaKind,
    symbol: &FineGrainedSymbol,
    size_a: Option<u64>,
    size_b: Option<u64>,
) -> SymbolDelta {
    SymbolDelta {
        kind,
        demangled: symbol.demangled.clone(),
        archive: symbol.archive.clone(),
        object: symbol.object.clone(),
        region: symbol.region,
        size_a,
        size_b,
        delta: size_b.unwrap_or_default() as i64 - size_a.unwrap_or_default() as i64,
    }
}

/// Compare two reports by `(demangled, archive, object)`.
///
/// Pure: the caller owns input resolution, so the comparison is testable
/// without an ELF or a toolchain.
pub fn compute_diff(
    input_a: &str,
    input_b: &str,
    a: &FineGrainedSymbolMap,
    b: &FineGrainedSymbolMap,
) -> DiffReport {
    let mut left: BTreeMap<Identity, &FineGrainedSymbol> = BTreeMap::new();
    for symbol in &a.symbols {
        left.insert(identity_of(symbol), symbol);
    }
    let mut right: BTreeMap<Identity, &FineGrainedSymbol> = BTreeMap::new();
    for symbol in &b.symbols {
        right.insert(identity_of(symbol), symbol);
    }

    let mut deltas: Vec<SymbolDelta> = Vec::new();
    for (identity, symbol_a) in &left {
        match right.get(identity) {
            None => deltas.push(delta_of(
                DeltaKind::Removed,
                symbol_a,
                Some(symbol_a.size),
                None,
            )),
            Some(symbol_b) if symbol_b.size > symbol_a.size => deltas.push(delta_of(
                DeltaKind::Grew,
                symbol_b,
                Some(symbol_a.size),
                Some(symbol_b.size),
            )),
            Some(symbol_b) if symbol_b.size < symbol_a.size => deltas.push(delta_of(
                DeltaKind::Shrunk,
                symbol_b,
                Some(symbol_a.size),
                Some(symbol_b.size),
            )),
            Some(_) => {}
        }
    }
    for (identity, symbol_b) in &right {
        if !left.contains_key(identity) {
            deltas.push(delta_of(
                DeltaKind::Added,
                symbol_b,
                None,
                Some(symbol_b.size),
            ));
        }
    }

    // Largest absolute change first, then a stable name order so two runs
    // print the same table.
    deltas.sort_by(|x, y| {
        y.delta
            .abs()
            .cmp(&x.delta.abs())
            .then_with(|| x.demangled.cmp(&y.demangled))
    });

    let count = |kind: DeltaKind| deltas.iter().filter(|d| d.kind == kind).count();
    let net = |region: MemoryRegion| -> i64 {
        deltas
            .iter()
            .filter(|d| d.region == region)
            .map(|d| d.delta)
            .sum()
    };

    DiffReport {
        input_a: input_a.to_string(),
        input_b: input_b.to_string(),
        image_flash_a: a.image_flash,
        image_flash_b: b.image_flash,
        static_ram_a: a.static_ram,
        static_ram_b: b.static_ram,
        net_flash: net(MemoryRegion::Flash),
        net_ram: net(MemoryRegion::Ram),
        added: count(DeltaKind::Added),
        removed: count(DeltaKind::Removed),
        grew: count(DeltaKind::Grew),
        shrunk: count(DeltaKind::Shrunk),
        deltas,
    }
}

/// `46080 B -> 47104 B (+1024 B)`; `?` when the report could not measure it.
fn measured(a: Option<u64>, b: Option<u64>) -> String {
    match (a, b) {
        (Some(a), Some(b)) => format!("{} B -> {} B ({} B)", a, b, b as i64 - a as i64),
        _ => "(not measured)".to_string(),
    }
}

/// The text report: a header, the category counts, then the top rows.
pub fn format_diff_report(report: &DiffReport, top: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "=== Bloat diff: {} vs {} ===",
        report.input_a, report.input_b
    ));
    lines.push(format!(
        "Image flash: {}",
        measured(report.image_flash_a, report.image_flash_b)
    ));
    lines.push(format!(
        "Static RAM:  {}",
        measured(report.static_ram_a, report.static_ram_b)
    ));
    lines.push(format!(
        "Symbols: +{} added, -{} removed, {} grew, {} shrunk",
        report.added, report.removed, report.grew, report.shrunk
    ));
    lines.push(format!(
        "Net over attributed rows: flash {:+} B, ram {:+} B",
        report.net_flash, report.net_ram
    ));
    if report.deltas.is_empty() {
        lines.push("No symbol changed.".to_string());
        return lines.join("\n");
    }
    lines.push(String::new());
    lines.push(format!("{:<22} {:>10} {:>10}", "CHANGE", "BYTES", "SYMBOL"));
    for delta in report.deltas.iter().take(top) {
        let size = match (delta.size_a, delta.size_b) {
            (Some(a), Some(b)) => format!("{a}->{b}"),
            (None, Some(b)) => format!("new {b}"),
            (Some(a), None) => format!("gone {a}"),
            (None, None) => "?".to_string(),
        };
        lines.push(format!(
            "{:<22} {:+10} {:>10}",
            format!("{} {}", delta.kind, size),
            delta.delta,
            delta.demangled
        ));
    }
    if report.deltas.len() > top {
        lines.push(format!(
            "... {} more row(s); raise --top or read --json",
            report.deltas.len() - top
        ));
    }
    lines.join("\n")
}

/// Load one side: a `report.json` is read straight back, anything else is
/// analyzed exactly like `fbuild bloat` would analyze it.
async fn load_report(
    input: &str,
    environment: Option<&str>,
    nm: Option<&str>,
    cppfilt: Option<&str>,
    build_info: Option<&str>,
) -> Result<FineGrainedSymbolMap> {
    let path = Path::new(input);
    let metadata = fbuild_core::fs::metadata(path)
        .await
        .map_err(|e| FbuildError::BuildFailed(format!("input not found: {input} ({e})")))?;

    if metadata.is_file() && input.ends_with(".json") {
        let bytes = fbuild_core::fs::read(path).await.map_err(|e| {
            FbuildError::Io(std::io::Error::new(e.kind(), format!("read {input}: {e}")))
        })?;
        return serde_json::from_slice(&bytes)
            .map_err(|e| FbuildError::BuildFailed(format!("{input} is not a bloat report: {e}")));
    }

    let discovered = if metadata.is_dir() {
        discover_elf_in_project_for_environment(path, environment)
    } else {
        None
    };
    let elf: &Path = match &discovered {
        Some(found) => found.as_path(),
        None => path,
    };
    if metadata.is_dir() && discovered.is_none() {
        return Err(FbuildError::BuildFailed(format!(
            "no ELF found under {input}; pass firmware.elf or a report.json"
        )));
    }

    let (nm_path, cppfilt_path, objdump_path) =
        resolve_tool_paths_public(elf, nm, cppfilt, build_info).await?;
    let map = MapSource::default().resolve(elf);
    let cfg = AnalyzeConfig {
        elf_path: elf,
        map_path: map.as_deref(),
        nm_path: nm_path.as_deref(),
        cppfilt_path: cppfilt_path.as_deref(),
        objdump_path: objdump_path.as_deref(),
    };
    analyze_elf(cfg).await
}

/// CLI entry point.
#[allow(clippy::too_many_arguments)]
pub async fn run_bloat_diff(
    input_a: String,
    input_b: String,
    environment: Option<String>,
    nm: Option<String>,
    cppfilt: Option<String>,
    build_info: Option<String>,
    top: usize,
    json: Option<String>,
) -> Result<()> {
    let a = load_report(
        &input_a,
        environment.as_deref(),
        nm.as_deref(),
        cppfilt.as_deref(),
        build_info.as_deref(),
    )
    .await?;
    let b = load_report(
        &input_b,
        environment.as_deref(),
        nm.as_deref(),
        cppfilt.as_deref(),
        build_info.as_deref(),
    )
    .await?;

    let report = compute_diff(&input_a, &input_b, &a, &b);

    if let Some(json_path) = json {
        let body = serde_json::to_string_pretty(&report)
            .map_err(|e| FbuildError::Other(format!("json serialize: {e}")))?;
        fbuild_core::fs::write_atomic(&json_path, body)
            .await
            .map_err(|e| {
                FbuildError::Io(std::io::Error::new(
                    e.kind(),
                    format!("write {json_path}: {e}"),
                ))
            })?;
        output::result(format!(
            "Wrote {} delta row(s) to {} (flash {:+} B, ram {:+} B)",
            report.deltas.len(),
            json_path,
            report.net_flash,
            report.net_ram
        ));
        return Ok(());
    }

    output::result(format_diff_report(&report, top));
    Ok(())
}

#[cfg(test)]
#[path = "bloat_diff_tests.rs"]
mod bloat_diff_tests;
