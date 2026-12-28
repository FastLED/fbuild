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
  markdown surface so existing call sites keep resolving.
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
- `alias_tests.rs` — rows `nm` printed at one address share their edges (#2672).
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
