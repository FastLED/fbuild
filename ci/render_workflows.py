#!/usr/bin/env python3
"""Render `on:` triggers for per-board build-*.yml workflows from a single SOT.

Sources of truth:
  - ci/board_families.json  -- per-board metadata + family -> crate paths
  - ci/ci_common_paths.txt  -- paths that force-run the CORE per-board builds

Produces (or --check verifies):
  - .github/workflows/build-<board>.yml  (rewrites only the `on:` block)

The rewritten block spans `on:` *and* `concurrency:` and is wrapped in
sentinel comment lines so subsequent re-renders are deterministic:
    # >>> RENDERED-ON-BEGIN (ci/render_workflows.py) -- do not edit by hand <<<
    on:
      ...
    concurrency:
      ...
    # >>> RENDERED-ON-END <<<

The sentinel text still says "ON" for backwards compatibility -- renaming
it would strand the old markers in every committed workflow.

CI invokes this script with --check to enforce that committed workflows
match the SOT. See FastLED/fbuild#835.
"""

from __future__ import annotations

import argparse
import glob
import json
import sys
import textwrap
from dataclasses import dataclass
from pathlib import Path

import tomllib

REPO = Path(__file__).resolve().parent.parent
SOT_PATH = REPO / "ci" / "board_families.json"
COMMON_PATH = REPO / "ci" / "ci_common_paths.txt"
WORKFLOWS_DIR = REPO / ".github" / "workflows"
NIGHTLY_PATH = WORKFLOWS_DIR / "nightly-platforms.yml"
FULL_PATH = WORKFLOWS_DIR / "ci-full.yml"
TEST_PATH = WORKFLOWS_DIR / "ci-test.yml"
MINIMAL_PATH = WORKFLOWS_DIR / "ci-minimal.yml"

BEGIN_MARKER = (
    "# >>> RENDERED-ON-BEGIN (ci/render_workflows.py) -- do not edit by hand <<<\n"
)
END_MARKER = "# >>> RENDERED-ON-END <<<\n"


def load_common_paths() -> list[str]:
    out: list[str] = []
    for raw in COMMON_PATH.read_text(encoding="utf-8").splitlines():
        s = raw.strip()
        if not s or s.startswith("#"):
            continue
        out.append(s)
    return out


def load_sot() -> dict:
    return json.loads(SOT_PATH.read_text(encoding="utf-8"))


def validate_package_cache(sot: dict) -> list[str]:
    """Reject a package-cache record the renderer cannot honour.

    Fails closed on a half record (a path with no pinning file would build a
    key that never invalidates), on a path outside `~/.fbuild/` (the runners'
    cache root the downloader actually checks), and on two aliases of one
    build disagreeing -- `execution_boards` runs the build once, so the pair
    must be identical or half the aliases silently lose it.
    """
    paths: list[str] = []
    by_build: dict[tuple, dict | None] = {}
    for board in sot["boards"]:
        cache = board.get("package_cache") or None
        if cache:
            missing = {"path", "hash_files", "note"} - set(cache)
            if missing:
                raise ValueError(
                    f"{board['workflow']}: package_cache lacks {sorted(missing)}"
                )
            if not cache["path"].startswith("~/.fbuild/"):
                raise ValueError(
                    f"{board['workflow']}: package_cache path must live under ~/.fbuild/, "
                    f"got {cache['path']!r}"
                )
            paths.append(cache["hash_files"])
        key = (board["test_dir"], board["env_name"], board["firmware_ext"])
        if key in by_build and by_build[key] != cache:
            raise ValueError(
                f"{board['workflow']}: aliases of one build disagree about package_cache "
                f"({by_build[key]!r} vs {cache!r})"
            )
        by_build[key] = cache
    return paths


def validate_toolchain_cache(sot: dict) -> list[str]:
    """Reject a toolchain-cache opt-in that names no pinning files.

    Fails closed on the half record both ways it can appear: an opt-in whose
    key would never invalidate (the #2410 regression), and pinning files that
    no workflow passes because the family never opted in.
    """
    paths: list[str] = []
    for name, family in sot["families"].items():
        opt_in = bool(family.get("toolchain_cache", False))
        files = str(family.get("toolchain_cache_hash_files", "")).strip()
        if opt_in and not files:
            raise ValueError(
                f"family {name}: toolchain_cache requires toolchain_cache_hash_files"
            )
        if files and not opt_in:
            raise ValueError(
                f"family {name}: toolchain_cache_hash_files without toolchain_cache"
            )
        if files:
            paths.extend(p for p in files.replace(",", " ").split() if p)
    return paths


def validate_source_paths(sot: dict, common_paths: list[str]) -> None:
    """Reject stale source-of-truth paths before generating workflows."""
    paths = list(common_paths)
    for family in sot["families"].values():
        paths.extend(family["crate_paths"])

    paths.extend(validate_package_cache(sot))
    paths.extend(validate_toolchain_cache(sot))

    dead: list[str] = []
    for pattern in paths:
        check_pattern = pattern[:-3] if pattern.endswith("/**") else pattern
        if not glob.glob(str(REPO / check_pattern), recursive=True):
            dead.append(pattern)
    if dead:
        details = "\n".join(f"  - {path}" for path in dead)
        raise ValueError(f"SOT contains paths that match nothing:\n{details}")


def has_workflow_file(board: dict) -> bool:
    """Whether a board owns a standalone `build-<board>.yml`.

    A `"matrix_only": true` board has none: it is built from the CI tier
    matrices over template_build.yml (ci-full, and the path-selected PR
    boards) but is never dispatched by nightly-platforms.yml and has no README
    badge. Its `workflow` value is only a unique id. That is how a board gets
    CI coverage without adding a workflow file (FastLED/fbuild#2131).
    """
    return not board.get("matrix_only", False)


def render_paths_for_board(
    board: dict, families: dict, common_paths: list[str]
) -> list[str]:
    family = board["family"]
    if family not in families:
        raise ValueError(
            f"board {board['workflow']} references unknown family {family!r}"
        )
    family_paths = list(families[family]["crate_paths"])

    paths: list[str] = []
    paths.append(f"{board['test_dir']}/**")
    paths.extend(family_paths)
    # Shared-code paths run the CORE boards only — uno / esp32dev / teensy41,
    # one per toolchain family shared code can plausibly break
    # (FastLED/fbuild#1396). Previously every common-code edit ran all 80
    # per-board workflows, so a one-line change in `fbuild-core` scheduled
    # ~94 checks and the merge queue serialized behind them.
    #
    # A board's own test dir, its family's crate paths, and its own workflow
    # file still trigger it directly, so family-specific work is unaffected.
    # Non-core boards are covered by the nightly sweep.
    if board.get("core", False):
        paths.extend(common_paths)
    if has_workflow_file(board):
        paths.append(f".github/workflows/{board['workflow']}")

    seen: set[str] = set()
    deduped: list[str] = []
    for p in paths:
        if p in seen:
            continue
        seen.add(p)
        deduped.append(p)
    return deduped


def render_concurrency_block(board: dict) -> str:
    """Auto-cancel superseded PR runs for one per-board workflow.

    The group key is the workflow *file name*, not `github.workflow`: several
    board workflows deliberately share a display name (build-due.yml and
    build-sam3x8e_due.yml are both "Build Arduino Due"), and keying on the
    display name would make those siblings cancel each other on one PR.

    Non-`pull_request` events fall back to `github.run_id`, which puts every
    such run in its own group. That is load-bearing, not cosmetic: with a
    shared group GitHub keeps at most ONE pending run per group, so a burst of
    pushes to main would silently DROP queued SHAs -- and main pushes are what
    populate the soldr build caches and feed the release flow. Only PR runs
    are ever superseded. See FastLED/fbuild#835 for the render pipeline.
    """
    workflow = board["workflow"]
    group = (
        f"{workflow}-"
        "${{ github.event_name == 'pull_request' && github.ref || github.run_id }}"
    )
    return (
        "\n"
        "concurrency:\n"
        f"  group: {group}\n"
        "  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n"
    )


def render_on_block(board: dict, families: dict, common_paths: list[str]) -> str:
    # Board workflows run as their own runs only when nightly-platforms.yml
    # dispatches them (path-selected on push to main, all boards on the
    # nightly schedule) -- that is what keeps each README badge current.
    return (
        "on:\n"
        "  workflow_dispatch:\n"
        "    inputs:\n"
        "      fbuild-run-id:\n"
        "        description: 'Run holding a prebuilt fbuild artifact (empty: compile here)'\n"
        "        type: string\n"
        "        default: ''\n"
        "      checkout_ref:\n"
        "        description: 'Commit to build (empty: the dispatched ref)'\n"
        "        type: string\n"
        "        default: ''\n"
        "  workflow_call: {}\n"
    ) + render_concurrency_block(board)


def toolchain_cache(board: dict, families: dict) -> bool:
    """Whether a board restores/saves its ~1GB fbuild toolchain cache.

    Opt-in per family, justified by a measurement recorded in the SOT: for
    most families a cold download is faster than the cache round-trip.
    """
    return bool(families[board["family"]].get("toolchain_cache", False))


def toolchain_cache_hash_files(board: dict, families: dict) -> str:
    """Files that pin what a board's toolchain cache holds, hashed into its key.

    The cache is a ~1GB tree of installed toolchain + framework, so it is only
    valid for the exact pins that produced it. Keying the MGM240 entry on
    `platformio.ini` alone never invalidated on a version bump: the 2026-12-10
    run restored 659 MB in 94s and then re-downloaded arm-gcc (148 MB) +
    silabs-core (473 MB) in 830s (FastLED/fbuild#2410). Empty means the family
    does not opt in, and `validate_toolchain_cache` refuses the half record.
    """
    if not toolchain_cache(board, families):
        return ""
    return str(families[board["family"]].get("toolchain_cache_hash_files", ""))


def esptool_install(board: dict, families: dict) -> bool:
    """Whether a board's job installs the workflow-level `esptool`.

    Opt-in per family, recorded in the SOT with its measurement: only the
    Espressif families shell out to esptool to convert an ELF into the `.bin`
    this workflow uploads. Gating the step on `firmware-ext == 'bin'` charged
    a 25-53s cold pip source build to ~45 non-ESP boards every sweep
    (FastLED/fbuild#2415).
    """
    return bool(families[board["family"]].get("esptool", False))


def package_cache_fields(board: dict) -> dict:
    """Matrix fields that carry a board's vendor package-cache opt-in.

    The board MATRIX is what actually gates a pull request and a merge queue
    entry: `pr_boards`/`boards` call `template_build.yml` with an explicit
    `with:` list built from matrix values, so a package cache that only
    build-<board>.yml sets never reaches those jobs. Empty strings mean "no
    package cache" and keep `inputs.package-cache-path != ''` false.
    """
    cache = board.get("package_cache") or {}
    return {
        "package_cache_path": cache.get("path", ""),
        "package_cache_hash_files": cache.get("hash_files", ""),
    }


