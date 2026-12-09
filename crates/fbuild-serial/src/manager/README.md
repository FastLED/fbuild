# `manager/`

Sibling-directory submodules for `manager.rs` (the `SharedSerialManager`
implementation), kept modular so files stay under the 1000-LOC gate
(see `.github/workflows/loc-gate.yml`):

- `line_buffer.rs` — bounded UTF-8-preserving byte line decoder used by the
  background serial reader (FastLED/fbuild#2316).
- `tests.rs` and `tests/` — unit tests for `SharedSerialManager`.

When growing this module, prefer cohesive per-domain submodules
(`session.rs`, `readers.rs`, `preemption.rs`, …) over letting the
parent file balloon over the limit. The split convention is
documented in the root `CLAUDE.md`.
