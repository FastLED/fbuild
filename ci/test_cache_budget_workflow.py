"""The #2519 cache-budget workflow: schedule, budget, permission, no leases.

`ci/prune_actions_caches.py` is the only in-repo owner of this repository's
4 GiB Actions-cache policy, and GitHub evicts an entry only when a *newer* save
crosses its own cap -- so a sweep that nothing schedules is a policy that holds
for exactly one afternoon (#2412 3.922 GiB re-grew to 7.87 GiB within 20 h).
This module pins the workflow that runs the sweep, because every part of it is
droppable in a way no other gate notices:

* a `--apply` that regresses to the default dry run keeps the job green while
  deleting nothing;
* a missing `actions: write` makes every DELETE 403 -- and, because the script
  counts failures, red instead of silent, but only at 06:23 UTC;
* a Dell (`forge-quick`/`forge-pool`) placement puts a routine maintenance
  sweep behind the #2528 runner class;
* a `pull_request` trigger would fire it from every fork PR.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "cache-budget.yml"
PRUNE = "ci/prune_actions_caches.py"
TARGET_GIB = 4


def workflow() -> dict:
    return yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))


def on_block(doc: dict) -> dict:
    """The trigger map; `on:` unquoted parses as the boolean True, not "on"."""
    triggers = doc.get("on") or doc.get(True)
    assert isinstance(triggers, dict), "the workflow must declare an `on:` map"
    return triggers


def prune_steps(doc: dict) -> list[dict]:
    steps = []
    for job in doc["jobs"].values():
        for step in job.get("steps") or []:
            if PRUNE in str(step.get("run", "")):
                steps.append(step)
    return steps


class CacheBudgetWorkflowTests(unittest.TestCase):
    def test_the_sweep_runs_with_apply_and_the_budget(self) -> None:
        steps = prune_steps(workflow())
        self.assertEqual(1, len(steps), "exactly one step must run the sweep")
        command = str(steps[0]["run"])
        self.assertIn("--apply", command)
        self.assertIn(f"--target-gib {TARGET_GIB}", command)
        # The script's default is a DRY RUN; `--apply` is the only mutating mode,
        # and it must not be paired with `--json` (which prints a plan only).
        self.assertNotIn("--json", command)

    def test_the_sweep_is_authorized_to_delete_caches(self) -> None:
        doc = workflow()
        for job in doc["jobs"].values():
            self.assertEqual("write", job["permissions"]["actions"])
            self.assertEqual("read", job["permissions"]["contents"])

    def test_the_sweep_shares_the_merge_queue_janitor_group(self) -> None:
        """A scheduled prune must never race a merge-group sweep."""
        for job in workflow()["jobs"].values():
            self.assertEqual("cache-janitor", job["concurrency"]["group"])
            self.assertFalse(job["concurrency"]["cancel-in-progress"])

    def test_the_sweep_uses_the_quick_tier_not_the_build_pool(self) -> None:
        """A maintenance sweep must not queue behind the #2528 Dell build pool."""
        for job in workflow()["jobs"].values():
            runs_on = job["runs-on"]
            # The lightweight forge-quick tier with a hosted fallback (#2413
            # AC1(b)), the same class as the merge-queue janitor it shares a
            # group with -- never `pool-select`/lease (build capacity) and
            # never a bare hosted-only lane, which the pool router rejects.
            self.assertIn("vars.FORGE_QUICK_LABELS", runs_on)
            self.assertIn("ubuntu-latest", runs_on)
            self.assertNotIn("pool-select", runs_on)
            self.assertNotIn("FORGE_POOL", runs_on)

    def test_the_cadence_reclaims_inside_the_freshness_guard(self) -> None:
        """One sweep a day leaves an over-budget repo with no eligible entry.

        `ci/prune_actions_caches.py` never touches an entry younger than 12 h,
        so a daily cron makes "over budget, nothing to do" the normal state:
        the 2026-12-23 06:23 UTC run listed 87 entries / 9.65 GiB with every
        entry younger than the guard, planned zero deletions and still finished
        green (the repo read 9.03 GiB / 185 entries 16 h later). The cadence is
        therefore part of the contract: the sweep must revisit an entry well
        inside its own freshness window.
        """
        cron = on_block(workflow())["schedule"][0]["cron"]
        hour = cron.split()[1]
        match = re.fullmatch(r"\*/(\d+)", hour)
        self.assertIsNotNone(
            match, f"the sweep must repeat within the day, not at one hour: {cron}"
        )
        assert match is not None
        interval = int(match.group(1))
        self.assertLessEqual(
            interval,
            6,
            f"a {interval} h interval leaves an over-budget repo unswept for too "
            "long against the script's 12 h freshness guard",
        )

    def test_only_schedule_and_dispatch_trigger_it(self) -> None:
        triggers = on_block(workflow())
        self.assertEqual({"schedule", "workflow_dispatch"}, set(triggers))
        self.assertEqual(1, len(triggers["schedule"]))
        cron = triggers["schedule"][0]["cron"]
        minute, hour = cron.split()[0], cron.split()[1]
        # Off the hour, and not on top of the other nightlies (0 4, 30 2,
        # 17 9, 0 11): a repo-wide cache sweep is not free.
        self.assertNotEqual("0", minute)
        self.assertNotEqual("0", hour)


if __name__ == "__main__":
    unittest.main()
