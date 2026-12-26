# symbol_analyzer

Driver around `fbuild_core::symbol_analysis` that runs the cross
toolchain (`nm`, `c++filt`, `objdump`) against an ELF and produces a
fully-attributed `FineGrainedSymbolMap`, plus formatters that turn the
map into text or Markdown reports.

Split into submodules to keep individual files under the 1000-LOC CI
gate:

- `mod.rs` — toolchain invocation (`analyze_elf`,
  `run_objdump_and_attribute`), helpers (`read_pt_load_regions`,
  `derive_cppfilt_path`, `default_map_path`, `demangle_batch`,
  `AnalyzeConfig`), the text-report formatter, and ELF/project
  discovery (`discover_elf_in_project` and friends). Re-exports the
  markdown surface so existing call sites keep resolving.
- `map_input.rs` — reads the linker map and refuses one whose output
  sections differ from the ELF's (#2679).
- `markdown.rs` — `format_markdown_report*`, `MarkdownGraphOptions`,
  `SidecarOptions`, `write_sidecar_dot_files`, plus the internal
  graph-section helpers.
- `tests.rs` — the unit tests for everything in the module.

`elf_references.rs` reads absolute method pointers from allocated Itanium
vtables, including AVR word addresses and ARM Thumb pointers.
It also reads function pointers from other sized objects, except on AVR and
except for addresses below 64 KiB, which could be plain numbers.
`reference_analysis.rs` attributes disassembly by address and name, classifies
weak objects from their ELF sections, and records unexplained retention. Code
without a sized symbol is a source too, named by its label or, behind a
function, as `name+0xN`.
`retention_roots.rs` finds the roots: the entry point, vector tables and the
function arrays run before `main`. Linker `KEEP` rules are not covered: neither
the ELF nor the map records them.
`disassembly_tests.rs` holds its per-architecture objdump fixtures.
