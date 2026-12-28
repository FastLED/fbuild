//! `nm` prints one name per address, so a C1/C2 constructor pair or a newlib
//! alias pair is one function under two rows, and an instruction can only ever
//! name one of them (FastLED/fbuild#2672).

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
    let twin = |name: &str| map.symbols.iter().find(|s| s.mangled == name).unwrap();
    assert_eq!(twin("_ZN3FooC1Ev").called_by, vec!["caller"]);
    assert_eq!(twin("_ZN3FooC2Ev").called_by, vec!["caller"]);
    finalize(&mut map);
    let unexplained = map
        .reference_analysis
        .unexplained
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect::<Vec<_>>();
    assert!(!unexplained.contains(&"_ZN3FooC1Ev"), "{unexplained:?}");
    assert!(!unexplained.contains(&"_ZN3FooC2Ev"), "{unexplained:?}");
}

#[test]
fn an_alias_shares_the_references_of_the_body_it_was_printed_at() {
    let mut map = constructor_pair();
    // The header names one twin; its body is still the address the other name
    // covers, so both report the callee.
    assert_eq!(
        attribute_disassembly(
            &mut map,
            "00000200 <_ZN3FooC2Ev>:\n 200: call 300 <leaf>\n",
            false,
            None,
        ),
        1
    );
    let twin = |name: &str| map.symbols.iter().find(|s| s.mangled == name).unwrap();
    assert_eq!(twin("_ZN3FooC1Ev").references_to, vec!["leaf"]);
    assert_eq!(twin("_ZN3FooC2Ev").references_to, vec!["leaf"]);
}
