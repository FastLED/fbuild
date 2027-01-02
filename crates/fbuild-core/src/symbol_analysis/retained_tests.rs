use crate::MemoryRegion;
use crate::symbol_analysis::{
    FineGrainedSymbol, FineGrainedSymbolMap, ReferenceAnalysis, ReferenceEdge, ReferenceKind,
    RetainedReport, RetentionRoot, SectionBytes, SymbolIdentity,
};

use super::retained_analysis;

fn sym(
    mangled: &str,
    demangled: &str,
    address: u64,
    size: u64,
    archive: Option<&str>,
    object: &str,
) -> FineGrainedSymbol {
    FineGrainedSymbol {
        aliases: Vec::new(),
        mangled: mangled.to_string(),
        demangled: demangled.to_string(),
        address,
        size,
        sym_type: 'T',
        size_inferred: false,
        region: MemoryRegion::Flash,
        in_image: true,
        in_ram: false,
        archive: archive.map(|a| a.to_string()),
        object: Some(object.to_string()),
        shares: Vec::new(),
        output_section: Some(".flash.text".to_string()),
        source: "nm".to_string(),
        referenced_by: Vec::new(),
        references_to: Vec::new(),
        called_by: Vec::new(),
    }
}

fn identity(symbol: &FineGrainedSymbol) -> SymbolIdentity {
    SymbolIdentity::from(symbol)
}

fn edge(from: &FineGrainedSymbol, to: &FineGrainedSymbol) -> ReferenceEdge {
    ReferenceEdge {
        source: identity(from),
        target: identity(to),
        kind: ReferenceKind::Disassembly,
        offset: None,
    }
}

fn root(symbol: &FineGrainedSymbol) -> RetentionRoot {
    RetentionRoot {
        symbol: identity(symbol),
        kind: "entry".to_string(),
    }
}

fn map_with(
    symbols: Vec<FineGrainedSymbol>,
    edges: Vec<ReferenceEdge>,
    roots: Vec<RetentionRoot>,
) -> FineGrainedSymbolMap {
    FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: ReferenceAnalysis {
            schema: 1,
            edges,
            roots,
            ..ReferenceAnalysis::default()
        },
        demangler: None,
        elf_path: "test.elf".to_string(),
        map_path: None,
        total_flash: symbols.iter().map(|s| s.size).sum(),
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols,
        sections: Vec::<SectionBytes>::new(),
    }
}

fn diamond() -> FineGrainedSymbolMap {
    let a = sym("entry", "entry", 0x1100, 10, Some("libApp.a"), "app.o");
    let b = sym("b", "b", 0x1200, 20, Some("libApp.a"), "app.o");
    let c = sym("c", "c", 0x1300, 30, Some("libApp.a"), "app.o");
    let d = sym("d", "d", 0x1400, 40, Some("libApp.a"), "app.o");
    let edges = vec![edge(&a, &b), edge(&a, &c), edge(&b, &d), edge(&c, &d)];
    let roots = vec![root(&a)];
    map_with(vec![a, b, c, d], edges, roots)
}

#[test]
fn a_diamond_shares_its_tail_between_both_arms() {
    let report = retained_analysis(&diamond(), 10);
    assert_eq!(report.sized_bytes, 100);
    assert_eq!(report.reachable_bytes, 100);
    assert_eq!(report.reachable_share(), 1.0);
    let retained: Vec<(u64, u64)> = report
        .top
        .iter()
        .map(|row| (row.size, row.retained))
        .collect();
    // `d` is dominated by `entry` alone: removing either arm frees only its own
    // bytes, while removing the entry frees everything.
    assert_eq!(
        retained,
        vec![(10, 100), (40, 40), (30, 30), (20, 20)],
        "top rows sort by retained bytes"
    );
    assert_eq!(report.shared_bytes, 0, "one root owns every reachable byte");
    assert_eq!(report.top_roots.len(), 1);
    assert_eq!(report.top_roots[0].retained, 100);
}

