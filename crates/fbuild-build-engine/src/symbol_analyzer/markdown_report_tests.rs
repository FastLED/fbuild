//! Tests for the text/markdown report formatters and the alias notice.
//!
//! Split out of `tests.rs` so both modules stay under the per-file LOC
//! gate; the behaviour under test is unchanged.

use super::markdown::{
    MarkdownGraphOptions, SidecarOptions, format_markdown_report,
    format_markdown_report_with_graphs, write_sidecar_dot_files,
};
use super::*;

// ---- markdown formatter ----

#[test]
fn format_markdown_report_emits_tables() {
    use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes};
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: Some("fw.map".into()),
        total_flash: 100,
        total_ram: 50,
        image_flash: Some(100),
        static_ram: Some(50),
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![
            FineGrainedSymbol {
                aliases: Vec::new(),
                mangled: "_Z3fooi".into(),
                demangled: "foo(int)".into(),
                address: 0x1000,
                size: 100,
                sym_type: 'T',
                size_inferred: false,
                region: fbuild_core::MemoryRegion::Flash,
                in_image: true,
                in_ram: false,
                archive: Some("libA.a".into()),
                object: Some("foo.o".into()),
                shares: Vec::new(),
                output_section: Some(".flash.text".into()),
                source: "nm".into(),
                referenced_by: Vec::new(),
                references_to: Vec::new(),
                called_by: Vec::new(),
            },
            FineGrainedSymbol {
                aliases: Vec::new(),
                mangled: "_Z3barv".into(),
                demangled: "bar()".into(),
                address: 0x2000,
                size: 50,
                sym_type: 'B',
                size_inferred: false,
                region: fbuild_core::MemoryRegion::Ram,
                in_image: false,
                in_ram: true,
                archive: Some("libB.a".into()),
                object: Some("bar.o".into()),
                shares: Vec::new(),
                output_section: Some(".dram0.bss".into()),
                source: "nm".into(),
                referenced_by: Vec::new(),
                references_to: Vec::new(),
                called_by: Vec::new(),
            },
        ],
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report(&map, 5);
    assert!(md.contains("# Symbol analysis: `fw.elf`"));
    assert!(md.contains("**Map file**: `fw.map`"));
    assert!(md.contains("- Flash: 100 B, 100 B in 1 symbols"), "{md}");
    assert!(md.contains("- Static RAM: 50 B, 50 B in 1 symbols"), "{md}");
    assert!(md.contains("## Top 1 flash symbols"));
    assert!(md.contains("| 100 | libA.a | foo.o | .flash.text | nm | - | `foo(int)` |"));
    assert!(md.contains("## Top 1 ram symbols"));
    assert!(md.contains("| 50 | libB.a | bar.o | .dram0.bss | nm | - | `bar()` |"));
    assert!(md.contains("## Bytes by archive"));
    assert!(md.contains("| 100 | libA.a |"));
}

#[test]
fn format_markdown_report_escapes_pipes_in_symbol_names() {
    use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes};
    // operator|| is a real C++ name shape that demangles with pipes.
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 10,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "_ZorRKiS_".into(),
            demangled: "operator|(int const&, int const&)".into(),
            address: 0x1000,
            size: 10,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: None,
            object: None,
            shares: Vec::new(),
            output_section: None,
            source: "nm".into(),
            referenced_by: Vec::new(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report(&map, 5);
    assert!(md.contains("operator\\|(int const&, int const&)"));
}

#[test]
fn format_markdown_report_renders_referenced_by_column() {
    // The motivating #459 case: a libc symbol like `_vfprintf_r`
    // shows its non-libc referencers so the agent can answer
    // "who pulled this in?" without spawning a separate query.
    use fbuild_core::symbol_analysis::{
        FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes, SymbolReference,
    };
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 11309,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "_vfprintf_r".into(),
            demangled: "_vfprintf_r".into(),
            address: 0x4000,
            size: 11309,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: Some("libc.a".into()),
            object: Some("libc_a-vfprintf.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: vec![
                SymbolReference {
                    archive: Some("libc.a".into()),
                    object: "libc_a-vprintf.o".into(),
                },
                SymbolReference {
                    archive: Some("libc.a".into()),
                    object: "libc_a-printf.o".into(),
                },
                SymbolReference {
                    archive: Some("libc.a".into()),
                    object: "libc_a-fprintf.o".into(),
                },
                SymbolReference {
                    archive: Some("liblog.a".into()),
                    object: "log_write.c.obj".into(),
                },
                SymbolReference {
                    archive: Some("libmbedcrypto.a".into()),
                    object: "sha512.c.obj".into(),
                },
            ],
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report(&map, 5);
    // Header includes the new column.
    assert!(
        md.contains("| Bytes | Archive | Object | Section | Source | Referenced by | Symbol |")
    );
    // Cell shows top-3 referencers + "(… and 2 more)" overflow.
    assert!(
        md.contains("libc.a(libc_a-vprintf.o), libc.a(libc_a-printf.o), libc.a(libc_a-fprintf.o), (… and 2 more)"),
        "expected top-3 + overflow in referenced_by cell, got:\n{md}"
    );
}

