# nRF52 Deployment (`fbuild-deploy/src/nrf52`)

Native Rust deployer for Nordic nRF52 boards using the Adafruit / Seeed nRF52
bootloader (such as the Seeed XIAO nRF52840 Sense).

## Modules

- `ihex.rs`: Strict Intel HEX parser (data, EOF, extended segment `0x02`,
  extended linear `0x04`) producing both a contiguous binary image for Serial
  DFU and 256-byte-paged UF2 blocks (`0xADA52840`) for UF2 mass-storage deploy.
- `serial_dfu.rs`: Pure-Rust Nordic Legacy Serial DFU v0.5 transport (SLIP
  framing, HCI header, CRC16-CCITT, Start/Init/Data/Stop exchange) matching
  `adafruit-nrfutil --singlebank` with no external Python/binary dependencies.
- `uf2_volume.rs`: Cross-platform nRF52 UF2 mass-storage volume discovery
  (`INFO_UF2.TXT` filtered to nRF52/S140/XIAO and rejecting RP2 volumes),
  Linux superfloppy/partition auto-mount via `udisksctl`, and `NEW.UF2` writing.
- `mod.rs`: `Nrf52Deployer` implementing `Deployer`: 1200-baud CDC bootloader
  touch, automatic Serial DFU or UF2 volume selection, `UF2=<path>` recovery
  selector support, and post-flash runtime CDC port reacquisition.
