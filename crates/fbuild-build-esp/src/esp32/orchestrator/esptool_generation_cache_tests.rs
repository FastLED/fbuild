use super::*;

/// Write `bytes` to `dir/name` (the caller binds the path it probes).
fn write(dir: &std::path::Path, name: &str, bytes: &[u8]) {
    std::fs::write(dir.join(name), bytes).expect("fixture file");
}

#[test]
fn memoizes_the_verdict_for_an_unchanged_binary() {
    let dir = tempfile::tempdir().unwrap();
    let esptool = dir.path().join("esptool");
    write(dir.path(), "esptool", b"#!/bin/sh\nexit 0\n");
    assert_eq!(get(&esptool), None, "nothing is memoized before a probe");
    remember(&esptool, EsptoolGeneration::V5);
    assert_eq!(get(&esptool), Some(EsptoolGeneration::V5));
}

/// A rebuild at the SAME byte length still invalidates: the stamp carries the
/// mtime, not just the size.
#[test]
fn an_in_place_rebuild_of_the_same_length_is_reprobed() {
    let dir = tempfile::tempdir().unwrap();
    let esptool = dir.path().join("esptool");
    write(dir.path(), "esptool", b"#!/bin/sh\nexit 0\n");
    remember(&esptool, EsptoolGeneration::V4);
    std::thread::sleep(std::time::Duration::from_millis(5));
    write(dir.path(), "esptool", b"#!/bin/sh\nexit 1\n");
    assert_eq!(
        get(&esptool),
        None,
        "a same-length rewrite must be probed again, not served the old verdict"
    );
}

#[test]
fn a_binary_of_a_different_length_is_reprobed() {
    let dir = tempfile::tempdir().unwrap();
    let esptool = dir.path().join("esptool");
    write(dir.path(), "esptool", b"#!/bin/sh\nexit 0\n");
    remember(&esptool, EsptoolGeneration::V5);
    write(dir.path(), "esptool", b"#!/bin/sh\nexit 0\n# upgraded\n");
    assert_eq!(get(&esptool), None);
}

/// Two envs can resolve different esptools; a verdict must not leak by path.
#[test]
fn a_second_binary_does_not_inherit_the_first_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("esptool");
    let second = dir.path().join("esptool-v4.py");
    write(dir.path(), "esptool", b"#!/bin/sh\nexit 0\n");
    write(dir.path(), "esptool-v4.py", b"#!/bin/sh\nexit 0\n");
    remember(&first, EsptoolGeneration::V5);
    assert_eq!(get(&second), None);
}

/// The wiring proof: a binary the process could never probe (not executable)
/// answers from the memo, so removing the cache lookup turns this red.
#[tokio::test]
async fn the_probe_answers_from_the_memo_without_spawning() {
    let dir = tempfile::tempdir().unwrap();
    let esptool = dir.path().join("esptool");
    write(dir.path(), "esptool", b"not an executable\n");
    remember(&esptool, EsptoolGeneration::V5);
    assert_eq!(
        crate::esp32::orchestrator::packages::probe_esptool_generation(&esptool).await,
        Some(EsptoolGeneration::V5),
        "an unmemoized probe of this file cannot succeed: it is not executable"
    );
}