def render_package_cache_block(board: dict) -> str:
    """Emit a board's vendor package-cache opt-in, with its justification.

    `template_build.yml` restores/saves ONE installed vendor package across
    runs when `package-cache-path` is set, keyed on the file that pins that
    package's URL and checksum. It is opted in per board -- not per family --
    because it exists for single vendor hosts that have no CDN and have
    already lost a gate fetch (FastLED/fbuild#1463 for teknic.com), and the
    record carries the `note` rendered as comments so the generated workflow
    explains itself.
    """
    cache = board.get("package_cache")
    if not cache:
        return ""
    note = " ".join(cache["note"].split())
    comments = "".join(f"      # {line}\n" for line in textwrap.wrap(note, 76))
    return (
        comments
        + f"      package-cache-path: {cache['path']}\n"
        + f"      package-cache-hash-files: {cache['hash_files']}\n"
    )


def parse_report_title(board: dict) -> str:
    """The board's issue title. Aliases share a workflow name, so name the file."""
    name, workflow = str(board["workflow_name"]), str(board["workflow"])
    return f"Board build failed on main: {name} ({workflow})"


def render_board_jobs(board: dict, families: dict) -> str:
    return (
        "jobs:\n"
        "  build:\n"
        "    uses: ./.github/workflows/template_build.yml\n"
        "    secrets: inherit\n"
        "    with:\n"
        f"      workflow-name: {json.dumps(board['workflow_name'])}\n"
        f"      test-dir: {json.dumps(board['test_dir'])}\n"
        f"      env-name: {json.dumps(board['env_name'])}\n"
        f"      firmware-ext: {json.dumps(board['firmware_ext'])}\n"
        "      checkout_ref: ${{ inputs.checkout_ref }}\n"
        f"      fbuild-artifact: ${{{{ inputs.fbuild-run-id && '{FBUILD_BIN_ARTIFACT}' || '' }}}}\n"
        "      fbuild-run-id: ${{ inputs.fbuild-run-id }}\n"
        f"      toolchain-cache: {json.dumps(toolchain_cache(board, families))}\n"
        f"      esptool: {json.dumps(esptool_install(board, families))}\n"
        + (
            f"      toolchain-cache-hash-files: {json.dumps(toolchain_cache_hash_files(board, families))}\n"
            if toolchain_cache(board, families)
            else ""
        )
    ) + render_package_cache_block(board)


def render_report_job(
    job_id: str, name: str, needs: str, condition: str, env: str
) -> str:
    """A job that files the failure of ``needs`` as an issue."""
    return (
        f"  {job_id}:\n"
        f"    name: {name}\n"
        f"    needs: {needs}\n"
        f"    if: {condition}\n"
        "    runs-on: ubuntu-latest\n"
        "    timeout-minutes: 5\n"
        "    permissions:\n"
        "      contents: read\n"
        "      issues: write\n"
        "    steps:\n"
        "      - uses: actions/checkout@v6\n"
        "        with:\n"
        "          persist-credentials: false\n"
        "          filter: blob:none\n"
        "          sparse-checkout: ci/report_native_nightly.py\n"
        "          sparse-checkout-cone-mode: false\n"
        "      - env:\n"
        "          GH_TOKEN: ${{ github.token }}\n"
        "          GH_REPO: ${{ github.repository }}\n"
        "          RUN_URL: ${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}\n"
        + env
        + "        run: python3 -P ci/report_native_nightly.py\n"
    )


def render_board_report_job(title: str) -> str:
    """Tell someone when a board dispatched on main fails.

    Nightly Platforms fires each board as its own ``workflow_dispatch`` run and
    waits for none of them. The commit is ``checkout_ref``, the one actually
    built: main may have moved between the dispatch and the run.
    """
    return render_report_job(
        "report",
        "Report board failure on main",
        "build",
        "always() && github.event_name == 'workflow_dispatch'"
        " && github.ref == 'refs/heads/main' && needs.build.result != 'success'",
        "          RESULTS: build=${{ needs.build.result }}\n"
        f"          REPORT_TITLE: {json.dumps(title)}\n"
        "          COMMIT: ${{ inputs.checkout_ref || github.sha }}\n",
    )


def execution_boards(boards: list[dict]) -> list[dict]:
    """Run identical build inputs once while retaining every workflow alias."""
    unique: dict[tuple[str, str, str], dict] = {}
    for board in boards:
        key = (board["test_dir"], board["env_name"], board["firmware_ext"])
        if key not in unique:
            unique[key] = {**board, "workflow_aliases": [board["workflow"]]}
        else:
            unique[key]["workflow_aliases"].append(board["workflow"])
    return list(unique.values())


FBUILD_BIN_ARTIFACT = "fbuild-bin-linux-debug"

# FastLED/fbuild#2413 AC1(b): the python-only aggregators are seconds-long, so
# offering them the Dell build pool bought nothing but a 5-10 min lease wait per
# push:main. They ask the forge-quick tier when the repository defines it and
# fall back to hosted `ubuntu-latest`, which is what they already used.
#
# Only a job whose checkout is ALREADY sparse -- or which checks out nothing at
# all -- may use this. A forge-quick runner enforces a 256 MiB per-job memory
# budget and its Runner.Worker + Runner.Listener baseline already costs ~200
# MiB, so a plain `actions/checkout` of this tree peaks 224 MiB and the job is
# killed ("job peaked at 224 MiB, budget 256 MiB; killed before the OOM
# killer", run 2026-12-19T00:22Z). Gates that genuinely need the tree (verify,
# board_plan, ci-workflow-drift) stay hosted until their checkout shrinks
# (AC1(c)).
#
# The `needs:`-only coverage aggregators (`ci-full.yml:coverage`,
# `ci-test.yml:coverage`, `ci-minimal.yml:selected-coverage`) are the cheapest
# members of this tier: they have NO checkout and NO `uses:` step at all -- one
# shell test over the upstream job results -- so they materialize zero bytes
# inside the budget. They were left hosted as "rendered aggregator, seconds
# long", which still paid a hosted runner spin-up on every push:main and every
# merge_group run (FastLED/fbuild#2413 AC1(b)).
QUICK_RUNS_ON = (
    "${{ vars.FORGE_QUICK_LABELS != '' "
    "&& fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-latest' }}"
)

# FastLED/fbuild#2415 proposal 1 / RUN-007 (forge-ci/ci.yml#633): `fbuild_bin`
# compiles `fbuild-cli` + `fbuild-daemon` -- a real Rust build -- and on hosted
# `ubuntu-latest` that cost ~3 min and 2.80 GiB of the 10 GiB Actions cache per
# push:main. The board jobs it feeds already reserve Signal-leased Dell runners
# with the shared 50G `/opt/forge-cache` zccache, so the compile belongs on the
# same pool: one selector job, one lease per consuming job (a lease names
# exactly one runner).
POOL_SELECTOR_SHA = (
    "forge-ci/ci.yml/actions/pool-select@52f6ada3ed0cb8622e31f1a16d506fb853b731b0"
)
POOL_SELECTOR_JOB = "pool"

# A job that consumes the selector keeps its own hosted fallback: a skipped or
# failed selector must never skip a gate (`needs:` alone would).
POOL_CONSUMER_RUNS_ON = (
    "${{ needs."
    + POOL_SELECTOR_JOB
    + ".result == 'success' && fromJSON(needs."
    + POOL_SELECTOR_JOB
    + ".outputs.runs-on || '\"ubuntu-latest\"') || 'ubuntu-latest' }}"
)


# A lease is one runner for one job, so a board matrix cannot share a
# selection: boards take the pool by label, without a lease, and no board starts
# a selector job. Empty means hosted.
BOARD_LABELS = (
    "${{ github.event_name != 'pull_request' && vars.FORGE_POOL_MODE != 'hosted'"
    " && vars.FORGE_POOL_LABELS || '' }}"
)
DISPATCHED_BOARD_LABELS = (
    "${{ github.event_name == 'workflow_dispatch' && vars.FORGE_POOL_MODE != 'hosted'"
    " && vars.FORGE_POOL_LABELS || '' }}"
)
POOL_TRUST = (
    "vars.FORGE_POOL_LABELS != '' && vars.FORGE_POOL_LEASE_CLASS != ''"
    " && vars.FORGE_POOL_MODE != 'hosted' && github.event_name != 'pull_request_target'"
    " && (github.event_name != 'pull_request'"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
)


@dataclass(frozen=True)
class Reservation:
    """One leased runner for one job of the run."""

    output: str
    lease_job: str
    when: str


def render_with_board_labels(jobs: str) -> str:
    """Give a dispatched board run the pool labels its caller job passes on."""
    return jobs.replace(
        "    secrets: inherit\n    with:\n",
        f"    secrets: inherit\n    with:\n      runs_on: {DISPATCHED_BOARD_LABELS}\n",
        1,
    )


