# GitHub Actions Workflows

CI/CD workflows for the fbuild project, covering lint, test, documentation, and binary builds.

## CI tiers

- `ci-minimal.yml` runs on ordinary PRs and `main` pushes: Linux workspace
  check, Clippy, tests, and the independent checks below. `dylint.yml` also
  runs on every PR, with native Linux, Windows, and macOS workspace passes
  behind the required `Dylint` status.
- `ci-minimal.yml` also runs once a day on a `schedule` (09:00 UTC = 01:00 PST /
  02:00 PDT). That run is the GEN-021 clause 6 **writer** for the
  default-branch caches its own validation jobs own (`linux / Check` saves the
  check-ubuntu uv cache, `dylint` the soldr lint cache, `fbuild_bin`
  fbuild-rust-debug) and the drift backstop that lets `reuse_decision`
  graduate from `shadow` to `enforce` (FastLED/fbuild#2413). It plans the core
  board set only so `fbuild_bin` has a cache key, and skips `pr_boards`:
  `nightly-platforms.yml` is already the daily board sweep.
- Add the `ci-test` PR label (or dispatch manually) for the Linux check plus
  the Arduino Uno quick/release firmware build.
- Add the `ci-full` PR label (or dispatch manually) for all boards in
  `ci/board_families.json`, Linux and Windows workspace checks, the same Dylint workflow,
  acceptance, benchmarks, QEMU runtime, fmt, docs, MSRV, board validation,
  and crate gates. The release workflow calls this tier at its selected
  commit ref before publication.
- `ci-minimal` owns the PR status `CI selected coverage`. It runs the selected
  reusable tiers when labels are present, and fails if a selected tier is
  skipped, fails, or reports incomplete full coverage. Require this stable
  status for ordinary PRs alongside `Dylint` and the independent fmt, docs,
  MSRV, board validation, and crate-gate statuses. The unselected tiers allocate no PR
  runners. The selected tier owns the Linux workspace check; when both labels
  are present, `ci-full` subsumes `ci-test`.
- The full board matrix executes identical build inputs once. Each matrix
  row carries `workflow_aliases` so every listed board workflow remains
  represented, including legacy spelling aliases.
- Board jobs never compile fbuild themselves: one `fbuild_bin` job builds it
  and uploads `fbuild-bin-linux-debug`, which `template_build.yml` downloads
  (`fbuild-artifact` / `fbuild-run-id` inputs). Caches save only from `main`.
- **README badges.** A badge tracks runs of its own `build-<board>.yml` file,
  so `nightly-platforms.yml` is a dispatcher: it compiles fbuild once, then
  `gh workflow run`s each selected board workflow with its run id. On push to
  `main` it selects only boards whose trigger paths changed
  (`ci/select_boards.py`: own test dir, family crate paths, own workflow file;
  shared paths select the `core` boards); on its daily schedule it selects
  every board (skipped when there were no commits in 24h). PRs never run the
  full board set unless labelled `ci-full`.

## Independent lightweight checks (push/PR)

- **`check-{ubuntu,windows}.yml`** -- Reusable Clippy + tests per platform (no macOS runner: macOS
  binaries are cross-built from Linux in the release matrix, see below)
- **`fmt.yml`** -- Rustfmt check
- MSRV 1.98.1 is the pinned toolchain (`rust-toolchain.toml` = `rust-version`, enforced by `ci/check_rust_toolchain_pins.py`), so every lane already compiles on it and there is no separate MSRV job | **`validate-boards.yml`** -- Board JSON validation
- **`platform-boundary-research.yml`** -- Windows/Linux reconciliation of the #1307 research inventory and RED fixture
  (pull requests run the Linux leg only: the Windows leg is bound to the nightly sweep and to `workflow_dispatch`, FastLED/fbuild#2413)
- **`loc-gate.yml`** -- Reject `.rs` files over 1000 LOC
- **`crate-gate.yml`** -- Reject new workspace crates (monocrate policy, `ci/check_workspace_crates.py`)

## Concurrency (auto-cancel superseded PR runs)

Every `pull_request`-triggered workflow declares:

```yaml
concurrency:
  group: <this-file>.yml-${{ github.event_name == 'pull_request' && github.ref || github.run_id }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}
```

Pushing again to a feature branch **cancels** the superseded runs instead of
queueing a second full copy of ~80 board builds behind them. Three details are
load-bearing:

- **Group keyed on the file name, not `github.workflow`.** Several board
  workflows share a display name on purpose (`build-due.yml` and
  `build-sam3x8e_due.yml` are both "Build Arduino Due"); keying on the display
  name would make those siblings cancel each other inside one PR.
- **Non-PR events fall back to `github.run_id`.** GitHub keeps at most **one
  pending run per group**, so a shared group would silently *drop* queued
  pushes to `main` -- the very SHAs that populate the soldr build caches and
  feed the release flow. With `run_id` each non-PR run is its own group and
  nothing on `main` is ever cancelled or dropped.
- **`cancel-in-progress` is PR-only** for the same reason.

- **A nightly never shares a group** with push/PR runs. The pending-run rule
  above cuts the other way for a scheduled workflow: `cancel-in-progress: false`
  protects the *running* run, never the pending one, so a nightly that queues
  behind a benchmark and is then overtaken by the next merge is simply
  cancelled. That is how the 2026-11-12 nightly (run `43190818367`, queued
  09:21:59Z) died two seconds after the push run for the merge of #2004 was
  created, losing the night's measurement. A scheduled workflow either declares
  no `concurrency:` at all (`nightly-platforms.yml`), scopes the group by
  `github.event_name` (`benchmark-build-comparison.yml` keeps its own `nightly`
  slot), or is unique per run via `github.run_id` (`esp32s3-size-parity.yml`).
  `ci/check_workflow_concurrency.py` enforces this too.

Exempt, with the reason recorded in `ci/check_workflow_concurrency.py`:
`template_build.yml` / `template_native_build.yml` (in a reusable workflow the
`github` context is the *caller's*, so all ~80 nightly template invocations
would share one group and cancel each other), `hw-ci.yml` (cancelling mid-flash
can wedge real hardware), and `add-to-project.yml` (fires once on PR open).

Per-board files and the CI tier workflows get the block from `ci/render_workflows.py`; everything else
carries it by hand. `ci-workflow-drift.yml` enforces both halves via
`ci/check_workflow_concurrency.py` -- a new PR-triggered workflow without the
block fails CI with a copy-paste fix.

## Scheduled Benchmarks

- **`benchmark-build-comparison.yml`** -- Arduino CLI vs PlatformIO vs fbuild Blink cold/warm benchmark; runs nightly, manually, and for relevant pushes to `main`, then publishes the one-commit `benchmark-stats` branch and deploys its site to GitHub Pages. The nightly owns its own concurrency slot, so it can overlap a push run; the publisher (`ci/publish_bench_site.py`) therefore pushes under `--force-with-lease` and retries a rejected attempt, so a rival publish can neither revert that run's `history.jsonl` row (`ci/merge_bench_history.py` unions it) nor lose its own
- **`esp32s3-size-parity.yml`** -- builds an ESP32-S3 Blink with PlatformIO and fbuild on the same pinned pioarduino platform and fails if fbuild's `firmware.bin` is larger (#1432); runs once a day and manually, never on push/PR

## Per-Board Builds (manual/reusable, called by CI tiers)

- **`build-esp32{c2,c3,c5,c6,dev,h2,p4,s2,s3}.yml`** -- ESP32 variants
- **`build-esp8266.yml`** -- ESP8266
- **`build-uno.yml`**, **`build-leonardo.yml`**, **`build-atmega8a.yml`** -- AVR classic boards
- **`build-attiny{85,88,4313}.yml`** -- ATtiny AVR boards
- **`build-ATtiny{1604,1616}.yml`**, **`build-nano_every.yml`** -- MegaAVR boards
- **`build-uno_r4_wifi.yml`** -- Renesas RA
- **`build-teensy{30,31,32,35,36,40,41,lc}.yml`** -- Teensy variants
- **`build-stm32f{103c8,103cb,103tb,411ce}.yml`**, **`build-stm32h747xi.yml`**, **`build-nucleo_f{429,439}zi.yml`** -- STM32
- **`build-sam3x8e_due.yml`**, **`build-samd{21,21_zero,51j,51p}.yml`** -- SAM/SAMD
- **`build-rp{2040,2350}.yml`** -- RP2040/RP2350
- **`build-nrf52840_dk.yml`** -- Nordic nRF52
- **`build-apollo3_{red,thing_explorable}.yml`** -- Apollo3
- **`build-mgm240.yml`** -- Silicon Labs EFR32
- **`build-ch32v003.yml`** -- CH32V003 RISC-V (48MHz, 2KB RAM, 16KB Flash)
- **`build-ch32v103.yml`** -- CH32V103 RISC-V (72MHz, 20KB RAM, 64KB Flash)
- **`build-ch32v203.yml`** -- CH32V203 RISC-V (144MHz, 20KB RAM, 64KB Flash)
- **`build-ch32v208.yml`** -- CH32V208 RISC-V + BLE 5.3 (144MHz, 64KB RAM, 128KB Flash)
- **`build-ch32v303.yml`** -- CH32V303 RISC-V (144MHz, 64KB RAM, 256KB Flash)
- **`build-ch32v307.yml`** -- CH32V307 RISC-V (144MHz, 64KB RAM, 256KB Flash, ETH+USB HS)
- **`build-ch32x035.yml`** -- CH32X035 RISC-V + USB PD (48MHz, 20KB RAM, 62KB Flash)

## Native Binaries and Templates

- **`build.yml`** -- Manual dispatch: cross-platform native binary builds
- **`release-auto.yml`** -- Version-gated GitHub/PyPI release workflow with attestations
- **`template_build.yml`** -- Reusable workflow for per-board firmware builds
- **`template_native_build.yml`** -- Reusable workflow for native Rust binary builds

### Bumping soldr

No workflow calls the marketplace action directly. Every step uses
`./.github/actions/setup-soldr`, the one composite that holds the repository's
single `forge-ci/setup-soldr@v0` reference and supplies the fleet defaults
(`s3-bucket: forge-ci-cache`, `s3-endpoint: sfo3.digitaloceanspaces.com`). Forwarding is verbatim, so a workflow still overrides
any input it needs. No step pins a soldr binary `version:`; the action installs
the latest release, so there is nothing to bump there.

To bump setup-soldr itself, edit the single `uses:` line in
`.github/actions/setup-soldr/action.yml`. It floats on the major tag `v0`
(#2123 moved the exact-SHA pins here) -- the same reference the fleet's
`forge-ci/kernal-api/.github/actions/soldr` wrapper holds.

To canary an unreleased setup-soldr change against fbuild, open a
not-for-merge PR that temporarily points that one `uses:` line at the canary
commit SHA, add the `ci-full` label so the full Linux/Windows/macOS matrix
runs, and close the PR once the result is recorded. Never merge a canary SHA
to `main`.

### Native Build Attestations

Manual `build.yml` native artifacts include `SHA256SUMS.txt` and GitHub Artifact
Attestations for every staged native file:

- `fbuild` / `fbuild.exe`
- `fbuild-daemon` / `fbuild-daemon.exe`
- `_native.abi3.so` / `_native.pyd`

After downloading and extracting a `binaries-${target}` workflow artifact:

```bash
sha256sum -c SHA256SUMS.txt
gh attestation verify fbuild --repo FastLED/fbuild
gh attestation verify fbuild-daemon --repo FastLED/fbuild
gh attestation verify _native.abi3.so --repo FastLED/fbuild
```

For Windows artifacts, verify `fbuild.exe`, `fbuild-daemon.exe`, and
`_native.pyd` instead.

### Autonomous Releases

`release-auto.yml` is dispatched explicitly with a required exact candidate SHA;
ordinary version-file pushes never start it. It follows the attested release
pattern used by `soldr`:

Publication is gated by the exact-candidate `ci-full` result, release artifact
builds, and binary smoke tests. Physical-board runtime coverage is not required
for release; hardware bring-up remains a separate optional/nightly workflow.

- reads the workspace/package version from `Cargo.toml` and `pyproject.toml`
- skips the run if the tag already exists or PyPI already has that version
- builds native artifacts through `template_native_build.yml`
- packages GitHub Release archives and creates `SHA256SUMS`
- attests the release archive checksums with GitHub Artifact Attestations
- builds fbuild wheels from the native artifacts
- publishes wheels to PyPI through Trusted Publishing

If GitHub release creation succeeds but PyPI publishing fails, run
`release-auto.yml` manually with `workflow_dispatch`. When the matching tag
already exists but PyPI has fewer than the expected wheel files, the workflow
rebuilds from that tag, skips GitHub release creation, and retries only the PyPI
publish path.

To verify a downloaded GitHub Release artifact:

```bash
gh attestation verify <path-to-release-archive> --repo FastLED/fbuild
```

To inspect the release checksums:

```bash
sha256sum -c fbuild-vX.Y.Z-SHA256SUMS.txt
```

PyPI publishing requires a Trusted Publisher configured on PyPI for:

- project: `fbuild`
- repository: `FastLED/fbuild`
- workflow: `.github/workflows/release-auto.yml`
- environment: `pypi`

The PyPI publish job declares the `pypi` GitHub environment so PyPI receives an
OIDC token with `environment: pypi`. The Trusted Publisher entry on PyPI must
match that environment exactly; otherwise PyPI rejects the exchange with
`invalid-publisher`.
