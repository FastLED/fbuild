use super::markdown::{
    MarkdownGraphOptions, SidecarOptions, format_markdown_report,
    format_markdown_report_with_graphs, write_sidecar_dot_files,
};
use super::*;

#[test]
fn derive_cppfilt_prefix() {
    let nm = PathBuf::from("/tools/xtensa-esp32s3-elf-nm.exe");
    let cppfilt = derive_cppfilt_path(&nm);
    assert!(
        cppfilt
            .to_string_lossy()
            .ends_with("xtensa-esp32s3-elf-c++filt.exe"),
        "got {}",
        cppfilt.display()
    );
}

#[test]
fn derive_cppfilt_preserves_ape_com_suffix() {
    let nm = PathBuf::from("/tools/xtensa-esp32s3-elf-nm.com");
    assert_eq!(
        derive_cppfilt_path(&nm),
        PathBuf::from("/tools/xtensa-esp32s3-elf-c++filt.com")
    );
}

#[test]
fn derive_cppfilt_no_prefix() {
    let nm = PathBuf::from("/usr/bin/nm");
    let cppfilt = derive_cppfilt_path(&nm);
    assert_eq!(cppfilt, PathBuf::from("/usr/bin/c++filt"));
}

// ---- build_info / project discovery ----

#[test]
fn elf_from_build_info_pio_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let bi = tmp.path().join("build_info.json");
    std::fs::write(
        &bi,
        r#"{ "esp32s3": { "prog_path": "C:/path/firmware.elf" } }"#,
    )
    .unwrap();
    let elf = elf_from_build_info(&bi, None).unwrap();
    assert_eq!(elf, PathBuf::from("C:/path/firmware.elf"));
}

#[test]
fn elf_from_build_info_flat_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let bi = tmp.path().join("build_info.json");
    std::fs::write(&bi, r#"{ "prog_path": "/x/y/firmware.elf" }"#).unwrap();
    let elf = elf_from_build_info(&bi, None).unwrap();
    assert_eq!(elf, PathBuf::from("/x/y/firmware.elf"));
}

#[test]
fn elf_from_build_info_missing_field() {
    let tmp = tempfile::tempdir().unwrap();
    let bi = tmp.path().join("build_info.json");
    std::fs::write(&bi, r#"{ "esp32s3": { "cc_path": "/x" } }"#).unwrap();
    assert!(elf_from_build_info(&bi, None).is_none());
}

#[test]
fn discover_elf_picks_build_info_first() {
    let tmp = tempfile::tempdir().unwrap();
    let elf_path = tmp.path().join("real_target").join("firmware.elf");
    std::fs::create_dir_all(elf_path.parent().unwrap()).unwrap();
    std::fs::write(&elf_path, b"").unwrap();
    let bi = tmp.path().join("build_info.json");
    std::fs::write(
        &bi,
        format!(
            r#"{{ "x": {{ "prog_path": "{}" }} }}"#,
            // FastLED/fbuild#911 — path-shape slash normalization goes
            // through `NormalizedPath::display_slash()`.
            fbuild_core::path::NormalizedPath::from(elf_path.as_path()).display_slash()
        ),
    )
    .unwrap();
    // Also create a competing .elf elsewhere; build_info should win.
    let competing = tmp.path().join("decoy.elf");
    std::fs::write(&competing, b"").unwrap();
    let found = discover_elf_in_project(tmp.path()).unwrap();
    assert_eq!(found.canonicalize().ok(), elf_path.canonicalize().ok());
}

#[test]
fn discover_elf_falls_back_to_loose_elf() {
    let tmp = tempfile::tempdir().unwrap();
    let elf_path = tmp.path().join("firmware.elf");
    std::fs::write(&elf_path, b"").unwrap();
    let found = discover_elf_in_project(tmp.path()).unwrap();
    assert_eq!(found.canonicalize().ok(), elf_path.canonicalize().ok());
}

#[test]
fn discover_elf_returns_none_when_nothing_found() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(discover_elf_in_project(tmp.path()).is_none());
}

