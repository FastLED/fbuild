# bench/deploy-latency

Flash-path timing and correctness probes against a **real attached board**.
Everything here needs live hardware; there is no CI gate, and that is
deliberate — a deploy measured against no board measures nothing.

This is the manual procedure behind the deploy-latency figures quoted in
issues and PR bodies. Follow it in full: a deploy receipt is not a boot
proof (see "Why the boot check is not optional").

## What it measures

For one firmware image already built by `fbuild`:

1. **Refusal latency** — how long the ESP32 flash-size preflight
   (`crates/fbuild-deploy/src/esp32/flash_size.rs`, FastLED/fbuild#1993)
   takes to reject an image whose declared flash size exceeds the chip's
   detected size. This must fail *before* any write, so the number is a
   preflight cost, not a flash cost.
2. **Deploy latency** — wall-clock of `fbuild deploy` on a size-matched
   image, several trials, one daemon lifetime. `Hash of data verified.`
   must appear for every trial.
3. **Boot proof** — the application actually runs after the deploy.

## Why the boot check is not optional

`upload.flash_size` in a board JSON describes the board *family*, and
esptool writes it into the image header without comparing it to the chip.
On a mismatched part esptool only *warns* and exits 0, so fbuild's verdict
(child exit status + hash) is a **false green**: the image flashes,
verifies, prints `succeeded`, and then the app panics

```
spi_flash: Detected size(4096k) smaller than the size in the binary image header(8192k). Probe failed.
assert failed: __esp_system_init_fn_init_flash startup_funcs.c:118 (flash_ret == ESP_OK)
```

FastLED/fbuild#1992 is that defect; #1993 added the preflight that now
refuses it up front. Always `fbuild reset` + `fbuild serial probe read`
after a deploy receipt and confirm the application prints something. A
sketch that prints nothing proves nothing — see "Sketch" below.

## How to run

Build release binaries once (the harness measures the real CLI, not a
debug shim):

```bash
soldr cargo build --release -p fbuild-cli --bin fbuild -p fbuild-daemon --bin fbuild-daemon
F=$PWD/target/release/fbuild
```

The fixture used below is committed in this directory
([`platformio.ini`](platformio.ini) + [`src/main.ino`](src/main.ino)), so
`cd bench/deploy-latency` and run the commands as written; the two
environments are one that deliberately over-declares the flash size and one
that matches it:

```ini
[platformio]
src_dir = src
build_flags = -DARDUINO_USB_CDC_ON_BOOT=1 -DARDUINO_USB_MODE=1

[env:esp32c6_8mb]
platform = https://github.com/pioarduino/platform-espressif32/releases/download/55.03.312/platform-espressif32.zip
board = esp32-c6-devkitc-1
framework = arduino
build_flags = ${platformio.build_flags}

[env:esp32c6_4mb]
platform = https://github.com/pioarduino/platform-espressif32/releases/download/55.03.312/platform-espressif32.zip
board = esp32-c6-devkitc-1
board_upload.flash_size = 4MB
framework = arduino
build_flags = ${platformio.build_flags}
```

`ARDUINO_USB_CDC_ON_BOOT` / `ARDUINO_USB_MODE` are required for `Serial`
to reach USB-CDC on this core; without them a `Serial.println` sketch
looks dead.

Refusal case — expect exit 1, roughly two seconds, and no write:

```bash
$F build  -e esp32c6_8mb
$F deploy -e esp32c6_8mb -p "ser=<usb-serial>"
```

Matched case — three trials, then the boot proof:

```bash
$F build  -e esp32c6_4mb
for i in 1 2 3; do
  /usr/bin/time -f "trial$i elapsed=%e" $F deploy -e esp32c6_4mb -p "ser=<usb-serial>"
done
$F reset -p "ser=<usb-serial>"
$F serial probe read /dev/ttyACM0 --seconds 6
```

Use `ser=` rather than a port name where possible: the USB-JTAG endpoint
renumbers (`ACM0` -> `ACM1`) across a flash.

## Sketch

Minimal, and it prints at both moments a boot can fail — after flash init
and then once per second:

```cpp
#include <Arduino.h>

void setup() {
    Serial.begin(115200);
    delay(200);
    Serial.println("fbuild-boot-proof up");
}

void loop() {
    Serial.println("fbuild-boot-proof tick");
    delay(1000);
}
```

## Recorded run

Captured 2026-11-11 on `origin/main` `aaa184a1` (release binaries from
that commit), ESP32-C6 FH4 (4 MB) on `/dev/ttyACM0`, USB serial
`8C:BF:EA:CF:87:B4`, firmware `firmware.bin` 277,186 bytes, host load
7.80/6.76/5.80 on 16 cores. The purpose was re-verifying #1993 after its
merge, not tuning anything:

| case | env | exit | elapsed | notes |
|---|---|---|---|---|
| refusal | `esp32c6_8mb` | 1 | 1.97 s | names `board_upload.flash_size = 4MB`; nothing written |
| deploy | `esp32c6_4mb` | 0 | 5.40 s | 3x `Hash of data verified.`, no esptool warning |
| deploy | `esp32c6_4mb` | 0 | 5.38 s | same |
| deploy | `esp32c6_4mb` | 0 | 5.32 s | same |

Boot proof: `fbuild-boot-proof up` then 10 `fbuild-boot-proof tick` lines
inside a 6 s read window. Median deploy 5.38 s, consistent with the
4.5-5.1 s measured the same day on a busier host, so the preflight's
`esptool flash-id` probe costs well under a second.

Timings here are serial-bound and far less load-sensitive than the
resolver matrix in [`../fastled-examples/`](../fastled-examples/README.md),
but they still drift with the host and the image size — compare against a
same-day run, never against an archived table.

### Recorded run 2026-12-04

Same procedure, re-run on `origin/main` `c34febb5` with the committed fixture
(release binaries built from that commit), ESP32-C6 FH4 (4 MB) on
`/dev/ttyACM1`, USB serial `8C:BF:EA:CF:87:B4`, `firmware.bin` 288,794 bytes
(282.12 KB), host load 11.4-13.8/16 — a busier host than the 2026-11-11 run,
which is why the deploy numbers are compared same-day only:

| case | env | exit | elapsed | notes |
|---|---|---|---|---|
| refusal | `esp32c6_8mb` | 1 | 1.84 s | names `board_upload.flash_size = 4MB`; nothing written |
| deploy | `esp32c6_4mb` | 0 | 5.90 s | 2x `Hash of data verified.`, no flash-size warning |
| deploy | `esp32c6_4mb` | 0 | 5.27 s | same |
| deploy | `esp32c6_4mb` | 0 | 5.40 s | same |

Boot proof: `fbuild-boot-proof up` then 11 `fbuild-boot-proof tick` lines
inside a 6 s read window (median deploy 5.40 s). Warm framework cache made the
builds fast (8 MB variant 11.2 s, 4 MB variant 5.6 s), so the refusal cost is
still a preflight number, not a flash number. The toolchain prints its own
`esptool.py` deprecation notice; that line comes from esptool, not fbuild.

## Spread of a single deploy (2026-12-05)

The table above has one row per trial, which invites reading a single slow
trial as a regression. It is not: repeated deploys of the **same image with
the same binary** spread by ~1.8 s. Captured 2026-12-05 on `origin/main`
`b4e9c29c` (release binaries from that commit), ESP32-C6FH4 (4 MB) on
`/dev/ttyACM1`, USB serial `8C:BF:EA:CF:87:B4`, `esp32c6_4mb` image
288,896 B, host load 2.9-6.4 on 16 cores, **12 consecutive trials**:

| statistic | value |
|---|---|
| fastest / slowest | 5.13 s / 7.05 s |
| median | 6.91 s |
| trials under 6 s | 6 |
| refusals (`esp32c6_8mb`) | 1.73 s, exit 1, nothing written |
| every trial | exit 0, exactly 3x `Hash of data verified.` |

The spread is **outside** the flash write: comparing the fastest and a
slowest trial, esptool's own phases are identical (bootloader 0.3 s at
510-519 kbit/s, firmware 2.1 s at 1089-1093 kbit/s). The ~1.8 s excess sits
in the port/reset path around esptool, so it is host/USB-CDC behaviour, not
flash throughput or a code change — `crates/fbuild-deploy/src/esp32` has
**zero commits** between the 2026-11-11 archived row and `b4e9c29c`.

