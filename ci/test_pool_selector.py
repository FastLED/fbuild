"""Guard the forge-pool runner selection on every converted Linux x64 lane.

FastLED/fbuild#2214: the Dells eagerly take every job they can run, so a job
that hard-codes ``runs-on: ubuntu-latest`` never asks the pool. The fix is one
``pool`` selector job (forge-ci ``actions/pool-select``) in front of each Linux
x64 job, with a hosted fallback so nothing ever stalls.

This test pins the two invariants that make that safe and keeps the conversion
honest:

1. Every routed job consumes the selector with a hosted fallback and runs even
   when the selector is skipped (``!cancelled()``). A skipped ``needs:`` entry
   silently skips the whole job, and a skipped job is a gate that never ran.
2. The selector never fires on a ``pull_request``: fork PRs must never land on
   self-hosted hardware, and this repo keeps PR lanes hosted for now
   (``allow_pr: false``).

Every remaining hosted Linux x64 job must be named in ``DEFERRED`` with the
reason it is not converted yet, so the deferred work stays visible and a NEW
unrouted Linux job fails this test instead of silently costing pool capacity.
"""

from __future__ import annotations

import json
import re
import unittest
from collections.abc import Iterator
from pathlib import Path

import yaml

from ci.render_workflows import execution_boards, load_sot, selector_timeout

WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"

# The pinned action check-ubuntu.yml already proves; one SHA for the repo.
SELECTOR_SHA = (
    "forge-ci/ci.yml/actions/pool-select@52f6ada3ed0cb8622e31f1a16d506fb853b731b0"
)

# workflow -> jobs that must consume the selector.
ROUTED: dict[str, tuple[str, ...]] = {
    "check-ubuntu.yml": ("check", "glibc-floor", "python-facade-tests"),
    "ci-workflow-drift.yml": ("check",),
    # FastLED/fbuild#2415 proposal 1: `fbuild_bin` is the one rendered job that
    # compiles Rust, so it reserves a lease like the board jobs it feeds. On a
    # pull request the selector does not exist and the job keeps its hosted
    # `ubuntu-latest` fallback (ci-test.yml is the PR-only tier and stays
    # hosted outright -- see DEFERRED).
    "ci-full.yml": ("fbuild_bin",),
    "ci-minimal.yml": ("fbuild_bin",),
    "nightly-platforms.yml": ("fbuild_bin",),
    "dylint.yml": ("dylint",),
    "fmt.yml": ("fmt",),
    "validate-boards.yml": ("validate-boards",),
}

# FastLED/fbuild#2413 AC1(b): seconds-long gates that ask the lightweight
# forge-quick tier directly. They used to reserve a Signal-leased Dell build
# runner (`pool-select`, source: lease) and queued 5-10 min per push:main for a
# 3 s script. A lease is for BUILD capacity; these jobs need no build at all.
# The selector expressions keep the exact hosted fallback they already had.
QUICK_RUNS_ON = (
    "${{ vars.FORGE_QUICK_LABELS != '' "
    "&& fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-latest' }}"
)
QUICK: dict[str, tuple[str, ...]] = {
    # Only jobs whose checkout is SPARSE fit here: a forge-quick runner
    # enforces a 256 MiB per-job memory budget and its Runner.Worker +
    # Runner.Listener baseline already costs ~200 MiB, so one bare
    # `actions/checkout` of this tree peaks 224 MiB and the job is killed
    # ("job peaked at 224 MiB, budget 256 MiB", 2026-12-19T00:22Z). Every
    # conversion therefore pairs the quick tier with a `sparse-checkout` that
    # covers exactly what its scripts read (#2413 AC1(c) made the checkouts
    # blobless; the path lists are what keep them inside the budget).
    # board_plan is the same kind of gate: a path selector that reads ci/
    # only. It used to be DEFERRED as "rendered path selector over a
    # full-history checkout; same 256 MiB forge-quick budget as verify" --
    # a `ci/`-only sparse checkout materializes 206 files / 2.5 MB, and both
    # of its modes (`--core`, `--base/--head`) answer in <100 ms.
    "ci-minimal.yml": (
        "ci-summary",
        "queue-cache-janitor",
        "board_plan",
        # AC1(b) slice 4: the attestation verifier and the superseded-queue
        # canceller. Both always ran in seconds; `verify` was DEFERRED only
        # because a bare checkout peaked 224 MiB on the quick tier's 256 MiB
        # budget. Its client (`ci_lint local-gate verify`) reads the gate
        # declaration from the working tree and every workflow through
        # `git show <sha>:.github/workflows/...` (tree objects, no checkout),
        # so `.github` + `ci` + `local-gate.toml` is the whole surface --
        # measured identical output against a full checkout.
        "cancel-superseded",
        "verify",
        # The zero-checkout `needs:` aggregators: one shell test over the
        # upstream job results, no checkout and no `uses:` step, so the
        # forge-quick budget is untouched (#2413 AC1(b)).
        "selected-coverage",
    ),
    "ci-full.yml": ("coverage",),
    "ci-test.yml": ("coverage",),
    # AC1(c)+AC1(b) finally met: `site/` is 68% of this tree's file count and
    # neither gate reads a byte of it, so a sparse checkout is well under the
    # budget where the bare one was killed.
    "crate-gate.yml": ("crate-gate",),
    "loc-gate.yml": ("loc-gate",),
    # #2519: the nightly 4 GiB Actions-cache sweep. An API-only loop over a
    # single-file sparse checkout -- the same shape as the merge-queue janitor
    # it shares a `cache-janitor` group with -- so it belongs on the quick tier
    # rather than a leased Dell build runner.
    "cache-budget.yml": ("prune",),
}

