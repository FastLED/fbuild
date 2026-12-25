# Platform Tests

PlatformIO-compatible test projects for each supported hardware platform. Each subdirectory contains a `platformio.ini` and source files for building on that target.

## Platforms

| Directory | MCU | Architecture | Framework |
|-----------|-----|--------------|-----------|
| `apollo3_red/` | Apollo3 Blue | ARM Cortex-M4F | Arduino |
| `apollo3_thing_explorable/` | Apollo3 Blue | ARM Cortex-M4F | Arduino |
| `atmega1284/` | ATmega1284P | AVR | Arduino |
| `atmega8a/` | ATmega8A | AVR | Arduino |
| `ATtiny1604/` | ATtiny1604 | MegaAVR | Arduino |
| `ATtiny1616/` | ATtiny1616 | MegaAVR | Arduino |
| `attiny13/` | ATtiny13 | AVR | Arduino (tracker — `MicroCore` unregistered) |
| `attiny4313/` | ATtiny4313 | AVR | Arduino |
| `attiny85/` | ATtiny85 | AVR | Arduino |
| `attiny88/` | ATtiny88 | AVR | Arduino |
| `avr128da64/` | AVR128DA64 | AVR-Dx | Arduino (tracker — `dxcore` unregistered) |
| `ch32v003/` | CH32V003 | RISC-V | Arduino |
| `esp32c2/` | ESP32-C2 | RISC-V | Arduino |
| `esp32c3/` | ESP32-C3 | RISC-V | Arduino |
| `esp32c5/` | ESP32-C5 | RISC-V | Arduino |
| `esp32c6/` | ESP32-C6 | RISC-V | Arduino |
| `esp32dev/` | ESP32 | Xtensa LX6 | Arduino |
| `esp32h2/` | ESP32-H2 | RISC-V | Arduino |
| `esp32p4/` | ESP32-P4 | RISC-V | Arduino |
| `esp32s2/` | ESP32-S2 | Xtensa LX7 | Arduino |
| `esp32s3/` | ESP32-S3 | Xtensa LX7 | Arduino |
| `esp32s3_pie/` | ESP32-S3 | Xtensa LX7 | Arduino (PIE inline assembly, run in QEMU) |
| `esp8266/` | ESP8266 | Xtensa L106 | Arduino |
| `leonardo/` | ATmega32U4 | AVR | Arduino |
| `mega/` | ATmega2560 | AVR | Arduino |
| `mgm240/` | EFR32MG24 | ARM Cortex-M33 | Arduino |
| `nano_every/` | ATmega4809 | MegaAVR | Arduino |
| `adafruit_feather_nrf52840_sense/` | nRF52840 | ARM Cortex-M4F | Arduino |
| `nrf52840_dk/` | nRF52840 | ARM Cortex-M4F | Arduino |
| `bbcmicrobit/` | nRF51822 | ARM Cortex-M0 | Arduino |
| `portenta_c33/` | RA6M5 | ARM Cortex-M33 | Arduino |
| `supermini_nrf52840/` | nRF52840 | ARM Cortex-M4F | Arduino |
| `nice_nano_nrf52840/` | nRF52840 | ARM Cortex-M4F | Arduino |
| `nrfmicro_nrf52840/` | nRF52840 | ARM Cortex-M4F | Arduino |
| `nucleo_f429zi/` | STM32F429ZI | ARM Cortex-M4F | Arduino |
| `nucleo_f439zi/` | STM32F439ZI | ARM Cortex-M4F | Arduino |
| `rp2040/` | RP2040 | ARM Cortex-M0+ | Arduino |
| `rp2350/` | RP2350 | ARM Cortex-M33 | Arduino |
| `sam3x8e_due/` | SAM3X8E | ARM Cortex-M3 | Arduino |
| `samd21/` | SAMD21G18A | ARM Cortex-M0+ | Arduino |
| `samd21_zero/` | SAMD21G18A | ARM Cortex-M0+ | Arduino |
| `qtpy_m0/` | SAMD21E18A | ARM Cortex-M0+ | Arduino |
| `samd51j/` | SAMD51J19A | ARM Cortex-M4F | Arduino |
| `samd51p/` | SAMD51P20A | ARM Cortex-M4F | Arduino |
| `clearcore/` | SAME53N19A (Teknic ClearCore) | ARM Cortex-M4F | Arduino |
| `matrix_portal_m4/` | SAMD51J19A | ARM Cortex-M4F | Arduino |
| `stm32f103c8/` | STM32F103C8 | ARM Cortex-M3 | Arduino |
| `stm32f103cb/` | STM32F103CB | ARM Cortex-M3 | Arduino |
| `stm32f103tb/` | STM32F103TB | ARM Cortex-M3 | Arduino |
| `stm32f411ce/` | STM32F411CE | ARM Cortex-M4F | Arduino |
| `stm32h747xi/` | STM32H747XI | ARM Cortex-M7+M4 | Arduino |
| `teensy30/` | MK20DX128 | ARM Cortex-M4 | Arduino |
| `teensy31/` | MK20DX256 | ARM Cortex-M4 | Arduino |
| `teensy32/` | MK20DX256 | ARM Cortex-M4 | Arduino |
| `teensy35/` | MK64FX512 | ARM Cortex-M4F | Arduino |
| `teensy36/` | MK66FX1M0 | ARM Cortex-M4F | Arduino |
| `teensy40/` | IMXRT1062 | ARM Cortex-M7 | Arduino |
| `teensy41/` | IMXRT1062 | ARM Cortex-M7 | Arduino |
| `teensylc/` | MKL26Z64 | ARM Cortex-M0+ | Arduino |
| `uno/` | ATmega328P | AVR | Arduino |
| `uno_r4_wifi/` | RA4M1 | ARM Cortex-M4 | Arduino |
