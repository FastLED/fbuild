//! `fbuild bloat lookup` — single-symbol bloat-metric query.
//!
//! Resolves one demangled or mangled symbol against the full
//! fine-grained symbol map, and prints a focused per-symbol block
//! (size, archive, object, region, per-symbol callers, per-symbol
//! callees, TU-level referencers). Designed for AI optimisation
//! passes that have a specific symbol in mind and want its row
//! without rendering the entire top-N report.

use std::path::PathBuf;

use crate::output;
use fbuild_build::symbol_analyzer::{AnalyzeConfig, analyze_elf, discover_elf_in_project};
use fbuild_core::symbol_analysis::{
    FineGrainedSymbol, ReferenceEvidence, ReferenceKind, SymbolIdentity, SymbolQuery, TuIndex,
    graph::node_id,
};
use fbuild_core::{FbuildError, Result};

use super::bloat_symbol::{
    Selection, ambiguous_error, ambiguous_report, is_code_type, miss_error, select_symbol,
};
use super::map_source::MapSource;
use super::symbols_cmd::resolve_tool_paths_public;

#[allow(clippy::too_many_arguments)]
pub async fn run_bloat_lookup(
    input: String,
    symbol: Option<String>,
    symbol_mangled: Option<String>,
    json: bool,
    map: MapSource,
    nm: Option<String>,
    cppfilt: Option<String>,
    build_info: Option<String>,
) -> Result<()> {
    if symbol.is_none() && symbol_mangled.is_none() {
        return Err(FbuildError::BuildFailed(
            "lookup requires one of --symbol or --symbol-mangled".into(),
        ));
    }

    let input_path = PathBuf::from(&input);
    if !input_path.exists() {
        return Err(FbuildError::BuildFailed(format!(
            "input not found: {}",
            input_path.display()
        )));
    }
    let elf_path = if input_path.is_dir() {
        discover_elf_in_project(&input_path).ok_or_else(|| {
            FbuildError::BuildFailed(format!("no ELF found under {}", input_path.display()))
        })?
    } else {
        input_path
    };

    let (nm_path, cppfilt_path, objdump_path) = resolve_tool_paths_public(
        &elf_path,
        nm.as_deref(),
        cppfilt.as_deref(),
        build_info.as_deref(),
    )
    .await?;

    let map_path_owned = map.resolve(&elf_path);

    let cfg = AnalyzeConfig {
        elf_path: &elf_path,
        map_path: map_path_owned.as_deref(),
        nm_path: nm_path.as_deref(),
        cppfilt_path: cppfilt_path.as_deref(),
        objdump_path: objdump_path.as_deref(),
    };
    let report = analyze_elf(cfg).await?;

    // A degradation changes the numbers below, so it may not be silent: stderr
    // carries it and stdout keeps the report alone (FastLED/fbuild#2680).
    for warning in &report.warnings {
        output::visible_warning(warning);
    }

    let query_str = symbol
        .clone()
        .or_else(|| symbol_mangled.clone())
        .expect("fbuild-cli: bloat_lookup guards that symbol or symbol_mangled is Some");
    let query = match (&symbol, &symbol_mangled) {
        (Some(s), _) => SymbolQuery::SubstringDemangled(s),
        (None, Some(m)) => SymbolQuery::ExactMangled(m),
        (None, None) => unreachable!("guarded above"),
    };

    match select_symbol(&report, &query) {
        Selection::Hit(sym) => {
            let index = TuIndex::build(&report);
            let row = LookupRow::new(sym, &index);
            if json {
                emit_envelope("hit", &query_str, vec![row])?;
            } else {
                // format_symbol_block already terminates lines with '\n'; strip
                // the trailing newline so result()'s newline doesn't double up.
                let evidence = ReferenceEvidence::measure_with_index(&report, &index);
                output::result(format_symbol_block(&row, &evidence).trim_end_matches('\n'));
            }
            Ok(())
        }
        Selection::Ambiguous(candidates) => {
            // stdout carries the whole answer (the envelope), stderr carries the
            // human hint. A script can parse the rows and read the exit code.
            if json {
                let index = TuIndex::build(&report);
                let rows: Vec<_> = candidates
                    .into_iter()
                    .map(|sym| LookupRow::new(sym, &index))
                    .collect();
                emit_envelope("ambiguous", &query_str, rows)?;
            } else {
                output::error(ambiguous_report(&query, &candidates));
            }
            Err(ambiguous_error(format!(
                "ambiguous symbol query `{query_str}`"
            )))
        }
        Selection::Miss => {
            if json {
                emit_envelope("miss", &query_str, Vec::new())?;
            }
            Err(miss_error(format!(
                "no symbol matched `{query_str}` (try a substring of the demangled name)"
            )))
        }
    }
}