# Workflows retired because a required lane already runs their only command.
RETIRED: dict[str, str] = {
    "lint-subprocess.yml": (
        "check-ubuntu.yml:check runs the identical `find_direct_subprocess.py "
        "--fail` step on every PR and push, so the standalone lane was a second "
        "Dell lease for a 3 s script (FastLED/fbuild#2413)"
    ),
}

# Selectors that offer the Dell pool to trusted same-repository pull requests
# (never fork PRs): check-ubuntu.yml (tests) and dylint.yml (unattested
# consolidated soldr lint pass, forge-ci/ci.yml#624).
PRE_EXISTING = frozenset({"check-ubuntu.yml", "dylint.yml"})

# (workflow, job) -> why it still runs on a hosted runner. Stage 2 of #2214.
DEFERRED: dict[tuple[str, str], str] = {
    ("add-to-project.yml", "add"): "GitHub Projects API call, not a build",
    (
        "artifact-serving-bench.yml",
        "measure",
    ): "nightly measurement pins its own host shape",
    (
        "audit-ignored-tests.yml",
        "audit",
    ): "static `#[ignore]` inventory, no build and under a minute; it edits a tracking issue",
    (
        "benchmark-build-comparison.yml",
        "benchmark",
    ): "netns-shaped link must stay reproducible",
    (
        "benchmark-build-comparison.yml",
        "publish",
    ): "netns-shaped link must stay reproducible",
    ("benchmark-build-comparison.yml", "deploy-pages"): "Pages deployment, not a build",
    ("ci-full.yml", "verify"): "rendered aggregator, seconds long",
    ("ci-minimal.yml", "reuse_decision"): "rendered shadow decision, seconds",
    (
        "ci-minimal.yml",
        "py_static",
    ): "GATE-020 Python static lint: uv-managed basedpyright/ruff pins, no pool image guarantee; never a build lease (#2413 AC1(d))",
    ("ci-test.yml", "verify"): "PR-only tier; the pool is never offered to a PR",
    ("ci-test.yml", "fbuild_bin"): "PR-only tier; the pool is never offered to a PR",
    ("dylint.yml", "queue-cache-janitor"): "merge_group-only janitor, seconds",
    (
        "esp32s3-size-parity.yml",
        "size-parity",
    ): "firmware-SIZE parity: a pool image difference would read as a size regression, not capacity",
    ("hw-ci.yml", "dormant"): "dormant placeholder that exits immediately",
    (
        "installers.yml",
        "resolve",
    ): "release tag resolution API call, seconds long",
    (
        "installers.yml",
        "linux-install-smoke",
    ): "install.sh smoke test against published release, seconds long",
    (
        "installers.yml",
        "publish",
    ): "checksum generation and GitHub release upload, seconds long",
    ("nightly-platforms.yml", "plan"): "scheduler that dispatches runs, not a build",
    (
        "nightly-platforms.yml",
        "native-report",
    ): "files the native nightly issue with the hosted gh CLI, seconds long",
    (
        "nightly-platforms.yml",
        "dispatch-report",
    ): "files the dispatch failure issue with the hosted gh CLI, seconds long",
    (
        "nightly-platforms.yml",
        "dispatch",
    ): "scheduler that dispatches runs, not a build",
    (
        "qemu-linux-runtime.yml",
        "qemu_runtime",
    ): "needs a pool capability probe (KVM) first",
    (
        "platform-boundary-research.yml",
        "inventory",
    ): (
        "research inventory walker plus the Rust pin checker: setup-soldr over "
        "the shared Spaces cache and a stdlib walker, minutes not a build lease "
        "(FastLED/fbuild#2413); its windows twin is in check-windows.yml"
    ),
    ("template_native_build.yml", "linux-plotter"): (
        "Release-only desktop companion needs architecture-matched GTK/WebKit "
        "packages on both x64 and ARM64 Ubuntu runners"
    ),
    ("release-auto.yml", "prepare"): "release publishing; staged separately",
    ("release-auto.yml", "publish"): "release publishing; staged separately",
    ("release-auto.yml", "build-pypi"): "release publishing; staged separately",
    ("release-auto.yml", "publish-pypi"): "release publishing; staged separately",
}


