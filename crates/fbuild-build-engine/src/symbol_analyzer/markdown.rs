//! Markdown / sidecar-graph rendering for
//! [`crate::symbol_analyzer`]. Split out of `mod.rs` to keep both
//! files under the 1000-LOC CI gate; the public surface
//! (`format_markdown_report`, `format_markdown_report_with_graphs`,
//! `write_sidecar_dot_files`, `MarkdownGraphOptions`,
//! `SidecarOptions`) is re-exported from the parent module for
//! back-compat.

use std::fmt::Write as _;
use std::path::Path;

use fbuild_core::symbol_analysis::graph::{Direction, rank_callees_dual, rank_callers_dual};
use fbuild_core::symbol_analysis::{
    BackrefGraph, FineGrainedSymbolMap, GraphConfig, ReferenceEvidence, Rollups, TuIndex, rollup,
    sanitize_filename,
};
use fbuild_core::{FbuildError, Result};

/// Knobs controlling whether `format_markdown_report` embeds inline
/// Graphviz `.dot` blocks for the top symbols and how the walker
/// behaves while building them. `enabled = false` reproduces the
/// pre-#463 markdown shape byte-for-byte.
#[derive(Debug, Clone)]
pub struct MarkdownGraphOptions {
    /// Embed `.dot` fenced blocks under `<details>` summaries for
    /// the top symbols.
    pub enabled: bool,
    /// How many top symbols (by flash bytes) get an embedded graph.
    /// Capped further by the report's own `top_n`.
    pub graph_top: usize,
    /// Walker / rendering configuration for each embedded graph.
    pub config: GraphConfig,
}

impl Default for MarkdownGraphOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            graph_top: 10,
            config: GraphConfig::default(),
        }
    }
}

/// Format the same fine-grained map as Markdown — same content as
/// `format_text_report` but with real table syntax + headers so it
/// renders nicely in GitHub / VS Code / any MD viewer. Designed to
/// be saved as `report.md` alongside `report.json` so humans and
/// scripts can consume the same analysis without diverging.
///
/// Pre-existing surface; defers to
/// [`format_markdown_report_with_graphs`] with graphs disabled. Kept
/// for legacy callers that don't (yet) want the embedded-graph view.
pub fn format_markdown_report(map: &FineGrainedSymbolMap, top_n: usize) -> String {
    format_markdown_report_with_graphs(
        map,
        top_n,
        &MarkdownGraphOptions {
            enabled: false,
            graph_top: 0,
            config: GraphConfig::default(),
        },
    )
}

