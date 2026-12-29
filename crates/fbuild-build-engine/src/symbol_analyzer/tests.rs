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
