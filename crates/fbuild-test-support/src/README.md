# Source

## Modules

- **`lib.rs`** -- Exports `create_test_project()` which scaffolds a temp directory with `platformio.ini` and `src/main.cpp` for testing

- **`daemon_isolation.rs`** -- Keeps a test daemon's GC and janitor off the real fbuild stores
