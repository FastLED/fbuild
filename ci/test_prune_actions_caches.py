"""The cache janitor: freshness guard, prefixes, budget, and a live CLI run."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path

from ci.prune_actions_caches import (
    CacheEntry,
    over_budget_without_candidates,
    parse_caches,
    plan_deletions,
    render_plan,
    select_prunable,
)

NOW = datetime(2026, 12, 17, 12, 0, tzinfo=UTC)
MIB = 1024 * 1024


def iso(when: datetime) -> str:
    """`gh`'s timestamp shape, for fixtures that must age with the wall clock."""
    return when.strftime("%Y-%m-%dT%H:%M:%SZ")


def entry(key: str, *, mib: int, age_hours: float, id_: int) -> CacheEntry:
    touched = NOW - timedelta(hours=age_hours)
    return CacheEntry(
        id=id_,
        key=key,
        size_bytes=mib * MIB,
        created_at=touched,
        last_accessed_at=touched,
    )


class ParseTests(unittest.TestCase):
    def test_parses_the_api_payload(self):
        payload = {
            "total_count": 1,
            "actions_caches": [
                {
                    "id": 7,
                    "key": "setup-soldr-buildcache-v3-linux-x64-x",
                    "size_in_bytes": 3 * MIB,
                    "created_at": "2026-12-16T10:00:00.000000000Z",
                    "last_accessed_at": "2026-12-17T09:00:00.000000000Z",
                }
            ],
        }
        entries = parse_caches(payload)
        self.assertEqual(1, len(entries))
        self.assertEqual(7, entries[0].id)
        self.assertEqual(3.0, entries[0].size_mib)
        self.assertEqual(
            datetime(2026, 12, 17, 9, 0, tzinfo=UTC), entries[0].last_accessed_at
        )


class SelectTests(unittest.TestCase):
    def test_a_cache_touched_recently_is_never_in_scope(self):
        """A live release batch keeps a dozen entries warm -- that is the rule."""
        fresh = entry(
            "setup-soldr-buildcache-v3-linux-x64-fresh", mib=900, age_hours=0.5, id_=1
        )
        stale = entry(
            "setup-soldr-buildcache-v3-linux-x64-stale", mib=900, age_hours=48, id_=2
        )
        selected = select_prunable(
            [fresh, stale], prefixes=(), keep=None, min_age_hours=12, now=NOW
        )
        self.assertEqual([2], [e.id for e in selected])

    def test_age_reads_the_later_of_created_and_last_accessed(self):
        """A job restoring an old entry keeps it alive; creation alone is stale."""
        old_but_used = CacheEntry(
            id=3,
            key="k",
            size_bytes=MIB,
            created_at=NOW - timedelta(days=30),
            last_accessed_at=NOW - timedelta(minutes=5),
        )
        self.assertEqual(
            [],
            select_prunable(
                [old_but_used], prefixes=(), keep=None, min_age_hours=12, now=NOW
            ),
            "created 30 days ago but read 5 minutes ago: inside the guard",
        )

    def test_prefix_selects_only_its_own_keys(self):
        entries = [
            entry("setup-soldr-buildcache-v3-linux-x64-a", mib=10, age_hours=48, id_=1),
            entry("fbuild-clearcore-Windows-abc", mib=10, age_hours=48, id_=2),
        ]
        selected = select_prunable(
            entries,
            prefixes=("setup-soldr-buildcache",),
            keep=None,
            min_age_hours=12,
            now=NOW,
        )
        self.assertEqual([1], [e.id for e in selected])

    def test_keep_regex_protects_a_key(self):
        entries = [
            entry("setup-soldr-buildcache-v3-linux-x64-a", mib=10, age_hours=48, id_=1),
            entry("solo-toolchain-v3-linux-x64-glibc", mib=10, age_hours=48, id_=2),
        ]
        selected = select_prunable(
            entries,
            prefixes=(),
            keep=__import__("re").compile("solo-toolchain"),
            min_age_hours=12,
            now=NOW,
        )
        self.assertEqual([1], [e.id for e in selected])

    def test_deletion_order_is_oldest_access_first(self):
        entries = [
            entry("a", mib=10, age_hours=20, id_=1),
            entry("b", mib=10, age_hours=90, id_=2),
            entry("c", mib=10, age_hours=50, id_=3),
        ]
        selected = select_prunable(
            entries, prefixes=(), keep=None, min_age_hours=12, now=NOW
        )
        self.assertEqual([2, 3, 1], [e.id for e in selected])


