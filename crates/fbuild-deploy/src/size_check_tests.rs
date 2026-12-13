use super::*;
use fbuild_core::path::NormalizedPath;
use std::io::Write;

fn make_artifact(temp: &tempfile::TempDir, bytes: usize) -> NormalizedPath {
    let path = NormalizedPath::new(temp.path().join("firmware.bin"));
    let mut f = std::fs::File::create(path.as_path()).unwrap();
    f.write_all(&vec![0u8; bytes]).unwrap();
    path
}

fn push_ihex_record(out: &mut String, addr: u16, record_type: u8, data: &[u8]) {
    let len = data.len() as u8;
    let addr_hi = (addr >> 8) as u8;
    let addr_lo = (addr & 0xFF) as u8;
    let mut sum: u8 = len
        .wrapping_add(addr_hi)
        .wrapping_add(addr_lo)
        .wrapping_add(record_type);
    out.push(':');
    out.push_str(&format!("{len:02X}{addr:04X}{record_type:02X}"));
    for &b in data {
        sum = sum.wrapping_add(b);
        out.push_str(&format!("{b:02X}"));
    }
    let checksum = (!sum).wrapping_add(1);
    out.push_str(&format!("{checksum:02X}\n"));
}

fn make_intel_hex(temp: &tempfile::TempDir, name: &str, payload_bytes: usize) -> NormalizedPath {
    let mut out = String::with_capacity(payload_bytes * 3 + 64);
    let mut remaining = payload_bytes;
    let mut addr: u32 = 0;
    let mut last_upper: Option<u16> = None;

    while remaining > 0 {
        let upper = (addr >> 16) as u16;
        if last_upper != Some(upper) {
            push_ihex_record(&mut out, 0, 0x04, &upper.to_be_bytes());
            last_upper = Some(upper);
        }
        let chunk = remaining.min(16);
        let data = vec![0x5Au8; chunk];
        push_ihex_record(&mut out, (addr & 0xFFFF) as u16, 0x00, &data);
        addr += chunk as u32;
        remaining -= chunk;
    }
    push_ihex_record(&mut out, 0, 0x01, &[]);

    let path = NormalizedPath::new(temp.path().join(name));
    std::fs::write(path.as_path(), out).unwrap();
    path
}

fn make_uf2_blocks(
    temp: &tempfile::TempDir,
    name: &str,
    blocks: &[(u32, u32)], // (flags, payload_size)
) -> NormalizedPath {
    const MAGIC_START0: u32 = 0x0A32_4655;
    const MAGIC_START1: u32 = 0x9E5D_5157;
    const MAGIC_END: u32 = 0x0AB1_6F30;

    let mut out = Vec::with_capacity(blocks.len() * 512);
    let mut target_addr: u32 = 0x1000_0000;
    let num_blocks = blocks.len() as u32;
    for (idx, &(flags, payload_size)) in blocks.iter().enumerate() {
        let mut block = [0u8; 512];
        block[0..4].copy_from_slice(&MAGIC_START0.to_le_bytes());
        block[4..8].copy_from_slice(&MAGIC_START1.to_le_bytes());
        block[8..12].copy_from_slice(&flags.to_le_bytes());
        block[12..16].copy_from_slice(&target_addr.to_le_bytes());
        block[16..20].copy_from_slice(&payload_size.to_le_bytes());
        block[20..24].copy_from_slice(&(idx as u32).to_le_bytes());
        block[24..28].copy_from_slice(&num_blocks.to_le_bytes());
        block[508..512].copy_from_slice(&MAGIC_END.to_le_bytes());
        out.extend_from_slice(&block);
        target_addr = target_addr.wrapping_add(payload_size);
    }

    let path = NormalizedPath::new(temp.path().join(name));
    std::fs::write(path.as_path(), out).unwrap();
    path
}

