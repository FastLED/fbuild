//! Gives every map row the bytes it really takes, and shares merged pools.
//!
//! `ld` folds equal strings and constants of all objects into one pool. Two
//! ways of printing that make a plain sum of the rows wrong:
//! - newer versions give the whole pool to its first row and `0x0` to all
//!   others, so one object seems to own every string of the image
//!   (FastLED/fbuild#2651);
//! - older ones print the other rows with their size before merging, all at the
//!   same address, so the rows add up to more than the section
//!   (FastLED/fbuild#2652).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::InputSectionRange;
use super::owner::{pool_kind, pool_suffix};

/// What one object put into a merged pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedShare {
    pub archive: Option<String>,
    pub object: String,
    pub bytes: u64,
}

impl InputSectionRange {
    /// Name of the pool this range is, e.g. `[merged strings] .rodata`, or
    /// `None` when it holds the bytes of its own object only.
    pub fn merged_pool_name(&self) -> Option<String> {
        if self.merged.is_empty() {
            return None;
        }
        let kind = pool_kind(pool_suffix(&self.input_section)?)?;
        let what = if kind == "string pool" {
            "strings"
        } else {
            "constants"
        };
        Some(format!("[merged {what}] {}", self.output_section))
    }
}

/// One row as printed.
pub(super) struct Row {
    pub range: InputSectionRange,
    /// The `(size before relaxing)` line below it.
    pub before: Option<u64>,
}

/// The rows of one output section in map order; `end` is its last address
/// plus one. `None` stands for `*fill*` at that address.
pub(super) fn settle(rows: Vec<(u64, Option<Row>)>, end: u64) -> Vec<InputSectionRange> {
    // An absorbed zero-size contributor can point inside the pool (#2694).
    // Only a live row or fill marks the end of the preceding allocation.
    let mut next_start = None;
    let mut settled = Vec::new();
    for (addr, row) in rows.into_iter().rev() {
        let Some(mut row) = row else {
            next_start = Some(addr);
            continue;
        };
        let printed = row.range.size;
        let next = next_start.filter(|next| *next >= addr);
        if printed > 0 {
            next_start = Some(addr);
        }
        // Sections that never load list rows outside of themselves; there is
        // nothing to cut those to.
        let limit = next.unwrap_or(if addr <= end { end } else { u64::MAX });
        row.range.size = printed.min(limit - addr);
        let weight = row.before.unwrap_or(printed);
        settled.push((row, weight));
    }

    settled.reverse();

    // Pools by the size and alignment of their entries: only equal ones merge.
    let mut contributors: BTreeMap<String, Vec<(MergedShare, u64)>> = BTreeMap::new();
    let is_merged = |row: &Row| row.before.is_some_and(|before| row.range.size > before);
    for (row, weight) in &settled {
        let Some(suffix) = pool_suffix(&row.range.input_section) else {
            continue;
        };
        if row.range.size == 0 || is_merged(row) {
            let share = MergedShare {
                archive: row.range.archive.clone(),
                object: row.range.object.clone(),
                bytes: 0,
            };
            contributors
                .entry(suffix.to_string())
                .or_default()
                .push((share, *weight));
        }
    }
    for (row, _) in &mut settled {
        if is_merged(row) {
            row.range.merged = pool_suffix(&row.range.input_section)
                .and_then(|suffix| contributors.get(suffix))
                .map(|objects| divide(row.range.size, objects))
                .unwrap_or_default();
        }
    }
    settled
        .into_iter()
        .map(|(row, _)| row.range)
        .filter(|range| range.size > 0)
        .collect()
}

/// Divide `bytes` in proportion to the weights. The shares add up to `bytes`.
fn divide(bytes: u64, objects: &[(MergedShare, u64)]) -> Vec<MergedShare> {
    let total: u128 = objects.iter().map(|(_, weight)| u128::from(*weight)).sum();
    let mut out = Vec::new();
    let (mut seen, mut given) = (0u128, 0u64);
    for (share, weight) in objects {
        seen += u128::from(*weight);
        // Rounding the running sum leaves no remainder at the end.
        let upto = (u128::from(bytes) * seen)
            .checked_div(total)
            .and_then(|upto| u64::try_from(upto).ok())
            .unwrap_or(bytes);
        if upto > given {
            out.push(MergedShare {
                bytes: upto - given,
                ..share.clone()
            });
            given = upto;
        }
    }
    out
}

#[cfg(test)]
#[path = "merged_pools_tests.rs"]
mod tests;