class PlanTests(unittest.TestCase):
    def _candidates(self) -> list[CacheEntry]:
        return [
            entry("a", mib=1000, age_hours=90, id_=1),
            entry("b", mib=1000, age_hours=60, id_=2),
            entry("c", mib=1000, age_hours=30, id_=3),
        ]

    def test_a_budget_stops_deleting_as_soon_as_it_is_met(self):
        """Deleting past the target throws away warm caches for nothing."""
        candidates = self._candidates()
        plan = plan_deletions(
            candidates,
            usage_bytes=3000 * MIB,
            target_gib=1500 * MIB / (1024 * MIB),
            max_delete=None,
        )
        self.assertEqual([1, 2], [e.id for e in plan])

    def test_no_budget_deletes_every_candidate(self):
        plan = plan_deletions(
            self._candidates(), usage_bytes=3000 * MIB, target_gib=None, max_delete=None
        )
        self.assertEqual([1, 2, 3], [e.id for e in plan])

    def test_max_delete_caps_the_plan(self):
        plan = plan_deletions(
            self._candidates(), usage_bytes=3000 * MIB, target_gib=None, max_delete=1
        )
        self.assertEqual([1], [e.id for e in plan])

    def test_a_budget_already_met_plans_nothing(self):
        plan = plan_deletions(
            self._candidates(), usage_bytes=100 * MIB, target_gib=4.0, max_delete=None
        )
        self.assertEqual([], plan)

    def test_the_plan_is_named_in_the_rendered_inventory(self):
        entries = self._candidates()
        plan = entries[:1]
        text = render_plan(entries, plan, now=NOW)
        self.assertIn("3 cache entries, 2.93 GiB", text)
        self.assertIn("would free 0.98 GiB", text)
        self.assertEqual(1, text.count("DELETE"))


class OverBudgetWarningTests(unittest.TestCase):
    """A mutating sweep that deletes nothing must not read as a quiet tick.

    FastLED/fbuild#2519 AC2 is "< 4 GiB 24 h after the sweep", which a green
    run that planned zero deletions cannot deliver -- and nothing in the log
    said so (measured 2026-12-23: 87 entries / 9.65 GiB, oldest 9.9 h).
    """

    def _fresh_cohort(self) -> list[CacheEntry]:
        return [
            entry(
                "setup-soldr-buildcache-v3-linux-x64-a", mib=3000, age_hours=0.5, id_=1
            ),
            entry(
                "setup-soldr-buildcache-v3-macos-x64-b", mib=3800, age_hours=9.9, id_=2
            ),
        ]

    def test_only_fresh_entries_over_budget_names_the_wait(self):
        entries = self._fresh_cohort()
        message = over_budget_without_candidates(
            entries,
            prefixes=(),
            keep=None,
            min_age_hours=12,
            target_gib=4,
            now=NOW,
        )
        self.assertIn("6.64 GiB is over the 4.00 GiB budget", message)
        self.assertIn("none of the 2 entries is older than 12.0 h", message)
        self.assertIn("oldest 9.9 h", message)
        # 9.9 h old is 2.1 h short of the guard.
        self.assertIn("eligible at 2026-12-17T14:06Z", message)
        self.assertIn("cache-budget.yml", message)

    def test_a_prunable_candidate_is_not_a_warning(self):
        entries = [
            entry(
                "setup-soldr-buildcache-v3-linux-x64-old", mib=3000, age_hours=48, id_=1
            ),
            entry(
                "setup-soldr-buildcache-v3-linux-x64-new", mib=3800, age_hours=1, id_=2
            ),
        ]
        self.assertEqual(
            "",
            over_budget_without_candidates(
                entries,
                prefixes=(),
                keep=None,
                min_age_hours=12,
                target_gib=4,
                now=NOW,
            ),
        )

    def test_inside_the_budget_is_silent(self):
        entries = [
            entry(
                "setup-soldr-buildcache-v3-linux-x64-a", mib=100, age_hours=0.5, id_=1
            )
        ]
        self.assertEqual(
            "",
            over_budget_without_candidates(
                entries,
                prefixes=(),
                keep=None,
                min_age_hours=12,
                target_gib=4,
                now=NOW,
            ),
        )

    def test_no_target_means_nothing_to_enforce(self):
        self.assertEqual(
            "",
            over_budget_without_candidates(
                self._fresh_cohort(),
                prefixes=(),
                keep=None,
                min_age_hours=12,
                target_gib=None,
                now=NOW,
            ),
        )


STUB = '''#!/usr/bin/env python3
"""Stand-in for `gh api` over an `actions/caches` inventory kept in a file."""
import json
import os
import sys
from pathlib import Path

state = Path(os.environ["STUB_STATE"])
caches = json.loads(state.read_text())
args = sys.argv[1:]
if args[:2] == ["api", "-X"]:
    cache_id = int(args[3].rsplit("/", 1)[1])
    Path(os.environ["STUB_DELETED"]).write_text(
        Path(os.environ["STUB_DELETED"]).read_text() + f"{cache_id}\\n"
    )
    caches["actions_caches"] = [c for c in caches["actions_caches"] if c["id"] != cache_id]
    caches["total_count"] = len(caches["actions_caches"])
    state.write_text(json.dumps(caches))
elif args[0] == "api":
    print(json.dumps(caches))
else:
    sys.exit(f"unsupported stub call: {args}")
'''