Consequences when quoting a number:

- Quote the **median of several trials** with its spread, never a single
  trial, and never compare against another day's row.
- The 2026-11-11 row (5.38 s) is a **different image** (277,186 B) on a
  different host state; treat it as history, not as a baseline to regress
  against.
- A deploy is only a regression if the *median* moves beyond the observed
  spread on the same day, same image and same binary.

### Where the spread lives (2026-12-05)

The 12-trial table above shows a ~1.8 s spread on an unchanged image. This
block localises it: the spread is the **USB-JTAG connect/reset settle**, not
the flash write and not a cold daemon.

Same binary (`7c05c044` tree; `git diff b4e9c29c..7c05c044` is this README
only), same `firmware.bin` 288,896 B as esptool reports it, ESP32-C6 FH4 on
`/dev/ttyACM1` (`ser=8C:BF:EA:CF:87:B4`), host load 2.6-12.6/16 across the
runs below.

**1. esptool's own phases are constant.** Extracted from the logs of nine
deploys spanning the whole 5.2-7.3 s range:

| phase | duration | rate |
|---|---|---|
| `bootloader.bin` (19,872 B) | 0.3 s | 501-520 kbit/s |
| `partitions.bin` (3,072 B) | 0.0 s | 4073-4242 kbit/s |
| `firmware.bin` (288,896 B) | 2.1 s | 1080-1097 kbit/s |
| **total esptool writes** | **2.4 s** | |

