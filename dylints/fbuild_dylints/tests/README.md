# `tests/`

`ui.rs` drives `dylint_testing::ui_test` over each `ui/<lint>/` fixture
directory against the consolidated `fbuild_dylints` library.

## Fixture convention

- `disallowed.rs` is a judged fixture: it must trigger its lint and therefore
  must have a sibling `disallowed.stderr` snapshot. An *empty or missing*
  snapshot makes compiletest expect no output, so the case cannot fail -- it
  proves nothing. `ci/test_crate_guard_parity.py` rejects that shape
  (`test_every_judged_ui_fixture_asserts_a_diagnostic`).
- `allowed.rs` is a negative control: it must stay diagnostic-free, so it has
  no snapshot.
- A path-scoped lint's fixture has to live at the path the lint scopes to, so
  such a case points at a nested `crates/<crate>/src/` directory under
  `ui/<lint>/` (`Test::src_base` takes the directory, not the file).
- `dylint_testing` passes no `--extern`, so a lint that matches a third-party
  crate's items (`reqwest`, `serialport`, `tokio::fs`, ...) cannot be proven
  here; those carry an inline `#[test]` on the detection predicate instead.

## A silent case is the failure mode this directory exists to catch

`FastLED/fbuild#2539`: `soldr lint rust --check` only proves the library
compiles and loads. A lint whose pattern silently stops matching stays green
everywhere, so every lint needs a fixture that fails *before* the detection is
trusted and passes after.
