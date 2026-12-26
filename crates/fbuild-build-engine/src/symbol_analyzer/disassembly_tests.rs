//! Per-architecture `objdump -d --no-show-raw-insn` fixtures for the live
//! disassembly parser (FastLED/fbuild#2677). Instruction lines are in the
//! form binutils prints them; names and addresses are shortened.
use super::*;

/// `(address, size, name)` rows, all functions unless the name says `_ZTV`.
fn map_of(rows: &[(u64, u64, &str)]) -> FineGrainedSymbolMap {
    build_fine_grained_map(
        "x".into(),
        None,
        rows.iter()
            .map(|(address, size, name)| {
                let kind = if name.starts_with("_ZTV") { 'R' } else { 'T' };
                (*address, *size, kind, (*name).to_string())
            })
            .collect(),
        rows.iter()
            .map(|(_, _, name)| (*name).to_string())
            .collect(),
        vec![],
    )
}

fn edges_of(rows: &[(u64, u64, &str)], arm: bool, text: &str) -> Vec<(String, String)> {
    let mut map = map_of(rows);
    attribute_disassembly(&mut map, text, arm);
    map.reference_analysis
        .edges
        .iter()
        .map(|e| (e.source.name.clone(), e.target.name.clone()))
        .collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
        .collect()
}

