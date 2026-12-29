//! Human-readable reference evidence for a finished report (FastLED/fbuild#2675).
//!
//! `reference_analysis.roots`, `.unexplained`, `.limitations` and the pass
//! statuses existed only in `report.json`, so an empty "callers" list looked
//! like "nobody calls this". This module measures how much of the graph the
//! passes could actually explain, and renders one block that says so in
//! `report.md`, in `fbuild bloat lookup` and as a `.dot` graph label.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use super::graph::TuIndex;
use super::{
    AnalysisPass, AnalysisStatus, FineGrainedSymbolMap, ReferenceAnalysis, SymbolIdentity,
};

/// One reference pass, with the reason it produced no evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassEvidence {
    /// `disassembly`, `static_data` or `object_references`.
    pub name: String,
    pub status: AnalysisStatus,
    /// The tool that produced the evidence, when the pass ran (`objdump`,
    /// `readelf`).
    pub tool: Option<String>,
    /// Why the pass did not analyze the image (the linker's own explanation).
    /// `None` when the pass ran.
    pub reason: Option<String>,
}

impl PassEvidence {
    fn of(name: &str, pass: &AnalysisPass) -> Self {
        Self {
            name: name.to_string(),
            status: pass.status.clone(),
            tool: pass.tool.clone(),
            reason: pass.reason.clone(),
        }
    }

    /// `analyzed`, `unavailable` or `error`, plus the reason when there is one.
    #[must_use]
    pub fn describe(&self) -> String {
        let status = match self.status {
            AnalysisStatus::Analyzed => "analyzed",
            AnalysisStatus::Unavailable => "unavailable",
            AnalysisStatus::Error => "error",
        };
        match (&self.tool, &self.reason) {
            (Some(tool), _) => format!("{status} ({tool})"),
            (None, Some(reason)) => format!("{status} ({reason})"),
            (None, None) => status.to_string(),
        }
    }
}

/// What the reference passes measured, in the units a reader compares against
/// the report's own byte counts.
///
/// `rows_bytes` is the bytes the report's rows cover (aliases and nested rows
/// count once), not the size of the image: a report can attribute less than it
/// prints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferenceEvidence {
    pub passes: Vec<PassEvidence>,
    pub roots: usize,
    pub edges: usize,
    pub unresolved: usize,
    pub unexplained_symbols: usize,
    pub unexplained_bytes: u64,
    pub rows_bytes: u64,
    pub reachable_bytes: u64,
    pub limitations: Vec<String>,
}

impl ReferenceEvidence {
    /// Walk the reference edges once: every pass status, the retention roots,
    /// the symbols nothing explains, and the bytes a root can reach.
    #[must_use]
    pub fn measure(map: &FineGrainedSymbolMap) -> Self {
        Self::measure_with_index(map, &TuIndex::build(map))
    }

    /// Same as [`ReferenceEvidence::measure`] for a caller that already built
    /// the index (the graph renderers do), so one report builds it once.
    #[must_use]
    pub fn measure_with_index(map: &FineGrainedSymbolMap, index: &TuIndex<'_>) -> Self {
        let analysis: &ReferenceAnalysis = &map.reference_analysis;
        let mut reachable: BTreeSet<SymbolIdentity> = BTreeSet::new();
        let mut frontier: Vec<SymbolIdentity> = analysis
            .roots
            .iter()
            .map(|root| root.symbol.clone())
            .collect();
        while let Some(identity) = frontier.pop() {
            if !reachable.insert(identity.clone()) {
                continue;
            }
            for edge in index.outgoing(&identity) {
                if !reachable.contains(&edge.target) {
                    frontier.push(edge.target.clone());
                }
            }
        }
        let reachable_symbols: Vec<_> = reachable
            .iter()
            .filter_map(|identity| index.symbol(identity))
            .collect();
        let unexplained_symbols: Vec<_> = analysis
            .unexplained
            .iter()
            .filter_map(|identity| index.symbol(identity))
            .collect();
        Self {
            passes: vec![
                PassEvidence::of("disassembly", &analysis.disassembly),
                PassEvidence::of("static_data", &analysis.static_data),
                PassEvidence::of("object_references", &analysis.object_references),
            ],
            roots: analysis.roots.len(),
            edges: analysis.edges.len(),
            unresolved: analysis.unresolved.len(),
            unexplained_symbols: unexplained_symbols.len(),
            unexplained_bytes: bytes_of(unexplained_symbols.iter().copied()),
            rows_bytes: bytes_of(map.symbols.iter()),
            reachable_bytes: bytes_of(reachable_symbols.iter().copied()),
            limitations: analysis.limitations.clone(),
        }
    }

    /// How many of the three passes produced evidence.
    #[must_use]
    pub fn analyzed_passes(&self) -> usize {
        self.passes
            .iter()
            .filter(|pass| pass.status == AnalysisStatus::Analyzed)
            .count()
    }