/// fbuild #463: when graph embedding is enabled, the top-N
/// symbols carry an inline `dot` fenced block under a
/// `<details>` summary. AI-friendliness is the design goal —
/// a fresh agent should be able to answer "what pulls in X?"
/// from `report.md` alone.
#[test]
fn markdown_report_with_graphs_embeds_dot_blocks_for_top_symbols() {
    use fbuild_core::symbol_analysis::{
        FineGrainedSymbol, FineGrainedSymbolMap, GraphConfig, SectionBytes, SymbolReference,
    };
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 11_309,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "_vfprintf_r".into(),
            demangled: "_vfprintf_r".into(),
            address: 0x4000,
            size: 11_309,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: Some("libc.a".into()),
            object: Some("libc_a-vfprintf.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: vec![SymbolReference {
                archive: Some("liblog.a".into()),
                object: "log_write.c.obj".into(),
            }],
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report_with_graphs(
        &map,
        5,
        &MarkdownGraphOptions {
            enabled: true,
            graph_top: 10,
            config: GraphConfig::default(),
        },
    );
    // #471 renamed this from "back-reference graphs" to
    // "symbol graphs" because the section now shows bidirectional
    // graphs (callers ← root → callees), not just backref.
    assert!(
        md.contains("## Top 1 symbol graphs"),
        "missing symbol-graph section header in:\n{md}"
    );
    assert!(
        md.contains("<details>")
            && md.contains("<summary>Bidirectional reference graph (incoming ← root → outgoing,"),
        "missing details summary in:\n{md}"
    );
    assert!(
        md.contains("```dot") && md.contains("digraph backref"),
        "missing fenced dot block in:\n{md}"
    );
    // Closure tag is present so the embedded block doesn't bleed
    // into the next section.
    assert!(md.contains("</details>"));
}