/// Build a synthetic ELF executable with explicit `PT_LOAD` program headers
/// (`(p_filesz, p_memsz)` pairs), an optional non-load `PT_NOTE` header, and a
/// large non-loaded `.debug_info` section so the file on disk is much larger
/// than its flash payload.
fn make_elf_with_pt_load(
    temp: &tempfile::TempDir,
    name: &str,
    is_64: bool,
    load_segments: &[(u64, u64)],
    debug_padding_bytes: usize,
) -> NormalizedPath {
    use object::Endianness;
    use object::elf;
    use object::write::elf::{FileHeader, ProgramHeader, SectionHeader, Writer};

    let mut buf = Vec::new();
    let mut writer = Writer::new(Endianness::Little, is_64, &mut buf);

    writer.reserve_file_header();
    // +1 for a PT_NOTE header so we verify non-PT_LOAD segments are ignored.
    writer.reserve_program_headers((load_segments.len() + 1) as u32);

    let debug_name = writer.add_section_name(b".debug_info");
    writer.reserve_section_index(); // .debug_info
    writer.reserve_shstrtab_section_index();

    let mut seg_offsets = Vec::with_capacity(load_segments.len());
    for &(filesz, _) in load_segments {
        let off = writer.reserve(filesz as usize, 4) as u64;
        seg_offsets.push(off);
    }
    let note_offset = writer.reserve(32, 4) as u64;
    let debug_offset = writer.reserve(debug_padding_bytes, 1) as u64;
    writer.reserve_shstrtab();
    writer.reserve_section_headers();

    writer
        .write_file_header(&FileHeader {
            os_abi: elf::ELFOSABI_NONE,
            abi_version: 0,
            e_type: elf::ET_EXEC,
            e_machine: if is_64 { elf::EM_AARCH64 } else { elf::EM_ARM },
            e_entry: 0x0800_0000,
            e_flags: 0,
        })
        .unwrap();

    writer.write_align_program_headers();
    let mut vaddr: u64 = 0x0800_0000;
    for (&(filesz, memsz), &offset) in load_segments.iter().zip(&seg_offsets) {
        writer.write_program_header(&ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: elf::PF_R | elf::PF_X,
            p_offset: offset,
            p_vaddr: vaddr,
            p_paddr: vaddr,
            p_filesz: filesz,
            p_memsz: memsz,
            p_align: 4,
        });
        vaddr += memsz.max(filesz).max(4);
    }
    writer.write_program_header(&ProgramHeader {
        p_type: elf::PT_NOTE,
        p_flags: elf::PF_R,
        p_offset: note_offset,
        p_vaddr: 0,
        p_paddr: 0,
        p_filesz: 32,
        p_memsz: 32,
        p_align: 4,
    });

    for (&(filesz, _), &offset) in load_segments.iter().zip(&seg_offsets) {
        writer.pad_until(offset as usize);
        writer.write(&vec![0xCCu8; filesz as usize]);
    }
    writer.pad_until(note_offset as usize);
    writer.write(&[0xEEu8; 32]);
    writer.pad_until(debug_offset as usize);
    writer.write(&vec![0xDDu8; debug_padding_bytes]);

    writer.write_shstrtab();
    writer.write_null_section_header();
    writer.write_section_header(&SectionHeader {
        name: Some(debug_name),
        sh_type: elf::SHT_PROGBITS,
        sh_flags: 0,
        sh_addr: 0,
        sh_offset: debug_offset,
        sh_size: debug_padding_bytes as u64,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 1,
        sh_entsize: 0,
    });
    writer.write_shstrtab_section_header();

    let path = NormalizedPath::new(temp.path().join(name));
    std::fs::write(path.as_path(), buf).unwrap();
    path
}