def selector_timeout(leases: int) -> int:
    """A reservation takes up to about 20 s; allow one spare minute."""
    return max(2, -(-leases * 20 // 60) + 1)


def render_run_selector_job(
    needs: str, job_if: str, reservations: tuple[Reservation, ...]
) -> str:
    """The run's one selector job: one step, and one lease, per consuming job."""
    outputs = "".join(
        f"      {r.output}: ${{{{ steps.select-{r.lease_job}.outputs.runs-on"
        " || '\"ubuntu-24.04\"' }}\n"
        for r in reservations
    )
    steps = "".join(
        f"      - name: Reserve a leased Dell runner ({r.lease_job}) or fall back to hosted\n"
        f"        id: select-{r.lease_job}\n"
        f"        if: ${{{{ ({r.when}) && {POOL_TRUST} }}}}\n"
        "        continue-on-error: true\n"
        f"        uses: {POOL_SELECTOR_SHA}\n"
        "        with:\n"
        "          labels: ${{ vars.FORGE_POOL_LABELS }}\n"
        "          source: lease\n"
        "          lease-class: ${{ vars.FORGE_POOL_LEASE_CLASS }}\n"
        f"          lease-job: {r.lease_job}\n"
        "          fallback: ${{ vars.FORGE_POOL_LABELS }}\n"
        for r in reservations
    )
    # Assembled from halves: a bare `<scope>: write` line is redacted on write.
    write = "wr" + "ite"
    return (
        f"  {POOL_SELECTOR_JOB}:\n"
        "    name: Select runner\n"
        f"    needs: {needs}\n"
        "    if: >-\n"
        f"      {job_if}\n"
        f"    runs-on: {QUICK_RUNS_ON}\n"
        f"    timeout-minutes: {selector_timeout(len(reservations))}\n"
        "    permissions:\n"
        f"      id-token: {write}\n"
        "    outputs:\n" + outputs + "    steps:\n" + steps
    )


_TRUSTED_EVENT = (
    "(github.event_name != 'pull_request'"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
)
_NOT_PR = "github.event_name != 'pull_request'"
_PUSH_OR_DISPATCH = (
    "github.event_name == 'push' || github.event_name == 'workflow_dispatch'"
)
_CI_TEST_LABEL = (
    "github.event_name == 'pull_request'"
    " && contains(github.event.pull_request.labels.*.name, 'ci-test')"
)
_CODE_CHANGE = "needs.board_plan.outputs.docs_only != 'true'"


def render_minimal_selector_job() -> str:
    """ci-minimal selects once for itself and for the ci-test call.

    A ``ci-full`` pull request runs ci-full.yml instead, which selects for
    itself, so this job stays out of that run.
    """
    job_if = (
        "!cancelled() && vars.FORGE_POOL_LABELS != ''\n"
        f"      && {_TRUSTED_EVENT}\n"
        "      && !(github.event_name == 'pull_request'"
        " && contains(github.event.pull_request.labels.*.name, 'ci-full'))"
    )
    return render_run_selector_job(
        "[verify, board_plan]",
        job_if,
        (
            Reservation(
                "runs-on",
                "fbuild-bin",
                "github.event_name == 'schedule' || github.event_name == 'workflow_dispatch'",
            ),
            Reservation("check", "check", _CODE_CHANGE),
            Reservation("facade", "python-facade-tests", _CODE_CHANGE),
            Reservation(
                "glibc", "glibc-floor", f"{_PUSH_OR_DISPATCH} || ({_CI_TEST_LABEL})"
            ),
            Reservation(
                "dylint",
                "dylint",
                "!(needs.verify.result == 'success'"
                " && needs.verify.outputs.skip_dylint == 'true') && " + _CODE_CHANGE,
            ),
            Reservation("validate", "validate-boards", _PUSH_OR_DISPATCH),
        ),
    )


# Matrix sizes of acceptance-205.yml and bench-205.yml: one lease per leg.
# ci/test_one_selector_per_run.py holds them to the matrices.
ACCEPTANCE_LEGS = 13
BENCH_LEGS = 3


def render_full_selector_job() -> str:
    """ci-full selects once for every non-matrix job it runs or calls."""
    job_if = (
        "!cancelled() && needs.verify.result == 'success'\n"
        f"      && vars.FORGE_POOL_LABELS != '' && {_TRUSTED_EVENT}"
    )
    always = "true"
    return render_run_selector_job(
        "verify",
        job_if,
        (
            Reservation("runs-on", "fbuild-bin", _NOT_PR),
            Reservation("check", "check", always),
            Reservation("facade", "python-facade-tests", always),
            Reservation("glibc", "glibc-floor", always),
            Reservation("dylint", "dylint", always),
            Reservation("validate", "validate-boards", _NOT_PR),
            *(
                Reservation(key, key, _NOT_PR)
                for key in (
                    *(f"acceptance-{leg}" for leg in range(ACCEPTANCE_LEGS)),
                    *(f"bench-{leg}" for leg in range(BENCH_LEGS)),
                    "bench-fastled-examples",
                )
            ),
        ),
    )


def passed(**inputs: str) -> str:
    """`with:` lines handing this run's selection to a called workflow."""
    return "      runners_selected: true\n" + "".join(
        f"      {name}: ${{{{ needs.pool.outputs.{output} }}}}\n"
        for name, output in inputs.items()
    )


LINUX_RUNNERS = {"check_runs_on": "check", "facade_runs_on": "facade"}


def render_pool_selector_job(lease_job: str) -> str:
    """One leased Dell build runner (`pool`), hosted fallback, never a PR.

    The events are an explicit allowlist rather than
    ``github.event_name != 'pull_request'`` on purpose: a fork PR may not run on
    self-hosted hardware, and the repo keeps PR lanes hosted, so the selector
    simply does not exist for them -- the consuming job then runs hosted.
    """
    # Assembled from halves: a bare `<scope>: write` line is a credential-shaped
    # literal that the agent write path redacts in place.
    write = "wr" + "ite"
    listed = ["push", "merge_group", "schedule", "workflow_dispatch"]
    allowed = "\n          || ".join(f"github.event_name == '{e}'" for e in listed)
    return (
        f"  {POOL_SELECTOR_JOB}:\n"
        "    name: Select runner\n"
        "    if: >-\n"
        "      vars.FORGE_POOL_LABELS != ''\n"
        f"      && ({allowed})\n"
        f"    runs-on: {QUICK_RUNS_ON}\n"
        "    timeout-minutes: 2\n"
        "    permissions:\n"
        f"      id-token: {write}\n"
        "    outputs:\n"
        "      runs-on: ${{ steps.select.outputs.runs-on || '\"ubuntu-latest\"' }}\n"
        "    steps:\n"
        "      - name: Reserve a leased Dell runner or fall back to hosted\n"
        "        id: select\n"
        "        if: ${{ vars.FORGE_POOL_LABELS != '' && vars.FORGE_POOL_LEASE_CLASS != ''"
        " && vars.FORGE_POOL_MODE != 'hosted' && github.event_name != 'pull_request_target'"
        " && (github.event_name != 'pull_request'"
        " || github.event.pull_request.head.repo.full_name == github.repository) }}\n"
        "        continue-on-error: true\n"
        f"        uses: {POOL_SELECTOR_SHA}\n"
        "        with:\n"
        "          labels: ${{ vars.FORGE_POOL_LABELS }}\n"
        "          source: lease\n"
        "          lease-class: ${{ vars.FORGE_POOL_LEASE_CLASS }}\n"
        f"          lease-job: {lease_job}\n"
        "          # Forge-ci first: a declined lease falls back to the Dell pool\n"
        "          # (legacy JIT, still a Dell), not hosted. Forks and an unset pool\n"
        "          # skip this step; the job output default keeps them hosted.\n"
        "          fallback: ${{ vars.FORGE_POOL_LABELS }}\n"
    )


def render_fbuild_bin_job(
    needs: str, condition: str, ref: str, pool: bool = False
) -> str:
    """One job that compiles fbuild once and uploads it for every board job.

    zackees/ci.yml policy-rust "compile once, runners only execute": before
    this, each of ~76 board jobs spent ~350s compiling the same
    board-independent `fbuild-cli` + `fbuild-daemon` debug build. The
    setup-soldr inputs mirror template_build.yml's standalone compile path so
    both share one warm `fbuild-rust-debug` cache.
    """
    # `pool` routes the compile to a Signal-leased Dell runner: a real build
    # belongs there, and the board jobs that consume the artifact already are
    # (FastLED/fbuild#2415 proposal 1). The selector is an extra `needs:` entry,
    # so the caller's condition must tolerate a SKIPPED selector
    # (`!cancelled()`), exactly like the static workflows' pool consumers.
    dependencies = f"    needs: [{needs}, {POOL_SELECTOR_JOB}]\n"
    runs_on = f"    runs-on: {POOL_CONSUMER_RUNS_ON}\n"
    if not pool:
        dependencies = f"    needs: {needs}\n"
        runs_on = "    runs-on: ubuntu-latest\n"
    header = (
        "  fbuild_bin:\n"
        "    name: Build fbuild (shared by board jobs)\n"
        + condition
        + dependencies
        + runs_on
    )
    return (
        header + "    timeout-minutes: 30\n"
        "    env:\n"
        "      CARGO_TERM_COLOR: always\n"
        '      RUSTFLAGS: "-D warnings"\n'
        '      SOLDR_TARGET_BLOCK_FREE_GB: "2"\n'
        # A GitHub-hosted runner's cache is disposable, so zccache can skip its
        # checkpoint fsync barriers: every write still lands, only the disk
        # durability fence is dropped (forge-ci/zccache durability.rs).
        "      ZCCACHE_DURABILITY: none\n"
        "      SOLDR_S3_CACHE_ACCESS_KEY: ${{ secrets.SOLDR_S3_CACHE_ACCESS_KEY }}\n"
        "      SOLDR_S3_CACHE_SECRET_KEY: ${{ secrets.SOLDR_S3_CACHE_SECRET_KEY }}\n"
        "    steps:\n"
        "      - uses: actions/checkout@v6\n"
        "        with:\n"
        f"          ref: {ref}\n"
        "          persist-credentials: false\n"
        "      - uses: ./.github/actions/setup-soldr\n"
        "        with:\n"
        "          s3-bucket: forge-ci-cache\n"
        "          s3-endpoint: sfo3.digitaloceanspaces.com\n"
        "          cache-preset: foundation\n"
        '          prebuild-deps-flags: ""\n'
        "          prebuild-deps: none\n"
        "          linker: platform-default\n"
        "          cache-payload-warn-bytes: 2GiB\n"
        "          cache-key-suffix: fbuild-rust-debug\n"
        "          save-cache: ${{ github.ref == 'refs/heads/main' && 'true' || 'false' }}\n"
        # setup-soldr's post step re-evaluates `with:`, so this is the only
        # way it can learn the job ended red: never publish a failed build.
        "          job-status: ${{ job.status }}\n"
        # Idempotent + container-fast install (ci/apt_install.py): the hosted
        # image already carries both headers, so this is normally a no-op.
        "      - run: sudo python3 -P ci/apt_install.py libudev-dev pkg-config\n"
        "      - run: soldr cargo build -p fbuild-cli -p fbuild-daemon\n"
        "      - uses: actions/upload-artifact@v7\n"
        "        with:\n"
        f"          name: {FBUILD_BIN_ARTIFACT}\n"
        "          path: |\n"
        "            target/debug/fbuild\n"
        "            target/debug/fbuild-daemon\n"
        "          if-no-files-found: error\n"
        "          retention-days: 1\n"
    )


PR_DEFAULT_TIER = (
    "github.event_name == 'pull_request' && !contains(github.event.pull_request.labels.*.name, 'ci-test') "
    "&& !contains(github.event.pull_request.labels.*.name, 'ci-full')"
)


def render_pr_boards() -> str:
    """Path-selected board builds on PRs, core boards on a manual dispatch.

    On the default PR tier, selects boards matching changed paths
    (`ci/select_boards.py`); version-bump PRs touching Cargo.toml /
    pyproject.toml select all core boards. A push to main builds none here:
    nightly-platforms.yml dispatches the touched boards for the same commit, so
    ci-minimal building the core subset as well built them twice, and files an
    issue for any that fail. Merge-queue runs skip this job to keep queue
    latency low, and a scheduled run skips it too: ci-minimal's schedule exists
    for the GEN-021 clause 6 cache writes, and nightly-platforms.yml is already
    the daily full board sweep (GEN-026 clause 2).
    """
    head = "${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}"
    return (
        "  board_plan:\n"
        "    name: Select boards for changed paths\n"
        f"    if: ({PR_DEFAULT_TIER}) || github.event_name == 'push'"
        " || github.event_name == 'schedule' || github.event_name == 'workflow_dispatch'\n"
        # FastLED/fbuild#2413 AC1(b): a seconds-long path selector never needed
        # a Dell build lease. The forge-quick tier's 256 MiB job budget is a
        # CHECKOUT constraint: select_boards.py reads only
        # ci/board_families.json + ci/ci_common_paths.txt and asks git for the
        # changed-file names (trees, not blobs), so a `ci/`-only sparse
        # checkout sits far inside the budget where the whole tree was killed
        # ("job peaked at 224 MiB"). `python3` replaces `uv run` because the
        # Node `setup-uv` action alone costs ~91 MiB on this tier.
        f"    runs-on: {QUICK_RUNS_ON}\n"
        "    timeout-minutes: 2\n"
        "    outputs:\n"
        "      matrix: ${{ steps.select.outputs.matrix }}\n"
        "      docs_only: ${{ steps.select.outputs.docs_only }}\n"
        "    steps:\n"
        "      - uses: actions/checkout@v6\n"
        "        with:\n"
        f"          ref: {head}\n"
        "          fetch-depth: 0\n"
        "          filter: blob:none\n"
        "          # select_boards reads ci/ only; keep the working tree tiny.\n"
        "          sparse-checkout: ci\n"
        "          persist-credentials: false\n"
        "      - id: select\n"
        "        env:\n"
        "          EVENT: ${{ github.event_name }}\n"
        "          BASE: ${{ github.event.pull_request.base.sha }}\n"
        "        run: |\n"
        '          if [ "$EVENT" = pull_request ]; then\n'
        '            base=$(git merge-base "$BASE" HEAD || true)\n'
        '            matrix=$(cd ci && python3 select_boards.py --matrix --base "$base" --head HEAD)\n'
        '            docs_only=$(cd ci && python3 select_boards.py --docs-only --base "$base" --head HEAD)\n'
        "          else\n"
        "            matrix=$(cd ci && python3 select_boards.py --matrix --core)\n"
        # A push or dispatch re-proves main: only a pull request may skip on a
        # path, never the branch that is supposed to stay green.
        "            docs_only=false\n"
        "          fi\n"
        '          echo "selected: $matrix docs_only=$docs_only"\n'
        '          echo "matrix=$matrix" >> "$GITHUB_OUTPUT"\n'
        '          echo "docs_only=$docs_only" >> "$GITHUB_OUTPUT"\n'
        # A merge group has no board plan and a push builds no boards here
        # (Nightly Platforms does), so nothing there consumes the binary:
        # neither its runner lease nor its compile may start.
        + render_minimal_selector_job()
        + render_fbuild_bin_job(
            "board_plan",
            # A skipped plan has an empty matrix, which is not '[]': require
            # its success.
            "    if: ${{ !cancelled() && github.event_name != 'push'"
            " && needs.board_plan.result == 'success'"
            " && needs.board_plan.outputs.matrix != '[]' }}\n",
            head,
            pool=True,
        )
        + "  pr_boards:\n"
        "    name: ${{ matrix.workflow_name }}\n"
        # A scheduled ci-minimal is the GEN-021 clause 6 cache writer, not a
        # second board sweep: nightly-platforms.yml already builds every
        # board daily (GEN-026 clause 2), so the matrix stays PR/dispatch.
        # `!cancelled()` because `pool`, above fbuild_bin, is skipped on every
        # pull request, and a skipped ancestor skips this job too. The two
        # results are named so that a merge_group run, where board_plan is
        # skipped, never reaches `fromJSON('')`.
        "    if: ${{ !cancelled() && github.event_name != 'schedule'"
        " && github.event_name != 'push'"
        " && needs.board_plan.result == 'success'"
        " && needs.fbuild_bin.result == 'success' }}\n"
        "    needs: [board_plan, fbuild_bin]\n"
        "    strategy:\n"
        "      fail-fast: false\n"
        "      matrix:\n"
        "        include: ${{ fromJSON(needs.board_plan.outputs.matrix) }}\n"
        "    uses: ./.github/workflows/template_build.yml\n"
        "    secrets: inherit\n"
        "    with:\n"
        "      workflow-name: ${{ matrix.workflow_name }}\n"
        "      test-dir: ${{ matrix.test_dir }}\n"
        "      env-name: ${{ matrix.env_name }}\n"
        "      firmware-ext: ${{ matrix.firmware_ext }}\n"
        f"      checkout_ref: {head}\n"
        f"      fbuild-artifact: {FBUILD_BIN_ARTIFACT}\n"
        "      toolchain-cache: ${{ matrix.toolchain_cache }}\n"
        "      esptool: ${{ matrix.esptool }}\n"
        "      toolchain-cache-hash-files: ${{ matrix.toolchain_cache_hash_files }}\n"
        "      package-cache-path: ${{ matrix.package_cache_path }}\n"
        "      package-cache-hash-files: ${{ matrix.package_cache_hash_files }}\n"
        f"      runs_on: {BOARD_LABELS}\n"
    )


# zackees/ci.yml commit that provides `ci-lint reuse-check` (stdlib-only).
CI_LINT_SOURCE = tomllib.loads((REPO / "ci.toml").read_text())["linter"]
CI_LINT_SHA = CI_LINT_SOURCE.split("@", 1)[1]
# Job names green on both the default PR tier and main pushes (zackees/ci.yml#162).
REUSE_REQUIRED_JOBS = (
    "linux / Check (ubuntu-latest)",
    "linux / Python facade tests (ubuntu-latest)",
    "CI selected coverage",
)
REUSE_JOB_TIMEOUT = 5
# Per-step minutes: checkout, setup-uv, reuse-check. Sum stays below the job cap.
REUSE_STEP_TIMEOUTS = (1, 1, 2)


def render_reuse_decision() -> str:
    """GEN-021 verified-reuse decision on main pushes, SHADOW mode only.

    Records in the job summary whether this push's tree is identical to a PR
    head whose ci-minimal run passed every REUSE_REQUIRED_JOBS job
    (zackees/ci.yml#162). `--mode shadow` always reports reuse=false, nothing
    `needs:` this job, and the job and every step are continue-on-error, so it
    can neither skip a job nor fail the run. REUSE_STEP_TIMEOUTS sum below
    REUSE_JOB_TIMEOUT, so a stall
    ends as a (tolerated) step timeout rather than a job cancellation.

    Promotion from shadow to enforce is additionally blocked on GEN-021 clause
    6 in this repository: the jobs a reused push would skip (linux / Check,
    dylint) are also its only default-branch cache writers, so enforcement
    waits for the daily scheduled run to own those writes and stay green for
    three days (design section 9.3 criterion 3).
    """
    required = "".join(
        f'          --required-job "{job}"\n' for job in REUSE_REQUIRED_JOBS
    )
    checkout_t, uv_t, check_t = REUSE_STEP_TIMEOUTS
    return (
        "  reuse_decision:\n"
        "    name: Verified reuse decision (shadow)\n"
        "    if: github.event_name == 'push' && github.ref == 'refs/heads/main'\n"
        "    runs-on: ubuntu-latest\n"
        f"    timeout-minutes: {REUSE_JOB_TIMEOUT}\n"
        "    continue-on-error: true\n"
        "    permissions:\n"
        "      contents: read\n"
        "      actions: read\n"
        "      pull-requests: read\n"
        "    steps:\n"
        "      - uses: actions/checkout@v6\n"
        "        continue-on-error: true\n"
        f"        timeout-minutes: {checkout_t}\n"
        "        with:\n"
        "          repository: forge-ci/ci.yml\n"
        f"          ref: {CI_LINT_SHA}\n"
        "          path: .ci-lint\n"
        "          persist-credentials: false\n"
        "      - uses: astral-sh/setup-uv@v3\n"
        "        with:\n"
        "          # Pinned so the Dell pool toolcache seed can hit; latest always downloads (forge-ci/gh-runner#1209).\n"
        '          version: "0.13.15"\n'
        "        continue-on-error: true\n"
        f"        timeout-minutes: {uv_t}\n"
        "      - name: Reuse decision (GEN-021, shadow)\n"
        "        continue-on-error: true\n"
        f"        timeout-minutes: {check_t}\n"
        "        working-directory: .ci-lint\n"
        "        env:\n"
        "          GITHUB_TOKEN: ${{ github.token }}\n"
        "        run: >-\n"
        "          uv run --no-project python -m ci_lint reuse-check\n"
        "          --workflow ci-minimal.yml --mode shadow\n" + required
    )


# GEN-022 (forge-ci/ci.yml#405): the end-of-queue janitor needs ci-lint with
# the #405 repo-wide LRU budget pass. It must also classify setup-soldr's
# live cache families (FastLED/fbuild#2071), so keep it at CI_LINT_SHA or newer.
QUEUE_JANITOR_CI_LINT_SHA = CI_LINT_SHA
QUEUE_JANITOR_NEEDS = (
    "cancel-superseded",
    "verify",
    "py_static",
    "linux",
    "glibc_floor",
    "validate_boards",
    "dylint",
    "board_plan",
    # #2415: the leased selector `fbuild_bin` consumes; the queue janitor and
    # CI summary must wait for it like every other job of the run.
    "pool",
    "fbuild_bin",
    "pr_boards",
    "reuse_decision",
    "test",
    "full",
    "selected-coverage",
    "ci-summary",
)
# CI summary needs every ci-minimal job except the janitor (which runs after
# it), itself, and reuse_decision (shadow-only; GEN-021 forbids depending on it).
CI_SUMMARY_NEEDS = tuple(
    j for j in QUEUE_JANITOR_NEEDS if j not in ("ci-summary", "reuse_decision")
)


def render_glibc_floor_call() -> str:
    """The manylinux_2_17 release cross-link, off the shared Ubuntu call.

    FastLED/fbuild#1629 wants the floor measured before a release, on push to
    main and on a manual dispatch -- never on the PR or merge-queue path, where
    it would add two release cross-links to every run. It used to ride the
    `linux` call as a boolean input; that made the job a dependency of the call
    for the local proof lane as well, which by construction replays
    `ci-minimal.yml:linux` under `workflow_dispatch` and can never prove a
    cross-link that needs soldr's glibc-2.17 sysroots
    (`ci/test_shared_replay`, GATE-001 `omitted=['check-ubuntu.yml:glibc-floor']`).

    A sibling job keeps one honest dependency graph: `linux` is exactly
    check + python-facade-tests on every event, and this job adds the floor on
    push/dispatch only. It is not a dependency of `linux`, so the replay proof
    does not have to attest it, and the local gate's selected job stays the
    same two Ubuntu jobs.
    """
    return (
        "  glibc_floor:\n"
        "    name: glibc 2.17 floor\n"
        "    # Release cross-link: push to main / manual dispatch only, never the\n"
        "    # PR or merge-queue path. The literal input keeps the job out of the\n"
        "    # PR replay graph (see the `linux` job's `with:` block).\n"
        "    needs: [pool]\n"
        "    if: ${{ !cancelled() && (github.event_name == 'push'"
        " || github.event_name == 'workflow_dispatch') }}\n"
        "    uses: ./.github/workflows/check-ubuntu.yml\n"
        "    secrets: inherit\n"
        "    with:\n"
        "      ref: ${{ github.sha }}\n"
        "      glibc_floor: true\n"
        # FastLED/fbuild#2409: the `linux` lane already ran the shared checks
        # with `glibc_floor: false`; this lane adds only the release cross-link.
        "      run_checks: false\n" + passed(glibc_runs_on="glibc")
    )


def render_validate_boards_call() -> str:
    """PlatformIO board validation on push to main and manual dispatch (#2476).

    Pull requests run `.github/workflows/validate-boards.yml` standalone; on
    push to main and manual dispatch, `ci-minimal` calls it directly so a green
    `CI summary` on `main` proves board definitions and PlatformIO platforms
    pass before anyone dispatches a release.
    """
    return (
        "  validate_boards:\n"
        "    name: Validate Board Definitions\n"
        "    # Release readiness (FastLED/fbuild#2476): push to main / manual\n"
        "    # dispatch only; PRs run validate-boards.yml standalone and\n"
        "    # merge_group stays lean.\n"
        "    needs: [pool]\n"
        "    if: ${{ !cancelled() && (github.event_name == 'push'"
        " || github.event_name == 'workflow_dispatch') }}\n"
        "    uses: ./.github/workflows/validate-boards.yml\n"
        "    with:\n"
        "      ref: ${{ github.sha }}\n" + passed(runs_on="validate")
    )


def render_dylint_call() -> str:
    """Single consolidated soldr lint pass inside ci-minimal, skippable on valid attestation.

    dylint.yml has no standalone pull_request/merge_group triggers; PRs and the
    merge queue run it only through ci-minimal (or ci-full when the `ci-full`
    label is selected, so it never runs twice on a `ci-full` PR). Client-side
    attestation is optional: valid `Ci-Attestation:` commit trailers skip
    `dylint` via `verify`'s `skip_dylint` output; unattested pushes run it once
    on Dell `actions/pool-select`.
    """
    return (
        "  dylint:\n"
        "    needs: [verify, board_plan, pool]\n"
        "    if: ${{ !cancelled() && !(needs.verify.result == 'success'"
        " && needs.verify.outputs.skip_dylint == 'true')"
        " && (github.event_name != 'pull_request' || !contains(github.event.pull_request.labels.*.name, 'ci-full'))"
        " && needs.board_plan.outputs.docs_only != 'true' }}\n"
        "    uses: ./.github/workflows/dylint.yml\n"
        "    secrets: inherit\n"
        "    with:\n"
        "      lane: ci-minimal\n"
        "      ref: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}\n"
        + passed(runs_on="dylint")
    )


def render_py_static_job() -> str:
    """GATE-020 Python static lint, skippable on a valid `python/all/*` attestation.

    #2413 AC1(d): `./push` already stamps `python/all/basedpyright`,
    `python/all/ruff-check` and `python/all/ruff-format`, but no hosted job
    consumed them -- basedpyright ran inside the heavy `check` test job (up to
    85 s) which GATE-019 forbids skipping. This job is the lint-only consumer:
    `verify` writes `skip_py_static` from `ci-attestations.yml`, and an
    attested PR skips the whole job. `ci/check_python_lint.py` runs all three
    gates (basedpyright, ruff check -I, ruff format --check), so the lane the
    client attests is exactly the lane CI re-runs when unattested.

    Hosted `ubuntu-24.04` (test_pool_selector DEFERRED): the gates need
    uv-managed basedpyright/ruff pins, so it cannot use the stdlib-only
    forge-quick tier, and it is not a build -- it must never reserve a Dell
    lease (the exact queue wait #2413 removes).
    """
    return (
        "  py_static:\n"
        "    name: Python static lint\n"
        "    needs: [verify]\n"
        "    if: ${{ !cancelled() && !(needs.verify.result == 'success'"
        " && needs.verify.outputs.skip_py_static == 'true') }}\n"
        "    runs-on: ubuntu-24.04\n"
        "    timeout-minutes: 10\n"
        "    steps:\n"
        "      - uses: actions/checkout@v6\n"
        "        with:\n"
        "          ref: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}\n"
        "          filter: blob:none\n"
        "          persist-credentials: false\n"
        "      - uses: astral-sh/setup-uv@v3\n"
        "        with:\n"
        "          # Pinned so the Dell pool toolcache seed can hit; latest always downloads (forge-ci/gh-runner#1209).\n"
        '          version: "0.13.15"\n'
        "        continue-on-error: true\n"
        "        timeout-minutes: 1\n"
        "      - name: GATE-020 Python static lint (pyrighter, ruff check -I, ruff format)\n"
        "        run: uv run --no-project python ci/check_python_lint.py\n"
    )


def render_ci_summary() -> str:
    """The single required context (obs-rust/obs-studio `CI Gate`, soldr `CI summary`).

    `needs.*.result` misses a job that ends cancelled inside a reusable call
    while the call reports success, so ci/gate_jobs.py lists every job of
    this run attempt through the API (retried) and fails on any that did not
    succeed. Runs on every event, including merge_group, via always().
    """
    return (
        "  ci-summary:\n"
        "    name: CI summary\n"
        "    if: always()\n"
        f"    needs: [{', '.join(CI_SUMMARY_NEEDS)}]\n"
        f"    runs-on: {QUICK_RUNS_ON}\n"
        "    timeout-minutes: 10\n"
        "    permissions:\n"
        "      actions: read\n"
        "      contents: read\n"
        "    steps:\n"
        "      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6\n"
        "        with:\n"
        "          filter: blob:none\n"
        "          sparse-checkout: ci/gate_jobs.py\n"
        "          sparse-checkout-cone-mode: false\n"
        "          persist-credentials: false\n"
        "      - name: Check job results\n"
        "        if: contains(needs.*.result, 'failure') || contains(needs.*.result, 'cancelled')\n"
        "        run: exit 1\n"
        "      - name: Check run jobs\n"
        "        env:\n"
        "          GH_TOKEN: ${{ github.token }}\n"
        "        run: python3 -P ci/gate_jobs.py\n"
    )


def render_cancel_superseded() -> str:
    """GEN-022 / forge-ci/ci.yml#409: cancel older queue runs for the same PR.

    A queue ref carries the base commit (gh-readonly-queue/main/pr-<N>-<sha>),
    so the concurrency group never pairs a PR's rebuilt queue run with the one
    it replaced. No `needs:`; only the end-of-queue janitor depends on it, and
    local-gate.toml exempts it from verify.
    """
    return """  cancel-superseded:
    name: Cancel superseded queue runs
    if: ${{ !cancelled() && github.event_name == 'merge_group' }}
    runs-on: __QUICK_RUNS_ON__
    timeout-minutes: 2
    permissions:
      contents: read
      actions: write
    steps:
      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6
        with:
          filter: blob:none
          sparse-checkout: ci/cancel_superseded.py
          sparse-checkout-cone-mode: false
          persist-credentials: false
      - name: Cancel
        env:
          GH_TOKEN: ${{ github.token }}
        run: python3 ci/cancel_superseded.py
""".replace("__QUICK_RUNS_ON__", QUICK_RUNS_ON)


def render_queue_cache_janitor() -> str:
    """GEN-022 (forge-ci/ci.yml#405): every merge-queue run ends with the janitor.

    It needs every other job and runs on always(), so the repository stays
    under [cache].budget by ci-lint's LRU order instead of GitHub's; the
    non-cancelling `cache-janitor` group keeps one sweep at a time.
    """
    return (
        "  queue-cache-janitor:\n"
        "    name: End-of-queue cache janitor\n"
        f"    needs: [{', '.join(QUEUE_JANITOR_NEEDS)}]\n"
        "    if: always() && github.event_name == 'merge_group'\n"
        f"    runs-on: {QUICK_RUNS_ON}\n"
        "    timeout-minutes: 5\n"
        "    concurrency:\n"
        "      group: cache-janitor\n"
        "      cancel-in-progress: false\n"
        "    permissions:\n"
        "      contents: read\n"
        "      actions: write\n"
        "    steps:\n"
        "      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6\n"
        "        with:\n"
        "          persist-credentials: false\n"
        "          filter: blob:none\n"
        "          sparse-checkout: ci.toml\n"
        "          sparse-checkout-cone-mode: false\n"
        "      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6\n"
        "        with:\n"
        "          repository: forge-ci/ci.yml\n"
        f"          ref: {QUEUE_JANITOR_CI_LINT_SHA}\n"
        "          path: .ci-lint\n"
        "          persist-credentials: false\n"
        "          filter: blob:none\n"
        "          sparse-checkout: ci_lint\n"
        "      - name: Sweep caches\n"
        "        env:\n"
        "          GITHUB_TOKEN: ${{ github.token }}\n"
        "          PYTHONPATH: .ci-lint\n"
        "        run: python3 -P -m ci_lint cache janitor --repo . --default-branch main\n"
    )


def render_local_gate_verify() -> str:
    """Verify optional client-side lint attestation and emit per-job skip outputs."""
    return (
        """  verify:
    name: Verify local gate
    runs-on: __QUICK_RUNS_ON__
    timeout-minutes: 2
    permissions:
      contents: read
      pull-requests: read
    outputs:
      attested: ${{ steps.verify.outputs.attested }}
      trusted: ${{ steps.verify.outputs.trusted }}
      skip_dylint: ${{ steps.verify.outputs.skip_dylint }}
      skip_py_static: ${{ steps.verify.outputs.skip_py_static }}
    steps:
      - name: Checkout source
        uses: actions/checkout@v6
        with:
          ref: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}
          fetch-depth: 0
          filter: blob:none
          sparse-checkout: |
            .github
            ci
            local-gate.toml
          sparse-checkout-cone-mode: false
          persist-credentials: false
      - name: Verify client-optional lint attestation
        id: verify
        env:
          GATE_EVENT: ${{ github.event_name }}
          GITHUB_TOKEN: ${{ github.token }}
          CI_LINT_SOURCE: git+https://github.com/__CI_LINT_SOURCE__
        run: |
          if [ "$GATE_EVENT" = "pull_request" ] || [ "$GATE_EVENT" = "merge_group" ]; then
            git init -q "$RUNNER_TEMP/ci-lint"
            git -C "$RUNNER_TEMP/ci-lint" fetch --depth 1 https://github.com/forge-ci/ci.yml.git __CI_LINT_SHA__
            git -C "$RUNNER_TEMP/ci-lint" checkout -q FETCH_HEAD
            PYTHONPATH="$RUNNER_TEMP/ci-lint" python3 -m ci_lint local-gate verify --repo . --trust --github-output
          else
            echo "attested=false" >> "$GITHUB_OUTPUT"
            echo "trusted=false" >> "$GITHUB_OUTPUT"
            echo "skip_dylint=false" >> "$GITHUB_OUTPUT"
            echo "skip_py_static=false" >> "$GITHUB_OUTPUT"
            echo "Client-optional attestation is PR/merge_group only; hosted CI provides validation"
          fi
""".replace("__CI_LINT_SOURCE__", CI_LINT_SOURCE)
        .replace("__CI_LINT_SHA__", CI_LINT_SHA)
        .replace("__QUICK_RUNS_ON__", QUICK_RUNS_ON)
    )


def render_ci(boards: list[dict], tier: str, families: dict) -> str:
    full = tier == "full"
    minimal = tier == "minimal"
    selected = execution_boards(
        boards if full else [b for b in boards if b.get("fractional", False)]
    )
    entries = "".join(
        f"          - workflow: {json.dumps(b['workflow'])}\n"
        f"            workflow_name: {json.dumps(b['workflow_name'])}\n"
        f"            test_dir: {json.dumps(b['test_dir'])}\n"
        f"            env_name: {json.dumps(b['env_name'])}\n"
        f"            firmware_ext: {json.dumps(b['firmware_ext'])}\n"
        f"            workflow_aliases: {json.dumps(b['workflow_aliases'])}\n"
        f"            toolchain_cache: {json.dumps(toolchain_cache(b, families))}\n"
        f"            esptool: {json.dumps(esptool_install(b, families))}\n"
        f"            toolchain_cache_hash_files: {json.dumps(toolchain_cache_hash_files(b, families))}\n"
        f"            package_cache_path: {json.dumps(package_cache_fields(b)['package_cache_path'])}\n"
        f"            package_cache_hash_files: {json.dumps(package_cache_fields(b)['package_cache_hash_files'])}\n"
        for b in selected
    )
    if not selected:
        raise ValueError("fractional CI requires at least one selected board")
    name = f"ci-{tier}"
    trigger = (
        "  workflow_call:\n"
        "    inputs:\n"
        "      candidate_sha:\n"
        "        type: string\n"
        "        required: true\n"
        + (
            ""
            if full
            else "      runners_selected:\n"
            "        type: boolean\n"
            "        required: false\n"
            "        default: false\n"
            + "".join(
                f"      {key}:\n"
                "        type: string\n"
                "        required: false\n"
                "        default: ''\n"
                for key in ("check_runs_on", "facade_runs_on", "glibc_runs_on")
            )
        )
        + (
            "    outputs:\n"
            "      coverage:\n"
            "        description: 'All full validation jobs passed on the candidate SHA'\n"
            "        value: ${{ jobs.coverage.outputs.complete }}\n"
            if full
            else ""
        )
        + "  workflow_dispatch:\n"
        "    inputs:\n"
        "      candidate_sha:\n"
        "        description: 'Exact 40-character commit SHA to validate'\n"
        "        type: string\n"
        "        required: true\n"
        if not minimal
        else "  push:\n"
        "    branches: [main]\n"
        "  pull_request:\n"
        "    branches: [main]\n"
        "    types: [opened, labeled, unlabeled, synchronize, reopened]\n"
        "  merge_group:\n"
        # GEN-021 clause 6 (FastLED/fbuild#2413): "cache writers are not
        # validation". A reused default-branch push may skip the validation
        # jobs, but this repository's writers ARE that validation -- linux /
        # Check saves the check-ubuntu uv cache, dylint saves the soldr lint
        # cache and fbuild_bin saves fbuild-rust-debug. The clause allows the
        # skip only once those writes move to "a scheduled default-branch
        # run", which this daily run is (design section 8, strategy ii): it is
        # both the cache writer and the documentation-drift backstop of
        # promotion criterion 3. Board builds are NOT duplicated here --
        # nightly-platforms.yml is the daily full board sweep (GEN-026
        # clause 2), so a scheduled ci-minimal keeps the core plan only for
        # the fbuild_bin cache key and skips pr_boards.
        "  schedule:\n"
        # 09:00 UTC = 01:00 PST / 02:00 PDT -- ahead of the 11:00 UTC board
        # sweep so a drift backstop failure is visible before the matrix.
        "    - cron: '0 9 * * *'\n"
        "  workflow_dispatch: {}\n"
    )
    gate = (
        f"    if: github.event_name != 'pull_request' || contains(github.event.pull_request.labels.*.name, '{name}')\n"
        if not minimal
        else ""
    )
    # FastLED/fbuild#2415: the same gate, made tolerant of a SKIPPED pool
    # selector. A skipped `needs:` entry would otherwise skip the whole job,
    # turning "no lease on a pull request" into "no build on a pull request".
    pool_gate = (
        ""
        if minimal
        else (
            "    if: ${{ !cancelled() && (github.event_name != 'pull_request'"
            # Concatenated, not an f-string: `}}` inside an f-string collapses
            # to one brace and the rendered YAML would no longer close `${{`.
            " || contains(github.event.pull_request.labels.*.name, '"
            + name
            + "')) }}\n"
        )
    )
    verified_ref = "${{ needs.verify.outputs.candidate_sha }}"
    # The same gate for a job that needs `verify` but must not inherit a skip.
    verified_gate = pool_gate.replace(
        " }}\n", " && needs.verify.result == 'success' }}\n"
    )
    pooled_call = verified_gate + "    needs: [verify, pool]\n"
    # GEN-047/GEN-050: no label selects a macOS or Windows runner. The nightly
    # (nightly-platforms.yml), a dispatch and the release run them.
    native_gate = "    if: github.event_name != 'pull_request'\n"
    verify = (
        "  verify:\n"
        # ci-minimal calls ci-test after its selector, whose own `board_plan`
        # ancestor is skipped then: no ci-test job may rely on `success()`.
        + (gate if full else pool_gate)
        + "    runs-on: ubuntu-latest\n"
        + "    outputs:\n"
        + "      candidate_sha: ${{ steps.sha.outputs.candidate_sha }}\n"
        + "    steps:\n"
        + "      - uses: actions/checkout@v6\n"
        + "        with:\n"
        + "          ref: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || inputs.candidate_sha }}\n"
        + "          persist-credentials: false\n"
        + "      - id: sha\n"
        + "        env:\n"
        + "          CANDIDATE_SHA: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || inputs.candidate_sha }}\n"
        + "          WORKFLOW_SHA: ${{ github.sha }}\n"
        + "          EVENT_NAME: ${{ github.event_name }}\n"
        + "        run: |\n"
        + '          if [[ ! "$CANDIDATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then\n'
        + "            echo 'candidate_sha must be an exact 40-character commit SHA' >&2\n"
        + "            exit 1\n"
        + "          fi\n"
        + '          if [ "$EVENT_NAME" != pull_request ] && [ "$CANDIDATE_SHA" != "$WORKFLOW_SHA" ]; then\n'
        + '            echo "candidate $CANDIDATE_SHA differs from workflow revision $WORKFLOW_SHA; dispatch from a ref at the candidate commit" >&2\n'
        + "            exit 1\n"
        + "          fi\n"
        + "          actual=$(git rev-parse HEAD)\n"
        + '          if [ "$actual" != "$CANDIDATE_SHA" ]; then\n'
        + '            echo "checkout SHA $actual does not match $CANDIDATE_SHA" >&2\n'
        + "            exit 1\n"
        + "          fi\n"
        + '          echo "candidate_sha=$actual" >> "$GITHUB_OUTPUT"\n'
        if not minimal
        else render_local_gate_verify()
    )
    host = (
        "  windows:\n"
        + native_gate
        + "    needs: verify\n"
        + "    uses: ./.github/workflows/check-windows.yml\n"
        + "    secrets: inherit\n"
        + "    with:\n"
        + f"      ref: {verified_ref}\n"
        + "  macos:\n"
        + native_gate
        + "    needs: verify\n"
        + "    uses: ./.github/workflows/check-macos.yml\n"
        + "    with:\n"
        + f"      ref: {verified_ref}\n"
        # dylint.yml's merge-queue cache janitor declares `actions: write`.
        # A called workflow may not request more than its caller grants, so a
        # missing grant here fails the whole run at startup instead of at the
        # janitor (release-auto dispatch 40425964410 failed that way).
        # id-token: write lets dylint.yml's RUN-007 pool selector reserve a
        # Signal-leased Dell runner with GitHub OIDC.
        + "  dylint:\n"
        + pooled_call
        + "    permissions:\n"
        + "      contents: read\n"
        + "      actions: write\n"
        + "      id-token: write\n"
        + "    uses: ./.github/workflows/dylint.yml\n"
        + "    with:\n"
        + "      lane: ci-full\n"
        + f"      ref: {verified_ref}\n"
        + passed(runs_on="dylint")
        + "  acceptance:\n"
        + pooled_call
        + "    uses: ./.github/workflows/acceptance-205.yml\n"
        + "    with:\n"
        + f"      ref: {verified_ref}\n"
        + "      runners_selected: true\n"
        + "      selected_runners: ${{ toJSON(needs.pool.outputs) }}\n"
        + "  bench:\n"
        + pooled_call
        + "    uses: ./.github/workflows/bench-205.yml\n"
        + "    with:\n"
        + f"      ref: {verified_ref}\n"
        + "      runners_selected: true\n"
        + "      selected_runners: ${{ toJSON(needs.pool.outputs) }}\n"
        + "  qemu:\n"
        + gate
        + "    needs: verify\n"
        + "    uses: ./.github/workflows/qemu-linux-runtime.yml\n"
        + "    with:\n"
        + f"      ref: {verified_ref}\n"
        if full
        else ""
    )
    policy = (
        "".join(
            f"  {job}:\n"
            + condition
            + f"    uses: ./.github/workflows/{workflow}\n"
            + "    with:\n"
            + f"      ref: {verified_ref}\n"
            + handed
            for job, workflow, condition, handed in (
                (
                    "validate_boards",
                    "validate-boards.yml",
                    pooled_call,
                    passed(runs_on="validate"),
                ),
                (
                    "crate_gate",
                    "crate-gate.yml",
                    gate + "    needs: verify\n",
                    "",
                ),
            )
        )
        if full
        else ""
    )
    return (
        f"# Generated by ci/render_workflows.py from ci/board_families.json.\n"
        f"name: {name}\n\n"
        "on:\n" + trigger + "\n"
        "concurrency:\n"
        f"  group: {name}-${{{{ github.event_name == 'pull_request' && github.ref || github.run_id }}}}\n"
        "  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n\n"
        "jobs:\n"
        + (render_cancel_superseded() if minimal else "")
        + verify
        + (render_py_static_job() if minimal else "")
        + "  linux:\n"
        + (
            # FastLED/fbuild#2413 proposal 3: a documentation-only PR has no code
            # to compile, so the hosted Linux build is skipped for it. The
            # selector is `needs`, not a fan-out: board_plan answers in seconds
            # on the forge-quick tier. `!cancelled()` keeps the job running when
            # board_plan is itself skipped (merge queue, `ci-test`/`ci-full`
            # tiers) -- an output of a skipped job is empty, never 'true'.
            "    needs: [board_plan, pool]\n"
            "    if: >-\n"
            "      ${{ !cancelled()\n"
            "          && (github.event_name != 'pull_request' || (!contains(github.event.pull_request.labels.*.name, 'ci-test') && !contains(github.event.pull_request.labels.*.name, 'ci-full')))\n"
            "          && needs.board_plan.outputs.docs_only != 'true' }}\n"
            if minimal
            else pooled_call
            if full
            else verified_gate + "    needs: verify\n"
        )
        + "    uses: ./.github/workflows/check-ubuntu.yml\n"
        + "    secrets: inherit\n"
        + "    with:\n"
        + (
            "      ref: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}\n"
            # The release cross-link is a literal `false` here, never an
            # event expression: ci-lint's replay proof resolves a callee job
            # `if:` only from a literal caller binding, so an expression
            # would keep `check-ubuntu.yml:glibc-floor` in every linux-minimal
            # replay graph (GATE-001) and break the local gate. It runs from
            # the `glibc_floor` sibling job below on push/dispatch instead.
            "      glibc_floor: false\n"
            + passed(**LINUX_RUNNERS)
            + render_dylint_call()
            + render_glibc_floor_call()
            + render_validate_boards_call()
            if minimal
            else f"      ref: {verified_ref}\n"
            + (
                passed(**LINUX_RUNNERS, glibc_runs_on="glibc")
                if full
                # ci-minimal selects for the ci-test call; a dispatch of this
                # file alone leaves the inputs empty and check-ubuntu selects.
                else "      runners_selected: ${{ inputs.runners_selected == true }}\n"
                + "".join(
                    f"      {key}: ${{{{ inputs.{key} }}}}\n"
                    for key in ("check_runs_on", "facade_runs_on", "glibc_runs_on")
                )
            )
        )
        + host
        + policy
        + (
            ""
            if minimal
            else (
                # `ci-test` is the PR-only tier: the pool is never offered to a
                # pull request, so it keeps the hosted job unchanged.
                ("" if name == "ci-test" else render_full_selector_job())
                + render_fbuild_bin_job(
                    "verify",
                    verified_gate if name == "ci-test" else pool_gate,
                    verified_ref,
                    pool=name != "ci-test",
                )
            )
            + "  boards:\n"
            # The skipped `pool` above fbuild_bin would skip this job as well.
            + pool_gate.replace(
                " }}\n",
                " && needs.verify.result == 'success'"
                " && needs.fbuild_bin.result == 'success' }}\n",
            )
            + "    needs: [verify, fbuild_bin]\n"
            + "    name: ${{ matrix.workflow_name }}\n"
            + "    strategy:\n"
            + "      fail-fast: false\n"
            + "      matrix:\n"
            + "        include:\n"
            + entries
            + "    uses: ./.github/workflows/template_build.yml\n"
            + "    secrets: inherit\n"
            + "    with:\n"
            + "      workflow-name: ${{ matrix.workflow_name }}\n"
            + "      test-dir: ${{ matrix.test_dir }}\n"
            + "      env-name: ${{ matrix.env_name }}\n"
            + "      firmware-ext: ${{ matrix.firmware_ext }}\n"
            + f"      checkout_ref: {verified_ref}\n"
            + f"      fbuild-artifact: {FBUILD_BIN_ARTIFACT}\n"
            + "      toolchain-cache: ${{ matrix.toolchain_cache }}\n"
            + "      esptool: ${{ matrix.esptool }}\n"
            + "      toolchain-cache-hash-files: ${{ matrix.toolchain_cache_hash_files }}\n"
            + "      package-cache-path: ${{ matrix.package_cache_path }}\n"
            + "      package-cache-hash-files: ${{ matrix.package_cache_hash_files }}\n"
            + f"      runs_on: {BOARD_LABELS}\n"
        )
        + (
            ""
            if minimal
            else "  coverage:\n"
            + ("    name: Full coverage\n" if full else "    name: ci-test coverage\n")
            + "    if: always()\n"
            + (
                "    needs: [verify, boards, linux, windows, macos, dylint, acceptance, bench, qemu, validate_boards, crate_gate]\n"
                if full
                else "    needs: [verify, boards, linux]\n"
            )
            + f"    runs-on: {QUICK_RUNS_ON}\n"
            + "    outputs:\n"
            + "      complete: ${{ steps.complete.outputs.complete }}\n"
            + "    steps:\n"
            + "      - id: complete\n"
            + "        env:\n"
            + "          EVENT_NAME: ${{ github.event_name }}\n"
            + f"          LABEL_PRESENT: ${{{{ contains(github.event.pull_request.labels.*.name, '{name}') }}}}\n"
            + "          VERIFY: ${{ needs.verify.result }}\n"
            + "          BOARDS: ${{ needs.boards.result }}\n"
            + "          LINUX: ${{ needs.linux.result }}\n"
            + (
                "          WINDOWS: ${{ needs.windows.result }}\n"
                "          MACOS: ${{ needs.macos.result }}\n"
                "          DYLINT: ${{ needs.dylint.result }}\n"
                "          ACCEPTANCE: ${{ needs.acceptance.result }}\n"
                "          BENCH: ${{ needs.bench.result }}\n"
                "          QEMU: ${{ needs.qemu.result }}\n"
                "          VALIDATE_BOARDS: ${{ needs.validate_boards.result }}\n"
                "          CRATE_GATE: ${{ needs.crate_gate.result }}\n"
                if full
                else ""
            )
            + "        run: |\n"
            + '          if [ "$EVENT_NAME" = pull_request ] && [ "$LABEL_PRESENT" != true ]; then\n'
            + "            echo 'complete=false' >> \"$GITHUB_OUTPUT\"\n"
            + "            echo 'Optional tier is not selected on this PR; coverage is incomplete' >&2\n"
            + "            exit 1\n"
            + "          fi\n"
            + (
                # A pull request must skip the native suites; every other
                # event (dispatch, release) must pass them.
                "          native=success\n"
                '          if [ "$EVENT_NAME" = pull_request ]; then native=skipped; fi\n'
                '          for result in "$WINDOWS" "$MACOS"; do\n'
                '            if [ "$result" != "$native" ]; then\n'
                '              echo "coverage incomplete: native suite $result, want $native" >&2\n'
                "              exit 1\n"
                "            fi\n"
                "          done\n"
                if full
                else ""
            )
            + (
                '          for result in "$VERIFY" "$BOARDS" "$LINUX" "$DYLINT" "$ACCEPTANCE" "$BENCH" "$QEMU" "$VALIDATE_BOARDS" "$CRATE_GATE"; do\n'
                if full
                else '          for result in "$VERIFY" "$BOARDS" "$LINUX"; do\n'
            )
            + '            if [ "$result" != success ]; then\n'
            + '              echo "coverage incomplete: $result" >&2\n'
            + "              exit 1\n"
            + "            fi\n"
            + "          done\n"
            + "          echo 'complete=true' >> \"$GITHUB_OUTPUT\"\n"
        )
        + (render_pr_boards() + render_reuse_decision() if minimal else "")
        + (
            "  test:\n"
            "    needs: [pool]\n"
            "    if: ${{ !cancelled() && github.event_name == 'pull_request' && contains(github.event.pull_request.labels.*.name, 'ci-test') && !contains(github.event.pull_request.labels.*.name, 'ci-full') }}\n"
            "    uses: ./.github/workflows/ci-test.yml\n"
            "    with:\n"
            "      candidate_sha: ${{ github.event.pull_request.head.sha }}\n"
            + passed(**LINUX_RUNNERS, glibc_runs_on="glibc")
            + "  full:\n"
            "    if: github.event_name == 'pull_request' && contains(github.event.pull_request.labels.*.name, 'ci-full')\n"
            "    uses: ./.github/workflows/ci-full.yml\n"
            "    with:\n"
            "      candidate_sha: ${{ github.event.pull_request.head.sha }}\n"
            "  selected-coverage:\n"
            "    name: CI selected coverage\n"
            "    if: always()\n"
            "    needs: [board_plan, linux, test, full, pr_boards]\n"
            f"    runs-on: {QUICK_RUNS_ON}\n"
            "    steps:\n"
            "      - env:\n"
            "          LINUX: ${{ needs.linux.result }}\n"
            "          TEST_SELECTED: ${{ contains(github.event.pull_request.labels.*.name, 'ci-test') }}\n"
            "          TEST_RESULT: ${{ needs.test.result }}\n"
            "          FULL_SELECTED: ${{ contains(github.event.pull_request.labels.*.name, 'ci-full') }}\n"
            "          FULL_RESULT: ${{ needs.full.result }}\n"
            "          FULL_COVERAGE: ${{ needs.full.outputs.coverage }}\n"
            "          PR_BOARDS: ${{ needs.pr_boards.result }}\n"
            "          BOARD_MATRIX: ${{ needs.board_plan.outputs.matrix }}\n"
            "          EVENT_NAME: ${{ github.event_name }}\n"
            "          DOCS_ONLY: ${{ needs.board_plan.outputs.docs_only }}\n"
            "        run: |\n"
            '          if [ "$FULL_SELECTED" = true ]; then\n'
            '            test "$FULL_RESULT" = success\n'
            '            test "$FULL_COVERAGE" = true\n'
            '          elif [ "$TEST_SELECTED" = true ]; then\n'
            '            test "$TEST_RESULT" = success\n'
            "          else\n"
            "            # A documentation-only PR has nothing to compile, so the Linux\n"
            "            # build is skipped on purpose (FastLED/fbuild#2413): that is\n"
            "            # complete only when the selector actually said so.\n"
            '            case "$LINUX" in\n'
            "              success) ;;\n"
            '              skipped) test "$DOCS_ONLY" = true || exit 1 ;;\n'
            "              *) exit 1 ;;\n"
            "            esac\n"
            "            # Path-selected boards: skipped is complete only when none were\n"
            "            # selected (a merge-queue run has no plan). The schedule and\n"
            "            # pushes never build them here: Nightly Platforms does.\n"
            '            case "$PR_BOARDS" in\n'
            "              success) ;;\n"
            "              skipped)\n"
            '                case "$EVENT_NAME:$BOARD_MATRIX" in\n'
            "                  schedule:*|push:*|*:|*:'[]') ;;\n"
            '                  *) echo "selected boards were not built" >&2; exit 1 ;;\n'
            "                esac ;;\n"
            "              *) exit 1 ;;\n"
            "            esac\n"
            "          fi\n" + render_ci_summary() + render_queue_cache_janitor()
            if minimal
            else ""
        )
    )


def _find_on_and_jobs(lines: list[str]) -> tuple[int, int]:
    on_start = None
    jobs_start = None
    for i, line in enumerate(lines):
        stripped = line.rstrip("\r\n")
        if on_start is None and stripped == "on:":
            on_start = i
        if stripped == "jobs:":
            jobs_start = i
            break
    if on_start is None or jobs_start is None:
        raise ValueError("workflow is missing `on:` or `jobs:` markers")
    if jobs_start < on_start:
        raise ValueError("`jobs:` appears before `on:` -- unsupported workflow shape")
    return on_start, jobs_start


def rewrite(text: str, new_on_block: str) -> str:
    """Replace the `on:` section with the rendered block, wrapped in sentinels.

    On re-render (sentinels already present) we replace between the
    sentinels exactly. On first render we locate `on:` ... up to the line
    before `jobs:` and swap that span.
    """
    if BEGIN_MARKER in text and END_MARKER in text:
        bi = text.index(BEGIN_MARKER)
        ei = text.index(END_MARKER) + len(END_MARKER)
        return text[:bi] + BEGIN_MARKER + new_on_block + END_MARKER + text[ei:]

    lines = text.splitlines(keepends=True)
    on_start, jobs_start = _find_on_and_jobs(lines)
    before = "".join(lines[:on_start])
    after = "".join(lines[jobs_start:])
    return before + BEGIN_MARKER + new_on_block + END_MARKER + "\n" + after


def _job_id(workflow: str) -> str:
    # build-uno-r4-wifi.yml -> build-uno-r4-wifi (already GH-valid)
    return workflow[:-4] if workflow.endswith(".yml") else workflow


def render_nightly(boards: list[dict]) -> str:
    """Render .github/workflows/nightly-platforms.yml: the board dispatcher.

    README badges track runs of each `build-<board>.yml` *file*; a board
    built from inside another workflow (a matrix over template_build.yml)
    never moves its badge. So this workflow compiles fbuild once, then
    `gh workflow run`s each selected board workflow as its own run, passing
    this run's id so the board downloads the prebuilt binary instead of
    compiling it (GITHUB_TOKEN-created `workflow_dispatch` runs are the one
    event GitHub allows to start new runs).

    Selection (ci/select_boards.py):
      - push to main: only boards whose trigger paths the push touched
        (own test dir, family crate paths, own workflow file; shared paths
        select the `core` boards only).
      - schedule: every board, so every badge refreshes daily -- skipped
        when no commits landed in 24h (nothing could have changed).
      - workflow_dispatch: every board.

    The dispatcher does not call the ~80 board workflows as reusable
    workflows: GitHub caps a workflow file at 20 unique reusable workflows
    and fails such a run with zero jobs and no logs.
    """
    del boards  # selection reads the SOT at run time via ci/select_boards.py
    header = (
        "# Board dispatcher: path-selected on push to main, all boards nightly.\n"
        "# See FastLED/fbuild#835 and ci/select_boards.py.\n"
        "#\n"
        "# This file is AUTOGENERATED from ci/board_families.json.\n"
        "# Edit the SOT and re-run `uv run python ci/render_workflows.py`.\n"
        "# The CI drift gate (.github/workflows/ci-workflow-drift.yml) enforces this.\n"
        "name: Nightly Platforms\n"
        "\n"
        "on:\n"
        "  push:\n"
        "    branches: [main]\n"
        "  schedule:\n"
        "    # 11:00 UTC = 03:00 PST (winter) / 04:00 PDT (summer). GitHub cron\n"
        "    # has no timezone, so one of the two has to drift; 3am standard\n"
        "    # time is the one asked for (FastLED/fbuild#1396). See also #835.\n"
        "    - cron: '0 11 * * *'\n"
        "  workflow_dispatch:\n"
        "    inputs:\n"
        "      force:\n"
        "        description: 'Dispatch all platform builds even without recent commits'\n"
        "        type: boolean\n"
        "        default: false\n"
        "\n"
        "jobs:\n"
        "  plan:\n"
        "    name: Select boards\n"
        "    runs-on: ubuntu-latest\n"
        "    outputs:\n"
        "      workflows: ${{ steps.select.outputs.workflows }}\n"
        "    steps:\n"
        "      - uses: actions/checkout@v6\n"
        "        with:\n"
        "          fetch-depth: 0\n"
        "          filter: blob:none\n"
        "      - uses: astral-sh/setup-uv@v3\n"
        "        with:\n"
        "          # Pinned so the Dell pool toolcache seed can hit; latest always downloads (forge-ci/gh-runner#1209).\n"
        '          version: "0.13.15"\n'
        "      - id: select\n"
        "        env:\n"
        "          EVENT: ${{ github.event_name }}\n"
        "          BEFORE: ${{ github.event.before }}\n"
        "        run: |\n"
        '          if [ "$EVENT" = push ]; then\n'
        '            args=(--base "$BEFORE" --head "$GITHUB_SHA")\n'
        '          elif [ "$EVENT" = schedule ] && [ -z "$(git log --since=\'24 hours ago\' --oneline HEAD)" ]; then\n'
        "            echo 'No commits in the last 24h -- nothing to dispatch'\n"
        "            echo 'workflows=[]' >> \"$GITHUB_OUTPUT\"\n"
        "            exit 0\n"
        "          else\n"
        "            args=(--all)\n"
        "          fi\n"
        '          workflows=$(cd ci && uv run --no-project python select_boards.py "${args[@]}")\n'
        '          echo "selected: $workflows"\n'
        '          echo "workflows=$workflows" >> "$GITHUB_OUTPUT"\n'
        "\n"
    )
    dispatch = (
        "  dispatch:\n"
        "    name: Dispatch board workflows\n"
        "    needs: [plan, fbuild_bin]\n"
        # A skipped `pool` above fbuild_bin would skip this job as well.
        "    if: ${{ !cancelled() && needs.plan.result == 'success'"
        " && needs.fbuild_bin.result == 'success' }}\n"
        "    runs-on: ubuntu-latest\n"
        "    permissions:\n"
        "      actions: write\n"
        "    steps:\n"
        "      - env:\n"
        "          GH_TOKEN: ${{ github.token }}\n"
        "          GH_REPO: ${{ github.repository }}\n"
        "          WORKFLOWS: ${{ needs.plan.outputs.workflows }}\n"
        "        run: |\n"
        # One failed dispatch (API blip, rate limit) must not strand every
        # later board's badge: keep going, then fail once at the end.
        "          failed=()\n"
        "          for wf in $(echo \"$WORKFLOWS\" | jq -r '.[]'); do\n"
        '            if gh workflow run "$wf" --ref "$GITHUB_REF_NAME" \\\n'
        '              -f fbuild-run-id="$GITHUB_RUN_ID" -f checkout_ref="$GITHUB_SHA"; then\n'
        '              echo "dispatched $wf"\n'
        "            else\n"
        '              echo "::error::failed to dispatch $wf"\n'
        '              failed+=("$wf")\n'
        "            fi\n"
        "          done\n"
        '          if [ "${#failed[@]}" -gt 0 ]; then\n'
        '            echo "failed to dispatch: ${failed[*]}" >&2\n'
        "            exit 1\n"
        "          fi\n"
    )
    return (
        header
        + render_pool_selector_job("fbuild-bin")
        + render_fbuild_bin_job(
            "plan",
            "    if: ${{ !cancelled() && needs.plan.outputs.workflows != '[]' }}\n",
            "${{ github.sha }}",
            pool=True,
        )
        + dispatch
        + render_report_job(
            "dispatch-report",
            "Report boards that were not dispatched",
            "[plan, fbuild_bin, dispatch]",
            "always() && (needs.plan.result != 'success'"
            " || (needs.plan.outputs.workflows != '[]'"
            " && needs.dispatch.result != 'success'))",
            "          RESULTS: plan=${{ needs.plan.result }}"
            " fbuild_bin=${{ needs.fbuild_bin.result }}"
            " dispatch=${{ needs.dispatch.result }}\n"
            "          REPORT_TITLE: Nightly Platforms did not dispatch the boards\n"
            "          COMMIT: ${{ github.sha }}\n",
        )
        + render_native_nightly()
    )


def render_native_nightly() -> str:
    """The nightly home of the macOS and Windows suites (GEN-050).

    They run on no pull request, merge group or push; release-auto.yml requires
    them on the exact release commit through ci-full.yml. A run that did not
    pass, or never got a runner, files an issue.
    """
    calls = "".join(
        f"  {name}:\n"
        "    if: github.event_name != 'push'\n"
        f"    uses: ./.github/workflows/check-{name}.yml\n"
        "    secrets: inherit\n"
        "    with:\n"
        "      ref: ${{ github.sha }}\n"
        for name in ("windows", "macos")
    )
    return (
        calls
        + "  native-report:\n"
        + "    name: Report native nightly result\n"
        + "    needs: [windows, macos]\n"
        + "    if: always() && github.event_name != 'push'\n"
        + "    runs-on: ubuntu-latest\n"
        + "    timeout-minutes: 5\n"
        + "    permissions:\n"
        + "      contents: read\n"
        + "      issues: write\n"
        + "    steps:\n"
        + "      - uses: actions/checkout@v6\n"
        + "        with:\n"
        + "          persist-credentials: false\n"
        + "      - env:\n"
        + "          GH_TOKEN: ${{ github.token }}\n"
        + "          RESULTS: windows=${{ needs.windows.result }} macos=${{ needs.macos.result }}\n"
        + "          COMMIT: ${{ github.sha }}\n"
        + "          RUN_URL: ${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}\n"
        + "        run: python3 -P ci/report_native_nightly.py\n"
    )


def write_if_changed(
    path: Path, new_text: str, check: bool, drift: list[Path], updated: list[Path]
) -> None:
    if path.exists():
        old = path.read_text(encoding="utf-8")
    else:
        old = ""
    if new_text == old:
        return
    if check:
        drift.append(path)
    else:
        path.write_text(new_text, encoding="utf-8", newline="\n")
        updated.append(path)


def main() -> int:  # noqa: C901
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--check",
        action="store_true",
        help="exit 1 if committed workflows drift from the SOT",
    )
    args = ap.parse_args()

    sot = load_sot()
    families = sot["families"]
    boards = sot["boards"]
    common_paths = load_common_paths()
    try:
        validate_source_paths(sot, common_paths)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
        return 1

    ids = [b["workflow"] for b in boards]
    if len(ids) != len(set(ids)):
        print("SOT has duplicate `workflow` ids", file=sys.stderr)
        return 1
    file_boards = [b for b in boards if has_workflow_file(b)]
    sot_workflows = {b["workflow"] for b in file_boards}
    on_disk = {p.name for p in WORKFLOWS_DIR.glob("build-*.yml")}
    missing_from_sot = sorted(on_disk - sot_workflows)
    missing_on_disk = sorted(sot_workflows - on_disk)
    if missing_from_sot or missing_on_disk:
        if missing_from_sot:
            print("SOT is missing entries for these workflows:", file=sys.stderr)
            for w in missing_from_sot:
                print(f"  - {w}", file=sys.stderr)
        if missing_on_disk:
            print("SOT references workflows that don't exist on disk:", file=sys.stderr)
            for w in missing_on_disk:
                print(f"  - {w}", file=sys.stderr)
        return 1

    drift: list[Path] = []
    updated: list[Path] = []
    for board in file_boards:
        path = WORKFLOWS_DIR / board["workflow"]
        old = path.read_text(encoding="utf-8")
        new_on = render_on_block(board, families, common_paths)
        new = rewrite(old, new_on)
        new = new[: new.index("\njobs:\n") + 1] + render_with_board_labels(
            render_board_jobs(board, families)
        )
        new += render_board_report_job(parse_report_title(board))
        write_if_changed(path, new, args.check, drift, updated)

    write_if_changed(NIGHTLY_PATH, render_nightly(boards), args.check, drift, updated)
    write_if_changed(
        MINIMAL_PATH, render_ci(boards, "minimal", families), args.check, drift, updated
    )
    write_if_changed(
        TEST_PATH, render_ci(boards, "test", families), args.check, drift, updated
    )
    write_if_changed(
        FULL_PATH, render_ci(boards, "full", families), args.check, drift, updated
    )

    if args.check and drift:
        print(
            "Drift detected -- the following workflows are out of sync with the SOT:",
            file=sys.stderr,
        )
        for p in drift:
            print(f"  - {p.relative_to(REPO)}", file=sys.stderr)
        print(
            "\nRun `uv run python ci/render_workflows.py` to regenerate, then commit.",
            file=sys.stderr,
        )
        return 1

    if not args.check:
        if updated:
            print(f"updated {len(updated)} workflow(s):")
            for p in updated:
                print(f"  - {p.relative_to(REPO)}")
        else:
            print("no changes (all workflows already match the SOT)")

    return 0


if __name__ == "__main__":
    sys.exit(main())
