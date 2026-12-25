"""Tests for ci/check_cargo_profiles.py -- the Cargo build-profile gate (#2411).

Every assertion here is RED -> GREEN proven against the pre-#2411 shape: the
`profile` table without `[profile.test]`, without the hash-crate `opt-level`
overrides, without `[profile.ci-release]`, and the glibc-floor job building
`--release`. Each case asserts the gate NAMES the drift, because a gate that
merely returns a non-zero exit for the wrong reason is indistinguishable from a
broken gate.
"""

from __future__ import annotations

import copy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import tomllib

from ci import check_cargo_profiles as gate

ROOT = Path(gate.__file__).resolve().parent.parent
CARGO_TEXT = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
WORKFLOW_TEXT = (ROOT / gate.WORKFLOW).read_text(encoding="utf-8")


def cargo_table() -> dict:
    """The real workspace manifest, parsed -- the healthy baseline."""
    return tomllib.loads(CARGO_TEXT)


class HealthyRepositoryTest(unittest.TestCase):
    def test_committed_profiles_satisfy_the_contract(self) -> None:
        self.assertEqual(gate.problems(ROOT), [])

    def test_cli_exits_zero(self) -> None:
        completed = subprocess.run(
            [sys.executable, gate.__file__],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)


class CargoProfileDriftTest(unittest.TestCase):
    def assert_named(self, problems: list[str], needle: str) -> None:
        self.assertTrue(
            any(needle in problem for problem in problems),
            f"no problem mentions {needle!r}: {problems}",
        )

    def test_profile_test_debuginfo_must_align_with_dev(self) -> None:
        cargo = cargo_table()
        cargo["profile"]["test"].pop("debug")
        problems = gate.cargo_toml_problems(cargo)
        self.assert_named(problems, "[profile.test] debug")

    def test_every_hash_crate_needs_an_optimized_override(self) -> None:
        for profile in ("dev", "test"):
            cargo = cargo_table()
            cargo["profile"][profile]["package"].pop("blake3")
            problems = gate.cargo_toml_problems(cargo)
            self.assert_named(
                problems, f"[profile.{profile}.package.blake3] is missing"
            )
            cargo = cargo_table()
            cargo["profile"][profile]["package"]["sha2"]["opt-level"] = 0
            problems = gate.cargo_toml_problems(cargo)
            self.assert_named(problems, f"[profile.{profile}.package.sha2] opt-level")

    def test_split_debuginfo_stays_packed_for_shipping_profiles(self) -> None:
        """#2504 item 1: `off` ships identical bytes but a 2.2x sidecar."""
        cargo = cargo_table()
        cargo["profile"]["release"]["split-debuginfo"] = "off"
        self.assert_named(
            gate.cargo_toml_problems(cargo), "[profile.release] split-debuginfo"
        )
        cargo = cargo_table()
        cargo["profile"]["release"].pop("split-debuginfo")
        self.assert_named(
            gate.cargo_toml_problems(cargo), "[profile.release] split-debuginfo"
        )
        # `dist` inherits it; an explicit override is the drift.
        cargo = cargo_table()
        cargo["profile"]["dist"]["split-debuginfo"] = "off"
        self.assert_named(
            gate.cargo_toml_problems(cargo), "[profile.dist] must not override"
        )
        # `ci-release` deliberately inherits whatever `release` states.
        cargo = cargo_table()
        cargo["profile"]["ci-release"]["split-debuginfo"] = "off"
        self.assertEqual(gate.cargo_toml_problems(copy.deepcopy(cargo)), [])

    def test_ci_release_profile_must_hold_its_shape(self) -> None:
        cargo = cargo_table()
        cargo["profile"]["ci-release"]["lto"] = True
        self.assert_named(gate.cargo_toml_problems(cargo), "[profile.ci-release] lto")
        cargo = cargo_table()
        cargo["profile"]["ci-release"]["opt-level"] = 1
        self.assert_named(
            gate.cargo_toml_problems(cargo), "[profile.ci-release] opt-level"
        )
        cargo = cargo_table()
        cargo["profile"].pop("ci-release")
        self.assert_named(
            gate.cargo_toml_problems(cargo), "[profile.ci-release] is missing"
        )

    def test_the_override_only_has_to_state_its_opt_level(self) -> None:
        """What is load-bearing, and what is style.

        Cargo MERGES a named `package.<name>` section over `package."*"`, so a
        section that states only `opt-level = 3` still compiles with
        `-C debuginfo` off and `-C codegen-units=256` (verified with
        `soldr build -p fbuild-packages --profile dev -v`). Restating the
        wildcard keys in `Cargo.toml` is therefore for readers; the gate only
        requires the section and its `opt-level`.
        """
        cargo = cargo_table()
        cargo["profile"]["dev"]["package"]["blake3"] = {"opt-level": 3}
        self.assertEqual(gate.cargo_toml_problems(copy.deepcopy(cargo)), [])


class WorkflowDriftTest(unittest.TestCase):
    def test_floor_lane_must_build_ci_release(self) -> None:
        stale = WORKFLOW_TEXT.replace("--profile ci-release", "--release")
        problems = gate.workflow_problems(stale)
        self.assertTrue(
            any("must cross-link with" in problem for problem in problems),
            problems,
        )

    def test_floor_lane_must_read_ci_release_artifacts(self) -> None:
        stale = WORKFLOW_TEXT.replace("/ci-release/", "/release/")
        problems = gate.workflow_problems(stale)
        self.assertTrue(
            any("still reads a `release/` artifact" in p for p in problems),
            problems,
        )

    def test_a_missing_job_is_a_failure_not_a_pass(self) -> None:
        block = gate.glibc_floor_job(WORKFLOW_TEXT)
        self.assertIsNotNone(block)
        self.assertIn("--profile ci-release", block or "")
        self.assertEqual(len(gate.workflow_problems("jobs: {}")), 1)


class EndToEndExitCodeTest(unittest.TestCase):
    """Drive the real script against a repo-shaped temp tree."""

    def run_gate(self, cargo: str, workflow: str) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text(cargo, encoding="utf-8")
            target = root / gate.WORKFLOW
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(workflow, encoding="utf-8")
            return subprocess.run(
                [sys.executable, gate.__file__, "--root", str(root)],
                capture_output=True,
                text=True,
                check=False,
            )

    def test_pre_fix_manifest_is_refused(self) -> None:
        legacy = CARGO_TEXT.replace(
            '[profile.test]\ndebug = "line-tables-only"\n', "[profile.test]\n"
        )
        completed = self.run_gate(legacy, WORKFLOW_TEXT)
        self.assertEqual(completed.returncode, 1)
        self.assertIn("cargo profile drift", completed.stderr)

    def test_pre_fix_workflow_is_refused(self) -> None:
        completed = self.run_gate(
            CARGO_TEXT, WORKFLOW_TEXT.replace("--profile ci-release", "--release")
        )
        self.assertEqual(completed.returncode, 1)
        self.assertIn("must cross-link with", completed.stderr)

    def test_committed_pair_is_accepted(self) -> None:
        completed = self.run_gate(CARGO_TEXT, WORKFLOW_TEXT)
        self.assertEqual(completed.returncode, 0, completed.stderr)


if __name__ == "__main__":
    unittest.main()