/// One JSON answer on stdout for every outcome, so a consumer never has to
/// tell "no rows" from "the command also logged something above the rows"
/// (FastLED/fbuild#2658). `status` is `hit`, `ambiguous` or `miss`; the exit
/// code distinguishes a miss (1) from an ambiguous query (2).
#[derive(serde::Serialize)]
struct LookupEnvelope<'a> {
    status: &'static str,
    query: &'a str,
    matches: Vec<LookupRow<'a>>,
}

fn emit_envelope<'a>(
    status: &'static str,
    query: &'a str,
    matches: Vec<LookupRow<'a>>,
) -> Result<()> {
    let envelope = LookupEnvelope {
        status,
        query,
        matches,
    };
    let rendered = serde_json::to_string_pretty(&envelope)
        .map_err(|e| FbuildError::Other(format!("json serialize: {e}")))?;
    output::result(rendered);
    Ok(())
}

/// Preserve the original symbol fields (including the name-only arrays) for
/// existing JSON consumers. Only the typed edges can identify a local symbol.
#[derive(serde::Serialize)]
struct LookupRow<'a> {
    #[serde(flatten)]
    symbol: &'a FineGrainedSymbol,
    node_id: String,
    callers: Vec<Neighbor<'a>>,
    /// Symbols whose bytes this one calls (nm type `T t W w`).
    callees: Vec<Neighbor<'a>>,
    /// Symbols whose bytes this one only addresses (`R r D d B b`): data a
    /// function reads is not a callee (FastLED/fbuild#2658).
    data_references: Vec<Neighbor<'a>>,
}

#[derive(serde::Serialize)]
struct Neighbor<'a> {
    node_id: String,
    mangled: &'a str,
    demangled: &'a str,
    address: u64,
    source: &'a str,
    size: Option<u64>,
    archive: Option<&'a str>,
    object: Option<&'a str>,
}

impl<'a> LookupRow<'a> {
    fn new(symbol: &'a FineGrainedSymbol, index: &TuIndex<'a>) -> Self {
        let id = SymbolIdentity::from(symbol);
        let callers = index
            .incoming(&id)
            .iter()
            .filter(|edge| {
                matches!(
                    edge.kind,
                    ReferenceKind::Disassembly | ReferenceKind::LiteralPool
                )
            })
            .map(|edge| &edge.source);
        let outgoing: std::collections::BTreeSet<_> = index
            .outgoing(&id)
            .iter()
            .filter(|edge| {
                matches!(
                    edge.kind,
                    ReferenceKind::Disassembly
                        | ReferenceKind::LiteralPool
                        | ReferenceKind::DataOperand
                )
            })
            .map(|edge| &edge.target)
            .collect();
        let (callees, data_references): (Vec<_>, Vec<_>) = outgoing
            .into_iter()
            .partition(|target| target_is_code(index, target));
        Self {
            symbol,
            node_id: index.symbol_node_id(symbol),
            callers: neighbors(index, callers),
            callees: neighbors(index, callees.into_iter()),
            data_references: neighbors(index, data_references.into_iter()),
        }
    }
}

/// True when the edge target is executable code. A target the map does not
/// carry keeps the old "could be a call" reading rather than guessing data.
fn target_is_code(index: &TuIndex<'_>, target: &SymbolIdentity) -> bool {
    index
        .symbol(target)
        .is_none_or(|sym| is_code_type(sym.sym_type))
}