/// Same as [`format_markdown_report`] but optionally embeds inline
/// Graphviz `.dot` blocks under each top-N symbol entry (fbuild #463).
/// AI-friendly: a single self-contained `report.md` answers "what
/// pulls in X?" without forcing the agent to fetch a sidecar file.
pub fn format_markdown_report_with_graphs(
    map: &FineGrainedSymbolMap,
    top_n: usize,
    graph_opts: &MarkdownGraphOptions,
) -> String {
    let mut out = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(out, "# Symbol analysis: `{}`", map.elf_path);
    let _ = writeln!(out);
    if let Some(ref m) = map.map_path {
        let _ = writeln!(out, "- **Map file**: `{m}`");
    }
    if let Some(source) = &map.symbol_source {
        let _ = writeln!(out, "- **Symbols from**: `{source}`");
    }
    if super::lacks_cross_reference_table(map) {
        let _ = writeln!(out, "- {}", super::NO_CREF_TABLE_NOTICE);
    }
    for warning in &map.warnings {
        let _ = writeln!(out, "- **WARNING**: {warning}");
    }
    let _ = writeln!(out, "- {}", super::flash_summary(map));
    let _ = writeln!(out, "- {}", super::ram_summary(map));
    if let Some(line) = super::nvm_summary(map) {
        let _ = writeln!(out, "- {line}");
    }
    let _ = writeln!(out);
    if !map.output_sections.is_empty() {
        let _ = writeln!(out, "## Image sections");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Section | Layout | Bytes | Attributed | Padding | Unattributed |"
        );
        let _ = writeln!(out, "|---|---|---:|---:|---:|---:|");
        let mut sections: Vec<_> = map.output_sections.iter().collect();
        sections.sort_by(|a, b| (b.size, &a.name).cmp(&(a.size, &b.name)));
        for section in sections {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                section.name,
                super::layout_label(section),
                section.size,
                section.attributed,
                section.fill_bytes,
                section.unattributed
            );
        }
        let _ = writeln!(out);
    }

    fn emit_md_table(
        out: &mut String,
        map: &FineGrainedSymbolMap,
        wanted: fn(&fbuild_core::symbol_analysis::FineGrainedSymbol) -> bool,
        top_n: usize,
        title: &str,
    ) {
        use std::fmt::Write as _;
        let mut syms: Vec<_> = map.symbols.iter().filter(|s| wanted(s)).collect();
        syms.sort_by_key(|symbol| std::cmp::Reverse(symbol.size));
        let _ = writeln!(
            out,
            "## Top {} {} symbols",
            top_n.min(syms.len()),
            title.to_lowercase()
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Bytes | Archive | Object | Section | Source | Referenced by | Symbol |"
        );
        let _ = writeln!(out, "|---:|---|---|---|---|---|---|");
        for s in syms.into_iter().take(top_n) {
            let archive = s.archive.as_deref().unwrap_or("(none)");
            let object = s.object.as_deref().unwrap_or("-");
            let sect = s.output_section.as_deref().unwrap_or("-");
            // Pipe-escape the demangled name so it doesn't break MD
            // table parsing (rare but possible with operator overloads).
            let name = s.demangled.replace('|', "\\|");
            let refs = format_referenced_by(&s.referenced_by, 3);
            // `nm` may print more than one name for these bytes; the row is
            // the canonical one (FastLED/fbuild#2683).
            let suffix = alias_suffix(s);
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | `{}`{} |",
                s.size, archive, object, sect, s.source, refs, name, suffix
            );
        }
        let _ = writeln!(out);
    }

    // What the reference passes could and could not explain, in the report a
    // person reads: an empty caller list must not read as dead code
    // (FastLED/fbuild#2675).
    out.push_str(&ReferenceEvidence::measure(map).markdown());
    let _ = writeln!(out);

    emit_md_table(&mut out, map, |s| s.in_image, top_n, "FLASH");
    emit_md_table(&mut out, map, |s| s.in_ram, top_n, "RAM");

    if graph_opts.enabled && graph_opts.graph_top > 0 {
        emit_backref_graph_section(&mut out, map, top_n, graph_opts);
    }

    let _ = writeln!(out, "## Bytes by archive");
    let _ = writeln!(out);
    let _ = writeln!(out, "| Flash | RAM | Archive |");
    let _ = writeln!(out, "|---:|---:|---|");
    for row in rollup::table(&Rollups::of(map).by_archive, top_n) {
        let _ = writeln!(out, "| {} | {} | {} |", row.flash, row.ram, row.name);
    }

    out
}

