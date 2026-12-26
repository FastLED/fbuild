//! Which symbol an input section belongs to, read from its name.

/// Extract the mangled owner symbol from a per-symbol input-section
/// name. Returns `None` when the section doesn't carry an owner
/// (typically: catch-all `.rodata` blocks, compiler-generated runtime
/// helper sections without `-fdata-sections` granularity, and an object's
/// own string and constant pools; see [`pool_name`]).
///
/// Recognised forms:
/// - `.text.<owner>` / `.literal.<owner>` — code + Xtensa literal pool
/// - `.text.unlikely.<owner>`, and the same with `startup`, `hot`, `exit`
/// - `.rodata.<owner>` / `.rodata.<owner>.str1.<N>` / `.rodata.<owner>.cst<N>`
/// - `.data.<owner>` / `.bss.<owner>` / `.data.rel.ro.<owner>`
/// - `.gnu.linkonce.t.<owner>` / `.gnu.linkonce.r.<owner>` /
///   `.gnu.linkonce.d.<owner>` (COMDAT)
///
/// `<owner>` is whatever non-empty token follows the recognised
/// prefix once any sub-section suffix (`.str1.<N>`, `.cst<N>`) is
/// trimmed. Compiler-emitted owners virtually always begin with `_Z`
/// (C++ mangled) or are plain C identifiers — both are returned
/// verbatim so the caller can demangle.
pub fn extract_owner_from_section(input_section: &str) -> Option<String> {
    // `.data.rel.ro.` must come before `.data.`.
    const PREFIXES: &[&str] = &[
        ".data.rel.ro.",
        ".gnu.linkonce.t.",
        ".gnu.linkonce.r.",
        ".gnu.linkonce.d.",
        ".gnu.linkonce.b.",
        ".text.",
        ".literal.",
        ".rodata.",
        ".data.",
        ".bss.",
    ];
    let rest = PREFIXES
        .iter()
        .find_map(|prefix| input_section.strip_prefix(prefix))?;
    let owner = strip_placement(rest);
    if pool_section(input_section).is_none() {
        return (!owner.is_empty()).then(|| owner.to_string());
    }
    let owner = trim_pool_suffix(owner);
    (!owner.is_empty() && pool_kind(owner).is_none()).then(|| owner.to_string())
}

/// Name for the string or constant pool an object has without a symbol, such
/// as `.rodata.str1.4` (FastLED/fbuild#2684). `None` for any other section.
pub fn pool_name(input_section: &str, object: &str) -> Option<String> {
    let last = pool_section(input_section)?;
    pool_kind(last).map(|kind| format!("[{kind}] {object}"))
}

fn pool_section(input_section: &str) -> Option<&str> {
    [".rodata.", ".data.rel.ro.", ".data."]
        .iter()
        .find_map(|prefix| input_section.strip_prefix(prefix))
}

/// The `str<size>.<align>` or `cst<size>` a mergeable section's name ends in.
pub(super) fn pool_suffix(input_section: &str) -> Option<&str> {
    pool_section(input_section)?;
    suffix_of(input_section)
}

fn suffix_of(input_section: &str) -> Option<&str> {
    [".str", ".cst"]
        .iter()
        .filter_map(|mark| input_section.rfind(mark))
        .map(|at| &input_section[at + 1..])
        .find(|suffix| pool_kind(suffix).is_some())
}

/// Drop the word GCC puts before the function name to group cold, hot and
/// startup code. `.text.exit` alone is the function `exit`, and
/// `.text.exit.part.0` a piece of it.
fn strip_placement(rest: &str) -> &str {
    const CLONE_SUFFIXES: [&str; 5] = ["cold", "constprop", "isra", "lto_priv", "part"];
    ["unlikely.", "startup.", "hot.", "exit."]
        .iter()
        .find_map(|word| rest.strip_prefix(word))
        .filter(|owner| {
            let first = owner.split('.').next().unwrap_or_default();
            !first.is_empty() && !CLONE_SUFFIXES.contains(&first)
        })
        .unwrap_or(rest)
}

/// What a mergeable-section suffix (`str<size>.<align>`, `cst<size>`) holds.
pub(super) fn pool_kind(suffix: &str) -> Option<&'static str> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((size, align)) = suffix
        .strip_prefix("str")
        .and_then(|rest| rest.split_once('.'))
    {
        return (digits(size) && digits(align)).then_some("string pool");
    }
    suffix
        .strip_prefix("cst")
        .is_some_and(digits)
        .then_some("constant pool")
}