So ~2.8-4.9 s of every deploy sits outside the write phase, and the write
phase itself never moves. The remainder is stub upload, erase, the read-back
`Hash of data verified.`, and the connect/reset path.

**2. The same spread reproduces with no flash at all.** Twelve consecutive
`fbuild reset -p ser=...` calls, 2 s apart (nothing is written), alternate
between two modes:

```
0.29  0.29  2.42  0.37  2.55  0.29  2.95  0.27  2.57  0.28  2.88  0.29  (seconds)
```

All 12 exit 0. A 2x2 control separates the two candidate causes — the port
target and the spacing between calls:

| target | spacing | trials | slow (>1 s) | range |
|---|---|---|---|---|
| `-p /dev/ttyACM1` (explicit) | 0.3 s | 8 | 0 | 0.16-0.24 s |
| `-p /dev/ttyACM1` (explicit) | 1.5 s | 8 | 0 | 0.16-0.18 s |
| `-p ser=8C:BF:…` (selector) | 0.3 s | 8 | 8 | 1.82-3.10 s |
| `-p ser=8C:BF:…` (selector) | 1.5 s | 8 | 0 | 0.27-0.38 s |

An explicit port path was fast in **16/16** calls; the serial-number selector
paid ~2.5 s in 12/12 calls at tight spacing. `fbuild --version` runs in
0.01-0.06 s, so process start is not part of it. The mechanism is consistent
with the CDC endpoint re-enumerating after the DTR/RTS hard reset
(`crates/fbuild-serial/src/esp_reset.rs`) and the selector re-scanning sysfs
while the device is mid-enumeration. Reproducer filed as FastLED/fbuild#2260.

