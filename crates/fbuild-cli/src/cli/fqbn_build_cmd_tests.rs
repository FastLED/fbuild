//! Tests for the `--build` report (FastLED/fbuild#1298 follow-up 5).
//!
//! The build itself is the engine's and is tested there; this layer only turns
//! an outcome into lines or a document, so the tests drive the renderers with a
//! hand-built outcome — the same shape [`crate::cli::fqbn_build_cmd::run`]
//! receives.

use fbuild_build::fqbn_build::{BuildFailure, BuildOutcome};

use super::{BuildRunCli, render_json, render_text};
use crate::cli::fqbn_cmd::FqbnQuery;

fn query<'a>(raw: &'a str) -> FqbnQuery<'a> {
    FqbnQuery {
        raw,
        version: None,
        data_dir: None,
        json: false,
        recipe: None,
        props: &[],
        sketch: None,
        library_roots: &[],
    }
}

fn cli<'a>(dir: &'a str) -> BuildRunCli<'a> {
    BuildRunCli { build_dir: dir }
}

#[test]
fn a_successful_build_reports_every_count_and_size() {
    let outcome = Ok(BuildOutcome {
        core_units: 25,
        library_units: 36,
        sketch_units: 1,
        archive_bytes: 353_404,
        elf_bytes: 14_200,
        image_bytes: vec![13, 2_611],
        hooks: 0,
        failure: None,
    });
    let text = render_text(&query("arduino:avr:uno"), &cli("out"), &outcome);
    for line in [
        "core_units=25",
        "library_units=36",
        "sketch_units=1",
        "archive_bytes=353404",
        "elf_bytes=14200",
        "image_bytes.0=13",
        "image_bytes.1=2611",
        "build_exit=0",
    ] {
        assert!(text.contains(line), "missing {line} in\n{text}");
    }
    assert!(!text.contains("build_error"), "{text}");
}

#[test]
fn a_failed_stage_reports_the_stage_its_exit_code_and_its_text() {
    let outcome = Ok(BuildOutcome {
        core_units: 3,
        failure: Some(BuildFailure {
            stage: "core compile",
            exit_code: 1,
            detail: "`recipe.c.o.pattern wiring.c -> wiring.c.o` exited 1\nbad".to_string(),
        }),
        ..BuildOutcome::default()
    });
    let text = render_text(&query("arduino:avr:uno"), &cli("out"), &outcome);
    assert!(text.contains("build_stage=core compile"), "{text}");
    assert!(text.contains("build_exit_code=1"), "{text}");
    assert!(text.contains("build_error=`recipe.c.o.pattern"), "{text}");
    assert!(text.contains("build_exit=1"), "{text}");
    // The stages that ran are still reported: the failure is in-band.
    assert!(text.contains("core_units=3"), "{text}");
}

#[test]
fn a_planning_error_is_reported_without_a_stage() {
    let outcome = Err("FQBN `arduino:avr:uno`: sketch Ghost/Ghost.ino does not exist".to_string());
    let text = render_text(&query("arduino:avr:uno"), &cli("out"), &outcome);
    assert!(
        text.contains("build_error=FQBN `arduino:avr:uno`"),
        "{text}"
    );
    assert!(text.contains("build_dir=out"), "{text}");
}

#[test]
fn the_json_document_carries_the_same_facts() {
    let outcome = Ok(BuildOutcome {
        core_units: 1,
        library_units: 2,
        sketch_units: 1,
        archive_bytes: 10,
        elf_bytes: 20,
        image_bytes: vec![30],
        hooks: 2,
        failure: None,
    });
    let text = render_json(&query("arduino:avr:uno"), &cli("out"), &outcome);
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(value["core_units"], 1);
    assert_eq!(value["library_units"], 2);
    assert_eq!(value["image_bytes"][0], 30);
    assert_eq!(value["hooks_run"], 2);
    assert_eq!(value["build_exit"], 0);
    assert!(value.get("build_error").is_none(), "{text}");
}
