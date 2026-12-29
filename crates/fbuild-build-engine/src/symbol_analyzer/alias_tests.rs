//! `nm` prints one name per address, so a C1/C2 constructor pair or a newlib
//! alias pair is one function under two names. The report keeps one canonical
//! row and lists the other name as an alias (FastLED/fbuild#2683); an
//! instruction can only ever name one of them, and that evidence must land on
//! the canonical row (FastLED/fbuild#2672).

use fbuild_core::symbol_analysis::build_fine_grained_map;

use super::reference_analysis::{attribute_disassembly, finalize};

fn constructor_pair() -> fbuild_core::symbol_analysis::FineGrainedSymbolMap {
    build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 16, 'T', "caller".into()),
            (0x200, 32, 'T', "_ZN3FooC1Ev".into()),
            (0x200, 32, 'T', "_ZN3FooC2Ev".into()),
            (0x300, 8, 'T', "leaf".into()),
        ],
        vec![
            "caller".into(),
            "_ZN3FooC1Ev".into(),
            "_ZN3FooC2Ev".into(),
            "leaf".into(),
        ],
        vec![],
    )
}

fn canonical_row(
    map: &fbuild_core::symbol_analysis::FineGrainedSymbolMap,
) -> &fbuild_core::symbol_analysis::FineGrainedSymbol {
    map.symbols
        .iter()
        .find(|s| s.aliases.iter().any(|a| a.mangled == "_ZN3FooC2Ev"))
        .expect("the C2 alias is listed on the C1 row")
}

#[test]
fn an_alias_of_a_called_function_shows_the_caller_and_is_not_unexplained() {
    let mut map = constructor_pair();
    assert_eq!(
        attribute_disassembly(
            &mut map,
            "00000100 <caller>:\n 100: call 200 <_ZN3FooC2Ev>\n",
            false,
            None,
        ),
        1
    );
    // The instruction names C2; the bytes are the canonical C1 row.
    assert_eq!(canonical_row(&map).mangled, "_ZN3FooC1Ev");
    assert_eq!(canonical_row(&map).called_by, vec!["caller"]);
    finalize(&mut map);
    let unexplained = map
        .reference_analysis
        .unexplained
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect::<Vec<_>>();
    assert!(!unexplained.contains(&"_ZN3FooC1Ev"), "{unexplained:?}");
}

#[test]
fn an_alias_shares_the_references_of_the_body_it_was_printed_at() {
    let mut map = constructor_pair();
    // The header names one twin; its body is still the address the canonical
    // row covers, so the row reports the callee.
    assert_eq!(
        attribute_disassembly(
            &mut map,
            "00000200 <_ZN3FooC2Ev>:\n 200: call 300 <leaf>\n",
            false,
            None,
        ),
        1
    );
    assert_eq!(canonical_row(&map).references_to, vec!["leaf"]);
}
