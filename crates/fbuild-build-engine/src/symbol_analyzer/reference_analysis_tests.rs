//! Attribution rules for the final image's disassembly (see
//! [`super::reference_analysis`]).

use fbuild_core::symbol_analysis::{ReferenceKind, build_fine_grained_map, parse_linker_map};

use super::reference_analysis::*;

#[test]
fn a_vtable_at_its_abi_address_point_is_a_reference() {
    // A constructor loads a vtable at `_ZTV...+2*pointer size`, i.e. at an
    // interior offset, so this annotation is the only edge the vtable gets
    // (FastLED/fbuild#2668).
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 32, 'T', "ctor".into()),
            (0x1f000, 0x10, 'r', "_ZTV1A".into()),
        ],
        vec!["ctor".into(), "_ZTV1A".into()],
        vec![],
    );
    let disassembly = "00000100 <ctor>:\n\
            100:\taddi\ta5,a5,-248 # 1f008 <_ZTV1A+0x8>\n";
    assert_eq!(attribute_disassembly(&mut map, disassembly, false, None), 1);
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.kind, ReferenceKind::DataOperand);
    assert_eq!(edge.target.name, "_ZTV1A");
    assert_eq!(edge.target.address, 0x1f000);
    assert_eq!(edge.offset, Some(8));
}

#[test]
fn an_interior_offset_outside_a_reported_row_is_still_dropped() {
    // `caller+0x2` is a relative branch inside the reporting function and
    // `_iram_text_start+0x1fc` names a linker marker without a row: neither
    // may invent an edge.
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![(0x100, 0x20, 'T', "caller".into())],
        vec!["caller".into()],
        vec![],
    );
    for line in [
        "call\t102 <caller+0x2>",
        "l32r\ta8, 1f600 <_iram_text_start+0x1fc>",
    ] {
        let text = format!("00000100 <caller>:\n 100:\t{line}\n");
        assert_eq!(
            attribute_disassembly(&mut map, &text, false, None),
            0,
            "{line}"
        );
    }
}
#[test]
fn legacy_lists_do_not_bind_an_overlay_by_input_order() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 16, 'T', "caller".into()),
            (0x200, 8, 'B', "state".into()),
        ],
        vec!["caller".into(), "state".into()],
        vec![],
    );
    map.symbols.push(map.symbols[1].clone());
    map.symbols[1].output_section = Some(".bss".into());
    map.symbols[2].output_section = Some(".tbss".into());
    attribute_disassembly(
        &mut map,
        "100 <caller>:\n 100: load 200 <state>\n",
        false,
        None,
    );
    assert!(map.symbols.iter().all(|s| s.called_by.is_empty()));
    assert_eq!(map.symbols[0].references_to, ["state"]);
}

