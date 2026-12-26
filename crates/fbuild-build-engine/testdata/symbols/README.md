# Firmware for the symbol report tests

Firmware, one ELF per case and a linker map where it matters, for
`src/symbol_analyzer/fixture_tests.rs`. Kept small on purpose; the board builds
in CI run `fbuild symbols --check` on every other board.

| File | Board | Why |
|---|---|---|
| `uno` | ATmega328P | flash and RAM in separate address spaces, LTO |
| `teensy41` | i.MX RT1062 | code copied to RAM, flash header flagged writable |
| `ch32v003` | CH32V003 | flash at address 0, sections `.init` and `.stack` |
| `avr_nvm` | ATmega328P, handmade | EEPROM, fuses and lock bits |
| `rp2040_tls` | RP2040 | thread-local variables: `.tdata`, and `.bss` laid over `.tbss` |

Made with `objcopy --strip-debug` and `zstd -19`. The maps keep only the link
view without debug sections and discarded rows; directories are replaced
by `/x/`.
