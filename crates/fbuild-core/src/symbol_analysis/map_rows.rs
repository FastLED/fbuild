//! Row-level helpers for [`super::parse_linker_map`]: the `0x<addr>
//! 0x<size>` pair and the rule for which input rows are kept.

use super::{InputSectionRange, extract_archive_and_object};

/// Parse the `0x<addr> 0x<size>` pair that follows an input section name.
/// `None` when either token is missing or lacks the `0x` prefix.
pub(super) fn parse_addr_size<'a>(it: &mut impl Iterator<Item = &'a str>) -> Option<(u64, u64)> {
    let addr = it.next()?.strip_prefix("0x")?;
    let size = it.next()?.strip_prefix("0x")?;
    Some((
        u64::from_str_radix(addr, 16).unwrap_or(0),
        u64::from_str_radix(size, 16).unwrap_or(0),
    ))
}

/// Record one input-section row. Rows with no size, a zero address
/// (discarded / tombstoned input) or no source object are dropped, as are
/// rows seen before any output section header.
pub(super) fn push_range<'a>(
    out: &mut Vec<InputSectionRange>,
    output_section: Option<&str>,
    input_section: String,
    addr: u64,
    size: u64,
    source: impl Iterator<Item = &'a str>,
) {
    let src = source.collect::<Vec<_>>().join(" ");
    let Some(output_section) = output_section else {
        return;
    };
    if size == 0 || addr == 0 || src.is_empty() {
        return;
    }
    let (archive, object) = extract_archive_and_object(&src);
    out.push(InputSectionRange {
        addr,
        size,
        output_section: output_section.to_string(),
        input_section,
        archive,
        object,
    });
}