fn make_relocatable_elf_without_phdrs(
    temp: &tempfile::TempDir,
    name: &str,
    text_len: usize,
    rodata_len: usize,
    data_len: usize,
    bss_len: u64,
    debug_len: usize,
) -> NormalizedPath {
    use object::write::Object;
    use object::{Architecture, BinaryFormat, Endianness, SectionKind};

    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
    let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
    obj.append_section_data(text, &vec![0u8; text_len], 4);
    let rodata = obj.add_section(Vec::new(), b".rodata".to_vec(), SectionKind::ReadOnlyData);
    obj.append_section_data(rodata, &vec![0u8; rodata_len], 4);
    let data = obj.add_section(Vec::new(), b".data".to_vec(), SectionKind::Data);
    obj.append_section_data(data, &vec![0u8; data_len], 4);
    let bss = obj.add_section(Vec::new(), b".bss".to_vec(), SectionKind::UninitializedData);
    obj.append_section_bss(bss, bss_len, 4);
    let dbg = obj.add_section(Vec::new(), b".debug_info".to_vec(), SectionKind::Debug);
    obj.append_section_data(dbg, &vec![0u8; debug_len], 1);

    let path = NormalizedPath::new(temp.path().join(name));
    std::fs::write(path.as_path(), obj.write().unwrap()).unwrap();
    path
}

#[test]
fn artifact_under_flash_size_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 1024);
    check_artifact_fits_flash(artifact.as_path(), Some(65_536), "test_board").unwrap();
}

#[test]
fn artifact_exactly_at_flash_size_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 65_536);
    check_artifact_fits_flash(artifact.as_path(), Some(65_536), "test_board").unwrap();
}

#[test]
fn artifact_one_byte_over_overflows() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 65_537);
    let err = check_artifact_fits_flash(artifact.as_path(), Some(65_536), "lpc845brk").unwrap_err();
    match err {
        FbuildError::FirmwareTooLarge {
            board,
            actual,
            max,
            percent_used,
        } => {
            assert_eq!(board, "lpc845brk");
            assert_eq!(actual, 65_537);
            assert_eq!(max, 65_536);
            assert!(percent_used > 100.0);
        }
        other => panic!("expected FirmwareTooLarge, got {other:?}"),
    }
}

/// LPC845-BRK row: real-world numbers from FastLED/FastLED#3339.
/// 53.85 KB of 64 KB → 84% — under the warn threshold, fine.
#[test]
fn lpc845_fastled_bringup_firmware_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let actual_bytes: usize = (53.85 * 1024.0) as usize;
    let max_bytes: u64 = 64 * 1024;
    let artifact = make_artifact(&tmp, actual_bytes);
    check_artifact_fits_flash(artifact.as_path(), Some(max_bytes), "lpc845brk").unwrap();
}

/// LPC845-BRK at 92% — should succeed but warn.
#[test]
fn lpc845_at_92_percent_passes_with_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let actual_bytes: usize = (0.92 * 65_536.0) as usize;
    let max_bytes: u64 = 65_536;
    let artifact = make_artifact(&tmp, actual_bytes);
    check_artifact_fits_flash(artifact.as_path(), Some(max_bytes), "lpc845brk").unwrap();
}

/// LPC804: 32 KB flash. 33 KB firmware → overflow.
#[test]
fn lpc804_overflow_is_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 33_792);
    let err = check_artifact_fits_flash(artifact.as_path(), Some(32_768), "lpc804").unwrap_err();
    assert!(matches!(err, FbuildError::FirmwareTooLarge { .. }));
}

/// Teensy 4.0: 2 MB flash. 1 KB firmware → far under, no warning.
#[test]
fn teensy40_small_firmware_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 1024);
    check_artifact_fits_flash(artifact.as_path(), Some(2 * 1024 * 1024), "teensy40").unwrap();
}

/// RP2040 Pico: 2 MB flash. 100 KB firmware → fine.
#[test]
fn rp2040_pico_firmware_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 100 * 1024);
    check_artifact_fits_flash(artifact.as_path(), Some(2 * 1024 * 1024), "pico").unwrap();
}

