# soldr Rust Build Performance

Measured local `soldr` performance for building the Rust `fbuild` CLI and
daemon from this workspace.

## Environment

- Host: Windows, `x86_64-pc-windows-msvc`
- Tool wrapper: `soldr 0.7.4`
- Managed cache: `zccache 1.3.0`
- Rust toolchain: `rustc 1.94.1`
- Command:

```powershell
soldr cargo build --release -p fbuild-cli -p fbuild-daemon
```

The benchmark used temporary target directories under `.cache/` so the normal
workspace `target/` directory was not part of the measurement.

## Results

| Case | Time |
|------|-----:|
| Cold: empty target dir and cleared `soldr` cache | 165.536 s |
| Warm cache: same target dir after `cargo clean`, hot `soldr` cache | 55.898 s |
| No-op rebuild: same target dir, no source changes | 0.787 s |
| Fresh different target dir with hot `soldr` cache | 162.834 s |

## Notes

`soldr` is correctly routing Cargo through its managed `zccache`, but cache
reuse was target-directory sensitive in this local run. Rebuilding the same
target directory after `cargo clean` was about 3x faster than the cold build,
while compiling into a different fresh target directory got effectively no
benefit.

Final cache status after the run reported:

```text
Compilations: 1393 total (216 cached, 849 cold, 311 non-cacheable)
Hit rate:     20.3%
Time saved:   ~9m 21s
Artifacts:    849 (2.5 GB)
```

An initial stale cache-daemon state was observed before the benchmark:
`soldr cargo --version` reported that a daemon PID existed but was not accepting
connections. Running `soldr cargo --version` again started a healthy managed
`zccache` daemon, after which the timed runs completed successfully.

## Workspace Cargo profiles (FastLED/fbuild#2411)

Four profiles in the root `Cargo.toml` are load-bearing for CI wall clock, and
`ci/check_cargo_profiles.py` (a `ci-workflow-drift.yml` gate) pins them:

