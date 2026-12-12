# AVR Build Support

Compiler, linker, and orchestrator for AVR ATmega boards (Arduino Uno, Mega, Nano).

## Modules

- **`mod.rs`** -- Module root; `AvrPlatformSupport` implementing `PlatformSupport`
- **`avr_compiler.rs`** -- AVR-GCC compiler; compiles C/C++ sources with `-mmcu=` flags
- **`avr_linker.rs`** -- Links AVR objects into firmware.elf, converts to firmware.hex
- **`mcu_config.rs`** -- Data-driven MCU config from embedded JSON (ATmega328P, ATmega2560, etc.)
- **`orchestrator.rs`** -- Wires config, packages, compiler, and linker into a full build pipeline

## Bundled core libraries

The Arduino AVR cores ship `libraries/` (`Wire`, `SPI`, `EEPROM`,
`SoftwareSerial`, `HID`) next to `cores/`. `orchestrator.rs` runs the shared
PlatformIO-LDF-style finder
(`fbuild_build_engine::framework_libs::select_bundled_libraries`) seeded from
the project's translation units, so only the libraries a sketch actually
reaches contribute include dirs and sources; an unreached library never
shadows a core header. See FastLED/fbuild#2358 (and #2020 for the same fix on
`renesas-ra`).