**3. A cold daemon is not a cost.** Six fresh daemon sessions (daemon stopped
between, 3 deploys each, load 2.6 and 12.3) put the **first** deploy at
5.17/5.30/5.35/5.87/5.96/6.03 s and later trials anywhere in the same
5.2-7.3 s band. The daemon spawns, attaches and flashes inside the fastest
band, so a slow trial is never evidence of a cold daemon.

Practical consequences:

- Compare medians, and pass the **explicit** port path when you need a
  stable number; `-p ser=` is the convenient form, not the quiet one.
  (Superseded on current `main`: see "Post-merge re-verification" below —
  the selector now costs ~0.01 s more than an explicit path, not ~2.5 s.)
- A slow single trial is a connect/reset outlier: the flash never moved, so
  it is not the diff, not the image and not the daemon.

### Where the `-p ser=` settle lives (2026-12-05, fixed)

`strace -T` over repeated `fbuild reset -p ser=…` localised the slow band to a
**single sysfs attribute read on a device that carries no tty at all** — the
hub the board hangs off:

```
read(9, "1\n", 4096) = 2 <2.479339>   # /sys/bus/usb/devices/5-2.1/bConfigurationValue
```

Three slow trials out of 23 stalled 1.89/1.99/2.30 s on that one read (the
tree also carries hubs with no serial function). So the settle is not the flash,
not the daemon and not the CDC re-enumeration itself: while a sibling child is
mid-enumeration the USB core's device lock makes *any* attribute read of an
unrelated device on the bus block, and the selector's port list was reading
every device's attributes plus its `product`/`manufacturer` string descriptors.

The selector now walks only devices that expose a tty interface (decided from
directory metadata, never a sysfs `read`), so an unrelated device is never
touched. Same host, same board, interleaved:

| binary | trials | slow (>1 s) | range |
|---|---|---|---|
| before | 25 | 5 (2.05, 2.35, 2.57, 2.68, 2.83 s) | 0.27-2.83 s |
| after | 35 | 0 | 0.17-0.41 s |

The stall is intermittent by nature, so record the trial count with any claim
about it; a single fast run proves nothing. FastLED/fbuild#2260.

### The same stall in port-health enrichment (2026-12-06, fixed)

Fixing the selector left a ~1.5 s **constant** over the esptool floor, because
the daemon's device refresh (`fbuild_serial::ports::available_ports` →
`enrich_with_sysfs_health`, `crates/fbuild-serial/src/ports.rs`) still walked
the *whole* USB tree to classify port health: one `product`/`manufacturer`
string-descriptor read per device, hubs and other non-serial functions
included, once per deploy. Health is only ever asked about a device that owns a
`/dev` node, so those reads bought nothing — and one of them stalls for
~0.7-2.3 s while a sibling re-enumerates (same mechanism as above).

`strace -f` of the **daemon** (release binary, this tree) across deploys:

| arm | `openat(…/product)` per deploy | devices walked |
|---|---|---|
| before | 33 | every device in the tree, `usb1`-`usb6` and all hubs |
| after | 2 | only the two tty-bearing devices (C6 + CMSIS-DAP) |

Same tree, same board/image, 0.35 s spacing, daemon restarted between arms:

| arm | trials | range | median |
|---|---|---|---|
| before (health walk reverted to the full tree) | 10 | 5.24-6.74 s (8 consecutive 6.57-6.74 after the first two) | 6.66 s |
| after (tty-bearing walk) | 18 | 5.06-5.26 s | 5.12 s |

The shape matters: the first one or two deploys after a daemon start are fast
in **both** arms, and only then does the pre-fix arm pay the stall on every
trial — a single early trial would have called the bug fixed. `fbuild reset`
plus a 4 s `fbuild serial probe read` printed `fbuild-boot-proof up` and
`tick` lines after the run (boot proof, not just an exit code).