/// Render embedded back-reference graphs for the top symbols
/// directly into the markdown body. Each entry lives under a
/// `<details>` so a long top-10 doesn't crowd the report's eye-line
/// for users who only want the table.
fn emit_backref_graph_section(
    out: &mut String,
    map: &FineGrainedSymbolMap,
    top_n: usize,
    graph_opts: &MarkdownGraphOptions,
) {
    use std::fmt::Write as _;
    let mut syms: Vec<_> = map.symbols.iter().collect();
    syms.sort_by_key(|symbol| std::cmp::Reverse(symbol.size));
    let limit = graph_opts.graph_top.min(top_n).min(syms.len());
    if limit == 0 {
        return;
    }
    let _ = writeln!(
        out,
        "## Top {limit} symbol graphs\n\n\
         For each symbol below: a bidirectional `dot` block with incoming \
         and outgoing references. Typed analysis distinguishes instruction \
         references, static pointers and fragment ownership using exact \
         addresses. Legacy reports retain their caller/callee tables. \
         An instruction reference does not necessarily represent a call."
    );
    let _ = writeln!(out);
    let index = TuIndex::build(map);
    // Per-symbol section: use a bidirectional config so the graph
    // surfaces both axes when forward data is available. If
    // references_to is empty on every row (older fbuild build with no
    // objdump in the chain), the bidirectional walker degenerates
    // gracefully into the same picture the backref-only config would
    // have rendered.
    let mut bidir_cfg = graph_opts.config.clone();
    bidir_cfg.direction = Direction::Bidirectional;
    for (rank, s) in syms.iter().take(limit).enumerate() {
        let archive = s.archive.as_deref().unwrap_or("(none)");
        let object = s.object.as_deref().unwrap_or("-");
        let sect = s.output_section.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "### #{} `{}` — {} B",
            rank + 1,
            s.demangled.replace('|', "\\|"),
            s.size
        );
        let _ = writeln!(out, "- **Archive**: `{archive}`");
        let _ = writeln!(out, "- **Object**: `{object}`");
        let _ = writeln!(out, "- **Section**: `{sect}`");
        let _ = writeln!(out, "- **Referenced by**: {} TUs", s.referenced_by.len());
        let _ = writeln!(
            out,
            "- **Instruction references**: {} symbols",
            s.references_to.len()
        );
        let _ = writeln!(out);

        if map.reference_analysis.disassembly.status
            == fbuild_core::symbol_analysis::AnalysisStatus::Analyzed
            || map.reference_analysis.static_data.status
                == fbuild_core::symbol_analysis::AnalysisStatus::Analyzed
        {
            emit_typed_references(out, &index, s);
        } else {
            emit_dual_callers_subtable(out, map, s);
            emit_dual_callees_subtable(out, map, s);
        }

        let graph = BackrefGraph::build_for_symbol_with_index(map, &index, s, &bidir_cfg);
        let _ = writeln!(out, "<details>");
        let _ = writeln!(
            out,
            "<summary>Bidirectional reference graph (incoming ← root → outgoing, Graphviz)</summary>"
        );
        let _ = writeln!(out);
        let _ = writeln!(out, "```dot");
        out.push_str(&graph.to_dot());
        let _ = writeln!(out, "```");
        let _ = writeln!(out);
        let _ = writeln!(out, "</details>");
        let _ = writeln!(out);
    }
}

/// Emit the "Top callers" sub-table for one symbol: per-symbol
/// inverse of [`emit_dual_callees_subtable`]. Two side-by-side
/// rankings (by caller flash bytes, by how many other symbols the
/// caller also calls — proxy for "downstream leverage if this caller
/// were eliminated") plus an `(… and N more)` overflow row.
///
/// Populated from `FineGrainedSymbol::called_by` (objdump-derived,
/// #478). Skipped when the analyzer ran without an objdump (the
/// per-symbol back-reference data isn't available; the existing
/// TU-level `Referenced by` column in the main table still carries
/// the cref-derived view).
fn emit_dual_callers_subtable(
    out: &mut String,
    map: &FineGrainedSymbolMap,
    callee: &fbuild_core::symbol_analysis::FineGrainedSymbol,
) {
    use std::fmt::Write as _;
    if callee.called_by.is_empty() {
        // Don't emit the sub-table header when there's nothing to
        // show — the parent template already prints the TU-level
        // `Referenced by` count, so a blank caller table would just
        // be noise.
        return;
    }
    let (by_size, by_breadth, other) = rank_callers_dual(map, callee, 3);
    let _ = writeln!(out, "#### Top callers (dual ranking)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| # | by caller size (B) | calls × | by caller breadth (callees ×) | size (B) |"
    );
    let _ = writeln!(out, "|---:|---|---:|---|---:|");
    for i in 0..3 {
        let size_cell = by_size
            .get(i)
            .map(|c| format!("`{}` — {} B", c.demangled.replace('|', "\\|"), c.size))
            .unwrap_or_else(|| "—".into());
        let size_breadth = by_size
            .get(i)
            .map(|c| c.callees_count.to_string())
            .unwrap_or_else(|| "—".into());
        let breadth_cell = by_breadth
            .get(i)
            .map(|c| {
                format!(
                    "`{}` — calls ×{}",
                    c.demangled.replace('|', "\\|"),
                    c.callees_count
                )
            })
            .unwrap_or_else(|| "—".into());
        let breadth_size = by_breadth
            .get(i)
            .map(|c| c.size.to_string())
            .unwrap_or_else(|| "—".into());
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            i + 1,
            size_cell,
            size_breadth,
            breadth_cell,
            breadth_size
        );
    }
    if other > 0 {
        let _ = writeln!(
            out,
            "| — | _(… and {other} more callers, see graph below)_ | | | |"
        );
    }
    let _ = writeln!(out);
}