/// ESP32 (catch-all without maximum_size): skip the check.
#[test]
fn esp32_catchall_without_max_size_skips_check() {
    let tmp = tempfile::tempdir().unwrap();
    // Even a 100-byte artifact passes when max_size is None —
    // esptool runs its own check at deploy time.
    let artifact = make_artifact(&tmp, 100);
    check_artifact_fits_flash(artifact.as_path(), None, "esp32dev").unwrap();
}

#[test]
fn missing_artifact_surfaces_io_error() {
    let missing = std::path::Path::new("/tmp/this/does/not/exist");
    let err = check_artifact_fits_flash(missing, Some(1024), "anywhere").unwrap_err();
    assert!(matches!(err, FbuildError::Io(_)));
}

/// Defensive: a malformed board JSON with `maximum_size: 0` must
/// surface as overflow (any non-zero artifact triggers), not
/// silently divide-by-zero.
#[test]
fn zero_max_size_treats_any_artifact_as_overflow() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 1);
    let err = check_artifact_fits_flash(artifact.as_path(), Some(0), "broken_board").unwrap_err();
    assert!(matches!(err, FbuildError::FirmwareTooLarge { .. }));
}

/// Issue #2325: a 20 KB Intel HEX payload is ~56 KB on disk, which exceeds
/// Uno's 32,256-byte flash limit if measured by raw file size, but fits in
/// flash when measured by decoded data-record bytes.
#[test]
fn intel_hex_20kb_payload_fits_in_uno_flash() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_intel_hex(&tmp, "firmware.hex", 20 * 1024);
    let raw_len = std::fs::metadata(artifact.as_path()).unwrap().len();
    assert!(
        raw_len > 32_256,
        "test fixture must exceed max_size on disk (got {raw_len} B)"
    );
    check_artifact_fits_flash(artifact.as_path(), Some(32_256), "uno").unwrap();
}

/// Issue #2325: oversized Intel HEX must report the true decoded payload byte
/// count rather than the ~2.8x larger ASCII file length.
#[test]
fn intel_hex_one_byte_over_reports_exact_payload_size() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_intel_hex(&tmp, "firmware.HEX", 32_257);
    let err = check_artifact_fits_flash(artifact.as_path(), Some(32_256), "uno").unwrap_err();
    match err {
        FbuildError::FirmwareTooLarge {
            board,
            actual,
            max,
            percent_used,
        } => {
            assert_eq!(board, "uno");
            assert_eq!(actual, 32_257);
            assert_eq!(max, 32_256);
            assert!(percent_used > 100.0);
        }
        other => panic!("expected FirmwareTooLarge, got {other:?}"),
    }
}

/// Issue #2325: a 1.5 MiB RP2040 UF2 payload is ~3.0 MiB on disk (2x block
/// framing overhead), which falsely triggers FirmwareTooLarge against a 2 MiB
/// flash limit if raw file size is used.
#[test]
fn uf2_1_5mb_payload_fits_in_pico_2mb_flash() {
    let tmp = tempfile::tempdir().unwrap();
    let payload = vec![0xA5u8; 1536 * 1024];
    let uf2 = crate::rp2040::encode_uf2(&payload);
    let artifact = NormalizedPath::new(tmp.path().join("firmware.uf2"));
    std::fs::write(artifact.as_path(), &uf2).unwrap();
    let raw_len = std::fs::metadata(artifact.as_path()).unwrap().len();
    assert!(
        raw_len > 2 * 1024 * 1024,
        "UF2 file on disk must exceed 2 MiB (got {raw_len} B)"
    );
    check_artifact_fits_flash(artifact.as_path(), Some(2 * 1024 * 1024), "pico").unwrap();
}

