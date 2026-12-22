# UI test

`disallowed.rs` calls `std::env::temp_dir()`, one of the six call paths this
lint bans, and must trigger it. `disallowed.stderr` is its compiletest snapshot.

The sibling `../disallowed.rs` / `../allowed.rs` fixtures cover the
`tempfile::*` call forms, but `dylint_testing::ui::Test::src_base` does not pass
`--extern` for the test crate's dependencies, so those files cannot link
`tempfile` and are exercised by the workspace Dylint pass instead.
(FastLED/fbuild#2539)