#[test]
fn disassembly_edges_do_not_leak_into_same_name_rodata_fragments() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 16, 'T', "caller".into()),
            (0x200, 16, 'T', "target".into()),
            (0x300, 8, 'r', "target".into()),
        ],
        vec!["caller".into(), "target".into(), "target".into()],
        vec![],
    );
    map.symbols[2].source = "map-derived".into();
    assert_eq!(
        attribute_disassembly(
            &mut map,
            "00000100 <caller>:\n 100: call 200 <target>\n",
            false,
            None
        ),
        1
    );
    assert_eq!(map.symbols[1].called_by, vec!["caller"]);
    assert!(map.symbols[2].called_by.is_empty());
    assert_eq!(map.reference_analysis.edges[0].target.address, 0x200);
}
#[test]
fn missing_local_or_rom_symbols_remain_addressed_external_targets() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![(0x100, 16, 'T', "caller".into())],
        vec!["caller".into()],
        vec![],
    );
    assert_eq!(
        attribute_disassembly(
            &mut map,
            "00000100 <caller>:\n 100: call 400 <rom_func>\n",
            false,
            None
        ),
        1
    );
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.target.source, "external");
    assert_eq!(edge.target.address, 0x400);
}
#[test]
fn xtensa_l32r_literal_value_is_a_reference() {
    // -mlongcalls: objdump prints the literal's value in parentheses,
    // and `callx8` itself has no annotation (FastLED/fbuild#2667).
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x403763f4, 32, 'T', "call_start_cpu0".into()),
            (0x4200cee4, 619, 'T', "system_early_init".into()),
        ],
        vec!["call_start_cpu0".into(), "system_early_init".into()],
        vec![],
    );
    let disassembly = "403763f4 <call_start_cpu0>:\n\
            403763fa:\tffc881        \tl32r\ta8, 40374600 <_iram_text_start+0x1fc> (4200cee4 <system_early_init>)\n\
            403763fd:\t0008e0        \tcallx8\ta8\n";
    assert_eq!(attribute_disassembly(&mut map, disassembly, false, None), 1);
    let target = map
        .symbols
        .iter()
        .find(|s| s.address == 0x4200cee4 && s.mangled == "system_early_init")
        .unwrap();
    assert_eq!(target.called_by, vec!["call_start_cpu0"]);
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.target.address, target.address);
    assert_eq!(edge.target.source, "nm");
}
#[test]
fn a_null_value_is_no_reference_to_the_symbol_at_address_zero() {
    // An l32r of the constant 0, and an AVR call to an undefined weak
    // function: objdump names whatever symbol has the value 0.
    for line in [
        "l32r\ta8, 40375164 <_iram_text_start+0xd60> (0 <IDF_TARGET_ESP32S3>)",
        "call\t0\t; 0x0 <__vectors>",
    ] {
        let mut map = build_fine_grained_map(
            "x".into(),
            None,
            vec![(0x100, 16, 'T', "caller".into())],
            vec!["caller".into()],
            vec![],
        );
        let text = format!("00000100 <caller>:\n 100:\t{line}\n");
        assert_eq!(
            attribute_disassembly(&mut map, &text, false, None),
            0,
            "{line}"
        );
    }
}
#[test]
fn a_sized_function_at_address_zero_is_still_a_target() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x0, 16, 'T', "itcm_first".into()),
            (0x100, 16, 'T', "caller".into()),
        ],
        vec!["itcm_first".into(), "caller".into()],
        vec![],
    );
    let text = "00000100 <caller>:\n 100:\tbl\t0 <itcm_first>\n";
    assert_eq!(attribute_disassembly(&mut map, text, true, None), 1);
}
#[test]
fn a_disassembly_header_inside_the_image_is_a_source_without_a_row() {
    // `objdump` prints `__vectors` at 0: the ELF types it NOTYPE and gives
    // it no size, so it is stripped from the byte tables, but its body holds
    // the only edge to the AVR reset handler (FastLED/fbuild#2669).
    let ranges = parse_linker_map(
        "\
Linker script and memory map

.text           0x00000000       0xde0
 .vectors       0x00000000       0x68 crtatmega328p.o
 .text          0x00000068       0x2 ltrans0.o
",
    );
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![(0xaae, 148, 'T', "__vector_16".into())],
        vec!["__vector_16".into()],
        ranges,
    );
    let text = "00000000 <__vectors>:\n 0:\tjmp\t0xaae <__vector_16>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.source.name, "__vectors");
    assert_eq!(edge.source.source, "elf");
    assert_eq!(edge.target.name, "__vector_16");
}

#[test]
fn a_disassembly_header_outside_the_image_stays_unresolved() {
    // A header objdump synthesised for a linker marker names no section in
    // the image, so it must not become a source (FastLED/fbuild#2669).
    let ranges = parse_linker_map(
        "\
Linker script and memory map

.text           0x00000000       0xde0
 .text          0x00000068       0x2 ltrans0.o
",
    );
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![(0xaae, 148, 'T', "__vector_16".into())],
        vec!["__vector_16".into()],
        ranges,
    );
    let text = "000f000 <stray>:\n f000:\tjmp\t0xaae <__vector_16>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 0);
}

