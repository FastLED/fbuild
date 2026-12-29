# symbol_analyzer

Driver around `fbuild_core::symbol_analysis` that reads an ELF, runs
`c++filt` and `objdump` against it and produces a
fully-attributed `FineGrainedSymbolMap`, plus formatters that turn the
map into text or Markdown reports.

Split into submodules to keep individual files under the 1000-LOC CI
gate:

- `mod.rs` — toolchain invocation (`analyze_elf`,
  `run_objdump_and_attribute`), helpers
  (`derive_cppfilt_path`, `default_map_path`,
  `AnalyzeConfig`), the text-report formatter, and ELF/project
  discovery (`discover_elf_in_project` and friends). Re-exports the
  markdown surface so existing call sites keep resolving. The text report
  prints one row per output section — `BYTES`, `ATTRIBUTED`, `PADDING`,
  `UNATTRIBUTED` and the region — and `markdown.rs` prints the same table,
  so a report that lost a quarter of the image reads as incomplete instead of
  merely short ([#2666](https://github.com/FastLED/fbuild/issues/2666)).
  `image_flash` is the sum of the `SHF_ALLOC` section headers; on ESP32 the
  `.bin` is 100-121 B larger because of its segment headers, checksum and
  SHA-256, on AVR, Teensy, RP2040 and SAMD it is the file exactly.
- `demangle.rs` — batch demangling with `c++filt` or the built-in demangler.
- `elf_image.rs` — one read of the ELF: section table, loaded ranges and
  symbols. `nm` runs only with `--nm`.
- `fixture_tests.rs` — reports of real firmware in `testdata/symbols`.
- `map_input.rs` — reads the linker map and refuses one whose output
  sections differ from the ELF's (#2679).
- `markdown.rs` — `format_markdown_report*`, `MarkdownGraphOptions`,
  `SidecarOptions`, `write_sidecar_dot_files`, plus the internal
  graph-section helpers.
- `literal_pool_tests.rs` — literal-pool and data-pointer edges.
- `alias_tests.rs` — one canonical row per address (#2683); an instruction that names an alias lands its edges on that row (#2672).
- `reference_analysis_tests.rs` — the attribution rules: annotations, mnemonic
  classes, boundary labels and a row's extent (#2673).
- `tests.rs` — the unit tests for everything in the module.

`elf_references.rs` reads absolute method pointers from allocated Itanium
vtables and words of sized data objects that are exactly a function's entry,
including AVR word addresses and ARM Thumb pointers.
`reference_analysis.rs` attributes disassembly by address and name — including
the value an ARM PC-relative literal load reaches, read back from the image —
classifies weak objects from their ELF sections, and records confirmed entry
roots and unexplained retention without guessing linker `KEEP` rules. Rows that
`nm` printed at one address are the same bytes, so their forward and backward
lists are shared and one twin's edge or root explains the other (#2672).
`literal_pool_tests.rs` covers both with a stub image and real ARM firmware.
An annotation is evidence of a reference, and of a call only when the
instruction transfers control: any other annotation names an operand address
and is recorded as a `data_operand` edge, which never makes the target's
caller (#2673). An instruction past the end of the row that owns its address
belongs to the next input section, a zero-sized row at address 0 is a null
pointer, and an address the linker script assigns a boundary label names that
label rather than whichever symbol `objdump` printed there.
