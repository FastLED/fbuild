# `fbuild_dylints`

The one custom Dylint library for fbuild (FastLED/fbuild#2414). It replaces 27
single-lint crates: each lint is now a module under `src/<lint>/`, so Dylint
builds and links the `rustc_private` dependency closure once and a single
`cargo test` loop covers every lint. Lint names, allowlists, and UI fixtures
are unchanged.

## Proof that each lint fires

`soldr lint rust --check` only proves the library compiles and loads, so a lint
whose detection logic stops matching is green everywhere (registration present,
pattern broken). Every lint module therefore carries either a compiletest UI
fixture with a `.stderr` snapshot under `ui/<lint>/` or an inline `#[test]` in
its `mod.rs`; `ci/test_crate_guard_parity.py` (`LintCoverageTests`,
FastLED/fbuild#2539) fails when a module has neither, and when a snapshot exists
that no `UI_CASES` entry in `tests/ui.rs` runs.

A path-scoped lint's fixture must live at the path that lint scopes to, so
those cases point `src_base` at a nested `crates/lint_probe/src` directory.

Regenerating a snapshot:

    cd dylints/fbuild_dylints
    DYLINT_DRIVER_PATH=~/.soldr/dylint/drivers \
        soldr cargo test --manifest-path Cargo.toml --test ui

**`DYLINT_DRIVER_PATH` must name the drivers *root*** (the directory holding
`nightly-*/dylint-driver`), not the toolchain subdirectory: `dylint_testing`
appends the toolchain name itself, and a wrong value makes it try to build
`dylint_driver` from source, which soldr refuses (binary-or-exit).

`compiletest` does not pass `--extern` for the test crate's dependencies, so a
fixture cannot link an external crate; `ui/ban_unrooted_tempdir/` therefore
snapshots only the `std::env::temp_dir` call form, and
`require_multi_thread_flavor_when_spawning` is covered by an inline unit test
over its attribute-path policy rather than a `#[tokio::test]` fixture.

## Local cost of the consolidated library

FastLED/fbuild#2414 compared the 27 per-lint crates against this library on CI
(820 s -> 193 s for a `dylints/**`-changing PR) but never took a local pair.
Measured 2026-12-24 on a 128-core Linux host at `loadavg` 5.7-6.4, worktree at
trunk `617e6462`, `DYLINT_DRIVER_PATH=~/.soldr/dylint/drivers`:

| run | wall | zccache |
| --- | --- | --- |
| truly cold: empty `SOLDR_CACHE_DIR`, empty `target/` | **21 s** | 148 MISS |
| cold `target/` (rm -rf), shared soldr cache warm | 8-12 s | served |
| warm (second run) | 2-3 s | served |

Every row runs the whole crate in one loop: `47 passed` unit tests plus the 9
`ui` compiletest cases, `0 failed`. `soldr dylint prepare` is a no-op (0 s) once
the driver for `nightly-2026-11-13` is installed -- it is the step that *builds*
the driver/library when it is not.

Two harness traps the numbers exposed:

* `soldr cargo test --manifest-path Cargo.toml` also builds the `ui` harness,
  which needs `DYLINT_DRIVER_PATH`; without it the run dies after ~25 s in
  `failed to run custom build command for dylint_driver v6.6.0`. Export the
  variable (as above) for *any* crate-level `cargo test`, not just `--test ui`.
* `--manifest-path` is resolved against the caller's cwd, so the README recipe
  only works from inside `dylints/fbuild_dylints`; from the repository root pass
  `--manifest-path dylints/fbuild_dylints/Cargo.toml`.
