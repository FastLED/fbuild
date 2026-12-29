//! Finding one symbol of a report by name (FastLED/fbuild#478, #2681).

use super::{FineGrainedSymbol, FineGrainedSymbolMap, SymbolIdentity};
use std::collections::{BTreeMap, BTreeSet};

impl FineGrainedSymbol {
    /// An address and output section disambiguate locals and overlapping storage.
    pub fn lookup_selector(&self, mangled: bool) -> String {
        let name = if mangled {
            &self.mangled
        } else {
            &self.demangled
        };
        format!(
            "{name}@0x{:x}@{}",
            self.address,
            self.output_section.as_deref().unwrap_or_default()
        )
    }
}

/// What to look for. Every form takes an address too: `name@0x4200abcd`.
#[derive(Debug, Clone)]
pub enum SymbolQuery<'a> {
    /// The full readable or mangled name.
    Exact(&'a str),
    /// The full readable name.
    ExactDemangled(&'a str),
    /// The full readable name; if there is none, every readable name that
    /// contains the text.
    SubstringDemangled(&'a str),
    /// The full mangled name.
    ExactMangled(&'a str),
}

#[derive(Debug)]
pub enum SymbolLookup<'a> {
    Hit(&'a FineGrainedSymbol),
    /// Multiple matches, in address order. A full name does
    /// not have to be unique: each object may have its own `static` of it.
    Ambiguous(Vec<&'a FineGrainedSymbol>),
    Miss,
}

impl FineGrainedSymbolMap {
    /// Schema-1 edges have no section or extent. They cannot identify which
    /// overlapping row owns a reference, even if the lookup is qualified.
    pub fn ambiguous_identities(&self) -> BTreeSet<SymbolIdentity> {
        let mut seen = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for s in &self.symbols {
            let key = (&s.mangled, s.address, &s.source);
            let extent = (&s.output_section, s.size);
            if seen.insert(key, extent).is_some_and(|prev| prev != extent) {
                ambiguous.insert(SymbolIdentity::from(s));
            }
        }
        ambiguous
    }

    /// Rows `nm` printed at one start address with one extent: one function
    /// under several names (a C1/C2 constructor pair, a newlib alias pair).
    /// One instruction can only ever name one of them, so they share one
    /// function's evidence (FastLED/fbuild#2672).
    #[must_use]
    pub fn address_aliases(&self) -> BTreeMap<(u64, u64), Vec<&FineGrainedSymbol>> {
        let mut aliases: BTreeMap<(u64, u64), Vec<&FineGrainedSymbol>> = BTreeMap::new();
        for symbol in self
            .symbols
            .iter()
            .filter(|s| s.source == "nm" && s.size > 0)
        {
            aliases
                .entry((symbol.address, symbol.size))
                .or_default()
                .push(symbol);
        }
        aliases.retain(|_, rows| rows.len() > 1);
        aliases
    }

    /// Look up one symbol. Never picks one of several for the caller.
    #[must_use]
    pub fn find_symbol(&self, query: &SymbolQuery<'_>) -> SymbolLookup<'_> {
        let find = |text: &str, matches: &dyn Fn(&FineGrainedSymbol, &str) -> bool| {
            let (name, address, section) = split_address(text);
            let rows = self.symbols.iter();
            rows.filter(|s| {
                address.is_none_or(|a| s.address == a)
                    && section
                        .is_none_or(|sec| s.output_section.as_deref().unwrap_or_default() == sec)
                    && matches(s, name)
            })
            .collect::<Vec<_>>()
        };
        let mut hits = match *query {
            SymbolQuery::Exact(text) => find(text, &|s, name| {
                s.demangled == name
                    || s.mangled == name
                    || s.aliases.iter().any(|alias| alias.demangled == name)
                    || s.aliases.iter().any(|alias| alias.mangled == name)
            }),
            SymbolQuery::ExactMangled(text) => find(text, &|s, name| {
                s.mangled == name || s.aliases.iter().any(|alias| alias.mangled == name)
            }),
            SymbolQuery::ExactDemangled(text) | SymbolQuery::SubstringDemangled(text) => {
                find(text, &|s, name| {
                    s.demangled == name || s.aliases.iter().any(|alias| alias.demangled == name)
                })
            }
        };
        if let (SymbolQuery::SubstringDemangled(text), true) = (query, hits.is_empty()) {
            hits = find(text, &|s, name| {
                s.demangled.contains(name)
                    || s.aliases.iter().any(|alias| alias.demangled.contains(name))
            });
        } else if hits.iter().any(|s| s.source == "nm") {
            // A row made from the map is a piece of data named after its
            // owner; the owner itself is meant.
            hits.retain(|s| s.source == "nm");
        }
        let hits = self.select_aliases(hits);
        match hits[..] {
            [] => SymbolLookup::Miss,
            [hit] => SymbolLookup::Hit(hit),
            _ => SymbolLookup::Ambiguous(hits),
        }
    }

    fn select_aliases<'a>(
        &self,
        mut hits: Vec<&'a FineGrainedSymbol>,
    ) -> Vec<&'a FineGrainedSymbol> {
        if hits.len() < 2 {
            return hits;
        }
        // Constructor pairs share the full readable name and extent, not
        // just the start address. Never collapse unrelated substring hits.
        let key = |s: &'a FineGrainedSymbol| {
            (
                s.address,
                std::cmp::Reverse(s.size),
                &s.output_section,
                &s.source,
                &s.demangled,
            )
        };
        hits.sort_by_key(|&s| key(s));
        let mut endpoints = None;
        let mut selected = Vec::new();
        for group in hits.chunk_by(|&a, &b| key(a) == key(b)) {
            if group.len() == 1 {
                selected.push(group[0]);
                continue;
            }
            let ids = endpoints.get_or_insert_with(|| {
                self.reference_analysis
                    .edges
                    .iter()
                    .flat_map(|edge| [&edge.source, &edge.target])
                    .collect::<BTreeSet<_>>()
            });
            // Keep every alias with evidence, so split evidence requires a
            // mangled selector instead of inventing edges on a sibling.
            let before = selected.len();
            let mut seen = BTreeSet::new();
            for &s in group {
                if seen.insert(&s.mangled) && ids.contains(&SymbolIdentity::from(s)) {
                    selected.push(s);
                }
            }
            if selected.len() == before {
                selected.push(group[0]);
            }
        }
        selected
    }
}

/// `name@0x1234` or `name@0x1234@.section`. An empty section selects
/// rows whose section is unknown, not every section at the address.
fn split_address(text: &str) -> (&str, Option<u64>, Option<&str>) {
    if let Some((name, suffix)) = text.rsplit_once("@0x") {
        let mut parts = suffix.splitn(2, '@');
        if let Ok(address) = u64::from_str_radix(parts.next().unwrap_or_default(), 16) {
            return (name, Some(address), parts.next());
        }
    }
    (text, None, None)
}

#[cfg(test)]
#[path = "lookup_tests.rs"]
mod tests;
