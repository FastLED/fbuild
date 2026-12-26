//! `.text` / `.rodata` / `.literal` input-section names -> the C++ owner
//! (FastLED/fbuild#425). Split out of `tests.rs` to keep every `.rs` file
//! under the LOC gate.

use super::*;

// ---------------- Issue #425: map-derived owner extraction ----------------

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
