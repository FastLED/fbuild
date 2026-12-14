//! Effective compile flags for ESP32 library archives.
//!
//! PlatformIO's `build_unflags` removes tokens from the *effective* compile
//! command. The four ESP32 library paths — `lib_deps`, local `lib/`
//! libraries, project-as-library, and bundled framework libraries — each built
//! their flags with `apply_overlay_flags` alone, so an unflag such as
//! `-flto=auto` survived into the archive compile. That also left
//! `pick_archiver` choosing `gcc-ar` and made the framework cache signature
//! unresponsive to `build_unflags` changes (FastLED/fbuild#2311).
//!
//! This mirrors the RP2040 mbed-library path
//! (`crates/fbuild-build-arm/src/rp2040/mbed_libraries.rs`).

use crate::compiler::Compiler;
use crate::flag_overlay::{LanguageExtraFlags, apply_overlay_flags};

/// Base `(c_flags, cpp_flags)` for a library archive with PlatformIO's
/// `build_unflags` folded in.
pub(super) fn library_compile_flags(
    compiler: &dyn Compiler,
    overlay: &LanguageExtraFlags,
    unflags: &[String],
) -> (Vec<String>, Vec<String>) {
    (
        effective_flags(compiler.c_flags(), overlay, unflags, "library.c"),
        effective_flags(compiler.cpp_flags(), overlay, unflags, "library.cpp"),
    )
}

/// Unflag the base flags, apply the overlay, then unflag the merged result.
///
/// Removing before the overlay keeps PlatformIO's replacement pattern working
/// (`build_unflags = -std=gnu++2b` + `build_flags = -std=gnu++17`), while the
/// second pass removes an overlay token that is itself unflagged, exactly as
/// PlatformIO strips the final compile command.
fn effective_flags(
    base: Vec<String>,
    overlay: &LanguageExtraFlags,
    unflags: &[String],
    probe: &str,
) -> Vec<String> {
    let mut base = base;
    crate::pipeline::remove_unflagged_tokens(&mut base, unflags);
    let mut merged = apply_overlay_flags(&base, overlay, probe);
    crate::pipeline::remove_unflagged_tokens(&mut merged, unflags);
    merged
}

pub(super) fn core_archiver<'a>(
    ar: &'a std::path::Path,
    gcc_ar: &'a std::path::Path,
    compiler: &dyn Compiler,
    overlay: &LanguageExtraFlags,
    unflags: &[String],
) -> &'a std::path::Path {
    let (c, cpp) = library_compile_flags(compiler, overlay, unflags);
    crate::pipeline::pick_archiver(ar, gcc_ar, &c, &cpp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esp32::{esp32_compiler::Esp32Compiler, mcu_config::get_mcu_config};
    use fbuild_core::path::NormalizedPath;
    use std::path::Path;

    #[test]
    fn effective_compile_flags_for_core_archiver() {
        let config = get_mcu_config("esp32c6").unwrap();
        let defines = config.defines_map();
        let compiler = Esp32Compiler::new(
            NormalizedPath::new("riscv32-esp-elf-gcc").into_path_buf(),
            NormalizedPath::new("riscv32-esp-elf-g++").into_path_buf(),
            config,
            "160000000L",
            defines,
            Vec::new(),
            fbuild_core::BuildProfile::Release,
            false,
        );
        let ar = Path::new("ar");
        let gcc_ar = Path::new("gcc-ar");
        let unflags = ["-flto=auto".to_owned(), "-fno-rtti".to_owned()];
        let mut overlay = LanguageExtraFlags::default();

        assert_eq!(core_archiver(ar, gcc_ar, &compiler, &overlay, &[]), gcc_ar);
        assert_eq!(core_archiver(ar, gcc_ar, &compiler, &overlay, &unflags), ar);
        overlay.common.push("-flto".to_owned());
        assert_eq!(
            core_archiver(ar, gcc_ar, &compiler, &overlay, &unflags),
            gcc_ar
        );
    }
}