/// Emit the "Top callees" sub-table for one symbol: two side-by-side
/// rankings (by callee flash bytes, by how widely the callee is
/// shared) plus an `(… and N more)` other-bucket row when applicable.
/// This is the data the user asked for in #471 so an AI optimization
/// pass sees a symbol's actual heavy hitters, not just the symbol
/// itself.
fn emit_dual_callees_subtable(
    out: &mut String,
    map: &FineGrainedSymbolMap,
    caller: &fbuild_core::symbol_analysis::FineGrainedSymbol,
) {
    use std::fmt::Write as _;
    if caller.references_to.is_empty() {
        let _ = writeln!(
            out,
            "_No forward-call data for this symbol — either the \
             analyzer wasn't wired with an objdump or the symbol \
             contains no recognised call instructions (data / weak \
             ref / vtable-only dispatch)._"
        );
        let _ = writeln!(out);
        return;
    }
    let (by_size, by_pop, other) = rank_callees_dual(map, caller, 3);
    let _ = writeln!(out, "#### Top callees (dual ranking)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| # | by callee size (B) | shared × | by callees \
         shared with (×) | size (B) |"
    );
    let _ = writeln!(out, "|---:|---|---:|---|---:|");
    for i in 0..3 {
        let size_cell = by_size
            .get(i)
            .map(|c| format!("`{}` — {} B", c.demangled.replace('|', "\\|"), c.size))
            .unwrap_or_else(|| "—".into());
        let size_shared = by_size
            .get(i)
            .map(|c| c.callers_count.to_string())
            .unwrap_or_else(|| "—".into());
        let pop_cell = by_pop
            .get(i)
            .map(|c| {
                format!(
                    "`{}` — shared ×{}",
                    c.demangled.replace('|', "\\|"),
                    c.callers_count
                )
            })
            .unwrap_or_else(|| "—".into());
        let pop_size = by_pop
            .get(i)
            .map(|c| c.size.to_string())
            .unwrap_or_else(|| "—".into());
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            i + 1,
            size_cell,
            size_shared,
            pop_cell,
            pop_size
        );
    }
    if other > 0 {
        let _ = writeln!(
            out,
            "| — | _(… and {other} more callees, see graph below)_ | | | |"
        );
    }
    let _ = writeln!(out);
}

/// Configuration for [`write_sidecar_dot_files`].
#[derive(Debug, Clone)]
pub struct SidecarOptions {
    pub enabled: bool,
    /// Minimum symbol size (bytes) for a sidecar `.dot` file to be
    /// emitted. Default 256 — keeps the output directory to symbols
    /// that meaningfully contribute to flash.
    pub min_bytes: u64,
    /// Walker / rendering configuration shared with the embedded
    /// markdown graphs.
    pub config: GraphConfig,
}

impl Default for SidecarOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            min_bytes: 256,
            config: GraphConfig::default(),
        }
    }
}

/// Whether `entry` is one of the report's sidecars: a `*.dot` file (any
/// case), never a directory and never another file the user keeps in
/// `graphs/`.
fn is_sidecar_graph(entry: &std::fs::DirEntry) -> bool {
    let is_file = entry
        .file_type()
        .map(|kind| kind.is_file())
        .unwrap_or(false);
    is_file
        && entry
            .path()
            .extension()
            .map(|ext| ext.eq_ignore_ascii_case("dot"))
            .unwrap_or(false)
}

