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

import unittest
from pathlib import Path

import yaml

WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"

# The pinned action check-ubuntu.yml already proves; one SHA for the repo.
SELECTOR_SHA = (
    "forge-ci/ci.yml/actions/pool-select@a36bc81ad6ada5fb17398e3e7ba38435cc67a951"
)

# workflow -> jobs that must consume the selector.
ROUTED: dict[str, tuple[str, ...]] = {
    "acceptance-205.yml": ("acceptance",),
    "bench-205.yml": ("bench", "fastled-examples"),
    "check-ubuntu.yml": ("check", "glibc-floor", "python-facade-tests"),
    "ci-workflow-drift.yml": ("check",),
    "crate-gate.yml": ("crate-gate",),
    "dylint.yml": ("dylint",),
    "fmt.yml": ("fmt",),
    "lint-subprocess.yml": ("lint-subprocess",),
    "loc-gate.yml": ("loc-gate",),
    "template_build.yml": ("build",),
    "validate-boards.yml": ("validate-boards",),
}

# Selectors that predate this conversion. check-ubuntu.yml's `pool` job already
# offers the pool to same-repository pull requests: the required Check lane has
# run there since it landed, and taking it off the pool is a merge-queue policy
# decision, not a routing change. New selectors follow #2214's `allow_pr: false`.
PRE_EXISTING = frozenset({"check-ubuntu.yml"})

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
    ("ci-full.yml", "fbuild_bin"): "rendered; router change is stage 2",
    ("ci-full.yml", "coverage"): "rendered aggregator, seconds long",
    ("ci-minimal.yml", "cancel-superseded"): "rendered aggregator, seconds long",
    ("ci-minimal.yml", "verify"): "rendered; router change is stage 2",
    ("ci-minimal.yml", "prooft"): "rendered attestation plan, minutes",
    ("ci-minimal.yml", "board_plan"): "rendered path selector, seconds",
    ("ci-minimal.yml", "fbuild_bin"): "rendered; router change is stage 2",
    ("ci-minimal.yml", "reuse_decision"): "rendered shadow decision, seconds",
    ("ci-minimal.yml", "selected-coverage"): "rendered aggregator, seconds long",
    ("ci-minimal.yml", "ci-summary"): "rendered aggregator, seconds long",
    ("ci-minimal.yml", "queue-cache-janitor"): "merge_group-only janitor, seconds",
    ("ci-test.yml", "verify"): "PR-only tier; the pool is never offered to a PR",
    ("ci-test.yml", "fbuild_bin"): "PR-only tier; the pool is never offered to a PR",
    ("ci-test.yml", "coverage"): "PR-only tier aggregator",
    ("dylint.yml", "policy"): "static policy files, under a minute",
    ("dylint.yml", "gate"): "aggregator over policy+dylint, seconds",
    ("dylint.yml", "queue-cache-janitor"): "merge_group-only janitor, seconds",
    ("fmt.yml", "prooft"): "PR-only attestation plan",
    (
        "esp32s3-size-parity.yml",
        "size-parity",
    ): "firmware-SIZE parity: a pool image difference would read as a size regression, not capacity",
    ("hw-ci.yml", "dormant"): "dormant placeholder that exits immediately",
    ("nightly-platforms.yml", "plan"): "scheduler that dispatches runs, not a build",
    ("nightly-platforms.yml", "fbuild_bin"): "scheduler run; next stage",
    (
        "nightly-platforms.yml",
        "dispatch",
    ): "scheduler that dispatches runs, not a build",
    (
        "qemu-linux-runtime.yml",
        "qemu_runtime",
    ): "needs a pool capability probe (KVM) first",
    ("release-auto.yml", "prepare"): "release publishing; staged separately",
    ("release-auto.yml", "publish"): "release publishing; staged separately",
    ("release-auto.yml", "build-pypi"): "release publishing; staged separately",
    ("release-auto.yml", "publish-pypi"): "release publishing; staged separately",
}


def load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def is_hosted_linux(job: dict) -> bool:
    return "ubuntu" in str(job.get("runs-on", ""))


def needs_of(job: dict) -> list[str]:
    needs = job.get("needs", [])
    if isinstance(needs, str):
        return [needs]
    return [str(n) for n in needs]


class RoutedJobTests(unittest.TestCase):
    def test_routed_jobs_consume_the_selector_with_a_hosted_fallback(self) -> None:
        for name, jobs in ROUTED.items():
            workflow = load(name)
            for job_id in jobs:
                job = workflow["jobs"][job_id]
                runs_on = str(job.get("runs-on", ""))
                with self.subTest(workflow=name, job=job_id):
                    self.assertIn("needs.pool.outputs.runs-on", runs_on)
                    self.assertIn("fromJSON", runs_on)
                    self.assertIn("ubuntu-latest", runs_on)
                    self.assertIn("pool", needs_of(job))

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
            condition = str(pool.get("if", ""))
            with self.subTest(workflow=name):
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

    def test_selector_falls_back_to_hosted_on_any_error(self) -> None:
        for name in ROUTED:
            pool = load(name)["jobs"]["pool"]
            with self.subTest(workflow=name):
                step = next(s for s in pool["steps"] if s.get("id") == "select")
                self.assertEqual(step["uses"], SELECTOR_SHA)
                self.assertTrue(step.get("continue-on-error"))
                self.assertEqual(step["with"]["fallback"], "ubuntu-latest")
                self.assertIn("ubuntu-latest", str(pool["outputs"]["runs-on"]))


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


class CompletenessTests(unittest.TestCase):
    def test_every_hosted_linux_job_is_routed_or_deferred_with_a_reason(self) -> None:
        problems: list[str] = []
        for path in sorted(WORKFLOWS.glob("*.yml")):
            workflow = load(path.name)
            for job_id, job in (workflow.get("jobs") or {}).items():
                if not isinstance(job, dict) or not is_hosted_linux(job):
                    continue
                if job_id == "pool":
                    continue
                routed = job_id in ROUTED.get(path.name, ())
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
