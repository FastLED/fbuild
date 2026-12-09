# `manager/tests/`

Submodules split out of `crates/fbuild-serial/src/manager/tests.rs` to keep each
test file under the 1000-LOC gate.

- `family.rs` — pre-open board-family inference tests (FastLED/fbuild#2083).
- `line_buffer.rs` — UTF-8 chunk assembly and bounded partial-line buffer tests
  for `SharedSerialManager` (FastLED/fbuild#2316).