/// Remove one stale sidecar; `false` when it stayed (logged, never fatal).
fn remove_stale_sidecar(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                "sidecar graph cleanup {}: remove failed ({e}); keeping it",
                path.display()
            );
            false
        }
    }
}

/// Remove the `*.dot` files an earlier run left in `graphs_dir`, so the
/// directory describes this report only.
///
/// Best-effort: a directory that cannot be read or a file that cannot be
/// removed logs a warning and is skipped — a stale graph is a wrong answer,
/// not a reason to abort a report that is otherwise sound
/// (FastLED/fbuild#2660 item 6). Only files whose extension is `dot` are
/// touched, so anything else the user keeps in `graphs/` survives.
fn clear_stale_sidecars(graphs_dir: &Path) {
    let entries = match std::fs::read_dir(graphs_dir) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(
                "sidecar graph cleanup {}: read failed ({e}); keeping existing files",
                graphs_dir.display()
            );
            return;
        }
    };
    let removed = entries
        .flatten()
        .filter(is_sidecar_graph)
        .filter(|entry| remove_stale_sidecar(&entry.path()))
        .count();
    if removed > 0 {
        tracing::info!(
            "sidecar graphs: cleared {removed} stale *.dot file(s) from {}",
            graphs_dir.display()
        );
    }
}

/// Write sidecar `.dot` files for every symbol whose size meets
/// `options.min_bytes`. Files live at `<output_dir>/graphs/<rank>_<sanitized>.dot`
/// where `rank` is the symbol's index in the size-descending order
/// (1-based). Returns the number of files written.
///
/// Best-effort — never fails the whole report just because one
/// filesystem write errored; logs a `tracing::warn!` and moves on.
///
/// Reusing `--output-dir` reuses `graphs/` too, so the directory is
/// cleared of the previous run's `*.dot` files first: a stale
/// `<rank>_<symbol>.dot` describes a symbol this report may no longer
/// contain, and a reader cannot tell them apart (FastLED/fbuild#2660
/// item 6). Files other than `*.dot` are left alone.
pub fn write_sidecar_dot_files(
    map: &FineGrainedSymbolMap,
    output_dir: &Path,
    options: &SidecarOptions,
) -> Result<usize> {
    if !options.enabled {
        return Ok(0);
    }
    let graphs_dir = output_dir.join("graphs");
    std::fs::create_dir_all(&graphs_dir).map_err(|e| {
        FbuildError::Io(std::io::Error::new(
            e.kind(),
            format!("create {}: {e}", graphs_dir.display()),
        ))
    })?;
    clear_stale_sidecars(&graphs_dir);
    let mut syms: Vec<_> = map.symbols.iter().collect();
    syms.sort_by_key(|symbol| std::cmp::Reverse(symbol.size));
    let index = TuIndex::build(map);
    let mut written = 0usize;
    for (i, s) in syms.iter().enumerate() {
        if s.size < options.min_bytes {
            continue;
        }
        let rank = i + 1;
        let stem = sanitize_filename(&s.demangled);
        let path = graphs_dir.join(format!("{rank:04}_{stem}.dot"));
        let graph = BackrefGraph::build_for_symbol_with_index(map, &index, s, &options.config);
        let dot = graph.to_dot();
        // Atomic, like `report.md` beside it: a reader must never find a
        // half-written `.dot` where a finished graph used to be, and an
        // interrupted run must not truncate the previous one
        // (FastLED/fbuild#2660 item 6).
        if let Err(e) = fbuild_core::fs::write_atomic_sync(&path, dot.as_bytes()) {
            tracing::warn!(
                "sidecar graph {}: write failed ({e}); skipping",
                path.display()
            );
            continue;
        }
        written += 1;
    }
    Ok(written)
}

