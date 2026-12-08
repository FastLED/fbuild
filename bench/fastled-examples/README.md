# bench/fastled-examples

Warm-cache library-selection benchmark across a curated FastLED examples
matrix. This is the AC#5 / P-01 measurement for
[`FastLED/fbuild#205`](https://github.com/FastLED/fbuild/issues/205).

## What it measures

For each example sketch under `$FASTLED_DIR/examples/`, runs the
`fbuild_library_select::cache::resolve_cached` resolver twice against a
fresh `FileKvStore`:

- **Cold** — empty cache. Wall-clock includes the scanner walk over the
  FastLED `src/` tree (~1000 files), the 2-pass LDF reconciliation, and
  the cache write. This dominates total time.
- **Warm** — cache pre-populated, measured `--warm-samples` times
  (default 5). Wall-clock includes the cache-key compute (sorted
  seed/header content hashing, bounded by `cache_key` itself) and the
  bincode decode of the cached `Selection`. Every call asserts
  `from_cache = true` so silent re-misses surface immediately. The row
  reports the **median** of the samples plus their spread (`warm max`).

The framework library set is a synthetic Teensyduino-class stub built
via `MiniFramework`. The bench measures resolver throughput, not the
correctness of which libraries get selected — that is the acceptance-test
layer (`crates/fbuild-build/tests/it/teensylc_acceptance.rs`).

## Running

`FASTLED_DIR` is required — there is no implicit default, since the
correct path is host-dependent (CI uses `external/fastled` from the
workflow checkout, developers use whatever convention they like) and a
silent fallback would mask configuration mistakes.

```bash
FASTLED_DIR=/path/to/fastled \
  soldr cargo run --release -p fbuild-bench-fastled-examples --bin bench-fastled-examples

# Emit a JSON report alongside stdout
FASTLED_DIR=/path/to/fastled \
  soldr cargo run --release -p fbuild-bench-fastled-examples --bin bench-fastled-examples \
  -- --json bench/fastled-examples/report.json

# Enforce AC#5 (≤ 50 ms median warm per example). Exits 1 on breach.
FASTLED_DIR=/path/to/fastled \
  soldr cargo run --release -p fbuild-bench-fastled-examples --bin bench-fastled-examples \
  -- --max-warm-ms 50

# Take more warm samples per example (default 5) for a noisier host.
FASTLED_DIR=/path/to/fastled \
  soldr cargo run --release -p fbuild-bench-fastled-examples --bin bench-fastled-examples \
  -- --max-warm-ms 50 --warm-samples 9
```

The crate carries two binaries (`bench-fastled-examples` and
`bench-build-comparison`), so `--bin bench-fastled-examples` is required:
without it cargo refuses with `could not determine which binary to run`.

If any example fails to measure (missing sketch, cache error, warm
miss) the binary exits non-zero rather than skipping the row. CI must
treat a partial matrix as a failure, not a pass.

## AC#5 enforcement

`--max-warm-ms <f64>` is the CI gate for AC#5. When provided, the
binary prints the full results table, then exits 1 if any example's
**median** warm timing exceeds the threshold; the error message lists
every breach with both its median and its worst sample.

The median (over `--warm-samples`, default 5) is what keeps the gate
honest on a shared host. With a single sample, 2 of 8 consecutive runs
on 2026-12-07 breached while every example's steady band sat at
36-45 ms: Chromancer hit 50.69 ms while a sibling `nix eval` held four
cores, and Blink hit 58.89 ms on the first run after a load spike. A
real resolver regression lifts every sample, so the median still
breaches; one scheduling hiccup no longer does. The threshold is also echoed in the report header (`- Warm
threshold: 50.00 ms`) and recorded under the top-level `max_warm_ms`
key in the JSON report, with the breach list under `breaches`.

The `fastled-examples` job in `.github/workflows/bench-205.yml` passes
`--max-warm-ms 50`. Headroom over that gate is **host- and file-cache
dependent, not 25×**: measured warm timings are ~11 ms on the 2026-05
Windows capture and 31-41 ms on a 16-core NixOS host (2026-11-01
re-capture, see below), i.e. 1.2-4.5× headroom. Treat a warm number near
50 ms as a possible host-load or resolver regression, not as noise, and
compare against a same-day run instead of the archived tables. The job
runs on every PR whose changes touch
`crates/fbuild-library-select/**`, `crates/fbuild-header-scan/**`,
`bench/fastled-examples/**`, the shared `MiniFramework` fixture, or
the workflow itself — gating those PRs on the resolver staying within
the AC#5 envelope.

## Sample numbers

Captured 2026-05-10 on Windows / Ryzen workstation, FastLED `main`,
release build:

| example       | cold (ms) | warm (ms) | speedup |
|---------------|----------:|----------:|--------:|
| Blink         |    923.58 |     11.36 |   81.3x |
| Pacifica      |    915.98 |     12.64 |   72.4x |
| Animartrix    |    970.14 |     11.76 |   82.5x |
| Audio         |    830.51 |     11.74 |   70.7x |
| BlurBenchmark |    827.46 |     10.48 |   79.0x |
| Chromancer    |    844.13 |     10.89 |   77.5x |

The warm path clears AC#5 (≤ 50 ms) at ~11 ms per example on that
Windows workstation. The ~75x speedup reflects the cost asymmetry between
walking the FastLED `src/` tree (~1000 files) and a `FileKvStore`
get + bincode decode of a serialized `Selection`.

Captured 2026-11-01 on NixOS / 16-core x86_64, `soldr cargo run
--release`, same `EXAMPLES` set, two consecutive runs at host load
2-15 (16 cores). The speedup column collapses because the cold path is
much faster here (~10x faster than the 2026-05 Windows numbers):

| example       | cold (ms) | warm (ms) | speedup |
|---------------|----------:|----------:|--------:|
| Blink         |     80-94 |     32-39 |   2.1x  |
| Pacifica      |     76-79 |     33-34 |   2.2x  |
| Animartrix    |     91-91 |     36-41 |   2.2x  |
| Audio         |     78-79 |     32-33 |   2.4x  |
| BlurBenchmark |     75-77 |     31-33 |   2.3x  |
| Chromancer    |     80-82 |     33-34 |   2.4x  |

Every row reported `hit=yes` and both runs exited 0 under
`--max-warm-ms 50`. Warm spread across the two runs (31.2-40.9 ms) tracks
host load, so a bare warm number is only meaningful beside the load it
was taken at.

Captured 2026-11-11 on the same NixOS / 16-core host at `origin/main`
`a4004365`, two consecutive runs of the `--max-warm-ms 50` command
above, host load 9.9-13.3/16:

| example       | cold (ms) | warm (ms) | speedup |
|---------------|----------:|----------:|--------:|
| Blink         |     96-131 |     37-39 |   2.5-3.5x |
| Pacifica      |        86  |     36-37 |   2.3-2.4x |
| Animartrix    |    102-112 |     42-43 |   2.4-2.7x |
| Audio         |     87-105 |     38-43 |   2.0-2.8x |
| BlurBenchmark |     92-95  |     35-40 |   2.4-2.7x |
| Chromancer    |     89-99  |     39-45 |   2.2-2.3x |

Every row reported `hit=yes` and both runs exited 0 under
`--max-warm-ms 50`, so warm 34.5-44.7 ms still clears AC#5 with ~1.1-1.4x
headroom at the load above. No resolver regression against 2026-11-01.

Captured 2026-12-05 on the same NixOS / 16-core host at fbuild `origin/main`
`9f474eb2` (zccache pinned `1.15.23` by #2254) against FastLED `main`
`86e4d73a80`, two consecutive runs of the `--max-warm-ms 50` command above,
host 1-min load 4.4-7.3/16 (the run box's ambient desktop baseline):

| example       | cold (ms) | warm (ms) | speedup |
|---------------|----------:|----------:|--------:|
| Blink         |    87-103 |     34-37 |   2.3-3.0x |
| Pacifica      |     82-93 |     33-37 |   2.5x  |
| Animartrix    |    98-102 |     38-39 |   2.6x  |
| Audio         |     82-84 |     35    |   2.3-2.4x |
| BlurBenchmark |     84-87 |     36-37 |   2.3-2.4x |
| Chromancer    |     85-86 |     37    |   2.3x  |

Every row reported `hit=yes` and both runs exited 0 under
`--max-warm-ms 50`, so warm 33.1-38.6 ms clears AC#5 with ~1.3-1.5x
headroom at the load above. No resolver regression against 2026-11-01 or
2026-11-11 (cold is measurably faster, warm overlaps both captures).

Captured 2026-12-07 on the same NixOS / 16-core host at fbuild `origin/main`
`c5dbfcd3` (post-#2284 no-reset deploy handover) against FastLED `master`
`9c1a4aff28`, three consecutive runs of the `--max-warm-ms 50` command above
at host 1-min load 1.2 (run 1) and 2.8 (runs 2-3) — the lowest-load capture of
this matrix so far, i.e. closest to the resolver's own floor:

| example       | cold (ms) | warm (ms) | speedup |
|---------------|----------:|----------:|--------:|
| Blink         |  83-107   |  34.0-36.7 | 2.3-3.1x |
| Pacifica      |  80-85    |  34.6-38.7 | 2.2-2.4x |
| Animartrix    |  87-93    |  39.2-40.4 | 2.2-2.4x |
| Audio         |  79-82    |  34.0-34.5 | 2.3-2.4x |
| BlurBenchmark |  80-82    |  34.2-35.5 | 2.3x  |
| Chromancer    |  78-85    |  34.4-35.6 | 2.2-2.4x |

Every row reported `hit=yes` and all three runs exited 0 under
`--max-warm-ms 50`, so warm 34.0-40.4 ms clears AC#5 with ~1.2-1.5x headroom
even on an idle host — the gate's tightest margin is the resolver's own cost,
not host load. No resolver regression against 2026-11-01 / 2026-11-11 /
2026-12-05 (the cold spread here is the same 78-107 ms band, warm overlaps
all three captures).

Captured 2026-12-08 on the same NixOS / 16-core host at fbuild `origin/main`
`c9b8a3c7` (post-#2296) against FastLED `master` `9c1a4aff28`, eight runs of
the `--max-warm-ms 50` command above, host 1-min load 3.2-11.5/16 (a sibling
`nix eval` spiked to 400% CPU mid-capture). This is the capture that added
multi-sample median gating:

| example       | cold (ms) | warm median (ms) | warm max (ms) |
|---------------|----------:|-----------------:|--------------:|
| Blink         |  87-116   |  36.2-39.8       |  58.9  |
| Pacifica      |  80-93    |  35.9-43.4       |  43.4  |
| Animartrix    |  87-105   |  40.0-45.2       |  45.2  |
| Audio         |  79-92    |  35.6-41.0       |  41.0  |
| BlurBenchmark |  80-91    |  35.8-44.7       |  44.7  |
| Chromancer    |  78-99    |  36.4-50.7       |  50.7  |

Two of the eight single-shot runs breached (Chromancer 50.69 ms at load 11.5,
Blink 58.89 ms on the run after the spike) while the other six exited 0 and
all 48 warm samples had a median of 38.9 ms. Even the breached samples sit in
the same 36-45 ms band as every earlier capture, i.e. the failures were
scheduling noise, not a resolver regression — exactly the false red the
median gate removes.

## Curated example set

The harness intentionally runs a small representative subset rather than
all 80+ examples. Adding more is cheap — see `EXAMPLES` in `src/main.rs`.
The current set spans:

- Trivial single-strip sketches (`Blink`)
- Animation-heavy sketches (`Pacifica`, `Animartrix`)
- I/O-heavy sketches (`Audio`)
- Throughput stress sketches (`BlurBenchmark`, `Chromancer`)

## CI

The `fastled-examples` job in `.github/workflows/bench-205.yml` runs from
`ci-full` — on every push/merge_group, and on a PR once it carries the
`ci-full` label (the same tier that runs the resolver's cold/warm
criterion benches). CI checks out FastLED at a pinned release tag (currently
`3.10.3`) so measurements are reproducible, then runs the bench with
`--max-warm-ms 50` and uploads the JSON report as an artifact. The
threshold is the AC#5 enforcement gate (see "AC#5 enforcement" above);
a breach fails the job and blocks the PR. Bumping the FastLED pin is a
deliberate baseline event — update both the workflow `ref:` and the
sample-numbers table above in lockstep.

## Cold-regression gate (nightly `bench-build-comparison`)

After the measurements, `bench-build-comparison` compares each board's
`fbuild/PlatformIO` cold ratio against the median of the trailing 7 days in
`benchmark-stats:history.jsonl` and prints a GitHub Actions
`::warning title=fbuild cold regression (<board>)` annotation when the ratio
is worse.

The warning only fires when the current ratio exceeds that median by more
than **5%** (`REGRESSION_MARGIN` in `src/build_comparison.rs`). Without the
margin the gate fired whenever the ratio merely landed above the median —
which is true by construction about half the time, because a median sits in
the middle of the distribution. Replaying
`benchmark-stats:history.jsonl` through the old rule: uno fired on **50%**
of the 2026-11-08..12 nights and esp32s3 on **33%**, on runs where fbuild was
in fact 3.3x faster than PlatformIO on ESP32-S3. With the margin both boards
fire **0%** across that window.

Only rows measured **the same way** are compared. Every new history row
carries an `env` block — the link shaping (`network_mbit`) and the
cold-trial semantics (`COLD_TRIAL_SIGNATURE`) — and the gate skips any row
whose `env` differs, including older rows with no `env` at all. A ratio is a
property of the harness as much as of fbuild: the first nightly after
`0663b5da`/`4179d196`/`8943ee99` made cold include first-time installs
(2026-11-07) moved **every** tool on both boards together — uno Arduino CLI
1.0 s -> 59.4 s, ESP32-S3 Arduino CLI 13.2 s -> 1598.4 s, uno fbuild/PIO
0.473 -> 0.887 — which is a change in what "cold" measures, not an fbuild
regression. Cross-environment comparison would have reported it as one.

**When you change what a cold trial pays for, bump `COLD_TRIAL_SIGNATURE`.**
The gate then stays quiet until the 7-day window refills with rows of the new
signature, instead of warning for a week against a baseline of a different
measurement.

Observed night-to-night spread in the current regime is ±1.5% (uno
0.879-0.905, esp32s3 0.302-0.316), so 5% is ~4x the noise. The gate is a
warning only — it never fails the job — and it is deliberately insensitive to
slow drift, because the baseline is a trailing median that moves with the
data (weekly medians over the 7 weeks to 2026-11-12 stay inside ±5%, so no
slower drift gate is warranted yet).

## Cross-links

- `bench-build-comparison` (the Blink whole-build comparison binary in this
  crate) also emits a per-phase fbuild cold-build breakdown; see
  [`../blink/README.md`](../blink/README.md#cold-build-breakdown).

- Issue: [`FastLED/fbuild#205`](https://github.com/FastLED/fbuild/issues/205)
- This harness: [`FastLED/fbuild#218`](https://github.com/FastLED/fbuild/issues/218)
- Per-crate synthetic warm bench:
  [`crates/fbuild-library-select/benches/resolve_warm.rs`](../../crates/fbuild-library-select/benches/resolve_warm.rs)
- Subsystem architecture:
  [`docs/architecture/library-selection.md`](../../docs/architecture/library-selection.md)