def load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def is_hosted_linux(job: dict) -> bool:
    return "ubuntu" in str(job.get("runs-on", ""))


# A consumer reads the selector output named here; every other one reads
# `runs-on`.
OUTPUT_OF = {
    ("check-ubuntu.yml", "check"): "check",
    ("check-ubuntu.yml", "glibc-floor"): "glibc",
    ("check-ubuntu.yml", "python-facade-tests"): "facade",
}
# The lease each consumer holds.
LEASE_OF = {
    "check": "check",
    "glibc-floor": "glibc-floor",
    "python-facade-tests": "python-facade-tests",
    "fbuild_bin": "fbuild-bin",
    "dylint": "dylint",
    "validate-boards": "validate-boards",
}
# Callers that select once for the workflows they call.
RUN_SELECTORS = ("ci-minimal.yml", "ci-full.yml")

# Matrix workflows: one selector job that holds one lease per leg.
MATRIX_LEASED: dict[str, str] = {
    "acceptance-205.yml": "acceptance",
    "bench-205.yml": "bench",
}


def selector_steps(job: dict) -> dict[str, dict]:
    """The selector job's reservation steps, by lease key."""
    return {
        str(step["with"]["lease-job"]): step
        for step in job.get("steps") or []
        if "/actions/pool-select@" in str(step.get("uses", ""))
    }


def selector_of(job: dict) -> str:
    """The pool selector job id a routed job consumes."""
    pools = [n for n in needs_of(job) if n == "pool" or n.startswith("pool-")]
    assert len(pools) == 1, pools
    return pools[0]


def needs_of(job: dict) -> list[str]:
    needs = job.get("needs", [])
    if isinstance(needs, str):
        return [needs]
    return [str(n) for n in needs]


# ci-minimal calls these only for a labelled pull request, in place of its own
# lanes. Both are checked as workflows in their own right.
EXCLUSIVE_TIERS = frozenset({("ci-minimal.yml", "test"), ("ci-minimal.yml", "full")})
INPUT = re.compile(r"\$\{\{\s*inputs\.([\w-]+)\s*\}\}")
LEADING_INPUT = re.compile(r"\s*(?:\$\{\{\s*)?inputs\.([\w-]+)\s*(?:&&|\}\}|$)")


def lease_keys(name: str, bound: dict | None = None) -> Iterator[tuple[str, str]]:
    """Every (job path, lease key) one run of ``name`` can ask for.

    Follows reusable-workflow calls and substitutes the caller's inputs. A key
    that differs per matrix leg keeps its ``matrix.`` expression; one that does
    not is yielded once per leg, so the duplicate shows.
    """
    workflow = load(name)
    triggers = workflow.get(True) or {}
    call = triggers.get("workflow_call") if isinstance(triggers, dict) else None
    declared = (call or {}).get("inputs") or {}
    inputs = {key: spec.get("default") for key, spec in declared.items()}
    inputs.update(bound or {})
    for job_id, job in workflow["jobs"].items():
        condition = str(job.get("if", ""))
        gate = LEADING_INPUT.match(condition)
        if (
            (name, job_id) in EXCLUSIVE_TIERS
            or (gate and inputs[gate[1]] is False)
            or (
                "!inputs.runners_selected" in condition
                and inputs.get("runners_selected") is True
            )
        ):
            continue

        def resolve(value: object, inputs: dict = inputs) -> object:
            if not isinstance(value, str):
                return value
            return INPUT.sub(lambda m: str(inputs.get(m[1], "")), value)

        found: list[tuple[str, str]] = []
        uses = str(job.get("uses", ""))
        if uses.startswith("./.github/workflows/"):
            passed = {key: resolve(v) for key, v in (job.get("with") or {}).items()}
            found = list(lease_keys(uses.rsplit("/", 1)[1], passed))
        for step in job.get("steps") or []:
            if "/actions/pool-select@" in str(step.get("uses", "")):
                found.append(("select", str(resolve(step["with"]["lease-job"]))))
        for path, key in found:
            legs = 2 if "matrix" in (job.get("strategy") or {}) else 1
            for _ in range(1 if "matrix." in key else legs):
                yield f"{job_id}/{path}", key