#[test]
fn same_name_local_fragment_owners_require_matching_object_provenance() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 16, 'T', "local_fn".into()),
            (0x200, 16, 'T', "local_fn".into()),
            (0x300, 8, 'r', "local_fn".into()),
            (0x400, 8, 'r', "local_fn".into()),
        ],
        vec!["local_fn".into(); 4],
        vec![],
    );
    for (i, symbol) in map.symbols.iter_mut().enumerate() {
        symbol.object = Some(if i % 2 == 0 { "first.o" } else { "second.o" }.into());
        if i >= 2 {
            symbol.source = "map-derived".into();
        }
    }
    finalize(&mut map);
    assert_eq!(map.reference_analysis.edges.len(), 2);
    assert!(
        map.reference_analysis
            .edges
            .iter()
            .all(|e| (e.source.address == 0x100 && e.target.address == 0x300)
                || (e.source.address == 0x200 && e.target.address == 0x400))
    );
}

#[test]
fn merged_string_pool_gets_no_fragment_owner_edge() {
    // `ld` keeps the first contributor's function name on the row of a
    // string pool that folded every other object's strings into it
    // (FastLED/fbuild#2651). That function owns none of those bytes, so
    // the pool must not become one of its fragments.
    let ranges = parse_linker_map(
        "\
Linker script and memory map

.flash.text     0x3c000100       0x10
 .text.fa
                0x3c000100       0x10 a.o
.flash.rodata   0x3c030000       0x40
 .rodata.fa.str1.1
                0x3c030000       0x40 a.o
                                         0x10 (size before relaxing)
 .rodata.fb.str1.1
                0x3c030010        0x0 b.o
                                         0x30 (size before relaxing)
",
    );
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![(0x3c000100, 0x10, 'T', "fa".into())],
        vec!["fa".into()],
        ranges,
    );
    finalize(&mut map);
    assert!(
        map.symbols
            .iter()
            .any(|s| s.mangled.starts_with("[merged strings] ")),
        "the pool must be reported as a pool: {:?}",
        map.symbols
    );
    assert!(
        map.reference_analysis
            .edges
            .iter()
            .all(|e| e.kind != ReferenceKind::FragmentOwner),
        "no function may own the merged pool: {:?}",
        map.reference_analysis.edges
    );
}

#[test]
fn a_linker_label_absorbs_the_symbol_printed_at_its_address() {
    // esp32c6 `call_start_cpu0` takes `_text_start`; objdump prints the first
    // symbol of the section instead, so the reference belongs to the label and
    // not to that symbol (FastLED/fbuild#2673).
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 0x20, 'T', "call_start_cpu0".into()),
            (0x1200, 0x30, 'T', "variant_noop_destroy".into()),
        ],
        vec!["call_start_cpu0".into(), "variant_noop_destroy".into()],
        vec![],
    );
    let labels = std::collections::BTreeMap::from([(0x1200, "_text_start".to_string())]);
    let text = "00000100 <call_start_cpu0>:\n\
        100:\tl32r\ta8, 200 <_iram_text_start+0x1fc> (1200 <variant_noop_destroy>)\n";
    assert_eq!(
        attribute_disassembly_with(&mut map, text, false, None, &labels),
        1
    );
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.target.name, "_text_start");
    assert_eq!(edge.target.source, "elf");
    let neighbour = |name: &str| map.symbols.iter().find(|s| s.mangled == name).unwrap();
    assert!(neighbour("variant_noop_destroy").called_by.is_empty());
    assert_eq!(neighbour("call_start_cpu0").references_to, ["_text_start"]);
}

