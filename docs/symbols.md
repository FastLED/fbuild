# `fbuild symbols` — per-symbol bloat analysis

`fbuild symbols` produces a fine-grained, attributed report of every
live symbol in an ELF: name, size, region (`flash` / `ram`), source
archive, object file, and output section. It's the same analysis the
build orchestrator emits when you pass `--symbol-analysis` to
`fbuild build`, but as a standalone subcommand that works against any
ELF — fbuild-built, PlatformIO-built, or hand-compiled.

## TL;DR

Point it at a project directory:

```bash
fbuild symbols .
```

Or at an ELF directly:

```bash
fbuild symbols .fbuild/build/uno/firmware.elf
fbuild symbols .pio/build/esp32s3/firmware.elf
```

No `--nm`. No `--cppfilt`. No manual ELF / map paths. Toolchain paths
come from the `build_info.json` fbuild (or PlatformIO) wrote next to
the ELF.

## Which ELF of a project

Without an argument the input is the current directory. In a directory,
fbuild takes the ELF that `build_info.json` names, which is the environment
built last, and says so on stderr if there are others. `-e <environment>`
selects one. A `build_info.json` with several environments needs `-e`.

`build_info.json` holds absolute paths. If a project was copied or moved, the
ELF in the given directory is used, not the original. An ELF outside the
directory is used only if there is none inside, with a warning. Without a
`build_info.json`, the newest ELF in `.fbuild/build` or `.pio/build` is used.

## Output

| Option | Output |
|---|---|
| none | text report on stdout |
| `--json <file>` | the report as JSON |
| `--json -` | the same on stdout, with nothing else there; notes and warnings go to stderr |
| `--output-dir <dir>` | `report.json`, `report.md` and `graphs/*.dot`; graphs of an earlier report are removed |

Missing directories are created. The JSON starts with `schema_version` (raised
when a field changes its meaning or goes away), `fbuild_version` and `tools`,
the programs that were run.

## Warnings

If a part of the analysis is missing, for example because `objdump` failed or
the ELF is stripped, the report names it: in `warnings` in the JSON, at the top
of the text and markdown report, and on stderr. A script that needs a complete
report should check that `warnings` is empty.

## The linker map

Archive and object names come from the linker map, `<elf>.map` or
`firmware.map` beside the ELF, or the file given with `--map`. The map must
describe the ELF: if the address or size of an output section differs, or the
file is empty or not a GNU ld map, the command fails and names the difference.

`--no-map` runs without a map. Without one, the report has no archive and
object names, and `attribution.status` in the JSON is `unavailable`. If no map
is found, a warning on stderr says so.

## Flash and RAM

The ELF section headers decide where a symbol lives. Initialised data and code
that runs from RAM are stored in flash *and* take RAM, so they are in both
tables. In `report.json`:

| Field | Meaning |
|---|---|
| `image_flash` | bytes programmed into flash: all sections with contents, without AVR EEPROM, fuses and lock bits |
| `static_ram` | RAM taken by variables and by code that runs from RAM, without heap, stack and `.tbss` (zeroed thread-local variables, of which each thread gets its own copy) |
| `output_sections` | every section with `in_image`, `in_ram`, and how many of its bytes the symbols explain (`attributed`) or not (`unattributed`) |
| `symbols[].in_image`, `symbols[].in_ram` | the same two facts for one symbol |
| `total_flash`, `total_ram` | bytes covered by rows with `region` `flash` or `ram`. Each row has one region: RAM code is `flash`, initialised data is `ram`. Kept for existing size limits; prefer the fields above |

`region` is `nvm` for AVR EEPROM, fuses and lock bits; they are in no total.

## Bytes by archive

The last table, and `rollups.by_archive` and `rollups.by_object` in
`report.json`, count every address once, so the parts add up to the total. Two
names of one function are not counted twice.

| Row | Meaning |
|---|---|
| `libfoo.a` | bytes from that archive |
| `[objects not in an archive]` | the sketch, the core and LTO output; `by_object` names each object |
| `(unattributed)` | a symbol whose object the map does not tell |
| `(N more)`, `Total` | the archives that `--top` cut off, and the sum of all |

**Merged strings.** The linker folds equal strings and constants of all objects
into one pool. A pool of several objects is one symbol,
`[merged strings] .flash.rodata`, without an object. Its `shares` say how much
each object put in, in proportion to the sizes before merging, and the tables
use these shares. `[string pool] main.cpp.o` holds the strings of one object.

**LTO.** With `-flto` GCC compiles the program again at link time, and the map
names only the partitions it did that in. They are shown as
`[LTO partition N]`, and the report says how much of the flash is affected.
Build without `-flto` to get numbers per library.

## Where toolchain paths come from

The symbols come from the ELF's own symbol table; no `nm` is run unless
`--nm` names one. Two tools are optional: `c++filt` (readable C++ names) and
`objdump` (references between symbols). They are looked up in this order:

