//! Tests for [`library_compile_flags`] (FastLED/fbuild#2311).
//!
//! The RED half pins the bug: before the fix the helper returned the raw
//! overlay flags, so `build_unflags` never reached a library archive.

use fbuild_core::BuildProfile;
use fbuild_core::path::NormalizedPath;

use super::library_flags::library_compile_flags;
use crate::esp32::esp32_compiler::Esp32Compiler;
use crate::esp32::mcu_config::get_mcu_config;
use crate::flag_overlay::LanguageExtraFlags;

fn compiler(mcu: &str, unflags: &[&str]) -> Esp32Compiler {
    let config = get_mcu_config(mcu).unwrap();
    let mut defines = config.defines_map();
    defines.insert("PLATFORMIO".to_string(), "1".to_string());
    Esp32Compiler::with_temp_dir(
        NormalizedPath::new("/usr/bin/riscv32-esp-elf-gcc")
            .as_path()
            .to_path_buf(),
        NormalizedPath::new("/usr/bin/riscv32-esp-elf-g++")
            .as_path()
            .to_path_buf(),
        config,
        "160000000L",
        defines,
        vec![
            NormalizedPath::new("/framework/cores/esp32")
                .as_path()
                .to_path_buf(),
        ],
        BuildProfile::Release,
        false,
        std::env::temp_dir(),
    )
    .with_build_unflags(unflags.iter().map(|flag| flag.to_string()).collect())
}

fn unflags(flags: &[&str]) -> Vec<String> {
    flags.iter().map(|flag| flag.to_string()).collect()
}

#[test]
fn unflags_are_stripped_from_both_library_languages() {
    let compiler = compiler("esp32c6", &["-flto=auto", "-fno-rtti"]);
    let overlay = LanguageExtraFlags::default();
    let (c_flags, cpp_flags) =
        library_compile_flags(&compiler, &overlay, &unflags(&["-flto=auto", "-fno-rtti"]));

    assert!(
        !c_flags.contains(&"-flto=auto".to_string()),
        "build_unflags must strip -flto=auto from library C flags: {c_flags:?}"
    );
    assert!(
        !cpp_flags.contains(&"-flto=auto".to_string()),
        "build_unflags must strip -flto=auto from library C++ flags: {cpp_flags:?}"
    );
    assert!(
        !cpp_flags.contains(&"-fno-rtti".to_string()),
        "build_unflags must strip -fno-rtti from library C++ flags: {cpp_flags:?}"
    );
}

#[test]
fn an_unflagged_lto_token_selects_the_plain_archiver() {
    let compiler = compiler("esp32c6", &["-flto=auto"]);
    let overlay = LanguageExtraFlags::default();
    let ar = NormalizedPath::new("/toolchain/bin/riscv32-esp-elf-ar")
        .as_path()
        .to_path_buf();
    let gcc_ar = NormalizedPath::new("/toolchain/bin/riscv32-esp-elf-gcc-ar")
        .as_path()
        .to_path_buf();

    let (with_lto_c, with_lto_cpp) = library_compile_flags(&compiler, &overlay, &[]);
    assert_eq!(
        crate::pipeline::pick_archiver(&ar, &gcc_ar, &with_lto_c, &with_lto_cpp),
        gcc_ar.as_path(),
        "control: an unflagged -flto=auto must select gcc-ar"
    );

    let (c_flags, cpp_flags) =
        library_compile_flags(&compiler, &overlay, &unflags(&["-flto=auto"]));
    assert_eq!(
        crate::pipeline::pick_archiver(&ar, &gcc_ar, &c_flags, &cpp_flags),
        ar.as_path(),
        "an unflagged -flto=auto must select plain ar, matching the archive's real flags"
    );
}

#[test]
fn changing_build_unflags_changes_the_framework_cache_signature() {
    let compiler = compiler("esp32c6", &["-flto=auto"]);
    let overlay = LanguageExtraFlags::default();
    let (plain_c, plain_cpp) = library_compile_flags(&compiler, &overlay, &[]);
    let (stripped_c, stripped_cpp) =
        library_compile_flags(&compiler, &overlay, &unflags(&["-flto=auto"]));

    assert_ne!(
        crate::esp32::orchestrator::helpers::framework_signature(&[], &plain_c, &plain_cpp),
        crate::esp32::orchestrator::helpers::framework_signature(&[], &stripped_c, &stripped_cpp),
        "the framework cache signature must react to build_unflags"
    );
}

#[test]
fn unflagging_a_standard_flag_keeps_the_overlay_replacement() {
    let compiler = compiler("esp32c6", &["-std=gnu++2b"]);
    let overlay = LanguageExtraFlags {
        common: Vec::new(),
        c: Vec::new(),
        cxx: vec!["-std=gnu++17".to_string()],
        asm: Vec::new(),
    };

    let (_, cpp_flags) = library_compile_flags(&compiler, &overlay, &unflags(&["-std=gnu++2b"]));

    assert!(
        !cpp_flags.contains(&"-std=gnu++2b".to_string()),
        "the unflagged framework standard must be gone: {cpp_flags:?}"
    );
    assert!(
        cpp_flags.contains(&"-std=gnu++17".to_string()),
        "the build_flags replacement must survive: {cpp_flags:?}"
    );
    assert_eq!(
        cpp_flags
            .iter()
            .filter(|flag| *flag == "-std=gnu++17")
            .count(),
        1,
        "the overlay must be applied exactly once: {cpp_flags:?}"
    );
    assert_eq!(
        cpp_flags
            .iter()
            .filter(|flag| flag.starts_with("-std="))
            .count(),
        1,
        "exactly one standard flag may reach the archive compile: {cpp_flags:?}"
    );
}

#[test]
fn an_empty_unflag_set_leaves_the_flags_untouched() {
    let compiler = compiler("esp32c6", &[]);
    let overlay = LanguageExtraFlags::default();
    let (c_flags, cpp_flags) = library_compile_flags(&compiler, &overlay, &[]);
    assert!(c_flags.contains(&"-flto=auto".to_string()));
    assert!(cpp_flags.contains(&"-flto=auto".to_string()));
    assert!(cpp_flags.contains(&"-std=gnu++2b".to_string()));
}
