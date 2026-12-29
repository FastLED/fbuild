//! The human report carries the reference evidence, so an empty caller table is
//! never the only thing a reader sees (FastLED/fbuild#2675).

use fbuild_core::symbol_analysis::{
    AnalysisPass, AnalysisStatus, ReferenceEdge, ReferenceKind, RetentionRoot, SymbolIdentity,
    build_fine_grained_map,
};

use super::{format_markdown_report, format_text_report};

/// One root (`main` -> `helper`) and one unexplained symbol (`orphan`).
fn fixture() -> fbuild_core::symbol_analysis::FineGrainedSymbolMap {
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
fn report_md_snapshots_the_evidence_header() {
    let markdown = format_markdown_report(&fixture(), 3);
    assert!(markdown.contains("## Reference evidence"), "{markdown}");
    assert!(
        markdown.contains("| disassembly | analyzed (objdump) |"),
        "{markdown}"
    );
    assert!(markdown.contains("- **Retention roots**: 1"), "{markdown}");
    assert!(
        markdown.contains("- **Unexplained symbols**: 1 (8 B) of 280 B in rows"),
        "{markdown}"
    );
    assert!(
        markdown.contains("- **Reachable from a root**: 97.1% (272 B)"),
        "{markdown}"
    );
}

#[test]
fn an_unanalyzed_report_says_the_edges_are_missing() {
    let mut map = fixture();
    map.reference_analysis = Default::default();
    let markdown = format_markdown_report(&map, 3);
    assert!(
        markdown.contains("No reference pass analyzed this image"),
        "{markdown}"
    );
    // The text report is the same content for a terminal and must not
    // disagree with report.md about the evidence.
    let text = format_text_report(&map, 3);
    assert!(text.contains("--- Reference evidence ---"), "{text}");
    assert!(
        text.contains("NO reference pass analyzed this image"),
        "{text}"
    );
}
