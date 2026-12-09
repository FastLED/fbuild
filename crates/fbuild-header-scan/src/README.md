# fbuild-header-scan sources

- `lib.rs` — public re-exports and `SCANNER_VERSION`.
- `scanner.rs` — line-oriented tokenizer that extracts `#include` directives and shared lexical helpers.
- `active.rs` — lexical-state-aware active-branch preprocessor filter and `#if` condition evaluator.
- `scanner_tests.rs` — unit tests for `scanner.rs` and `active.rs`.
- `walker.rs` — BFS over the include graph with quoted-first resolution.