    /// Whether any pass resolved an edge, i.e. whether an empty caller list
    /// means anything at all.
    #[must_use]
    pub fn has_edge_evidence(&self) -> bool {
        self.passes.iter().any(|pass| {
            pass.status == AnalysisStatus::Analyzed
                && (pass.name == "disassembly" || pass.name == "static_data")
        })
    }

    /// Share of the report's own bytes reachable from a retention root.
    /// `None` when the report attributes no bytes, so nothing can be a share.
    #[must_use]
    pub fn reachable_percent(&self) -> Option<f64> {
        if self.rows_bytes == 0 {
            return None;
        }
        Some(100.0 * self.reachable_bytes as f64 / self.rows_bytes as f64)
    }

    /// One line a reader can paste, used by `lookup` and the `.dot` label.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let reachable = match self.reachable_percent() {
            Some(percent) => format!(
                "{percent:.1}% of {} B rows reachable from a root",
                self.rows_bytes
            ),
            None => "no attributed bytes".to_string(),
        };
        format!(
            "{}/{} reference passes analyzed; {} roots; {} unexplained symbols ({} B); {}",
            self.analyzed_passes(),
            self.passes.len(),
            self.roots,
            self.unexplained_symbols,
            self.unexplained_bytes,
            reachable
        )
    }

    /// The same section as plain terminal lines, so the report a person reads
    /// on the command line and `report.md` never disagree.
    #[must_use]
    pub fn text(&self) -> Vec<String> {
        let mut lines = vec!["--- Reference evidence ---".to_string()];
        if !self.has_edge_evidence() {
            lines.push(
                "NO reference pass analyzed this image: an empty caller list below is missing "
                    .to_string()
                    + "evidence, not evidence of dead code.",
            );
        }
        lines.push(format!(
            "passes: {}",
            self.passes
                .iter()
                .map(|pass| format!("{} {}", pass.name, pass.describe()))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
        lines.push(format!("retention roots: {}", self.roots));
        lines.push(format!("resolved edges: {}", self.edges));
        if self.unresolved > 0 {
            lines.push(format!(
                "unresolved references: {} (no row at that address)",
                self.unresolved
            ));
        }
        lines.push(format!(
            "unexplained symbols: {} ({}) of {} B in rows",
            self.unexplained_symbols,
            format_bytes(self.unexplained_bytes),
            self.rows_bytes
        ));
        match self.reachable_percent() {
            Some(percent) => lines.push(format!(
                "reachable from a root: {percent:.1}% ({})",
                format_bytes(self.reachable_bytes)
            )),
            None => lines.push("reachable from a root: unknown (no rows)".to_string()),
        }
        for limitation in &self.limitations {
            lines.push(format!("limitation: {limitation}"));
        }
        lines
    }

    /// The `## Reference evidence` section of `report.md`.
    #[must_use]
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Reference evidence");
        let _ = writeln!(out);
        if !self.has_edge_evidence() {
            let _ = writeln!(
                out,
                "**No reference pass analyzed this image.** An empty caller or \
                 callee list below is missing evidence, not evidence of dead code."
            );
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "| Pass | Status |");
        let _ = writeln!(out, "|---|---|");
        for pass in &self.passes {
            let _ = writeln!(out, "| {} | {} |", pass.name, pass.describe());
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "- **Retention roots**: {}", self.roots);
        let _ = writeln!(out, "- **Resolved edges**: {}", self.edges);
        if self.unresolved > 0 {
            let _ = writeln!(
                out,
                "- **Unresolved references**: {} (no row at that address)",
                self.unresolved
            );
        }
        let _ = writeln!(
            out,
            "- **Unexplained symbols**: {} ({}) of {} B in rows",
            self.unexplained_symbols,
            format_bytes(self.unexplained_bytes),
            self.rows_bytes
        );
        match self.reachable_percent() {
            Some(percent) => {
                let _ = writeln!(
                    out,
                    "- **Reachable from a root**: {percent:.1}% ({})",
                    format_bytes(self.reachable_bytes)
                );
            }
            None => {
                let _ = writeln!(out, "- **Reachable from a root**: unknown (no rows)");
            }
        }
        if !self.limitations.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "Known limitations of the reference passes:");
            let _ = writeln!(out);
            for limitation in &self.limitations {
                let _ = writeln!(out, "- {limitation}");
            }
        }
        out
    }
}

/// Bytes the rows cover; aliases and nested rows count once.
fn bytes_of<'a>(symbols: impl Iterator<Item = &'a super::FineGrainedSymbol>) -> u64 {
    super::rollup::distinct_bytes(symbols)
        .into_iter()
        .map(|(_, bytes)| bytes)
        .sum()
}

/// `1.2 KB` past a kilobyte, plain bytes below it.
fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    format!("{:.1} KB", bytes as f64 / 1024.0)
}

#[cfg(test)]
#[path = "evidence_tests.rs"]
mod tests;
