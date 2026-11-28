# containment_harness roles

Role implementations `containment_harness.rs` includes by `#[path]`. Kept in a
directory without a `main.rs` so Cargo does not auto-discover them as binaries.

- `spawn_helper.rs` — `helper-parent` and `helper-run` roles exercising the
  Linux spawn helper (FastLED/fbuild#2209).
