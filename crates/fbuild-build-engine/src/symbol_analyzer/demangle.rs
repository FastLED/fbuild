//! Readable C++ names (FastLED/fbuild#2687).
//!
//! The toolchain's `c++filt` is asked first, because its wording is what users
//! search for. Without a usable one the built-in demangler does the job; it
//! writes a few things differently, for example `{vtable(Foo)}`.

use std::borrow::Cow;
use std::path::Path;

use fbuild_core::subprocess::run_command_with_stdin;
use fbuild_core::{FbuildError, Result};

/// Deeply nested template names need more than the default of 96.
const RECURSION_LIMIT: u32 = 1024;

/// The readable form of every name, in the same order, what made them, and a
/// warning when an asked-for `c++filt` could not be used (FastLED/fbuild#2680).
/// Names that are not C++ come back unchanged.
pub(super) async fn demangle(
    mangled: &[String],
    cppfilt: Option<&Path>,
) -> (Vec<String>, String, Option<String>) {
    let mut warning = None;
    let names: Vec<Cow<'_, str>> = mangled.iter().map(|name| gnu_clone_name(name)).collect();
    if let Some(cppfilt) = cppfilt {
        match run_cppfilt(&names, cppfilt).await {
            Ok(demangled) => return (demangled, cppfilt.display().to_string(), None),
            Err(error) => {
                tracing::warn!("{error}; using the built-in demangler");
                warning = Some(format!(
                    "c++filt could not be used ({error}); names come from the built-in demangler"
                ));
            }
        }
    }
    let demangled = names.iter().map(|name| demangle_name(name)).collect();
    (demangled, "built-in".to_string(), warning)
}

/// Xtensa GCC writes `foo$isra$0` where other targets have `foo.isra.0`, the
/// only form demanglers know.
fn gnu_clone_name(mangled: &str) -> Cow<'_, str> {
    use cpp_demangle::{BorrowedSymbol, ParseOptions};

    if !mangled.starts_with("_Z") || !mangled.contains('$') {
        return Cow::Borrowed(mangled);
    }
    // Even `foo$isra$0` can be a length-prefixed identifier. Only inspect
    // bytes left over after parsing the Itanium name.
    let parse = ParseOptions::default().recursion_limit(RECURSION_LIMIT);
    let Ok((_, tail)) = BorrowedSymbol::with_tail_and_options(mangled.as_bytes(), &parse) else {
        return Cow::Borrowed(mangled);
    };
    let (base, suffix) = mangled.split_at(mangled.len() - tail.len());
    let Some(clones) = suffix.strip_prefix('$') else {
        return Cow::Borrowed(mangled);
    };
    let mut parts = clones.split('$');
    while let Some(kind) = parts.next() {
        if !matches!(kind, "isra" | "constprop" | "part")
            || !parts
                .next()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return Cow::Borrowed(mangled);
        }
    }
    Cow::Owned(format!("{base}{}", suffix.replace('$', ".")))
}

fn demangle_name(name: &str) -> String {
    use cpp_demangle::{DemangleOptions, ParseOptions, Symbol};

    let parse = ParseOptions::default().recursion_limit(RECURSION_LIMIT);
    let print = DemangleOptions::new().recursion_limit(RECURSION_LIMIT);
    Symbol::new_with_options(name, &parse)
        .ok()
        .and_then(|symbol| symbol.demangle_with_options(&print).ok())
        .unwrap_or_else(|| name.to_string())
}

/// All names through one `c++filt` process. It echoes a name it cannot read.
async fn run_cppfilt(names: &[Cow<'_, str>], cppfilt: &Path) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let command = cppfilt.to_string_lossy();
    // Bounded, so that a stuck child cannot freeze the report
    // (FastLED/fbuild#809).
    let output = run_command_with_stdin(
        &[&*command],
        names.join("\n").as_bytes(),
        None,
        None,
        Some(std::time::Duration::from_secs(60)),
    )
    .await
    .map_err(|error| FbuildError::BuildFailed(format!("cannot run {command}: {error}")))?;
    if !output.success() {
        return Err(FbuildError::BuildFailed(format!(
            "{command} failed (exit={}): {}",
            output.exit_code, output.stderr
        )));
    }
    let demangled: Vec<String> = output.stdout.lines().map(str::to_string).collect();
    // One line more or less would put every following name on a wrong row.
    if demangled.len() != names.len() {
        return Err(FbuildError::BuildFailed(format!(
            "{command} returned {} names for {}",
            demangled.len(),
            names.len()
        )));
    }
    Ok(demangled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANGLED: [&str; 5] = [
        "_ZN2fl20ChannelEngineRMTImpl26emitAllocationFailureErrorEjjji$isra$0",
        "_ZN2fl7Channel10showPixelsEv.constprop.0",
        "_ZTVN2fl7ChannelE",
        "app_main",
        "[merged strings] .flash.rodata",
    ];

    #[test]
    fn dollars_in_identifiers_are_not_clone_separators() {
        for name in [
            "_Z7foo$barv",
            "_Z10foo$isra$0",
            "_Z3foov$other$1",
            "_Z3foov$isra$",
            "_Z3foov$isra$1x",
            "foo$isra$0",
        ] {
            assert_eq!(gnu_clone_name(name), name);
        }
    }

    #[test]
    fn only_clone_suffixes_after_the_identifier_are_normalized() {
        let name = gnu_clone_name("_Z7foo$barv$constprop$12$isra$0");
        assert_eq!(name, "_Z7foo$barv.constprop.12.isra.0");
        assert_eq!(
            demangle_name(&gnu_clone_name("_Z7foo$barv$part$2")),
            "foo$bar() [clone .part.2]"
        );
    }

    #[tokio::test]
    async fn names_are_readable_without_a_cppfilt() {
        let mangled = MANGLED.map(str::to_string);
        for missing in [None, Some(Path::new("/nonexistent/c++filt"))] {
            let (names, tool, warning) = demangle(&mangled, missing).await;
            assert_eq!(tool, "built-in");
            // A c++filt that was asked for and failed is a warning; none was asked for here.
            assert_eq!(warning.is_some(), missing.is_some(), "{missing:?}");
            assert_eq!(
                names,
                [
                    "fl::ChannelEngineRMTImpl::emitAllocationFailureError(unsigned int, \
                     unsigned int, unsigned int, int) [clone .isra.0]",
                    "fl::Channel::showPixels() [clone .constprop.0]",
                    "{vtable(fl::Channel)}",
                    "app_main",
                    "[merged strings] .flash.rodata",
                ]
            );
        }
    }

    #[test]
    fn long_names_are_cut_between_characters() {
        let name = "\u{00e9}".repeat(120);
        let cut = crate::symbol_analyzer::truncate(&name, 100);
        assert_eq!(cut, format!("{}...", "\u{00e9}".repeat(97)));
        assert_eq!(crate::symbol_analyzer::truncate("abcdef", 2), "..");
    }
}
