# benches

Criterion micro-benchmarks for `fbuild-header-scan`.

`scan_throughput.rs` measures `scan()` single-thread throughput (MB/s) over
three synthetic C++ fixtures: **tiny** (~64 B, per-call overhead),
**medium** (100 KB), and **large** (2 MB, stand-in for a Teensy-core-sized
translation unit). The fixtures exercise the scanner's adversary paths
(comments, string / raw-string literals containing fake `#include`s,
identifiers ending in `R` / `L`).

Per FastLED/fbuild#205 P-03 the aspirational threshold is **≥ 50 MB/s
single-thread**. This bench captures the baseline; it is not yet a CI
gate (Phase 7 will wire that up in a follow-up).

Run:

```bash
soldr cargo bench -p fbuild-header-scan --bench scan_throughput
```

## Recorded baseline

First capture on a real host (2026-12-05, Linux x86_64, 16 cores, 1-min
loadavg 3.4, `origin/main` `70cb5416`, `soldr cargo bench`). Criterion, 100
samples:

| fixture | time (median) | throughput |
| --- | --- | --- |
| tiny (~64 B) | 877 ns | 376 MiB/s |
| medium (100 KB) | 250 µs | 390 MiB/s |
| large (2 MB) | 5.36 ms | 373 MiB/s |

Throughput is flat across sizes and ~7.5x the ≥ 50 MB/s P-03 floor, so the
per-call overhead (tiny) is negligible and a regression in the large case is
a real scanner slowdown.