1. **`--nm <path>` / `--cppfilt <path>` flags** (highest precedence;
   the user's explicit override always wins).
2. **`--build-info <path>`** — load `nm_path` / `cppfilt_path` from
   that file, accepting native fields or partial PlatformIO `aliases`.
3. **Auto-discovery** — walk up from the ELF's directory looking for
   `build_info.json` or `build_info_<env>.json`. Both fbuild and
   PlatformIO write one next to `platformio.ini`.
4. **PATH lookup**: the tools beside the `nm` found there.

A tool that is missing leaves its part of the report empty; it does not stop
the report. If `build_info.json` names a tool that is gone, a warning says so.

`fbuild build` populates the `nm_path`, `cppfilt_path`, `readelf_path`,
and `objdump_path` fields (and a PIO-shape `aliases` block mirroring
them) in `build_info_<env>.json` so step 3 just works.

## Example: fbuild-built ESP32-S3

```bash
$ fbuild build .
# … link succeeds, writes .fbuild/build/esp32s3/firmware.elf +
# build_info.json with toolchain paths …

$ fbuild symbols .
# finds the ELF and the tools with build_info.json
# emits text report to stdout
```

Pass `--output-dir <dir>` to drop both `report.json` and `report.md`
into the directory side-by-side. Pass `--json <path>` for JSON only.

## Example: PlatformIO-built ESP32-S3

PlatformIO emits its own `build_info_<env>.json` (with an `aliases`
block) next to `platformio.ini`. `fbuild symbols .pio/build/esp32s3/firmware.elf`
walks up from `.pio/build/esp32s3/` to the project root, finds it, and
reads the toolchain paths from there. No `--nm` needed.

## Metadata selection and PATH fallback

Multi-environment metadata selects the environment whose `prog_path` matches
this ELF, or the ELF's `build/<env>/` directory (including nested build profiles).
Automatic discovery prefers the matching `build_info_<env>.json`, then
`build_info.json`. Ambiguous
metadata files or environments and malformed metadata are explicit errors;
fbuild does not silently substitute host tools.

An explicit `--nm` also selects its sibling `c++filt` and `objdump`, rather
than mixing that toolchain with tools from build metadata. `--cppfilt` still
has highest precedence.

When no metadata exists, the tools on `PATH` are used, which work only for
host ELFs. For a copied cross-toolchain ELF, pass `--nm` or `--build-info`
explicitly to get readable names and references. The sizes are right either way.

## Schema: the `aliases` block

`build_info.json` carries a top-level `aliases` block keyed by short
PIO tool names so PlatformIO consumers (FastLED
`ci/util/symbol_analysis.py`, `ci/inspect_binary.py`, etc.) can read
both PIO- and fbuild-built artifacts uniformly:

```json
{
  "esp32s3": {
    "prog_path": "...",
    "cc_path":   "/.../xtensa-esp32s3-elf-gcc",
    "cxx_path":  "/.../xtensa-esp32s3-elf-g++",
    "size_path": "/.../xtensa-esp32s3-elf-size",
    "nm_path":   "/.../xtensa-esp32s3-elf-nm",
    "cppfilt_path": "/.../xtensa-esp32s3-elf-c++filt",
    "readelf_path": "/.../xtensa-esp32s3-elf-readelf",
    "objdump_path": "/.../xtensa-esp32s3-elf-objdump",
    "aliases": {
      "gcc":      "/.../xtensa-esp32s3-elf-gcc",
      "g++":      "/.../xtensa-esp32s3-elf-g++",
      "size":     "/.../xtensa-esp32s3-elf-size",
      "nm":       "/.../xtensa-esp32s3-elf-nm",
      "c++filt":  "/.../xtensa-esp32s3-elf-c++filt",
      "readelf":  "/.../xtensa-esp32s3-elf-readelf",
      "objdump":  "/.../xtensa-esp32s3-elf-objdump",
      "ar":       "/.../xtensa-esp32s3-elf-ar",
      "objcopy":  "/.../xtensa-esp32s3-elf-objcopy"
    }
  }
}
```

Alias keys are only present when the corresponding path is non-empty;
consumers can rely on `"nm" in aliases` meaning the path is real.

## `referenced_by` — who pulled this symbol in?

Every row in `report.json` carries a `referenced_by` array of
translation units that referenced the symbol, parsed from GNU `ld`'s
`Cross Reference Table` block in the linker map:

```json
{
  "demangled": "_vfprintf_r",
  "size": 11309,
  "archive": "libc.a",
  "object": "libc_a-vfprintf.o",
  "source": "nm",
  "referenced_by": [
    { "archive": "libc.a", "object": "libc_a-vprintf.o" },
    { "archive": "libc.a", "object": "libc_a-printf.o" },
    { "archive": "libc.a", "object": "libc_a-fprintf.o" }
  ]
}
```

The defining TU is intentionally omitted — that information is already
on the row's own `archive` + `object` fields. The list contains only
*referencers*, so a bloat audit can answer "why was this symbol
linked?" without grepping the map file by hand.

`report.md` exposes the same data as a `Referenced by` column on the
top-N tables, rendered as `archive(object)` strings truncated to the
top three with a `(… and N more)` overflow. The cell is `-` when the
linker map has no `Cross Reference Table` block — possible with older
`ld` versions or when the build was linked with `-Wl,--no-cref`.

cref granularity is **archive-member (`.o`), not symbol** — that's a
property of `ld --cref` itself. fbuild does not synthesize per-symbol
back-references; ask `nm`/`objdump`/`addr2line` for that.

See [#459](https://github.com/FastLED/fbuild/issues/459) for the
motivating bloat audit.

## Gotcha: tree-shaken sections live in the map at address `0x00000000`

This is the trap that bit FastLED `#2473`'s symbol audit: GNU `ld`
keeps dropped sections in the `.map` for debugging, but assigns them
placement address `0x00000000`. A naive map-file parser that sums
sizes without filtering produces **phantom bloat** for sections that
`--gc-sections` already harvested.

`fbuild bloat` and `fbuild symbols` handle this for you — the
`parse_linker_map` step in `fbuild_core::symbol_analysis` drops every
input-section range whose `addr == 0` before attribution runs, and a
`parse_linker_map_drops_fastled_2473_tombstones` regression test
pins the exact rows from the original audit
(`x509_crt_bundle.S.obj`, `mesh_parent.o`, `huffTable`,
`PLM_AUDIO_SYNTHESIS_WINDOW`). PT_LOAD filtering on the nm side
catches the sibling case (linker-script boundary symbols like
`__StackTop` whose nm-reported "size" is just the gap to the next
symbol). Together: anything `fbuild bloat`'s `report.json` lists as
live is actually placed in the firmware image.

If you're rolling your own analyzer outside fbuild, **always filter
`address != 0x00000000`** before summing per-archive contributions.
The exact `awk` invocation that catches the trap is captured in
[fbuild#417](https://github.com/FastLED/fbuild/issues/417); the
sanctioned answer is "use `fbuild bloat .` and skip the awk".

## Related

- Issue [#417](https://github.com/FastLED/fbuild/issues/417) — the
  tree-shaken-sections trap that motivated documenting this gotcha.
- Issue [#428](https://github.com/FastLED/fbuild/issues/428) —
  toolchain-path schema and CLI auto-discovery (this doc).
- Issue [#434](https://github.com/FastLED/fbuild/issues/434) — the
  `fbuild bloat` meta that subsumes `symbols`.
- Issue [#459](https://github.com/FastLED/fbuild/issues/459) —
  `referenced_by` cref back-references on every row.
- PR [#424] / PR [#427] — the fine-grained analyzer and map-derived
  rodata attribution this CLI drives.

## Final-image reference evidence (schema 1)

Reports include `reference_analysis` alongside the legacy name lists. Each
analysis pass (`disassembly`, `static_data`, `object_references`) records
`analyzed`, `unavailable`, or `error`, its tool when applicable, and a reason.
An analyzed pass means the supported extraction ran; it does not claim a
complete runtime call graph.

Edges identify each endpoint by `(name, address, source)` so a function and its
map-derived literal/string pools cannot be confused. Edge kinds are:

- `disassembly`: an address-qualified symbol annotation in the final ELF's
  disassembly, which may be a code or data reference, not necessarily a call.
- `static_data`: an absolute function pointer in an allocated Itanium vtable;
  `offset` is the pointer slot's byte offset from the owning vtable.
- `fragment_owner`: ownership recorded by the compiler's map input-section
  name. This is attribution evidence, not proof of a runtime access.

Allocated `V`/`v` weak objects are included and classified using their ELF
sections. AVR's two-byte word-addressed function pointers and ARM's Thumb bit
are handled explicitly. Relative vtables and function-descriptor ABIs are not
reconstructed. Arbitrary integers in data are not guessed to be pointers.
Static extraction reports an error for position-independent/shared ELFs until
their dynamic relocations are supported, rather than claiming an empty analysis.

`roots` records confirmed ELF entry points, including unsized entries omitted
from the byte tables. `unresolved` retains external/ROM/local targets with their
addresses; `unexplained` retains positive-size rows without a recorded incoming
edge, object reference, or confirmed root. Empty lists do not prove unused code:
indirect dispatch, generic callback tables, `KEEP` directives and additional
platform linker roots may remain unexplained. `limitations` states that scope
in the transport so consumers can show it alongside the graph.

Tool discovery accepts the diagnostic paths in native build metadata and the
partial per-environment `aliases` metadata used by external builders. It
selects the ELF's matching environment and rejects ambiguous or invalid
metadata instead of silently substituting host tools. Explicit `--nm` selects
its sibling tools before metadata from a different toolchain.

Graphviz graphs and per-row sidecars consume the same typed identities and
edge kinds. Static pointers and fragment ownership are labeled separately from
instruction references. Sidecars root at the exact selected row, so data pools
sharing a function's name remain distinct. For ambiguous local names, the CLI
accepts `--symbol 'name@0xADDRESS'`; it rejects an ambiguous name instead of
choosing an arbitrary function.