#[test]
fn a_store_through_a_register_is_a_data_operand_not_a_caller() {
    // `sw s5,0(s4)` writes through a register that holds the vector table's
    // address: [REDACTED:ADDRESS]
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 0x20, 'T', "shutdown".into()),
            (0x1200, 0x40, 'D', "_vector_table".into()),
        ],
        vec!["shutdown".into(), "_vector_table".into()],
        vec![],
    );
    let text = "00000100 <shutdown>:\n 100:\tsw\ts5,0(s4)\t# 1200 <_vector_table>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
    let edge = &map.reference_analysis.edges[0];
    assert_eq!(edge.kind, ReferenceKind::DataOperand);
    let table = |name: &str| map.symbols.iter().find(|s| s.mangled == name).unwrap();
    assert!(table("_vector_table").called_by.is_empty());
    assert_eq!(table("shutdown").references_to, ["_vector_table"]);
}

#[test]
fn a_call_to_a_zero_sized_row_at_address_zero_is_a_null_weak_call() {
    // uno `main` calls an undefined weak `serialEventRun`, which prints as
    // `call 0 <__vectors>`: a zero-sized row at 0 owns no bytes
    // (FastLED/fbuild#2673).
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x100, 0x10, 'T', "main".into()),
            (0x0, 0, 'T', "__vectors".into()),
        ],
        vec!["main".into(), "__vectors".into()],
        vec![],
    );
    assert!(map.symbols.iter().any(|s| s.mangled == "__vectors"));
    let text = "00000100 <main>:\n 100:\tcall\t0\t; 0x0 <__vectors>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 0);
}

#[test]
fn an_instruction_past_the_end_of_a_row_names_no_reference() {
    // uno reports `main`'s caller as `__do_global_ctors` (0x16 B), but the
    // `call main` at 0x76 lies beyond it, in crt `.init9`
    // (FastLED/fbuild#2673).
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x60, 0x16, 'T', "__do_global_ctors".into()),
            (0x100, 0x10, 'T', "main".into()),
            (0x120, 0x8, 'T', "leaf".into()),
        ],
        vec!["__do_global_ctors".into(), "main".into(), "leaf".into()],
        vec![],
    );
    let text = "00000060 <__do_global_ctors>:\n 60:\tcall\t100 <main>\n 76:\tcall\t120 <leaf>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
    let leaf = map.symbols.iter().find(|s| s.mangled == "leaf").unwrap();
    assert!(leaf.called_by.is_empty(), "{:?}", leaf.called_by);
    let main = map.symbols.iter().find(|s| s.mangled == "main").unwrap();
    assert_eq!(main.called_by, ["__do_global_ctors"]);
}
/// The live parser reads the architecture-neutral `objdump` annotation, so the
/// per-family formats the retired `callgraph.rs` parser covered are proven
/// here instead of by tests for code that never ships (FastLED/fbuild#2677).
#[test]
fn a_thumb_bl_annotation_names_its_callee() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x500, 0x10, 'T', "main".into()),
            (0x510, 0x4, 'T', "delay".into()),
        ],
        vec!["main".into(), "delay".into()],
        vec![],
    );
    let text = "00000500 <main>:\n\
            500:\tb500 \tpush\t{lr}\n\
            502:\tf000 f800 \tbl\t510 <delay>\n\
            506:\tbd00 \tpop\t{pc}\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
    let main = map.symbols.iter().find(|s| s.mangled == "main").unwrap();
    assert_eq!(main.references_to, ["delay"]);
}

