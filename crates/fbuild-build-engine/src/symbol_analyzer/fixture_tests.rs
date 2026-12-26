//! The report of real firmware against figures read with `readelf -S`
//! (FastLED/fbuild#2664).

use std::path::Path;

use fbuild_core::MemoryRegion;
use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::{FineGrainedSymbolMap, check_report};

use super::{AnalyzeConfig, analyze_elf, format_text_report};

pub(crate) fn unpack(dir: &Path, name: &str) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/symbols")
        .join(format!("{name}.zst"));
    let data = zstd::decode_all(std::fs::File::open(packed).unwrap()).unwrap();
    let path = NormalizedPath::new(dir.join(name));
    std::fs::write(&path, data).unwrap();
    path
}

async fn report(board: &str, with_map: bool) -> FineGrainedSymbolMap {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(dir.path(), &format!("{board}.elf"));
    let map = with_map.then(|| unpack(dir.path(), &format!("{board}.map")));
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

const BOARDS: [Expected; 3] = [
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
        total_ram: 21_708,
    },
    Expected {
        board: "ch32v003",
        image_flash: 10_824,
        static_ram: 616,
        total_ram: 596,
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

/// Each rule notices the fault it is there for.
#[tokio::test]
async fn the_checker_names_what_is_wrong() {
    type Damage = fn(&mut FineGrainedSymbolMap);
    let cases: [(Damage, &str); 7] = [
        (|m| m.image_flash = Some(1), "image_flash is"),
        (|m| m.static_ram = None, "static_ram is"),
        (|m| m.total_flash = u64::MAX, "is more than the image"),
        (
            |m| m.output_sections[0].unattributed += 1,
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

fn config(elf: &Path) -> AnalyzeConfig<'_> {
    AnalyzeConfig {
        elf_path: elf,
        map_path: None,
        nm_path: None,
        cppfilt_path: None,
        objdump_path: None,
    }
}

/// Every part that is missing is named in the report (FastLED/fbuild#2680).
#[tokio::test]
async fn missing_parts_are_named_in_both_report_formats() {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(dir.path(), "uno.elf");
    let map = unpack(dir.path(), "uno.map");
    // Exists, but is not a program.
    let broken_tool = Path::new(&*map);
    let report = analyze_elf(AnalyzeConfig {
        map_path: Some(&map),
        cppfilt_path: Some(broken_tool),
        objdump_path: Some(broken_tool),
        ..config(&elf)
    })
    .await
    .unwrap();
    let text = format_text_report(&report, 5);
    let markdown = super::format_markdown_report(&report, 5);
    for part in [
        "using the built-in demangler",
        "no cross-reference table",
        "callers and callees are incomplete",
    ] {
        assert!(
            report.warnings.iter().any(|w| w.contains(part)),
            "{part}: {:?}",
            report.warnings
        );
        assert!(text.contains(part), "{text}");
        assert!(markdown.contains(part), "{markdown}");
    }
    let report = analyze_elf(config(&elf)).await.unwrap();
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("no objdump"));
}

/// Take the symbol table away, as `strip` does.
fn strip(elf: &Path) {
    let mut bytes = std::fs::read(elf).unwrap();
    let word = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let half = |b: &[u8], at: usize| u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) as usize;
    // ELF32: e_shoff, e_shentsize, e_shnum; in a header sh_type is at 4.
    let (table, entry, count) = (word(&bytes, 32), half(&bytes, 46), half(&bytes, 48));
    for header in (0..count).map(|i| table + i * entry) {
        if word(&bytes, header + 4) == object::elf::SHT_SYMTAB as usize {
            bytes[header + 4..header + 8].fill(0);
        }
    }
    std::fs::write(elf, bytes).unwrap();
}

#[tokio::test]
async fn a_stripped_elf_is_named_as_the_reason_for_a_small_report() {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(dir.path(), "uno.elf");
    let map = unpack(dir.path(), "uno.map");
    strip(&elf);
    let report = analyze_elf(AnalyzeConfig {
        map_path: Some(&map),
        ..config(&elf)
    })
    .await
    .unwrap();
    let first = &report.warnings[0];
    assert!(first.contains("no symbol table"), "{first}");
    assert!(first.contains("of 3582 B of flash"), "{first}");
}

#[tokio::test]
async fn a_file_that_is_not_a_linked_elf_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let elf = unpack(dir.path(), "uno.elf");
    let bytes = std::fs::read(&elf).unwrap();
    let mut no_segments = bytes.clone();
    no_segments[44..46].fill(0); // e_phnum
    for (name, content) in [
        ("hex", &b":100000000C9434000C9446000C9446000C9446006A\n"[..]),
        ("empty", b""),
        ("truncated", &bytes[..bytes.len() / 2]),
        ("an object file", &no_segments),
    ] {
        std::fs::write(&elf, content).unwrap();
        let error = analyze_elf(config(&elf)).await.err();
        let error = error.unwrap_or_else(|| panic!("{name}")).to_string();
        assert!(error.contains("ELF file is needed"), "{error}");
    }
}
