# esp32::orchestrator

ESP32 build orchestrator split into focused submodules so no single file
exceeds the 1000-LOC gate.

| File | Responsibility |
|---|---|
| `mod.rs` | Module root; exposes `Esp32Orchestrator` and the small public helpers (`create`, `is_esp32_project`, `cdc_on_boot_enabled`, `warn_if_cdc_on_boot`). |
| `build.rs` | `impl BuildOrchestrator for Esp32Orchestrator`. Top-level phase wiring; branches to `super::espidf_delegate` when the environment opts into `board_build.build_system = espidf` (FastLED/fbuild#1971). |
| `packages.rs` | pioarduino platform / framework / toolchain resolution. |
| `job_pool.rs` | The build's single compile job pool (FastLED/fbuild#1559): one `tokio::join!` of lib_deps, framework libs, project-as-library, core + sketch, local libs and boot artifacts on one job gate; `link_order` keeps the archive order. Tests in `job_pool_tests.rs`. |
| `compile_phases.rs` | Core + sketch compile on the caller's shared job gate. |
| `framework_libs.rs` | Built-in Arduino libraries shipped with the framework: sync prepare (cache hits, failure skips), concurrent compile on the shared gate, in-order finish. A failed library is remembered for the next build — except a compiler killed by a signal, which is retried instead of replayed (FastLED/fbuild#1628 ask 2, #1630). Tests in `framework_libs_tests.rs`. |
| `local_libs.rs` | Libraries from the project's `lib/` directory, and the project-as-library. Tests in `local_libs_tests.rs`. |
| `library_flags.rs` | Effective `(c_flags, cpp_flags)` for every ESP32 library archive: the `build_unflags` filter plus the user/`build_src_flags` overlay, shared by `lib_deps`, local `lib/`, project-as-library and bundled framework libraries, and by the archiver pick and framework cache signature (FastLED/fbuild#2311). Tests in `library_flags_tests.rs`. |
| `embed.rs` | `objcopy --input-target binary` conversion of embedded files. |
| `embed_stage.rs` | `.lnk` resolution and target selection wrapper around `embed`. |
| `boot_artifacts.rs` | Produces `bootloader.bin`, `partitions.bin`, `boot_app0.bin`. |
| `boot_artifacts_cache.rs` | Content-addressed reuse of the derived `bootloader.bin` / `partitions.bin` across project dirs, keyed on the producing tool's stamp + its parameters (FastLED/fbuild#1414). Tests in `boot_artifacts_cache_tests.rs`. |
| `fingerprint.rs` | Serialised metadata struct used for the fast-path hash. |
| `helpers.rs` | Failure markers, signature, profile labels, compile-db freshness. (Flag merging — `apply_user_flags` / `apply_overlay_flags` — moved up to `crate::flag_overlay` so the nxplpc orchestrator can share it; see fbuild#587.) |
| `cdc.rs` | USB-CDC-on-boot warning + small public convenience helpers. |
| `tests.rs` | Unit tests for the helpers + the public surface. |

External crates continue to reference items at the original path
`fbuild_build::esp32::orchestrator::Esp32Orchestrator`; that public API is
preserved by re-exports in `mod.rs`.
