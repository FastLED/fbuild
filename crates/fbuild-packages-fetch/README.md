# fbuild-packages-fetch

Extracted from `fbuild-packages` for compile parallelism (FastLED/fbuild#1008 Phase B). Re-exported by the `fbuild-packages` facade at unchanged paths.

## Download retry policy and mirrors (FastLED/fbuild#1463)

`downloader.rs` retries transient failures (connect/timeout/body/truncation, 5xx, 429, 408) up to 5 attempts with waits of 5, 15, 30 and 60 s, each equal-jittered to 50-100 %, and honours a server's `Retry-After` (capped at 120 s).

A streaming download has no 300 s limit on the whole request: a large archive may take as long as it needs (up to 6 h per request) while bytes keep arriving. A connection that is silent for 60 s, or delivers under 64 KiB for each 60 s of waiting, is dropped and retried; the retry resumes with a `Range` request, or starts over when the server ignores it, as `codeload.github.com` source archives do (FastLED/fbuild#2551). When another mirror is still to be tried in a fast failover, the 300 s limit stays.

Operator overrides:

| Variable | Meaning |
|---|---|
| `FBUILD_DOWNLOAD_MAX_ATTEMPTS` | Attempts per URL, clamped to 1-20 (default 5). For streaming downloads it bounds *consecutive attempts that make no progress*: an attempt that advances the partial file resets the count (a separate 40-attempt ceiling remains), so `1` does not disable resuming a download that is making headway. |
| `FBUILD_DOWNLOAD_MAX_WAIT` | Ceiling in seconds on any single *scheduled* backoff (default 60). A server's `Retry-After` is not bound by it (only by the separate 120 s cap). |
| `FBUILD_DOWNLOAD_MIRRORS` | Comma/whitespace separated mirrors. Each is a base URL (the file name is appended) or a template containing `{filename}` or `{path}`. **Unset** means fbuild's built-in mirrors — Cloudflare R2 (`https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev/{path}`) first, falling back to DigitalOcean Spaces (`https://fbuild.sfo3.digitaloceanspaces.com/{path}`) — for PlatformIO registry and mirrored vendor downloads (FastLED/fbuild#1806, #2239); set it to replace that list, or to an empty string to opt out. Downloaded bytes are still checked against the caller's SHA-256. |
| `FBUILD_ARTIFACT_MIRRORS` | Comma/whitespace separated mirror base URLs replacing the Index's `mirrors[]` array (allowlist-checked; empty disables Index-driven mirror expansion; FastLED/fbuild#2239). |
| `FBUILD_MIRROR_MANIFEST_TTL_SECS` | Overrides the manifest fresh cache TTL in seconds (default `300`, 5 minutes). |
| `FBUILD_DOWNLOAD_MIRROR_FIRST` | Truthy (anything but empty, `0`, `false`) tries every mirror *before* the primary URL; falsy tries the primary first. The primary is always in the list, so a mirror missing the file still falls through. Unset means mirror-first for the built-in bucket and primary-first for mirrors you configured. |

`{path}` is the key a mirror bucket stores the file under:

- a `dl.registry.platformio.org` download maps to the part after `/download/`,
  e.g. `platformio/tool/framework-arduino-avr/5.4.0/framework-arduino-avr-5.4.0.tar.gz`;
- a `developer.arm.com` download keeps its whole path under `vendor/`, e.g.
  `vendor/developer.arm.com/-/media/Files/downloads/gnu/15.2.rel1/binrel/arm-gnu-toolchain-15.2.rel1-x86_64-arm-none-eabi.tar.xz`
  (FastLED/fbuild#2029: ARM answers 503 for hours and takes every nRF52 build
  with it, so the bucket copy is tried first);
- any other URL degrades to the file name, exactly as `{filename}` does.

fbuild's own bucket uses this layout, so builds hit it by default. Downloads
from other hosts skip the built-in mirror and go straight to the vendor. A
host joins the mirrored set by naming it in `MIRRORED_VENDOR_HOSTS`
(`downloader_mirrors.rs`); its objects live under `vendor/<host>/<path>`, a
root the registry index ignores (those keys are not `<owner>/<type>/<name>/
<version>/<file>`, so `ci/gen_mirror_manifest.py` leaves them out and no shard
is ever looked up for the host).

```bash
# Vendor first, bucket as fallback:
export FBUILD_DOWNLOAD_MIRROR_FIRST=0
# No mirror at all:
export FBUILD_DOWNLOAD_MIRRORS=
```

### Server-side fallback settings (FastLED/fbuild#1810, #1815)

Before falling back to the built-in bucket rule, fbuild checks
[zackees/manifest.json](https://github.com/zackees/manifest.json) v1 documents
published at <https://fastled.github.io/fbuild/mirror/manifest.json> (source:
[`site/mirror/`](../../site/mirror/README.md)). That document is an `Index`
mapping each registry owner to a shard `Release` via a
`{url, sha256, size_bytes}` descriptor. fbuild fetches the shard only for the
owner of the URL being downloaded, and only uses it if it hashes to the
descriptor. Verified shards are cached under
`<cache root>/mirror-manifest/shards/`; when no source serves the current
shard, the last cached one is used. A plain `Release` is also accepted as the
top document. The shards carry a fbuild-computed `sha256` for every object in
the bucket, so bucket bytes are verified for every registry download, not
just the ones named in the code. An asset listing
the requested URL decides the candidate URLs and their order. Its `sha256`
guards mirror bytes: a mirror serving anything else is skipped. Vendor bytes
are never rejected for a manifest mismatch; verifying them is the caller's job.
`yanked: true` means vendor only.

Precedence: `FBUILD_DOWNLOAD_MIRRORS` (set, even empty) > manifest entry >
built-in bucket > vendor alone. `FBUILD_DOWNLOAD_MIRROR_FIRST`, when set,
overrides the manifest's order.

An owner the index lists but whose shard cannot be fetched is *not* the same
as an owner it does not list (FastLED/fbuild#1825): with no shard there is no
`sha256` guarding the bucket's bytes for that object, so the vendor is tried
first and the built-in bucket stays a last resort — unless
`FBUILD_DOWNLOAD_MIRROR_FIRST` is set, which keeps the operator's order. A
warning names the owner whose shard is unavailable. When the shard *is* loaded
but does not list the URL, the object is genuinely absent from the mirror and
the normal precedence applies.

| Variable | Meaning |
|---|---|
| `FBUILD_MIRROR_MANIFEST_URL` | Manifest source(s), comma/whitespace separated. Empty disables the manifest. Default: the Pages URL, then the raw file on `main`. |

The manifest is fetched once per process (10 s budget per source) and cached
under `<cache root>/mirror-manifest/` with a 5-minute fresh TTL (`CACHE_TTL`,
overridable via `FBUILD_MIRROR_MANIFEST_TTL_SECS`), conditional GET
(`If-None-Match` / `If-Modified-Since` -> `304 Not Modified`), monotonic
`serial` rollback rejection, and one-shot miss-triggered revalidation when a
lookup misses against a cached manifest older than 60 s (FastLED/fbuild#2239).
Top-level `mirrors[]` entries on the `Index` document steer downloads (regular
packages, per-chip slices, and prebuilt core archives) across allowlisted
artifact backends (`*.r2.dev`, `*.digitaloceanspaces.com`, `artifacts.fbuild.dev`,
etc.) without rewriting the 8,000+ shards; malformed mirror entries are dropped
individually, and a mirror host that fails 3 consecutive times in a process is
skipped by a per-process circuit breaker. If the server is down or serves
an invalid document, fbuild uses the stale cache; with no cache, it uses the
built-in rule. One invalid asset entry (non-HTTPS URL, duplicate URL, bad sha256,
wrong `kind`/`schema_version`, unsafe shard path) rejects the whole document.
A body over 8 MiB is also rejected. Downloads to the loopback host never
consult the manifest.

fbuild contacts PlatformIO only for the primary download. It never asks the
registry for checksums or alternative mirrors, and no PlatformIO mirror host is
ever a candidate. The bucket mirrors only the registry layout; GitHub URLs are
not mirrored.

## Registry index (FastLED/fbuild#1829)

`platformio_registry::RegistryClient` resolves package specs (platforms,
tools, frameworks, `lib_deps`) from the same documents instead of
PlatformIO's registry API:

- each shard component's id is `owner/type/name/version/file`, and its
  `asset.provides` lists the PlatformIO `system` values a host-specific
  archive serves (absent means any host);
- the Index keys `@names-<h>` point at `shards/names-<h>.json`, whose
  components have ids `type/name/owner` (with one archive of the package as
  the asset), so owner-less specs can find their owner. `<h>` is the first
  hex digit of the SHA-256 of the ASCII-lowercased name.

Component ids repeat the mirror bucket's key, which is the registry's own
download path, so a name the registry percent-encodes arrives in that spelling:
`owner/library/ESP32%20HUB75%20LED%20MATRIX%20PANEL%20DMA%20Display/...`.
Resolution percent-decodes ids before comparing them with a spec's display
name, and looks up the `@names-<h>` shard under both the display name and its
encoded spelling, because the generator buckets those shards by the bucket
key (FastLED/fbuild#2019).

A package the index does not list fails with `RegistryError::NotIndexed`, and
an unreachable index or shard with `RegistryError::IndexUnavailable`; neither
falls back to PlatformIO. The index lists only what the mirror bucket holds:
`site/mirror/README.md` regenerates these documents from the bucket, and the
bucket is filled by the separate mirroring tool, so a version the bucket has
not received yet cannot resolve. `platformio_registry_fixture` builds and serves an
index for tests in this and dependent crates.

### What is mirrored, and how to get a library added (FastLED/fbuild#2019)

- **No allow-list.** The bucket mirrors the PlatformIO registry catalogue
  wholesale (every package, version and file) as of the last mirror pass.
  Nothing is nominated per library. The list of what is mirrored is the index
  itself: <https://fastled.github.io/fbuild/mirror/manifest.json> maps each
  owner to a shard listing every mirrored archive. A shard's `version` is the
  date it was regenerated.
- **New releases are not followed automatically.** Two maintainer-run steps
  pick them up. The mirroring tool in `ci/mirror/` re-catalogues the registry and
  uploads new archives to the bucket. Then `ci/gen_mirror_manifest.py`
  regenerates `site/mirror/` from the bucket, and that commit publishes it.
  This repo's CI schedules neither step, so the index lags the registry until
  both run. A version released after the last pass fails with "no version ...
  matches", which names the newest mirrored version.
- **To request a library or a newer release,** open an issue at
  <https://github.com/FastLED/fbuild/issues> naming `owner/name@version`.
  Until it is mirrored, vendor the library under `lib/` or depend on its git
  URL; neither goes through the index. Both index-miss errors say this
  (`platformio_registry::INDEX_MISS_HINT`).

A failed fetch reports the attempt count and time spent, and names any mirrors tried.

## Linux installed-package seed (FastLED/fbuild#2474)

Set `FBUILD_PACKAGE_SEED_DIR` to an absolute path mounted read-only in each
runner. Keep `FBUILD_CACHE_DIR` independently writable in each slot. ARM GNU,
Teensy ARM GCC, CMSIS and CMSIS-Atmel can use the seed when their archive
has a pinned SHA-256. A valid hit returns the installed tree directly.
An absent entry, identity mismatch, or failed package layout check falls
back to the slot's regular download and verified install. The slot does
not put shared packages into its SQLite index or manage their eviction.

To populate the seed, run a trusted Linux fbuild process on the matching
architecture with `FBUILD_PACKAGE_SEED_PUBLISH_DIR` set to the writable
seed root and `FBUILD_CACHE_DIR` outside that root. Start a fresh daemon
with these variables and build a project that selects the desired
packages. The publisher verifies and extracts the pinned archive, checks
the package layout, and atomically renames the completed directory into
`installed-v1/<key>` on the same filesystem. The key binds the install
layout, package kind, name and release, host OS and architecture, and
archive SHA-256. The completion marker binds the directory to that key.
Existing valid entries are reused, and a retry replaces interrupted
staging. Publication creates only seed files and publisher locks in that
root. Keep Zccache and other mutable data outside it.

Give the publisher exclusive write access and use permissions that let
the readers traverse the published directories. Expose the seed only
through read-only mounts to jobs, without the publish variable. The
seed's integrity depends on that trust boundary. The reader checks the
completion marker and package layout without rescanning every extracted
file. Remove corrupt entries and retire old keys after readers have
finished using them.

## Local HTTP mirror proxy opt-in (FastLED/fbuild#2418)

Mirror URLs are HTTPS-only by default (#2241), with plain HTTP allowed
to loopback. An operator can additionally allow `http://172.17.0.1:<port>/...`
(the Docker bridge gateway where Dell forge-pool runners expose a local
caching proxy, normally `http://172.17.0.1:7879`) by setting
`FBUILD_ALLOW_LOCAL_MIRROR_PROXY=1` together with
`FBUILD_ARTIFACT_MIRRORS=http://172.17.0.1:7879/<prefix>`. No other plain
HTTP host is unlocked. Manifest SHA-256 and `max_bytes` checks still apply
to proxied downloads.

Fleet-side prerequisite: the proxy must have a route that serves the mirror
key space (`<prefix>/<bucket-key>`) on the runner. Without that route the
mirror 404s and the downloader falls back to the next URL.

## Host cache in front of every source (forge-ci/gh-runner#1957)

`FBUILD_HOST_CACHE=<base>` names a read-through cache on this machine. It is
off by default. When set, fbuild first asks for `<base>/<host>/<path>` of the
source it would try first, GitHub releases included, and then goes on as
without it. The base must pass the mirror test above, so
`http://172.17.0.1:7879/<prefix>` also needs `FBUILD_ALLOW_LOCAL_MIRROR_PROXY=1`.

- The cache gets one attempt. A failure, or 60 s without data, moves on to the
  normal sources.
- Checksum tests do not change. A download with a known SHA-256 is refused when
  the cache sends other bytes, and the next source is tried. Where the caller
  checks only after the download, wrong bytes fail the install, as with any
  mirror today.
- URLs with a query are never sent to the cache.
- The cache must not keep files whose URL can get new content, such as a
  release tagged `stable`.
