use std::collections::BTreeMap;

use super::*;
use crate::MemoryRegion;
use crate::symbol_analysis::{
    PlacementInput, SectionTable, SymbolReference, build_fine_grained_map_with_synth,
};

fn sample_symbol(addr: u64, size: u64, region: MemoryRegion, name: &str) -> FineGrainedSymbol {
    FineGrainedSymbol {
        aliases: Vec::new(),
        mangled: name.to_string(),
        demangled: name.to_string(),
        address: addr,
        size,
        sym_type: match region {
            MemoryRegion::Flash => 'T',
            MemoryRegion::Ram | MemoryRegion::Nvm => 'B',
        },
        size_inferred: false,
        region,
        in_image: region == MemoryRegion::Flash,
        in_ram: region == MemoryRegion::Ram,
        archive: None,
        object: None,
        shares: Vec::new(),
        output_section: None,
        source: "nm".to_string(),
        referenced_by: Vec::new(),
        references_to: Vec::new(),
        called_by: Vec::new(),
    }
}

fn report(symbols: Vec<FineGrainedSymbol>) -> FineGrainedSymbolMap {
    let mut map = from_nm(Vec::new(), &BTreeMap::new());
    map.symbols = symbols;
    map
}

fn from_nm(
    rows: Vec<(u64, u64, char, String)>,
    cref: &BTreeMap<String, Vec<SymbolReference>>,
) -> FineGrainedSymbolMap {
    let names = rows.iter().map(|row| row.3.clone()).collect();
    let placement = PlacementInput {
        ranges: Vec::new(),
        table: &SectionTable::default(),
        synth_demangled: &[],
        cref,
        fills: Vec::new(),
    };
    build_fine_grained_map_with_synth("x.elf".into(), None, rows, names, placement)
}

