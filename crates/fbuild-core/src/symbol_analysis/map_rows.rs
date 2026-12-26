//! Row-level helpers for [`super::parse_linker_map`]: the `0x<addr>
//! 0x<size>` pair, the output section being read, the rule for which
//! input rows are kept, and how `ld`'s merged string pools are folded.

use super::extract_archive_and_object;
use super::merged_pool::{MergedContribution, MergedPool};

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
#[derive(Debug, Clone)]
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

/// One input-section row exactly as the map printed it, before tombstone
/// filtering and merge-pool folding.
pub(super) struct PendingRow {
    pub output_section: OutputSection,
    pub input_section: String,
    pub addr: u64,
    pub size: u64,
    pub src: String,
    /// The row's real size, from the `(size before relaxing)` line `ld`
    /// prints under every `SHF_MERGE` string/constant contributor.
    pub before_relaxing: Option<u64>,
}

/// Record one row from the first parsing pass. Returns the row index so a
/// following `(size before relaxing)` line can attach to it.
pub(super) fn push_row<'a>(
    rows: &mut Vec<PendingRow>,
    output_section: Option<&OutputSection>,
    input_section: String,
    addr: u64,
    size: u64,
    source: impl Iterator<Item = &'a str>,
) -> Option<usize> {
    let output_section = output_section?;
    rows.push(PendingRow {
        output_section: output_section.clone(),
        input_section,
        addr,
        size,
        src: source.collect::<Vec<_>>().join(" "),
        before_relaxing: None,
    });
    Some(rows.len() - 1)
}

/// The `.str<N>.<M>` / `.cst<N>` suffix of an input-section name, or
/// `None` when the section is not a linker mergeable pool. `ld` folds
/// every contributor of one such subsection into its first row.
pub(super) fn merge_pool_suffix(input_section: &str) -> Option<&str> {
    // `.cst<N>` — constant pool, one component.
    if let Some(idx) = input_section.rfind('.') {
        let last = &input_section[idx + 1..];
        if let Some(digits) = last.strip_prefix("cst") {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return Some(&input_section[idx..]);
            }
        }
        // `.str<N>.<M>` — string pool, two components.
        if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
            let head = &input_section[..idx];
            if let Some(dot) = head.rfind('.') {
                let tag = &head[dot + 1..];
                if let Some(digits) = tag.strip_prefix("str") {
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        return Some(&input_section[dot..]);
                    }
                }
            }
        }
    }
    None
}

/// Fold one parsed row into `out`.
///
/// Rows with no size or no source object are dropped, as are rows seen
/// before any output section header. A row at address 0 is a
/// `--gc-sections` tombstone (FastLED/fbuild#417) unless its output
/// section starts at 0 and is large enough to hold it: on targets whose
/// flash starts at 0, the first row of the image is real.
///
/// `SHF_MERGE` rows are the exception (FastLED/fbuild#2651): `ld` folds a
/// whole string pool into the first contributing row and prints the
/// absorbed rows at size 0 with their real size on a `(size before
/// relaxing)` line. Those rows are not dropped data — they are the
/// evidence needed to apportion the pool across objects.
pub(super) fn push_range(out: &mut Vec<InputSectionRange>, row: PendingRow) {
    let tombstone = row.addr == 0 && row.size > row.output_section.zero_based_size;
    if row.size == 0 {
        // An absorbed contributor: attribute its bytes to the pool row
        // above it instead of throwing them away.
        let Some(before) = row.before_relaxing else {
            return;
        };
        let suffix = merge_pool_suffix(&row.input_section);
        let Some(last) = out.last_mut() else {
            return;
        };
        if suffix.is_none()
            || last.output_section != row.output_section.name
            || merge_pool_suffix(&last.input_section) != suffix
        {
            return;
        }
        let (archive, object) = extract_archive_and_object(&row.src);
        last.absorb(MergedContribution {
            addr: row.addr,
            size: before,
            archive,
            object,
        });
        return;
    }
    if tombstone || row.src.is_empty() {
        return;
    }
    let (archive, object) = extract_archive_and_object(&row.src);
    // Only a mergeable row that absorbed siblings becomes a pool: when
    // `ld` printed no larger size, the row is the function's own bytes.
    let merged = match row.before_relaxing {
        Some(before) if before < row.size && merge_pool_suffix(&row.input_section).is_some() => {
            Some(MergedPool {
                contributions: vec![MergedContribution {
                    addr: row.addr,
                    size: before,
                    archive: archive.clone(),
                    object: object.clone(),
                }],
            })
        }
        _ => None,
    };
    out.push(InputSectionRange {
        addr: row.addr,
        size: row.size,
        output_section: row.output_section.name.clone(),
        input_section: row.input_section,
        archive,
        object,
        merged,
    });
}

/// One address range placed by the linker into an output section.
#[derive(Debug, Clone)]
pub struct InputSectionRange {
    pub addr: u64,
    pub size: u64,
    pub output_section: String,
    /// e.g. `".flash.text"`. Inherited from the enclosing output section
    /// listing in the map file.
    pub input_section: String,
    /// e.g. `".text._ZN2fl7ChannelXXX"` — the per-symbol input section
    /// name. Used as a fallback when `nm`'s symbol address doesn't fall
    /// neatly inside any range (relaxed sections, weak collapses).
    pub archive: Option<String>,
    pub object: String,
    /// Set when `ld` relaxed this row into a `SHF_MERGE` pool that absorbed
    /// sibling input sections (FastLED/fbuild#2651). `None` otherwise.
    pub merged: Option<MergedPool>,
}

impl InputSectionRange {
    /// Add one absorbed contributor to this row's merge pool. `ld` always
    /// prints the row's own `(size before relaxing)` for a relaxed section;
    /// the synthesised first contribution is only a defensive fallback for
    /// a map that omitted it.
    fn absorb(&mut self, contribution: MergedContribution) {
        match &mut self.merged {
            Some(pool) => pool.contributions.push(contribution),
            None => {
                self.merged = Some(MergedPool {
                    contributions: vec![
                        MergedContribution {
                            addr: self.addr,
                            size: self.size.saturating_sub(contribution.size),
                            archive: self.archive.clone(),
                            object: self.object.clone(),
                        },
                        contribution,
                    ],
                });
            }
        }
    }
}
