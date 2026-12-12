use super::*;

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn seed_cache(cache: &Path) {
    write(cache, "toolchains/arm/bin/gcc.txt", "GCC");
    write(cache, "toolchains/arm/lib/libc.a", "LIBC");
    write(cache, "platforms/lpc8xx/core.h", "CORE");
    write(cache, "archives/arm-gcc.tar.gz", "TARBALL");
    write(cache, "installed/marker", "OK");
    write(cache, "index.sqlite", "SQLITE-DB");
}

fn seed_build_payload(cache: &Path) {
    write(cache, "core/0123abcd/main.cpp.o", "OBJ");
    write(cache, "framework-libs/4567ef/libWiFi.a", "LIB");
    write(cache, "library-selection/esp32/89ab.pb", "SEL");
}

const BUILD_PAYLOAD: [&str; 3] = ["core", "framework-libs", "library-selection"];

#[test]
fn default_save_leaves_out_build_payload_slices() {
    let src = tempfile::tempdir().unwrap();
    seed_cache(src.path());
    seed_build_payload(src.path());
    let archive = src.path().join("out.tar.zst");

    let saved = save(
        src.path(),
        &archive,
        &SliceSelection::Default,
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();

    let names: Vec<_> = saved.slices.iter().map(|s| s.name.as_str()).collect();
    for payload in BUILD_PAYLOAD {
        assert!(
            !names.contains(&payload),
            "per-board payload slice {payload} must be opt-in: {names:?}"
        );
    }
}

#[test]
fn build_payload_slices_round_trip_when_included() {
    let src = tempfile::tempdir().unwrap();
    seed_cache(src.path());
    seed_build_payload(src.path());
    let archive = src.path().join("payload.tar.zst");

    let saved = save(
        src.path(),
        &archive,
        &SliceSelection::Explicit(BUILD_PAYLOAD.iter().map(|s| s.to_string()).collect()),
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();
    let names: Vec<_> = saved.slices.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, BUILD_PAYLOAD.to_vec());

    let dst = tempfile::tempdir().unwrap();
    restore(&archive, dst.path()).unwrap();
    for rel in [
        "core/0123abcd/main.cpp.o",
        "framework-libs/4567ef/libWiFi.a",
        "library-selection/esp32/89ab.pb",
    ] {
        assert_eq!(
            std::fs::read(src.path().join(rel)).unwrap(),
            std::fs::read(dst.path().join(rel)).unwrap(),
            "mismatch restoring {rel}"
        );
    }
    assert!(
        !dst.path().join("toolchains").exists(),
        "a payload archive must not carry packages"
    );
}

#[test]
fn round_trip_default_slices_reproduces_tree() {
    let src = tempfile::tempdir().unwrap();
    seed_cache(src.path());
    let archive = src.path().join("out.tar.zst");

    let saved = save(
        src.path(),
        &archive,
        &SliceSelection::Default,
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();
    assert!(
        saved.total_files() >= 6,
        "manifest files: {}",
        saved.total_files()
    );
    assert!(archive.is_file());

    // Restore into a fresh cache dir and compare byte-for-byte.
    let dst = tempfile::tempdir().unwrap();
    let restored = restore(&archive, dst.path()).unwrap();
    assert_eq!(restored.total_files(), saved.total_files());

    for rel in [
        "toolchains/arm/bin/gcc.txt",
        "toolchains/arm/lib/libc.a",
        "platforms/lpc8xx/core.h",
        "archives/arm-gcc.tar.gz",
        "installed/marker",
        "index.sqlite",
    ] {
        assert_eq!(
            std::fs::read(src.path().join(rel)).unwrap(),
            std::fs::read(dst.path().join(rel)).unwrap(),
            "mismatch restoring {rel}"
        );
    }
}

#[test]
fn verify_passes_for_clean_archive_and_reads_manifest() {
    let src = tempfile::tempdir().unwrap();
    seed_cache(src.path());
    let archive = src.path().join("out.tar.zst");
    save(
        src.path(),
        &archive,
        &SliceSelection::Default,
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();

    let m = verify(&archive).unwrap();
    assert_eq!(m.format_version, FORMAT_VERSION);
    // list == read_manifest yields the same slices.
    let m2 = read_manifest(&archive).unwrap();
    assert_eq!(m, m2);
    assert!(
        m.slices
            .iter()
            .any(|s| s.name == "toolchains" && s.file_count == 2)
    );
    assert!(
        m.slices
            .iter()
            .any(|s| s.name == "index" && s.file_count == 1)
    );
}

#[test]
fn include_exclude_selects_slices() {
    let src = tempfile::tempdir().unwrap();
    seed_cache(src.path());
    let archive = src.path().join("out.tar.zst");
    let saved = save(
        src.path(),
        &archive,
        &SliceSelection::Explicit(vec!["toolchains".into(), "archives".into()]),
        &["archives".into()],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();
    let names: Vec<_> = saved.slices.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["toolchains"],
        "only toolchains survives include−exclude"
    );
}

#[test]
fn unknown_slice_name_is_an_error() {
    let src = tempfile::tempdir().unwrap();
    let archive = src.path().join("out.tar.zst");
    let err = save(
        src.path(),
        &archive,
        &SliceSelection::Explicit(vec!["not_a_slice".into()]),
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap_err();
    assert!(format!("{err}").contains("unknown cache slice"));
}

#[test]
fn verify_detects_corruption() {
    let src = tempfile::tempdir().unwrap();
    seed_cache(src.path());
    let archive = src.path().join("out.tar.zst");
    let m = save(src.path(), &archive, &SliceSelection::Default, &[], 3).unwrap();

    // Tamper: re-save with a mutated file but splice the OLD manifest back
    // in is complex; instead assert verify() passes here and corruption is
    // caught by the hash mismatch path via a hand-built bad manifest.
    let bad = CacheManifest {
        slices: m
            .slices
            .iter()
            .map(|s| SliceInfo {
                content_hash: "deadbeef".into(),
                ..s.clone()
            })
            .collect(),
        ..m.clone()
    };
    // A manifest whose hashes don't match the payload must fail verify.
    // Re-pack with the bad manifest by writing a fresh archive.
    let archive2 = src.path().join("bad.tar.zst");
    write_archive_with_manifest(src.path(), &archive2, &bad);
    let err = verify(&archive2).unwrap_err();
    assert!(
        format!("{err}").contains("failed verification"),
        "got: {err}"
    );
}

/// Test helper: pack the default slices but embed a caller-supplied
/// (possibly wrong) manifest, to exercise the verify() mismatch path.
fn write_archive_with_manifest(cache_dir: &Path, out: &Path, manifest: &CacheManifest) {
    let file = File::create(out).unwrap();
    let encoder = zstd::stream::write::Encoder::new(file, 3)
        .unwrap()
        .auto_finish();
    let mut tar = tar::Builder::new(encoder);
    tar.mode(tar::HeaderMode::Deterministic);
    append_bytes(
        &mut tar,
        MANIFEST_ENTRY,
        &manifest.encode_to_vec(),
        FILE_MODE_DEFAULT,
    )
    .unwrap();
    for slice in SLICES.iter().filter(|s| s.default) {
        for (rel, abs) in slice_files(slice, cache_dir).unwrap() {
            let bytes = std::fs::read(&abs).unwrap();
            append_bytes(
                &mut tar,
                &archive_path(slice.name, &rel, slice.is_file),
                &bytes,
                FILE_MODE_DEFAULT,
            )
            .unwrap();
        }
    }
    tar.finish().unwrap();
}

/// Test helper: write a `.tar.zst` with a valid manifest and arbitrary raw
/// entry paths (bypassing `tar::Header::set_path` validation so tests can
/// craft tar-slip payloads like `toolchains//tmp/escaped.txt`, `..`, `\`,
/// or paths longer than 100 bytes).
fn write_raw_archive(out: &Path, entries: &[(&str, &[u8])]) {
    let manifest = CacheManifest {
        format_version: FORMAT_VERSION,
        fbuild_version: env!("CARGO_PKG_VERSION").to_string(),
        slices: Vec::new(),
    };
    let file = File::create(out).unwrap();
    let encoder = zstd::stream::write::Encoder::new(file, 3)
        .unwrap()
        .auto_finish();
    let mut tar = tar::Builder::new(encoder);
    tar.mode(tar::HeaderMode::Deterministic);
    append_bytes(
        &mut tar,
        MANIFEST_ENTRY,
        &manifest.encode_to_vec(),
        FILE_MODE_DEFAULT,
    )
    .unwrap();
    for (raw_path, bytes) in entries {
        append_raw_entry(&mut tar, raw_path, bytes);
    }
    tar.finish().unwrap();
}

fn append_raw_entry<W: Write>(tar: &mut tar::Builder<W>, raw_path: &str, bytes: &[u8]) {
    let path_bytes = raw_path.as_bytes();
    if path_bytes.len() > 99 {
        let mut long_bytes = path_bytes.to_vec();
        long_bytes.push(0);
        let mut long_hdr = tar::Header::new_gnu();
        let long_name = b"././@LongLink";
        long_hdr.as_gnu_mut().unwrap().name[..long_name.len()].copy_from_slice(long_name);
        long_hdr.set_entry_type(tar::EntryType::GNULongName);
        long_hdr.set_size(long_bytes.len() as u64);
        long_hdr.set_mode(0o644);
        long_hdr.set_cksum();
        tar.append(&long_hdr, long_bytes.as_slice()).unwrap();
    }
    let mut header = tar::Header::new_gnu();
    let short_len = path_bytes.len().min(99);
    header.as_gnu_mut().unwrap().name[..short_len].copy_from_slice(&path_bytes[..short_len]);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append(&header, bytes).unwrap();
}

#[test]
fn restore_rejects_absolute_escaping_entry_path_without_writing_outside_cache() {
    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("escaped.txt");
    let abs_outside = NormalizedPath::new(&outside_file).display_slash();
    let crafted_entry = format!("toolchains/{abs_outside}");

    let archive = work.path().join("evil.tar.zst");
    write_raw_archive(&archive, &[(&crafted_entry, b"ESCAPED")]);

    let cache_dir = work.path().join("cache");
    let err = restore(&archive, &cache_dir).unwrap_err();
    assert!(
        matches!(err, FbuildError::PackageError(_)),
        "expected PackageError, got: {err:?}"
    );
    assert!(
        !outside_file.exists(),
        "restore must never create files outside cache_dir: {}",
        outside_file.display()
    );
}

#[test]
fn restore_allows_double_dot_inside_normal_filename() {
    let src = tempfile::tempdir().unwrap();
    write(src.path(), "toolchains/foo..bar.h", "HEADER-1");
    write(src.path(), "toolchains/gcc/a..b/c..d.h", "HEADER-2");
    write(src.path(), "toolchains/..hidden", "HIDDEN");

    let archive = src.path().join("benign_dots.tar.zst");
    save(
        src.path(),
        &archive,
        &SliceSelection::Explicit(vec!["toolchains".into()]),
        &[],
        3,
    )
    .unwrap();

    let dst = tempfile::tempdir().unwrap();
    restore(&archive, dst.path()).unwrap();

    for (rel, expected) in [
        ("toolchains/foo..bar.h", "HEADER-1"),
        ("toolchains/gcc/a..b/c..d.h", "HEADER-2"),
        ("toolchains/..hidden", "HIDDEN"),
    ] {
        assert_eq!(
            std::fs::read_to_string(dst.path().join(rel)).unwrap(),
            expected,
            "mismatch restoring {rel}"
        );
    }
}

#[test]
fn restore_rejects_unsafe_entry_path_variants() {
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("escaped.txt");
    let abs_outside = NormalizedPath::new(&outside_file).display_slash();
    let unsafe_paths = [
        format!("toolchains/{abs_outside}"),
        format!("toolchains//{abs_outside}"),
        abs_outside.clone(),
        "toolchains//escaped.txt".to_string(),
        "toolchains///escaped.txt".to_string(),
        "/escaped.txt".to_string(),
        "toolchains/../escaped.txt".to_string(),
        "toolchains/sub/../../escaped.txt".to_string(),
        "toolchains/sub/../ok.txt".to_string(),
        "../escaped.txt".to_string(),
        r"toolchains/sub\escaped.txt".to_string(),
        r"toolchains\..\escaped.txt".to_string(),
        "toolchains/C:/escaped.txt".to_string(),
        "toolchains/C:escaped.txt".to_string(),
        "C:/escaped.txt".to_string(),
        "toolchains/".to_string(),
        "toolchains".to_string(),
        "toolchains/.".to_string(),
        format!("unknown_slice/{abs_outside}"),
        "unknown_slice//escaped.txt".to_string(),
        "unknown_slice/../escaped.txt".to_string(),
        format!("index/{abs_outside}"),
        "index//escaped.txt".to_string(),
        "index/extra".to_string(),
        "index/".to_string(),
    ];

    for bad_path in &unsafe_paths {
        let work = tempfile::tempdir().unwrap();
        let archive = work.path().join("bad.tar.zst");
        write_raw_archive(&archive, &[(bad_path, b"BAD")]);

        let cache_dir = work.path().join("cache");
        let result = restore(&archive, &cache_dir);
        assert!(
            matches!(result, Err(FbuildError::PackageError(_))),
            "expected PackageError for {bad_path:?}, got: {result:?}"
        );
        assert!(
            !outside_file.exists(),
            "restore wrote outside cache_dir for {bad_path:?}"
        );
    }
}

#[test]
fn restore_skips_safe_unknown_slice_for_forward_compat() {
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("future.tar.zst");
    write_raw_archive(
        &archive,
        &[
            ("future_slice/foo..bar.h", b"FUTURE"),
            ("toolchains/ok.txt", b"OK"),
        ],
    );

    let cache_dir = work.path().join("cache");
    restore(&archive, &cache_dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(cache_dir.join("toolchains/ok.txt")).unwrap(),
        "OK"
    );
    assert!(!cache_dir.join("future_slice").exists());
}

fn archive_entry_modes(archive: &Path) -> BTreeMap<String, u32> {
    let mut tar = open_tar(archive).unwrap();
    let mut modes = BTreeMap::new();
    for entry in tar.entries().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().to_string();
        let mode = entry.header().mode().unwrap();
        modes.insert(path, mode);
    }
    modes
}

fn write_archive_with_modes(out: &Path, entries: &[(&str, &[u8], u32)]) {
    let manifest = CacheManifest {
        format_version: FORMAT_VERSION,
        fbuild_version: env!("CARGO_PKG_VERSION").to_string(),
        slices: Vec::new(),
    };
    let file = File::create(out).unwrap();
    let encoder = zstd::stream::write::Encoder::new(file, 3)
        .unwrap()
        .auto_finish();
    let mut tar = tar::Builder::new(encoder);
    tar.mode(tar::HeaderMode::Deterministic);
    append_bytes(
        &mut tar,
        MANIFEST_ENTRY,
        &manifest.encode_to_vec(),
        FILE_MODE_DEFAULT,
    )
    .unwrap();
    for (path, bytes, mode) in entries {
        append_bytes(&mut tar, path, bytes, *mode).unwrap();
    }
    tar.finish().unwrap();
}

#[test]
fn save_verify_restore_preserves_unix_executable_permissions() {
    let src = tempfile::tempdir().unwrap();
    write(
        src.path(),
        "toolchains/arm/bin/arm-none-eabi-gcc",
        "#!/bin/sh\necho gcc\n",
    );
    write(
        src.path(),
        "installed/esptool/esptool",
        "#!/bin/sh\necho esptool\n",
    );
    write(src.path(), "toolchains/arm/lib/libc.a", "LIBC-ARCHIVE");

    let src_gcc = src.path().join("toolchains/arm/bin/arm-none-eabi-gcc");
    let src_esptool = src.path().join("installed/esptool/esptool");
    fbuild_core::platform::fs::set_executable(&src_gcc).unwrap();
    fbuild_core::platform::fs::set_executable(&src_esptool).unwrap();

    let archive = src.path().join("cache.tar.zst");
    let saved = save(
        src.path(),
        &archive,
        &SliceSelection::Default,
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();
    let verified = verify(&archive).unwrap();
    assert_eq!(verified, saved);

    let dst = tempfile::tempdir().unwrap();
    let restored = restore(&archive, dst.path()).unwrap();
    assert_eq!(restored, saved);

    let dst_gcc = dst.path().join("toolchains/arm/bin/arm-none-eabi-gcc");
    let dst_esptool = dst.path().join("installed/esptool/esptool");
    let dst_data = dst.path().join("toolchains/arm/lib/libc.a");
    assert_eq!(std::fs::read(&dst_gcc).unwrap(), b"#!/bin/sh\necho gcc\n");
    assert_eq!(
        std::fs::read(&dst_esptool).unwrap(),
        b"#!/bin/sh\necho esptool\n"
    );
    assert_eq!(std::fs::read(&dst_data).unwrap(), b"LIBC-ARCHIVE");

    let modes = archive_entry_modes(&archive);
    assert_eq!(modes.get(MANIFEST_ENTRY).copied(), Some(0o644));
    assert_eq!(modes.get("toolchains/arm/lib/libc.a").copied(), Some(0o644));

    if fbuild_core::platform::host::is_unix() {
        assert!(
            fbuild_core::platform::fs::is_executable(&std::fs::metadata(&dst_gcc).unwrap()),
            "restored toolchain binary must remain executable"
        );
        assert!(
            fbuild_core::platform::fs::is_executable(&std::fs::metadata(&dst_esptool).unwrap()),
            "restored installed binary must remain executable"
        );
        assert!(
            !fbuild_core::platform::fs::is_executable(&std::fs::metadata(&dst_data).unwrap()),
            "restored data file must remain non-executable"
        );
        assert_eq!(
            modes.get("toolchains/arm/bin/arm-none-eabi-gcc").copied(),
            Some(0o755),
            "executable entry must be recorded with deterministic 0o755 mode"
        );
        assert_eq!(
            modes.get("installed/esptool/esptool").copied(),
            Some(0o755),
            "installed executable entry must be recorded with deterministic 0o755 mode"
        );
    } else {
        assert_eq!(
            modes.get("toolchains/arm/bin/arm-none-eabi-gcc").copied(),
            Some(0o644)
        );
        assert_eq!(modes.get("installed/esptool/esptool").copied(), Some(0o644));
    }

    // Re-saving the restored cache must reproduce the manifest and entry modes deterministically.
    let archive2 = dst.path().join("cache-resaved.tar.zst");
    let resaved = save(
        dst.path(),
        &archive2,
        &SliceSelection::Default,
        &[],
        DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();
    assert_eq!(verify(&archive2).unwrap(), saved);
    assert_eq!(resaved, saved);
    assert_eq!(archive_entry_modes(&archive2), modes);
}

#[test]
fn restore_honors_tar_header_executable_modes() {
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("modes.tar.zst");
    write_archive_with_modes(
        &archive,
        &[
            ("toolchains/bin/tool755", b"BIN755", 0o755),
            ("toolchains/bin/tool711", b"BIN711", 0o711),
            ("toolchains/bin/tool_suid", b"BINSUID", 0o4755),
            ("toolchains/lib/data644", b"DATA644", 0o644),
        ],
    );

    let dst = tempfile::tempdir().unwrap();
    restore(&archive, dst.path()).unwrap();

    let tool755 = dst.path().join("toolchains/bin/tool755");
    let tool711 = dst.path().join("toolchains/bin/tool711");
    let tool_suid = dst.path().join("toolchains/bin/tool_suid");
    let data644 = dst.path().join("toolchains/lib/data644");

    assert_eq!(std::fs::read(&tool755).unwrap(), b"BIN755");
    assert_eq!(std::fs::read(&tool711).unwrap(), b"BIN711");
    assert_eq!(std::fs::read(&tool_suid).unwrap(), b"BINSUID");
    assert_eq!(std::fs::read(&data644).unwrap(), b"DATA644");

    if fbuild_core::platform::host::is_unix() {
        assert!(
            fbuild_core::platform::fs::is_executable(&std::fs::metadata(&tool755).unwrap()),
            "0o755 tar entry must restore as executable"
        );
        assert!(
            fbuild_core::platform::fs::is_executable(&std::fs::metadata(&tool711).unwrap()),
            "0o711 tar entry must restore as executable"
        );
        assert!(
            fbuild_core::platform::fs::is_executable(&std::fs::metadata(&tool_suid).unwrap()),
            "0o4755 tar entry must restore as executable"
        );
        assert!(
            !fbuild_core::platform::fs::is_executable(&std::fs::metadata(&data644).unwrap()),
            "0o644 tar entry must remain non-executable"
        );
    }
}

#[test]
fn restore_clears_stale_executable_bits_when_entry_is_not_executable() {
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("stale-exec.tar.zst");
    write_archive_with_modes(
        &archive,
        &[
            ("toolchains/bin/plain", b"PLAIN644", 0o644),
            ("toolchains/bin/runner", b"RUNNER755", 0o755),
        ],
    );

    let dst = tempfile::tempdir().unwrap();
    let plain = dst.path().join("toolchains/bin/plain");
    let runner = dst.path().join("toolchains/bin/runner");
    for path in [&plain, &runner] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"STALE").unwrap();
        fbuild_core::platform::fs::set_executable(path).unwrap();
    }

    restore(&archive, dst.path()).unwrap();

    assert_eq!(std::fs::read(&plain).unwrap(), b"PLAIN644");
    assert_eq!(std::fs::read(&runner).unwrap(), b"RUNNER755");

    if fbuild_core::platform::host::is_unix() {
        assert!(
            !fbuild_core::platform::fs::is_executable(&std::fs::metadata(&plain).unwrap()),
            "a 0o644 entry must clear stale +x inherited from the destination inode"
        );
        assert!(
            fbuild_core::platform::fs::is_executable(&std::fs::metadata(&runner).unwrap()),
            "a 0o755 entry must stay executable"
        );
    }
}
