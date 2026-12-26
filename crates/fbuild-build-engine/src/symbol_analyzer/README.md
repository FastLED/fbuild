# symbol_analyzer

Driver around `fbuild_core::symbol_analysis` that reads an ELF, runs
`c++filt` and `objdump` against it and produces a
fully-attributed `FineGrainedSymbolMap`, plus formatters that turn the
map into text or Markdown reports.

Split into submodules to keep individual files under the 1000-LOC CI
gate:

- `mod.rs` — toolchain invocation (`analyze_elf`,
  `run_objdump_and_attribute`), helpers
  (`default_map_path`, `demangle_batch`,
  `AnalyzeConfig`) and the text-report formatter. Re-exports the
  markdown surface so existing call sites keep resolving.
- `elf_image.rs` — one read of the ELF: section table, loaded ranges and
  symbols. `nm` runs only with `--nm`.
- `fixture_tests.rs` — reports of real firmware in `testdata/symbols`.
- `map_input.rs` — reads the linker map and refuses one whose output
  sections differ from the ELF's (#2679).
- `project.rs` — the ELF of a project directory and the environment an ELF
  belongs to, from `build_info.json` (#2660).
- `linked.rs` — `analyze_linked_elf`, the report of `fbuild build --symbol-analysis`
  (#2671), and `linked_symbol_names`.
- `markdown.rs` — `format_markdown_report*`, `MarkdownGraphOptions`,
  `SidecarOptions`, `write_sidecar_dot_files`, plus the internal
  graph-section helpers.
- `tests.rs` — the unit tests for everything in the module.

`elf_references.rs` reads absolute method pointers from allocated Itanium
vtables, including AVR word addresses and ARM Thumb pointers.
`reference_analysis.rs` attributes disassembly by address and name, classifies
weak objects from their ELF sections, and records confirmed entry roots and
unexplained retention without guessing linker `KEEP` rules.
