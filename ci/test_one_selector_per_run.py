"""One workflow run starts at most one runner-selection job.

Every selector job is a small job on the shared forge-quick host, which the
whole fleet queues for. A run used to start one per board and one per called
workflow. The caller now selects once and passes the labels down.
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
    def test_no_run_starts_more_than_one_selector_job(self) -> None:
        for path in sorted(WORKFLOWS.glob("*.yml")):
            workflow = yaml.safe_load(path.read_text(encoding="utf-8"))
            matrix_legs = [
                job_id
                for job_id, job in workflow["jobs"].items()
                if "matrix" in (job.get("strategy") or {})
                and any(
                    "/actions/pool-select@" in str(s.get("uses", ""))
                    for s in job.get("steps") or []
                )
            ]
            with self.subTest(workflow=path.name):
                self.assertEqual([], matrix_legs, "a selector per matrix leg")
                found = list(selector_jobs(path.name))
                self.assertLessEqual(len(found), 1, found)

    def test_board_runs_start_no_selector_job(self) -> None:
        for name in ("template_build.yml", "build-uno.yml", "build-due.yml"):
            with self.subTest(workflow=name):
                self.assertEqual([], list(selector_jobs(name)))

    def test_ci_test_jobs_survive_a_skipped_ancestor_of_their_caller(self) -> None:
        # ci-minimal calls ci-test after its selector; `board_plan` above that
        # selector is skipped on a ci-test pull request.
        workflow = yaml.safe_load((WORKFLOWS / "ci-test.yml").read_text("utf-8"))
        for job_id, job in workflow["jobs"].items():
            with self.subTest(job=job_id):
                self.assertRegex(str(job.get("if", "")), r"always\(\)|!cancelled\(\)")

    def test_ci_full_reserves_one_runner_for_every_matrix_leg(self) -> None:
        full = yaml.safe_load((WORKFLOWS / "ci-full.yml").read_text("utf-8"))
        outputs = full["jobs"]["pool"]["outputs"]
        for name, job_id in (
            ("acceptance-205.yml", "acceptance"),
            ("bench-205.yml", "bench"),
        ):
            called = yaml.safe_load((WORKFLOWS / name).read_text("utf-8"))
            legs = called["jobs"][job_id]["strategy"]["matrix"]["include"]
            with self.subTest(workflow=name):
                self.assertEqual(
                    {f"{job_id}-{leg}" for leg in range(len(legs))},
                    {k for k in outputs if re.fullmatch(rf"{job_id}-\d+", k)},
                )
        self.assertIn("bench-fastled-examples", outputs)

    def test_ci_full_pull_request_selects_only_inside_ci_full(self) -> None:
        minimal = yaml.safe_load((WORKFLOWS / "ci-minimal.yml").read_text("utf-8"))
        self.assertIn(
            "!(github.event_name == 'pull_request'"
            " && contains(github.event.pull_request.labels.*.name, 'ci-full'))",
            " ".join(str(minimal["jobs"]["pool"]["if"]).split()),
        )


if __name__ == "__main__":
    unittest.main()
