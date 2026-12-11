//! Archiver watchdog budget: the default, the environment override and the
//! propagation of an explicit budget into the archiver (FastLED/fbuild#2399).
//!
//! Split out of `library_compiler_tests.rs`, which sits at the LOC gate's
//! limit. On a loaded CI runner five `archive_policy_tests` fixtures archiving
//! at once exceeded the old hard-coded 60 s wall clock and turned a merge-queue
//! group red with no build defect, so the budget has to be inspectable,
//! overridable and provably applied.

use super::*;
use std::time::Duration;

fn scratch(label: &str) -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("library-archive-timeout-tests");
    std::fs::create_dir_all(&base).expect("scratch base");
    tempfile::tempdir_in(&base).unwrap_or_else(|err| panic!("scratch dir for {label}: {err}"))
}

#[test]
fn archive_timeout_defaults_to_sixty_seconds() {
    assert_eq!(
        DEFAULT_ARCHIVE_TIMEOUT_SECS, 60,
        "#844's watchdog must stay the default budget"
    );
    assert_eq!(
        archive_timeout_from(None),
        Duration::from_secs(DEFAULT_ARCHIVE_TIMEOUT_SECS)
    );
}

#[test]
fn archive_timeout_takes_a_positive_override() {
    assert_eq!(archive_timeout_from(Some("300")), Duration::from_secs(300));
    assert_eq!(archive_timeout_from(Some(" 45 ")), Duration::from_secs(45));
}

#[test]
fn archive_timeout_keeps_the_hang_guard_on_garbage_overrides() {
    for raw in ["", "   ", "0", "-5", "1.5", "abc", "60s"] {
        assert_eq!(
            archive_timeout_from(Some(raw)),
            Duration::from_secs(DEFAULT_ARCHIVE_TIMEOUT_SECS),
            "override {raw:?} must fall back to the default rather than remove the guard"
        );
    }
}

#[tokio::test]
async fn archive_objects_enforces_the_budget_it_is_given() {
    if !fbuild_core::platform::host::current().is_unix() {
        return;
    }
    let tmp = scratch("budget");
    let root = tmp.path();
    let archiver = root.join("slow-ar.sh");
    std::fs::write(
        &archiver,
        "#!/bin/sh\nsleep 1.2\nprintf 'members\\n' > \"$2\"\n",
    )
    .unwrap();
    // A shell script is not executable by default; chmod keeps this file free
    // of a `#[cfg(unix)]` boundary branch.
    let chmod = run_command(
        &["chmod", "+x", archiver.to_str().unwrap()],
        Some(root),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(chmod.success(), "chmod: {}", chmod.stderr);

    let objects: Vec<_> = vec![root.join("member.o")];
    std::fs::write(&objects[0], b"object").unwrap();
    let output = root.join("libslow.a");

    let tight = archive_objects(&archiver, &objects, &output, Duration::from_millis(100)).await;
    match tight {
        Err(FbuildError::Timeout(message)) => {
            assert!(
                message.contains("command timed out"),
                "unexpected timeout message: {message}"
            );
        }
        other => panic!("a 100 ms budget must not survive a 1.2 s archiver: {other:?}"),
    }

    archive_objects(&archiver, &objects, &output, Duration::from_secs(30))
        .await
        .unwrap_or_else(|error| panic!("a 30 s budget must cover a 1.2 s archiver: {error}"));
    assert!(output.exists(), "the archiver's output must be produced");
}

#[test]
fn ci_widens_the_archive_watchdog_for_the_archive_policy_tests() {
    let workflow = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/check-ubuntu.yml"),
    )
    .expect("check-ubuntu.yml");
    let header = "Test library assembly and archive policies with native GCC";
    let rest = workflow
        .split(header)
        .nth(1)
        .unwrap_or_else(|| panic!("{header} step is gone; update this guard"));
    let step = &rest[..rest.find("- name:").unwrap_or(rest.len())];
    assert!(
        step.contains("archive_policy_tests"),
        "the step must still run archive_policy_tests:\n{step}"
    );
    let key = format!("{ARCHIVE_TIMEOUT_ENV}:");
    let raw = step
        .split(&key)
        .nth(1)
        .unwrap_or_else(|| panic!("{ARCHIVE_TIMEOUT_ENV} must be set on this step:\n{step}"));
    let value: u64 = raw
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches('"')
        .parse()
        .unwrap_or_else(|_| panic!("{ARCHIVE_TIMEOUT_ENV} must be a second count, got {raw}"));
    assert!(
        value >= 4 * DEFAULT_ARCHIVE_TIMEOUT_SECS,
        "{ARCHIVE_TIMEOUT_ENV}={value} leaves no headroom over the {DEFAULT_ARCHIVE_TIMEOUT_SECS}s default"
    );
}
