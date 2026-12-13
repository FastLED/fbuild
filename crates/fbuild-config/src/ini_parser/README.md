# `ini_parser` module

PlatformIO INI parser, split into focused submodules to stay below the per-file
LOC gate.

## Submodules

- **`mod.rs`** -- Public API: `PlatformIOConfig` struct, constructors, and
  getters (`get_env_config`, `get_build_flags`, `get_lib_deps`, etc.).
- **`parser.rs`** -- Raw INI tokenizer (`parse_ini`), `[env:*]` inheritance
  resolution (`resolve_all_envs`, `resolve_env`, `resolve_section`), and
  `${section.key}` / `${sysenv.<VAR>}` variable substitution driver (`substitute_vars`).
- **`extra_configs.rs`** -- `[platformio] extra_configs`: resolve the declared
  paths/wildcards against the ini directory and merge them over the base
  sections (declaration order, later wins), refusing a missing file, an
  empty wildcard, a nested `extra_configs`, or a self-include.
- **`variables.rs`** -- Variable-reference lookup helpers
  (`resolve_variable`, `resolve_section_key`, `SysEnvLookup`) for `${section.key}`
  (following `extends` chains) and `${sysenv.<VAR>}`.
- **`sysenv_refs.rs`** -- Static discovery of the `${sysenv.<VAR>}` names a
  project references (base ini plus `extra_configs`) and the forwarding gate
  that keeps only those names from the caller's environment, so a persistent
  daemon sees exactly the variables the project asks for (FastLED/fbuild#2389).
- **`values.rs`** -- Value-string helpers: `strip_inline_comment`,
  `parse_flags`, `parse_lib_deps`, `parse_list_values`.
- **`tests.rs`** -- Unit tests for the public API and the parsing helpers.
- **`tests_sysenv.rs`** -- Unit tests for `${sysenv.<VAR>}` interpolation and
  for caller-env forwarding of referenced names.
