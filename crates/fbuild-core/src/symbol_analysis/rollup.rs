//! Bytes per archive and per object (FastLED/fbuild#2655).
//!
//! Each address counts once, for the row that starts first, so the parts add
//! up to the union that `total_flash` and `total_ram` report. A plain sum of
//! row sizes counts aliases and nested symbols once per name.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{FineGrainedSymbol, FineGrainedSymbolMap};

/// Key for rows whose object is known but is no archive member: the sketch,
/// the core, and LTO output.
pub const NO_ARCHIVE: &str = "[objects not in an archive]";
/// Key for rows without a known object.
pub const UNATTRIBUTED: &str = "(unattributed)";

/// Bytes of one archive or object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollupRow {
    /// Archive, object, or `archive:object`.
    pub name: String,
    /// Bytes programmed into flash.
    pub flash: u64,
    /// Bytes of RAM taken while the program runs.
    pub ram: u64,
}

/// The same bytes, by archive and by object, largest flash share first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollups {
    pub by_archive: Vec<RollupRow>,
    pub by_object: Vec<RollupRow>,
}

impl Rollups {
    pub fn of(map: &FineGrainedSymbolMap) -> Self {
        Self {
            by_archive: roll_up(&map.symbols, |archive, object| match (archive, object) {
                (Some(archive), _) => archive.to_string(),
                (None, Some(_)) => NO_ARCHIVE.to_string(),
                (None, None) => UNATTRIBUTED.to_string(),
            }),
            by_object: roll_up(&map.symbols, |archive, object| match (archive, object) {
                (Some(archive), Some(object)) => format!("{archive}:{object}"),
                (Some(name), None) | (None, Some(name)) => name.to_string(),
                (None, None) => UNATTRIBUTED.to_string(),
            }),
        }
    }
}

fn roll_up(
    symbols: &[FineGrainedSymbol],
    key: impl Fn(Option<&str>, Option<&str>) -> String,
) -> Vec<RollupRow> {
    let mut rows: BTreeMap<String, RollupRow> = BTreeMap::new();
    let flash = distinct_bytes(symbols.iter().filter(|s| s.in_image));
    let ram = distinct_bytes(symbols.iter().filter(|s| s.in_ram));
    let flash = flash.into_iter().map(|(s, bytes)| (s, bytes, 0));
    let ram = ram.into_iter().map(|(s, bytes)| (s, 0, bytes));
    for (symbol, flash, ram) in flash.chain(ram) {
        let mut add = |name: String, flash: u64, ram: u64| {
            let row = rows.entry(name.clone()).or_default();
            row.name = name;
            row.flash += flash;
            row.ram += ram;
        };
        if symbol.shares.is_empty() {
            let name = key(symbol.archive.as_deref(), symbol.object.as_deref());
            add(name, flash, ram);
        }
        // The shares add up to the size of the row; `left` cuts them to the
        // bytes that are counted here.
        let (mut flash_left, mut ram_left) = (flash, ram);
        for share in &symbol.shares {
            let (flash, ram) = (share.bytes.min(flash_left), share.bytes.min(ram_left));
            flash_left -= flash;
            ram_left -= ram;
            let name = key(share.archive.as_deref(), Some(&share.object));
            add(name, flash, ram);
        }
    }
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by_key(|row| std::cmp::Reverse((row.flash, row.ram)));
    rows
}

/// For each row, the bytes no earlier row covers.
pub(super) fn distinct_bytes<'a>(
    symbols: impl Iterator<Item = &'a FineGrainedSymbol>,
) -> Vec<(&'a FineGrainedSymbol, u64)> {
    let mut symbols: Vec<_> = symbols.collect();
    // The longest of the rows that start together takes the bytes.
    symbols.sort_by_key(|s| (s.address, std::cmp::Reverse(s.size)));
    let mut reached = 0u64;
    symbols
        .into_iter()
        .map(|symbol| {
            let end = symbol.address.saturating_add(symbol.size);
            let bytes = end.saturating_sub(symbol.address.max(reached));
            reached = reached.max(end);
            (symbol, bytes)
        })
        .filter(|(_, bytes)| *bytes > 0)
        .collect()
}

/// The first `top_n` rows, then one row for the rest and one for all of them.
pub fn table(rows: &[RollupRow], top_n: usize) -> Vec<RollupRow> {
    let sum = |name: String, rows: &[RollupRow]| RollupRow {
        name,
        flash: rows.iter().map(|row| row.flash).sum(),
        ram: rows.iter().map(|row| row.ram).sum(),
    };
    let (shown, rest) = rows.split_at(top_n.min(rows.len()));
    let mut out = shown.to_vec();
    if !rest.is_empty() {
        out.push(sum(format!("({} more)", rest.len()), rest));
    }
    out.push(sum("Total".to_string(), rows));
    out
}

#[cfg(test)]
#[path = "rollup_tests.rs"]
mod tests;
