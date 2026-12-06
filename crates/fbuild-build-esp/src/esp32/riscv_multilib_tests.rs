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
#[test]
fn ensure_chip_multilib_fixes_the_real_toolchain() {
    let Some(gcc) = find_cached_riscv_gcc() else {
        eprintln!("skipped: no riscv32-esp-elf toolchain in the fbuild cache");
        return;
    };
    let plain = flags(&[
        "-nostartfiles",
        "-fno-rtti",
        "-march=rv32imac_zicsr_zifencei",
    ]);
    let corrected = ensure_chip_multilib(&gcc, plain.clone());
    let resolved = multi_directory(&gcc, &corrected);
    assert!(
        resolved.contains('/'),
        "expected a real multilib, got {resolved:?} from flags {corrected:?}"
    );
    assert_ne!(
        corrected, plain,
        "the 15.x toolchain must be corrected (plain march has no multilib)"
    );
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

fn find_cached_riscv_gcc() -> Option<NormalizedPath> {
    // The same cache root the builder uses (honours FBUILD_CACHE_DIR), so the
    // test runs against whatever toolchain this host has installed.
    let root = fbuild_paths::get_cache_root().join("toolchains/toolchain-riscv32-esp");
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        for version in std::fs::read_dir(entry.path()).ok()?.flatten() {
            let gcc = version
                .path()
                .join("riscv32-esp-elf/bin/riscv32-esp-elf-gcc");
            if gcc.is_file() {
                return Some(NormalizedPath::new(gcc));
            }
        }
    }
    None
}