class RoutedJobTests(unittest.TestCase):
    def test_routed_jobs_consume_the_selector_with_a_hosted_fallback(self) -> None:
        for name, jobs in ROUTED.items():
            workflow = load(name)
            for job_id in jobs:
                job = workflow["jobs"][job_id]
                runs_on = str(job.get("runs-on", ""))
                with self.subTest(workflow=name, job=job_id):
                    selector = selector_of(job)
                    output = OUTPUT_OF.get((name, job_id), "runs-on")
                    self.assertIn(f"needs.{selector}.outputs.{output}", runs_on)
                    self.assertIn("fromJSON", runs_on)
                    self.assertIn("|| 'ubuntu-", runs_on)

    def test_routed_jobs_survive_a_skipped_selector(self) -> None:
        # A job with `needs: pool` and no !cancelled() guard is SKIPPED when the
        # selector is skipped (unset pool variable), turning the gate into a no-op.
        for name, jobs in ROUTED.items():
            workflow = load(name)
            for job_id in jobs:
                condition = str(workflow["jobs"][job_id].get("if", ""))
                with self.subTest(workflow=name, job=job_id):
                    self.assertIn("!cancelled()", condition)

    def test_new_selectors_never_offer_the_pool_to_a_pull_request(self) -> None:
        for name in ROUTED:
            if name in PRE_EXISTING:
                continue
            pool = load(name)["jobs"]["pool"]
            with self.subTest(workflow=name):
                if name in RUN_SELECTORS:
                    # This job also selects for check and dylint, which do
                    # offer the pool to a same-repository PR. The fbuild-bin
                    # reservation itself must never run on a pull request.
                    step = selector_steps(pool)["fbuild-bin"]
                    gate = str(step["if"]).split(") && vars.", 1)[0]
                    self.assertNotIn("== 'pull_request'", gate)
                    self.assertRegex(gate, "!= 'pull_request'|== 'workflow_dispatch'")
                    continue
                condition = str(pool.get("if", ""))
                self.assertNotIn("pull_request", condition)
                for event in ("push", "merge_group", "workflow_dispatch"):
                    self.assertIn(event, condition)
                self.assertIn("vars.FORGE_POOL_LABELS", condition)

    def test_the_required_dylint_lane_keeps_its_never_skippable_guard(self) -> None:
        # FastLED/fbuild#2214 routes dylint.yml's Dylint Full lane through the
        # pool. That lane is the required Dylint check, so the selector must
        # never make it skippable: the ONLY acceptable condition is the
        # unconditional `!cancelled()` (skip nothing but a whole-run
        # cancellation). `success()` / `needs.pool.result == 'success'` would
        # turn a skipped selector into a silently skipped gate.
        job = load("dylint.yml")["jobs"]["dylint"]
        self.assertEqual("${{ !cancelled() }}", job["if"])
        self.assertEqual(["pool"], needs_of(job))

    def test_leased_selectors_reserve_one_runner_per_job(self) -> None:
        for name in ROUTED:
            workflow = load(name)
            for job_id in ROUTED[name]:
                pool = workflow["jobs"][selector_of(workflow["jobs"][job_id])]
                with self.subTest(workflow=name, job=job_id):
                    self.assertEqual({"id-token": "write"}, pool["permissions"])
                    leases = len(selector_steps(pool))
                    self.assertEqual(selector_timeout(leases), pool["timeout-minutes"])
                    steps = selector_steps(pool)
                    step = (
                        next(iter(steps.values()))
                        if len(steps) == 1
                        else steps[LEASE_OF[job_id]]
                    )
                    self.assertEqual("lease", step["with"]["source"])
                    self.assertEqual(
                        "${{ vars.FORGE_POOL_LEASE_CLASS }}",
                        step["with"]["lease-class"],
                    )
                    ids = [each["id"] for each in steps.values()]
                    self.assertEqual(len(ids), len(set(ids)))

    def test_no_run_asks_for_the_same_lease_twice(self) -> None:
        # The ledger answers a repeated (run, attempt, lease-job) with the lease
        # it already granted. template_build.yml used one fixed key, so every
        # board of a run waited in turn on one lease: Teensy 4.1
        # waited 57 minutes in run 51698291907 (FastLED/fbuild#2214).
        for path in sorted(WORKFLOWS.glob("*.yml")):
            owners: dict[str, list[str]] = {}
            for job, key in lease_keys(path.name):
                owners.setdefault(key, []).append(job)
            shared = {key: jobs for key, jobs in owners.items() if len(jobs) > 1}
            with self.subTest(workflow=path.name):
                self.assertEqual({}, shared)

    def test_board_env_names_identify_one_build(self) -> None:
        # `env-name` names a build's artifacts and reports, so two different
        # builds must never share one. Aliases are merged before the matrix.
        names = [b["env_name"] for b in execution_boards(load_sot()["boards"])]
        self.assertEqual(sorted(set(names)), sorted(names))

    def test_matrix_jobs_reserve_one_runner_per_leg(self) -> None:
        # A lease names one runner. Sharing it between legs would serialize them
        # on that runner, or strand the ones it never picks up.
        for name, job_id in MATRIX_LEASED.items():
            jobs = load(name)["jobs"]
            legs = range(len(jobs[job_id]["strategy"]["matrix"]["include"]))
            steps = selector_steps(jobs["pool"])
            with self.subTest(workflow=name):
                self.assertNotIn("strategy", jobs["pool"])
                for leg in legs:
                    self.assertIn(f"{job_id}-{leg}", steps)
                    self.assertIn(f"{job_id}-{leg}", jobs["pool"]["outputs"])
                self.assertIn(
                    f"format('{job_id}-{{0}}', strategy.job-index)",
                    jobs[job_id]["runs-on"],
                )
                self.assertIn("ubuntu-24.04", jobs[job_id]["runs-on"])

    def test_boards_run_on_the_labels_their_caller_passes(self) -> None:
        workflow = load("template_build.yml")
        self.assertNotIn("pool-select", json.dumps(workflow))
        self.assertEqual(
            "${{ inputs.runs_on != '' && !inputs.toolchain-cache"
            " && fromJSON(inputs.runs_on) || 'ubuntu-24.04' }}",
            workflow["jobs"]["build"]["runs-on"],
        )
        for name in ("ci-minimal.yml", "ci-full.yml", "ci-test.yml"):
            for job in load(name)["jobs"].values():
                if not str(job.get("uses", "")).endswith("template_build.yml"):
                    continue
                with self.subTest(workflow=name):
                    labels = job["with"]["runs_on"]
                    self.assertIn("github.event_name != 'pull_request'", labels)
                    self.assertIn("vars.FORGE_POOL_MODE != 'hosted'", labels)
        board = load("build-uno.yml")["jobs"]["build"]["with"]["runs_on"]
        self.assertIn("github.event_name == 'workflow_dispatch'", board)

    def test_selector_falls_back_to_dell_or_hosted_on_any_error(self) -> None:
        for name, jobs in ROUTED.items():
            workflow = load(name)
            for job_id in jobs:
                pool = workflow["jobs"][selector_of(workflow["jobs"][job_id])]
                for key, step in selector_steps(pool).items():
                    with self.subTest(workflow=name, job=job_id, lease=key):
                        self.assertEqual(step["uses"], SELECTOR_SHA)
                        self.assertTrue(step.get("continue-on-error"))
                        # A declined lease falls back to the Dell pool; the job
                        # output default stays hosted for a skipped step.
                        self.assertEqual(
                            step["with"]["fallback"], "${{ vars.FORGE_POOL_LABELS }}"
                        )
                        self.assertIn("vars.FORGE_POOL_LABELS != ''", step["if"])
                        self.assertIn(
                            "head.repo.full_name == github.repository", step["if"]
                        )
                with self.subTest(workflow=name, job=job_id):
                    for value in pool["outputs"].values():
                        self.assertIn("ubuntu-", str(value))


