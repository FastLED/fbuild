# CLI Reference

`fbuild` accepts either `fbuild <subcommand> <project-dir>` or
`fbuild <project-dir> <subcommand>` for project-oriented commands.

Global options:

| Option | Description |
|---|---|
| `-e`, `--environment <env>` | Select a `platformio.ini` environment. |
| `-v`, `--verbose` | Print more detail. |
| `-p`, `--port <port>` | Select a serial port. |
| `-c`, `--clean` | Clean before deploy when used by deploy-compatible paths. |
| `--monitor[=<flags>]` | Attach monitor after deploy. |
| `--timeout <secs>` | Set monitor/emulator timeout where supported. |
| `--halt-on-error <regex>` | Stop monitor/emulator on an error pattern. |
| `--halt-on-success <regex>` | Stop monitor/emulator on a success pattern. |
| `--expect <regex>` | Require a pattern in monitor/emulator output. |
| `--platformio` | Use PlatformIO compatibility mode where supported. |
| `--shrink[=<mode>]` | Flash-size reduction mode: `auto`, `off`, `safe`, `aggressive`, or `printf`. |
| `--no-shrink` | Disable all shrink optimizations. |
| `--fix-win` | Enable Windows long paths with UAC approval, then exit without building. |

On Windows, interactive startup offers long-path repair when needed. Declining
the offer or cancelling UAC snoozes it for seven days. `fbuild --fix-win` remains
available during the snooze. In CI and with redirected input or stderr, builds
use the short-path fallback when long paths are disabled. See
[Windows long paths](../getting-started/README.md#windows-long-paths) for cache
overrides, restart behavior, and remaining tool limits.

## Core Workflows

### `fbuild build`

Compile firmware.

```bash
fbuild build
fbuild build -e uno
fbuild build --clean
fbuild build --verbose
fbuild build --project-dir /path/to/project
```

Common options include `--clean`, `--jobs`, `--quick`, `--release`,
`--platformio`, `--dry-run`, `--target compiledb`, `--symbol-analysis`,
`--no-timestamp`, `--output-dir`, `--shrink`, and `--no-shrink`.

### `fbuild clean`

Remove project outputs without compiling or deploying. `sketch` removes only
the selected environment/profile build directory. `all` also removes the exact
matching reusable framework-cache entries. `cache` stops the current-version
daemon and any other live `fbuild-daemon` processes that verifiably own the
same cache root — including legacy pre-#1159 daemons — then takes exclusive
ownership of the cache root, deletes only the active dev/prod mode's
`<fbuild_root>/zccache` compiler-object store, and restarts the daemon.
Installed packages, platforms, frameworks, toolchains, and downloaded fbuild
archives are retained.

The command refuses `cache` while a build operation is active, so the compiler
store is never removed from underneath a build, and refuses if the running
daemon's identity or mode doesn't match the target cache root. It attempts to
restore daemon availability even if cache removal fails.

```bash
fbuild clean sketch
fbuild clean sketch examples/Blink -e uno --quick
fbuild clean all -e esp32dev --release
fbuild clean cache examples/Blink -e uno --release
```

The scope is required; `--quick` and `--release` are mutually exclusive and
default to the release profile. Unlike `sketch` and `all`, `cache` has global
scope within the active fbuild mode and affects compiler-cache hits for every
project using that mode.

### `fbuild deploy`

Build and flash firmware, or deploy an existing build with `--skip-build`.

```bash
fbuild deploy
fbuild deploy -e esp32s3 --port COM5
fbuild deploy --clean
fbuild deploy --monitor
fbuild deploy --monitor="--timeout 60 --halt-on-success \"TEST PASSED\""
```

#### FastLED Link (pilot)

Use a controller with the Link updater, Wi-Fi provisioning and two OTA slots.
Sign in at the GitHub verification page shown by the CLI. Each sign-in lasts
seven days. Pair once by transferring the one-time code to the controller
through a trusted physical connection within ten minutes.

```bash
fbuild login
fbuild link pair kitchen
fbuild link list
fbuild deploy -e esp32c6 --ota kitchen
fbuild deploy -e esp32c6 --ota @zach/kitchen
fbuild deploy -e esp32c6 --ota fastled.dev/@zach/kitchen
fbuild logout
```

Replace `zach` with your own GitHub login. Signing out leaves controllers
paired. Use `fbuild link unpair kitchen` to revoke a controller. The default
origin is `https://fastled.dev`. For a pilot or self-hosted service, set
`FBUILD_LINK_URL` to the trusted HTTPS origin before login and keep that
setting for subsequent commands. The private dashboard is at `/link`.

`fbuild link <host>` signs in to any compatible Link server: a bare host means
HTTPS (`fbuild link lights.example.org`), and only a loopback test server may
name `http://`. The CLI prints the selected origin before it opens the browser
and remembers it after a successful sign-in, so later `fbuild link ...`
commands and `--ota` deploys keep using it.

Origin precedence is: the `fbuild link <host>` argument, then `FBUILD_LINK_URL`,
then the last successful selection, then `https://fastled.dev`. To switch back,
run `fbuild link fastled.dev` or unset `FBUILD_LINK_URL`. A failed or cancelled
sign-in leaves the previous selection and its session untouched, and a saved
session is never sent to a different origin: the CLI asks you to sign in again.
A deploy target may name its server (`--ota lights.example.org/@zach/kitchen`).
A target that names a server other than the selected one is refused.

By default the daemon offers the image on TCP port 8131 on its private
IPv4 interface. LAN transfers use an unguessable URL over plaintext HTTP.
Only use this mode on a trusted LAN. Set `FBUILD_LINK_RELAY=1` for HTTPS
relay only. An unreachable listener also allows the device to request a
relay. Success requires the device to report a different boot identifier
and the expected SHA-256 of the running application within three minutes.
An ordinary HTTP OTA sketch needs a Link client before it can receive jobs.

#### Direct HTTP OTA

For an ESP32 running FastLED HTTP OTA on a trusted LAN, use the device URL.
Provision the board over USB first with two OTA app slots and OTA metadata.
Keep Wi-Fi and the updater in each new sketch so the next update can reach it.

```bash
fbuild deploy -e esp32c6 --ota http://lights.local
fbuild deploy -e esp32c6 --skip-build --ota http://lights.local --ota-password-stdin < password.txt
```

The CLI checks the update page, uploads the application binary to `/update`,
then checks that the service returns. FastLED requires the username `admin`
(the default). Use `--ota-user` for a compatible server with a different user.
A 401 triggers a masked prompt in a terminal. Open endpoints need no password.
For automation, supply one line via stdin, including an explicit blank line for
a blank password. Plain HTTP sends credentials and firmware unencrypted.
Use HTTPS when the device supports it. A successful reconnect establishes
reachability only. Check a build-specific indicator to confirm the new version.
If the device stays offline, recover over USB.

Common options include `--port`, `--clean`, `--monitor`, `--timeout`,
`--halt-on-error`, `--halt-on-success`, `--expect`, `--no-timestamp`,
`--skip-build`, `--baud`, `--to device|emu|emulator`, `--emulator`,
`--output-dir`, and `--lease-id`.

`--lease-id <lease-id>` deploys on a board reserved by an explicit device lease
(see [workflow leases](#workflow-leases)). It is the id printed by
`fbuild device lease`. Without it, a deploy against another client's exclusive
lease is refused with `409 Conflict` before the competitor's serial session is
preempted, so a second checkout can no longer replace firmware between the
holder's flash and its validation (FastLED/fbuild#1864).

On Windows an RP2040/RP2350 deploy exits `3` when the firmware was flashed but
the board then failed USB enumeration (problem code 43 at the board's own
physical port). The response has `success: false` and
`usb_recovery.flash_completed: true`: the target needs recovery, not another
flash. A runtime port that is only slow or absent, with no such failure, stays a
success with an empty `FBUILD_DEPLOY_PORT=` (FastLED/fbuild#1331).

`--transport picotool|uf2|swd` selects the RP2040/RP2350 deploy transport
(FastLED/fbuild#1162, #1423). `swd` skips the target's USB stack entirely and
flashes the build's ELF through a CMSIS-DAP probe with probe-rs, so it is the
only transport that reaches a board whose firmware wedged before USB bring-up;
`--port` is unused there, and a missing probe fails with probe-rs's own
`No probes were found` diagnostics instead of falling back to a USB transport. Before either transport runs, fbuild tries the normal
1200-bps CDC touch. If no BOOTSEL endpoint appears and the selected runtime
port supplied an exact VID, PID, and USB serial, fbuild asks the Pico SDK
application reset interface to enter BOOTSEL, then reacquires it. Windows uses
the exact healthy WinUSB reset interface mapped to the selected CDC identity;
other hosts fall back to managed
`picotool reboot -u --vid 0x<vid> --pid 0x<pid> -f`. Picotool derives the
runtime serial from the opened application device, and refuses a forced command
when that VID/PID is ambiguous. fbuild never emits an unscoped reset request.

`picotool` is the default transport: fbuild tries the target-bound PICOBOOT
vendor interface first (Windows preflight checks for a missing WinUSB driver,
then a bounded `picotool info` probe and `picotool load -x`) and falls back to
BOOTSEL mass-storage. `uf2` preserves the mass-storage-first order with
picotool as the fallback. The picotool load timeout defaults to 60s and is
configurable with `FBUILD_RP2040_PICOTOOL_TIMEOUT_SECS`.

### `fbuild buildfs`

Build a flash filesystem image (LittleFS or SPIFFS) from the project's `data/`
directory — the fbuild equivalent of PlatformIO's `buildfs` target
(FastLED/fbuild#1358).

```bash
fbuild buildfs
fbuild buildfs -e esp32s3
fbuild buildfs --check-only
fbuild buildfs --partitions partitions_custom.csv --output fs.bin
```

Inputs are the files under `data/` (or `data_dir` from `platformio.ini`).
fbuild blob pointers (`.fetch`, and the legacy JSON `.lnk`) are resolved and
packed under their projected name; the pointer itself never ships. Plain-text
`.lnk` files are FastLED's on-device asset links, so they ship as ordinary
data. A pointer that fails to parse is an error rather than a file the device
would receive instead of its content.

The filesystem partition's offset and size come from the board's partition CSV
(`board_build.partitions`, else the framework's `default.csv`; override with
`--partitions`). The image is sized to that region, and an oversized `data/`
fails here — before any image tool runs — instead of failing to mount on the
device:

```
data/ does not fit the 'spiffs' filesystem partition: needs ~1581056 bytes,
partition holds 1441792 (over by 139264 bytes). ...
```

The format defaults to the partition's subtype; `--filesystem littlefs|spiffs`
overrides it and warns when the two disagree, since the firmware mounts what
the partition table declares. `mklittlefs`/`mkspiffs` are resolved from the
PlatformIO package directory, then `PATH`; `--tool <path>` pins one.

The image lands in the environment's build directory (`<build>/<filesystem>.bin`)
and `--check-only` reports the size plan without running the tool.

#### RP2040 (arduino-pico)

An RP2040 project has no partition CSV: arduino-pico's own `boards.txt`
declares the filesystem bounds per `flash` menu option. `fbuild buildfs` reads
them through the same loader the build uses, so the image region and the
firmware's `FS_START`/`FS_END` defines cannot disagree:

```ini
[env:rpipico]
platform = raspberrypi
board = rpipico
board_build.filesystem_size = 0.5m
```

```bash
fbuild buildfs -e rpipico      # -> .pio-equivalent build dir/littlefs.bin, 512 KB
```

arduino-pico ships one filesystem driver, so `--filesystem=spiffs` is refused
rather than silently building littlefs. A board whose selected flash menu
reserves no filesystem (`fs_start == fs_end`, the 2 MB Pico default) fails with
the byte sizes and the `board_build.filesystem_size` knob to set; without a
volume there is nowhere for `data/` to mount. `fbuild uploadfs` writes the image
as UF2 blocks into the board's mounted ROM BOOTSEL volume at the absolute
`build.fs_start` address — the same address the firmware's `FS_START` mounts.

#### ESP8266 (arduino-esp8266)

An ESP8266 module has no partition table either. Its flash layout comes from the
`eesz` "Flash Size" menu option in arduino-esp8266's `boards.txt`, which names a
linker script; `fbuild buildfs` reads that script and takes the region *and* the
filesystem geometry from it. Those are the same symbols the firmware links
against (`_FS_start`, `_FS_end`, `_FS_block`, `_FS_page`), so the image cannot
be sized or formatted differently from the volume the device mounts:

```ini
[env:nodemcuv2]
platform = espressif8266
board = nodemcuv2
board_build.eesz = 4M2M      ; FS:2MB -> eagle.flash.4m2m.ld
```

```bash
fbuild buildfs -e nodemcuv2  # -> 2072576-byte littlefs image at 0x40400000
```

The block/page size is the script's own (`_FS_block`/`_FS_page`, 8192/256 for a
4 MB layout), never the ESP32 builder's 4096/256 — an image formatted with the
wrong geometry would not mount. LittleFS is the default (SPIFFS is deprecated
upstream); `--filesystem spiffs` builds a SPIFFS image instead. A script that
declares no `_FS_start`/`_FS_end` (or omits `_FS_block`/`_FS_page`) is an error
naming `board_build.eesz`, rather than a guessed region. `--filesystem` and the
`board_build.flash_ld` override behave as elsewhere. `fbuild uploadfs` writes
this image too: the device offset is the script's `_FS_start` minus the
`0x40200000` flash mapping (0x200000 for a 4M2M `nodemcuv2`).

### `fbuild uploadfs`

Flash that image to the filesystem partition — the fbuild equivalent of
PlatformIO's `uploadfs` target (FastLED/fbuild#1358).

```bash
fbuild uploadfs
fbuild uploadfs -e esp32s3 --port /dev/ttyACM0
fbuild uploadfs --image build/littlefs.bin --no-build --verify
fbuild uploadfs --verify --json
```

The offset comes from the same layout `buildfs` sizes the image with — a
partition CSV on ESP32, the `_FS_start`/`_FS_end` pair the firmware links
against elsewhere — so the image is written exactly where the firmware mounts
it; there is no offset flag to get wrong. A missing image is built first (PlatformIO's `uploadfs`
implies `buildfs`) unless `--no-build` asks for the existing file as-is, and an
image larger than the partition is refused before the flasher runs.

The flash goes through the same `esptool` deployer `fbuild deploy` uses, with
the board's own flash mode/frequency/size and the esptool the build resolved. The
board is leased from a running daemon until the command exits. A board another
workflow has leased is refused; pass `--lease-id <id>` if the lease is yours.
With no `--port`, the only detected serial port is used; several ports is an
error naming them, never a guess.

`--verify` reads the region back with `esptool verify-flash` after writing, so
success means the device holds exactly this image rather than only that esptool
exited zero.

ESP8266 goes over the same esptool serial transport, with `--chip esp8266`; an
ESP8266 build does not provision an esptool fbuild can drive (its platform pins
the v4 source package), so that upload uses `FBUILD_ESPTOOL_PATH` when set, else
the managed v5 esptool, else an `esptool` on `PATH`.

RP2040 is a different transport again: the region cannot be written over a serial
port, so put the board in BOOTSEL mode (hold BOOTSEL while plugging it in) and
run `fbuild uploadfs -e rpipico`. fbuild encodes the image as UF2 blocks whose
first block addresses `build.fs_start` and writes them to the single mounted
`RPI-RP2` volume as `NEW.UF2`; the ROM programs QSPI, then ejects the volume,
which is the write's confirmation. There is no `--port` (BOOTSEL is mass storage,
not a serial port) and no `--verify`: a region can only be read back over
PICOBOOT, so `--verify` is refused instead of reported as unverified. Two mounted
Pico volumes are an error naming both, never a guess.

Environments without a flashable filesystem are a clear error: AVR has only
EEPROM, and Teensy 4.x's `LittleFS_Program` is runtime-only, wiped by every
re-upload.

### `fbuild monitor`

Attach to serial output.

```bash
fbuild monitor
fbuild monitor -e uno --port COM3 --baud 115200
fbuild monitor --timeout 60 --halt-on-error "TEST FAILED" --halt-on-success "TEST PASSED"
fbuild monitor --lease-id 7a3bf83c-4e00-4d81-b95e-62f02b8840de
```

`--lease-id` attaches (and writes) under that workflow lease; without it a
board reserved by another workflow's exclusive lease refuses the attach.

### `fbuild test-emu`

Build and run firmware in an emulator, then exit with the emulator result.

```bash
fbuild test-emu . -e uno
fbuild test-emu tests/platform/esp32s3 -e esp32s3 --emulator qemu --timeout 10
```

See [emulator testing](../guides/emulator-testing.md) for backend rules and
known limitations.

## Device And Daemon Operations

| Command | Purpose |
|---|---|
| `fbuild reset` | Reset a device without flashing. |
| `fbuild device list` | List connected devices. |
| `fbuild device status <port>` | Show detailed device status. |
| `fbuild device lease <port>` | Acquire a device lease. |
| `fbuild device release <port>` | Release your leases on a device; `--lease-id <id>` for one lease, `--force` for everyone's. |
| `fbuild device take <port> --reason <text>` | Preempt the current holder. |
| `fbuild device require-lease [on\|off]` | Show or change whether a board may only be used under a lease (off by default). |
| `fbuild daemon status` | Show daemon status, including the daemon's resident memory and peak (`Memory:` line; omitted on hosts that cannot report it — FastLED/fbuild#1785). |
| `fbuild daemon stop` | Stop the daemon gracefully. |
| `fbuild daemon restart` | Restart the daemon. |
| `fbuild daemon list` | List running daemon instances. |
| `fbuild daemon kill [--pid <pid>] [--force]` | Kill one daemon process. |
| `fbuild daemon kill-all [--force]` | Kill all daemon processes. |
| `fbuild daemon locks` | Show project and serial locks. |
| `fbuild daemon clear-locks` | Clear stale locks. |
| `fbuild daemon cache-stats` | Show disk cache statistics. |
| `fbuild daemon gc` | Run disk cache garbage collection. |
| `fbuild daemon monitor` | Tail daemon logs. |
| `fbuild show daemon` | Show daemon logs. |
| `fbuild purge` | Purge cached packages or run `--gc`. |

### When the daemon disappears

The daemon embeds the compiler cache, and that cache ends the *process* — not
the request — when a lock guard is held past its budget. A build, deploy or
monitor caught by such an abort therefore sees only a dead connection. fbuild
attributes it from the holder report the watchdog writes immediately before
terminating, appending the guard, how long it was held, its budget, the
acquisition site and the number of queued waiters, and stating that this is the
cache-watchdog failure class rather than a device, firmware, upload or build
error. The in-flight operation is interrupted and must be retried once a daemon
is serving again. The next daemon start repeats the previous process's last
abort report next to its stale-PID warning, so the cause survives in the log.

### Workflow leases

`fbuild device lease <port> --lease-type exclusive --track-serial` reserves the board for
the workflow that acquired it. Every mutating device operation — deploy, reset,
and the serial write path (`fbuild monitor`, the Python serial session, the
`/ws/serial-monitor` `write` frame) — is refused for a caller that does not
present the lease id with `--lease-id`, and the refusal names the lease, its
holder, and both escape hatches (present the id, or release it). The serial
check runs at attach — before the port is opened — and again on every write, so
a lease taken by another workflow after a session attached still stops the
bytes. Read-only monitoring is unaffected, and
`fbuild device take <port> --reason <text>` still forces a takeover. A tracked
lease follows the USB serial number across port renumbering: a queued
`--lease-wait` workflow moves with the board instead of waiting on a port that no
longer exists, and a caller still naming the pre-renumber port is told the new
one (with the lease holder) rather than being admitted past the lease.

Every exclusive lease records an owner: a process id with its start time, the
directory the command ran in, and an optional `--owner-label`. The daemon refuses
a lease or takeover without a running owner process. `fbuild device lease` exits
at once, so its own pid would be useless; it names the nearest parent process
that is not a shell or a launcher such as `uv`, and prints which one it chose.
Pass `--owner-pid <pid>` to name another. `fbuild device list` shows the owner,
description and expiry of every exclusive lease.

**A lease ends when its owner process exits**, when `--ttl-seconds` runs out, or
when it is released, whichever comes first. The start time keeps a reused pid
from holding a board. A script that leases a board for work that outlives it
must therefore pass the `--owner-pid` of a process that lives long enough.

`fbuild device release <port>` releases only the leases of the calling owner: the
same process and the same `--owner-label`. Agents that share one process must use
labels to be told apart. The command fails if someone else holds the board, unless
`--force` is given. To release one lease, even while the board is unplugged, use
`fbuild device release <port> --lease-id <id>`. `device take` accepts
`--description` and `--ttl-seconds`, and prints the new lease id and the owner it
took the board from. `lease`, `release` and `take` exit non-zero when refused.

Exclusive leases survive daemon restarts within the same cache root, and the same
rule then decides whether they still hold. A lease saved by an fbuild that did not
record owners has none, and lasts until it is released or expires. A CLI that old
cannot lease or take a board from a newer daemon; the refusal says to upgrade.

#### Requiring a lease

By default a board that nobody has leased can be used by anyone, and a single user
with one board never needs a lease. On a machine that several agents share,
`fbuild device require-lease on` refuses every operation that does not present the
board's exclusive lease: deploy, reset, `fbuild monitor`, serial attach and write,
the Python API, `fbuild debug` and `fbuild serial probe read`. The refusal prints
the lease command to run. `fbuild uploadfs` takes its own lease. `fbuild port
doctor` skips its check that a port can be opened.

The setting belongs to the daemon's cache root, applies to all its clients at
once, and survives daemon restarts. `--lease-wait` does not wait under it, because
waiting does not give the caller a lease. A deploy that uses no serial port (a
BOOTSEL volume, a debug probe) must present any active lease. A board is always
checked under the exact port name that was given, so use the name that
`fbuild device list` shows.

This is a rule between cooperating programs, not access control. Anyone on the
machine can turn it off, copy a lease id from `device status`, or open the port
with another program. OTA updates over the network are not covered.

Fail-fast is the default. `fbuild deploy --lease-wait <seconds>` instead joins a
per-port FIFO queue: the deploy waits for the holder to release, then proceeds in
ticket order, so two checkouts can take turns on one board without a retry loop.
The wait happens before preemption/reset/open, so a queued workflow never
disturbs the holder's session or firmware. Ordering is deterministic (a waiter
is admitted only at the head of the queue), the queue is per device, and a
cancelled/timed-out waiter removes itself and promotes the next one. The holder
under its own `--lease-id` is never queued. On timeout the error reports the
queue position, the holder and the elapsed wait, and states that the board was
not reset, closed or flashed.

## Diagnostics And Analysis

| Command | Purpose |
|---|---|
| `fbuild symbols <elf-or-project>` | Per-symbol bloat analysis. See [symbols.md](../symbols.md). |
| `fbuild bloat <input>` | Shorthand for the per-symbol report (`fbuild symbols <input>`) with its default options. Writes `report.json` + `report.md` to `<project>/.fbuild/build/<env>/bloat-report/` when neither `--json` nor `--output-dir` is given. |
| `fbuild bloat graph <input> --symbol <name>` | Render a Graphviz back-reference graph. An unknown symbol (exit `1`) or an ambiguous one (exit `2`) is an error. |
| `fbuild bloat lookup <input> --symbol <name> [--json]` | Inspect one symbol's size and references. `--json` writes one `{status, query, matches}` envelope to stdout; exit `0` hit, `1` miss, `2` ambiguous. See [symbols.md](../symbols.md). |
| `fbuild lib-select` | Debug LDF-style library selection. |
| `fbuild clangd-config [--editor vscode\|zed] [--refresh]` | Emit `.clangd` (editor-neutral) plus per-editor project config (`.vscode/*` or `.zed/*`). `--editor` selects the emitter (default `vscode`); `--refresh` forces `compile_commands.json` regeneration even if it already exists. |
| `fbuild ide [project_dir] [-e <env>] [--no-launch]` | Open the project as an IDE workspace on stock Zed. See [`fbuild ide`](#fbuild-ide) below. |
| `fbuild ide select [project_dir] [-e <env>]` | Interactively (or with `-e`) choose the environment used for the IDE config, persist it, and regenerate. |
| `fbuild plotter [-p <port>]` | Open the Serial Plotter in a native desktop window. See [`fbuild plotter`](#fbuild-plotter) below. |
| `fbuild build-progress` | Open the daemon-served Build Progress web page in the default browser. See [`fbuild build-progress`](#fbuild-build-progress) below. |
| `fbuild boards` | Open the daemon-served, read-only Board Manager web page in the default browser. See [`fbuild boards`](#fbuild-boards) below. |
| `fbuild fqbn <FQBN> [--version <v>] [--arduino-data-dir <dir>] [--json] [--recipe <key>] [--prop k=v] [--sources] [--sketch <file> [--library-root <dir>]] [--compile <file> --object <file> [--run] [--include <dir>]] [--archive <core.a> --object <obj>...] [--link <name>.elf --object <obj>... [--core-archive <core.a>]] [--objcopy <name>.elf] [--upload <image> --port <port> [--protocol <p>] [--upload-verbose]] [--sketch <dir>/<name>.ino --build <DIR>] [--run]` | Resolve an Arduino FQBN against installed packages and print the normalized board/platform properties, optionally expanding one `platform.txt` recipe into the command it names, listing the core library's sources, discovering the sketch's libraries, compiling one translation unit, building the core archive, linking an executable, converting the ELF into the package's firmware images — or running the whole build. See [`fbuild fqbn`](#fbuild-fqbn) below. |
| `fbuild libraries [project_dir] [-e <env>]` | Open the daemon-served, read-only Library Manager web page for this project/environment's declared `lib_deps`. See [`fbuild libraries`](#fbuild-libraries) below. |
| `fbuild clang-tidy` | Run clang-tidy against project sources. |
| `fbuild iwyu` | Run include-what-you-use analysis. |
| `fbuild clang-query` | Run a clang-query matcher. |
| `fbuild lnk pull [--materialize [--materialize-dir <DIR>] / --in-place]` | Fetch every blob pointed at by a `.fetch` (or legacy `.lnk`) into the cache; `--materialize` also writes the blobs out as normal files (the build tree, an explicit directory, or beside each pointer). |
| `fbuild lnk check` | Verify cached blobs still match their recorded sha256. |
| `fbuild lnk add <url>` | Create a `.fetch` manifest for a remote blob (FastLED/fbuild#1369). |
| `fbuild mcp` | Start the MCP server for AI assistant integration. |

### `fbuild ide`

Open (or configure) a project as an IDE workspace on stock Zed
(FastLED/fbuild#1076 Phase 1). This installs the project's declared
dependencies, refreshes `compile_commands.json`, writes the same
editor-neutral `.clangd` as `fbuild clangd-config --editor zed`, merges an
fbuild-owned `.zed/tasks.json`, and — unless `--no-launch` is given —
launches Zed.

```bash
fbuild ide                       # current dir, resolved env, launches Zed
fbuild ide tests/platform/uno -e uno
fbuild ide --no-launch            # generate/refresh config only
fbuild ide select                 # interactive environment picker
fbuild ide select -e esp32dev     # non-interactive: pick esp32dev directly
```

Environment resolution, in order: an explicit `-e`, then the environment
persisted by a previous `fbuild ide` / `fbuild ide select` run
(`<project>/.fbuild/ide_state.json`), then `platformio.ini`'s default
environment.

Generated/updated files:

- `compile_commands.json` — regenerated on every `fbuild ide` invocation
  (equivalent to `fbuild build -t compiledb`). Machine-specific (absolute
  paths) — **recommend adding it to `.gitignore`**.
- `.clangd` — editor-neutral, safe to commit.
- `.zed/settings.json` — merge-don't-clobber (maps `.ino` to C++, sets
  `lsp.clangd.binary.arguments`); safe to commit.
- `.zed/tasks.json` — merge-don't-clobber: fbuild only replaces tasks whose
  label starts with `"fbuild: "` (Build, Build (clean), Deploy, Deploy +
  Monitor, Monitor, Reset, Serial Plotter, Build Progress, Board Manager,
  Library Manager, Select environment); any other
  task you've added is left untouched. Safe to commit.
- `.fbuild/ide_state.json` — the persisted environment choice. Local
  developer state; recommend `.gitignore`.
- `.zed/debug.json` — merge-don't-clobber, **only written when the
  environment's board resolves to a probe-rs-supported chip** (see
  "Debugging" below). Safe to commit.

If `zed` isn't found on `PATH` or in the usual per-OS install locations,
`fbuild ide` still generates/refreshes every file above and exits
successfully — it just prints install guidance (`winget install Zed.Zed`,
`brew install --cask zed`, or <https://zed.dev/download>) instead of
launching the editor. Config generation is the product; launching Zed is a
convenience on top of it.

#### Debugging (FastLED/fbuild#1076 Phase 3, milestone 1)

`fbuild ide` also tries to wire up Zed's debugger for the current
environment. **Milestone 1 covers probe-rs-supported targets only** — RP2040
and RP2350 (probe-rs chip `RP235x`), and a small, deliberately conservative
set of ARM Cortex-M chips (currently: Teensy 4.x — iMXRT1062, probe-rs chip
`MIMXRT1060`, requires the debug pads wired to a probe — plus nRF52840 and
the STM32F103C8 "Blue Pill"; names verified against probe-rs's target files).
ESP32 and AVR are **not** probe-rs targets (ESP32 debugging goes through
OpenOCD, which speaks GDB-remote, not DAP; AVR has no comparable open
debug-adapter story) and are explicitly out of scope for this milestone —
for those environments `fbuild ide` prints a one-line note (`debug config
not supported for <board/mcu> (milestone 1 is probe-rs targets)`) and moves
on. This is a normal, expected outcome, not a failure.

When the environment's board resolves to a mapped chip, `fbuild ide`:

- Writes `.zed/debug.json` with an fbuild-owned entry
  (`"fbuild: Debug (probe-rs attach)"`) that attaches Zed's debugger to a
  TCP DAP server at `127.0.0.1:50101` — the same merge-don't-clobber
  ownership convention as `.zed/tasks.json` (fbuild only ever touches
  entries whose label starts with `"fbuild: "`).
- Adds a `"fbuild: Debug server (probe-rs)"` task to `.zed/tasks.json` that
  runs `probe-rs dap-server --port 50101 --chip <CHIP>`. Run this task
  first (it's a long-lived server), then start the "Debug (probe-rs
  attach)" debug config to connect.

fbuild does **not** install `probe-rs` itself in milestone 1 — install it
yourself (`cargo install probe-rs-tools`, see
<https://probe.rs/docs/getting-started/installation/>). If it's missing,
the debug-server task fails in Zed's terminal panel with probe-rs's own
"command not found" message.

Port `50101` is fixed today (not yet configurable via a flag). The
`program` field in the generated debug entry points at the expected
`fbuild build -e <env>` ELF output location, whether or not it exists yet —
build once before attaching.

### `fbuild debug`

No-probe GDB debugging orchestration (FastLED/fbuild#1144): build → flash →
find the port → launch `gdb` against the exact build's ELF. This is a
separate command from `fbuild ide`'s probe-rs-based `.zed/debug.json`
generation above — `fbuild debug` targets GDB-remote-speaking on-device
stubs (ESP32's native gdbstub) rather than probe-rs's DAP server, and it
launches `gdb` directly instead of wiring up an editor.

```bash
fbuild debug -e esp32dev                  # build, flash, attach gdb
fbuild debug -e esp32dev --no-flash       # attach to the existing build
fbuild debug -e esp32dev --port COM5      # skip port auto-detection
```

Port discovery uses the same selector as `fbuild monitor`: with no `--port`,
the single healthy attached **USB** endpoint is used (host UARTs such as
`/dev/ttyS0` are never auto-selected — they exist on every desktop and are not
boards); with several, every candidate is listed **with the USB serial that
identifies it** so you can pick one with `--port <node>` or, to survive
renumbering, `--port ser=<serial>`.
USB-UART **bridge** ports (CH340/CP2102/FTDI) are as selectable as native
CDC-ACM ones — `gdb`'s `target remote` opens the node, not a USB class — and an
endpoint whose health is known-bad (Windows phantom/problem devnode) is never
selected automatically and is refused even when named.

#### Capability matrix

| Target | Mechanism | Status in `fbuild debug` |
|---|---|---|
| ESP32 family (`espressif32`) | Orchestrates the framework's native IDF/ROM gdbstub — no code injection needed. | **Implemented.** |
| CH32V (`ch32v`) | Injected stub (EBREAK + trap handler, CDC transport). | Planned, not yet implemented — depends on the on-device side in FastLED/soundwave#38. Prints an explanatory message and exits nonzero-but-clean. |
| AVR (`atmelavr`, `atmelmegaavr`) | None. | Honestly unsupported: AVR has no trap architecture to host a debug monitor. Prints an explanatory message and exits nonzero-but-clean. |
| Everything else (ARM Cortex-M families, RP2040, ...) | Per-family DebugMon/BKPT stubs exist but haven't been evaluated for this command. | Not yet supported by `fbuild debug`; see `fbuild ide`'s probe-rs path above for RP2040/RP2350 and the small ARM chip set it covers. |

Unsupported/planned targets never attempt to build or flash — the
capability check runs first and the command exits cleanly (no stack
trace, no partial build).

#### What works today on ESP32, and what's still pending sdkconfig support

The ROM/IDF gdbstub component itself is a stock part of every Arduino-ESP32
build — `fbuild debug` doesn't need to inject anything for it to exist.
What's still pending is *panic-triggers-gdbstub* behavior
(`CONFIG_ESP_SYSTEM_PANIC_GDBSTUB=y`): fbuild's sdkconfig-override story
(`docs/sdkconfig.md`) is a **design proposal, not yet implemented**, so
`fbuild debug` cannot flip that flag for you today. Every invocation
prints an honest readiness note:

- If the project's `sdkconfig`/`sdkconfig.defaults` already sets
  `CONFIG_ESP_SYSTEM_PANIC_GDBSTUB=y`, the note reports it — and also says
  that whether the prebuilt `libesp_system.a` was built with it isn't
  re-checked, so a framework that ignores project sdkconfig edits can still
  print instead of stopping.
- Otherwise (the common case — Arduino-ESP32's framework default is
  `panic=print`), the note says panics only print a backtrace and reboot,
  and names the two things a real ESP32-C6 run measured on 2026-11-30
  (FastLED/fbuild#1144): the panic mode is compiled into the prebuilt
  `libesp_system.a`, so `build_flags = -D
  CONFIG_ESP_SYSTEM_PANIC_GDBSTUB=1` in the environment's `platformio.ini`
  section **does not change it** (identical firmware byte size, and a real
  `abort()` still printed and rebooted), and a live `target remote` from a
  host gdb saw only the console text with no stub answering — so live-break
  attach is **unvalidated**. Getting panic-triggered gdbstub today needs
  the sdkconfig-override layer (or a framework rebuild) to compile that
  library with the option on.

The orchestration half (build/flash/port-discovery/ELF-and-toolchain
resolution/gdb launch) is what this command implements; #1144 stays open
for CH32V's injected stub and `fbuild crashdump`.

#### Mechanics

- **ELF resolution** reuses `fbuild symbols`' discovery
  (`build_info.json` → `.fbuild/build/**/firmware.elf` →
  `.pio/build/**/firmware.elf` → loose `*.elf`), so gdb always gets the
  exact build's symbols.
- **Port discovery**: `--port` wins; otherwise `fbuild debug` asks the
  daemon for the device list (`POST /api/devices/list`) and uses the port
  automatically if exactly one serial device is present, else it asks you
  to pass `--port`.
- **gdb resolution**: prefers deriving `gdb` from the build's own `gcc`
  path (`build_info.json`'s `cc_path`, GCC cross-toolchain naming
  convention: `<prefix>gcc` → `<prefix>gdb` in the same directory), then
  falls back to searching `PATH` for the architecture's conventional name
  (`riscv32-esp-elf-gdb` for RISC-V ESP32 chips, `xtensa-<mcu>-elf-gdb` /
  `xtensa-esp32-elf-gdb` for Xtensa chips). The third rung is a **host**
  `gdb` — plain `gdb` on `PATH` — which is accepted only if it proves it
  knows the target architecture by answering `set architecture
  riscv:rv32` / `set architecture xtensa` with gdb's own success line
  (`The target architecture is set to "..."`). The exit status is not the
  signal: GNU gdb 17.2 answers `set architecture bogusarch` with
  `Undefined item: "bogusarch".` and still exits 0 (measured 2026-12-01),
  so the probe parses the reported architecture. The command prints which
  rung answered, and warns when it used the fallback, because that proves
  architecture support — not a working attach. If no rung resolves, the
  error names what it searched and says what to install: Espressif ships
  the debugger as a **separate package** (`riscv32-esp-elf-gdb` /
  `xtensa-esp32-elf-gdb`). fbuild's own downloaded ESP32 toolchain does
  **not** include it — measured 2026-11-30 on the riscv32-esp-elf toolchain
  a stock ESP32-C6 build uses: 33 binaries in `bin/`, zero gdb (#1144), so
  install the matching package and put its `bin/` on `PATH`.
- **Launch**: `gdb -ex "set serial baud 115200" -ex "target remote <port>"
  <elf>`, spawned interactively with the parent's stdio (so it behaves
  exactly like running `gdb` yourself). On Windows, bare `COMx` names are
  rewritten to `\\.\COMx` for the `target remote` argument.

#### Hardware validation caveat

The capability matrix, argv construction, gdb/ELF resolution, and CLI
parsing are covered by unit tests (`crates/fbuild-cli/src/cli/debug.rs`)
against fake toolchain/project fixtures — no hardware or real `gdb`
required.

The interactive half was exercised end-to-end against a real ESP32-C6
(`303A:1001`, USB-CDC) on 2026-11-30 (FastLED/fbuild#1144): build 204 s,
deploy 274 912 B verified, the sketch booted and `abort()`ed. That run
produced the three findings above and the ELF-discovery fix in #2223;
**no gdb session has yet reached a stub on real hardware**. The toolchain
fbuild downloads carries no gdb, and the host-`gdb` fallback moves the
blocker from "no debugger binary" to "no stub answering": the architecture
probe is real, the attach is not. Install the separate Espressif gdb
package, then treat live attach as unvalidated until a break is actually
reached.

### `fbuild plotter`

Open the dark Serial Plotter in a native desktop window. The page (`GET /plotter` on the daemon,
`crates/fbuild-daemon/web/plotter/index.html`) is a single self-contained
HTML file with no external dependencies: it connects to the existing
`/ws/serial-monitor` WebSocket (the same one `fbuild monitor` uses),
populates its port selector from `POST /api/devices/list`, parses numeric
series out of incoming lines Arduino-Serial-Plotter style
(whitespace/comma-separated numbers, optional `name:value` labels), and
renders a live scrolling line chart on a `<canvas>` — pause/resume, clear,
and a raw-output tail are all built in.

```bash
fbuild plotter                # native window; pick a port in the UI
fbuild plotter --browser      # use the system browser
fbuild plotter --native       # require the native window
fbuild plotter --port COM3    # pins the page to a port and auto-connects
```

The command starts the daemon, opens the viewer beside the CLI and waits
until you close the window. Both modes use the same local daemon URL and
always use the dark theme. If the viewer is missing or fails to start,
the default command warns and tries the browser. Use `--native` to fail
instead. Linux desktop windows require GTK 3 and WebKitGTK 4.1.
For WebKit rendering problems on NVIDIA hardware, try
`WEBKIT_DISABLE_COMPOSITING_MODE=1 fbuild plotter` for that session.

Release wheels include the viewer. For a checkout, build the viewer beside
the CLI with `soldr cargo build -p fbuild-cli --features plotter-window --bin fbuild-plotter`.
Linux source installs include it when pkg-config finds the development
files for GTK 3 and WebKitGTK 4.1.

`fbuild ide`
generates a `"fbuild: Serial Plotter"` Zed task that just runs `fbuild
plotter` (see [`fbuild ide`](#fbuild-ide) above), so the same command works
whether or not you're using Zed.

### `fbuild build-progress`

Open the daemon-served Build Progress web page in the default browser
(FastLED/fbuild#1076 Phase 2, second panel). The page (`GET
/build-progress` on the daemon,
`crates/fbuild-daemon/web/build-progress/index.html`) is a single
self-contained HTML file with no external dependencies. It is built
entirely out of existing, unmodified daemon endpoints:

- `GET /api/daemon/info`, polled every ~2s, for a status header (idle /
  building / deploying / ..., the current operation description, and any
  in-progress dependency install).
- `GET /ws/logs`, the existing daemon-wide broadcast log WebSocket, for a
  live scrolling activity pane with an autoscroll toggle and a clear
  button.

Note this is daemon-wide activity, not a literal line-by-line tail of one
build's compiler output: the build's own NDJSON log stream
(`POST /api/build`) is scoped to the HTTP request that started it and
isn't broadcast to other clients, so a second page can't attach to
"someone else's" in-flight build output without new server-side broadcast
plumbing. `/ws/logs` and `/api/daemon/info` are the observable,
already-broadcast alternative this page uses instead — see the
"Observability reality" comment in
`crates/fbuild-daemon/src/handlers/build_progress.rs` for the full
rationale.

```bash
fbuild build-progress   # opens the page
```

`fbuild ide` generates a `"fbuild: Build Progress"` Zed task that just runs
`fbuild build-progress`, so the same command works whether or not you're
using Zed.

### `fbuild boards`

Open the daemon-served Board Manager web page in the default browser
(FastLED/fbuild#1076 Phase 2, third panel). **Read-only first cut**:
browsing/inspection only, no install/mutation actions. The page (`GET
/boards` on the daemon, `crates/fbuild-daemon/web/boards/index.html`) is a
single self-contained HTML file with no external dependencies. It fetches
the full board list once from `GET /api/ide/boards` — backed by
`fbuild_config::search_boards` over the same embedded PlatformIO-registry
board database `fbuild build`/`fbuild deploy` already use — then filters
and expands rows entirely client-side. `?query=<substring>` also narrows
the endpoint's response server-side (case-insensitive match on id/name),
for programmatic callers.

```bash
fbuild boards   # opens the page
```

Daemon-global — no project context needed, so this command takes no
arguments. `fbuild ide` generates a `"fbuild: Board Manager"` Zed task
that just runs `fbuild boards`.

### `fbuild libraries`

Open the daemon-served Library Manager web page in the default browser
(FastLED/fbuild#1076 Phase 2, fourth panel). **Read-only first cut**:
browsing/inspection only, no install/mutation actions. Unlike `fbuild
boards`/`fbuild plotter`/`fbuild build-progress`, this page is not
daemon-global — it needs a project directory and environment to know
which `platformio.ini` to read.

```bash
fbuild libraries                    # current dir, resolved env
fbuild libraries tests/platform/uno -e uno
```

`fbuild libraries` resolves the project dir the same way `fbuild
build`/`fbuild ide` do (subcommand arg, else the top-level positional,
else `.`) and the environment the same way (`-e`, else
`platformio.ini`'s default environment), then opens `http://127.0.0.1:<daemon
port>/libraries?project=<dir>&env=<env>` — the page reads those two query
params straight back out of its own URL to call `GET
/api/ide/libraries?project=&env=`. Opening the page without `?project=`
(e.g. navigating to `/libraries` directly) renders a short how-to pointing
back at this command.

The data endpoint parses the environment's `lib_deps`, classifies each
entry with the same classifier `fbuild sync` uses (registry / GitHub /
git / HTTP archive / symlink / `file://` / local path —
`fbuild_config::classify_lib_dep`, moved there from `fbuild-cli::sync` so
the daemon can reuse it), and reports a best-effort installed/not-installed
flag per entry: it checks the *release* build profile's `<project>/.fbuild/
build/<env>/release/libs/` directory for a same-named subdirectory. That
directory only exists after a build that needed dependencies has actually
run, so on a fresh checkout every entry reports "not installed" even
though the source is perfectly resolvable — the response's
`install_state_note` field (also rendered on the page) spells this out.

`fbuild ide` generates a `"fbuild: Library Manager"` Zed task that runs
`fbuild libraries -e <env>` for the environment the IDE config was
generated for.

### `fbuild fqbn`

Resolve an Arduino FQBN — `vendor:architecture:board[:menu=value,...]` —
against a package you already installed with an Arduino tool, and print the
properties fbuild would build from (FastLED/fbuild#1298). This is the CLI
surface of the native FQBN resolver: it exists so a vendor core that the
PlatformIO registry does not carry can still be *named* and inspected.

**Nothing is downloaded.** The package is read from
`<data_dir>/packages/<vendor>/hardware/<architecture>/<version>/`, the layout
`arduino-cli` and the Arduino IDE produce. `--arduino-data-dir` wins, then
`ARDUINO_DIRECTORIES_DATA`, then the conventional install location
(`~/.arduino15`, or `%LOCALAPPDATA%\Arduino15` on Windows); the directory that
exists on disk is the one used.

```bash
fbuild fqbn arduino:avr:uno
fbuild fqbn Seeeduino:mbed:xiaonRF52840Plus --version 2.9.3
fbuild fqbn Demo:dummy:demo:cpu=fast --json | jq .board_properties
fbuild fqbn arduino:avr:uno | grep '^board.build.mcu='
```

Output is deterministic `key=value` lines: the identity (`fqbn`, `package`,
`vendor`, `architecture`, `board_id`, `package_version`, and `orchestrator` —
the native orchestrator the package's own `build.mcu` claims, or
`orchestrator_error` explaining why it claims none; `toolchain` and `compiler` —
the compiler the package's own recipes name, or `toolchain_error` explaining why
it cannot be named), then
`board.<key>` for `boards.txt` properties **with the FQBN's menus applied**,
then `platform.<key>` for `platform.txt` **verbatim** (`{…}` references
unexpanded — recipe evaluation is a separate decision). `--json` emits the
same information as one object with `board_properties` and
`platform_properties` maps.

The version is never guessed: with no `--version`, the package resolves only
when exactly one version is installed; several installed versions are an
error that lists them. The orchestrator line follows one rule: a package claims
an orchestrator only when its `build.mcu` names a chip the board database maps
(`atmega328p` → `atmelavr`, `esp32s3` → `espressif32`). A vendor core whose
`build.mcu` is an ARM **core** (`cortex-m4`, as Seeed's is) claims nothing — the
query still prints `orchestrator_error` with the reason and all the properties.
The compiler is expanded the way the Arduino builder does it, resolving
nothing else: `compiler.path` and `compiler.c.cmd` are expanded through
`boards.txt`/`platform.txt` (`{build.crossprefix}`, `{runtime.platform.path}`,
`{runtime.tools.<tool>.path}`), and the result must exist on disk. A
`{runtime.tools.*}` reference resolves against
`<data_dir>/packages/<packager>/tools/<name>/<version>/`; a versioned name
(`arm-none-eabi-gcc-7-2017q4`) pins the version, an unversioned one resolves
only when exactly one version is installed. An unset `{…}` reference is an
error, never an empty substitution.

```bash
$ fbuild fqbn Seeeduino:mbed:xiaonRF52840Plus --arduino-data-dir ./data
toolchain=arm-none-eabi-gcc@7-2017q4
compiler=./data/packages/Seeeduino/tools/arm-none-eabi-gcc/7-2017q4/bin/arm-none-eabi-gcc
```

#### Expanding a build recipe

`--recipe <key>` expands one `platform.txt` recipe for the resolved board and
prints the command it names (`recipe=` and `command=`), without executing it.
`--prop key=value` (repeatable) supplies the properties only a build knows:

```bash
fbuild fqbn arduino:avr:uno --recipe recipe.c.o.pattern \
  --prop build.arch=AVR --prop runtime.ide.version=10607 --prop includes= \
  --prop source_file=./Blink.c --prop object_file=./Blink.o
```

```text
recipe=recipe.c.o.pattern
command="…/tools/avr-gcc/7.3.0-atmel3.6.1-arduino7/bin/avr-gcc" -c -g -Os -w -std=gnu11 … -mmcu=atmega328p -DF_CPU=16000000L -DARDUINO=10607 -DARDUINO_AVR_UNO -DARDUINO_ARCH_AVR  "./Blink.c" -o "./Blink.o"
```

Three rules, all stated as refusals rather than guesses:

- **Nothing is invented.** A reference that neither `boards.txt`, `platform.txt`
  nor `--prop` defines is an error naming it — including the values the Arduino
  builder derives itself (`build.arch`, `build.core.path`, `source_file`, …).
- **A `--prop` never overrides the package.** Naming a property `boards.txt` or
  `platform.txt` already defines is refused, because it would silently compile
  for a different target.
- **Quoting is `"` only.** A backslash stays a literal character, so
  `"-IC:\Arduino\libraries"` survives. `--json` carries the same recipe as
  `recipe{key, template, command, argv[]}`; `argv` is the split a shell-free
  spawn needs.

A recipe that cannot expand is reported in-band as `recipe_error=` beside a
successful resolution, like `orchestrator_error=`/`toolchain_error=`.

#### Compiling one translation unit

`--compile <file> --object <file>` plans the compile of one `.c`/`.cpp`/`.S`
file through the recipe that file's extension names, and prints it: the recipe
key, the source, the object, every `-I` directory, and the expanded command.
`--run` executes it and adds `compile_exit=` plus `compile_object_bytes=`; the
process exit code then reports the compiler's verdict (1 on a failed compile,
0 when the object is non-empty).

```bash
fbuild fqbn arduino:avr:uno --compile ./Blink.cpp --object ./build/Blink.cpp.o \
  --prop runtime.ide.version=10607 --run
```

What is **derived**, not guessed, because the package tree is now in hand:
`build.arch` (the package architecture, uppercased — Arduino's definition),
`build.core.path` (`cores/<build.core>`), `build.variant.path`
(`variants/<build.variant>`, when the board declares one), `build.path` (the
object's directory), `source_file`, `object_file`, and `includes` — the core
directory, the board's variant, the source's own directory, then every
`--include`. Each include is written `-I"<path>"` with the recipe grammar's
quoting, so a path with a space survives as one argument.

`runtime.ide.version` is **not** derived: it is the Arduino IDE's version and
fbuild is not that IDE, so it stays a `--prop` and a recipe that names it fails
naming the reference. A `--include` that does not exist, a source that does
not exist, a declared-but-missing core/variant directory, and a `--prop` that
collides with a derived value are all refused by name.

`--sources` lists the package core library's compilable sources (`cores/<build.core>`,
recursive, sorted, one path per line) — the source set a full build feeds to
the same recipes. A sketch (`.ino`) is refused with the stage it needs: Arduino
preprocesses a sketch into a `.cpp` (`#include <Arduino.h>` plus prototypes)
before any `recipe.*.o.pattern` applies, and fbuild does not model that stage
yet.
#### Archiving the core and linking

Two more steps finish the job, both through the package's own recipes. They are
separate invocations, in the order the Arduino builder runs them:

```bash
# the core objects -> core.a (recipe.ar.pattern, one invocation per object)
fbuild fqbn arduino:avr:uno --archive ./build/core.a \
  --object ./build/wiring.c.o --object ./build/main.cpp.o \
  --prop runtime.ide.version=10607 --run

# objects plus that archive -> Blink.elf (recipe.c.combine.pattern)
fbuild fqbn arduino:avr:uno --link ./build/Blink.elf \
  --object ./build/Blink.cpp.o --core-archive ./build/core.a \
  --prop runtime.ide.version=10607 --run
```

`--archive` prints `archive_file`, `archive_recipe`, one `archive_object.N` and
one `archive_command.N` per object, then (with `--run`)
`archive_invocations`, `archive_exit` and `archive_bytes`. `--link` prints
`link_output`, `link_recipe`, `link_objects`, `link_object.N`,
`link_archive`, `link_command`, then `link_exit` and `link_bytes`.

The decisions, each a refusal rather than a guess:

- **The archive is rebuilt from exactly these objects.** An existing archive is
  removed before the first invocation, because `ar rcs` appends: a member left
  from an earlier build would link code that is no longer in the tree, and the
  linker would not say a word about it. The link's image is removed for the
  same reason.
- **The archive a link consumes is `--core-archive`, never `--archive`.** One
  flag that sometimes builds and sometimes links against a file would make
  "rebuild the archive" and "link this archive" indistinguishable, and a link
  that silently rebuilt its own input would discard the members the archive
  was built from.
- **The image must be named with a `.elf` extension.** Both measured cores
  compose `-o "{build.path}/{build.project_name}.elf"`, so the requested
  path's stem *is* `build.project_name`; asking for `Blink.bin` is refused by
  name instead of writing a differently named file.
- **Derived, not passed:** `build.arch`, `build.core.path`,
  `build.variant.path`, `build.path`, `build.project_name`, and
  `archive_file` / `archive_file_path` where the package does not define them
  itself (the AVR core does: `archive_file_path={build.path}/{archive_file}`).
  `object_files` is one quoted argument per object, in the order the `--object`
  flags appear. A `--prop` naming one of these is refused, and the expanded
  command must name the requested archive and image — a package that would
  compose a different path is refused instead of trusted.
- **An empty output is a failure.** A linker that exits 0 without writing an
  image (or an `ar` that writes no archive) is reported as unsuccessful.

A sketch translation unit must `#include <Arduino.h>` before defining
`setup()`/`loop()`: that header declares them with C linkage, which is what
the core's `main.cpp` calls. A hand-written `.cpp` that omits the include
compiles fine and then fails to link with `undefined reference to 'setup'` —
one more reason the `.ino` preprocessing stage is the next cell.

### `fqbn --objcopy` and `fqbn --upload`

```bash
# ELF -> every firmware image the package declares (recipe.objcopy.<ext>.pattern)
fbuild fqbn arduino:avr:uno --objcopy ./build/Blink.elf \
  --prop runtime.ide.version=10607 --run

# image -> the board, through the package's own uploader
# (tools.<tool>.upload.pattern; upload.tool[.<protocol>] picks <tool>)
fbuild fqbn arduino:avr:uno --upload ./build/Blink.hex --port /dev/ttyACM0 --run
```

`--objcopy` runs every **non-empty** `recipe.objcopy.<ext>.pattern` in name
order (`bin`, `eep`, `hex`, `zip` — the mbed `.zip` packages the `.hex` an
earlier step wrote), derives each output as
`{build.path}/{build.project_name}.<ext>`, and calls a step successful only
when it exited 0 **and** its image exists (the AVR `.eep` is legitimately
0 bytes). It prints `objcopy_elf`, `objcopy_images`, `objcopy_image.N`,
`objcopy_recipe.N`, `objcopy_command.N`, then `objcopy_written` and
`objcopy_bytes.N`.

`--upload` expands the package's `tools.<tool>.upload.pattern` for the port
and image you name. Three rules, each a refusal:

- **Which uploader.** `upload.tool.<protocol>` when `--protocol` is given,
  else `upload.tool.default`, else `upload.tool`. A board that declares none
  is refused with the keys it could declare.
- **Which port.** `{serial.port}` is never defaulted; a plan for a device the
  caller did not name is a command line nobody can audit.
- **Verbosity.** `{upload.verbose}` is the package's
  `tools.<tool>.upload.params.<level>`; `{upload.verify}` is
  `tools.<tool>.upload.verify`, which the AVR core declares **empty**.
- A tool's own values resolve their siblings by short name
  (`tools.avrdude.cmd.path={path}/bin/avrdude`), which is Arduino's per-tool
  property scoping — a `{…}` the package does not define globally falls back to
  the `tools.<tool>.` namespace, and an unresolvable one is refused by name.

It prints `upload_image`, `upload_tool`, `upload_recipe`, `upload_port`,
`upload_command`, then `upload_exit` (with `--run`). Nothing is retried: a
flash that half-succeeded must be re-flashed deliberately.

### `fqbn --sketch`, `--library-root` and `--build`

```bash
# which libraries does the sketch include? (library.properties / folder / file)
fbuild fqbn arduino:avr:uno --sketch Blink/Blink.ino --library-root ./libs

# the whole vendor build: core -> core.a -> libraries -> sketch -> link -> images
fbuild fqbn arduino:avr:uno --sketch Blink/Blink.ino --build ./out \
  --prop runtime.ide.version=10607
```

`--sketch` starts library discovery from the sketch's primary tab
(`<dir>/<name>.ino`). Each library is reported with its compilable sources;
a header the core or the variant provides is never reported as unresolved,
and a `--compile` of the sketch gains the selected libraries' include
directories. `--library-root` adds a search root after the package's own
`libraries/` and the Arduino data directory's `libraries/`.

`--build` runs the stages in the package's order and stops at the first
failing one, naming it (`core compile`, `core archive`, `link`, `objcopy`,
`hook`). Objects mirror their sources under `<DIR>` (`core/`,
`libraries/<name>/`, `sketch/`) while every expanded recipe still sees the one
build root. Unlike the single-step flags, `--build` **runs by default** — the
firmware is the point — and `--json` renders the same report as one document.
A hook stage the driver does not run is refused by key rather than skipped.

What is left of the original design questions is a naming decision, not a
capability: whether `fbuild build` should also accept an additive `--fqbn`.


## Batch And CI Commands

### `fbuild install`

Download everything an environment's build needs — platform package,
toolchain, framework, SDK libs, tools such as esptool, and `lib_deps` — without
compiling. It runs in-process (no daemon) and resolves packages through the
same helpers the build uses, so a following `fbuild build` fetches nothing.

```bash
fbuild install -e esp32s3                  # fetch what is missing
fbuild install -e uno -e teensy41 --json   # manifest with a packages_hash
fbuild install --all-envs --check          # exit 2 if anything is missing
fbuild install -e esp32s3 --dry-run        # list the resolved set
```

Each package prints one line: status (`present`, `fetched`, `would-fetch`,
`failed`), kind, name, version, installed size, duration, URL and sha256.
`--json` emits the same rows per environment plus a `packages_hash` — sha256
over the sorted `(kind, name, version, url, sha256)` tuples, independent of
status and size — which CI can use as a packages-cache key.

| Flag | Behavior |
|---|---|
| `-e <env>` | Environment to provision; repeatable. Defaults to the project's default environment. |
| `--all-envs` | Provision every environment in `platformio.ini`. |
| `--check` | Report missing packages without fetching; exit 2 if any. Never touches the network. |
| `--dry-run` | List the resolved packages without fetching; exit 0. Never touches the network. |
| `--json` | Print the JSON manifest instead of text. |
| `-j <N>` | Provision up to N environments in parallel. |

Exit codes: `0` success, `1` a package failed to install, `2` `--check` found
something to fetch. `--check` and `--dry-run` list direct `lib_deps` only;
transitive library dependencies are known once the direct ones are downloaded.

### `fbuild compile-many`

Build many sketches against one board using a two-stage pipeline: framework and
library archives are built once, then sketch compile/link jobs fan out.

```bash
fbuild compile-many --board uno examples/Blink examples/Fire2012
fbuild compile-many --board teensy41 --framework-jobs 2 --sketch-jobs 8 --release sketches/*
```

### `fbuild ci`

PlatformIO-compatible CI entry point. It maps common `pio ci` flags onto
`compile-many`.

```bash
fbuild ci --board uno --lib ./libs --lib ./more -c custom.ini \
  examples/Blink/Blink.ino examples/Fire2012/Fire2012.ino
```

| `fbuild ci` flag | `pio ci` equivalent | Behavior |
|---|---|---|
| `--board <b>`, `-b <b>` | `--board`, `-b` | Required board id. |
| `--lib <path>`, `-l <path>` | `--lib`, `-l` | Repeatable extra library search path. |
| `--project-conf <path>`, `-c <path>` | `--project-conf`, `-c` | Use a shared `platformio.ini`. |
| `--keep-build-dir` | `--keep-build-dir` | Accepted; fbuild always keeps `.fbuild/build/...`. |
| `--build-dir <path>` | `--build-dir` | Accepted but not yet honored. |
| `--framework-jobs`, `--sketch-jobs`, `--quick`, `--release`, `--verbose` | n/a | fbuild-native controls. |

## Keeping This Reference Current

This file is the user-facing CLI reference. Crate-local README files under
`crates/` describe implementation internals. When the Clap command surface
changes, update this reference or add generation/CI validation so it cannot
drift.
