# ESP32-S3 PIE Test Fixture

Checks that the ESP32-S3's PIE (SIMD) instructions build as plain inline
assembly and give the right results in QEMU (FastLED/fbuild#2629).

The firmware runs each group of `ee.*` instructions on edge cases and
pseudo-random input, compares the results with scalar code, and prints
`PIE_CHECK: PASS` or `PIE_CHECK: FAIL`. It includes no PIE header, because no
toolchain or Arduino core ships one.

```bash
fbuild test-emu tests/platform/esp32s3_pie -e esp32s3_pie --emulator qemu --timeout 60 \
  --expect "PIE_CHECK: PASS" --halt-on-success "PIE_CHECK: PASS" --halt-on-error "PIE_CHECK: FAIL"
```

CI runs this in `.github/workflows/qemu-linux-runtime.yml`. It needs Espressif
QEMU `esp-develop-9.2.2-20261109` or newer. `20250817` implements PIE wrongly:
`ee.src.q` overwrites a source register and the `ee.st.qacc_*` stores are
missing (FastLED/fbuild#2627).
