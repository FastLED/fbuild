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

/// An older ld may print a contributor's original size even at the
/// leader's address. Only a growing leader proves which row owns that
/// allocation; otherwise the following row may be the real boundary.
fn absorb_coincident_rows(rows: &mut [(u64, Option<Row>)]) {
    let mut leader = None;
    for (addr, row) in rows {
        let Some(row) = row else {
            leader = None;
            continue;
        };
        if row.range.size == 0 {
            continue;
        }
        let key = pool_suffix(&row.range.input_section).map(|suffix| (*addr, suffix));
        if key.is_some() && key == leader {
            row.before.get_or_insert(row.range.size);
            row.range.size = 0;
        } else if row.before.is_some_and(|before| before < row.range.size) {
            leader = key;
        } else {
            leader = None;
        }
    }
}

/// The rows of one output section in map order; `end` is its last address
/// plus one. `None` stands for `*fill*` at that address.
pub(super) fn settle(mut rows: Vec<(u64, Option<Row>)>, end: u64) -> Vec<InputSectionRange> {
    // An absorbed zero-size contributor can point inside the pool (#2694).
    // Only a live row or fill marks the end of the preceding allocation.
    absorb_coincident_rows(&mut rows);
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

    share_pools(&mut settled);
    settled
        .into_iter()
        .map(|(row, _)| row.range)
        .filter(|range| range.size > 0)
        .collect()
}

/// Each live row starts a new instance of its suffix. Older ld also
/// prints absorbed rows *before* the first live row (see OLD_LD).
fn share_pools(rows: &mut [(Row, u64)]) {
    let mut leaders = BTreeMap::new();
    for (i, (row, _)) in rows.iter().enumerate().rev() {
        if row.range.size == 0 {
            continue;
        }
        if let Some(suffix) = pool_suffix(&row.range.input_section) {
            leaders.insert(suffix, i);
        }
    }
    let mut groups = BTreeMap::<usize, Vec<MergedShare>>::new();
    for (i, (row, weight)) in rows.iter().enumerate() {
        let Some(leader) = pool_suffix(&row.range.input_section).and_then(|s| leaders.get_mut(s))
        else {
            continue;
        };
        if row.range.size > 0 {
            *leader = i;
        } else if *weight == 0 {
            continue;
        }
        groups.entry(*leader).or_default().push(MergedShare {
            archive: row.range.archive.clone(),
            object: row.range.object.clone(),
            bytes: *weight,
        });
    }
    for (leader, weights) in groups {
        let row = &mut rows[leader].0;
        if weights.len() > 1 || row.before.is_some_and(|before| before < row.range.size) {
            row.range.merged = apportioned(row.range.size, &weights)
                .map(|(share, bytes)| MergedShare {
                    bytes,
                    ..share.clone()
                })
                .collect();
        }
    }
}

/// Round cumulative weights so every surviving byte is assigned exactly once.
pub(super) fn apportioned(
    bytes: u64,
    shares: &[MergedShare],
) -> impl Iterator<Item = (&MergedShare, u64)> {
    let total: u128 = shares.iter().map(|s| u128::from(s.bytes)).sum();
    let (mut seen, mut given) = (0u128, 0u64);
    shares.iter().filter_map(move |share| {
        seen += u128::from(share.bytes);
        let upto = (u128::from(bytes) * seen)
            .checked_div(total)
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(bytes);
        let amount = upto - given;
        given = upto;
        (amount > 0).then_some((share, amount))
    })
}

#[cfg(test)]
#[path = "merged_pools_tests.rs"]
mod tests;
