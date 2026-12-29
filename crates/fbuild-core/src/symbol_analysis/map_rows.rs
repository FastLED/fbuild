//! Reads the link view of a GNU `ld` map: which input section of which object
//! landed where.

use super::merged_pools::{Row, settle};
use super::owner::pool_suffix;
use super::{InputSectionRange, extract_archive_and_object};

/// One `*fill*` line of the map: linker padding inside an output section.
///
/// Alignment and `. = <expr>` assignments are not input sections and no
/// symbol owns them, so they used to fall into the unattributed rest without
/// a name (FastLED/fbuild#2666).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillSpan {
    /// The output section the padding sits in.
    pub output_section: String,
    pub addr: u64,
    pub size: u64,
}

/// A linker map's input-section ranges and its `*fill*` padding.
#[derive(Debug, Clone, Default)]
pub struct LinkerLayout {
    pub ranges: Vec<InputSectionRange>,
    pub fills: Vec<FillSpan>,
}

/// Parse the `0x<addr> 0x<size>` pair that follows an input section name.
/// `None` when either token is missing or lacks the `0x` prefix.
pub(super) fn parse_addr_size<'a>(it: &mut impl Iterator<Item = &'a str>) -> Option<(u64, u64)> {
    Some((parse_hex(it.next()?)?, parse_hex(it.next()?)?))
}

fn parse_hex(token: &str) -> Option<u64> {
    u64::from_str_radix(token.strip_prefix("0x")?, 16).ok()
}

/// The output section whose rows are being read.
struct OutputSection {
    name: String,
    addr: u64,
    size: u64,
    /// A row with a size was already kept, so address 0 is taken.
    has_rows: bool,
    /// Rows with their address; `None` for `*fill*`.
    rows: Vec<(u64, Option<Row>)>,
    /// The `*fill*` extents inside this section, padding no row owns.
    fills: Vec<(u64, u64)>,
}

impl OutputSection {
    fn new(name: &str, addr: u64, size: u64) -> Self {
        Self {
            name: name.to_string(),
            addr,
            size,
            has_rows: false,
            rows: Vec::new(),
            fills: Vec::new(),
        }
    }

    /// The section's live input-section ranges and its padding. A fill that
    /// is not inside the section's own extent is a `--gc-section`
    /// tombstone, like the rows `push` drops (FastLED/fbuild#2666).
    fn finish(self) -> (Vec<InputSectionRange>, Vec<FillSpan>) {
        let start = self.addr;
        let end = start.saturating_add(self.size);
        let fills: Vec<FillSpan> = self
            .fills
            .into_iter()
            .filter(|(addr, size)| *addr >= start && addr.saturating_add(*size) <= end)
            .map(|(addr, size)| FillSpan {
                output_section: self.name.clone(),
                addr,
                size,
            })
            .collect();
        (settle(self.rows, end), fills)
    }

    /// Record one input-section row. Returns false for a row that is not in
    /// the image: no source object, or discarded.
    ///
    /// A row at address 0 is a `--gc-sections` tombstone (FastLED/fbuild#417)
    /// unless it is the first row of a section that starts at 0 and is large
    /// enough to hold it (FastLED/fbuild#2620): on targets whose flash starts
    /// at 0, the first row of the image is real, and later ones cannot be
    /// (FastLED/fbuild#2653). A zero-size pool row can still carry a weight.
    fn push(&mut self, input_section: &str, addr: u64, size: u64, source: &str) -> bool {
        let fits_at_zero = self.addr == 0 && (size == 0 || (!self.has_rows && size <= self.size));
        if source.is_empty() || (addr == 0 && !fits_at_zero) {
            return false;
        }
        // An empty row matters only as a part of a merged pool.
        if size == 0 && pool_suffix(input_section).is_none() {
            return false;
        }
        self.has_rows |= size > 0;
        let (archive, object) = extract_archive_and_object(source);
        let range = InputSectionRange {
            addr,
            size,
            output_section: self.name.clone(),
            input_section: input_section.to_string(),
            archive,
            object,
            merged: Vec::new(),
        };
        let row = Row {
            range,
            before: None,
        };
        self.rows.push((addr, Some(row)));
        true
    }
}

/// `0x<addr> 0x<size>` at the start of `text`, and what follows.
fn extent(text: &str) -> Option<(u64, u64, String)> {
    let mut tokens = text.split_whitespace();
    let (addr, size) = parse_addr_size(&mut tokens)?;
    Some((addr, size, tokens.collect::<Vec<_>>().join(" ")))
}