/// FastLED/fbuild#1144 (real ESP32-C6): fbuild's `build_info.json` points
/// `prog_path` at the **flashable** `firmware.bin`, so discovery used to hand
/// `nm`/`gdb` a raw binary (`file format not recognized`). The linked ELF
/// sits beside it and must be what comes back.
#[test]
fn build_info_prog_path_pointing_at_a_bin_resolves_the_sibling_elf() {
    let tmp = tempfile::tempdir().unwrap();
    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    let bin = release.join("firmware.bin");
    let elf = release.join("firmware.elf");
    std::fs::write(&bin, b"\x7fELF-not-really-a-bin").unwrap();
    std::fs::write(&elf, b"\x7fELF").unwrap();
    let bi = tmp.path().join("build_info.json");
    std::fs::write(
        &bi,
        format!(
            r#"{{ "esp32c6": {{ "prog_path": "{}" }} }}"#,
            fbuild_core::path::NormalizedPath::from(bin.as_path()).display_slash()
        ),
    )
    .unwrap();

    let found = elf_from_build_info(&bi, None).expect("the ELF beside the .bin");
    assert_ne!(
        found, bin,
        "a .bin prog_path must never be returned as an ELF"
    );
    assert_eq!(found, elf);

    // ...and the public discovery path agrees.
    let discovered = discover_elf_in_project(tmp.path()).expect("discovery finds the ELF");
    assert_eq!(discovered, elf);
}

/// A `prog_path` that names a differently-stemmed image (`app.bin`) still
/// resolves through `firmware.elf`, the name both fbuild and PlatformIO use.
#[test]
fn build_info_bin_prog_path_falls_back_to_firmware_elf_in_its_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    let bin = release.join("app.bin");
    let elf = release.join("firmware.elf");
    std::fs::write(&bin, b"\x7fELF-not-really-a-bin").unwrap();
    std::fs::write(&elf, b"\x7fELF").unwrap();
    let bi = tmp.path().join("build_info.json");
    std::fs::write(
        &bi,
        format!(
            r#"{{ "prog_path": "{}" }}"#,
            fbuild_core::path::NormalizedPath::from(bin.as_path()).display_slash()
        ),
    )
    .unwrap();
    assert_eq!(elf_from_build_info(&bi, None), Some(elf));
}

/// With no ELF beside the image, the build_info step must yield nothing so
/// the `.fbuild/build/**` walk can find the real ELF — a `prog_path` of
/// `.../release/firmware.bin` whose directory is gone is the production shape
/// after a cache clean.
#[test]
fn build_info_bin_prog_path_without_a_sibling_falls_through_to_the_build_walk() {
    let tmp = tempfile::tempdir().unwrap();
    let built = tmp
        .path()
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join(fbuild_paths::BUILD_DIR_NAME)
        .join("esp32c6")
        .join("release");
    std::fs::create_dir_all(&built).unwrap();
    let elf = built.join("firmware.elf");
    std::fs::write(&elf, b"\x7fELF").unwrap();
    let staged = tmp.path().join("staged").join("firmware.bin");
    let bi = tmp.path().join("build_info.json");
    std::fs::write(
        &bi,
        format!(
            r#"{{ "prog_path": "{}" }}"#,
            fbuild_core::path::NormalizedPath::from(staged.as_path()).display_slash()
        ),
    )
    .unwrap();

    assert_eq!(elf_from_build_info(&bi, None), None);
    assert_eq!(discover_elf_in_project(tmp.path()), Some(elf));
}

// ---- markdown formatter ----

