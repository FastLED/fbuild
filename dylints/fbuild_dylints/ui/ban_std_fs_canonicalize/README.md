# UI test

`crates/lint_probe/src/disallowed.rs` is a minimal production-scope program
(the lint only judges `crates/<crate>/src/` files, hence the nested directory)
that must trigger this lint. The adjacent `disallowed.stderr` is its
compiletest snapshot (FastLED/fbuild#2539).