class QuickRoutingTests(unittest.TestCase):
    """#2413 AC1(b): lightweight gates ask forge-quick, never a build lease."""

    def test_quick_jobs_use_the_quick_selector_with_a_hosted_fallback(self) -> None:
        for name, jobs in QUICK.items():
            workflow = load(name)
            for job_id in jobs:
                job = workflow["jobs"][job_id]
                runs_on = str(job.get("runs-on", ""))
                with self.subTest(workflow=name, job=job_id):
                    self.assertEqual(QUICK_RUNS_ON, runs_on)
                    self.assertIn("vars.FORGE_QUICK_LABELS", runs_on)
                    self.assertIn("ubuntu-latest", runs_on)

    def test_quick_jobs_never_reserve_a_build_lease(self) -> None:
        # A leftover `pool` selector or a FORGE_POOL_LEASE_CLASS reference is
        # the exact regression this contract exists for: it silently restores
        # the Dell queue wait the change removed.
        #
        # Scoped per JOB, not per file: FastLED/fbuild#2415 routed the rendered
        # `fbuild_bin` compile onto the lease pool, and its workflows also carry
        # quick-tier jobs (ci-minimal.yml:board_plan, ci-full.yml:coverage). A
        # file-level scan would have forced the build job back onto a hosted
        # runner -- exactly the above-budget shape this class forbids.
        for name, jobs in QUICK.items():
            workflow = load(name)
            for job_id in jobs:
                job = workflow["jobs"][job_id]
                with self.subTest(workflow=name, job=job_id):
                    # A `pool` entry in `needs` is only a dependency (the
                    # janitor and the summary wait for every job); the lease
                    # shows in `runs-on` and in a pool-select step.
                    self.assertNotIn("pool", str(job.get("runs-on", "")))
                    self.assertNotIn(
                        "FORGE_POOL_LEASE_CLASS", json.dumps(job), f"{name}:{job_id}"
                    )
                    for step in job.get("steps") or []:
                        self.assertNotIn("pool-select", str(step.get("uses", "")))

    def test_quick_jobs_check_out_sparsely_inside_the_memory_budget(self) -> None:
        # The 256 MiB budget is the reason this tier is a per-job win and not a
        # drop-in replacement: a bare checkout of this tree peaks 224 MiB, so a
        # quick lane MUST restrict what it materializes. A conversion that
        # forgets the sparse list is killed inside `actions/checkout`, which
        # reads like a runner infrastructure fault rather than a workflow bug.
        for name, jobs in QUICK.items():
            workflow = load(name)
            for job_id in jobs:
                job = workflow["jobs"][job_id]
                checkouts = [
                    step
                    for step in (job.get("steps") or [])
                    if str(step.get("uses", "")).startswith("actions/checkout@")
                ]
                if not checkouts:
                    # A `needs:`-only aggregator is the one shape that may skip
                    # the checkout entirely: it must then materialize nothing at
                    # all, i.e. carry no `uses:` step (no Node action either),
                    # so a zero-checkout quick job cannot smuggle the tree in
                    # some other way.
                    with self.subTest(workflow=name, job=job_id):
                        self.assertEqual(
                            [
                                step
                                for step in (job.get("steps") or [])
                                if step.get("uses")
                            ],
                            [],
                            f"{name}:{job_id} has no checkout but does run an action",
                        )
                    continue
                with self.subTest(workflow=name, job=job_id):
                    for step in checkouts:
                        with self.subTest(workflow=name, job=job_id, step=step):
                            self.assertTrue(
                                str(
                                    step.get("with", {}).get("sparse-checkout", "")
                                ).strip(),
                                f"{name}:{job_id} checks out the whole tree on a "
                                "memory-budgeted forge-quick runner",
                            )
                            self.assertEqual(step["with"].get("filter"), "blob:none")

    def test_quick_jobs_do_not_spawn_a_node_action(self) -> None:
        # Measured, not stylistic (2026-12-19T06:07Z run): on a 256 MiB budget
        # whose ~200 MiB is already Runner.Worker + Runner.Listener, one Node
        # action costs ~91 MiB on its own and kills the job -- `setup-uv` did
        # exactly that to crate-gate AFTER its 2857-file sparse checkout had
        # already succeeded, which reads like a checkout fault and is not one.
        # Quick lanes therefore run what the image already provides
        # (`python3 -P`, plain `bash`), and a new Node action has to justify a
        # bigger runner instead of silently shrinking the budget.
        for name, jobs in QUICK.items():
            workflow = load(name)
            for job_id in jobs:
                job = workflow["jobs"][job_id]
                with self.subTest(workflow=name, job=job_id):
                    for step in job.get("steps") or []:
                        uses = str(step.get("uses", ""))
                        self.assertNotIn(
                            "setup-uv",
                            uses,
                            f"{name}:{job_id} runs a Node action on the "
                            "memory-budgeted forge-quick tier",
                        )