/// Issue #2325: oversized UF2 must report exact summed `payloadSize`, not the
/// 512-byte-framed file size on disk.
#[test]
fn uf2_one_byte_over_reports_exact_payload_size() {
    let tmp = tempfile::tempdir().unwrap();
    // 16 blocks * 256 B + 1 block * 1 B = 4097 B payload (8704 B on disk).
    let mut blocks = vec![(0u32, 256u32); 16];
    blocks.push((0u32, 1u32));
    let artifact = make_uf2_blocks(&tmp, "firmware.uf2", &blocks);
    let err = check_artifact_fits_flash(artifact.as_path(), Some(4096), "pico").unwrap_err();
    match err {
        FbuildError::FirmwareTooLarge {
            board, actual, max, ..
        } => {
            assert_eq!(board, "pico");
            assert_eq!(actual, 4097);
            assert_eq!(max, 4096);
        }
        other => panic!("expected FirmwareTooLarge, got {other:?}"),
    }
}

/// Issue #2325: synthetic ELF with small `PT_LOAD` segments + large debug
/// padding fits when `PT_LOAD` `p_filesz` fits, and reports exact `p_filesz`
/// when `max_size` is exceeded by 1 byte.
#[test]
fn elf_pt_load_ignores_debug_padding_and_bss_tail() {
    let tmp = tempfile::tempdir().unwrap();
    // Two PT_LOAD segments: 3000 B code + (1096 B .data / 8192 B memsz with .bss)
    // True flash payload = 4096 B, while raw ELF with 128 KB .debug_info > 132 KB.
    let artifact = make_elf_with_pt_load(
        &tmp,
        "firmware.elf",
        false,
        &[(3000, 3000), (1096, 8192)],
        128 * 1024,
    );
    let raw_len = std::fs::metadata(artifact.as_path()).unwrap().len();
    assert!(
        raw_len > 65_536,
        "ELF with debug padding must exceed flash size on disk (got {raw_len} B)"
    );

    check_artifact_fits_flash(artifact.as_path(), Some(65_536), "lpc845brk").unwrap();
    check_artifact_fits_flash(artifact.as_path(), Some(4096), "lpc845brk").unwrap();

    let err = check_artifact_fits_flash(artifact.as_path(), Some(4095), "lpc845brk").unwrap_err();
    match err {
        FbuildError::FirmwareTooLarge {
            board, actual, max, ..
        } => {
            assert_eq!(board, "lpc845brk");
            assert_eq!(actual, 4096);
            assert_eq!(max, 4095);
        }
        other => panic!("expected FirmwareTooLarge, got {other:?}"),
    }
}

/// Issue #2325: ELF without program headers falls back to summing `SHF_ALLOC`
/// non-`SHT_NOBITS` sections (excluding `.bss` and `.debug_info`).
#[test]
fn elf_without_program_headers_falls_back_to_alloc_sections() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact =
        make_relocatable_elf_without_phdrs(&tmp, "firmware.elf", 2048, 512, 256, 16_384, 100_000);
    let expected_payload = 2048 + 512 + 256;
    check_artifact_fits_flash(artifact.as_path(), Some(4096), "stm32").unwrap();
    let err = check_artifact_fits_flash(artifact.as_path(), Some(expected_payload - 1), "stm32")
        .unwrap_err();
    match err {
        FbuildError::FirmwareTooLarge { actual, max, .. } => {
            assert_eq!(actual, expected_payload);
            assert_eq!(max, expected_payload - 1);
        }
        other => panic!("expected FirmwareTooLarge, got {other:?}"),
    }
}

#[test]
fn malformed_intel_hex_returns_deploy_error() {
    let tmp = tempfile::tempdir().unwrap();

    let cases = [
        ("empty.hex", ""),
        ("missing_colon.hex", "00000001FF\n"),
        ("bad_checksum.hex", ":01000000AA00\n:00000001FF\n"),
        ("truncated.hex", ":04000000AABB\n"),
        ("non_hex.hex", ":01000000ZZ55\n"),
    ];
    for (name, content) in cases {
        let path = NormalizedPath::new(tmp.path().join(name));
        std::fs::write(path.as_path(), content).unwrap();
        let err = check_artifact_fits_flash(path.as_path(), Some(65_536), "uno").unwrap_err();
        assert!(
            matches!(err, FbuildError::DeployFailed(_)),
            "case {name} expected DeployFailed, got {err:?}"
        );
    }
}