fn neighbors<'a>(
    index: &TuIndex<'a>,
    ids: impl Iterator<Item = &'a SymbolIdentity>,
) -> Vec<Neighbor<'a>> {
    let mut rows: Vec<_> = ids
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|id| {
            let sym = index.symbol(id);
            Neighbor {
                node_id: node_id(id),
                mangled: &id.name,
                demangled: sym.map_or(id.name.as_str(), |s| s.demangled.as_str()),
                address: id.address,
                source: &id.source,
                size: sym.map(|s| s.size),
                archive: sym.and_then(|s| s.archive.as_deref()),
                object: sym.and_then(|s| s.object.as_deref()),
            }
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.size));
    rows
}

/// Render the same direct neighbors as JSON, followed by TU-level referencers,
/// and close with the report's reference evidence: an empty list must not read
/// as a finding (FastLED/fbuild#2675).
fn format_symbol_block(row: &LookupRow<'_>, evidence: &ReferenceEvidence) -> String {
    let sym = row.symbol;
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "{}", sym.demangled);
    let _ = writeln!(out, "  size:        {} B  {:?}", sym.size, sym.region);
    if !sym.mangled.is_empty() && sym.mangled != sym.demangled {
        let _ = writeln!(out, "  mangled:     {}", sym.mangled);
    }
    if let Some(a) = &sym.archive {
        let _ = writeln!(out, "  archive:     {a}");
    }
    if let Some(o) = &sym.object {
        let _ = writeln!(out, "  object:      {o}");
    }
    if let Some(s) = &sym.output_section {
        let _ = writeln!(out, "  section:     {s}");
    }
    let _ = writeln!(out, "  address:     {:#x}", sym.address);
    let _ = writeln!(out, "  source:      {}", sym.source);
    let _ = writeln!(out);

    for (heading, rows) in [
        ("Callers", &row.callers),
        ("Calls", &row.callees),
        ("Data references", &row.data_references),
    ] {
        if rows.is_empty() {
            continue;
        }
        let _ = writeln!(out, "  {heading} (per-symbol, {} direct):", rows.len());
        for neighbor in rows.iter().take(10) {
            let _ = writeln!(
                out,
                "    {:>8} B  {}@0x{:x}  {}",
                neighbor
                    .size
                    .map_or_else(|| "?".to_string(), |size| size.to_string()),
                neighbor.demangled,
                neighbor.address,
                neighbor.object.unwrap_or("unknown object")
            );
        }
        if rows.len() > 10 {
            let _ = writeln!(
                out,
                "    … and {} more {}",
                rows.len() - 10,
                heading.to_ascii_lowercase()
            );
        }
        let _ = writeln!(out);
    }

    // TU-level referencers (referenced_by, cref).
    if !sym.referenced_by.is_empty() {
        let _ = writeln!(
            out,
            "  Referenced by ({} TUs, cref-derived):",
            sym.referenced_by.len()
        );
        for r in sym.referenced_by.iter().take(10) {
            let label = match &r.archive {
                Some(a) => format!("{a}({})", r.object),
                None => r.object.clone(),
            };
            let _ = writeln!(out, "    {label}");
        }
        if sym.referenced_by.len() > 10 {
            let _ = writeln!(
                out,
                "    … and {} more referencers",
                sym.referenced_by.len() - 10
            );
        }
    }

    if row.callers.is_empty() && row.callees.is_empty() && row.data_references.is_empty() {
        let _ = writeln!(
            out,
            "  No direct reference edges resolved for this symbol: that is missing \
             evidence, not proof that nothing calls it."
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "  Reference evidence: {}", evidence.summary_line());
    for pass in &evidence.passes {
        let _ = writeln!(out, "    {}: {}", pass.name, pass.describe());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fbuild_core::symbol_analysis::{
        BackrefGraph, GraphConfig, ReferenceEdge, SymbolLookup, build_fine_grained_map,
    };

    #[test]
    fn unresolved_neighbors_keep_their_identity_without_inventing_a_size() {
        let mut map = build_fine_grained_map(
            "test.elf".into(),
            None,
            vec![(256, 4, 'T', "root".into())],
            vec!["root".into()],
            vec![],
        );
        map.reference_analysis.edges.push(ReferenceEdge {
            source: (&map.symbols[0]).into(),
            target: SymbolIdentity {
                name: "rom".into(),
                address: 512,
                source: "external".into(),
            },
            kind: ReferenceKind::Disassembly,
            offset: None,
        });
        let index = TuIndex::build(&map);
        let row = LookupRow::new(&map.symbols[0], &index);
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["callees"][0]["source"], "external");
        assert!(json["callees"][0]["size"].is_null());
        assert!(
            format_symbol_block(&row, &ReferenceEvidence::measure(&map)).contains("? B  rom@0x200")
        );
    }

    #[test]
    fn overlay_selectors_round_trip_without_sharing_unqualified_edges() {
        let mut map = build_fine_grained_map(
            "test.elf".into(),
            None,
            vec![(256, 4, 'B', "_ZL5state".into())],
            vec!["state".into()],
            vec![],
        );
        map.symbols.push(map.symbols[0].clone());
        map.symbols[0].output_section = Some(".tbss".into());
        map.symbols[1].output_section = Some(".bss".into());
        map.reference_analysis.disassembly.status =
            fbuild_core::symbol_analysis::AnalysisStatus::Analyzed;
        map.reference_analysis.edges.push(ReferenceEdge {
            source: (&map.symbols[0]).into(),
            target: SymbolIdentity {
                name: "rom".into(),
                address: 512,
                source: "external".into(),
            },
            kind: ReferenceKind::Disassembly,
            offset: None,
        });
        let index = TuIndex::build(&map);
        let rows = map
            .symbols
            .iter()
            .map(|s| LookupRow::new(s, &index))
            .collect::<Vec<_>>();
        assert_ne!(rows[0].node_id, rows[1].node_id);
        for row in rows {
            assert!(row.callees.is_empty());
            let graph = BackrefGraph::build_for_symbol_with_index(
                &map,
                &index,
                row.symbol,
                &GraphConfig::default(),
            );
            assert_eq!(row.node_id, graph.root_id);
            let selector = row.symbol.lookup_selector(true);
            let message = crate::cli::bloat_symbol::candidate_line(row.symbol, true);
            assert!(message.contains(&selector));
            let message = crate::cli::bloat_symbol::candidate_line(row.symbol, false);
            assert!(message.contains(&row.symbol.lookup_selector(false)));
            assert!(
                matches!(map.find_symbol(&SymbolQuery::ExactMangled(&selector)), SymbolLookup::Hit(s) if s.output_section == row.symbol.output_section)
            );
        }
    }

    #[test]
    fn data_references_are_not_reported_as_calls() {
        let mut map = build_fine_grained_map(
            "test.elf".into(),
            None,
            vec![
                (256, 4, 'T', "render".into()),
                (512, 8, 'D', "leds".into()),
                (768, 6, 't', "helper".into()),
            ],
            vec!["render".into(), "leds".into(), "helper".into()],
            vec![],
        );
        let row_of = |name: &str| {
            map.symbols
                .iter()
                .find(|symbol| symbol.demangled == name)
                .expect("fixture defines this symbol")
        };
        let root = row_of("render");
        map.reference_analysis.disassembly.status =
            fbuild_core::symbol_analysis::AnalysisStatus::Analyzed;
        for target in ["leds", "helper"] {
            map.reference_analysis.edges.push(ReferenceEdge {
                source: SymbolIdentity::from(root),
                target: SymbolIdentity::from(row_of(target)),
                kind: ReferenceKind::Disassembly,
                offset: None,
            });
        }
        let index = TuIndex::build(&map);
        let row = LookupRow::new(root, &index);
        assert_eq!(
            row.callees.len(),
            1,
            "{:?}",
            row.callees.iter().map(|n| n.demangled).collect::<Vec<_>>()
        );
        assert_eq!(row.callees[0].demangled, "helper");
        assert_eq!(row.data_references.len(), 1);
        assert_eq!(row.data_references[0].demangled, "leds");
        let text = format_symbol_block(&row, &ReferenceEvidence::measure(&map));
        assert!(text.contains("Calls (per-symbol, 1 direct):"), "{text}");
        assert!(
            text.contains("Data references (per-symbol, 1 direct):"),
            "{text}"
        );
    }

    #[test]
    fn lookup_neighbors_follow_exact_disassembly_endpoints() {
        let names = ["root", "root", "helper", "helper", "helper"];
        let mut map = build_fine_grained_map(
            "test.elf".into(),
            None,
            names
                .iter()
                .zip(1_u64..)
                .map(|(name, n)| (n * 256, n, 't', name.to_string()))
                .collect(),
            names.map(String::from).to_vec(),
            vec![],
        );
        map.symbols.sort_by_key(|s| s.address);
        map.symbols[1].called_by.push("helper".into());
        map.symbols[1].references_to.push("helper".into());
        map.symbols[3].object = Some("selected.o".into());
        let ids: Vec<_> = map.symbols.iter().map(SymbolIdentity::from).collect();
        map.reference_analysis.disassembly.status =
            fbuild_core::symbol_analysis::AnalysisStatus::Analyzed;
        for (from, to, kind) in [
            (2, 0, ReferenceKind::Disassembly),
            (2, 1, ReferenceKind::StaticData),
            (1, 2, ReferenceKind::FragmentOwner),
            (3, 1, ReferenceKind::Disassembly),
            (3, 1, ReferenceKind::Disassembly),
            (4, 1, ReferenceKind::Disassembly),
            (1, 3, ReferenceKind::Disassembly),
        ] {
            map.reference_analysis.edges.push(ReferenceEdge {
                source: ids[from].clone(),
                target: ids[to].clone(),
                kind,
                offset: None,
            });
        }
        let index = TuIndex::build(&map);
        let row = LookupRow::new(&map.symbols[1], &index);
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["called_by"], serde_json::json!(["helper"]));
        assert_eq!(json["references_to"], serde_json::json!(["helper"]));
        assert_eq!(json["callers"].as_array().unwrap().len(), 2);
        assert_eq!(json["callers"][0]["address"], 0x500);
        assert_eq!(json["callers"][1]["size"], 4);
        assert_eq!(json["callees"].as_array().unwrap().len(), 1);
        assert_eq!(json["callees"][0]["object"], "selected.o");
        let graph = BackrefGraph::build_for_symbol_with_index(
            &map,
            &index,
            &map.symbols[1],
            &GraphConfig::default(),
        );
        assert_eq!(json["node_id"], graph.root_id);
        assert_eq!(json["callees"][0]["node_id"], "sym__68656c706572__400__nm");
        let text = format_symbol_block(&row, &ReferenceEvidence::measure(&map));
        assert!(text.contains("helper@0x400"));
        assert!(text.contains("helper@0x500"));
        assert!(!text.contains("helper@0x300"));
    }

    /// An empty neighbourhood must say it is missing evidence, and every block
    /// carries the report's own coverage numbers (FastLED/fbuild#2675).
    #[test]
    fn lookup_block_names_the_missing_evidence() {
        let map = build_fine_grained_map(
            "test.elf".into(),
            None,
            vec![
                (256, 4, 'T', "lonely".into()),
                (512, 8, 'B', "other".into()),
            ],
            vec!["lonely".into(), "other".into()],
            vec![],
        );
        let index = TuIndex::build(&map);
        let row = LookupRow::new(&map.symbols[0], &index);
        let evidence = ReferenceEvidence::measure_with_index(&map, &index);
        let text = format_symbol_block(&row, &evidence);
        assert!(
            text.contains("No direct reference edges resolved for this symbol"),
            "{text}"
        );
        assert!(text.contains("  Reference evidence:"), "{text}");
        assert!(text.contains("0/3 reference passes analyzed"), "{text}");
        assert!(text.contains("disassembly: unavailable"), "{text}");
    }
}