/// Trim a single `.str<N>.<M>` or `.cst<N>` suffix if present. Only the last
/// one: the owner itself may contain dots.
fn trim_pool_suffix(owner: &str) -> &str {
    suffix_of(owner).map_or(owner, |suffix| &owner[..owner.len() - suffix.len() - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_and_pools_are_told_apart() {
        for (section, owner, pool) in [
            (".text.unlikely._ZN2fl3fooEv", Some("_ZN2fl3fooEv"), None),
            (".text.startup.main", Some("main"), None),
            (".text.exit", Some("exit"), None),
            (".text.exit.part.0", Some("exit.part.0"), None),
            (".rodata.foo.str1.4", Some("foo"), None),
            (".rodata.foo.cst16", Some("foo"), None),
            (".rodata.str1.4", None, Some("[string pool] a.o")),
            (".rodata.str4.4", None, Some("[string pool] a.o")),
            (".rodata.cst8", None, Some("[constant pool] a.o")),
            (".rodata.string_table", Some("string_table"), None),
            (".rodata.cstdio", Some("cstdio"), None),
            (".rodata", None, None),
            (".rodata.", None, None),
        ] {
            assert_eq!(
                extract_owner_from_section(section).as_deref(),
                owner,
                "{section}"
            );
            assert_eq!(pool_name(section, "a.o").as_deref(), pool, "{section}");
        }
    }

    #[test]
    fn extract_owner_text() {
        assert_eq!(
            extract_owner_from_section(".text._ZN2fl7Channel10showPixelsEv").as_deref(),
            Some("_ZN2fl7Channel10showPixelsEv")
        );
    }

    #[test]
    fn extract_owner_rodata_bare() {
        assert_eq!(
            extract_owner_from_section(".rodata._ZN2fl5audio8detector4VibeC1Ev").as_deref(),
            Some("_ZN2fl5audio8detector4VibeC1Ev")
        );
    }

    #[test]
    fn extract_owner_rodata_str1() {
        // The dominant case for the FL_WARN/FL_LOG string pool that
        // motivated this issue: per-function string fragments.
        assert_eq!(
            extract_owner_from_section(".rodata._ZNK2fl5audio8detector4Vibe7getNameEv.str1.1")
                .as_deref(),
            Some("_ZNK2fl5audio8detector4Vibe7getNameEv")
        );
        assert_eq!(
            extract_owner_from_section(".rodata.foo.str1.8").as_deref(),
            Some("foo")
        );
    }

    #[test]
    fn extract_owner_rodata_cst() {
        // Constant pool fragments (cst4 = 4-byte aligned, cst16 = 16-byte aligned).
        assert_eq!(
            extract_owner_from_section(".rodata.foo.cst4").as_deref(),
            Some("foo")
        );
        assert_eq!(
            extract_owner_from_section(".rodata.foo.cst16").as_deref(),
            Some("foo")
        );
    }

    #[test]
    fn extract_owner_literal_xtensa() {
        // Xtensa literal pools attached to a function.
        assert_eq!(
            extract_owner_from_section(".literal._ZN2fl7ChannelC2Ev").as_deref(),
            Some("_ZN2fl7ChannelC2Ev")
        );
    }

    #[test]
    fn extract_owner_data_and_bss() {
        assert_eq!(
            extract_owner_from_section(".data.g_state").as_deref(),
            Some("g_state")
        );
        assert_eq!(
            extract_owner_from_section(".bss.g_buf").as_deref(),
            Some("g_buf")
        );
    }

    #[test]
    fn extract_owner_gnu_linkonce_and_rel_ro() {
        // COMDAT (older GCC) and vtable relocation-read-only sections.
        assert_eq!(
            extract_owner_from_section(".gnu.linkonce.t._ZN3foo3barEv").as_deref(),
            Some("_ZN3foo3barEv")
        );
        assert_eq!(
            extract_owner_from_section(".gnu.linkonce.r._ZTV3foo").as_deref(),
            Some("_ZTV3foo")
        );
        assert_eq!(
            extract_owner_from_section(".data.rel.ro._ZTV3foo").as_deref(),
            Some("_ZTV3foo")
        );
    }

    #[test]
    fn extract_owner_returns_none_for_unknown_shapes() {
        // Catch-all `.rodata` (no per-symbol granularity).
        assert!(extract_owner_from_section(".rodata").is_none());
        // Anonymous filler.
        assert!(extract_owner_from_section(".comment").is_none());
        // Bare `.text` (compiled without -ffunction-sections).
        assert!(extract_owner_from_section(".text").is_none());
        // Suffix-only would also be empty.
        assert!(extract_owner_from_section(".rodata.").is_none());
    }

    #[test]
    fn extract_owner_str1_with_non_digit_tail_is_owner() {
        // Don't over-strip: a function named `foo.str1.bar` (legal,
        // rare) should not have its tail trimmed since "bar" isn't
        // digits.
        assert_eq!(
            extract_owner_from_section(".rodata.foo.str1.bar").as_deref(),
            Some("foo.str1.bar")
        );
    }
}