What this does **not** fix: the rare esptool connect/sync tail (2 of 27 trials
at 7.41/7.63 s against a 5.0-6.45 s band), which lives inside esptool's own
handshake after fbuild has handed over the port. That half of FastLED/fbuild#2260
is still open.

### Recorded run 2026-12-07 (after #2282 and #2284)

Same procedure, re-run on `origin/main` `aa72e99e` with release binaries built
from that commit (`fbuild 2.5.57+git.aa72e99e0d5b`), ESP32-C6FH4 (4 MB) on
`/dev/ttyACM1`, USB serial `8C:BF:EA:CF:87:B4`, committed fixture
(`firmware.bin` 288,792 B; esptool reports the written image as 288,896 B),
host load 2.3-2.7 on 16 cores. The purpose was to re-measure the deploy path
after two merged changes — #2282 (the port selector walks only devices that
expose a tty) and #2284 (`flash-id` hands its running stub to the write, which
then attaches with `--before no-reset`) — and to leave a same-binary table
behind.

| case | env | exit | elapsed | notes |
|---|---|---|---|---|
| refusal | `esp32c6_8mb` | 1 | 1.49 s | names `board_upload.flash_size = 4MB`; nothing written |
| deploy x12 | `esp32c6_4mb` | 0 | 4.70-5.23 s | every trial exactly 3x `Hash of data verified.`, no flash-size warning |

Twelve consecutive trials of the same image on one daemon lifetime:

| statistic | value |
|---|---|
| fastest / slowest | 4.70 s / 5.23 s |
| median | 4.74 s |
| trials under 5 s | 11 |
| refusals (`esp32c6_8mb`) | 1.49 s, exit 1, nothing written |

**The spread is smaller and the band is lower than the 2026-12-05 rows**
(5.13-7.05 s, median 6.91 s) — but that is a different binary on a different
host state, so read it as history, not as a regression baseline. What the
esptool phases do show is that the ~1.8 s intermittent connect/settle tail
recorded in December is gone in this 12-trial set: across all twelve logs the
bootloader write is 0.3-0.4 s (443.7-461.1 kbit/s), `partitions.bin` 0.0 s,
and `firmware.bin` a flat 2.2 s (1,041.3-1,045.2 kbit/s), so ~2.5 s is flash
write and the remaining ~2.2-2.7 s is attach/stub/verify. The intermittent
tail #2260 tracked was a rare outlier (2 of 27 trials on 2026-12-06), so a
12-trial set without it is expected, not proof it cannot recur.

Every one of the twelve deploy logs carries the handover lines, i.e. #2284 is
exercised on real hardware, not only in unit tests:

```
NOTE: Pre-connection option "no-reset" was selected. Connection may fail if
the chip is not in bootloader or flasher stub mode.
Stub flasher is already running. No upload is necessary.
```

Boot proof after `fbuild reset -p "ser=8C:BF:EA:CF:87:B4"`:
`fbuild-boot-proof up` then 7 `fbuild-boot-proof tick` lines inside the 6 s
read window, and the port did not renumber across the twelve flashes
(`/dev/ttyACM1` before and after).

### Post-merge re-verification of the `-p ser=` settle (2026-12-07)

