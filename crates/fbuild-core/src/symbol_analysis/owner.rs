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
    let owner = trim_pool_suffix(strip_placement(rest));
    (!owner.is_empty() && pool_kind(owner).is_none()).then(|| owner.to_string())
}

/// Name for the string or constant pool an object has without a symbol, such
/// as `.rodata.str1.4` (FastLED/fbuild#2684). `None` for any other section.
pub fn pool_name(input_section: &str, object: &str) -> Option<String> {
    let last = [".rodata.", ".data.rel.ro.", ".data."]
        .iter()
        .find_map(|prefix| input_section.strip_prefix(prefix))?;
    pool_kind(last).map(|kind| format!("[{kind}] {object}"))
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
fn pool_kind(suffix: &str) -> Option<&'static str> {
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
    [".str", ".cst"]
        .iter()
        .filter_map(|mark| owner.rfind(mark))
        .find(|&at| pool_kind(&owner[at + 1..]).is_some())
        .map_or(owner, |at| &owner[..at])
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
}