#[test]
fn format_markdown_report_emits_tables() {
    use fbuild_core::symbol_analysis::{FineGrainedSymbol, FineGrainedSymbolMap, SectionBytes};
    let map = FineGrainedSymbolMap {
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
                mangled: "_Z3fooi".into(),
                demangled: "foo(int)".into(),
                address: 0x1000,
                size: 100,
                sym_type: 'T',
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
                mangled: "_Z3barv".into(),
                demangled: "bar()".into(),
                address: 0x2000,
                size: 50,
                sym_type: 'B',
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
            mangled: "_ZorRKiS_".into(),
            demangled: "operator|(int const&, int const&)".into(),
            address: 0x1000,
            size: 10,
            sym_type: 'T',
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
            mangled: "_vfprintf_r".into(),
            demangled: "_vfprintf_r".into(),
            address: 0x4000,
            size: 11309,
            sym_type: 'T',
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
            mangled: "_vfprintf_r".into(),
            demangled: "_vfprintf_r".into(),
            address: 0x4000,
            size: 11_309,
            sym_type: 'T',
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
        mangled: "_Z13ClocklessIdf5v".into(),
        demangled: "ClocklessIdf5".into(),
        address: 0x1000,
        size: 10_000,
        sym_type: 'T',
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
            mangled: "esp_log_write".into(),
            demangled: "esp_log_write".into(),
            address: 0x2000,
            size: 2_000,
            sym_type: 'T',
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
            mangled: "rmt_tx_start".into(),
            demangled: "rmt_tx_start".into(),
            address: 0x3000,
            size: 800,
            sym_type: 'T',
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
            mangled: "fl_lerp8".into(),
            demangled: "fl_lerp8".into(),
            address: 0x4000,
            size: 60,
            sym_type: 'T',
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
            mangled: "main".into(),
            demangled: "main".into(),
            address: 0x4000,
            size: 10,
            sym_type: 'T',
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
                mangled: "big".into(),
                demangled: "big".into(),
                address: 0x1000,
                size: 1_000,
                sym_type: 'T',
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
                mangled: "tiny".into(),
                demangled: "tiny".into(),
                address: 0x2000,
                size: 100,
                sym_type: 'T',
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
            mangled: "x".into(),
            demangled: "x".into(),
            address: 0x1000,
            size: 1_000,
            sym_type: 'T',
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
            mangled: "main".into(),
            demangled: "main".into(),
            address: 0x4000,
            size: 10,
            sym_type: 'T',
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

// ---- FastLED/fbuild#1456: image_flash from section headers ----

fn write_sectioned_elf(path: &Path) {
    use object::write::Object;
    use object::{Architecture, BinaryFormat, Endianness, SectionKind};
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
    let text = obj.add_section(Vec::new(), b".flash.text".to_vec(), SectionKind::Text);
    obj.append_section_data(text, &[0u8; 0x100], 4);
    let rodata = obj.add_section(
        Vec::new(),
        b".flash.rodata".to_vec(),
        SectionKind::ReadOnlyData,
    );
    obj.append_section_data(rodata, &[0u8; 0x30], 4);
    let data = obj.add_section(Vec::new(), b".dram0.data".to_vec(), SectionKind::Data);
    obj.append_section_data(data, &[0u8; 0x10], 4);
    // NOBITS: occupies RAM at run time but no image bytes.
    let bss = obj.add_section(
        Vec::new(),
        b".dram0.bss".to_vec(),
        SectionKind::UninitializedData,
    );
    obj.append_section_bss(bss, 0x400, 4);
    // Non-allocated metadata never reaches the image.
    let dbg = obj.add_section(Vec::new(), b".debug_info".to_vec(), SectionKind::Debug);
    obj.append_section_data(dbg, &[0u8; 0x80], 1);
    std::fs::write(path, obj.write().unwrap()).unwrap();
}

#[test]
fn elf_image_sums_allocated_sections_with_contents() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("fw.elf");
    write_sectioned_elf(&elf);
    let image = elf_image::ElfImage::read(&elf).unwrap();
    assert_eq!(image.sections.image_bytes(), 0x100 + 0x30 + 0x10);
    assert_eq!(image.sections.ram_bytes(), 0x10 + 0x400);
}

#[test]
fn elf_image_rejects_other_files_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let hex = tmp.path().join("fw.hex");
    std::fs::write(&hex, b":100000000C9462000C948A00\n").unwrap();
    let error = elf_image::ElfImage::read(&hex).err().unwrap().to_string();
    assert!(error.contains("an ELF file is needed"), "{error}");
}