/// #478: single-symbol lookup must distinguish exact, substring,
/// ambiguous-substring, and miss outcomes.
#[test]
fn find_symbol_dispatches_correctly() {
    let mut foo = sample_symbol(0x1000, 100, MemoryRegion::Flash, "fl::foo()");
    foo.mangled = "_ZN2fl3fooEv".to_string();
    let mut foo_bar = sample_symbol(0x2000, 50, MemoryRegion::Flash, "fl::foo_bar()");
    foo_bar.mangled = "_ZN2fl7foo_barEv".to_string();
    let mut other = sample_symbol(0x3000, 25, MemoryRegion::Flash, "ns::other()");
    other.mangled = "_ZN2ns5otherEv".to_string();
    let map = report(vec![foo, foo_bar, other]);

    // Exact demangled wins.
    match map.find_symbol(&SymbolQuery::ExactDemangled("fl::foo()")) {
        SymbolLookup::Hit(s) => assert_eq!(s.size, 100),
        other => panic!("expected Hit, got {other:?}"),
    }
    // Exact demangled miss is a miss, not a substring fallback.
    assert!(matches!(
        map.find_symbol(&SymbolQuery::ExactDemangled("fl::foo")),
        SymbolLookup::Miss
    ));

    // Substring: exact-demangled match still wins even when the same
    // string is a substring of another row's demangled name.
    match map.find_symbol(&SymbolQuery::SubstringDemangled("fl::foo()")) {
        SymbolLookup::Hit(s) => assert_eq!(s.demangled, "fl::foo()"),
        other => panic!("expected exact-wins Hit, got {other:?}"),
    }
    // Substring: ambiguous returns all candidates.
    match map.find_symbol(&SymbolQuery::SubstringDemangled("fl::foo")) {
        SymbolLookup::Ambiguous(hits) => {
            assert_eq!(hits.len(), 2);
            let names: Vec<&str> = hits.iter().map(|s| s.demangled.as_str()).collect();
            assert!(names.contains(&"fl::foo()"));
            assert!(names.contains(&"fl::foo_bar()"));
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
    // Substring: unique substring is a Hit.
    match map.find_symbol(&SymbolQuery::SubstringDemangled("other")) {
        SymbolLookup::Hit(s) => assert_eq!(s.demangled, "ns::other()"),
        other => panic!("expected unique-substring Hit, got {other:?}"),
    }
    // Substring miss.
    assert!(matches!(
        map.find_symbol(&SymbolQuery::SubstringDemangled("not_present")),
        SymbolLookup::Miss
    ));

    // Exact mangled.
    match map.find_symbol(&SymbolQuery::ExactMangled("_ZN2fl3fooEv")) {
        SymbolLookup::Hit(s) => assert_eq!(s.demangled, "fl::foo()"),
        other => panic!("expected mangled Hit, got {other:?}"),
    }
}

/// FastLED/fbuild#2681: the first of several same-named symbols used to win.
#[test]
fn a_name_at_two_addresses_is_ambiguous_until_an_address_is_given() {
    let row = |address, size, letter| (address, size, letter, "tcp_connect".to_string());
    let map = from_nm(
        vec![row(0x3000, 1424, 't'), row(0x1000, 728, 'T')],
        &BTreeMap::new(),
    );
    for query in [
        SymbolQuery::Exact("tcp_connect"),
        SymbolQuery::ExactMangled("tcp_connect"),
        SymbolQuery::ExactDemangled("tcp_connect"),
        SymbolQuery::SubstringDemangled("tcp_connect"),
    ] {
        match map.find_symbol(&query) {
            SymbolLookup::Ambiguous(hits) => {
                let found: Vec<_> = hits.iter().map(|s| (s.address, s.size)).collect();
                assert_eq!(found, [(0x1000, 728), (0x3000, 1424)], "{query:?}");
            }
            other => panic!("{query:?}: {other:?}"),
        }
    }
    match map.find_symbol(&SymbolQuery::SubstringDemangled("tcp_connect@0x1000")) {
        SymbolLookup::Hit(hit) => assert_eq!(hit.size, 728),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        map.find_symbol(&SymbolQuery::Exact("tcp_connect@0x2000")),
        SymbolLookup::Miss
    ));
}

#[test]
fn two_names_for_the_same_bytes_are_one_symbol() {
    let mut complete = sample_symbol(0x1000, 40, MemoryRegion::Flash, "Foo::Foo()");
    complete.mangled = "_ZN3FooC1Ev".into();
    let mut base = complete.clone();
    base.mangled = "_ZN3FooC2Ev".into();
    let map = report(vec![complete, base]);
    assert!(matches!(
        map.find_symbol(&SymbolQuery::Exact("Foo::Foo()")),
        SymbolLookup::Hit(_)
    ));
}

#[test]
fn substring_keeps_different_names_and_extents() {
    let map = report(vec![
        sample_symbol(1, 128, MemoryRegion::Flash, "foo"),
        sample_symbol(1, 16, MemoryRegion::Flash, "foo_entry"),
        sample_symbol(1, 128, MemoryRegion::Flash, "foo_alias"),
    ]);
    assert!(
        matches!(map.find_symbol(&SymbolQuery::SubstringDemangled("fo")),
        SymbolLookup::Ambiguous(hits) if hits.len() == 3)
    );
}

#[test]
fn constructor_lookup_selects_the_disassembled_alias() {
    use crate::symbol_analysis::{ReferenceEdge, ReferenceKind};
    let mut complete = sample_symbol(1, 40, MemoryRegion::Flash, "Foo::Foo()");
    complete.mangled = "_ZN3FooC1Ev".into();
    let mut base = complete.clone();
    base.mangled = "_ZN3FooC2Ev".into();
    let caller = sample_symbol(2, 8, MemoryRegion::Flash, "caller");
    let mut map = report(vec![complete, base, caller]);
    map.reference_analysis.edges.push(ReferenceEdge {
        source: (&map.symbols[2]).into(),
        target: (&map.symbols[1]).into(),
        kind: ReferenceKind::Disassembly,
        offset: None,
    });
    assert!(matches!(map.find_symbol(&SymbolQuery::Exact("Foo::Foo()")),
        SymbolLookup::Hit(hit) if hit.mangled == "_ZN3FooC2Ev"));
    assert!(
        matches!(map.find_symbol(&SymbolQuery::ExactMangled("_ZN3FooC1Ev")),
        SymbolLookup::Hit(hit) if hit.mangled == "_ZN3FooC1Ev")
    );
    map.reference_analysis.edges.push(ReferenceEdge {
        source: (&map.symbols[0]).into(),
        target: (&map.symbols[2]).into(),
        kind: ReferenceKind::Disassembly,
        offset: None,
    });
    assert!(matches!(
        map.find_symbol(&SymbolQuery::Exact("Foo::Foo()")),
        SymbolLookup::Ambiguous(hits) if hits.len() == 2
    ));
}

#[test]
fn overlapping_sections_do_not_make_two_symbols_aliases() {
    let mut tls = sample_symbol(0x1000, 8, MemoryRegion::Ram, "state");
    tls.output_section = Some(".tbss".into());
    let mut ordinary = tls.clone();
    ordinary.output_section = Some(".bss".into());
    let map = report(vec![tls, ordinary]);
    assert!(matches!(
        map.find_symbol(&SymbolQuery::Exact("state")),
        SymbolLookup::Ambiguous(hits) if hits.len() == 2
    ));
    for query in [
        SymbolQuery::Exact("state@0x1000@.tbss"),
        SymbolQuery::ExactMangled("state@0x1000@.tbss"),
    ] {
        assert!(
            matches!(map.find_symbol(&query), SymbolLookup::Hit(s) if s.output_section.as_deref() == Some(".tbss"))
        );
    }
}

#[test]
fn gnu_unique_and_ifunc_are_not_local_by_case() {
    let user = SymbolReference {
        archive: None,
        object: "main.o".into(),
    };
    let cref = BTreeMap::from([("run".into(), vec![user.clone()])]);
    for letter in ['u', 'i'] {
        let map = from_nm(vec![(0x1000, 8, letter, "run".into())], &cref);
        assert_eq!(map.symbols[0].referenced_by, std::slice::from_ref(&user));
    }
}

#[test]
fn a_local_symbol_does_not_inherit_the_references_of_a_global_one() {
    let user = SymbolReference {
        archive: None,
        object: "main.cpp.o".into(),
    };
    let cref = BTreeMap::from([("run".to_string(), vec![user.clone()])]);
    let row = |address, letter| (address, 8, letter, "run".to_string());
    let map = from_nm(vec![row(0x1000, 'T'), row(0x2000, 't')], &cref);
    let of = |address| {
        let row = map.symbols.iter().find(|s| s.address == address);
        row.unwrap().referenced_by.clone()
    };
    assert_eq!(of(0x1000), [user]);
    assert!(of(0x2000).is_empty());
}

#[test]
fn a_symbol_wins_over_the_data_named_after_it_unless_the_address_says_so() {
    let mut data = sample_symbol(0x64, 8, MemoryRegion::Flash, "function()");
    data.source = "map-derived".into();
    let mut function = sample_symbol(0xc8, 8, MemoryRegion::Flash, "function()");
    function.source = "nm".into();
    let map = report(vec![data, function]);
    for (query, address) in [("function()", 0xc8), ("function()@0x64", 0x64)] {
        match map.find_symbol(&SymbolQuery::Exact(query)) {
            SymbolLookup::Hit(hit) => assert_eq!(hit.address, address, "{query}"),
            other => panic!("{query}: {other:?}"),
        }
    }
}
