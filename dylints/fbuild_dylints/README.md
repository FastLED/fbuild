# `fbuild_dylints`

The one custom Dylint library for fbuild (FastLED/fbuild#2414). It replaces 27
single-lint crates: each lint is now a module under `src/<lint>/`, so Dylint
builds and links the `rustc_private` dependency closure once and a single
`cargo test` loop covers every lint. Lint names, allowlists, and UI fixtures
are unchanged.