# The source-of-truth files `ci/select_boards.py` opens at run time (everything
# else it needs is git: the changed-file NAMES, i.e. tree objects, which a
# `filter: blob:none` clone still carries). #2413 AC1(b) put board_plan on the
# memory-budgeted forge-quick tier, so this list and the checkout's sparse set
# must agree -- a future read outside `ci/` would die inside the job, not in CI.
SELECT_BOARDS_READS: tuple[str, ...] = (
    "ci/board_families.json",
    "ci/ci_common_paths.txt",
)


def checkout_step(job: dict) -> dict:
    return next(
        step
        for step in job["steps"]
        if str(step.get("uses", "")).startswith("actions/checkout@")
    )


def sparse_roots(step: dict) -> list[str]:
    text = str(step.get("with", {}).get("sparse-checkout", ""))
    return [
        token.strip() for token in text.replace(",", "\n").splitlines() if token.strip()
    ]


class BoardPlanCheckoutTests(unittest.TestCase):
    """#2413 AC1(b): board_plan fits the forge-quick budget on a `ci/` checkout."""

    def test_board_plan_sparse_set_covers_what_the_selector_reads(self) -> None:
        job = load("ci-minimal.yml")["jobs"]["board_plan"]
        roots = sparse_roots(checkout_step(job))
        self.assertEqual(roots, ["ci"])
        for path in SELECT_BOARDS_READS:
            with self.subTest(path=path):
                self.assertTrue(
                    any(path == root or path.startswith(f"{root}/") for root in roots),
                    f"{path} is outside the sparse checkout {roots}",
                )
                self.assertTrue(
                    (WORKFLOWS.parent.parent / path).exists(),
                    f"{path} must exist in the repository",
                )

    def test_board_plan_selects_with_stdlib_python_not_uv(self) -> None:
        # `uv run` needs setup-uv, and that Node action alone is ~91 MiB on a
        # 256 MiB tier. select_boards.py is stdlib-only, so the plain image
        # python must do the work.
        job = load("ci-minimal.yml")["jobs"]["board_plan"]
        for step in job["steps"]:
            with self.subTest(step=step.get("name") or step.get("id")):
                self.assertNotIn("setup-uv", str(step.get("uses", "")))
                self.assertNotIn("uv run", str(step.get("run", "")))
        select = next(step for step in job["steps"] if step.get("id") == "select")
        self.assertIn("python3 select_boards.py", str(select["run"]))
        self.assertEqual(job.get("timeout-minutes"), 2)


