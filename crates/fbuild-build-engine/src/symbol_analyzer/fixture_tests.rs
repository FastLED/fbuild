//! The report of real firmware against figures read with `readelf -S`
//! (FastLED/fbuild#2664).

use fbuild_core::MemoryRegion;
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::{FineGrainedSymbolMap, check_report};

use super::{AnalyzeConfig, analyze_elf, format_markdown_report, format_text_report};

fn unpack(dir: &tempfile::TempDir, name: &str) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/symbols")
        .join(format!("{name}.zst"));
    let data = zstd::decode_all(std::fs::File::open(packed).unwrap()).unwrap();
    let path = NormalizedPath::new(dir.path().join(name));
    std::fs::write(&path, data).unwrap();
    path
}

async fn report(board: &str, with_map: bool) -> FineGrainedSymbolMap {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(&dir, &format!("{board}.elf"));
    let map = with_map.then(|| unpack(&dir, &format!("{board}.map")));
    let mut report = analyze_elf(AnalyzeConfig {
        elf_path: &elf,
        map_path: map.as_deref(),
        nm_path: None,
        cppfilt_path: None,
        objdump_path: None,
    })
    .await
    .unwrap();
    // The only parts that depend on the temporary directory.
    report.elf_path.clear();
    report.map_path = None;
    report
}

struct Expected {
    board: &'static str,
    image_flash: u64,
    static_ram: u64,
    /// Used by FastLED's budget files: must not move by accident.
    total_ram: u64,
}

const BOARDS: [Expected; 4] = [
    Expected {
        board: "uno",
        image_flash: 3_582,
        static_ram: 110,
        total_ram: 110,
    },
    Expected {
        board: "teensy41",
        image_flash: 46_080,
        static_ram: 49_772,
        // Exclude the writable-flagged XIP boot header: FlexSPI_NOR_Config
        // (512), ImageVectorTable (32) and BootData (12). The last byte is the
        // `_sbss` label, which the ELF gives no size: its inferred extent is
        // the 2 bytes up to the next label, 1 of which no row covered
        // (FastLED/fbuild#2682).
        total_ram: 21_153,
    },
    Expected {
        board: "ch32v003",
        image_flash: 10_824,
        static_ram: 616,
        total_ram: 596,
    },
    Expected {
        board: "lpc804",
        image_flash: 1_904,
        static_ram: 1_320,
        // 34 B of vectors and init code; `.heap_stack` reserves 1_280 B of
        // RAM that no row owns, so it is padding, not a label's extent.
        total_ram: 34,
    },
];

#[tokio::test]
async fn real_firmware_reports_are_sound_with_and_without_a_map() {
    for expected in BOARDS {
        for with_map in [true, false] {
            let report = report(expected.board, with_map).await;
            let what = format!("{} map={with_map}", expected.board);
            assert_eq!(check_report(&report), Vec::<String>::new(), "{what}");
            assert_eq!(report.image_flash, Some(expected.image_flash), "{what}");
            assert_eq!(report.static_ram, Some(expected.static_ram), "{what}");
            // Without a map there are no rows for unnamed pools.
            if with_map {
                assert_eq!(report.total_ram, expected.total_ram, "{what}");
            }
        }
    }
}

#[tokio::test]
async fn two_runs_give_the_same_json() {
    let json = async || serde_json::to_string(&report("teensy41", true).await).unwrap();
    assert_eq!(json().await, json().await);
}

/// The sections a list of known names used to hide (FastLED/fbuild#2663).
#[tokio::test]
async fn no_allocated_section_is_missing_from_the_roll_up() {
    let report = report("ch32v003", true).await;
    for name in [".init", ".init_array", ".text", ".data", ".bss"] {
        assert!(
            report.sections.iter().any(|s| s.output_section == name),
            "{name} has no row"
        );
    }
}