/// #471: the per-symbol section MUST embed a "Top callees"
/// dual-ranking sub-table when `references_to` is populated.
/// The sub-table shows the heaviest and the most-shared callees
/// side-by-side, so an AI optimisation pass can tell whether
/// to chase a fat callee or a popular hub.
#[test]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn markdown_report_emits_dual_ranked_callees_subtable() {
    use fbuild_core::symbol_analysis::{
        FineGrainedSymbol, FineGrainedSymbolMap, GraphConfig, SectionBytes, SymbolReference,
    };
    let root = FineGrainedSymbol {
        aliases: Vec::new(),
        mangled: "_Z13ClocklessIdf5v".into(),
        demangled: "ClocklessIdf5".into(),
        address: 0x1000,
        size: 10_000,
        sym_type: 'T',
        size_inferred: false,
        region: fbuild_core::MemoryRegion::Flash,
        in_image: true,
        in_ram: false,
        archive: Some("libFastLED.a".into()),
        object: Some("clockless_idf5.cpp.o".into()),
        shares: Vec::new(),
        output_section: Some(".flash.text".into()),
        source: "nm".into(),
        referenced_by: Vec::new(),
        references_to: vec![
            "esp_log_write".into(),
            "rmt_tx_start".into(),
            "fl_lerp8".into(),
            "small_helper_4".into(),
            "small_helper_5".into(),
        ],
        called_by: Vec::new(),
    };
    let callees = vec![
        FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "esp_log_write".into(),
            demangled: "esp_log_write".into(),
            address: 0x2000,
            size: 2_000,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: Some("libesp.a".into()),
            object: Some("log.c.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: (0..10)
                .map(|i| SymbolReference {
                    archive: None,
                    object: format!("caller_{i}.o"),
                })
                .collect(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        },
        FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "rmt_tx_start".into(),
            demangled: "rmt_tx_start".into(),
            address: 0x3000,
            size: 800,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: Some("libesp.a".into()),
            object: Some("rmt.c.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: vec![SymbolReference {
                archive: None,
                object: "main.cpp.o".into(),
            }],
            references_to: Vec::new(),
            called_by: Vec::new(),
        },
        FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "fl_lerp8".into(),
            demangled: "fl_lerp8".into(),
            address: 0x4000,
            size: 60,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: Some("libFastLED.a".into()),
            object: Some("math.cpp.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: Vec::new(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        },
    ];
    let mut all = vec![root];
    all.extend(callees);
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "test.elf".into(),
        map_path: None,
        total_flash: 12_860,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: all,
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report_with_graphs(
        &map,
        5,
        &MarkdownGraphOptions {
            enabled: true,
            graph_top: 10,
            config: GraphConfig::default(),
        },
    );
    assert!(
        md.contains("#### Top callees (dual ranking)"),
        "missing dual-ranking sub-table header in:\n{md}"
    );
    // esp_log_write is the heaviest callee (2000 B) AND the most
    // shared (10 callers). Must appear on both axes.
    assert!(md.contains("esp_log_write"));
    // The "by callee size" column header must mention size; the
    // "shared with" column header must mention sharing.
    assert!(md.contains("by callee size (B)"));
    assert!(md.contains("by callees shared with"));
    // The "other" bucket: 5 callees, top-3 each, intersection at
    // least esp_log_write, so other > 0.
    assert!(
        md.contains("more callees, see graph below"),
        "missing 'other' bucket row in:\n{md}"
    );
}

/// `format_markdown_report` (without `_with_graphs`) MUST NOT
/// embed graphs — protects pre-#463 markdown for callers that
/// haven't opted in.
#[test]
fn markdown_report_legacy_path_skips_graph_blocks() {
    use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes};
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 10,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "main".into(),
            demangled: "main".into(),
            address: 0x4000,
            size: 10,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: None,
            object: Some("main.cpp.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: Vec::new(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report(&map, 5);
    assert!(!md.contains("```dot"));
    assert!(!md.contains("back-reference graphs"));
}

#[test]
fn sidecar_dot_files_written_for_symbols_above_min_bytes() {
    use fbuild_core::symbol_analysis::{
        FineGrainedSymbol, FineGrainedSymbolMap, GraphConfig, SectionBytes,
    };
    let tmp = tempfile::tempdir().unwrap();
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 1_200,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![
            FineGrainedSymbol {
                aliases: Vec::new(),
                mangled: "big".into(),
                demangled: "big".into(),
                address: 0x1000,
                size: 1_000,
                sym_type: 'T',
                size_inferred: false,
                region: fbuild_core::MemoryRegion::Flash,
                in_image: true,
                in_ram: false,
                archive: None,
                object: Some("main.o".into()),
                shares: Vec::new(),
                output_section: Some(".text".into()),
                source: "nm".into(),
                referenced_by: Vec::new(),
                references_to: Vec::new(),
                called_by: Vec::new(),
            },
            FineGrainedSymbol {
                aliases: Vec::new(),
                mangled: "tiny".into(),
                demangled: "tiny".into(),
                address: 0x2000,
                size: 100,
                sym_type: 'T',
                size_inferred: false,
                region: fbuild_core::MemoryRegion::Flash,
                in_image: true,
                in_ram: false,
                archive: None,
                object: Some("main.o".into()),
                shares: Vec::new(),
                output_section: Some(".text".into()),
                source: "nm".into(),
                referenced_by: Vec::new(),
                references_to: Vec::new(),
                called_by: Vec::new(),
            },
        ],
        sections: Vec::<SectionBytes>::new(),
    };
    let written = write_sidecar_dot_files(
        &map,
        tmp.path(),
        &SidecarOptions {
            enabled: true,
            min_bytes: 500,
            config: GraphConfig::default(),
        },
    )
    .unwrap();
    assert_eq!(written, 1, "only `big` (1000 B) clears the 500 B threshold");
    // Locate the sidecar — rank 1 (largest), demangled "big".
    let graphs = tmp.path().join("graphs");
    assert!(graphs.is_dir());
    let entries: Vec<_> = std::fs::read_dir(&graphs).unwrap().collect();
    assert_eq!(entries.len(), 1);
    let path = entries[0].as_ref().unwrap().path();
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        name.starts_with("0001_") && name.ends_with(".dot"),
        "got {name}"
    );
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.starts_with("digraph"));
}