The settle fix was re-checked on `origin/main` `988166a8` with release
binaries built from that commit, after the follow-up deploy-path changes
landed (whole-tree sysfs scope #2283, probe handover #2284, test-module
move #2287). Board and host are the same as the runs above: ESP32-C6 FH4
(4 MB), USB serial `8C:BF:EA:CF:87:B4`, `/dev/ttyACM1`, host 1-min load
5.1-6.4/16. Nothing is flashed in this probe — `fbuild reset` only.

| target | spacing | trials | slow (>1 s) | range | median |
|---|---|---|---|---|---|
| `-p ser=8C:BF:…` (selector) | 0.3 s | 35 | 0 | 0.17-0.38 s | 0.17 s |
| `-p /dev/ttyACM1` (explicit) | 0.3 s | 16 | 0 | 0.16-0.16 s | 0.16 s |

Every trial printed `device reset successful` and exited 0. The 0.38 s value
is the first call of the series (cold process); trials 2-35 were a flat
0.17 s. **The ~2.5 s tight-spacing settle does not reproduce** at the
spacing that reproduced it 12/12 on 2026-12-05, and the selector now costs
~0.01 s over an explicit path — so pass `-p ser=` freely; the earlier
"quiet form" advice applies only to binaries from before #2282.

Run this from a directory that has a `platformio.ini` (the committed
fixture in this directory does): from a bare directory `fbuild reset` exits 1 with
`config error: failed to read ./platformio.ini`, which is a 0.01 s
non-measurement, not a reset latency.

### Where a deploy's ~4.8 s goes (2026-12-07)

The sections above prove *where the spread does not live*. This one is the
complement: the **budget** of a deploy on current `main`, measured by tracing
the daemon's own children rather than by reading esptool's printed phase
costs.

`origin/main` `2762050f`, release binaries built from that commit
(`fbuild 2.5.57+git.2762050ffc2d`), ESP32-C6FH4 (4 MB) on `/dev/ttyACM1`,
USB serial `8C:BF:EA:CF:87:B4`, committed fixture (`firmware.bin` 288,792 B),
host 1-min load 1.5-6.8 on 16 cores, one daemon lifetime across all trials.

**1. The band is unimodal.** Seventy consecutive `fbuild deploy -e esp32c6_4mb
-p "ser=8C:BF:EA:CF:87:B4"` trials (30 + 40, same daemon, nothing else
changed):

| statistic | value |
|---|---|
| trials / exit 0 / `Hash of data verified.` | 70 / 70 / 70 (3x each) |
| fastest / median / slowest | 4.72 s / 4.76 s / 5.40 s |
| mean / stdev / p90 | 4.82 s / 0.15 s / 5.15 s |
| trials in 4.6-5.0 s / 5.0-5.5 s / >= 5.5 s | 62 / 8 / 0 |
| trials more than 1 s over the median | 0 |

There is no second mode: no trial crossed 5.5 s, so the ~1.8-2.5 s
connect/settle tail this file tracked in December did not recur here. (That
tail was rare by construction - 2 of 27 trials on 2026-12-06 - so a clean
70-trial set is strong evidence, not proof it cannot recur; keep recording
the trial count with any claim about it.)

**2. Each step of the budget, from the daemon's side.** `strace -f -T -tt`
attached to `fbuild-daemon` **and** its `__fbuild-spawn-helper`, tracing
`execve`/`wait4` only, across 8 deploys. Each deploy spawns exactly three
esptool processes; their child lifetimes are flat to a few centiseconds:

| step | what it is | trials | min-median-max |
|---|---|---|---|
| `<esptool> version` | CLI-generation probe (`probe_esptool_generation`) | 8 | 0.17-0.18-0.18 s |
| `<esptool> flash-id` | flash-size preflight from #1993, `--after no-reset` | 8 | 0.61-0.62-0.63 s |
| `<esptool> write-flash` | the write, attaching `--before no-reset` (#2284) | 8 | 3.55-3.56-3.58 s |
| **all three esptool children** | | 8 | **4.34-4.36-4.37 s** |
| CLI + daemon + artifact IO | wall minus the three children | 8 | ~0.78 s (traced wall 5.13-5.16 s) |

Read the last row with care: strace itself costs ~0.38 s per deploy here
(untraced median 4.76 s vs traced 5.15 s), so the non-esptool part of a
normal deploy is ~0.4 s, and the traced run does **not** say the CLI got
slower.

Inside `write-flash`'s 3.56 s, esptool's own printed costs account for 2.6 s
(bootloader 0.4 s, `partitions.bin` 0.0 s, `firmware.bin` 2.2 s at
1,030-1,039 kbit/s), so ~0.96 s is connect/sync + the baud change + flash-size
configuration + the read-back verify + the closing hard reset. Nothing in the
budget is a multi-second mystery any more.

**3. The `version` probe ran per deploy (now memoized).** 0.18 s of every
deploy (3.8% of the median) used to be a fresh `esptool version` subprocess
whose only job is to pick the v4-vs-v5 flag spelling
(`crates/fbuild-build-esp/src/esp32/orchestrator/packages.rs`,
`probe_esptool_generation`). The answer only changes when the binary does, and
it is the **daemon** that resolves the deploy esptool (the CLI spawns no
`esptool` child at all — tracing the CLI alone shows one `execve`, its own), so
the verdict is now memoized in
`crates/fbuild-build-esp/src/esp32/orchestrator/esptool_generation_cache.rs`
against a `(path, mtime, length)` stamp: an upgraded or rebuilt esptool is
probed again, and a failed probe is never memoized (a transient spawn failure
cannot pin the v4 fallback for the daemon's life).

Measured on `origin/main` `8479db8c` (old) vs the memoized branch, release
binaries both, ESP32-C6FH4 (4 MB) on `/dev/ttyACM1`, host 1-min load 2.3-3.5
on 16 cores. The two binaries cannot share a daemon (the CLI adopts a running
daemon and only warns about the checkout mismatch), so each arm got its own
daemon — started, primed twice, then 20 trials — and the daemon was stopped
between blocks so no trial ran against the other arm's daemon:

| arm | trials | min | median | max | stdev | failures |
|---|---|---|---|---|---|---|
| `8479db8c` (probe per deploy) | 20 | 4.75 | 4.787 | 5.24 | 0.137 | 0 |
| memoized | 20 | 4.67 | 4.686 | 4.72 | 0.013 | 0 |

All 40 trials exited 0 with 3x `Hash of data verified.` The saving is the
probe's own cost minus noise: -0.101 s of the median (-2.1%), and the memoized
arm is far tighter (stdev 0.013 s vs 0.137 s) because a Python interpreter
start is no longer in the flash path. The mechanism is visible in the spawn
count: `strace -f` on the daemon **and** its `__fbuild-spawn-helper` counts 3
`esptool` execve per deploy on the old binary (`version`, `flash-id`,
`write-flash`) and 2 on the memoized one (`flash-id`, `write-flash`).

#### Post-merge re-verification on `5077d90f` (2026-12-07)

The table above compares the branch against `8479db8c`. After #2295 merged,
the same fixture was re-measured on the merged commit itself: `origin/main`
`5077d90f`, release binaries from that tree (`fbuild 2.5.57+git.5077d90f00ab`),
one daemon primed twice, then 20 trials, host 1-min load 5.3-9.4 on 16 cores
(a release build of those binaries landed just before, so this host is busier
than the 2.3-3.5 of the table above — compare medians only within a run):

| trials | min | median | max | stdev | failures |
|---|---|---|---|---|---|
| 20 | 4.683 | 4.725 | 4.769 | 0.024 | 0 |

All 20 trials exited 0 with 3x `Hash of data verified.` The first deploy after
the daemon starts was 5.46 s — it still pays the one-time `version` probe, so
prime before timing. `strace -f` on the daemon plus its
`__fbuild-spawn-helper` over 2 deploys counted **4 `esptool.py` execve = 2 per
deploy** (`flash-id`, `write-flash`): the third child is gone on the merged
tree, not only on the branch. The +39 ms over the branch arm is the host-load
difference (stdev 24 ms here vs 13 ms there), not a regression — the spawn
count is the load-independent evidence. Refusal case `esp32c6_8mb`: exit 1 in
1.45 s, naming `board_upload.flash_size = 4MB`, nothing written. Boot proof
after a matching deploy: `fbuild-boot-proof up` plus 7 ticks in a 6 s read.

Reproduce the timing series (from this directory, binary built as above):

```bash
for i in $(seq 70); do
  /usr/bin/time -f "trial$i elapsed=%e" $F deploy -e esp32c6_4mb -p "ser=<usb-serial>"
done
```

`/usr/bin/time` prints the exit status inside the same line on a failure, so
grep it out before trusting a number (`2>&1 | grep elapsed`).

### Recorded run 2026-12-24 (boot proof needs its own reset)

Same procedure and the same committed fixture, re-run on `origin/main`
`e6ac1112` with release binaries built from that commit
(`fbuild 2.5.60+git.e6ac111200ff`), ESP32-C6FH4 (4 MB) on `/dev/ttyACM2`,
USB serial `8C:BF:EA:CF:87:B4`, `firmware.bin` 289,456 B as esptool reports
the written image, host 1-min load 4.39/6.76/9.63 on **128** cores (this host
is no longer the 16-core box the older tables were taken on — read the load
column, not the core count).

| case | env | exit | elapsed | notes |
|---|---|---|---|---|
| refusal | `esp32c6_8mb` | 1 | 1.44 s | names `board_upload.flash_size = 4MB`; nothing written |
| deploy x12 | `esp32c6_4mb` | 0 | 4.84-4.90 s | every trial exactly 3x `Hash of data verified.`, no flash-size warning |

Twelve consecutive trials of the same image on one daemon lifetime:

| statistic | value |
|---|---|
| fastest / median / slowest | 4.84 s / 4.87 s / 4.90 s |
| mean / stdev | 4.871 s / 0.016 s |
| trials under 5 s | 12 |
| refusals (`esp32c6_8mb`) | 1.44 s, exit 1, nothing written |
| port renumbering | none: `/dev/ttyACM2` before and after all 13 flashes |

The esptool phases are flat across the twelve logs, which is what makes the
0.06 s spread a property of this binary and host state rather than of the
flash: bootloader 19,872 B in 0.4 s (409.3-424.7 kbit/s), `partitions.bin`
3,072 B in 0.0 s, `firmware.bin` 289,456 B in 2.3 s (1013.0-1026.4 kbit/s).
Builds: the `esp32c6_8mb` image cold in 92.8 s, the `esp32c6_4mb` image warm
in 3.2 s. If you quote a number, quote the median with the trial count.

**The receipt is not the boot proof, and neither is a read right after the
deploy.** Immediately after a single `fbuild deploy -e esp32c6_4mb` that ended
`Hard resetting via RTS pin...` + `deploy succeeded (full flash)`, an
`fbuild serial probe read /dev/ttyACM2 --seconds 6` returned **0 bytes**, and
so did a pyserial open with `dtr = True`. One explicit
`fbuild reset -p "ser=8C:BF:EA:CF:87:B4"` later the same port answers

```
fbuild-boot-proof up
fbuild-boot-proof tick
```

(the `up` line then 6 ticks inside the 6 s window, and 4 ticks in a 3 s
window). So on this USB-Serial/JTAG part the deploy's own post-flash reset did
not leave the application talking to the host, while a follow-up reset did —
recorded here because the archived rows above read as if the deploy's reset
were enough. Treat an empty read as *not yet proven*, never as a failed
deploy, and take the boot proof after an explicit reset. (The sketch itself is
fine: the next deploy of the identical image booted the same `up` line.)

**Resolved by FastLED/fbuild#2628.** The write that skips its own bootloader
reset left DTR asserted, so esptool's final RTS pulse reset nothing and the
chip stayed in the flasher stub. fbuild now starts the application itself after
such a write. On the same board (`8C:BF:EA:CF:87:B4`, 2026-12-24, debug
binaries, loaded host), alternating two images and listening for 4 s with no
extra reset: before the fix the application answered after 0 of 4 deploys,
after it 12 of 12. Runs recorded above this paragraph still needed the
explicit reset.