#[test]
fn arm_thumb_calls_are_edges_and_returns_are_not() {
    // nm reports Thumb functions with bit 0 set; objdump prints them without.
    let text = "\
00000500 <main>:
     500:\tpush\t{r3, lr}
     502:\tbl\t506 <delay>
     506:\tpop\t{r3, pc}

00000506 <delay>:
     506:\tldr.w\tr3, [r0, #8]
     50a:\tblx\tr3
     50c:\tbx\tlr
";
    assert_eq!(
        edges_of(&[(0x501, 6, "main"), (0x507, 8, "delay")], true, text),
        pairs(&[("main", "delay")])
    );
}

#[test]
fn xtensa_direct_calls_are_edges() {
    let text = "\
40080000 <app_main>:
40080000:\tentry\ta1, 32
40080003:\tcall4\t40080020 <esp_log_write>
40080006:\tcall8\t40080040 <lerp8by8>
40080009:\tretw.n
";
    assert_eq!(
        edges_of(
            &[
                (0x4008_0000, 12, "app_main"),
                (0x4008_0020, 8, "esp_log_write"),
                (0x4008_0040, 8, "lerp8by8"),
            ],
            false,
            text
        ),
        pairs(&[("app_main", "esp_log_write"), ("app_main", "lerp8by8")])
    );
}

#[test]
fn riscv_jal_and_tail_jumps_are_edges() {
    let text = "\
20000100 <my_task>:
20000100:\taddi\tsp,sp,-32
20000104:\tjal\t200001e8 <esp_log_write>
20000108:\tj\t200001f0 <sort>
";
    assert_eq!(
        edges_of(
            &[
                (0x2000_0100, 12, "my_task"),
                (0x2000_01e8, 8, "esp_log_write"),
                (0x2000_01f0, 8, "sort"),
            ],
            false,
            text
        ),
        pairs(&[("my_task", "esp_log_write"), ("my_task", "sort")])
    );
}

#[test]
fn avr_absolute_and_relative_calls_are_edges() {
    let text = "\
00000080 <setup>:
  80:\tpush\tr16
  82:\tcall\t0x180\t; 0x180 <FastLED_init>
  86:\trcall\t.-66     \t; 0x46 <delay_ms>
  88:\tret
";
    assert_eq!(
        edges_of(
            &[
                (0x46, 10, "delay_ms"),
                (0x80, 10, "setup"),
                (0x180, 20, "FastLED_init"),
            ],
            false,
            text
        ),
        pairs(&[("setup", "FastLED_init"), ("setup", "delay_ms")])
    );
}

#[test]
fn repeated_calls_collapse_and_recursion_is_no_edge() {
    let text = "\
00000500 <fib>:
     500:\tbl\t500 <fib>
     504:\tbl\t600 <step>
     508:\tbl\t600 <step>
";
    assert_eq!(
        edges_of(&[(0x500, 12, "fib"), (0x600, 4, "step")], true, text),
        pairs(&[("fib", "step")])
    );
}

#[test]
fn mapping_symbols_plt_stubs_and_bare_addresses_are_no_edges() {
    let text = "\
00000500 <foo>:
     500:\tbl\t520 <$a>
     504:\tbl\t524 <$d>
     508:\tbl\t528 <printf@plt>
     50c:\tbl\t530 <0x40123456>
     510:\tbl\t600 <real_callee>
";
    assert_eq!(
        edges_of(&[(0x500, 20, "foo"), (0x600, 4, "real_callee")], true, text),
        pairs(&[("foo", "real_callee")])
    );
}

#[test]
fn branches_inside_a_function_are_no_edges() {
    let text = "\
00000500 <foo>:
     500:\tbne.n\t504 <foo+0x4>
     502:\tb.n\t500 <foo>
     504:\tbl\t600 <real_callee>
";
    assert_eq!(
        edges_of(&[(0x500, 8, "foo"), (0x600, 4, "real_callee")], true, text),
        pairs(&[("foo", "real_callee")])
    );
}

#[test]
fn a_section_header_ends_the_current_function() {
    let text = "\
00000500 <foo>:
     500:\tbl\t600 <callee>

Disassembly of section .data:

     700:\tbl\t608 <other>
";
    assert_eq!(
        edges_of(
            &[(0x500, 4, "foo"), (0x600, 4, "callee"), (0x608, 4, "other")],
            true,
            text
        ),
        pairs(&[("foo", "callee")])
    );
}

#[test]
fn text_without_disassembly_yields_no_edges() {
    assert!(edges_of(&[(0x500, 4, "foo")], true, "").is_empty());
    assert!(edges_of(&[(0x500, 4, "foo")], true, "\n\nno disassembly here\n").is_empty());
}

/// `(source, target, offset)` of every edge.
fn offsets_of(
    rows: &[(u64, u64, &str)],
    arm: bool,
    text: &str,
) -> Vec<(String, String, Option<u64>)> {
    let mut map = map_of(rows);
    attribute_disassembly(&mut map, text, arm);
    map.reference_analysis
        .edges
        .iter()
        .map(|e| (e.source.name.clone(), e.target.name.clone(), e.offset))
        .collect()
}

#[test]
fn a_vtable_address_point_is_a_reference_with_its_offset() {
    // Constructors load `_ZTV + 2 * pointer size` (FastLED/fbuild#2668).
    let expected = vec![("ctor".to_string(), "_ZTV1A".to_string(), Some(8))];
    let riscv = "\
42000000 <ctor>:
42000000:\tauipc\ta5,0xf
42000004:\taddi\ta5,a5,-248 # 4200f008 <_ZTV1A+0x8>
";
    let xtensa = "\
42000000 <ctor>:
42000000:\tl32r\ta8, 42000040 <_stext+0x20> (4200f008 <_ZTV1A+0x8>)
";
    for text in [riscv, xtensa] {
        assert_eq!(
            offsets_of(
                &[(0x4200_0000, 16, "ctor"), (0x4200_f000, 20, "_ZTV1A")],
                false,
                text
            ),
            expected,
            "{text}"
        );
    }
}

#[test]
fn avr_direct_loads_reach_the_inside_of_a_variable() {
    // nm and objdump both show RAM with the 0x800000 bias.
    let text = "\
00000100 <micros>:
 100:\tlds\tr25, 0x0147\t; 0x800147 <timer0_overflow_count+0x1>
";
    assert_eq!(
        offsets_of(
            &[
                (0x100, 8, "micros"),
                (0x80_0146, 4, "timer0_overflow_count")
            ],
            false,
            text
        ),
        vec![(
            "micros".to_string(),
            "timer0_overflow_count".to_string(),
            Some(1)
        )]
    );
}

#[test]
fn an_offset_past_the_end_of_the_symbol_is_no_reference() {
    // objdump names the nearest symbol below, however far away it is.
    let text = "\
42000000 <reader>:
42000000:\taddi\ta1,a1,1848 # 4200f0f0 <ETH_EVENT+0xf0>
";
    assert!(
        edges_of(
            &[(0x4200_0000, 8, "reader"), (0x4200_f000, 4, "ETH_EVENT")],
            false,
            text
        )
        .is_empty()
    );
}

#[test]
fn a_literal_slot_is_not_the_referenced_object() {
    // Without a value annotation the name belongs to the pool slot, which can
    // lie in a neighbouring function (FastLED/fbuild#2670 reads the value).
    let arm = "\
60001600 <user>:
60001600:\tldr\tr3, [pc, #476]\t; (60001710 <other+0x10>)
";
    assert!(
        edges_of(
            &[(0x6000_1601, 16, "user"), (0x6000_1701, 32, "other")],
            true,
            arm
        )
        .is_empty()
    );
    let xtensa = "\
40374600 <user>:
40374600:\tl32r\ta1, 40374510 <other+0x10>
";
    assert!(
        edges_of(
            &[(0x4037_4600, 16, "user"), (0x4037_4500, 32, "other")],
            false,
            xtensa
        )
        .is_empty()
    );
}

#[test]
fn a_jump_to_the_inside_of_another_function_is_no_reference() {
    let text = "\
40376d60 <user>:
40376d60:\tbgeui\ta7, 2, 40376d3b <other+0x13>
40376d64:\tcall0\t40376d3c <other+0x14>
";
    assert!(
        edges_of(
            &[(0x4037_6d60, 16, "user"), (0x4037_6d28, 32, "other")],
            false,
            text
        )
        .is_empty()
    );
}

#[test]
fn riscv_operands_without_spaces_are_read() {
    let text = "\
42000000 <user>:
42000000:\tbeqz\ta5,42000100 <cold_path>
42000004:\tjal\tra,42000200 <callee>
";
    assert_eq!(
        edges_of(
            &[
                (0x4200_0000, 16, "user"),
                (0x4200_0100, 8, "cold_path"),
                (0x4200_0200, 8, "callee"),
            ],
            false,
            text
        ),
        pairs(&[("user", "cold_path"), ("user", "callee")])
    );
}

#[test]
fn a_store_does_not_reference_code() {
    // objdump keeps the last address it saw in a register: s4 holds the RAM
    // base here, not the vector table (FastLED/fbuild#2673).
    let text = "\
40801000 <heap_fix>:
40801000:\tsw\ts5,0(s4) # 40800000 <_vector_table>
40801004:\tsw\ts5,0(s4) # 40830000 <rom_state>
";
    let mut map = map_of(&[
        (0x4080_0000, 256, "_vector_table"),
        (0x4080_1000, 8, "heap_fix"),
    ]);
    assert_eq!(attribute_disassembly(&mut map, text, false), 1);
    assert_eq!(map.reference_analysis.edges[0].target.source, "external");
}

#[test]
fn arm_literal_pool_words_are_references() {
    // `ldr` names the pool slot only; the value follows as a `.word` in the
    // same function (FastLED/fbuild#2670). Bit 0 marks a Thumb function.
    let text = "\
60001600 <user>:
60001600:\tldr\tr3, [pc, #8]\t; (6000160c <user+0xc>)
60001602:\tldr\tr2, [pc, #12]\t; (60001610 <user+0x10>)
60001604:\tbx\tlr
6000160c:\t.word\t0x60001701
60001610:\t.word\t0x60002008
60001614:\t.word\t0x60001700
60001618:\t.word\t0x60001703
6000161c:\t.word\t0x400d8000
60001620:\t.word\t0x00000000
";
    let mut map = map_of(&[
        (0x6000_1601, 36, "user"),
        (0x6000_1701, 32, "isr"),
        (0x6000_2000, 20, "_ZTV1A"),
    ]);
    attribute_disassembly(&mut map, text, true);
    let edges: Vec<_> = map
        .reference_analysis
        .edges
        .iter()
        .map(|e| (e.target.name.as_str(), e.kind, e.offset))
        .collect();
    assert_eq!(
        edges,
        vec![
            ("isr", ReferenceKind::LiteralPool, None),
            ("_ZTV1A", ReferenceKind::LiteralPool, Some(8)),
        ]
    );
    assert_eq!(map.symbols[1].called_by, vec!["user"]);
}

#[test]
fn words_outside_arm_code_are_not_read_as_pools() {
    let text = "\
00000100 <table>:
 100:\t.word\t0x00000200
";
    assert!(edges_of(&[(0x100, 4, "table"), (0x200, 4, "callee")], false, text).is_empty());
}

/// `(source, source kind, target)` of every edge.
fn sources_of(rows: &[(u64, u64, &str)], arm: bool, text: &str) -> Vec<(String, String, String)> {
    let mut map = map_of(rows);
    attribute_disassembly(&mut map, text, arm);
    map.reference_analysis
        .edges
        .iter()
        .map(|e| {
            (
                e.source.name.clone(),
                e.source.source.clone(),
                e.target.name.clone(),
            )
        })
        .collect()
}

fn owned(expected: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    expected
        .iter()
        .map(|(a, b, c)| ((*a).into(), (*b).into(), (*c).into()))
        .collect()
}

#[test]
fn an_unsized_vector_table_references_its_handlers() {
    // Assembly labels have no size and therefore no row (FastLED/fbuild#2669).
    let avr = "\
00000000 <__vectors>:
   0:\tjmp\t0x6a\t; 0x6a <__ctors_end>
  40:\tjmp\t0xaae\t; 0xaae <__vector_16>
";
    assert_eq!(
        sources_of(&[(0xaae, 148, "__vector_16")], false, avr),
        owned(&[
            ("__vectors", "external", "__ctors_end"),
            ("__vectors", "external", "__vector_16"),
        ])
    );
    let riscv = "\
00000004 <_vector_base>:
   4:\t.word\t0x00000000
   8:\t.word\t0x00000200
   c:\t.word\t0x00000202
";
    assert_eq!(
        sources_of(&[(0x200, 8, "SysTick_Handler")], false, riscv),
        owned(&[("_vector_base", "external", "SysTick_Handler")])
    );
}

#[test]
fn startup_code_behind_a_function_references_main() {
    // crt's .init9 has no symbol of its own; it follows __do_global_ctors.
    let text = "\
000000b6 <__do_global_ctors>:
  b6:\tcall\t0xdc6\t; 0xdc6 <__tablejump2__>
  cc:\tcall\t0xb6a\t; 0xb6a <main>
  d0:\tjmp\t0xddc\t; 0xddc <_exit>
";
    assert_eq!(
        sources_of(
            &[(0xb6, 22, "__do_global_ctors"), (0xb6a, 700, "main")],
            false,
            text
        ),
        owned(&[
            ("__do_global_ctors", "nm", "__tablejump2__"),
            ("__do_global_ctors+0x16", "external", "main"),
            ("__do_global_ctors+0x16", "external", "_exit"),
        ])
    );
}