/// The image entry is a root whatever the ELF types it as
/// (FastLED/fbuild#2669): uno's `__vectors` and CH32V's `_start` are NOTYPE,
/// Teensy's `ImageVectorTable` is OBJECT, and the old Text-only rule found
/// none of them.
#[tokio::test]
async fn the_image_entry_is_a_retention_root() {
    for (board, name) in [
        ("uno", "__vectors"),
        ("teensy41", "ImageVectorTable"),
        ("ch32v003", "_start"),
    ] {
        let report = report(board, true).await;
        assert!(
            report
                .reference_analysis
                .roots
                .iter()
                .any(|r| r.symbol.name == name && r.kind == "entry_point"),
            "{board}: {name} is not an entry_point root: {:?} limits {:?}",
            report.reference_analysis.roots,
            report.reference_analysis.limitations
        );
    }
}

/// A vector table anchors the reset handlers even though it is not a function
/// (FastLED/fbuild#2669).
#[tokio::test]
async fn a_vector_table_is_a_retention_root() {
    let report = report("uno", true).await;
    let root = report
        .reference_analysis
        .roots
        .iter()
        .find(|r| r.symbol.name == "__vectors" && r.kind == "vector_table")
        .unwrap_or_else(|| {
            panic!(
                "__vectors must be a vector_table root: {:?} {:?}",
                report.reference_analysis.roots, report.reference_analysis.limitations
            )
        });
    // Zero-sized in `nm`, so the root carries the ELF provenance.
    assert_eq!(root.symbol.source, "elf");
}

/// Static constructors are only reachable through a constructor array
/// (FastLED/fbuild#2669).
#[tokio::test]
async fn constructor_arrays_are_retention_roots() {
    for (board, kind, name) in [
        ("ch32v003", "init_array", "_sub_I_65535_0.0"),
        ("teensy41", "init_array", "frame_dummy"),
        (
            "uno",
            "ctors",
            "_GLOBAL__sub_I__ZN2fl6detail12gDitherFrameE",
        ),
    ] {
        let report = report(board, true).await;
        assert!(
            report
                .reference_analysis
                .roots
                .iter()
                .any(|r| r.kind == kind && r.symbol.name == name),
            "{board}: {name} is not a {kind} root: {:?} limits {:?}",
            report.reference_analysis.roots,
            report.reference_analysis.limitations
        );
    }
}

/// EEPROM and fuses are programmed apart from flash (FastLED/fbuild#2688).
#[tokio::test]
async fn avr_eeprom_and_fuses_are_neither_flash_nor_ram() {
    let report = report("avr_nvm", false).await;
    assert_eq!(check_report(&report), Vec::<String>::new());
    let row = |name: &str| report.symbols.iter().find(|s| s.mangled == name).unwrap();
    for name in ["ee_table", "__fuse", "__lock"] {
        let row = row(name);
        assert_eq!(row.region, MemoryRegion::Nvm, "{name}");
        assert!(!row.in_image && !row.in_ram, "{name}");
    }
    let text = format_text_report(&report, 5);
    assert!(
        text.contains("Other memory: 68 B in .eeprom, .fuse, .lock"),
        "{text}"
    );
}

#[tokio::test]
async fn nvm_summary_counts_sections_even_without_symbols() {
    let mut report = report("avr_nvm", false).await;
    let alias = report
        .symbols
        .iter()
        .find(|s| s.mangled == "ee_table")
        .unwrap()
        .clone();
    report.symbols.push(alias);
    let expected = "Other memory: 68 B in .eeprom, .fuse, .lock";
    assert_eq!(super::nvm_summary(&report).as_deref(), Some(expected));
    report.symbols.clear();
    assert_eq!(super::nvm_summary(&report).as_deref(), Some(expected));
}

