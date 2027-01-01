//! Unit tests for the report destination: the default directory chosen when
//! the user names none, and the writer both destinations share
//! (FastLED/fbuild#2654, phase 3 of #434 / #439).
//!
//! The last test drives `run_bloat_report` — the real `fbuild bloat <input>`
//! entry point — over a packaged ELF, so the wiring is proven, not just the
//! helpers.

use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::symbol_analysis::FineGrainedSymbolMap;
use fbuild_paths::{BUILD_DIR_NAME, FBUILD_DIR_NAME, get_project_build_root};

use super::{
    REPORT_SCHEMA_VERSION, ReportGraphFlags, ReportTools, STDOUT_PATH, default_report_dir,
    report_json, write_report_dir, write_report_json, writes_to_stdout,
};
use crate::cli::bloat_dispatch::run_bloat_report;

/// The graph flags `fbuild bloat <input>` uses: the `fbuild symbols`
/// defaults, no `--no-graph`.
fn default_flags() -> ReportGraphFlags<'static> {
    ReportGraphFlags {
        no_graph: true,
        graph_top: 10,
        min_bytes: 256,
        depth: "adaptive",
        fan_out: 5,
        collapse_archive: "",
        exclude_archive: "",
    }
}

fn empty_report() -> FineGrainedSymbolMap {
    serde_json::from_str(r#"{"elf_path":"fw.elf","total_flash":0,"total_ram":0,"symbols":[]}"#)
        .expect("fixture parses")
}

#[test]
fn a_project_input_lands_under_its_own_build_tree() {
    let project = tempfile::tempdir().expect("tempdir");
    let elf = NormalizedPath::new(project.path()).join("firmware.elf");

    let dir = default_report_dir(project.path(), elf.as_path(), Some("uno"));

    let expected = NormalizedPath::new(get_project_build_root(project.path()))
        .join("uno")
        .join("bloat-report");
    assert_eq!(dir, expected);
    // The layout, spelled out: `<project>/.fbuild/build/uno/bloat-report`.
    // Containment judged through the normalized comparison, not a raw
    // component-string prefix (#952).
    assert!(
        dir.relative_to(&NormalizedPath::new(project.path()))
            .is_some()
    );
    assert!(
        dir.as_path().ends_with(
            Path::new(FBUILD_DIR_NAME)
                .join("build")
                .join("uno")
                .join("bloat-report")
        )
    );
}

#[test]
fn the_elfs_build_directory_names_the_environment_when_no_flag_does() {
    let project = tempfile::tempdir().expect("tempdir");
    let elf = NormalizedPath::new(project.path())
        .join(FBUILD_DIR_NAME)
        .join(BUILD_DIR_NAME)
        .join("esp32s3/firmware.elf");

    let dir = default_report_dir(project.path(), elf.as_path(), None);

    assert_eq!(
        dir,
        NormalizedPath::new(get_project_build_root(project.path()))
            .join("esp32s3")
            .join("bloat-report")
    );
}

#[test]
fn an_elf_input_with_no_environment_segment_keeps_the_report_in_the_build_tree() {
    let project = tempfile::tempdir().expect("tempdir");
    let elf = NormalizedPath::new(project.path()).join("firmware.elf");

    let dir = default_report_dir(project.path(), elf.as_path(), None);

    assert_eq!(
        dir,
        NormalizedPath::new(get_project_build_root(project.path())).join("bloat-report")
    );
}

#[test]
fn a_bare_elf_keeps_the_report_beside_the_elf() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elf = NormalizedPath::new(dir.path()).join("firmware.elf");

    let out = default_report_dir(elf.as_path(), elf.as_path(), None);

    assert_eq!(out, NormalizedPath::new(dir.path()).join("bloat-report"));
}

#[tokio::test(flavor = "multi_thread")]
async fn writing_a_report_creates_the_directory_and_both_files() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = NormalizedPath::new(root.path()).join("nested/bloat-report");

    let written = write_report_dir(
        &empty_report(),
        dir.as_path(),
        10,
        &default_flags(),
        &ReportTools::default(),
    )
    .await
    .expect("write the report");

    assert_eq!(written.json.as_path(), dir.as_path().join("report.json"));
    assert_eq!(written.markdown.as_path(), dir.as_path().join("report.md"));
    assert!(written.json.as_path().is_file());
    assert!(written.markdown.as_path().is_file());
    // `no_graph` keeps the sidecars off, so CI that diffs only the JSON does
    // not collect a `graphs/` tree.
    assert_eq!(written.sidecar_graphs, 0);
    assert!(!dir.as_path().join("graphs").exists());

    let json = std::fs::read_to_string(written.json.as_path()).expect("read back");
    assert!(
        json.contains("\"symbols\""),
        "report.json is not a report: {json}"
    );
}