#[test]
fn malformed_uf2_returns_deploy_error() {
    let tmp = tempfile::tempdir().unwrap();

    // Non-multiple of 512 bytes
    let short = NormalizedPath::new(tmp.path().join("short.uf2"));
    std::fs::write(short.as_path(), [0u8; 511]).unwrap();
    let err = check_artifact_fits_flash(short.as_path(), Some(65_536), "pico").unwrap_err();
    assert!(matches!(err, FbuildError::DeployFailed(_)));

    // Empty file
    let empty = NormalizedPath::new(tmp.path().join("empty.uf2"));
    std::fs::write(empty.as_path(), []).unwrap();
    let err = check_artifact_fits_flash(empty.as_path(), Some(65_536), "pico").unwrap_err();
    assert!(matches!(err, FbuildError::DeployFailed(_)));

    // Bad magic
    let bad_magic = NormalizedPath::new(tmp.path().join("bad_magic.uf2"));
    std::fs::write(bad_magic.as_path(), [0u8; 512]).unwrap();
    let err = check_artifact_fits_flash(bad_magic.as_path(), Some(65_536), "pico").unwrap_err();
    assert!(matches!(err, FbuildError::DeployFailed(_)));

    // payloadSize > 476 (max data region in a 512-byte UF2 block)
    let bad_payload = make_uf2_blocks(&tmp, "bad_payload.uf2", &[(0, 477)]);
    let err = check_artifact_fits_flash(bad_payload.as_path(), Some(65_536), "pico").unwrap_err();
    assert!(matches!(err, FbuildError::DeployFailed(_)));
}

#[test]
fn malformed_elf_returns_deploy_error() {
    let tmp = tempfile::tempdir().unwrap();
    let garbage = NormalizedPath::new(tmp.path().join("garbage.elf"));
    std::fs::write(garbage.as_path(), b"not an elf binary").unwrap();
    let err = check_artifact_fits_flash(garbage.as_path(), Some(65_536), "lpc845brk").unwrap_err();
    assert!(matches!(err, FbuildError::DeployFailed(_)));
}

#[test]
fn measure_flash_payload_bytes_handles_bin_and_unknown_extensions() {
    let tmp = tempfile::tempdir().unwrap();

    let bin = make_artifact(&tmp, 1234);
    assert_eq!(measure_flash_payload_bytes(bin.as_path()).unwrap(), 1234);

    let raw = NormalizedPath::new(tmp.path().join("firmware.img"));
    std::fs::write(raw.as_path(), [0xFFu8; 777]).unwrap();
    assert_eq!(measure_flash_payload_bytes(raw.as_path()).unwrap(), 777);

    let no_ext = NormalizedPath::new(tmp.path().join("firmware"));
    std::fs::write(no_ext.as_path(), [0x11u8; 42]).unwrap();
    assert_eq!(measure_flash_payload_bytes(no_ext.as_path()).unwrap(), 42);
}

#[test]
fn measure_flash_payload_bytes_handles_crlf_bom_and_non_data_hex_records() {
    let tmp = tempfile::tempdir().unwrap();
    let mut content = String::from("\u{FEFF}");
    // Extended segment address (0x02), start segment address (0x03),
    // extended linear address (0x04), start linear address (0x05),
    // plus two data records (16 B + 5 B = 21 B), blank lines, CRLF, and EOF.
    push_ihex_record(&mut content, 0, 0x02, &[0x10, 0x00]);
    push_ihex_record(&mut content, 0, 0x03, &[0x00, 0x00, 0x01, 0x00]);
    push_ihex_record(&mut content, 0, 0x04, &[0x08, 0x00]);
    push_ihex_record(&mut content, 0x0000, 0x00, &[0xAAu8; 16]);
    content.push('\n');
    push_ihex_record(&mut content, 0x0010, 0x00, &[0xBBu8; 5]);
    push_ihex_record(&mut content, 0, 0x05, &[0x08, 0x00, 0x00, 0x01]);
    push_ihex_record(&mut content, 0, 0x01, &[]);
    let crlf = content.replace('\n', "\r\n");

    let path = NormalizedPath::new(tmp.path().join("firmware.ihex"));
    std::fs::write(path.as_path(), crlf).unwrap();
    assert_eq!(measure_flash_payload_bytes(path.as_path()).unwrap(), 21);
}

