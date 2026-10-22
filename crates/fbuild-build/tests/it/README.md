# fbuild-build integration tests

All integration tests for `fbuild-build` compile into this single `it` binary; each
`*.rs` here is a module listed in `main.rs`. Add new integration tests
as a module here, not as a new top-level `tests/*.rs` file: every top-level
file is a separate binary that re-links the crate's whole dependency graph
(zackees/ci.yml RUST-005).

`renesas_acceptance` builds UNO R4 firmware using `String` and `IPAddress`
and verifies that the supported default core supplied both source files.
Run with `soldr cargo test -p fbuild-build --test it renesas_acceptance:: -- --ignored`.