/// `--json <missing dir>/y.json` creates `y.json`'s parent, exactly as
/// `--output-dir` creates the directory it is handed (FastLED/fbuild#2660
/// item 6): one destination flag must not be stricter than the other about
/// its own parent.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_destination_creates_the_directory_it_names() {
    let root = tempfile::tempdir().expect("tempdir");
    let json = NormalizedPath::new(root.path()).join("fresh/deeper/y.json");

    write_report_json(&empty_report(), &json.to_string(), &ReportTools::default())
        .await
        .expect("write the report into a directory that does not exist yet");

    let body = std::fs::read_to_string(json.as_path()).expect("read back");
    assert!(
        body.contains("\"symbols\""),
        "y.json is not a report: {body}"
    );
}

/// The packaged UNO firmware the analyzer's own fixture tests read
/// (`crates/fbuild-build-engine/testdata/symbols`); unpacked here so the CLI
/// can analyze a real ELF without a toolchain.
fn unpack_uno(dir: &tempfile::TempDir) -> NormalizedPath {
    let packed = NormalizedPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fbuild-build-engine/testdata/symbols/uno.elf.zst");
    let data = zstd::decode_all(std::fs::File::open(packed.as_path()).expect("fixture opens"))
        .expect("fixture decodes");
    let elf = NormalizedPath::new(dir.path()).join("uno.elf");
    std::fs::write(elf.as_path(), data).expect("fixture writes");
    elf
}

#[tokio::test(flavor = "multi_thread")]
async fn the_report_shorthand_writes_the_default_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let elf = unpack_uno(&root);

    run_bloat_report(Some(elf.to_string()), None)
        .await
        .expect("the report shorthand runs");

    let out = NormalizedPath::new(root.path()).join("bloat-report");
    let json = out.join("report.json");
    let markdown = out.join("report.md");
    assert!(json.as_path().is_file(), "no report.json at {json}");
    assert!(markdown.as_path().is_file(), "no report.md at {markdown}");

    let written: FineGrainedSymbolMap =
        serde_json::from_str(&std::fs::read_to_string(json.as_path()).expect("read report.json"))
            .expect("report.json parses");
    assert!(
        !written.symbols.is_empty(),
        "the default report carries no symbols"
    );
}

/// `--json -` names stdout, not a file called `-` (FastLED/fbuild#2660 item 5).
/// Only a bare dash counts: `./-` and `-/report.json` are ordinary paths.
#[test]
fn only_a_bare_dash_names_stdout() {
    assert!(writes_to_stdout(STDOUT_PATH));
    assert!(writes_to_stdout("-"));
    assert!(!writes_to_stdout("./-"));
    assert!(!writes_to_stdout("-/report.json"));
    assert!(!writes_to_stdout("report.json"));
    assert!(!writes_to_stdout(""));
}

/// The stdout writer and the file writer share one body, so a pipeline and a
/// later `fbuild bloat diff` read the same document.
#[test]
fn the_stdout_body_is_the_report_json() {
    let report = empty_report();
    let body = report_json(&report, &ReportTools::default()).expect("the report serializes");
    let parsed: FineGrainedSymbolMap = serde_json::from_str(&body).expect("the body is the report");
    assert_eq!(parsed.elf_path, report.elf_path);
    assert_eq!(parsed.symbols.len(), report.symbols.len());
}

/// `--json` names the report's own schema and the binary that wrote it, so a
/// consumer can tell two formats apart without guessing (FastLED/fbuild#2660
/// item 7).
#[test]
fn the_document_names_its_schema_version_and_the_binary() {
    let body = report_json(&empty_report(), &ReportTools::default()).expect("serializes");
    let document: serde_json::Value = serde_json::from_str(&body).expect("parses");
    assert_eq!(
        document["schema_version"],
        serde_json::json!(REPORT_SCHEMA_VERSION)
    );
    let version = document["fbuild_version"]
        .as_str()
        .expect("fbuild_version is a string");
    assert!(
        !version.is_empty() && version != "unknown",
        "fbuild_version must name the binary: {version}"
    );
    assert!(
        document["symbols"].is_array(),
        "the analyzer's own fields stay at the top level: {body}"
    );
}

/// A tool that ran is recorded with the path that ran; one that did not is
/// `null` — the ELF's own symbol table, not a silent fallback (FastLED/fbuild#2660
/// item 7).
#[test]
fn tools_names_the_paths_that_ran_and_nulls_the_rest() {
    let tools = ReportTools {
        nm: Some(std::path::Path::new("/toolchain/bin/xtensa-esp32s3-elf-nm")),
        cppfilt: None,
        objdump: None,
    };
    let body = report_json(&empty_report(), &tools).expect("serializes");
    let document: serde_json::Value = serde_json::from_str(&body).expect("parses");
    assert_eq!(
        document["tools"]["nm"],
        serde_json::json!("/toolchain/bin/xtensa-esp32s3-elf-nm")
    );
    assert!(document["tools"]["cppfilt"].is_null());
    assert!(document["tools"]["objdump"].is_null());
    assert_eq!(
        document.as_object().expect("object").len(),
        serde_json::from_str::<serde_json::Value>(
            &report_json(&empty_report(), &ReportTools::default()).expect("serializes")
        )
        .expect("parses")
        .as_object()
        .expect("object")
        .len(),
        "the provenance adds keys, never removes one"
    );
}