#[test]
fn read_unsized_symbols_lists_zero_size_entries_only() {
    use object::write::{Object, Symbol, SymbolSection};
    use object::{
        Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
    };
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
    let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
    obj.append_section_data(text, &[0u8; 0x40], 4);
    for (name, value, size) in [("label", 0u64, 0u64), ("func", 0x10, 0x30)] {
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value,
            size,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
    }
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("fw.elf");
    std::fs::write(&elf, obj.write().unwrap()).unwrap();
    let zero_sized = read_unsized_symbols(&elf).unwrap();
    assert!(zero_sized.contains(&(0, "label".to_string())));
    assert!(!zero_sized.iter().any(|(_, n)| n == "func"));
}

/// FastLED/fbuild#2660 item 2: a copied project's `build_info.json` still names
/// the ORIGINAL tree's `prog_path`. Discovery must never analyse that ELF —
/// the copy's own output tree wins — or the report silently describes a
/// different build.
#[test]
fn discover_elf_ignores_a_prog_path_outside_the_project() {
    let original = tempfile::tempdir().unwrap();
    let copied = tempfile::tempdir().unwrap();
    let original_elf = original.path().join("release").join("firmware.elf");
    std::fs::create_dir_all(original_elf.parent().unwrap()).unwrap();
    std::fs::write(&original_elf, b"\x7fELF").unwrap();

    let own = copied
        .path()
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join(fbuild_paths::BUILD_DIR_NAME)
        .join("uno")
        .join("release")
        .join("firmware.elf");
    std::fs::create_dir_all(own.parent().unwrap()).unwrap();
    std::fs::write(&own, b"\x7fELF").unwrap();

    let bi = copied.path().join("build_info.json");
    std::fs::write(
        &bi,
        format!(
            r#"{{"uno":{{"prog_path":"{}"}}}}"#,
            fbuild_core::path::NormalizedPath::from(original_elf.as_path()).display_slash()
        ),
    )
    .unwrap();

    assert_eq!(discover_elf_in_project(copied.path()), Some(own));
}

/// #2660 item 3: with several environments built in one directory, the named
/// environment chooses its own ELF instead of the newest one.
#[test]
fn discover_elf_for_environment_picks_that_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let mut built = Vec::new();
    for env in ["uno", "esp32"] {
        let elf = tmp
            .path()
            .join(fbuild_paths::FBUILD_DIR_NAME)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join(env)
            .join("release")
            .join("firmware.elf");
        std::fs::create_dir_all(elf.parent().unwrap()).unwrap();
        std::fs::write(&elf, b"\x7fELF").unwrap();
        built.push(elf);
    }

    assert_eq!(
        discover_elf_in_project_for_environment(tmp.path(), Some("esp32")),
        Some(built[1].clone())
    );
    assert_eq!(
        discover_elf_in_project_for_environment(tmp.path(), Some("uno")),
        Some(built[0].clone())
    );
    assert!(discover_elf_in_project(tmp.path()).is_some());
}

/// #2660 item 3: `prog_path`s are filtered to the requested environment, in
/// metadata (key) order, and the flat single-environment shape still answers.
#[test]
fn build_info_prog_paths_follow_the_named_environment() {
    let value = serde_json::json!({
        "uno": {"prog_path": "a/firmware.hex"},
        "esp": {"prog_path": "b/firmware.bin"}
    });
    assert_eq!(
        build_info_prog_paths(&value, Some("esp")),
        vec!["b/firmware.bin"]
    );
    assert_eq!(
        build_info_prog_paths(&value, None),
        vec!["b/firmware.bin", "a/firmware.hex"]
    );
    let flat = serde_json::json!({"prog_path": "flat/firmware.bin"});
    assert_eq!(
        build_info_prog_paths(&flat, Some("uno")),
        vec!["flat/firmware.bin"]
    );
}
