"""A ci-minimal run starts at most one runner-selection job.

Every selector job is a small job on the shared forge-quick host, which the
whole fleet queues for. A run used to start one per board and one per called
workflow. The caller now selects once and passes the labels down.

Not covered: a lease lives 120 s unclaimed, so one job cannot reserve for a
large matrix (acceptance-205, ci-full, boards). Those keep their selectors.
"""

from __future__ import annotations

import re
import unittest
from collections.abc import Iterator
from pathlib import Path

import yaml

WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"
SKIPPED_BY_CALLER = re.compile(r"!inputs\.runners_selected\b")
PASSED_ON = re.compile(r"\$\{\{\s*inputs\.runners_selected == true\s*\}\}")


def selector_jobs(name: str, selected: bool = False) -> Iterator[str]:
    """Every selector job one run of ``name`` can start, through its calls.

    ``selected`` is the ``runners_selected`` input a caller bound. The
    ``ci-full`` call out of ci-minimal is its own run shape: ci-minimal's
    selector is switched off for it (asserted below).
    """
    workflow = yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))
    for job_id, job in workflow["jobs"].items():
        if selected and SKIPPED_BY_CALLER.search(str(job.get("if", ""))):
            continue
        if any(
            "/actions/pool-select@" in str(s.get("uses", ""))
            for s in job.get("steps") or []
        ):
            yield f"{name}:{job_id}"
        uses = str(job.get("uses", ""))
        if not uses.startswith("./.github/workflows/"):
            continue
        if (name, job_id) == ("ci-minimal.yml", "full"):
            continue
        bound = (job.get("with") or {}).get("runners_selected", False)
        if isinstance(bound, str) and PASSED_ON.fullmatch(bound.strip()):
            bound = selected
        for found in selector_jobs(uses.rsplit("/", 1)[1], bound is True):
            # A matrix call starts the job once per leg.
            legs = 2 if "matrix" in (job.get("strategy") or {}) else 1
            yield from [f"{job_id}/{found}"] * legs


class OneSelectorPerRunTests(unittest.TestCase):
    def test_consolidated_runs_start_at_most_one_selector_job(self) -> None:
        for name in (
            "bench-205.yml",
            "check-ubuntu.yml",
            "ci-minimal.yml",
        ):
            with self.subTest(workflow=name):
                # ci-minimal's board matrix keeps template_build's selector,
                # which is skipped on a pull request and no board runs on push.
                found = [
                    job
                    for job in selector_jobs(name)
                    if not job.endswith("template_build.yml:pool")
                ]
                self.assertLessEqual(len(found), 1, found)

    def test_a_selector_that_failed_hands_nothing_down(self) -> None:
        # Its earlier leases may have expired: the job must then run hosted.
        for name in ("ci-minimal.yml", "ci-test.yml"):
            workflow = yaml.safe_load((WORKFLOWS / name).read_text("utf-8"))
            for job_id, job in workflow["jobs"].items():
                for key, value in (job.get("with") or {}).items():
                    if "needs.pool.outputs" in str(value):
                        with self.subTest(workflow=name, job=job_id, input=key):
                            self.assertIn("needs.pool.result == 'success'", value)

    def test_ci_test_jobs_survive_a_skipped_ancestor_of_their_caller(self) -> None:
        # ci-minimal calls ci-test after its selector; `board_plan` above that
        # selector is skipped on a ci-test pull request.
        workflow = yaml.safe_load((WORKFLOWS / "ci-test.yml").read_text("utf-8"))
        for job_id, job in workflow["jobs"].items():
            with self.subTest(job=job_id):
                self.assertRegex(str(job.get("if", "")), r"always\(\)|!cancelled\(\)")

    def test_ci_full_pull_request_selects_only_inside_ci_full(self) -> None:
        minimal = yaml.safe_load((WORKFLOWS / "ci-minimal.yml").read_text("utf-8"))
        self.assertIn(
            "!(github.event_name == 'pull_request'"
            " && contains(github.event.pull_request.labels.*.name, 'ci-full'))",
            " ".join(str(minimal["jobs"]["pool"]["if"]).split()),
        )


if __name__ == "__main__":
    unittest.main()