# The surface `ci_lint local-gate verify` reads: the gate declaration from the
# working tree (`load_gate_config`), and every workflow through
# `git show <sha>:.github/workflows/<name>` -- tree objects, which a
# `filter: blob:none` clone carries without materializing a file. Measured
# against a full checkout of the same commit (2026-12-19): identical output,
# including the GATE-010 per-job decisions.
VERIFY_READS: tuple[str, ...] = (
    "local-gate.toml",
    ".github/workflows",
)


class VerifyCheckoutTests(unittest.TestCase):
    """#2413 AC1(b): the attestation verifier fits the forge-quick budget."""

    def test_verify_sparse_set_covers_what_the_gate_reads(self) -> None:
        job = load("ci-minimal.yml")["jobs"]["verify"]
        step = checkout_step(job)
        self.assertEqual(sparse_roots(step), [".github", "ci", "local-gate.toml"])
        for path in VERIFY_READS:
            with self.subTest(path=path):
                self.assertTrue(
                    any(
                        path == root or path.startswith(f"{root}/")
                        for root in sparse_roots(step)
                    ),
                    f"{path} is outside the sparse checkout {sparse_roots(step)}",
                )
                self.assertTrue(
                    (WORKFLOWS.parent.parent / path).exists(),
                    f"{path} must exist in the repository",
                )

    def test_verify_checks_out_the_candidate_commit_with_its_history(self) -> None:
        # The gate resolves an attestation trailer on the head commit and reads
        # its base workflows, so a shallow checkout would silently turn every
        # PR into "missing".
        with_ = checkout_step(load("ci-minimal.yml")["jobs"]["verify"])["with"]
        self.assertEqual(with_["fetch-depth"], 0)
        self.assertIn("pull_request.head.sha", str(with_.get("ref")))

    def test_verify_and_the_queue_canceller_keep_a_two_minute_budget(self) -> None:
        # A gate that cannot finish inside the tier's two-minute timeout is a
        # hosted lane wearing a quick label: the timeout is the contract.
        for job_id in ("verify", "cancel-superseded"):
            with self.subTest(job=job_id):
                self.assertEqual(
                    2, load("ci-minimal.yml")["jobs"][job_id]["timeout-minutes"]
                )