#[test]
fn sidecar_disabled_writes_nothing() {
    use fbuild_core::symbol_analysis::{
        FineGrainedSymbol, FineGrainedSymbolMap, GraphConfig, SectionBytes,
    };
    let tmp = tempfile::tempdir().unwrap();
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 1_000,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "x".into(),
            demangled: "x".into(),
            address: 0x1000,
            size: 1_000,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: None,
            object: Some("x.o".into()),
            shares: Vec::new(),
            output_section: Some(".text".into()),
            source: "nm".into(),
            referenced_by: Vec::new(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    };
    let written = write_sidecar_dot_files(
        &map,
        tmp.path(),
        &SidecarOptions {
            enabled: false,
            min_bytes: 0,
            config: GraphConfig::default(),
        },
    )
    .unwrap();
    assert_eq!(written, 0);
    // graphs/ dir should not have been created either.
    assert!(!tmp.path().join("graphs").exists());
}

#[test]
fn format_markdown_report_referenced_by_empty_renders_dash() {
    use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes};
    let map = FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 10,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: "main".into(),
            demangled: "main".into(),
            address: 0x4000,
            size: 10,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: None,
            object: Some("main.cpp.o".into()),
            shares: Vec::new(),
            output_section: Some(".flash.text".into()),
            source: "nm".into(),
            referenced_by: Vec::new(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    };
    let md = format_markdown_report(&map, 5);
    // The "Referenced by" cell is `-` when no cref data exists.
    assert!(
        md.contains("| 10 | (none) | main.cpp.o | .flash.text | nm | - | `main` |"),
        "expected dash in referenced_by cell, got:\n{md}"
    );
}

/// FastLED/fbuild#2657: a linker map with no `Cross Reference Table` block
/// must say so once in the report instead of silently rendering `-` for every
/// `Referenced by` cell.
#[test]
fn reports_state_once_when_the_map_has_no_cross_reference_table() {
    use fbuild_core::symbol_analysis::{AnalysisPass, AnalysisStatus, ReferenceAnalysis};
    let empty = || FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: ReferenceAnalysis::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: Some("fw.map".into()),
        total_flash: 0,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: Vec::new(),
        sections: Vec::new(),
    };

    let map = empty();
    assert!(lacks_cross_reference_table(&map));
    let text = format_text_report(&map, 5);
    assert_eq!(text.matches(NO_CREF_TABLE_NOTICE).count(), 1, "{text}");
    let md = format_markdown_report(&map, 5);
    assert_eq!(md.matches(NO_CREF_TABLE_NOTICE).count(), 1, "{md}");

    // A map that did carry the table stays quiet.
    let mut analyzed = empty();
    analyzed.reference_analysis.object_references = AnalysisPass {
        status: AnalysisStatus::Analyzed,
        ..Default::default()
    };
    assert!(!lacks_cross_reference_table(&analyzed));
    assert!(!format_text_report(&analyzed, 5).contains(NO_CREF_TABLE_NOTICE));
    assert!(!format_markdown_report(&analyzed, 5).contains(NO_CREF_TABLE_NOTICE));

    // No map at all is already reported by the attribution pass; this notice
    // is specifically about a map that lacks the table.
    let mut no_map = empty();
    no_map.map_path = None;
    assert!(!lacks_cross_reference_table(&no_map));
    assert!(!format_text_report(&no_map, 5).contains(NO_CREF_TABLE_NOTICE));
}

/// A canonical row that collapsed `nm`'s other names says so in both
/// reports, so a reader does not take the list as complete (#2683).
#[test]
fn alias_rows_are_announced_in_the_text_and_markdown_tables() {
    let map = fbuild_core::symbol_analysis::build_fine_grained_map(
        "x.elf".into(),
        None,
        vec![
            (0x100, 64, 'T', "kept_name".into()),
            (0x100, 64, 'T', "other_name".into()),
        ],
        vec!["kept_name".into(), "other_name".into()],
        vec![],
    );
    let text = format_text_report(&map, 5);
    assert!(text.contains("kept_name (+1 aliases)"), "{text}");
    let markdown = format_markdown_report(&map, 5);
    assert!(markdown.contains("`kept_name` (+1 aliases)"), "{markdown}");
}