/// Format up to `top_k` `referenced_by` entries for a Markdown table
/// cell. Each referencer is rendered as `archive(object)` (or just
/// `object` for bare TUs with no archive) and joined with `, `. When
/// the list exceeds `top_k`, append ` (… and N more)`. Returns `-`
/// for an empty list so the column stays scannable.
///
/// `top_k = 3` is the column-friendly default — the issue proposes
/// K=5 as a follow-up-table value, but five `lib.a(obj.o)` strings
/// per row makes the GitHub-rendered table awkward. Three keeps the
/// signal-to-width ratio readable while still surfacing the most
/// common "libc internal wrapper escapes to an ESP-IDF/mbedTLS TU"
/// pattern documented in #459.
/// The ` (+N aliases)` suffix a canonical row carries when `nm` printed more
/// than one name for the same bytes (FastLED/fbuild#2683).
fn alias_suffix(s: &fbuild_core::symbol_analysis::FineGrainedSymbol) -> String {
    if s.aliases.is_empty() {
        return String::new();
    }
    format!(" (+{} aliases)", s.aliases.len())
}

fn format_referenced_by(
    refs: &[fbuild_core::symbol_analysis::SymbolReference],
    top_k: usize,
) -> String {
    if refs.is_empty() {
        return "-".to_string();
    }
    let mut parts: Vec<String> = refs
        .iter()
        .take(top_k)
        .map(|r| match &r.archive {
            Some(a) => format!("{a}({})", r.object),
            None => r.object.clone(),
        })
        .collect();
    if refs.len() > top_k {
        parts.push(format!("(… and {} more)", refs.len() - top_k));
    }
    // Pipe-escape so the joined string doesn't break MD table cells.
    parts.join(", ").replace('|', "\\|")
}

fn emit_typed_references(
    out: &mut String,
    index: &fbuild_core::symbol_analysis::TuIndex<'_>,
    symbol: &fbuild_core::symbol_analysis::FineGrainedSymbol,
) {
    let identity = fbuild_core::symbol_analysis::SymbolIdentity::from(symbol);
    for (title, edges, incoming) in [
        ("Incoming references", index.incoming(&identity), true),
        ("Outgoing references", index.outgoing(&identity), false),
    ] {
        if edges.is_empty() {
            continue;
        }
        let _ = writeln!(
            out,
            "\n#### {title}\n\n| Symbol | Address | Bytes | Evidence |\n|---|---:|---:|---|"
        );
        let mut ranked = edges.to_vec();
        ranked.sort_by_key(|edge| {
            std::cmp::Reverse(
                index
                    .symbol(if incoming { &edge.source } else { &edge.target })
                    .map_or(0, |s| s.size),
            )
        });
        for edge in ranked.iter().take(3) {
            let endpoint = if incoming { &edge.source } else { &edge.target };
            let resolved = index.symbol(endpoint);
            let label = resolved
                .map_or(endpoint.name.as_str(), |s| s.demangled.as_str())
                .replace('|', "\\|");
            let kind = match edge.kind {
                fbuild_core::symbol_analysis::ReferenceKind::Disassembly => "instruction reference",
                fbuild_core::symbol_analysis::ReferenceKind::LiteralPool => "literal pool",
                fbuild_core::symbol_analysis::ReferenceKind::DataOperand => "data operand",
                fbuild_core::symbol_analysis::ReferenceKind::StaticData => "static pointer",
                fbuild_core::symbol_analysis::ReferenceKind::DataPointer => "data pointer",
                fbuild_core::symbol_analysis::ReferenceKind::FragmentOwner => "fragment owner",
            };
            let offset = edge
                .offset
                .map_or(String::new(), |offset| format!(" + 0x{offset:x}"));
            let _ = writeln!(
                out,
                "| `{label}` | 0x{:x} | {} | {kind}{offset} |",
                endpoint.address,
                resolved.map_or(0, |s| s.size)
            );
        }
        if edges.len() > 3 {
            let _ = writeln!(
                out,
                "\n{} additional references in the JSON report.\n",
                edges.len() - 3
            );
        }
    }
}