SELECTOR = "forge-ci/ci.yml/actions/pool-select@"


def selector_refs() -> list[tuple[str, str, str]]:
    """(workflow file, job id, pinned ref) for every pool-select use in the workflows."""
    refs: list[tuple[str, str, str]] = []
    for path in sorted(WORKFLOWS.glob("*.yml")):
        for job_id, job in (load(path.name).get("jobs") or {}).items():
            if not isinstance(job, dict):
                continue
            steps = [s for s in (job.get("steps") or []) if isinstance(s, dict)]
            for value in [job.get("uses")] + [step.get("uses") for step in steps]:
                text = str(value or "")
                if SELECTOR in text:
                    refs.append((path.name, str(job_id), text.rsplit("@", 1)[-1]))
    return refs


class SinglePinTests(unittest.TestCase):
    def test_every_pool_selector_use_pins_one_full_sha(self) -> None:
        # FastLED/fbuild#2214: the pool client is a third-party action, so a
        # ref must be a full commit sha (a tag or branch can move under the
        # repo) and every lane must carry the SAME one. A per-file bump would
        # leave half the lanes on an older client, which is invisible in CI:
        # the selector answers hosted either way. #2214's next stage (lease or
        # route, which needs a newer client) is then one atomic pin change.
        refs = selector_refs()
        self.assertGreaterEqual(len(refs), len(ROUTED))
        pinned = SELECTOR_SHA.rsplit("@", 1)[-1]
        for name, job_id, ref in refs:
            with self.subTest(workflow=name, job=job_id):
                self.assertRegex(ref, r"^[0-9a-f]{40}$")
                self.assertEqual(pinned, ref)


class RetiredWorkflowTests(unittest.TestCase):
    def test_retired_workflows_stay_retired_and_their_guard_still_runs(self) -> None:
        # A retired lane must not creep back (a stale copy would silently take a
        # Dell lease again), and its guard must survive somewhere required --
        # otherwise the retirement deleted the check instead of the duplicate.
        ubuntu = (WORKFLOWS / "check-ubuntu.yml").read_text(encoding="utf-8")
        for name, reason in RETIRED.items():
            with self.subTest(workflow=name):
                self.assertTrue(reason)
                self.assertFalse((WORKFLOWS / name).exists())
                self.assertNotIn(name, ROUTED)
        self.assertIn(
            "uv run --no-project python ci/find_direct_subprocess.py --fail", ubuntu
        )


class CompletenessTests(unittest.TestCase):
    def test_every_hosted_linux_job_is_routed_or_deferred_with_a_reason(self) -> None:
        problems: list[str] = []
        for path in sorted(WORKFLOWS.glob("*.yml")):
            workflow = load(path.name)
            for job_id, job in (workflow.get("jobs") or {}).items():
                if not isinstance(job, dict) or not is_hosted_linux(job):
                    continue
                if job_id == "pool" or str(job_id).startswith("pool-"):
                    continue
                # Every rendered board file carries the same seconds-long
                # failure report, which needs the hosted gh CLI.
                if path.name.startswith("build-") and job_id == "report":
                    continue
                routed = (
                    job_id in ROUTED.get(path.name, ())
                    or job_id in QUICK.get(path.name, ())
                    or job_id in MATRIX_LEASED.get(path.name, "")
                    or (path.name, job_id) == ("bench-205.yml", "fastled-examples")
                    or (path.name, job_id) == ("template_build.yml", "build")
                )
                if routed:
                    continue
                reason = DEFERRED.get((path.name, job_id))
                if not reason:
                    problems.append(
                        f"{path.name}:{job_id} runs on a hosted Linux runner without a pool selector"
                    )
        self.assertEqual(problems, [])

    def test_deferred_entries_still_exist(self) -> None:
        # A stale exemption hides a lane that was deleted or renamed.
        for (name, job_id), reason in DEFERRED.items():
            with self.subTest(workflow=name, job=job_id):
                self.assertTrue(reason)
                self.assertIn(job_id, load(name)["jobs"])


if __name__ == "__main__":
    unittest.main()
