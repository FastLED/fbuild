# ESP32 Build Support

Platform-specific build orchestration for all ESP32 MCU variants.

## Modules

- `mcu_config` — Data-driven MCU configuration from embedded JSON files
- `esp32_compiler` — Compiler using RISC-V or Xtensa GCC, flags from MCU config
- `esp32_linker` — Linker with multiple scripts, 100+ precompiled libs, response files
- `firmware_bin_cache` — Cross-project reuse of the `elf2image` product, keyed on
  ELF contents plus the flash parameters (FastLED/fbuild#1894)
- `size_report` — Firmware size summary from ELF section headers: flash is
  every allocated section with contents, RAM is `.dram0.data` + `.dram0.bss` +
  `.noinit` (the NOBITS `.dram0.dummy` placeholder is neither,
  FastLED/fbuild#2013)
- `orchestrator` — Build phases: config, packages, compile, link, convert
- `espidf_delegate` — The opt-in delegated build (`board_build.build_system =
  espidf`): runs the pinned ESP-IDF release's own `idf.py` against the
  project's `CMakeLists.txt`, supervised as a subprocess (FastLED/fbuild#1971)
- `espidf_artifacts` — Discovers a delegated build's artifacts from IDF's own
  `flasher_args.json`, publishes them flat under `<build>/idf/`, and records
  `idf-artifacts.json` as the artifact proof
- `espidf_sdkconfig` — The delegated build's sketch-side `sdkconfig` inputs:
  defaults files in `main/` and the `// @sdkconfig` comment block, passed to IDF
  through `SDKCONFIG_DEFAULTS` (FastLED/fbuild#1880).
- `espidf_compile_db` — Re-roots the delegated `compile_commands.json` onto the
  project and merges it with fbuild's own database, publishing the result at the
  documented project path (FastLED/fbuild#1973)

## Architecture

ESP32 uses a **data-driven** approach: per-MCU JSON configs (in `configs/`) are embedded
at compile time and parsed into `Esp32McuConfig` structs. All compiler/linker flags come
from these configs, not from hardcoded values.

Two toolchain families:
- **RISC-V** (`riscv32-esp-elf`): ESP32-C2, C3, C5, C6, H2, P4
- **Xtensa** (`xtensa-esp-elf`): ESP32, S2, S3

## Two build systems

The default path compiles sketches against the Arduino core. A project that
sets `board_build.build_system = espidf` instead has its own
`idf_component_register()` CMake project built by the pinned ESP-IDF release;
`orchestrator/build.rs` branches to `espidf_delegate` immediately after the
common `BuildContext`, so none of the Arduino package/framework work runs.
The pinned release is provisioned per toolchain family: esp32s3 gets the Xtensa
profile, esp32c3/c5/c6/p4 the RISC-V one. Any other MCU is refused by name.
An ESP32-P4 board is built for the silicon family its `build.chip_variant`
names — `esp32p4` (rev-3) or `esp32p4_es` (pre-rev-3) — through an fbuild-owned
`SDKCONFIG_DEFAULTS` entry, because one release carries both families
(FastLED/fbuild#2133).
