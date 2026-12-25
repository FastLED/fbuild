# disk_cache

Two-phase disk cache with LRU garbage collection, sized budgets, and crash-safe SQLite index.

Separates downloaded archives from installed (extracted) content, allowing cheap-to-rehydrate
installed directories to be evicted before expensive-to-fetch archive blobs.

## Modules

- `mod.rs` - Public `DiskCache` facade
- `paths.rs` - Sole source of cache path construction (archives, installed, staging)
- `index.rs` - SQLite open/migrate/query/touch/reconcile
- `budget.rs` - Size accounting, watermark math, auto-scaling from disk space
- `gc.rs` - Eviction loop, lease reaping, lock handling
- `evict.rs` - Rename-then-delete removal, so no build sees a half-evicted install
- `reclaim.rs` - On-demand, budgeted eviction in a fixed order (FastLED/fbuild#1750 item 3)
- `lease.rs` - RAII `Lease` guard that pins entries during builds
- `concurrency_tests.rs` - Shared-root tests: concurrent writers, in-flight installs

## On-demand reclaim vs. background GC

`gc.rs` enforces watermarks whenever the daemon decides to; `reclaim.rs` runs
only when a user asks (`fbuild cache reclaim`) and stops as soon as the
requested byte count is free. The two share the pin/lease safety model (a
pinned entry is invisible to both) but not the policy:

| | `gc` | `reclaim` |
| --- | --- | --- |
| Trigger | background loop / `fbuild purge` | explicit CLI command |
| Target | low watermark, #20 budgets | a byte count (`--needed`, else the pre-flight shortfall) |
| Order | installed, then archives, across all kinds | `RECLAIM_ORDER`: toolchains → packages → platforms → libraries → frameworks → lnk-blobs, installed before archives within each |
| Mid-build | background pass: never evicts an entry used within `BACKGROUND_GC_IDLE_FLOOR`, and stops when an operation starts (#1341, #2556) | refused while `daemon_status.json` reports an operation in progress |

The zccache object cache is not evicted by `reclaim`: its LRU budget lives
inside the embedded zccache service in `fbuild-daemon`, and there is no
cross-process trim API. A short run says so instead of pretending.

## Sharing one root between slots (FastLED/fbuild#2410)

CI runners expose one `/opt/forge-cache` mount to several concurrent board jobs,
so more than one process can point `FBUILD_CACHE_DIR` at the same root. The
index serializes writers (`busy_timeout` 30 s, WAL) instead of reporting
`SQLITE_BUSY`. The busy handler does not cover the `journal_mode = WAL` upgrade
itself, which needs an exclusive lock and answers `Busy` without invoking it, so
the open retries a bounded number of times (`BUSY_RETRY_ATTEMPTS`); see
`test_open_serializes_behind_a_concurrent_writer`. `reconcile()` leaves alone anything that could be a sibling
slot's work in progress: a path whose `.install.lock` is held by a live owner,
or one whose modification time is inside the grace window
(`FBUILD_CACHE_ORPHAN_GRACE_SECS`, default 600; `0` judges lock state only).
The window defers a collection, never disables it.
