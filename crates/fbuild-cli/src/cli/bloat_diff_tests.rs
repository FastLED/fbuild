//! Unit tests for `fbuild bloat diff` (FastLED/fbuild#2654, #440).
//!
//! The comparison is pure, so most cases run on two hand-written
//! `report.json` bodies; the last test drives the real entry point over
//! files so the wiring (not just the helper) is proven.

use std::path::Path;

use fbuild_core::symbol_analysis::FineGrainedSymbolMap;

use super::*;

/// One report row. `address` is a dummy: the diff never reads it.
fn row(name: &str, archive: &str, size: u64, region: &str) -> String {
    format!(
        r#"{{"mangled":"{name}","demangled":"{name}","address":1,"size":{size},
        "sym_type":"t","region":"{region}","archive":"{archive}","object":"unit.o",
        "output_section":".text"}}"#
    )
}

fn report(rows: &[String], image_flash: u64, static_ram: u64) -> String {
    format!(
        r#"{{"elf_path":"fw.elf","map_path":null,"total_flash":{},
        "total_ram":{},"image_flash":{},"static_ram":{},"symbols":[{}]}}"#,
        image_flash,
        static_ram,
        image_flash,
        static_ram,
        rows.join(",")
    )
}

fn parse(json: &str) -> FineGrainedSymbolMap {
    serde_json::from_str(json).expect("fixture parses")
}

fn kinds(deltas: &[SymbolDelta]) -> Vec<(DeltaKind, String)> {
    deltas
        .iter()
        .map(|d| (d.kind, d.demangled.clone()))
        .collect()
}

#[test]
fn every_category_is_recognised_and_unchanged_rows_are_not_listed() {
    let a = parse(&report(
        &[
            row("kept", "libFastLED.a", 100, "flash"),
            row("gone", "libFastLED.a", 40, "flash"),
            row("grown", "libFastLED.a", 10, "flash"),
            row("shrank", "libFastLED.a", 90, "flash"),
        ],
        240,
        0,
    ));
    let b = parse(&report(
        &[
            row("kept", "libFastLED.a", 100, "flash"),
            row("grown", "libFastLED.a", 30, "flash"),
            row("shrank", "libFastLED.a", 60, "flash"),
            row("new", "libFastLED.a", 20, "flash"),
        ],
        210,
        0,
    ));

    let diff = compute_diff("a.json", "b.json", &a, &b);
    assert_eq!(
        kinds(&diff.deltas),
        vec![
            // largest absolute change first: -40, -30, then the two +20 rows
            (DeltaKind::Removed, "gone".to_string()),
            (DeltaKind::Shrunk, "shrank".to_string()),
            (DeltaKind::Grew, "grown".to_string()),
            (DeltaKind::Added, "new".to_string()),
        ]
    );
    assert_eq!(
        (diff.added, diff.removed, diff.grew, diff.shrunk),
        (1, 1, 1, 1)
    );
    // +20 (grown) +20 (new) -30 (shrank) -40 (gone) = -30
    assert_eq!(diff.net_flash, -30);
    assert_eq!(diff.net_ram, 0);
    assert_eq!(diff.image_flash_a, Some(240));
    assert_eq!(diff.image_flash_b, Some(210));
}

#[test]
fn identity_is_name_archive_object_so_a_move_is_not_a_resize() {
    let a = parse(&report(&[row("shared", "libA.a", 64, "flash")], 64, 0));
    let b = parse(&report(&[row("shared", "libB.a", 64, "flash")], 64, 0));

    let diff = compute_diff("a.json", "b.json", &a, &b);
    assert_eq!(
        kinds(&diff.deltas),
        vec![
            (DeltaKind::Removed, "shared".to_string()),
            (DeltaKind::Added, "shared".to_string()),
        ]
    );
    assert_eq!(diff.deltas[0].archive.as_deref(), Some("libA.a"));
    assert_eq!(diff.deltas[1].archive.as_deref(), Some("libB.a"));
    // A same-size move nets to zero across the two rows.
    assert_eq!(diff.net_flash, 0);
}

#[test]
fn ram_rows_land_in_the_ram_net_not_the_flash_net() {
    let a = parse(&report(&[row("cfg", "libA.a", 8, "ram")], 0, 8));
    let b = parse(&report(&[row("cfg", "libA.a", 16, "ram")], 0, 16));

    let diff = compute_diff("a.json", "b.json", &a, &b);
    assert_eq!(diff.net_ram, 8);
    assert_eq!(diff.net_flash, 0);
    assert_eq!(diff.deltas[0].region, fbuild_core::MemoryRegion::Ram);
}

#[test]
fn text_report_names_the_categories_and_the_net_change() {
    let a = parse(&report(&[row("gone", "libA.a", 40, "flash")], 40, 0));
    let b = parse(&report(&[row("new", "libA.a", 20, "flash")], 20, 0));

    let diff = compute_diff("a.json", "b.json", &a, &b);
    let text = format_diff_report(&diff, 25);
    assert!(text.contains("Image flash: 40 B -> 20 B (-20 B)"), "{text}");
    assert!(text.contains("+1 added, -1 removed"), "{text}");
    assert!(
        text.contains("Net over attributed rows: flash -20 B"),
        "{text}"
    );
    assert!(text.contains("removed gone 40"), "{text}");
    assert!(text.contains("added new 20"), "{text}");
}

#[test]
fn an_identical_report_says_nothing_changed() {
    let a = parse(&report(&[row("steady", "libA.a", 12, "flash")], 12, 0));
    let diff = compute_diff("a.json", "b.json", &a, &a);
    assert!(diff.deltas.is_empty());
    assert!(format_diff_report(&diff, 25).contains("No symbol changed."));
}

/// The real entry point over two files: proves the JSON read path, the
/// argv wiring and the `--json` write, not just the pure helper.
#[tokio::test]
async fn run_bloat_diff_writes_the_delta_report_from_two_report_json_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a_path = dir.path().join("a.json");
    let b_path = dir.path().join("b.json");
    let out_path = dir.path().join("delta.json");
    std::fs::write(
        &a_path,
        report(&[row("keep", "libA.a", 32, "flash")], 32, 0),
    )
    .expect("write a");
    std::fs::write(
        &b_path,
        report(&[row("keep", "libA.a", 48, "flash")], 48, 0),
    )
    .expect("write b");

    run_bloat_diff(
        a_path.to_string_lossy().into_owned(),
        b_path.to_string_lossy().into_owned(),
        None,
        None,
        None,
        None,
        25,
        Some(out_path.to_string_lossy().into_owned()),
    )
    .await
    .expect("diff runs");

    let body: String = std::fs::read_to_string(Path::new(&out_path)).expect("delta report");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(parsed["grew"], 1);
    assert_eq!(parsed["net_flash"], 16);
    assert_eq!(parsed["deltas"][0]["kind"], "grew");
    assert_eq!(parsed["deltas"][0]["size_a"], 32);
    assert_eq!(parsed["deltas"][0]["size_b"], 48);
}
