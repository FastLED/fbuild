# Development

This document covers the developer workflow: testing, troubleshooting, and local setup. For architecture, see [architecture/overview.md](architecture/overview.md). For why the project exists, see [WHY.md](WHY.md).

## Testing

fbuild includes comprehensive integration tests. The Rust workspace uses `cargo test` via `soldr`, enforced by repo hooks.

```bash
# Run unit tests only
bash test

# Run unit + stress + integration tests
bash test --full

# Run a specific test in a specific crate
bash test -p <crate> -- <test_name>
```

For the legacy Python test suite (used only for CI parity checks against the Python fbuild reference):

```bash
# Run all tests
pytest tests/

# Run integration tests only
pytest tests/integration/

# Run with verbose output
pytest -v tests/integration/
```

**Test Coverage**:
- Full build success path
- Incremental builds
- Clean builds
- Firmware size validation
- HEX format validation
- Error handling (missing config, syntax errors, etc.)

### Optional review for incremental build regressions

The author of [FastLED PR #5555](https://github.com/FastLED/FastLED/pull/5555)
credits [SLOP](https://github.com/slopfirst/SLOP/tree/ef22719be384b8b228f568d445b814f551382d6a)
and reports a host reproduction alongside a Quint model. Borrow the independent
review step for fbuild. Neither a model nor a host test measures board behavior.

1. State the invariant. After a header edit, an incremental build should expose
   the same changed value as a clean build with the same inputs and toolchain.
2. Check earlier reports and isolate the decision. For example, the
   [depfile fixture](../crates/fbuild-library/src/library/library_compiler_depfile_tests.rs)
   checks whether editing a header under a path with spaces triggers a rebuild.
   Run `bash test -p fbuild-library -- object_needs_rebuild_reads_a_space_containing_depfile`.
   This tests the decision alone. To check the firmware, change a constant
   used in an exported data table and compare its entry in both builds.
3. Record the base SHA, inputs and failing command, then repeat with the fix
   and record the passing SHA and output. Ask another reviewer to challenge
   the explanation with an unchanged header as a control. Record any gaps.

Defer SLOP installation, proof, flashing and CI integration. If sequences of
edits repeatedly escape fixtures, compare [Proptest](https://github.com/proptest-rs/proptest)
with standalone [Quint](https://github.com/quint-co/quint) on known cases.
Track reproducible failures, false alarms and review time before adopting either.

## Troubleshooting

### Build fails with "platformio.ini not found"

Make sure you're in the project directory or use `-d`:
```bash
fbuild build -d /path/to/project
```

### Build fails with checksum mismatch

Clear cache and rebuild:
```bash
rm -rf .fbuild/cache/
fbuild build
```

### Compiler errors in sketch

Check the error message for line numbers:
```
Error: src/main.ino:5:1: error: expected ';' before '}' token
```

Common issues:
- Missing semicolon
- Missing closing brace
- Undefined function (missing #include or prototype)

### Slow builds

- First build with downloads: 15-30s (expected)
- Cached builds: 2-5s (expected)
- Incremental: <1s (expected)

If slower, check:
- Network speed (for downloads)
- Disk speed (SSD recommended)
- Use `--verbose` to see what's slow

See [architecture/overview.md](architecture/overview.md) for additional architecture-level troubleshooting.

### `clangd --check` parity harness (FastLED/fbuild#1076)

CI cannot launch Zed to exercise the `fbuild ide` experience end-to-end (Zed
requires a DX11-capable GPU on Windows and a display everywhere else), so the
IDE-integration acceptance test is a headless proxy: generate the
IDE-flavored `compile_commands.json` for a representative project (the same
raw-`.ino` + `-include <prelude>` entries `fbuild clangd-config` / `fbuild
ide` emit — see `crates/fbuild-build-engine/src/compile_database/clang.rs`
→ `swap_ino_entries_for_raw`), then run `clangd --check=<sketch.ino>`
headlessly and assert no unexpected error-severity diagnostics. A clean
check here is definitionally a clean check of what the real build compiles,
since the raw-`.ino` entry carries the same flags the generated `.ino.cpp`
entry would have carried.

The harness lives at
`crates/fbuild-build/tests/it/clangd_check_parity.rs` and is `#[ignore]`d
(needs a real AVR toolchain — commonly already cached from other AVR tests
— and `clangd` on `PATH`, which fbuild does not manage/download itself; Zed
manages its own clangd, so fbuild deliberately doesn't duplicate that).

To run it locally:

1. Install `clangd` — via Zed (bundles its own, but doesn't put it on
   `PATH`), `winget install LLVM.LLVM` (Windows), `apt install clangd`
   (Debian/Ubuntu), or `brew install llvm` (macOS), and make sure the
   binary is discoverable on `PATH` (`clangd --version`).
2. Run the ignored test by name:

   ```bash
   soldr cargo test -p fbuild-build --test it clangd_check_parity:: -- --ignored --nocapture
   ```

If `clangd` isn't found on `PATH`, the test prints a `SKIP:` message and
passes trivially rather than failing — this is a real skip, not a silent
false-positive, so check the printed message when validating the harness
itself. The test writes only into a temp build directory plus
`tests/platform/uno/compile_commands.json` (gitignored), matching what a
normal `fbuild build -t compiledb` against that project already does.

## Development setup

To develop fbuild, run `. ./activate.sh`

### Windows

This environment requires you to use `git-bash`.

### Toolchain

- MSRV: 1.98.1 | Edition: 2021
- Toolchain: 1.98.1 pinned in `rust-toolchain.toml` (clippy + rustfmt)
- CI: Linux, macOS, Windows. All warnings denied. Linux lanes use
  `CARGO_BUILD_WARNINGS=deny`, not `RUSTFLAGS="-D warnings"`: `RUSTFLAGS` reaches
  dependencies too and changes their zccache keys, so a lane would share no
  third-party crates with repositories that build without it

### Linting

Use `soldr` directly through the repo-local uv environment (bare `cargo` / `rustc` and `uv run cargo` shims are blocked by hook):

```bash
soldr cargo check --workspace --all-targets
soldr cargo clippy --workspace --all-targets -- -D warnings
soldr cargo fmt --all
```

The legacy Python linters (`./lint.sh` with `pylint`, `flake8`, `mypy`) remain for any Python utility code under `ci/`.

### Distribution

Releases ship through the **Autonomous Release** GitHub Action (`.github/workflows/release-auto.yml`): per-platform native binaries are built on GitHub runners, assembled into wheels by `ci/publish.py`, and uploaded to PyPI via trusted publishing (OIDC). No Python in the runtime hot path.

To cut a release:

1. Bump `[workspace.package].version` in `Cargo.toml` and `[project].version` in `pyproject.toml` (the workflow refuses to build if the two differ).
2. Push the bump commit to `main`. **Do not push a tag** — the action only triggers when the tag for the candidate version is *absent*; it creates the tag itself after a successful upload.

The full release flow + recovery for stalled / failed releases is documented in [`RELEASING.md`](RELEASING.md).

### Python / PyO3 extension

The `fbuild` Python package wraps a Rust PyO3 extension built from `crates/fbuild-python`. The compiled binary (`python/fbuild/_native.{pyd,abi3.so,so,dylib}`) is **not** checked into the repo — it must be rebuilt whenever `crates/fbuild-python/src/lib.rs` changes, otherwise tests that import `fbuild._native` fail with `ModuleNotFoundError` or `AttributeError`.

```bash
# Build the extension and copy it into the Python package
soldr cargo build --release -p fbuild-python --features extension-module

# Windows
cp target/release/_native.dll python/fbuild/_native.pyd
# Linux
cp target/release/lib_native.so python/fbuild/_native.abi3.so
# macOS
cp target/release/lib_native.dylib python/fbuild/_native.abi3.so
```

See [`../python/README.md`](../python/README.md) for more detail. PyPI wheels are assembled by the Autonomous Release GitHub Action via `ci/publish.py` using per-target binaries the action builds itself — the local extension build only affects in-tree Python tests and scripts.

### Hooks (enforced automatically)

See the root [CLAUDE.md](../CLAUDE.md) for the full list of PreToolUse / PostToolUse / Stop hooks under `ci/hooks/`.

## CI: per-board build triggers

The 79 `build-<board>.yml` workflows under `.github/workflows/` are **path-filtered** — a board only builds on `push` / `pull_request` when one of these paths changed (see FastLED/fbuild#835):

- The board's own test sketch: `tests/platform/<board>/**`
- The board's family code: e.g. all LPC boards trigger on `crates/fbuild-build/src/nxplpc/**` and `crates/fbuild-build/src/generic_arm/**`
- Any **common code** listed in `ci/ci_common_paths.txt` (touches `compiler.rs`, the `pipeline/` module, any of the always-needed crates like `fbuild-cli` / `fbuild-daemon` / `fbuild-core`, `Cargo.lock`, `rust-toolchain.toml`, etc. — broad on purpose: bias is toward catching regressions)
- The workflow file itself + `template_build.yml` + the renderer + the SOT files

A `nightly-platforms.yml` workflow runs **all** per-board builds once a day (`cron: '0 9 * * *'` UTC — ~1am PST winter / 2am PDT summer). It is gated by a `guard` job that exits cleanly when no commits landed in the last 24h, so quiet days cost nothing.

### Source of truth

Both the per-board `on:` blocks and the nightly fan-out are **rendered** from two files — never edit the workflow `on:` blocks by hand:

| File | Purpose |
|---|---|
| `ci/board_families.json` | Per-board metadata + family → crate-path mapping |
| `ci/ci_common_paths.txt` | Paths whose changes force-run every board |
| `ci/render_workflows.py` | Renderer (writes the `on:` blocks + `nightly-platforms.yml`) |

To add a new board / change a family / broaden the common-path list:

```bash
# edit ci/board_families.json and/or ci/ci_common_paths.txt
uv run --no-project python ci/render_workflows.py
git add -p .github/workflows ci/
```

A board entry marked `"matrix_only": true` has no `build-<board>.yml` of its own: its `workflow` value is only a unique id (no `.yml`). It is built by the `ci-full` matrix and by the path-selected PR boards, but the nightly dispatcher skips it and it has no README badge. Use it to give a board CI coverage without adding a workflow file (the Portenta C33, FastLED/fbuild#2131).

The `ci-workflow-drift.yml` workflow runs `render_workflows.py --check` on every PR and fails if a committed workflow does not match the SOT.

### Forcing a build

- **One board, one-off:** trigger `workflow_dispatch` on `build-<board>.yml` from the Actions tab.
- **All boards, manual:** trigger `workflow_dispatch` on `nightly-platforms.yml` with `force: true` to bypass the 24h commit guard.
- **All boards, automatic on a PR:** touch any path in `ci/ci_common_paths.txt` (e.g. `crates/fbuild-cli/**`) — the common-path safety net fires every board.

## See also

- [../CLAUDE.md](../CLAUDE.md) — project rules and essential commands
- [../crates/CLAUDE.md](../crates/CLAUDE.md) — crate dependency graph and boundaries
- [architecture/overview.md](architecture/overview.md) — system architecture
- [DESIGN_DECISIONS.md](DESIGN_DECISIONS.md) — ADR-style decisions
