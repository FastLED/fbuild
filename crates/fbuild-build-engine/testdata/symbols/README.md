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
| `lpc804` | LPC804 | a linker-script reservation (`.heap_stack`) that is pure `*fill*` padding, and the unsized `__HeapBase` label the linker places on it |

Made with `objcopy --strip-debug` and `zstd -19`. The maps keep only the link
view without debug sections and discarded rows; directories are replaced
by `/x/`.

The original sketches, build flags and map filtering commands were not archived.
The ELF `.comment` records GCC 7.3.0 for both AVR images, Arm GNU Toolchain
11.3.Rel1 for Teensy, xPack RISC-V GCC 14.2.0 for CH32V003, and GCC 14.2.0
for RP2040. To inspect the exact inputs independently of the analyzer:

```sh
for packed in *.elf.zst; do
    elf=$(mktemp)
    printf '%s\n' "$packed"
    zstd -dc "$packed" > "$elf"
    readelf -W -S -l -s -p .comment "$elf"
    rm "$elf"
done
```

For `avr_nvm`, the allocated `.eeprom`, `.fuse` and `.lock` sections contain
`ee_table` (64 bytes), `__fuse` (3) and `__lock` (1). For `rp2040_tls`,
`tls_set` is a 4-byte initialized TLS object at offset 0 and `tls_zero` is a
16-byte zero-initialized TLS object at offset 4. Only `.tdata` contributes
to flash and static RAM. Count `.bss` even where it overlaps `.tbss`.
