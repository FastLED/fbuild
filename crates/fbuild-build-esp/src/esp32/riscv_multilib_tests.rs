use super::*;

/// `riscv32-esp-elf` 15.2.0 — the C6 multilib is the `_zaamo_zalrsc` variant.
const GCC15_MULTI_LIB: &str = "\
.;
no-rtti;@fno-rtti
rv32i_zicsr_zifencei/ilp32;@march=rv32i_zicsr_zifencei@mabi=ilp32
rv32i_zicsr_zifencei/ilp32/no-rtti;@march=rv32i_zicsr_zifencei@mabi=ilp32@fno-rtti
rv32imc_zicsr_zifencei/ilp32;@march=rv32imc_zicsr_zifencei@mabi=ilp32
rv32imc_zicsr_zifencei/ilp32/no-rtti;@march=rv32imc_zicsr_zifencei@mabi=ilp32@fno-rtti
rv32imac_zicsr_zifencei_zaamo_zalrsc/ilp32;@march=rv32imac_zicsr_zifencei_zaamo_zalrsc@mabi=ilp32
rv32imac_zicsr_zifencei_zaamo_zalrsc/ilp32/no-rtti;@march=rv32imac_zicsr_zifencei_zaamo_zalrsc@mabi=ilp32@fno-rtti
rv32imac_zicsr_zifencei_zaamo_zalrsc_zcb_zcmp_zcmt/ilp32;@march=rv32imac_zicsr_zifencei_zaamo_zalrsc_zcb_zcmp_zcmt@mabi=ilp32
rv32imac_zicsr_zifencei_zaamo_zalrsc_zcb_zcmp_zcmt/ilp32/no-rtti;@march=rv32imac_zicsr_zifencei_zaamo_zalrsc_zcb_zcmp_zcmt@mabi=ilp32@fno-rtti
rv32imafc_zicsr_zifencei_zaamo_zalrsc/ilp32f;@march=rv32imafc_zicsr_zifencei_zaamo_zalrsc@mabi=ilp32f
rv32imafc_zicsr_zifencei_zaamo_zalrsc/ilp32f/no-rtti;@march=rv32imafc_zicsr_zifencei_zaamo_zalrsc@mabi=ilp32f@fno-rtti
";

/// `riscv32-esp-elf` 14.2.0 — the plain C6 march *is* a multilib here.
const GCC14_MULTI_LIB: &str = "\
.;
no-rtti;@fno-rtti
rv32i_zicsr_zifencei/ilp32;@march=rv32i_zicsr_zifencei@mabi=ilp32
rv32i_zicsr_zifencei/ilp32/no-rtti;@march=rv32i_zicsr_zifencei@mabi=ilp32@fno-rtti
rv32imc_zicsr_zifencei/ilp32;@march=rv32imc_zicsr_zifencei@mabi=ilp32
rv32imc_zicsr_zifencei/ilp32/no-rtti;@march=rv32imc_zicsr_zifencei@mabi=ilp32@fno-rtti
rv32imac_zicsr_zifencei/ilp32;@march=rv32imac_zicsr_zifencei@mabi=ilp32
rv32imac_zicsr_zifencei/ilp32/no-rtti;@march=rv32imac_zicsr_zifencei@mabi=ilp32@fno-rtti
";

