# symbol_analysis

Pure parsers and aggregators behind `fbuild bloat` (legacy `fbuild symbols`):

- `parse_nm_line` / `parse_nm_output` — `nm --print-size -S` row parsing.
- `parse_linker_map` — GNU `ld -Map` output → per-input-section ranges.
- `parse_linker_layout` — the same rows plus every `*fill*` line: linker
  alignment padding, which is emitted bytes that no input section and no symbol
  owns. `retain_allocated_fills` drops the ones in sections that never load,
  and `fill_evidence` records the rest on the section they sit in, so
  `attributed + fill_bytes + unattributed == size` for every output section
  ([#2666](https://github.com/FastLED/fbuild/issues/2666)).
- `parse_output_sections` / `find_map_mismatch` — compare the map's output sections with the ELF's, so a map of another build is refused; empty files and lld maps get a named error.
- `retain_allocated_ranges` — drop ranges of sections that never load (`.debug_*`, `.comment`), whose offsets from 0 would shadow flash that starts at address 0. The caller supplies the ELF's allocated section names.
- `parse_cref_table` — GNU `ld --cref` `Cross Reference Table` block → mangled-symbol → referencer `(archive, object)` list. See [#459](https://github.com/FastLED/fbuild/issues/459). Empty result when the map lacks a cref block (older `ld`, `-Wl,--no-cref`) — never a hard error.
- `graph::BackrefGraph` — back-reference graph + Graphviz `.dot` rendering rooted at a target symbol. Consumes the cref `referenced_by` data, applies adaptive depth termination + per-node fan-out caps + collapse-archive rules so dense hubs (`printf` has ~25 mbedTLS referencers on ESP32-P4) stay readable. See [#463](https://github.com/FastLED/fbuild/issues/463).
- `SectionTable` — places every ELF section and symbol: in the flash image, in RAM, in both, or in AVR's EEPROM and fuses. The caller supplies the section headers.
- `check_report` — the rules every report must satisfy; `fbuild symbols --check` runs them.
- `FineGrainedSymbolMap::retain_loaded_symbols` — drop symbols whose `[addr, addr+size)` doesn't fit any `PT_LOAD` region, so linker-script boundary markers (`__StackTop`, `__flash_arduino_end`) don't pollute the bloat report.
- `build_fine_grained_map_with_synth` — fold nm rows + map ranges + demangled names + cref into the per-symbol report.

Each `FineGrainedSymbol` row carries a `referenced_by: Vec<SymbolReference>` field populated from the cref table. Granularity is `(archive, object)`, not per-symbol — that's a property of `ld --cref` itself.

Intentionally has no ELF-parsing dep; ELF I/O lives in `fbuild_build::symbol_analyzer`, which calls into this module.

## Files

- `mod.rs` — types and pure functions.
- `allocated.rs` — the allocated-section filter.
- `cref.rs` — `Cross Reference Table` parser.
- `totals.rs` — `total_flash` / `total_ram` as the union of row address ranges, so aliases and nested symbols are counted once ([#2615](https://github.com/FastLED/fbuild/issues/2615)).
- `aliases.rs` — one canonical row per address and extent, with the other `nm` names on its `aliases` list, so the row list agrees with the totals ([#2683](https://github.com/FastLED/fbuild/issues/2683)).
- `map_rows.rs` — row helpers for `parse_linker_map`, including the address-0 rule: a row at 0 is a tombstone unless its output section starts at 0 ([#2620](https://github.com/FastLED/fbuild/issues/2620)).
- `zero_base_tests.rs` — tests for that rule.
- `merged_pool_tests.rs` — `SHF_MERGE` string/constant pools: `ld` folds
  every contributor into the first row and prints the absorbed rows at
  size 0 with `(size before relaxing)`. Those rows are apportioned across
  the contributing objects as `[merged strings] <output section>` instead
  of being credited to the function whose section name the linker kept
  ([#2651](https://github.com/FastLED/fbuild/issues/2651)).
- `graph.rs` — back-reference graph walker + `.dot` renderer.
- `graph/label_tests.rs` — the 64-character node-label column cuts a
  long name between characters, never at a byte index, through the real
  graph build ([#2687](https://github.com/FastLED/fbuild/issues/2687)).
- `retained.rs` — immediate-dominator retained-size analysis
  ([#2676](https://github.com/FastLED/fbuild/issues/2676)): exclusive retained
  bytes per symbol ("removing X frees N"), top roots, per-archive and per-object
  roll-ups, strongly connected components as cycles, the unreachable-from-any-root
  bucket, and the reachable share of sized bytes as a confidence figure. Nodes are
  addresses, so two names for one symbol never invent retained bytes.

- `tests.rs` — unit tests.

`references.rs` defines the versioned, address-qualified evidence contract:
analysis availability, typed disassembly/static-pointer/fragment-owner edges,
confirmed entry roots, unresolved targets and unexplained retention. Empty
reference lists are never a guarantee of unused code.
