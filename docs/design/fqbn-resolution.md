# FQBN resolution as a native build input

Status: **parser + resolver + CLI surface + orchestrator claim + toolchain
mapping + package install + recipe expansion + the whole single-sketch chain
delivered** (FastLED/fbuild#1298) — parsing, installed-package resolution,
normalized properties, `fbuild fqbn` as the query surface, the `build.mcu` →
orchestrator claim rule, the `compiler.path` → installed-tool expansion,
index-verified package installs, `platform.txt` recipe expansion, and the
builder steps: one unit compiles, the core archive is built, the objects link
into `<name>.elf`, the ELF converts into the package's firmware images, and the
image is handed to the package's own uploader. Library discovery and
`fbuild build --fqbn` are the follow-ups left, listed at the end.

## Why

Reproducing FastLED/FastLED#3876 needed the exact Arduino identity
`Seeeduino:mbed:xiaonRF52840Plus` from Seeed's `Seeeduino:mbed@2.9.3`. Arduino
CLI installs that vendor package and compiles from the FQBN; fbuild had to go
through a PlatformIO board/platform definition, and the Seeed platform URL was
rejected before board resolution (`unsupported platform: …`).

The gap is not a missing board entry, it is a missing *input kind*. A PlatformIO
board id names a registry row; an FQBN names a package **and** a version **and**
a board **and** a set of menu selections. A vendor core the PlatformIO registry
does not carry cannot be named at all. Measured on `fbuild 2.5.50`, every
attempt is refused before any board work happens:

```text
$ fbuild build --fqbn Seeeduino:mbed:xiaonRF52840Plus
error: unexpected argument '--fqbn' found
  tip: to pass '--fqbn' as a value, use '-- --fqbn'
Usage: fbuild build [OPTIONS] [PROJECT_DIR]
```

`--board` accepts only ids the bundled database or a project-local
`boards/<id>.json` defines; `Seeeduino:mbed:xiaonRF52840Plus` is neither.

## Grammar and canonical form

`vendor:architecture:board[:menu=value,menu=value]`

- Exactly three or four colon-separated fields (`splitn(4, ':')`), so the menu
  list — the only field that may contain `,` — is unambiguous.
- Every field must be non-empty and must not contain whitespace, `:`, `,` or
  `=`. Those characters cannot be escaped in the form; accepting them would
  silently resolve a different board.
- Each menu selection must contain exactly one `=`; an empty trailing field
  (`…:uno:`) is an error with the fix in the message.
- **A menu may be selected at most once.** Arduino CLI tolerates the repetition
  and takes the last value; fbuild refuses it, because "which of the two did you
  mean" is not answerable from the string and the resolution must be
  deterministic.
- Canonical form: the same field order with no whitespace, options in written
  order. `Display` and `canonical()` agree, and parse→display round-trips.

All parse failures name the raw input and the offending field, for example
`invalid FQBN `arduino:avr`: expected at least three colon-separated fields
vendor:architecture:board, found 2`.

## Package and version selection

An Arduino data directory installs packages at

```text
<data_dir>/packages/<vendor>/hardware/<architecture>/<version>/
```

which is exactly the layout `arduino-cli` and the Arduino IDE produce, so
`--fqbn` works against an existing installation with no migration step.

**The FQBN carries no version, and fbuild will not guess one.** Resolution rules:

1. An explicit version (`--fqbn-version`, or the caller's argument) must name an
   installed directory, else the error lists what is installed.
2. No explicit version: resolve only when **exactly one** version is installed.
3. No explicit version and several installed: error listing all of them and
   telling the caller to pass one.

Rule 3 is the decision that matters. Picking "the newest" would make a build
depend on what happened to be installed on that machine — the same
non-determinism the issue's own decision list forbids ("silently selecting a
latest vendor core would make builds nondeterministic").

`boards.txt` and `platform.txt` are both required; a package missing either names
the expected path in the error rather than resolving half a core.

## Menus

Menu expansion is **not** reimplemented. The resolver feeds the FQBN's
selections into `arduino_props::load_board_props_with_menu_overrides`, the same
helper the PlatformIO path uses (`board_build.<menu>`), so both inputs agree by
construction:

- a menu's **first declared option is the default** (`or_insert` on first
  sighting, then the override map wins);
- an option's `<board>.menu.<menu>.<option>.<prop>=<value>` lines overlay the
  board's own keys;
- `{build.<key>}` substitution happens in that helper, once.

Before expansion, the selection is **validated against the package** so an
unknown menu or option is an actionable error instead of a silent fallback:

```text
FQBN `Demo:dummy:demo:clock=fast`: board `demo` has no menu `clock` (available menus: cpu)
FQBN `Demo:dummy:demo:cpu=turbo`: menu `cpu` has no option `turbo` (available options: slow, fast)
FQBN `Demo:plain:demo:cpu=fast`: board `demo` has no menu `cpu` (the board declares no menus)
```

## `platform.txt`

Exposed **verbatim**: `name`, `version`, `compiler.*`, `recipe.*`, `tools.*`,
`upload.*` with `{…}` references unexpanded. It is a flat properties file (no
sections, no continuation lines, `#` comments only at line start), so parsing is
a `split_once('=')` per line.

Recipe **evaluation** is the follow-up cell, deliberately not this one: a
`recipe.c.o.pattern` is a shell command template over `{build.*}`,
`{runtime.tools.*}`, `{includes}`, `{object_file}` and `{source_file}`, and
mapping it onto a native orchestrator is a separate decision per architecture
(see "Mapping" below). Returning the properties makes the decision measurable
now; inventing a partial evaluator would only hide which semantics are missing.

## Mapping onto native orchestrators

This module reports the resolved `mcu`; it does not choose an orchestrator.
`fbuild-build-engine` never references a platform module
(`ENGINE→PLATFORM = 0`), and an FQBN's `architecture` is a *package* directory
name, not a PlatformIO platform: Arduino's `mbed` architecture is used by cores
targeting both nRF52 and RP2040, so `architecture → Platform` would be wrong in
general.

The measured vertical slice shows why the follow-up needs a real decision rather
than a table. Seeed's `xiaonRF52840Plus` declares:

```text
build.mcu=cortex-m4
build.variant=SEEED_XIAO_NRF52840_PLUS
build.board=SEEED_XIAO_NRF52840_PLUS
build.crossprefix=arm-none-eabi-
build.compiler_path={runtime.tools.arm-none-eabi-gcc-7-2017q4.path}/bin/
```

`build.mcu` there is an **ARM core**, not a chip — fbuild's nRF52 orchestrator
keys off `nrf52840`. Likewise `compiler.c.cmd` is `{build.crossprefix}gcc` with
an explicit `compiler.path`, whereas fbuild's orchestrators resolve their
toolchain from the provisioned package set. So the FQBN cell can name and expose
the board today; compiling it needs (a) an architecture/core → orchestrator
decision that accepts a vendor `build.mcu`, and (b) recipe-or-toolchain mapping.
Both are follow-ups listed below, and neither is gated on hardware.

## Follow-up 2: the claim rule (implemented)

The question this cell had to answer is *which orchestrator does a resolved FQBN
belong to?* The answer is one rule, not a table:

> **A package claims an orchestrator only when its own `build.mcu` names a
> chip that exactly one orchestrator supports.**

`ResolvedFqbn::platform()` implements it by **delegating to the owner that
already exists**: `BoardConfig::platform()`, the same `mcu` → `Platform` rule a
PlatformIO board goes through (`atmega328p` → `atmelavr`, `esp32*` →
`espressif32`, `nrf52*` → `nordicnrf52`, …). Nothing else is consulted, so an
FQBN and a PlatformIO board naming the same chip can never disagree, and a chip
gains FQBN support the day the board database learns it.

An **architecture** is never the input. The measured Seeed package is the
counter-example that rules it out: architecture `mbed` is shared by cores
targeting nRF52 *and* RP2040, and `build.mcu=cortex-m4` is an ARM **core** that
both fbuild's nRF52 and SAMD orchestrators could claim. A core name therefore
claims nothing, and the refusal names the identity, the architecture, the
declared `build.mcu`, and the fact that a core cannot pick an orchestrator:

```text
FQBN `Seeeduino:mbed:xiaonRF52840Plus` resolved to architecture `mbed` but claims
no native orchestrator: its board declares `build.mcu=cortex-m4`, which no
orchestrator's chip rule matches; `cortex-m4` is a CPU core, and more than one
orchestrator can target the same core, so a package naming a core must also name
the chip
```

Guessing here would be worse than refusing: the wrong choice compiles with
another family's link script, start files and flash tooling, and the resulting
image fails on hardware rather than at resolution.

`fbuild fqbn` surfaces the outcome as `orchestrator=<platform>` — the same
lowercase token the daemon dispatches on — or, when the package claims none,
`orchestrator_error=<reason>` beside a still-successful resolution, because the
properties remain the useful answer. `--json` carries the same pair
(`orchestrator: null` plus `orchestrator_error`).

What this deliberately does **not** decide: a ruling that would let a
*core*-named vendor core through — that needs either a chip in its `boards.txt`
or an explicit, named core → orchestrator decision per package. The toolchain
half of this follow-up is decided in “Follow-up 2b” below.

## Follow-up 2b: the toolchain mapping (implemented)

`compiler.path` is not a path in the package: it is a chain of `{…}` references
that ends in a *tool* installed beside the package. The measured Seeed core
spells it out across three files:

```text
platform.txt  compiler.path={build.compiler_path}
              compiler.c.cmd={build.crossprefix}gcc
boards.txt    demo.build.compiler_path={runtime.tools.arm-none-eabi-gcc-7-2017q4.path}/bin/
              demo.build.crossprefix=arm-none-eabi-
on disk       <data>/packages/Seeeduino/tools/arm-none-eabi-gcc/7-2017q4/bin/arm-none-eabi-gcc
```

`crate::fqbn_toolchain::resolve_toolchain` expands exactly two keys —
`compiler.path` and `compiler.c.cmd` — over a property map of `platform.txt`
overlaid with the board's own properties, and returns the compiler executable
plus the tool that provides it. It evaluates no recipe, executes nothing, and
does not touch the network.

Three decisions, each inherited from an existing rule rather than invented:

- **The version is never guessed.** `{runtime.tools.<tool>.path}` with a version
  in the name (`arm-none-eabi-gcc-7-2017q4`, which is how vendor cores pin their
  toolchain) must name an installed version. With a bare name the reference
  resolves only when exactly one version of that tool is installed; several are
  refused listing them, exactly as package versions are. The Arduino builder
  publishes both spellings, so both are accepted.
- **Nothing unset is invented.** A `{…}` reference that neither `boards.txt`
  nor `platform.txt` defines is an error naming the reference — substituting an
  empty value would silently compile for another target. `{runtime.platform.path}`
  (the package root) and `runtime.tools.<tool>.path` are the only runtime
  properties expanded here; anything else is refused by name.
- **A tool is looked for where the package's own vendor would have installed it
  first** (`<data>/packages/<vendor>/tools/…`), then across packagers; two
  packagers installing the same tool is refused, naming both. That is the
  `toolsDependencies` relationship arduino-cli creates — it installs a platform's
  tools under the platform's own packager — made explicit rather than assumed.

A missing compiler is **not** fatal to resolution: the caller still has the board
properties, so `fbuild fqbn` prints `toolchain_error=` beside a successful query,
the same way it prints `orchestrator_error=`. Real output against the published
`Seeeduino:mbed@2.9.3` package (34,722,259 B, SHA-256 `65d9de0b…fd784f`) plus the
real x86_64 `arm-none-eabi-gcc 7-2017q4` tool (99,857,645 B):

```text
$ fbuild fqbn Seeeduino:mbed:xiaonRF52840Plus --arduino-data-dir ./data
toolchain=arm-none-eabi-gcc@7-2017q4
compiler=./data/packages/Seeeduino/tools/arm-none-eabi-gcc/7-2017q4/bin/arm-none-eabi-gcc
```

The resolved compiler builds for that board with the board's own flags:
`arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -mfloat-abi=softfp -mfpu=fpv4-sp-d16`
produced an `ELF32, Machine: ARM, Version5 EABI` object. With the tool directory
moved aside the same query keeps its properties and reports
``toolchain_error=… needs tool `arm-none-eabi-gcc-7-2017q4`, which is not
installed under …/packages/Seeeduino/tools (installed versions of
arm-none-eabi-gcc: 9-2019q4)``.

## Diagnostics

Every error names the identity plus the directory or field that rejected it:

| Situation | Message shape |
| --- | --- |
| malformed FQBN | `invalid FQBN `X`: …` (field, found count, structural char) |
| architecture not installed | `architecture `mbed` is not installed for vendor `Demo` (expected …; installed architectures: dummy)` |
| no version installed | `no version of `Demo:dummy` is installed under …` |
| several versions installed | `2 versions … (installed: 1.2.3, 1.3.0); pass the version explicitly` |
| requested version absent | `version `9.9.9` is not installed … (installed: …)` |
| board absent from `boards.txt` | `board `nosuchboard` is not defined in … (1 defined: demo)` |
| unknown menu / option | `has no menu `clock` (available menus: cpu)` / `menu `cpu` has no option `turbo` (available options: slow, fast)` |
| package file missing | `cannot read the package's build recipes at …/platform.txt: …` |

## Measured vertical slice

2026-12-01, on this host, against the real published package (network fetch,
not a fixture):

- `https://files.seeedstudio.com/arduino/core/mbed/ArduinoCore-mbed-2.9.3.tar.bz2`
  → 34,722,259 bytes, SHA-256
  `65d9de0b77010859dd1ca16bfb36b333ddcfbbd7a93270c431cbf49825fd784f`, matching
  the checksum in `package_seeeduino_boards_index.json`. Extracted whole, the
  package is 5,894 entries; `boards.txt` is 10,898 bytes and declares four
  boards (`xiaonRF52840`, `xiaonRF52840Plus`, `xiaonRF52840Sense`,
  `xiaonRF52840SensePlus`) and **zero menus**; `platform.txt` is 12,435 bytes.
- Installed as
  `<data>/packages/Seeeduino/hardware/mbed/2.9.3/{boards.txt,platform.txt}`,
  `resolve(data, "Seeeduino:mbed:xiaonRF52840Plus", Some("2.9.3"))` returns
  `core=arduino`, `mcu=cortex-m4`, `variant=SEEED_XIAO_NRF52840_PLUS`,
  `board=SEEED_XIAO_NRF52840_PLUS`, `crossprefix=arm-none-eabi-`,
  `ldscript=linker_script.ld`, and the platform's
  `name="Seeed nRF52 mbed-enabled Boards"`, `version=2.9.3`,
  `compiler.c.cmd="{build.crossprefix}gcc"`.
- `board_config()` on top of those properties yields `mcu=cortex-m4`,
  `variant=SEEED_XIAO_NRF52840_PLUS`, `board=SEEED_XIAO_NRF52840_PLUS`.

That last line is the honest limit of this cell: the identity and properties
resolve, the MCU is the ARM core name, and compiling it is the follow-up below.

## Follow-up 3: installing from a package index (implemented)

Cell 1 consumed only packages an Arduino tool had already installed, so the
motivating case still needed `arduino-cli core install` first. That cell is
closed: `fbuild fqbn` can now install the package and its tools itself, from a
package index the caller names.

```text
fbuild fqbn <FQBN> --install --package-index <package_<vendor>_index.json> \
  [--version V] [--arduino-data-dir DIR] [--json]
```

The plan (one line per archive) goes to stderr before the first byte is
fetched; the report — `target=… state=installed|reused destination=… bytes=…`
— goes to stdout.

### Trust root: the index file the caller supplied

Nothing searches for an index, and no default URL exists. Installing from an
index is code execution (a package ships binaries and post-install hooks a
later build may run), so the file is named explicitly and is where trust
begins. Every archive is then matched against **that file's** `SHA-256` and
`size`, so:

- integrity does not depend on the transport, which is why both `http` and
  `https` archive URLs are accepted and anything else (`ftp:`, `file:`) is
  refused by name. This is measured, not theoretical: the published Seeeduino
  index serves `openocd` and `mkspiffs` over plain `http`, and an https-only
  rule made the motivating package uninstallable;
- an index that verifies an archive with `MD5` is refused by name rather than
  trusted, and a digest that is not 64 hex characters is refused;
- a size the index does not state is refused — an archive of unknown length
  cannot be verified.

### Verification happens before extraction

`size` is compared first, then SHA-256, then the archive is unpacked. A refused
archive leaves no trace: the existing `extractor` (the same one PlatformIO
package installs use, with its hostile-tar and long-path guards) unpacks into a
staging directory inside the data dir, and the tree is renamed into place only
after it validates. A package must contain `boards.txt` and `platform.txt` at
its root; a tool must contain something, and a single top-level wrapper
directory (`gcc-arm-none-eabi-7-2017-q4-major/…`) is flattened, which is how
Arduino tools are packaged.

### The data dir is the cache; a second run is offline

Both installs land in the canonical layout (`packages/<vendor>/hardware/
<architecture>/<version>` and `packages/<packager>/tools/<name>/<version>`), so
the resolver and the toolchain mapping read them with no migration step. A
target that is already installed is skipped **without a request**: a package
when `boards.txt` and `platform.txt` are both there, a tool when its directory
is non-empty. Nothing else is cached — there is no index snapshot to go stale.

### What the index is allowed to contain

Package indexes are published data, and the real Seeeduino index carries an
element that is a *platform* object inside a `tools` array (no `host`, no
`systems`). Failing the whole file on an entry the caller never selected made
every other package in it unusable, so every field of the index model is
optional and a malformed entry simply never matches a selection; the archive
this run *does* need is validated when it is chosen.

### Measured

On this host, against the published
`https://files.seeedstudio.com/arduino/package_seeeduino_boards_index.json`
(290,172 B):

```text
$ fbuild fqbn Seeeduino:mbed:xiaonRF52840Plus --version 2.9.3 --install \
    --package-index package_seeeduino_boards_index.json --arduino-data-dir ./data
Seeeduino:mbed@2.9.3 ArduinoCore-mbed-2.9.3.tar.bz2 -> …/hardware/mbed/2.9.3
Seeeduino:openocd@0.11.0-arduino2  …ubuntu12.04-linux-gnu.tar.bz2 -> …/tools/openocd/…
Seeeduino:arm-none-eabi-gcc@7-2017q4 gcc-arm-none-eabi-7-2017-q4-major-linux64.tar.bz2 -> …
Seeeduino:bossac@1.9.1-arduino2 … | Seeeduino:dfu-util@0.10.0-arduino1 …
target=Seeeduino:mbed@2.9.3 state=installed bytes=34722259
target=Seeeduino:openocd@0.11.0-arduino2 state=installed bytes=2052080
target=Seeeduino:arm-none-eabi-gcc@7-2017q4 state=installed bytes=99857645
target=Seeeduino:bossac@1.9.1-arduino2 state=installed bytes=399532
target=Seeeduino:dfu-util@0.10.0-arduino1 state=installed bytes=77184
```

- Second run: all five `state=reused bytes=0`, no network.
- `fbuild fqbn Seeeduino:mbed:xiaonRF52840Plus --arduino-data-dir ./data` on the
  installed tree prints `toolchain=arm-none-eabi-gcc@7-2017q4` and
  `compiler=…/tools/arm-none-eabi-gcc/7-2017q4/bin/arm-none-eabi-gcc` — cells
  1–2b and 3 compose.
- That installed compiler, run with the board's own flags
  (`-mcpu=cortex-m4 -mfloat-abi=softfp -mfpu=fpv4-sp-d16`), produced an
  `ELF32` object; `--version` reports `7.2.1 20170904`.

### Deliberately not done

- **No implicit install.** `fbuild build --fqbn` never downloads; only the
  explicit `--install` verb does, and only from a named index.
- **No post-install recipe execution** (`recipe.hooks.*`). The tree is
  installed; running its scripts is recipe evaluation, follow-up 4.
- **No index discovery or "latest" tracking.** A version is named or must be
  the only one the index offers, and the index file itself is the caller's.

## Follow-up 4a: recipe expansion (implemented)

Follow-up 4 is "recipe evaluation for categories the native orchestrators do not
model". Its first half is a mapping, not an execution: turn the `platform.txt`
template into the command it names. `fqbn_recipe::expand_recipe` does exactly
that and stops there — `fbuild fqbn <FQBN> --recipe <key> --prop k=v` prints
`recipe=`/`command=`, and `--json` adds `argv`.

Three rules, each inherited rather than invented:

- **Nothing unset is invented.** The property set is `platform.txt` overlaid
  with the board's `boards.txt` record, plus whatever the caller passes.
  Everything the Arduino builder derives itself — `build.arch`,
  `runtime.ide.version`, `build.core.path`, `build.variant.path`,
  `source_file`, `object_file`, `includes`, `build.path` — is a caller
  property when a recipe names it, and an unset one is an error naming the
  reference. Deriving `build.arch` from a `Platform` would be the second rule
  for `mcu → Platform` this design already refused to add.
- **A caller property never overrides the package.** `--prop build.mcu=…` on a
  board that declares `build.mcu` is refused naming both, because an override
  that silently wins compiles for a different target than the package
  describes.
- **Quoting is `"` and nothing else.** `argv` is split on whitespace outside
  `"`; a backslash is an ordinary character, since Arduino writes Windows paths
  inside quotes (`"-IC:\Arduino\libraries"`) and a C-escape rule eats them. An
  unterminated quote is refused rather than guessed.

**One real defect the measured recipes found:** the pre-existing `{…}` expander
counted expansion *passes* against one budget and replaced exactly one
reference per pass, so a template naming more references than
`MAX_EXPANSION_DEPTH` (8) was reported as a `{…}` cycle. Every short template
this code had used before (two references) hid it; `recipe.c.o.pattern` names
thirteen. A pass now expands every reference at its level, so the bound counts
nesting — which is what a cycle is — and the real AVR recipe expands.

### Measured

Both cores are the published packages, installed from their published indexes
by follow-up 3 — no `arduino-cli` in the loop.

```text
arduino:avr@1.8.6        (official package index)  -> recipe.c.o.pattern
  argv[0] = …/tools/avr-gcc/7.3.0-atmel3.6.1-arduino7/bin/avr-gcc
  spawn   = exit 0 -> Blink.o, ELF32 "Machine: Atmel AVR 8-bit microcontroller"
Seeeduino:mbed@2.9.3     (Seeed package index)     -> recipe.c.o.pattern
  argv[0] = …/tools/arm-none-eabi-gcc/7-2017q4/bin/arm-none-eabi-gcc
  spawn   = exit 0 -> Blink.o, ELF32 "Machine: ARM"
```

The Arduino Uno run is also the acceptance control for "not Seeed-specific":
a second vendor, a second architecture (`avr`), a second tool family
(`avr-gcc` over `.tar.bz2`), and a `boards.txt` whose `uno` record declares no
menus at all.

### Deliberately not done

- **Nothing executes.** Expansion is data; the caller decides when to spawn.
  Both measured runs were spawned by hand, from the printed `argv`.
- **No recipe ordering, no `{includes}` contents.** Which sources compile, and
  what the include list holds, is the builder's job — this cell answers only
  "what command does the package ask for".
- **No hooks here.** `recipe.hooks.*` are executed, not expanded. The driver
  ("Follow-up 5") runs the stages of an Arduino build and refuses a hook in any
  other stage *by key*, so the ones that do not run say so.

## Follow-up 4b: the builder (implemented)

Follow-up 4a expanded a recipe and stopped at data. Something still has to make
the decisions the Arduino builder makes around that command, and that is
`crates/fbuild-build-engine/src/fqbn_compile.rs`:

- **Which recipe a file needs**, from its extension: `.c` →
  `recipe.c.o.pattern`, `.cpp`/`.cc`/`.cxx` → `recipe.cpp.o.pattern`, `.S` →
  `recipe.S.o.pattern`. A `.ino` is refused naming the stage it is missing —
  Arduino preprocesses a sketch into a `.cpp` (`#include <Arduino.h>` plus
  prototypes) before a recipe applies, and fbuild does not model that yet. An
  unknown extension is refused listing the ones that are known.
- **Which sources a core has**: `cores/<build.core>` walked recursively and
  sorted (`fbuild fqbn <FQBN> --sources`). A vendor core that keeps a helper in
  a subdirectory is not silently short a translation unit.
- **The builder-derived properties**, now that the package tree is in hand:
  `build.arch` (the package's architecture, uppercased — Arduino's own
  definition), `build.core.path` (`cores/<build.core>`), `build.variant.path`
  (`variants/<build.variant>`, only when the board declares one), `build.path`
  (the object's directory), `source_file`, `object_file`, and `includes`.
  `includes` is the core directory, the board's variant, the source's own
  directory, then every `--include`, each written `-I"<path>"` so the recipe
  grammar's quoting keeps a spaced path as one argument.
- **The spawn**, through `fbuild_core::subprocess` — the workspace's single
  funnel — with the object's directory created first. Success is exit 0 **and**
  a non-empty object: a compiler killed after opening its output can leave a
  zero-byte object.

`runtime.ide.version` stays the caller's (`--prop runtime.ide.version=10607`).
It is the Arduino IDE's version, and fbuild is not that IDE; deriving it would
be inventing a build input. A recipe that names it without it being passed
fails naming the reference, exactly as in 4a.

Every refusal names what is wrong and where: a source that does not exist, an
`--include` directory that does not exist, a board with no `build.core`, a
declared-but-missing variant directory, and a `--prop` that collides with a
derived value.

### Measured

`fbuild fqbn arduino:avr:uno --compile <core source> --object <obj>
--prop runtime.ide.version=10607 --run` against the real `arduino:avr@1.8.6`
package installed from its published index: the recipe is `recipe.c.o.pattern`,
the compiler is the package's own `avr-gcc` (`7.3.0-atmel3.6.1-arduino7`), the
include list is core → variant → source directory, and the spawn produces an
ELF32 object for *Atmel AVR 8-bit microcontroller*. The same run against
`Seeeduino:mbed@2.9.3` produces an ELF32 ARM object with
`arm-none-eabi-gcc@7-2017q4`.

### Deliberately not done

- **No linking, no library discovery in this cell.** Both arrived later:
  archiving and linking in "Follow-up 4c", the `libraries/` scan in
  "Follow-up 4h".
- **No sketch preprocessing in this cell.** A `.ino` is refused rather than
  compiled as C++ *here*; the stage that preprocesses it is "Follow-up 4d".
- **No source ordering or build graph.** Units are independent, and ordering
  belongs to the driver ("Follow-up 5"), because Arduino's builder decides it
  for its own reasons (it has no parallelism to preserve).

## Follow-up 4c: archiving and linking (implemented)

One translation unit is not a build: the core's objects have to become an
archive, and the sketch's objects have to be linked against it. Both are
decisions, not templates, so they live in
`crates/fbuild-build-engine/src/fqbn_link.rs`:

- **The core archive** is rebuilt from exactly the objects the plan compiled,
  through `recipe.ar.pattern`, once per object. The archive file is **removed
  first**: `ar rcs` appends, so a member left over from an earlier build would
  link code that is no longer in the tree — and the linker would not say a
  word about it. `plan_archive_pending` is the rule that makes a plan not
  require the objects it is about to produce.
- **The executable** comes from `recipe.c.combine.pattern`. `object_files` is
  one quoted argument per object, in plan order, because the recipe grammar
  quotes it as a single value; the core archive is named **separately** from
  the archive a step might be building, so `plan_link_pending` can link an
  archive the same invocation produced without silently rebuilding it.
- **The output name is derived, never guessed.** Both real cores compose the
  image from `{build.path}/{build.project_name}`, so the requested output must
  be `<name>.elf` and its stem *is* `build.project_name`. A caller asking for
  `.bin` is refused by name rather than handed a differently named file.

Measured (2026-12-03, `arduino:avr@1.8.6` installed from its published index):
24/24 core units → `core.a` 340,294 B → `Blink.elf` ELF32 EXEC for *Atmel AVR
8-bit microcontroller*, `text` 956, `main` at 0x2b2. `setup`/`loop`/`blink_once`
are inlined into `main` by the core's own `-flto -Os` link recipe.

## Follow-up 4d: sketch preprocessing (implemented)

A `.ino` is not a translation unit. Arduino concatenates the sketch's tabs,
prepends `#include <Arduino.h>` and an auto-generated prototype block, and
compiles the result as `build.path/sketch/<name>.ino.cpp`. That stage is
**reused**, not re-derived: `plan_unit` on a `.ino` runs the same
`source_scanner` the PlatformIO sketch path uses, so tab order, hoisted
includes, `#line` maps and the prototype block have exactly one owner.

Two consequences worth naming:

- The generated tab's directory is the sketch's `build.path`, so a sketch file
  that is not a `.ino` (a `.cpp` helper, a `src/` tree) keeps its own recipe and
  its own object, as Arduino's builder does.
- `#include <Arduino.h>` is not decoration: the header declares `setup()` and
  `loop()` with C linkage, which is what the core's `main.cpp` calls. A
  hand-written `.cpp` that omits it compiles and then fails to link with
  `undefined reference to 'setup'`.

Measured: the AVR Blink sketch compiled through its own
`recipe.cpp.o.pattern`; the `Seeeduino:mbed@2.9.3` sketch tab produced a
936,144 B ELF32 ARM object with `arm-none-eabi-gcc@7-2017q4`.

## Follow-up 4e: a vendor core's link (implemented)

The real Seeed package found two rules no fixture would have:

- **`recipe.hooks.linking.prelink.<n>.pattern`** runs in **numeric** order
  (`prelink.2` before `prelink.10`) before `recipe.c.combine.pattern`. `mbed`
  uses one to compose its linker script into the build directory
  (`-E -P -x c … -o "{build.path}/{build.ldscript}"`), which the link then
  consumes as `-T{build.path}/{build.ldscript}`. A hook that exits non-zero
  stops the link, names its key and leaves no image.
- **The variant folder belongs to the core archive.** Arduino compiles
  `variants/<board>/*` (top level only) together with `cores/<build.core>`.
  Without those units `core.a` archives and links clean, and the ELF dies on
  `undefined reference to g_APinDescription` — the board's own table is a
  variant source, not a header.

Measured on the published `Seeeduino:mbed@2.9.3` package (checksums matched the
index): 42 core units → `core.a` 27,637,612 B; sketch TU 936,772 B;
`link_hooks_run=1`, `link_exit=0` → `Blink.elf` 1,732,660 B, ELF32 ARM EXEC.

## Follow-up 4f: the firmware images (implemented)

A linker writes an ELF; a board does not flash one. `fqbn_objcopy` converts it
through every **non-empty** `recipe.objcopy.<ext>.pattern`, and the rules
are the builder's:

- **Order is name order** (`bin`, `eep`, `hex`, `zip`). Not cosmetic: `mbed`'s
  `recipe.objcopy.zip.pattern` packages `{build.project_name}.hex`, not the
  ELF, so `hex` must run before `zip`.
- **An empty recipe is not a recipe.** `Seeeduino:mbed@2.9.3` declares
  `recipe.objcopy.eep.pattern=` with no value and Arduino skips it; expanding
  it would refuse with "expands to an empty command" on a good package.
- Each output is derived as `{build.path}/{build.project_name}.<ext>`, and the
  expansion must **name** that path — a recipe that writes somewhere else is
  refused by name. Success is "the declared image exists": the AVR `.eep` is
  legitimately 0 bytes for a sketch with no EEPROM data.

Measured (`arduino:avr@1.8.6`): `objcopy_written=2`, `Blink.hex` 2,615 B
Intel HEX, `Blink.eep` 13 B, exit 0.

## Follow-up 4g: the uploader (implemented)

The chain's last step is not a build step: it hands a firmware image to a
*programme the package installs*. The real `arduino:avr@1.8.6` pair spells the
whole thing across two files:

```text
boards.txt    uno.upload.tool=avrdude
              uno.upload.tool.default=avrdude
              uno.upload.tool.network=arduino_ota
              uno.upload.protocol=arduino
              uno.upload.speed=115200
platform.txt  tools.avrdude.path={runtime.tools.avrdude.path}
              tools.avrdude.cmd.path={path}/bin/avrdude
              tools.avrdude.config.path={path}/etc/avrdude.conf
              tools.avrdude.upload.params.verbose=-v
              tools.avrdude.upload.params.quiet=-q -q
              tools.avrdude.upload.verify=
              tools.avrdude.upload.pattern="{cmd.path}" "-C{config.path}" \
                {upload.verbose} {upload.verify} -p{build.mcu} \
                -c{upload.protocol} "-P{serial.port}" -b{upload.speed} \
                -D "-Uflash:w:{build.path}/{build.project_name}.hex:i"
```

Four rules, each measured against that package:

- **Tool selection.** `upload.tool.<protocol>` when a protocol is named, else
  `upload.tool.default`, else `upload.tool`. The Uno is the reason the protocol
  key exists: it declares a serial uploader *and*
  `upload.tool.network=arduino_ota` in the same board record.
- **`{serial.port}` is the caller's.** There is no default port. A plan for a
  device nobody named is a command line that cannot be audited, and the failure
  mode — flashing the wrong board — is not reversible by reading output.
- **Two builder variables, both the package's.** `{upload.verbose}` is
  `tools.<tool>.upload.params.<level>` for the requested level, and
  `{upload.verify}` is `tools.<tool>.upload.verify` — declared *empty* by the
  AVR core, so an empty value is the package's own declaration rather than an
  invented default.
- **Tool-scoped references.** `{cmd.path}`, `{config.path}` and `{path}` are
  not package-wide properties: they name siblings in the tool's namespace. The
  expansion therefore falls back to `tools.<tool>.<name>` for a reference the
  package does not define globally (global first — the package's own
  declaration wins), and refuses an unresolvable one by name, naming the
  namespace it searched. Without that rule every real AVR upload refuses with
  `{cmd.path} … defines` — the RED proof for this cell.

Unlike an archive or a link image, the flash tool is handed the image *inside*
a larger argument (`-Uflash:w:<path>.hex:i`), so the "the command must name the
file you asked for" check is containment with path-character bounds on both
sides, not argument equality — and it still refuses a recipe that names another
file.

The image must exist and must not be the ELF: an uploader flashes what
`--objcopy` wrote. `--run` is the only thing that spawns, and the uploader's
exit code is the step's verdict, with no retry — a flash that half-succeeded
must be re-flashed deliberately.

## Follow-up 4h: library discovery (implemented)

A sketch is not only its own tabs: `#include <Wire.h>` names a *library* the
builder must find, compile and put on the include path. `fqbn_libraries` is
that search and nothing else — planning or running a compile stays in
`fqbn_compile`.

- **Ownership**: `library.properties` `includes=` → folder name == header stem
  (`Wire/Wire.h`) → the one library holding a file of that name. The earliest
  search **root** wins (the package's own `libraries/`, then
  `<data_dir>/libraries`, then each `--library-root`); two libraries in the
  **same** root claiming one header are refused by name, because silently
  compiling the wrong `utility/twi.h` produces a link error nobody can read.
- **A header the core or the variant provides is not a library header**
  (`Arduino.h`, `pins_arduino.h`, the core's own headers), so it is never
  reported as unresolved.
- **1.5 format is `src/`-rooted** (every source below `src/`, `src/` its only
  include directory); **1.0 format** is root + `utility/`, and `examples/` and
  `extras/` are never compiled.
- **Transitive**: a library's headers are scanned for further includes, so
  `Wire.h` selecting `utility/twi.h` selects `Wire` once.
- `unresolved` holds headers an **entry file** includes that nothing provides,
  reported rather than refused — the compiler is the authority (`stdint.h`
  comes from the toolchain). A vendor library's `#ifdef`-guarded
  other-platform headers are not reported: FastLED alone would bury the
  sketch's own missing header under ~300.

Measured: `arduino:avr@1.8.6` + real FastLED 3.10.10 → 5 libraries (FastLED
36 sources, Wire 2, SPI 1, SoftwareSerial 1, EEPROM 0), 0 unresolved, and the
sketch TU compiled through `recipe.cpp.o.pattern` (160,096 B), exit 0.

## Follow-up 5: the whole build (implemented)

Each follow-up above answers one question. `fqbn_build` is the conductor: it
walks Arduino's stages in Arduino's order and hands each one the output of the
one before it.

```text
prebuild hooks
core sources  -> core/<rel>.o            (one recipe.*.o per source)
              -> core.a                  (recipe.ar.pattern, rebuilt)
libraries     -> libraries/<name>/<rel>.o
sketch        -> sketch/<name>.ino.cpp.o (+ the sketch's own non-.ino sources)
link          -> <name>.elf             (recipe.c.combine.pattern + prelink hooks)
objcopy       -> <name>.<ext> …          (recipe.objcopy.* in name order)
postbuild hooks
```

- **`plan_build` is data, `build` is the only spawner.** The plan holds every
  unit, the include directories, the archive, the ELF and the images, which is
  what lets the whole composition be tested without a toolchain.
- **Objects mirror sources under `build.path`** (`core/`, `libraries/<name>/`,
  `sketch/`), while every recipe still sees the one build root: `plan_unit_in`
  carries `build.path` explicitly and leaves `plan_unit` unchanged, so a
  library object is not compiled as if the sketch directory were the root.
- **Three rules are inherited, not re-derived** — library selection
  (`plan_for_sketch`), sketch preprocessing (`plan_unit` on a `.ino`) and
  archive/link (`fqbn_link` with its numeric prelink order) — because a second
  copy of a rule is a second answer.
- **Hooks**: the stages this driver runs are `prebuild`, `libraries.prebuild`,
  `sketch.prebuild`, `linking.prelink` (inside the link), `linking.postlink`
  and `postbuild`. A package declaring a hook in any *other* stage
  (`core.prebuild`, `objcopy.*`, `savehex.*`) is refused **by key**, never
  silently skipped: firmware built with a stage's hook omitted is firmware the
  vendor did not describe.
- **It stops at the first failing stage and names it** (`core compile`,
  `core archive`, `link`, `objcopy`, `hook`) in the report, so the counts of
  the stages that did run survive the failure. The exit code is that stage's
  verdict.

Measured end to end, every package installed from its vendor index:

| target | core units | `core.a` | ELF | images | exit |
|---|---|---|---|---|---|
| `arduino:avr:uno` Blink | 25 | 353,796 B | 14,208 B | `.eep` 13 B, `.hex` 2,611 B | 0 |
| `arduino:avr:uno` Blink + FastLED 3.10.10 | 25 + 38 library units | — | 61,864 B | — | 0 |
| `Seeeduino:mbed:xiaonRF52840Plus` Blink | 42 | 27.6 MB | 1,732,744 B | `.bin`/`.hex`/`.zip` (85,441 B) | 0 |

The last row is the issue's motivating repro: a vendor core that has no
PlatformIO platform at all, built through its own recipes, including the
package's linker-script pre-link hook.

## Open questions, answered

- *User-facing surface?* Delivered in stages: `fbuild fqbn <FQBN>` resolves and
  prints the properties; `--compile`/`--archive`/`--link`/`--objcopy`/`--upload`
  run one step each; and `fbuild fqbn <FQBN> --sketch <dir>/<name>.ino --build
  <DIR>` runs the whole thing ("Follow-up 5"). Every recipe still comes from
  the package.
- *Installed packages only, or index download from the first release?* Both,
  kept apart: resolution reads installed packages only, and installing is a
  separate explicit verb (`--install --package-index`, follow-up 3) that never
  runs during a build.
- *How much `platform.txt` recipe evaluation?* Generic, per recipe — the
  recipes are expanded and run as the package writes them, and the
  chip-named-core mapping ("Follow-up 2") decides which orchestrator, if any, a
  board claims.

## Follow-ups

1. ~~CLI surface~~ **delivered**: `fbuild fqbn`, its per-step flags and the
   `--build` driver, above. Remaining: a **naming/routing ruling** — whether
   `fbuild build` also grows an additive `--fqbn` input (and a `board_build.fqbn`
   config key). `build` is the PlatformIO entry point today, so reinterpreting
   it is the maintainer's call; the capability it would expose already exists
   behind `fqbn … --build`.
2. Architecture/core → orchestrator decision: **decided and implemented**
   ("Follow-up 2") — a chip-named `build.mcu` claims its orchestrator through
   `BoardConfig::platform()`, a core-named one claims nothing and says why.
   **The toolchain half is delivered** ("Follow-up 2b"). Remaining: an explicit
   ruling for core-named vendor cores (`cortex-m4`), which is a maintainer
   decision about which orchestrator a *core* may select.
3. ~~Package index install~~ **delivered** ("Follow-up 3"): cache layout,
   checksum enforcement before extraction, offline reuse, trust rooted in the
   caller-supplied index. Remaining: post-install hook execution and index
   discovery, both deliberately declined above.
4. ~~Recipe evaluation for categories the native orchestrators do not model~~
   **delivered** (follow-ups 4a-4g): a recipe becomes an `argv`; one
   translation unit compiles; the core archive is built; objects link; the ELF
   converts into the package's images; an image is handed to the package's
   uploader — each proven end to end on the real `arduino:avr@1.8.6` and
   `Seeeduino:mbed@2.9.3` packages.
5. ~~The whole vendor build~~ **delivered** ("Follow-up 5"): the driver above,
   with the stage order, the single build root, and a hook it does not run
   refused by key.
