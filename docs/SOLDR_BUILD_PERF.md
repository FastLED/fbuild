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
| `ci-release` | `inherits = "release"`, `opt-level` 1, `lto = false`, `codegen-units` 16, `debug = false`, `strip = "symbols"` | `check-ubuntu.yml:glibc-floor` only |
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
