# `fbuild symbols` — per-symbol bloat analysis

`fbuild symbols` produces a fine-grained, attributed report of every
live symbol in an ELF: name, size, region (`flash` / `ram`), source
archive, object file, and output section. It's the same analysis the
build orchestrator emits when you pass `--symbol-analysis` to
`fbuild build`, but as a standalone subcommand that works against any
ELF — fbuild-built, PlatformIO-built, or hand-compiled.

`--symbol-analysis` writes that same report — the same analyzer, the same
text — to `symbol_analysis.txt` in the build directory (or to your
`--symbol-analysis-path`), so the totals in a build log and in a later
`fbuild symbols` run cannot disagree (FastLED/fbuild#2671).

## TL;DR

Point it at a project directory:

```bash
fbuild symbols .
```

The input defaults to the current directory, so from a project root
`fbuild symbols` alone is the same command, like `fbuild build`
(FastLED/fbuild#2660). It still fails, naming the directory it searched,
when that directory holds no ELF.

`fbuild bloat .` is the same report under the `bloat` name (the parent
`bloat` command runs it when no nested subcommand is given); the full
flag surface — `--json`, `--output-dir`, the graph options — stays on
`fbuild symbols`. FastLED/fbuild#2654.

Or at an ELF directly:

```bash
fbuild symbols .fbuild/build/uno/firmware.elf
fbuild symbols .pio/build/esp32s3/firmware.elf
```

No `--nm`. No `--cppfilt`. No manual ELF / map paths. Toolchain paths
come from the `build_info.json` fbuild (or PlatformIO) wrote next to
the ELF.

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

### Size budgets for CI

`fbuild symbols` doubles as a size gate (FastLED/fbuild#2661): compare
`image_flash` and `static_ram` against a budget, and exit non-zero when the image
is over it, so CI needs no wrapper around the tool.

```bash
fbuild symbols . --max-image-flash 32256 --max-image-ram 2048
```

- Equal to the budget passes; only a byte more fails.
- A budget whose measurement is missing (the ELF section headers could not be
  read) is an error, never a pass.
- The report is printed or written first, so a red run still carries
  `report.json` / `report.md`.
- Exit codes: `0` within budget, `1` over budget (or no measurement to check).

The budgets read the section headers, not the symbol rows, so they mean the same
thing with or without a linker map, `nm` or a demangler.

## Provenance: `schema_version`, `fbuild_version`, `tools`

Three keys beside the analyzer's own fields say what the document is and what
produced it (FastLED/fbuild#2660 item 7), so a consumer can tell two formats
apart without guessing and never has to ask which tool ran:

| Key | Meaning |
|---|---|
| `schema_version` | the *document* schema: the set of top-level keys. A new, renamed or removed top-level key bumps it. Distinct from `reference_analysis.schema`, which is the evidence schema of one analysis pass |
| `fbuild_version` | the binary that wrote the report, as `--version` long form (`2.5.46+git.5fca4d49c9ab`, `-dirty` for a local build) |
| `tools` | `nm`, `cppfilt` and `objdump`, each the path that ran, or `null` when that tool did not run |

`tools.nm` is `null` unless `--nm` was passed: without it the symbol table is
read from the ELF itself, which is a fact about the report, not a failure. The
demangler is named separately in `demangler` (`built-in` for fbuild's own,
otherwise the `c++filt` that ran). All three top-level keys are written by the
JSON writer, so `--json -` and `report.json` carry the same document.

## Bytes by archive

The last table, and `rollups.by_archive` and `rollups.by_object` in
`report.json`, count each address once per column across symbols marked
`in_image` (flash) or `in_ram` (RAM). Two names of one function count once, and
the row list says which names those were: the canonical row carries them as
`aliases`
([#2683](https://github.com/FastLED/fbuild/issues/2683)).
Initialized data counts in both columns, unlike `total_flash` and `total_ram`.
Unlike `image_flash` and `static_ram`, these sums omit bytes not covered by symbols.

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
That note is one of the report's `warnings`, so it is a `WARNING:` line in the
text and markdown reports and a `warnings` entry in the JSON report.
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
the report. That includes `nm`: a `nm_path` in build metadata that is not on
disk (a toolchain cache that moved) is reported as a warning and then ignored,
because the symbols are read from the ELF and no `nm` runs unless `--nm` names
one (FastLED/fbuild#2686). A `cppfilt_path` is the same kind of hint: when
the file it names is gone, the `c++filt` beside the toolchain actually in use
is taken instead, and the stale path is named in the warning
(FastLED/fbuild#2660).

`fbuild build` populates the `nm_path`, `cppfilt_path`, `readelf_path`,
and `objdump_path` fields (and a PIO-shape `aliases` block mirroring
them) in `build_info_<env>.json` so step 3 just works.

## How much of the run is narrated: `--quiet` / `--verbose`

The report is the product, so neither flag changes it: the text table, the
`--json` document and the `--output-dir` files are the same either way. The
flags decide what the run says *around* it (FastLED/fbuild#2660).

| flag | effect |
|------|--------|
| `--quiet` | Hides the run's notices: which `build_info.json` the toolchain hints came from, a stale `cppfilt_path` / `nm_path`, metadata that names no environment, the "using its only one" note, and the `Wrote N symbols to …` summary. The report still prints. |
| `--verbose` / `-v` | Keeps those notices and adds how the report was resolved, one `symbols: verbose: <fact>: <value>` line per fact on stderr: `input`, `elf`, `environment`, `nm hint`, `c++filt`, `objdump`, `linker map`, `symbols`. |
| both | Refused by the parser — one run is quiet or verbose, never both. |

`--quiet` never hides an error, and never hides an analysis degradation: a
degradation says that the numbers below it changed (FastLED/fbuild#2680), which
is the one thing a quiet run still has to say. Use `--verbose` when a number
surprises you — "which `nm` did this believe in" is the first question a report
run against someone else's build directory raises:

```bash
fbuild symbols .pio/build/esp32s3/firmware.elf --verbose
# symbols: verbose: elf: .pio/build/esp32s3/firmware.elf
# symbols: verbose: environment: esp32s3
# symbols: verbose: nm hint: ~/.platformio/packages/toolchain-xtensa-esp32s3/bin/xtensa-esp32s3-elf-nm
# symbols: verbose: c++filt: ~/.platformio/packages/toolchain-xtensa-esp32s3/bin/xtensa-esp32s3-elf-c++filt
# symbols: verbose: linker map: .pio/build/esp32s3/firmware.map
# symbols: verbose: symbols: 1452
```

## Example: fbuild-built ESP32-S3

```bash
$ fbuild build .
# … link succeeds, writes .fbuild/build/esp32s3/firmware.elf +
# build_info.json with toolchain paths …

$ fbuild symbols .
# resolves ELF via discover_elf_in_project()
# resolves nm/c++filt via build_info.json
# prints the text report AND writes it to .fbuild/build/<env>/bloat-report/
```

Pass `--output-dir <dir>` to drop both `report.json` and `report.md`
into the directory side-by-side, created when missing. Pass `--json <path>`
for JSON only; `<path>`'s parent is created too, so the two destination flags
are equally forgiving about a directory you have not made yet
(FastLED/fbuild#2660 item 6).

`--json -` writes that same JSON document to **stdout** instead of a file,
and nothing else: `fbuild symbols <elf> --json - | jq .symbols` parses
directly and no file called `-` appears in the working directory
(FastLED/fbuild#2660 item 5).

Unless `--no-graph` is passed, each report also writes one `.dot` sidecar per
graph-eligible symbol under `<dir>/graphs/`. Reusing an `--output-dir` reuses
that directory too, so its previous run's `*.dot` files are cleared first —
`graphs/` always describes the report that is on disk (FastLED/fbuild#2660
item 6). Other files you keep in `graphs/` are left alone. `report.json`,
`report.md`, every sidecar `.dot` and `fbuild bloat graph -o <path>` are
written atomically (temp file + rename), so an interrupted run never leaves a
truncated file where a finished one used to be.

Pass neither and the report still lands on disk, in the default
directory: `<project>/.fbuild/build/<env>/bloat-report/` (the `-e`
environment, else the ELF's own `build/<env>/`), or
`<elf-parent>/bloat-report/` when you point at a bare ELF. The run ends
with a `Written to:` block naming the two absolute paths, one per line,
so a later tool can pick them up by path — the report sits beside the
artefacts it describes instead of only scrolling past in a log
(FastLED/fbuild#2654, phase 3 of #434).

## Example: PlatformIO-built ESP32-S3

PlatformIO emits its own `build_info_<env>.json` (with an `aliases`
block) next to `platformio.ini`. `fbuild symbols .pio/build/esp32s3/firmware.elf`
walks up from `.pio/build/esp32s3/` to the project root, finds it, and
reads the toolchain paths from there. No `--nm` needed.

## Metadata selection and PATH fallback

Multi-environment metadata selects the environment whose `prog_path` matches
this ELF, or the ELF's `build/<env>/` directory (including nested build
profiles such as `build/<env>/release/`). When nothing matches and the file
carries exactly one environment, that environment is used with a note;
otherwise the error names every environment and its `prog_path` together with
the flags that settle the choice (`--environment`, `--build-info`). Pass
`-e/--environment <name>` to pick one yourself; directory input then searches
that environment's own `<env>` build subdirectory.
Automatic discovery prefers the matching `build_info_<env>.json`, then
`build_info.json`. Ambiguous
metadata files or environments and malformed metadata are explicit errors;
fbuild does not silently substitute host tools.

For a directory input, a `prog_path` that names a file **outside** that
directory is ignored with a warning: it belongs to the tree the project was
copied from, and analysing it would report on a different build. Pass the ELF
path itself to analyse another tree.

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
top three with a `(… and N more)` overflow. Every platform's link line
carries `-Wl,--cref` next to `-Wl,-Map=` (FastLED/fbuild#2657), so the
table is always present in an fbuild-built map. When a map has no
`Cross Reference Table` block — an ELF produced out of band, by an
older `ld`, or linked with `-Wl,--no-cref` — every cell is `-` and the
report prints `no cross-reference table in map: referenced_by
unavailable` once.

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

## Final-image reference evidence (schema 2)

Reports include `reference_analysis` alongside the legacy name lists. Each
analysis pass (`disassembly`, `static_data`, `object_references`) records
`analyzed`, `unavailable`, or `error`, its tool when applicable, and a reason.
An analyzed pass means the supported extraction ran; it does not claim a
complete runtime call graph.

Edges identify each endpoint by `(name, address, source)` so a function and its
map-derived literal/string pools cannot be confused. Edge kinds are:

`nm` prints every name that lands on one address, so a C1/C2 constructor pair or
a newlib alias pair is one function under several names. The report keeps one
canonical row for those bytes (strongest linkage, then the shortest name) and
lists the remaining names in `symbols[].aliases`
([#2683](https://github.com/FastLED/fbuild/issues/2683)). An instruction can only
ever name one of them, and that evidence lands on the canonical row: aliases are
searchable with `symbols find` and none of them is listed as unexplained
([#2672](https://github.com/FastLED/fbuild/issues/2672)).

- `disassembly`: an address-qualified symbol annotation in the final ELF's
  disassembly, which may be a code or data reference, not necessarily a call.
- `literal_pool`: the value in the slot an ARM PC-relative load (`ldr rX,
  [pc, #n]`) names. The annotation only identifies the slot, so the word is
  read back from the image and resolved by the address it holds. A Thumb bit
  means function code ([#2670](https://github.com/FastLED/fbuild/issues/2670)).
- `static_data`: an absolute function pointer in an allocated Itanium vtable;
  `offset` is the pointer slot's byte offset from the owning vtable.
- `data_pointer`: a word of a sized data object (a driver table, a callback
  struct) that is exactly a function's entry address; `offset` is the word's
  byte offset from the object's start ([#2670](https://github.com/FastLED/fbuild/issues/2670)).
- `fragment_owner`: ownership recorded by the compiler's map input-section
  name. This is attribution evidence, not proof of a runtime access. A
  linker-merged string pool is reported as `[merged strings] <output section>`
  and apportioned across the objects that contributed to it, so the function
  whose section name the linker kept does not own the pool
  ([#2651](https://github.com/FastLED/fbuild/issues/2651)).

Allocated `V`/`v` weak objects are included and classified using their ELF
sections. AVR's two-byte word-addressed function pointers and ARM's Thumb bit
are handled explicitly. Relative vtables and function-descriptor ABIs are not
reconstructed. An integer in data is not guessed to be a pointer: it must name
a function's entry exactly.
Static extraction reports an error for position-independent/shared ELFs until
their dynamic relocations are supported, rather than claiming an empty analysis.

`roots` records every confirmed anchor of the image: `entry_point` for any
symbol defined at `e_entry` whatever its ELF type (`__vectors` on AVR,
`ImageVectorTable` on Teensy, `_start` on CH32V), `vector_table` for an
interrupt table, and `init_array` / `ctors` for each function pointer a
constructor array holds. A root that has no row in the byte tables (a zero-size
symbol) carries the `elf` provenance. `unresolved` retains external/ROM/local
targets with their addresses; `unexplained` retains positive-size rows without a
recorded incoming edge, object reference, or confirmed root. An alias row counts
as referenced when another name at its address has an edge or a root
([#2672](https://github.com/FastLED/fbuild/issues/2672)). Empty lists do not
prove unused code: indirect dispatch, generic callback tables, `KEEP` directives
and additional platform linker roots may remain unexplained. `limitations`
states that scope in the transport so consumers can show it alongside the
graph.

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

## Single-symbol queries (`fbuild bloat lookup` / `fbuild bloat graph`)

Both subcommands exist for scripts and agents, so they answer on stdout and in
the exit code, not in log lines ([#2658](https://github.com/FastLED/fbuild/issues/2658)).

`fbuild bloat lookup <input> --symbol <name> [--json]` prints exactly one JSON
document on stdout and nothing else — diagnostics go to stderr:

```json
{
  "status": "hit",
  "query": "show",
  "matches": [ { "demangled": "show", "node_id": "sym_...", "callers": [], "callees": [], "data_references": [] } ]
}
```

- `status` is `hit` (one row), `ambiguous` (several rows in `matches`) or
  `miss` (`matches: []`).
- Exit codes: `0` hit, `1` miss, `2` ambiguous. An ambiguous query is a
  choice the caller has to make, because `name` alone does not identify a
  `static` function in two translation units — re-run with
  `name@0xADDRESS` (or `--symbol-mangled`); the candidate rows are printed on
  stderr in that same qualified form.
- `--symbol` / `--symbol-mangled` is a required clap group: a lookup without
  either is refused before any analysis runs.
- `callees` are symbols whose bytes this one calls (`nm` type `T t W w`);
  `data_references` are symbols it only addresses (`R r D d B b`), so a data
  object a function reads is never reported as a callee.

`fbuild bloat graph <input> --symbol <name>` renders the same selection to
`.dot`. An unknown symbol is an error (exit `1`) and several matches are an
error (exit `2`) naming the qualified selectors — it never emits a one-node
graph for a symbol that does not exist.

## Removal attribution (`fbuild bloat retained`)

A size table cannot answer "what do I get back if I remove this?" — a shared
helper keeps its bytes alive through every remaining caller. `fbuild bloat
retained <input> [--top N] [--json]` builds an immediate-dominator tree over the
typed, address-qualified reference graph and reports **retained** bytes: the
bytes that disappear together with a symbol
([#2676](https://github.com/FastLED/fbuild/issues/2676)).

- `retained` per symbol (removing it frees all of them), with the roots that
  keep the image alive, per-archive and per-object roll-ups, strongly connected
  components as cycles (bytes that cannot be removed piecewise), and the
  unreachable-from-any-root bucket.
- Reachability is measured from the confirmed retention roots. The reachable
  share of sized bytes is printed as a confidence figure, so a partial graph is
  never mistaken for a precise answer; runtime-only dispatch, unresolved targets
  and literal-pool edges stay explicitly partial.
- Nodes are addresses, not names: two names for one symbol are one node, and an
  alias never invents retained bytes.
- The retained bytes of the root set plus the bytes shared between two or more
  roots equal the reachable bytes.