fn flags(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

#[test]
fn parse_multi_lib_reads_march_abi_and_rtti() {
    let entries = parse_multi_lib(GCC15_MULTI_LIB);
    assert_eq!(entries.len(), 12, "entry count");
    assert_eq!(
        entries[0].march, None,
        "the default multilib declares nothing"
    );
    assert_eq!(entries[1].march, None);
    assert!(entries[1].no_rtti);
    assert_eq!(
        entries[6].march.as_deref(),
        Some("rv32imac_zicsr_zifencei_zaamo_zalrsc")
    );
    assert_eq!(entries[6].abi.as_deref(), Some("ilp32"));
    assert!(!entries[6].no_rtti);
    assert!(entries[7].no_rtti);
}

#[test]
fn gcc15_plain_c6_march_is_upgraded_to_the_zaamo_multilib() {
    let linker_flags = flags(&[
        "-nostartfiles",
        "-march=rv32imac_zicsr_zifencei",
        "-fno-rtti",
    ]);
    // The reporter's link resolves to the default multilib with `-fno-rtti`.
    let corrected = corrected_link_flags(&linker_flags, "no-rtti", GCC15_MULTI_LIB);
    assert_eq!(
        corrected,
        flags(&[
            "-nostartfiles",
            "-march=rv32imac_zicsr_zifencei_zaamo_zalrsc",
            "-fno-rtti",
            "-mabi=ilp32",
        ])
    );
}

#[test]
fn gcc14_plain_c6_march_needs_no_change() {
    let linker_flags = flags(&["-march=rv32imac_zicsr_zifencei", "-fno-rtti"]);
    // On 14.2 that pair already selects the soft-float multilib.
    let corrected = corrected_link_flags(
        &linker_flags,
        "rv32imac_zicsr_zifencei/ilp32/no-rtti",
        GCC14_MULTI_LIB,
    );
    assert_eq!(corrected, linker_flags);
}

#[test]
fn the_minimal_superset_wins() {
    let entries = parse_multi_lib(GCC15_MULTI_LIB);
    let chosen = soft_float_multilib("rv32imac_zicsr_zifencei", false, &entries).expect("entry");
    assert_eq!(
        chosen.march.as_deref(),
        Some("rv32imac_zicsr_zifencei_zaamo_zalrsc")
    );
}

#[test]
fn the_rtti_dimension_must_match() {
    let entries = parse_multi_lib(GCC15_MULTI_LIB);
    let chosen = soft_float_multilib("rv32imac_zicsr_zifencei", true, &entries).expect("entry");
    assert!(chosen.no_rtti);
    // A link that asks for rtti but whose toolchain only ships no-rtti entries
    // has no valid target, so the flags must stay untouched.
    let only_no_rtti = "rv32imac_zicsr_zifencei/ilp32/no-rtti;@march=rv32imac_zicsr_zifencei@mabi=ilp32@fno-rtti\n";
    let linker_flags = flags(&["-march=rv32imac_zicsr_zifencei"]);
    assert_eq!(
        corrected_link_flags(&linker_flags, "no-rtti", only_no_rtti),
        linker_flags
    );
}

#[test]
fn hard_float_multilibs_are_never_selected() {
    // Only FPU builds exist for this ISA: linking them would put `fmv.w` on a
    // chip without an FPU, so leave the flags alone rather than "fix" them.
    let fpu_only = "\
rv32imafc_zicsr_zifencei_zaamo_zalrsc/ilp32f;@march=rv32imafc_zicsr_zifencei_zaamo_zalrsc@mabi=ilp32f
";
    let linker_flags = flags(&["-march=rv32imac_zicsr_zifencei"]);
    assert_eq!(
        corrected_link_flags(&linker_flags, "no-rtti", fpu_only),
        linker_flags
    );
}

#[test]
fn a_link_line_without_riscv_march_is_untouched() {
    let xtensa = flags(&["-nostartfiles", "-Wl,--gc-sections"]);
    assert_eq!(corrected_link_flags(&xtensa, ".", GCC15_MULTI_LIB), xtensa);
}

#[test]
fn an_exact_march_gains_the_mabi_it_was_missing() {
    let linker_flags = flags(&["-fno-rtti", "-march=rv32imac_zicsr_zifencei_zaamo_zalrsc"]);
    let corrected = corrected_link_flags(&linker_flags, "no-rtti", GCC15_MULTI_LIB);
    assert_eq!(
        corrected,
        flags(&[
            "-fno-rtti",
            "-march=rv32imac_zicsr_zifencei_zaamo_zalrsc",
            "-mabi=ilp32",
        ])
    );
}

/// Wiring check through the real entry point: with an installed 15.x toolchain,
/// the plain C6 march must come back as a pair that names a real multilib.
///
/// The correction only exists for the 15.x layout, where the plain C6 march
/// falls back to the F/D default multilib. Any other cached release already
/// names a soft-float multilib for it and must be left untouched, so this
/// guard looks for the candidate that NEEDS the correction instead of taking
/// whichever toolchain directory `read_dir` returned first: a multi-release
/// cache redded `linux / Check` in a merge group on `corrected == plain` while
/// the same sha was green on its pull-request run (2026-12-22, `196dd9dc`).
#[test]
fn ensure_chip_multilib_fixes_the_real_toolchain() {
    let toolchains = cached_riscv_gccs();
    if toolchains.is_empty() {
        eprintln!("skipped: no riscv32-esp-elf toolchain in the fbuild cache");
        return;
    }
    let plain = flags(&[
        "-nostartfiles",
        "-fno-rtti",
        "-march=rv32imac_zicsr_zifencei",
    ]);
    let mut corrected_count = 0;
    for gcc in toolchains {
        let corrected = ensure_chip_multilib(&gcc, plain.clone());
        // A release whose plain march already resolves to a subdirectory needs
        // no rewriting, and rewriting it would be the bug this test guards.
        if corrected == plain {
            assert!(
                multi_directory(&gcc, &plain).contains('/'),
                "the plain march resolved to the default multilib and was not corrected"
            );
            continue;
        }
        corrected_count += 1;
        let resolved = multi_directory(&gcc, &corrected);
        assert!(
            resolved.contains('/'),
            "expected a real multilib, got {resolved:?} from flags {corrected:?}"
        );
    }
    if corrected_count == 0 {
        eprintln!("skipped: no cached riscv32-esp-elf toolchain needs the multilib correction");
    }
}

fn multi_directory(gcc: &NormalizedPath, flags: &[String]) -> String {
    let mut owned = vec![gcc.to_string_lossy().to_string()];
    owned.extend(flags.iter().cloned());
    owned.push("-print-multi-directory".to_string());
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let output =
        run_command_blocking(&refs, None, None, Some(Duration::from_secs(30))).expect("probe");
    output.stdout.trim().to_string()
}

/// A minimal little-endian ELF32 carrying one `.riscv.attributes` section.
fn synthetic_elf(attributes: &[u8]) -> Vec<u8> {
    let names: &[u8] = b"\0.riscv.attributes\0";
    let attributes_offset = 0x34usize;
    let names_offset = attributes_offset + attributes.len();
    let table_offset = names_offset + names.len();
    let mut elf = vec![0u8; table_offset + 3 * 40];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 1; // 32-bit
    elf[5] = 1; // little-endian
    elf[0x20..0x24].copy_from_slice(&(table_offset as u32).to_le_bytes());
    elf[0x2e..0x30].copy_from_slice(&40u16.to_le_bytes());
    elf[0x30..0x32].copy_from_slice(&3u16.to_le_bytes());
    elf[0x32..0x34].copy_from_slice(&1u16.to_le_bytes());
    elf[attributes_offset..attributes_offset + attributes.len()].copy_from_slice(attributes);
    elf[names_offset..names_offset + names.len()].copy_from_slice(names);
    // Section 1 is the name table itself; section 2 is the attributes.
    let names_header = table_offset + 40;
    elf[names_header + 16..names_header + 20].copy_from_slice(&(names_offset as u32).to_le_bytes());
    elf[names_header + 20..names_header + 24].copy_from_slice(&(names.len() as u32).to_le_bytes());
    let header = table_offset + 2 * 40; // third section header
    elf[header..header + 4].copy_from_slice(&1u32.to_le_bytes()); // sh_name
    elf[header + 4..header + 8].copy_from_slice(&0x7000_0003u32.to_le_bytes()); // SHT_RISCV_ATTRIBUTES
    elf[header + 16..header + 20].copy_from_slice(&(attributes_offset as u32).to_le_bytes());
    elf[header + 20..header + 24].copy_from_slice(&(attributes.len() as u32).to_le_bytes());
    elf
}

/// A file-attributes subsection carrying `arch` under `tag`.
fn attributes_with_tag(tag: u8, arch: &str) -> Vec<u8> {
    // Compact `tag / self-delimiting value` list, as GCC 15 emits it.
    let mut list = vec![tag];
    list.extend_from_slice(arch.as_bytes());
    list.push(0);
    let mut body = b"riscv\0".to_vec(); // vendor name first
    body.push(1); // Tag_File; its length counts this tag byte
    body.extend_from_slice(&((list.len() + 5) as u32).to_le_bytes());
    body.extend_from_slice(&list);
    let mut section = vec![b'A'];
    section.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
    section.extend_from_slice(&body);
    section
}

#[test]
fn elf_riscv_arch_reads_the_file_attribute() {
    let arch = "rv32i2p1_m2p0_a2p1_c2p0_zicsr2p0_zifencei2p0";
    assert_eq!(
        riscv_arch_attribute(&attributes_with_tag(5, arch)).as_deref(),
        Some(arch)
    );
}

#[test]
fn elf_riscv_arch_needs_the_arch_tag() {
    // A list of scalar attributes with no Tag_RISCV_arch must not be mistaken
    // for one: priv_spec 1, priv_spec_minor 11 (what readelf prints at the end
    // of a real section).
    assert_eq!(
        riscv_arch_attribute(&attributes_with_tag(8, "rv32imac")),
        None
    );
    assert_eq!(arch_from_attribute_list(&[0x08, 0x01, 0x0a, 0x0b]), None);
}

#[test]
fn elf_riscv_arch_skips_the_scalar_attributes() {
    // Real sections begin with stack_align (tag 4) before the architecture.
    let list = [
        vec![0x04, 0x10],
        vec![0x05],
        b"rv32imac_zicsr_zifencei\0".to_vec(),
        vec![0x08, 0x01],
    ]
    .concat();
    assert_eq!(
        arch_from_attribute_list(&list).as_deref(),
        Some("rv32imac_zicsr_zifencei")
    );
}

#[test]
fn elf_section_finds_the_attributes_section() {
    let attributes = attributes_with_tag(5, "rv32imac");
    let elf = synthetic_elf(&attributes);
    assert_eq!(
        elf_section(&elf, ".riscv.attributes"),
        Some(&attributes[..])
    );
    assert_eq!(elf_section(&elf, ".text"), None);
    assert_eq!(elf_section(b"not an elf at all", ".riscv.attributes"), None);
}
