# Source

## Modules

- **`lib.rs`** -- All path resolution functions: dev/prod root, daemon file paths, port resolution, cache dirs, project build dirs, PlatformIO home, and firmware file discovery
- **`daemon_launch.rs`** -- Gives a launched daemon its own working directory, for the CLI and the Python bindings
- **`daemon_log.rs`** -- Opens the daemon log that the CLI and the Python bindings pass to a launched daemon as stderr
- **`device_policy.rs`** -- Whether a board may only be used under a lease; written by the daemon, read by the CLI when no daemon runs
- **`janitor.rs`** -- Ages out idle wheel-build targets, old temp entries and idle derived caches under the cache root (`core`, `framework-libs`, `include-farms`, `tu-durations`) during the daemon's GC pass (`janitor_tests.rs`)
- **`long_paths.rs`** -- Windows long-path policy snapshot and validated short cache, extraction scratch and project build fallback. Keeps the selected automatic cache in a durable marker under the normal fbuild configuration root.
