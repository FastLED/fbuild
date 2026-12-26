//! Finding one symbol of a report by name (FastLED/fbuild#478, #2681).

use super::{FineGrainedSymbol, FineGrainedSymbolMap};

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
    /// Matches at more than one address, in address order. A full name does
    /// not have to be unique: each object may have its own `static` of it.
    Ambiguous(Vec<&'a FineGrainedSymbol>),
    Miss,
}

impl FineGrainedSymbolMap {
    /// Look up one symbol. Never picks one of several for the caller.
    #[must_use]
    pub fn find_symbol(&self, query: &SymbolQuery<'_>) -> SymbolLookup<'_> {
        let find = |text: &str, matches: &dyn Fn(&FineGrainedSymbol, &str) -> bool| {
            let (name, address) = split_address(text);
            let rows = self.symbols.iter();
            rows.filter(|s| address.is_none_or(|a| s.address == a) && matches(s, name))
                .collect::<Vec<_>>()
        };
        let mut hits = match *query {
            SymbolQuery::Exact(text) => {
                find(text, &|s, name| s.demangled == name || s.mangled == name)
            }
            SymbolQuery::ExactMangled(text) => find(text, &|s, name| s.mangled == name),
            SymbolQuery::ExactDemangled(text) | SymbolQuery::SubstringDemangled(text) => {
                find(text, &|s, name| s.demangled == name)
            }
        };
        if let (SymbolQuery::SubstringDemangled(text), true) = (query, hits.is_empty()) {
            hits = find(text, &|s, name| s.demangled.contains(name));
        } else if hits.iter().any(|s| s.source == "nm") {
            // A row made from the map is a piece of data named after its
            // owner; the owner itself is meant.
            hits.retain(|s| s.source == "nm");
        }
        hits.sort_by_key(|s| (s.address, std::cmp::Reverse(s.size)));
        // Constructor pairs and aliases share bytes, but .tbss can overlap
        // ordinary storage at the same address in a different section.
        let mut seen = std::collections::BTreeSet::new();
        hits.retain(|s| seen.insert((s.address, s.output_section.as_deref())));
        match hits[..] {
            [] => SymbolLookup::Miss,
            [hit] => SymbolLookup::Hit(hit),
            _ => SymbolLookup::Ambiguous(hits),
        }
    }
}

/// Split `name@0x1234` into the name and the address.
fn split_address(text: &str) -> (&str, Option<u64>) {
    text.rsplit_once("@0x")
        .and_then(|(name, hex)| Some((name, Some(u64::from_str_radix(hex, 16).ok()?))))
        .unwrap_or((text, None))
}

#[cfg(test)]
#[path = "lookup_tests.rs"]
mod tests;
