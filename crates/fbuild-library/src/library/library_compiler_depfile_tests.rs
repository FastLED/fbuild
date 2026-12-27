//! Depfile rebuild-check tests split out of `library_compiler_tests.rs` (that
//! file sits at the 1000-LOC gate's limit). Covers FastLED/fbuild#2310: the
//! library path tokenized depfiles by splitting on whitespace before
//! unescaping, and still treated a newer depfile mtime as staleness.

use super::*;

fn scratch(label: &str) -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("library-depfile-tests");
    std::fs::create_dir_all(&base).expect("scratch base");
    tempfile::tempdir_in(&base).unwrap_or_else(|err| panic!("scratch dir for {label}: {err}"))
}

#[test]
fn library_depfile_own_mtime_does_not_force_rebuild() {
    // gcc writes the `.d` right after the `.o`, so the depfile is normally the
    // newest file in the directory. That alone must not be staleness
    // (FastLED/fbuild#957; `compiler.rs` already behaves this way).
    let tmp = scratch("own-mtime");
    let dir = tmp.path();
    let hdr = dir.join("cfg.h");
    let obj = dir.join("src.o");
    let dep = dir.join("src.d");
    std::fs::write(&hdr, "#define X 1").unwrap();
    std::fs::write(&obj, b"obj").unwrap();
    // Prerequisites are resolved against the compile cwd, so spell them
    // absolutely exactly as gcc does when the build runs from elsewhere.
    let dep_contents = format!("src.o: {}\n", hdr.display());
    std::fs::write(&dep, &dep_contents).unwrap();

    let object_time = modified_time(&std::fs::metadata(&obj).unwrap()).unwrap();
    // Make the depfile strictly newer than the object.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&dep, &dep_contents).unwrap();
    let dep_time = modified_time(&std::fs::metadata(&dep).unwrap()).unwrap();
    assert!(dep_time > object_time, "test setup: depfile must be newer");

    assert!(
        !dependency_is_newer_than_object(&dep, object_time).unwrap(),
        "a depfile newer than its object must not force a rebuild (#957)"
    );
}

#[test]
fn library_header_under_a_space_containing_path_forces_rebuild() {
    // FastLED/fbuild#2310: `inc/My\ Project/cfg.h` used to split into two
    // tokens, so the stat failed and the object was always rebuilt.
    let tmp = scratch("space-path");
    let dir = tmp.path();
    let inc = dir.join("My Project").join("inc");
    std::fs::create_dir_all(&inc).unwrap();
    let hdr = inc.join("cfg.h");
    let obj = dir.join("src.o");
    let dep = dir.join("src.d");
    std::fs::write(&hdr, "#define X 1").unwrap();
    std::fs::write(&obj, b"obj").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let escaped = hdr.display().to_string().replace(' ', "\\ ");
    std::fs::write(&dep, format!("src.o: {escaped}\n")).unwrap();

    let object_time = modified_time(&std::fs::metadata(&obj).unwrap()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&hdr, "#define X 2").unwrap();

    assert!(
        dependency_is_newer_than_object(&dep, object_time).unwrap(),
        "an edited header under a space-containing path must force a rebuild (#2310)"
    );
}

#[test]
fn object_needs_rebuild_reads_a_space_containing_depfile() {
    // Wiring proof through the real entry point: `object_needs_rebuild` must
    // consult the escaped prereq instead of always answering "rebuild".
    let tmp = scratch("object-needs-rebuild");
    let dir = tmp.path();
    let inc = dir.join("My Project").join("inc");
    std::fs::create_dir_all(&inc).unwrap();
    let source = dir.join("src.cpp");
    let hdr = inc.join("cfg.h");
    let object = dir.join("src.o");
    std::fs::write(&source, "#include \"cfg.h\"\n").unwrap();
    std::fs::write(&hdr, "#define X 1\n").unwrap();
    std::fs::write(&object, b"obj").unwrap();
    std::fs::write(command_hash_path(&object), "sig-2310").unwrap();
    let escaped = hdr.display().to_string().replace(' ', "\\ ");
    std::fs::write(
        object.with_extension("d"),
        format!("{}: {escaped}\n", object.display()),
    )
    .unwrap();

    assert!(
        !object_needs_rebuild(&source, &object, "sig-2310").unwrap(),
        "an unchanged header under a space-containing path must not rebuild (#2310)"
    );

    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&hdr, "#define X 2\n").unwrap();
    assert!(
        object_needs_rebuild(&source, &object, "sig-2310").unwrap(),
        "an edited header under a space-containing path must rebuild (#2310)"
    );
}

#[test]
fn object_needs_rebuild_after_a_deleted_header_rebuilds_instead_of_failing() {
    // FastLED/fbuild#2355: a `.d` prerequisite that vanished (header deleted or
    // renamed) made `metadata()` propagate `NotFound`, which aborted the whole
    // incremental build. A missing prerequisite must mean "stale", exactly like
    // `fbuild_build_engine::compiler` (`unwrap_or(true)`).
    let tmp = scratch("deleted-header");
    let dir = tmp.path();
    let source = dir.join("src.cpp");
    let object = dir.join("src.o");
    let removed = dir.join("removed.h");
    std::fs::write(&source, "#include \"removed.h\"\n").unwrap();
    std::fs::write(&removed, "#define X 1\n").unwrap();
    std::fs::write(&object, b"obj").unwrap();
    std::fs::write(command_hash_path(&object), "sig-2355").unwrap();
    std::fs::write(
        object.with_extension("d"),
        format!("{}: {}\n", object.display(), removed.display()),
    )
    .unwrap();
    std::fs::remove_file(&removed).unwrap();

    let verdict = object_needs_rebuild(&source, &object, "sig-2355");
    assert!(
        matches!(verdict, Ok(true)),
        "a deleted header must force a rebuild instead of aborting the build (#2355), got {verdict:?}"
    );
}

#[test]
fn object_needs_rebuild_with_an_unreadable_depfile_rebuilds_instead_of_failing() {
    // FastLED/fbuild#2355: a depfile that cannot be read (here: a directory
    // occupying the `.d` path) must be treated as stale too, matching
    // `compiler.rs`, which swallows the same error with `unwrap_or(true)`.
    let tmp = scratch("unreadable-depfile");
    let dir = tmp.path();
    let source = dir.join("src.cpp");
    let object = dir.join("src.o");
    std::fs::write(&source, "#include \"cfg.h\"\n").unwrap();
    std::fs::write(&object, b"obj").unwrap();
    std::fs::write(command_hash_path(&object), "sig-2355").unwrap();
    std::fs::create_dir_all(object.with_extension("d")).unwrap();

    let verdict = object_needs_rebuild(&source, &object, "sig-2355");
    assert!(
        matches!(verdict, Ok(true)),
        "an unreadable depfile must force a rebuild instead of aborting the build (#2355), got {verdict:?}"
    );
}
