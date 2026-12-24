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

## Fixtures added for FastLED/fbuild#2539

Six more path-scoped lints now carry a judged UI fixture at
`crates/lint_probe/src/disallowed.rs` (each one a single-lint diagnostic, no
sibling suppressions needed): `ban_raw_subprocess`,
`ban_raw_path_prefix_compare`, `ban_env_var_set_after_import`,
`ban_deploy_tool_direct_invocation`, `ban_file_based_locks` and
`require_oncelock_install_before_use`. That takes the firing-proof count from
11 to 17 of 27 modules.

### A `DefId` path is not the path an author writes

`require_oncelock_install_before_use` shipped with exact-length path matching
and was **dead**: `std` nests the public item behind an internal grouping
module, so `OnceLock::set` reports a five-segment path with `once_lock`
inserted, the comparison never matched, and the lint was green everywhere while
`.set(...)` sites went unflagged. Five real `.set(...)` install sites existed
at the time (two in `fbuild-core` -- the APE default cache root and the
containment originator -- one in `fbuild-build-engine`, and two on the Windows
path) -- all converted to `get_or_init` so the gate is live and `soldr lint
rust --host-only --check` is clean.

Any lint that matches a resolved `DefId` path must therefore tolerate the
grouping module: match the expected segments as an **ordered subsequence** of the
real path, anchored on equal last segments (see `path_ends_with` in
`require_oncelock_install_before_use`). An exact-length comparison is the shape
that goes silently dead.

### What still has no firing snapshot

Ten of 27 modules have neither a judged fixture nor a live proof:

- `ban_bare_reqwest`, `ban_direct_serialport`, `ban_runtime_new_outside_main`,
  `ban_tokio_fs_direct_import`, `ban_tokio_mpsc_direct_import`,
  `cli_no_build_deploy_direct_use` -- the detection keys on the *first* segment
  of the `DefId` path (`reqwest`, `serialport`, `tokio`, `fbuild_build`), which
  `compiletest` cannot reproduce: it passes no `--extern`, so a fixture cannot
  link those crates. These need a workspace-pass proof (a violating line at a
  real `crates/*/src/` path, `soldr lint rust --host-only --check` red, then
  removed), not a fixture.
- `require_multi_thread_flavor_when_spawning` -- keyed on `tokio::spawn`, same
  `--extern` limit; covered by an inline unit test over its attribute-path
  policy only.
- `ban_print_in_production`, `ban_std_sync_mutex_in_async`,
  `ban_std_thread_sleep` -- dead on `nightly-2026-11-13` (see the #2539
  receipt): reviving them flags 62 + 93 existing call sites, so their deadness
  is load-bearing until the Phase-2 bridge migration lands.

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
