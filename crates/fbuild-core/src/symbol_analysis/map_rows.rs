//! Reads the link view of a GNU `ld` map: which input section of which object
//! landed where.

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
struct OutputSection {
    name: String,
    /// Size of the section when it starts at address 0, else 0. A row at
    /// address 0 is real only if it fits in here (FastLED/fbuild#2620).
    zero_based_size: u64,
    /// A row with a size was already kept, so address 0 is taken.
    has_rows: bool,
}

impl OutputSection {
    fn new(name: &str, addr: u64, size: u64) -> Self {
        Self {
            name: name.to_string(),
            zero_based_size: if addr == 0 { size } else { 0 },
            has_rows: false,
        }
    }

    /// The range of one input-section row, or `None` for a row that takes no
    /// space in the image: no size, no source object, or discarded.
    ///
    /// A row at address 0 is a `--gc-sections` tombstone (FastLED/fbuild#417)
    /// unless it is the first row of a section that starts at 0 and is large
    /// enough to hold it: on targets whose flash starts at 0, the first row of
    /// the image is real, and later ones cannot be (FastLED/fbuild#2653).
    fn row(
        &mut self,
        input_section: &str,
        addr: u64,
        size: u64,
        source: &str,
    ) -> Option<InputSectionRange> {
        let tombstone = addr == 0 && (self.has_rows || size > self.zero_based_size);
        if size == 0 || tombstone || source.is_empty() {
            return None;
        }
        self.has_rows = true;
        let (archive, object) = extract_archive_and_object(source);
        Some(InputSectionRange {
            addr,
            size,
            output_section: self.name.clone(),
            input_section: input_section.to_string(),
            archive,
            object,
        })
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
/// Sections that never load (`.debug_*`, `.comment`) are included; see
/// [`super::retain_allocated_ranges`].
pub fn parse_linker_map(map_text: &str) -> Vec<InputSectionRange> {
    let mut out = Vec::new();
    let mut output: Option<OutputSection> = None;
    // A name whose address and size are on the next line.
    let mut wrapped: Option<(bool, &str)> = None;

    let link_view = map_text
        .lines()
        .skip_while(|line| !line.starts_with("Linker script and memory map"))
        .skip(1);
    for line in link_view {
        let is_header = line.starts_with(|c: char| !c.is_whitespace());
        let (name, rest) = split_name(line);
        let (is_header, name, rest) = match wrapped.take() {
            Some((was_header, name)) if !is_header && line.trim_start().starts_with("0x") => {
                (was_header, name, line.trim_start())
            }
            _ => (is_header, name, rest),
        };
        if is_header && name == "/DISCARD/" {
            output = None;
            continue;
        }
        // `*fill*` and the patterns of the linker script are not rows, nor are
        // assignments, which start with an address.
        if name.is_empty() || name.starts_with('*') || name.starts_with("0x") {
            continue;
        }
        match extent(rest) {
            Some((addr, size, _)) if is_header => {
                output = Some(OutputSection::new(name, addr, size));
            }
            Some((addr, size, source)) => {
                let row = output
                    .as_mut()
                    .and_then(|section| section.row(name, addr, size, &source));
                out.extend(row);
            }
            None if rest.is_empty() => wrapped = Some((is_header, name)),
            None => {}
        }
    }
    out
}

#[cfg(test)]
#[path = "map_rows_tests.rs"]
mod tests;