#[test]
fn retained_of_the_root_set_equals_the_reachable_total() {
    let a = sym("a", "a", 0x1500, 10, Some("libA.a"), "a.o");
    let b = sym("b", "b", 0x1600, 20, Some("libB.a"), "b.o");
    let c = sym("c", "c", 0x1700, 30, None, "c.o");
    let edges = vec![edge(&a, &c), edge(&b, &c)];
    let roots = vec![root(&a), root(&b)];
    let map = map_with(vec![a, b, c], edges, roots);
    let report = retained_analysis(&map, 10);
    let sum: u64 = report.top_roots.iter().map(|row| row.retained).sum();
    // `c` has two entry paths, so neither root retains it: the shared bucket
    // carries exactly the bytes no single root frees.
    assert_eq!(sum + report.shared_bytes, report.reachable_bytes);
    assert_eq!(report.shared_bytes, 30);
    assert_eq!(report.top_roots.len(), 2);
    assert_eq!(report.top_roots[0].retained, 20);
    assert_eq!(report.top_roots[1].retained, 10);
}

#[test]
fn a_cycle_is_reported_and_its_members_retain_each_other() {
    let a = sym("entry", "entry", 0x1800, 10, Some("libApp.a"), "app.o");
    let b = sym("b", "b", 0x1900, 20, Some("libApp.a"), "loop.o");
    let c = sym("c", "c", 0x1a00, 30, Some("libApp.a"), "loop.o");
    let edges = vec![edge(&a, &b), edge(&b, &c), edge(&c, &b)];
    let roots = vec![root(&a)];
    let map = map_with(vec![a, b, c], edges, roots);
    let report = retained_analysis(&map, 10);
    assert_eq!(report.cycles.len(), 1, "one strongly connected component");
    let cycle = &report.cycles[0];
    assert_eq!(cycle.members, vec!["b".to_string(), "c".to_string()]);
    assert_eq!(cycle.bytes, 50);
    let b_row = report.top.iter().find(|row| row.name == "b");
    assert_eq!(
        b_row.map(|row| row.retained),
        Some(50),
        "b retains its loop partner"
    );
}

#[test]
fn an_unreachable_node_lands_in_the_bucket_and_costs_confidence() {
    let a = sym("entry", "entry", 0x1b00, 10, Some("libApp.a"), "app.o");
    let b = sym("dead", "dead", 0x1c00, 50, Some("libApp.a"), "dead.o");
    let roots = vec![root(&a)];
    let map = map_with(vec![a, b], Vec::new(), roots);
    let report = retained_analysis(&map, 10);
    assert_eq!(report.sized_bytes, 60);
    assert_eq!(report.reachable_bytes, 10);
    assert_eq!(report.unreachable_bytes, 50);
    assert_eq!(report.unreachable_symbols, 1);
    assert_eq!(report.unreachable[0].name, "dead");
    assert!(report.reachable_share() < 0.2);
    assert!(
        report
            .limitations
            .iter()
            .any(|line| line.contains("outside the reachable graph")),
        "the confidence gap is explained, not silent"
    );
}

#[test]
fn two_names_for_one_address_do_not_double_count() {
    let mut weak = sym("weakalias", "weakalias", 0x1900, 40, Some("libA.a"), "a.o");
    weak.sym_type = 'W';
    let global = sym("global", "global", 0x1900, 40, Some("libA.a"), "a.o");
    let roots = vec![root(&global)];
    let map = map_with(vec![weak, global], Vec::new(), roots);
    let report = retained_analysis(&map, 10);
    assert_eq!(report.sized_bytes, 40, "an alias never invents bytes");
    assert_eq!(report.reachable_nodes, 1);
    assert_eq!(
        report.top[0].name, "global",
        "the global binding wins the label"
    );
}

#[test]
fn no_roots_says_so_instead_of_claiming_precision() {
    let a = sym("a", "a", 0x1f00, 10, Some("libA.a"), "a.o");
    let map = map_with(vec![a], Vec::new(), Vec::new());
    let report = retained_analysis(&map, 10);
    assert_eq!(report.reachable_bytes, 0);
    assert_eq!(report.reachable_share(), 0.0);
    assert!(report.roots.is_empty());
    assert!(report.top.is_empty());
    assert!(
        report
            .limitations
            .iter()
            .any(|line| line.contains("no confirmed retention roots")),
        "an empty root set is reported as unavailable evidence"
    );
}

#[test]
fn the_text_block_carries_the_confidence_figure_and_the_removal_table() {
    let report: RetainedReport = retained_analysis(&diamond(), 3);
    let text = report.text();
    assert!(text.contains("reachable from 1 root(s)"));
    assert!(text.contains("100.0% confidence"));
    assert!(text.contains("retained bytes (removing the symbol frees all of it)"));
    assert!(text.contains("per-archive reachable bytes"));
    assert!(text.contains("libApp.a"));
}
