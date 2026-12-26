//! `fbuild build --symbol-analysis`: the report of the ELF a build has just
//! linked, from the same analyzer as `fbuild symbols` (FastLED/fbuild#2671).

use std::path::Path;

use fbuild_core::symbol_analysis::FineGrainedSymbolMap;
use fbuild_core::{FbuildError, Result};

use super::{AnalyzeConfig, analyze_elf, default_map_path, elf_image};
use crate::build_info::derive_gcc_tool_path;

/// Analyze `elf_path` with the linker map beside it. `size_path` is the
/// toolchain's `size`; the other tools are its siblings.
pub async fn analyze_linked_elf(elf_path: &Path, size_path: &Path) -> Result<FineGrainedSymbolMap> {
    let sibling = |name| Some(derive_gcc_tool_path(size_path, name)).filter(|tool| tool.exists());
    let (cppfilt, objdump) = (sibling("c++filt"), sibling("objdump"));
    let map_path = default_map_path(elf_path);
    let mut report = analyze_elf(AnalyzeConfig {
        elf_path,
        map_path: map_path.as_deref(),
        nm_path: None,
        cppfilt_path: cppfilt.as_deref(),
        objdump_path: objdump.as_deref(),
    })
    .await
    .map_err(|e| FbuildError::BuildFailed(format!("symbol analysis failed: {e}")))?;
    if map_path.is_none() {
        let warning = "the link left no map: archive and object names are unavailable";
        report.warnings.push(warning.into());
    }
    Ok(report)
}

/// Names of the ELF's defined symbols that have a size.
pub fn linked_symbol_names(elf_path: &Path) -> Result<Vec<String>> {
    let image = elf_image::ElfImage::read(elf_path)?;
    Ok(image.symbols.into_iter().map(|row| row.3).collect())
}
