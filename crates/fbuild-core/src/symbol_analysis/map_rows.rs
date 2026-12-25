//! Row-level helpers for [`super::parse_linker_map`]: the `0x<addr>
//! 0x<size>` pair, the output section being read, and the rule for which
//! input rows are kept.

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

/// The output section whose rows are being read.
pub(super) struct OutputSection {
    name: String,
    /// Size of the section when it starts at address 0, else 0. A row at
    /// address 0 is real only if it fits in here (FastLED/fbuild#2620).
    zero_based_size: u64,
}

impl OutputSection {
    pub(super) fn new(name: &str, addr: &str, size: &str) -> Self {
        let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        let zero_based_size = match (hex(addr), hex(size)) {
            (Some(0), Some(size)) => size,
            _ => 0,
        };
        Self {
            name: name.to_string(),
            zero_based_size,
        }
    }
}

/// Record one input-section row. Rows with no size or no source object are
/// dropped, as are rows seen before any output section header.
///
/// A row at address 0 is a `--gc-sections` tombstone (FastLED/fbuild#417)
/// unless its output section starts at 0 and is large enough to hold it:
/// on targets whose flash starts at 0, the first row of the image is real.
pub(super) fn push_range<'a>(
    out: &mut Vec<InputSectionRange>,
    output_section: Option<&OutputSection>,
    input_section: String,
    addr: u64,
    size: u64,
    source: impl Iterator<Item = &'a str>,
) {
    let src = source.collect::<Vec<_>>().join(" ");
    let Some(output_section) = output_section else {
        return;
    };
    let tombstone = addr == 0 && size > output_section.zero_based_size;
    if size == 0 || tombstone || src.is_empty() {
        return;
    }
    let (archive, object) = extract_archive_and_object(&src);
    out.push(InputSectionRange {
        addr,
        size,
        output_section: output_section.name.clone(),
        input_section,
        archive,
        object,
    });
}
