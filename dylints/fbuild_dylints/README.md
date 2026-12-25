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

`dylint_testing` passes no `--extern`, so `tests/ui.rs` supplies them itself for
`reqwest`, `serialport`, `tempfile` and `tokio` (`EXTERN_CRATES`, dev-dependencies of this
crate). To let a fixture name another crate, add it to both. Link the real
crate, not a stub: a stub only proves that the lint matches the path its author
guessed. `cli_no_build_deploy_direct_use` is the one exception, because it
matches on nothing but the crate name.

## Fixtures added for FastLED/fbuild#2539

Six more path-scoped lints now carry a judged UI fixture at
`crates/lint_probe/src/disallowed.rs` (each one a single-lint diagnostic, no
sibling suppressions needed): `ban_raw_subprocess`,
`ban_raw_path_prefix_compare`, `ban_env_var_set_after_import`,
`ban_deploy_tool_direct_invocation`, `ban_file_based_locks` and
`require_oncelock_install_before_use`. That takes the firing-proof count from
11 to 17 of 27 modules.

### A `DefId` path is not the path an author writes

A `DefId` path names the module an item is *defined* in. `OnceLock::set` reports
`std::sync::once_lock::OnceLock::set`, and `reqwest::Client::new` reports
`reqwest::async_impl::client::Client::new`. Comparing it segment for segment
with the public path never matches and fails nothing. That had silently disarmed
`require_oncelock_install_before_use`, four of the six constructors in
`ban_bare_reqwest`, and all of `ban_runtime_new_outside_main`,
`ban_std_sync_mutex_in_async` and `ban_std_thread_sleep`. Match through
`src/paths.rs::def_path_names`, which skips defining modules but never types.

Spans have the same kind of trap. The call `println!` expands to has a span in
std's `macros.rs`, so a lint scoped by file path must judge
`expr.span.source_callsite()`.

Grouped imports are a third: `use tokio::{fs::File, time}` is one HIR item
whose nested trees hold relative prefixes, so `ban_tokio_fs_direct_import` and
`ban_tokio_mpsc_direct_import` saw only `tokio`. Use `src/paths.rs::imports_of`.

### What still has no firing snapshot

One of 27 modules is dead on `nightly-2026-11-13` (FastLED/fbuild#2539).
`require_multi_thread_flavor_when_spawning` looks for `#[tokio::test]`, which
macro expansion consumes before a late pass can see it. Its inline unit test
covers only the attribute-path policy.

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