// ---- sidecar graphs: reusing an output dir (FastLED/fbuild#2660 item 6) ----

/// A tiny map with exactly one symbol above any sane `min_bytes`, named
/// `name`, so two runs can be told apart by their `graphs/*.dot` files.
fn one_symbol_map(name: &str) -> fbuild_core::symbol_analysis::FineGrainedSymbolMap {
    use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes};
    FineGrainedSymbolMap {
        symbol_source: None,
        warnings: Vec::new(),
        reference_analysis: Default::default(),
        demangler: None,
        elf_path: "fw.elf".into(),
        map_path: None,
        total_flash: 1_000,
        total_ram: 0,
        image_flash: None,
        static_ram: None,
        output_sections: Vec::new(),
        rollups: Default::default(),
        attribution: Default::default(),
        symbols: vec![FineGrainedSymbol {
            aliases: Vec::new(),
            mangled: name.into(),
            demangled: name.into(),
            address: 0x1000,
            size: 1_000,
            sym_type: 'T',
            size_inferred: false,
            region: fbuild_core::MemoryRegion::Flash,
            in_image: true,
            in_ram: false,
            archive: None,
            object: Some("main.o".into()),
            shares: Vec::new(),
            output_section: Some(".text".into()),
            source: "nm".into(),
            referenced_by: Vec::new(),
            references_to: Vec::new(),
            called_by: Vec::new(),
        }],
        sections: Vec::<SectionBytes>::new(),
    }
}

/// The `graphs/` entry names, sorted, for an assertion that reads.
fn graph_entry_names(dir: &std::path::Path) -> Vec<String> {
    let graphs = dir.join("graphs");
    let mut names: Vec<String> = std::fs::read_dir(&graphs)
        .expect("graphs/ exists")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

/// A second report into the same `--output-dir` must not leave the first
/// run's graph behind: `graphs/` held 158 of 161 stale files in #2660, and
/// a reader cannot tell a stale `<rank>_<symbol>.dot` from a current one.
#[test]
fn sidecar_reuse_of_an_output_dir_drops_the_previous_runs_graphs() {
    let tmp = tempfile::tempdir().unwrap();
    let options = SidecarOptions {
        enabled: true,
        min_bytes: 0,
        config: fbuild_core::symbol_analysis::GraphConfig::default(),
    };
    let first = write_sidecar_dot_files(&one_symbol_map("alpha"), tmp.path(), &options).unwrap();
    assert_eq!(first, 1);
    assert_eq!(
        graph_entry_names(tmp.path()),
        vec!["0001_alpha.dot".to_string()]
    );

    let second = write_sidecar_dot_files(&one_symbol_map("beta"), tmp.path(), &options).unwrap();
    assert_eq!(second, 1, "the current report still writes its own graph");
    assert_eq!(
        graph_entry_names(tmp.path()),
        vec!["0001_beta.dot".to_string()],
        "alpha's graph is stale and must be gone"
    );
}

/// The cleanup is scoped to `*.dot` (any case): a file the user keeps in
/// `graphs/` is not the report's to delete.
#[test]
fn sidecar_cleanup_only_removes_dot_files() {
    let tmp = tempfile::tempdir().unwrap();
    let graphs = tmp.path().join("graphs");
    std::fs::create_dir_all(&graphs).unwrap();
    std::fs::write(graphs.join("0001_old.dot"), "digraph {}").unwrap();
    std::fs::write(graphs.join("0002_OLD.DOT"), "digraph {}").unwrap();
    std::fs::write(graphs.join("notes.txt"), "keep me").unwrap();

    let written = write_sidecar_dot_files(
        &one_symbol_map("fresh"),
        tmp.path(),
        &SidecarOptions {
            enabled: true,
            min_bytes: 0,
            config: fbuild_core::symbol_analysis::GraphConfig::default(),
        },
    )
    .unwrap();
    assert_eq!(written, 1);
    assert_eq!(
        graph_entry_names(tmp.path()),
        vec!["0001_fresh.dot".to_string(), "notes.txt".to_string()]
    );
}