| Profile | Shape | Who uses it |
|---|---|---|
| `dev` | `opt-level` 0, `debug = "line-tables-only"`, third-party `debug = false` | `pip install`, `uv sync`, local iteration |
| `test` | same as `dev` (aligned in #2411) | `soldr cargo test`, the `linux / Check` lane |
| `release` | `opt-level` 3, `split-debuginfo = "packed"` | every non-`dist` release lane |
| `ci-release` | `inherits = "release"`, `opt-level` 2 (dependencies 1), `lto = false`, `codegen-units` 16, `debug = false`, `strip = "symbols"` | `check-ubuntu.yml:glibc-floor` only |
| `dist` | `inherits = "release"`, `lto = "fat"`, `codegen-units` 1 | `release-auto.yml` only |

Three rules that are easy to undo and expensive to rediscover:

1. **`[profile.test]` must track `[profile.dev]`.** `cargo test` otherwise uses
   Cargo's `debug = 2` default while `dev` is already `line-tables-only`, so
   every test binary diverges in fingerprint from the `cargo build` artifact of
   the same crate and pays the link + disk cost again.
2. **`opt-level = 3` on the hash crates, in `dev` and `test`.** A cold
   daemon/broker start hashes the multi-megabyte binary with BLAKE3 *and*
   SHA-256 (`running-process::DaemonProcess::current_process`); soldr measured
   8.9 s per cold start unoptimized vs 0.14 s optimized (soldr#3138/#3163).
   Cargo merges a named `package.<name>` section over `package."*"`, so the
   override only has to change `opt-level`.
3. **The glibc floor lane needs a *link*, not an optimizer.** The floor is read
   off the dynamic symbol table (`objdump -T`), which `strip = "symbols"` keeps.
   Measured on this host, `soldr build -p fbuild-cli -p fbuild-daemon`:

   | Profile | `fbuild` | `fbuild-daemon` | GLIBC version requirements |
   |---|---:|---:|---|
   | `release` | 207 MB | 189 MB | identical 24-entry set |
   | `ci-release` | 57 MB | 48 MB | identical 24-entry set |

   `ci/check_glibc_floor.py --floor 2.17` reports the same bound and the same
   offending symbols for both (`GLIBC_2.39: pidfd_getpid, pidfd_spawnp` when
   linked against a modern host glibc; the CI lane links a 2.17 sysroot).

## Test runner: `cargo nextest` in the `check` sweeps (FastLED/fbuild#2411, #2504)

`check-ubuntu.yml:check` runs its workspace sweep through `cargo nextest run
--workspace` instead of `cargo test --workspace`. nextest builds the binaries
with the same `cargo test --no-run`, so feature unification is unchanged, and
then runs **one process per test**. Cargo's libtest harness shares one process
per binary, which is why a `std::env::set_var` in one test could leak into a
sibling; nextest removes that class outright. `.config/nextest.toml` therefore
carries no serial test group — the one seam that would need one is a *fixed*
port or shared absolute path, and every `TcpListener::bind` in the workspace
binds `:0` (ephemeral).

Measured on this host (warm build, `--exclude fbuild-python`):

| Runner | Tests | Ignored/skipped | Wall clock |
|---|---:|---:|---:|
| `cargo test --workspace` | 5589 (5577 libtest/integration + 12 doctests) | 130 (126 + 4) | 57.6 s |
| `cargo nextest run --workspace` | 5577 | 126 | 26.4 s |
| `cargo test --workspace --doc` (its own step) | 12 | 4 | 20.4 s |

The two sets are identical: 5589 - 12 doctests = 5577, and 130 - 4 = 126. Three
wiring rules that are easy to undo:

1. **nextest does not run doctests.** The doc-example half of the sweep keeps
   its own `soldr cargo test --workspace --doc` step; dropping it would silently
   delete 12 real gates.
2. **`ci/test_cache_status.py` accepts both runners.** It injects
   `--cargo-message-format=json` for nextest (Cargo's JSON build events are the
   same evidence libtest gave it), reads `FAIL [` / `Summary [… N failed]` /
   `error: test run failed`, and accepts nextest's exit code **100** alongside
   cargo's 101 (`nextest_metadata::NextestExitCode`).
3. **Leave `NEXTEST_TEST_THREADS` (and `CARGO_BUILD_JOBS` / `SOLDR_JOBS`)
   unset.** soldr *measures* the admission from CPU and memory headroom
   (`soldr ci-test --explain-plan` prints the resolved value; 12 on a 128-CPU
   host) and setup-soldr's `ci-tests: true` contract deliberately pins 1. A
   literal `-j` in the workflow defeats the measurement.

#2504 extends the same swap to the other two `check` lanes:
`check-windows.yml:check` and `check-macos.yml:test` both run
`soldr cargo nextest run --workspace` with the identical unset line and their
own doctest step, and `ci/test_fractional_workflows.py` asserts it (the guard's
pre-change fixture -- a libtest workspace sweep -- fails). The `#[ignore]`
hardware steps in `check-windows.yml` (SAMD / Renesas / RP2040 acceptance, the
Windows long-path and archive probes) deliberately stay on `cargo test`: they
are `--ignored` selections, not the sweep, and nextest was never proven for
them. Both lanes are `workflow_call` only, so their execution proof is the
`ci-full` matrix on the merged head.

## `split-debuginfo`: `packed` stays (FastLED/fbuild#2504 item 1)

`[profile.release]` sets `split-debuginfo = "packed"`, so rustc emits the DWARF
as a per-binary sidecar and `template_native_build.yml` attaches it to the
GitHub release (`debug-<target>`); `[profile.dist]` inherits the setting.
forge-ci/soldr#3038 measured `packed` duplicating std and C-crate DWARF on Linux
(73.8 MiB vs 21.3 MiB) and moved to `split-debuginfo = "off"` plus a post-link
`objcopy --only-keep-debug` / `strip --strip-debug` / `objcopy
--add-gnu-debuglink` chain. Measured on this host (128 cores, `soldr`, both
binaries, one warm dependency graph), the same swap **loses** for fbuild:

| Arm | binary as built | shipped (after `strip --strip-debug`) | debug sidecar | link wall clock |
|---|---:|---:|---:|---:|
| `packed` -- `fbuild` | 209.78 MiB | 76.92 MiB | 129.85 MiB `.dwp` | 28.1 s (both) |
| `packed` -- `fbuild-daemon` | 190.85 MiB | 66.91 MiB | 119.75 MiB `.dwp` | -- |
| `off` + chain -- `fbuild` | 350.25 MiB | **76.92 MiB** | 285.33 MiB `.debug` | 27.2 s + 1.1 s chain |
| `off` + chain -- `fbuild-daemon` | 319.91 MiB | **66.91 MiB** | 263.90 MiB `.debug` | -- |

The shipped bytes are **identical to the byte** because the workflow already
runs `strip --strip-debug` on every staged binary before packaging (the
"Strip DWARF from every shipped native binary" block), so `off` buys nothing
for the download; it only grows the attached sidecar 2.2x (549 vs 250 MiB) and
adds the chain. The 0.9 s link delta is inside the noise of a 28 s link.

Reproducing commands (arm B first needs `split-debuginfo = "off"` in
`[profile.release]`); `SOLDR_CACHE_DIR` at an empty dir and `ZCCACHE_DISABLE=1`
are both required -- otherwise soldr's own artifact cache restores the binaries
in ~1 s and hides the link entirely:

```bash
# remove the cached link outputs so cargo actually relinks
rm -f target/release/deps/fbuild-* target/release/deps/fbuild_daemon-* \
      target/release/fbuild target/release/fbuild-daemon target/release/*.dwp
SOLDR_CACHE_DIR=/tmp/emptysoldrcache ZCCACHE_DISABLE=1 \
  soldr cargo build --release -p fbuild-cli -p fbuild-daemon
strip --strip-debug target/release/fbuild target/release/fbuild-daemon
# arm B only: the sidecar the release workflow would ship instead of the .dwp
objcopy --only-keep-debug target/release/fbuild target/release/fbuild.debug
strip --strip-debug target/release/fbuild
objcopy --add-gnu-debuglink=target/release/fbuild.debug target/release/fbuild
```

`ci/check_cargo_profiles.py` pins the outcome: `[profile.release]` must keep
`split-debuginfo = "packed"` and no other shipping profile may override it, so
this measurement is not silently redone as a "win".