/// Split a line into its first token and the rest.
fn split_name(text: &str) -> (&str, &str) {
    let text = text.trim();
    text.split_once(char::is_whitespace).unwrap_or((text, ""))
}

/// Parse a GNU `ld --print-map` output and return the per-input-section
/// ranges that contain live bytes.
///
/// The map file has two large views: the per-archive *input* view (mostly
/// tombstones at address 0x00000000 after `--gc-sections` strips dead
/// sections) and the per-output-section *layout* view, which is what we
/// care about. Output sections look like:
///
/// ```text
/// .flash.text     0x42000020    0x4026c
///  .literal._ZN...
///                 0x42000020       0x10 .pio/build/esp32s3/lib0d9/libFastLED.a(fl.foo+.cpp.o)
///  .text.startup.main
///                 0x42000030       0x40 .pio/build/esp32s3/src/main.cpp.o
///  COMMON         0x42000070        0x4 .pio/build/esp32s3/src/main.cpp.o
/// ```
///
/// The shape of a line decides, not its name: an output section starts at
/// column 0, an input section is indented, and both have an address and a
/// size, on the next line when the name is long. Names need no leading dot
/// (`COMMON`, Zephyr's `rom_start`; FastLED/fbuild#2685).
///
/// Merged string and constant pools are shared out, see
/// [`super::merged_pools`].
///
/// Sections that never load (`.debug_*`, `.comment`) are included; see
/// [`super::retain_allocated_ranges`].
pub fn parse_linker_map(map_text: &str) -> Vec<InputSectionRange> {
    parse_linker_layout(map_text).ranges
}

/// [`parse_linker_map`], plus the `*fill*` padding it skips (FastLED/fbuild#2666).
pub fn parse_linker_layout(map_text: &str) -> LinkerLayout {
    let mut out = Vec::new();
    let mut fills = Vec::new();
    let mut output: Option<OutputSection> = None;
    // A name whose address and size are on the next line.
    let mut wrapped: Option<(bool, &str)> = None;
    // The line before was a row that was kept.
    let mut after_row = false;

    let link_view = map_text
        .lines()
        .skip_while(|line| !line.starts_with("Linker script and memory map"))
        .skip(1);
    for line in link_view {
        let follows_row = std::mem::take(&mut after_row);
        let is_header = line.starts_with(|c: char| !c.is_whitespace());
        let (name, rest) = split_name(line);
        let (is_header, name, rest) = match wrapped.take() {
            Some((was_header, name)) if !is_header && line.trim_start().starts_with("0x") => {
                (was_header, name, line.trim_start())
            }
            _ => (is_header, name, rest),
        };
        if is_header && name == "/DISCARD/" {
            collect(output.take(), &mut out, &mut fills);
            continue;
        }
        if follows_row && rest.ends_with("(size before relaxing)") {
            if let Some((_, Some(row))) = output.as_mut().and_then(|s| s.rows.last_mut()) {
                row.before = parse_hex(name);
            }
            continue;
        }
        // The patterns of the linker script are not rows, nor are assignments,
        // which start with an address.
        if name.is_empty() || (name.starts_with('*') && name != "*fill*") || name.starts_with("0x")
        {
            continue;
        }
        match extent(rest) {
            Some((addr, size, _)) if is_header => {
                collect(
                    output.replace(OutputSection::new(name, addr, size)),
                    &mut out,
                    &mut fills,
                );
            }
            Some((addr, size, source)) => {
                if let Some(section) = output.as_mut() {
                    if name == "*fill*" {
                        if size > 0 {
                            section.fills.push((addr, size));
                        }
                        section.rows.push((addr, None));
                    } else {
                        after_row = section.push(name, addr, size, &source);
                    }
                }
            }
            None if rest.is_empty() => wrapped = Some((is_header, name)),
            None => {}
        }
    }
    collect(output, &mut out, &mut fills);
    LinkerLayout { ranges: out, fills }
}

/// Drain one finished output section into the two accumulators.
fn collect(
    done: Option<OutputSection>,
    ranges: &mut Vec<InputSectionRange>,
    fills: &mut Vec<FillSpan>,
) {
    if let Some(done) = done {
        let (section_ranges, section_fills) = done.finish();
        ranges.extend(section_ranges);
        fills.extend(section_fills);
    }
}

#[cfg(test)]
#[path = "map_rows_tests.rs"]
mod tests;