#[test]
fn external_nm_uses_elf_tls_offsets_only_for_tls_symbols() {
    let dir = tempfile::tempdir().unwrap();
    let elf = super::elf_image::ElfImage::read(&unpack(&dir, "rp2040_tls.elf")).unwrap();
    let mut rows = vec![
        (0, 4, 'D', "tls_set".into()),
        (4, 16, 'B', "tls_zero".into()),
        (0, 4, 'T', "code".into()),
    ];
    elf.normalize_tls(&mut rows);
    assert_eq!(
        rows,
        vec![
            (0x2000_12f8, 4, 'D', "tls_set".into()),
            (0, 4, 'T', "code".into())
        ]
    );
}

/// A thread-local symbol's value is an offset, not an address (#2688).
#[tokio::test]
async fn thread_local_symbols_are_placed_in_their_sections() {
    let report = report("rp2040_tls", false).await;
    assert_eq!(check_report(&report), Vec::<String>::new());
    let row = |name: &str| report.symbols.iter().find(|s| s.mangled == name);

    let initialised = row("tls_set").unwrap();
    assert_eq!(initialised.address, 0x2000_12f8);
    assert_eq!(initialised.output_section.as_deref(), Some(".tdata"));
    assert!(initialised.in_image && initialised.in_ram);

    // Only its section is listed: each thread gets its own copy.
    assert!(row("tls_zero").is_none());
    let tbss = report
        .output_sections
        .iter()
        .find(|s| s.name == ".tbss")
        .unwrap();
    assert_eq!((tbss.size, tbss.in_image, tbss.in_ram), (16, false, false));

    // `.bss` starts inside `.tbss`.
    let first = row("__stdio_exit_handler").unwrap();
    assert_eq!(first.output_section.as_deref(), Some(".bss"));
    assert_eq!(report.static_ram, Some(9_984));
}

/// The image is larger than the bytes its symbols explain, and the linker's
/// own padding is the biggest part of the gap on Teensy (FastLED/fbuild#2666):
/// `.text.headers` is the flash config block, aligned to 0x1400.
#[tokio::test]
async fn linker_padding_is_reported_on_the_section_it_sits_in() {
    let report = report("teensy41", true).await;
    assert_eq!(check_report(&report), Vec::<String>::new());
    let section = |name: &str| {
        report
            .output_sections
            .iter()
            .find(|s| s.name == name)
            .unwrap()
    };
    // 0xe00 before the IVT plus 0x3d4 before `.text.code`.
    assert_eq!(section(".text.headers").fill_bytes, 4_564);
    assert_eq!(section(".text.itcm").fill_bytes, 76);
    let padded: u64 = report
        .output_sections
        .iter()
        .filter(|s| s.in_image)
        .map(|s| s.fill_bytes)
        .sum();
    assert_eq!(padded, 5_545);
    // Padding is emitted bytes, so it is part of the image and explains part
    // of the gap to `total_flash` without being attributed to a symbol.
    let image: u64 = report
        .output_sections
        .iter()
        .filter(|s| s.in_image)
        .map(|s| s.size)
        .sum();
    assert_eq!(report.image_flash, Some(image));
    for s in &report.output_sections {
        assert_eq!(
            s.attributed + s.fill_bytes + s.unattributed,
            s.size,
            "{} does not add up",
            s.name
        );
    }
}

/// A reader must be able to tell a complete report from one that lost a
/// quarter of the image, so the per-section verdict is printed, not only
/// serialized (FastLED/fbuild#2666).
#[tokio::test]
async fn both_human_reports_list_every_section_with_its_unexplained_bytes() {
    let report = report("teensy41", true).await;
    let text = format_text_report(&report, 3);
    assert!(text.contains("--- Image sections ---"), "{text}");
    assert!(
        text.contains("PADDING") && text.contains("UNATTRIBUTED"),
        "{text}"
    );
    let row = text
        .lines()
        .find(|line| line.ends_with(".text.headers"))
        .unwrap_or_default();
    assert!(
        row.split_whitespace()
            .take(4)
            .eq(["5120", "556", "4564", "0"]),
        "{row}"
    );
    let markdown = format_markdown_report(&report, 3);
    assert!(markdown.contains("## Image sections"), "{markdown}");
    assert!(
        markdown.contains("| Section | Layout | Bytes | Attributed | Padding | Unattributed |"),
        "{markdown}"
    );
    assert!(
        markdown.contains("| .text.headers | flash | 5120 | 556 | 4564 | 0 |"),
        "{markdown}"
    );
}

