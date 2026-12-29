//! One root, one reachable symbol and one unexplained symbol: the header a
//! reader compares against the report's own byte counts (FastLED/fbuild#2675).

use super::*;
use crate::symbol_analysis::{
    AnalysisPass, AnalysisStatus, ReferenceEdge, ReferenceKind, RetentionRoot, SymbolIdentity,
    build_fine_grained_map,
};

/// `main` (the root) calls `helper`; `orphan` has no referencer at all.
fn fixture() -> FineGrainedSymbolMap {
    let mut map = build_fine_grained_map(
        "test.elf".into(),
        None,
        vec![
            (0x100, 256, 'T', "main".into()),
            (0x400, 16, 'T', "helper".into()),
            (0x500, 8, 'B', "orphan".into()),
        ],
        vec!["main".into(), "helper".into(), "orphan".into()],
        vec![],
    );
    map.symbols.sort_by_key(|s| s.address);
    let ids: Vec<SymbolIdentity> = map.symbols.iter().map(SymbolIdentity::from).collect();
    map.reference_analysis.disassembly = AnalysisPass {
        status: AnalysisStatus::Analyzed,
        tool: Some("objdump".into()),
        reason: None,
    };
    map.reference_analysis.static_data = AnalysisPass {
        status: AnalysisStatus::Unavailable,
        tool: None,
        reason: Some("Linker map has no Cross Reference Table".into()),
    };
    map.reference_analysis.roots = vec![RetentionRoot {
        symbol: ids[0].clone(),
        kind: "entry_point".into(),
    }];
    map.reference_analysis.unexplained = vec![ids[2].clone()];
    map.reference_analysis.edges = vec![ReferenceEdge {
        source: ids[0].clone(),
        target: ids[1].clone(),
        kind: ReferenceKind::Disassembly,
        offset: None,
    }];
    map
}

#[test]
fn evidence_counts_what_the_passes_explained() {
    let evidence = ReferenceEvidence::measure(&fixture());
    assert_eq!(evidence.roots, 1);
    assert_eq!(evidence.edges, 1);
    assert_eq!(evidence.edges, 1);
    assert_eq!(
        evidence.unexplained_symbols, 1,
        "the unexplained row is real"
    );
    assert_eq!(evidence.unexplained_bytes, 8);
    assert_eq!(evidence.rows_bytes, 280, "main + helper + orphan");
    assert_eq!(evidence.reachable_bytes, 272, "main + helper, not orphan");
    assert_eq!(evidence.analyzed_passes(), 1);
    assert!(evidence.has_edge_evidence());
    let percent = evidence.reachable_percent().expect("rows carry bytes");
    assert!((percent - 97.142).abs() < 0.01, "{percent}");
}

#[test]
fn summary_line_names_every_number_a_reader_needs() {
    let evidence = ReferenceEvidence::measure(&fixture());
    let line = evidence.summary_line();
    assert!(line.contains("1/3 reference passes analyzed"), "{line}");
    assert!(line.contains("1 roots"), "{line}");
    assert!(line.contains("1 unexplained symbols (8 B)"), "{line}");
    assert!(line.contains("97.1% of 280 B rows reachable"), "{line}");
}

#[test]
fn markdown_section_snapshots_the_evidence_header() {
    let evidence = ReferenceEvidence::measure(&fixture());
    let markdown = evidence.markdown();
    assert!(markdown.starts_with("## Reference evidence"), "{markdown}");
    assert!(
        markdown.contains("| disassembly | analyzed (objdump) |"),
        "{markdown}"
    );
    assert!(
        markdown
            .contains("| static_data | unavailable (Linker map has no Cross Reference Table) |"),
        "{markdown}"
    );
    assert!(markdown.contains("- **Retention roots**: 1"), "{markdown}");
    assert!(markdown.contains("- **Resolved edges**: 1"), "{markdown}");
    assert!(
        markdown.contains("- **Unexplained symbols**: 1 (8 B) of 280 B in rows"),
        "{markdown}"
    );
    assert!(
        markdown.contains("- **Reachable from a root**: 97.1% (272 B)"),
        "{markdown}"
    );
    assert!(
        markdown.contains("- Runtime indirect calls are not reconstructed."),
        "{markdown}"
    );
    // An empty neighbourhood is not a finding.
    assert!(
        !markdown.contains("No reference pass analyzed this image"),
        "{markdown}"
    );
}

#[test]
fn an_unanalyzed_image_says_so_instead_of_printing_zeros() {
    let mut map = fixture();
    map.reference_analysis = Default::default();
    let evidence = ReferenceEvidence::measure(&map);
    assert!(!evidence.has_edge_evidence());
    let markdown = evidence.markdown();
    assert!(
        markdown.contains("No reference pass analyzed this image"),
        "{markdown}"
    );
    assert!(
        markdown.contains("missing evidence, not evidence of dead code"),
        "{markdown}"
    );
}

/// A `.dot` a person opens must say the same thing the report does: the graph
/// label carries the evidence, not only the JSON (FastLED/fbuild#2675).
#[test]
fn a_rendered_graph_names_its_reference_evidence() {
    use crate::symbol_analysis::{BackrefGraph, GraphConfig};
    let map = fixture();
    let graph = BackrefGraph::build(&map, "main", &GraphConfig::default());
    let dot = graph.to_dot();
    assert!(
        dot.contains(
            "label=\"1/3 reference passes analyzed; 1 roots; 1 unexplained symbols (8 B);"
        ),
        "{dot}"
    );
    assert!(dot.contains("labelloc=\"t\";"), "{dot}");
}
