# `src/`

`lib.rs` is the single exported `register_lints` entry point. Each
subdirectory is one lint (`mod.rs`, its README, and any `allowlist.txt` or
`baseline.txt` it loads with `include_str!`); the directory name is the lint
name that `ci/test_crate_guard_parity.py` pins.