/// Xtensa ESP32 `call4` / `call8` and RISC-V `jal` / `tail` all print the
/// callee's address before the angle-bracket annotation.
#[test]
fn xtensa_call_and_riscv_jal_annotations_name_their_callees() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x40080000, 0x40, 'T', "app_main".into()),
            (0x40080020, 0x10, 'T', "esp_log_write".into()),
            (0x40080040, 0x40, 'T', "FastLED::lerp8by8".into()),
            (0x20000100, 0x20, 'T', "my_task".into()),
            (0x200001e8, 0x10, 'T', "log".into()),
            (0x200001f0, 0x40, 'T', "sort".into()),
        ],
        vec![
            "app_main".into(),
            "esp_log_write".into(),
            "FastLED::lerp8by8".into(),
            "my_task".into(),
            "log".into(),
            "sort".into(),
        ],
        vec![],
    );
    let xtensa = "40080000 <app_main>:\n\
        40080000:\t004136 \tentry\ta1, 32\n\
        40080003:\t0c0006 \tcall4\t40080020 <esp_log_write>\n\
        40080006:\t0c0006 \tcall8\t40080040 <FastLED::lerp8by8>\n\
        40080009:\tf00c \tretw.n\n";
    assert_eq!(attribute_disassembly(&mut map, xtensa, false, None), 2);
    let app_main = map
        .symbols
        .iter()
        .find(|s| s.mangled == "app_main")
        .unwrap();
    assert_eq!(
        app_main.references_to,
        ["FastLED::lerp8by8", "esp_log_write"]
    );
    let riscv = "20000100 <my_task>:\n\
        20000100:\t1101 \tadd\tsp,sp,-32\n\
        20000104:\t2eb000ef \tjal\tra, 200001e8 <log>\n\
        20000108:\t2eb000ef \ttail\t200001f0 <sort>\n\
        2000010c:\t8082 \tret\n";
    assert_eq!(attribute_disassembly(&mut map, riscv, false, None), 2);
    let task = map.symbols.iter().find(|s| s.mangled == "my_task").unwrap();
    assert_eq!(task.references_to, ["log", "sort"]);
}

/// AVR prints the call target in the trailing comment of a relative branch.
#[test]
fn an_avr_rcall_comment_names_its_callee() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x80, 0x10, 'T', "setup".into()),
            (0x180, 0x20, 'T', "FastLED_init".into()),
            (0x46, 0x10, 'T', "delay_ms".into()),
        ],
        vec!["setup".into(), "FastLED_init".into(), "delay_ms".into()],
        vec![],
    );
    let text = "00000080 <setup>:\n\
          80:\t0f 93 \tpush\tr16\n\
          82:\t0e 94 c0 00 \tcall\t0x180 <FastLED_init>\n\
          86:\tdf cf \trcall\t.-66 \t; 0x46 <delay_ms>\n\
          88:\t08 95 \tret\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 2);
    let setup = map.symbols.iter().find(|s| s.mangled == "setup").unwrap();
    assert_eq!(setup.references_to, ["FastLED_init", "delay_ms"]);
}

/// ARM `$a`/`$t`/`$d` mapping markers and PLT trampolines name no row.
#[test]
fn mapping_symbols_and_plt_trampolines_name_no_callee() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x500, 0x10, 'T', "foo".into()),
            (0x520, 0x10, 'T', "real_callee".into()),
        ],
        vec!["foo".into(), "real_callee".into()],
        vec![],
    );
    let text = "00000500 <foo>:\n\
            500:\tf7ff fffe \tbl\t520 <$a>\n\
            504:\tf7ff fffe \tbl\t520 <$d>\n\
            508:\tf7ff fffe \tbl\t520 <printf@plt>\n\
            50c:\tf7ff fffe \tbl\t520 <real_callee>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
    let foo = map.symbols.iter().find(|s| s.mangled == "foo").unwrap();
    assert_eq!(foo.references_to, ["real_callee"]);
}

/// `<0x40123456>` is `objdump` printing an address it has no symbol for, so it
/// stays dropped rather than becoming a callee named after its hex digits.
#[test]
fn an_absolute_address_annotation_names_no_callee() {
    let mut map = build_fine_grained_map(
        "x".into(),
        None,
        vec![
            (0x500, 0x10, 'T', "foo".into()),
            (0x520, 0x10, 'T', "real_callee".into()),
        ],
        vec!["foo".into(), "real_callee".into()],
        vec![],
    );
    let text = "00000500 <foo>:\n\
            500:\tf7ff fffe \tbl\t520 <0x40123456>\n\
            504:\tf7ff fffe \tbl\t520 <real_callee>\n";
    assert_eq!(attribute_disassembly(&mut map, text, false, None), 1);
    let foo = map.symbols.iter().find(|s| s.mangled == "foo").unwrap();
    assert_eq!(foo.references_to, ["real_callee"]);
}