/// Each rule notices the fault it is there for.
#[tokio::test]
async fn the_checker_names_what_is_wrong() {
    type Damage = fn(&mut FineGrainedSymbolMap);
    let cases: [(Damage, &str); 15] = [
        (|m| m.sections.clear(), "section contributions"),
        (|m| m.sections[0].bytes *= 2, "section contributions"),
        (
            |m| {
                let row = m
                    .symbols
                    .iter_mut()
                    .find(|s| s.in_image && !s.in_ram)
                    .unwrap();
                row.region = fbuild_core::MemoryRegion::Ram;
                m.recompute_totals();
            },
            "invalid region",
        ),
        (
            |m| {
                m.symbols[0].region = fbuild_core::MemoryRegion::Nvm;
                m.recompute_totals();
            },
            "invalid region",
        ),
        (|m| m.total_ram = u64::MAX, "total_ram is"),
        (|m| m.total_flash -= 1, "total_flash is"),
        (
            |m| {
                let section = m
                    .output_sections
                    .iter_mut()
                    .find(|s| s.attributed > 0)
                    .unwrap();
                section.attributed -= 1;
                section.unattributed += 1;
            },
            "symbol coverage",
        ),
        (|m| m.image_flash = Some(1), "image_flash is"),
        (|m| m.static_ram = None, "static_ram is"),
        (|m| m.total_flash = u64::MAX, "is more than the image"),
        (
            |m| m.output_sections[0].unattributed += 1,
            "is not its size",
        ),
        (
            |m| {
                // Padding counted twice: the section is now larger than its size.
                m.output_sections[0].fill_bytes += 1;
            },
            "is not its size",
        ),
        (|m| m.symbols[0].size = 1 << 30, "is not inside"),
        (|m| m.symbols[0].in_ram ^= true, "is placed differently"),
        (|m| m.symbols.reverse(), "not ordered by size"),
    ];
    let sound = report("uno", true).await;
    for (damage, expected) in cases {
        let mut report = sound.clone();
        damage(&mut report);
        let broken = check_report(&report);
        assert!(
            broken.iter().any(|line| line.contains(expected)),
            "{expected}: {broken:?}"
        );
    }
    let mut report = sound;
    report.symbols[0].output_section = Some(".gone".to_string());
    assert!(check_report(&report)[0].contains("not an allocated section"));
}

/// The report names what produced the rows (FastLED/fbuild#2680): an
/// in-process ELF parse says so in the header and in every row, and the
/// markdown sidecar repeats it.
#[tokio::test(flavor = "multi_thread")]
async fn the_report_names_the_symbol_table_it_was_read_from() {
    let report = report("uno", false).await;
    assert_eq!(
        report.symbol_source.as_deref(),
        Some(fbuild_core::symbol_analysis::SYMBOL_SOURCE_ELF)
    );
    assert!(!report.symbols.is_empty());
    assert!(
        report
            .symbols
            .iter()
            .all(|s| s.source == "elf" || s.source == "map-derived"),
        "rows: {:?}",
        report.symbols.iter().map(|s| &s.source).collect::<Vec<_>>()
    );
    assert!(
        format_text_report(&report, 5).contains("Symbols from: elf"),
        "{}",
        format_text_report(&report, 5)
    );
    assert!(
        format_markdown_report(&report, 5).contains("- **Symbols from**: `elf`"),
        "{}",
        format_markdown_report(&report, 5)
    );
}