class CliTests(unittest.TestCase):
    """The wiring, not the helpers: a real `main()` run against a fake `gh`."""

    def _stub(self, tmp: Path) -> None:
        stub = tmp / "gh"
        stub.write_text(STUB, encoding="utf-8")
        stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
        state = tmp / "caches.json"
        # Ages are relative to the wall clock, like the CLI's own `now`: a
        # hard-coded timestamp is "fresh" only until the 12 h guard reaches it,
        # and the suite then fails on the calendar instead of on a diff.
        now = datetime.now(UTC)
        state.write_text(
            json.dumps(
                {
                    "total_count": 2,
                    "actions_caches": [
                        {
                            "id": 11,
                            "key": "setup-soldr-buildcache-v3-linux-x64-old",
                            "size_in_bytes": 2000 * MIB,
                            "created_at": iso(now - timedelta(days=7)),
                            "last_accessed_at": iso(now - timedelta(days=6)),
                        },
                        {
                            "id": 12,
                            "key": "setup-soldr-buildcache-v3-windows-x64-new",
                            "size_in_bytes": 500 * MIB,
                            "created_at": iso(now - timedelta(minutes=5)),
                            "last_accessed_at": iso(now - timedelta(minutes=5)),
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        (tmp / "deleted.txt").write_text("", encoding="utf-8")
        os.environ["STUB_STATE"] = str(state)
        os.environ["STUB_DELETED"] = str(tmp / "deleted.txt")
        os.environ["PATH"] = f"{tmp}{os.pathsep}{os.environ['PATH']}"

    def _run(self, argv: list[str]) -> tuple[int, str]:
        import contextlib
        import io

        from ci.prune_actions_caches import main

        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            code = main(argv)
        return code, buffer.getvalue()

    def _run_stderr(self, argv: list[str]) -> tuple[int, str]:
        import contextlib
        import io

        from ci.prune_actions_caches import main

        buffer = io.StringIO()
        with (
            contextlib.redirect_stderr(buffer),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            code = main(argv)
        return code, buffer.getvalue()

    def test_dry_run_reports_the_fresh_entry_as_kept(self):
        with tempfile.TemporaryDirectory() as raw:
            self._stub(Path(raw))
            code, out = self._run(["--prefix", "setup-soldr-", "--target-gib", "0.1"])
            deleted = (Path(raw) / "deleted.txt").read_text()
        self.assertEqual(0, code)
        self.assertIn("2 cache entries, 2.44 GiB", out)
        self.assertIn("would free 1.95 GiB", out)
        # the entry a job touched minutes ago is inside the 12 h guard
        self.assertEqual(1, out.count("DELETE"))
        self.assertEqual("", deleted)

    def test_apply_over_budget_with_a_fresh_cohort_warns_on_stderr(self):
        """The wiring: `main()` says why a green `--apply` deleted nothing."""
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            self._stub(tmp)
            state = tmp / "caches.json"
            now = datetime.now(UTC)
            state.write_text(
                json.dumps(
                    {
                        "total_count": 2,
                        "actions_caches": [
                            {
                                "id": 21,
                                "key": "setup-soldr-buildcache-v3-linux-x64-fresh-a",
                                "size_in_bytes": 3000 * MIB,
                                "created_at": iso(now - timedelta(minutes=30)),
                                "last_accessed_at": iso(now - timedelta(minutes=30)),
                            },
                            {
                                "id": 22,
                                "key": "setup-soldr-buildcache-v3-linux-x64-fresh-b",
                                "size_in_bytes": 3800 * MIB,
                                "created_at": iso(now - timedelta(hours=1)),
                                "last_accessed_at": iso(now - timedelta(hours=1)),
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )
            code, err = self._run_stderr(
                ["--prefix", "setup-soldr-", "--target-gib", "4", "--apply"]
            )
        self.assertEqual(0, code)
        self.assertIn("WARNING:", err)
        self.assertIn("over the 4.00 GiB budget", err)
        self.assertIn("none of the 2 entries is older than 12.0 h", err)

    def test_apply_deletes_only_the_selected_entry_and_refetches(self):
        with tempfile.TemporaryDirectory() as raw:
            self._stub(Path(raw))
            code, out = self._run(
                ["--prefix", "setup-soldr-", "--max-delete", "1", "--apply"]
            )
            deleted = (Path(raw) / "deleted.txt").read_text().split()
        self.assertEqual(0, code)
        self.assertEqual(["11"], deleted)
        self.assertIn("deleted 2000.0 MiB", out)
        self.assertIn("now 0.49 GiB, 1 entries", out)