#[test]
fn measure_flash_payload_bytes_rejects_invalid_utf8_and_unknown_hex_record_type() {
    let tmp = tempfile::tempdir().unwrap();

    let non_utf8 = NormalizedPath::new(tmp.path().join("binary.hex"));
    std::fs::write(non_utf8.as_path(), [0xFFu8, 0xFE, 0x00, 0x01]).unwrap();
    assert!(matches!(
        measure_flash_payload_bytes(non_utf8.as_path()).unwrap_err(),
        FbuildError::DeployFailed(_)
    ));

    let mut bad_type = String::new();
    push_ihex_record(&mut bad_type, 0, 0x06, &[0x01]);
    let bad_type_path = NormalizedPath::new(tmp.path().join("bad_type.hex"));
    std::fs::write(bad_type_path.as_path(), bad_type).unwrap();
    assert!(matches!(
        measure_flash_payload_bytes(bad_type_path.as_path()).unwrap_err(),
        FbuildError::DeployFailed(_)
    ));
}

#[test]
fn measure_flash_payload_bytes_skips_uf2_not_main_flash_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    // 2 flash blocks (256 B each) + 1 NOT_MAIN_FLASH comment block (256 B)
    let artifact = make_uf2_blocks(
        &tmp,
        "mixed.uf2",
        &[(0x0000_2000, 256), (0x0000_0001, 256), (0x0000_2000, 128)],
    );
    assert_eq!(
        measure_flash_payload_bytes(artifact.as_path()).unwrap(),
        384
    );
}

#[test]
fn measure_flash_payload_bytes_handles_elf64_pt_load() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_elf_with_pt_load(
        &tmp,
        "firmware64.elf",
        true,
        &[(4096, 4096), (512, 8192)],
        64 * 1024,
    );
    assert_eq!(
        measure_flash_payload_bytes(artifact.as_path()).unwrap(),
        4608
    );
}

#[test]
fn measure_flash_payload_bytes_surfaces_io_error_for_missing_files() {
    for raw in [
        "/tmp/fbuild-nonexistent-size-check/missing.bin",
        "/tmp/fbuild-nonexistent-size-check/missing.hex",
        "/tmp/fbuild-nonexistent-size-check/missing.uf2",
        "/tmp/fbuild-nonexistent-size-check/missing.elf",
    ] {
        let err = measure_flash_payload_bytes(std::path::Path::new(raw)).unwrap_err();
        assert!(
            matches!(err, FbuildError::Io(_)),
            "expected Io error for {raw}, got {err:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// FastLED/fbuild#2389 — deploy preflight wiring.
//
// These drive `preflight_artifact_for_board` with the REAL bundled board
// database (an `uno` config resolves to `max_flash == 32256`), so the ceiling
// under test is the same one the daemon's deploy handler hands the deployer.
// ---------------------------------------------------------------------------

/// The bundled `uno` board: 32256 B of usable flash (2 KB reserved for the
/// Optiboot bootloader).
fn uno_board() -> fbuild_config::BoardConfig {
    let board = fbuild_config::BoardConfig::from_board_id_or_default(
        "uno",
        "uno",
        &std::collections::HashMap::new(),
        None,
    );
    assert_eq!(
        board.max_flash,
        Some(32_256),
        "bundled uno board must declare its usable flash ceiling"
    );
    board
}

fn assert_too_large(err: FbuildError, expected_actual: u64, expected_board: &str) {
    match err {
        FbuildError::FirmwareTooLarge {
            board,
            actual,
            max,
            percent_used,
        } => {
            assert!(
                board.eq_ignore_ascii_case(expected_board),
                "preflight reported board {board:?}, expected {expected_board:?}"
            );
            assert_eq!(actual, expected_actual);
            assert_eq!(max, 32_256);
            assert!(percent_used > 100.0, "percent_used={percent_used}");
        }
        other => panic!("expected FirmwareTooLarge, got {other:?}"),
    }
}

#[test]
fn preflight_rejects_oversized_bin_against_the_board_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 40_000);
    let err = preflight_artifact_for_board(artifact.as_path(), &uno_board(), false).unwrap_err();
    assert_too_large(err, 40_000, "uno");
}

#[test]
fn preflight_rejects_oversized_hex_payload_not_raw_file_size() {
    let tmp = tempfile::tempdir().unwrap();
    // 40 KB of flash payload, ~118 KB on disk (Intel HEX escapes every byte).
    let artifact = make_intel_hex(&tmp, "big.hex", 40_000);
    let raw_len = std::fs::metadata(artifact.as_path()).unwrap().len();
    assert!(
        raw_len > 32_256,
        "fixture must be larger on disk than the ceiling, got {raw_len}"
    );
    let err = preflight_artifact_for_board(artifact.as_path(), &uno_board(), false).unwrap_err();
    assert_too_large(err, 40_000, "uno");
}

#[test]
fn preflight_accepts_hex_whose_raw_file_is_bigger_than_the_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    // 20 KB of flash payload -> ~59 KB of ASCII on disk, i.e. a naive
    // file-length check would reject it; the format-aware measure must not.
    let artifact = make_intel_hex(&tmp, "fits.hex", 20_000);
    let raw_len = std::fs::metadata(artifact.as_path()).unwrap().len();
    assert!(
        raw_len > 32_256,
        "fixture must be larger on disk than the ceiling, got {raw_len}"
    );
    preflight_artifact_for_board(artifact.as_path(), &uno_board(), false)
        .expect("20 KB payload fits in 32256 B of flash");
}

#[test]
fn preflight_accepts_in_budget_uf2_whose_raw_file_is_bigger_than_the_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    // 100 blocks x 256 B payload = 25600 B of flash, 51 200 B on disk
    // (UF2 wraps every payload in a 512 B block).
    let blocks = vec![(0u32, 256u32); 100];
    let artifact = make_uf2_blocks(&tmp, "fits.uf2", &blocks);
    let raw_len = std::fs::metadata(artifact.as_path()).unwrap().len();
    assert!(raw_len > 32_256, "fixture must exceed the ceiling on disk");
    preflight_artifact_for_board(artifact.as_path(), &uno_board(), false)
        .expect("25600 B UF2 payload fits in 32256 B of flash");
}

#[test]
fn preflight_rejects_oversized_uf2_payload() {
    let tmp = tempfile::tempdir().unwrap();
    // 140 blocks x 256 B payload = 35840 B of flash.
    let blocks = vec![(0u32, 256u32); 140];
    let artifact = make_uf2_blocks(&tmp, "big.uf2", &blocks);
    let err = preflight_artifact_for_board(artifact.as_path(), &uno_board(), false).unwrap_err();
    assert_too_large(err, 35_840, "uno");
}

#[test]
fn preflight_skip_flag_bypasses_the_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 40_000);
    preflight_artifact_for_board(artifact.as_path(), &uno_board(), true)
        .expect("--skip-flash-size-preflight must bypass the check");
}

#[test]
fn preflight_skips_boards_without_a_declared_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = make_artifact(&tmp, 8 * 1024 * 1024);
    let mut board = uno_board();
    board.max_flash = None;
    preflight_artifact_for_board(artifact.as_path(), &board, false)
        .expect("no ceiling (e.g. ESP32 catch-all) must not fail the preflight");
}
