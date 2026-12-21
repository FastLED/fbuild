"""Contract tests for ci-minimal's `prooft` job, `./push` and the runner lanes.

    uv run --with pyyaml --no-project python -m unittest ci.test_prooft_verify

The verifier may only ever *cost CI time*: every path that cannot prove a
skip (wrong event, fork, fetch failure, verifier crash) must emit
``skip_<job>=false`` for every job ci-minimal reads, and a pull_request must
be judged by the pinned prooft revision against the PR base.
"""

from __future__ import annotations

import fnmatch
import importlib.machinery
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import tomllib
import yaml

from ci import check_python_lint, local_gate, prooft_verify

ROOT = Path(__file__).resolve().parents[1]
LINT_CHECKS = {"fmt", "lint", "clippy", "dylint", "types", "check", "static"}
PR_ENV = {
    "EVENT_NAME": "pull_request",
    "BASE_SHA": "b" * 40,
    "HEAD_SHA": "a" * 40,
    "PR_TITLE": "t",
    "FORK": "false",
}

# `#2413` AC1(d): the `rust` lane's `inputs` are a proof key, so a path this
# lane does not consume must never invalidate it.  `ci-attestations.yml` names
# directories with a trailing `/**` glob and files by exact name (`Cargo.*` is
# the only other glob shape), so matching them here needs no glob engine.
NON_RUST_SURFACES = ("site/**", "ci/**", "python/**")
NON_RUST_PROBES = (
    "site/mirror/manifest.json",
    "ci/test_pool_selector.py",
    "python/fbuild/__init__.py",
)
RUST_PROBES = (
    "crates/fbuild-core/src/lib.rs",
    "dylints/fbuild_dylints/src/lib.rs",
    "bench/fastled-examples/src/main.rs",
    "Cargo.toml",
    ".clippy.toml",
)


def input_matches(pattern: str, path: str) -> bool:
    """Whether a declared lane input names `path` (repo-relative)."""
    if pattern.endswith("/**"):
        return path.startswith(pattern[:-2])
    return fnmatch.fnmatchcase(path, pattern)


def load_push():
    loader = importlib.machinery.SourceFileLoader("fbuild_push", str(ROOT / "push"))
    spec = importlib.util.spec_from_loader("fbuild_push", loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


class VerifierTests(unittest.TestCase):
    def run_main(
        self, env: dict[str, str], returncodes: list[int]
    ) -> tuple[int, list[list[str]], str]:
        calls: list[list[str]] = []
        codes = list(returncodes)

        def fake_run(argv, **_kwargs):
            calls.append(list(argv))
            return subprocess.CompletedProcess(argv, codes.pop(0) if codes else 0)

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            with (
                patch.dict(os.environ, {**env, "GITHUB_OUTPUT": str(out)}, clear=True),
                patch.object(prooft_verify.subprocess, "run", fake_run),
            ):
                code = prooft_verify.main()
            written = out.read_text() if out.exists() else ""
        return code, calls, written

    def assert_runs_everything(self, written: str) -> None:
        for job in prooft_verify.JOBS:
            self.assertIn(f"skip_{job}=false\n", written)

    def test_non_pr_events_run_everything_without_calling_prooft(self) -> None:
        for event in ("push", "workflow_dispatch"):
            code, calls, written = self.run_main({**PR_ENV, "EVENT_NAME": event}, [])
            self.assertEqual(0, code)
            self.assertEqual([], calls)
            self.assert_runs_everything(written)

    def test_fork_prs_run_everything(self) -> None:
        code, calls, written = self.run_main({**PR_ENV, "FORK": "true"}, [])
        self.assertEqual((0, []), (code, calls))
        self.assert_runs_everything(written)

    def test_pr_is_planned_by_the_pinned_prooft_against_the_base(self) -> None:
        code, calls, _ = self.run_main(PR_ENV, [0, 0])
        self.assertEqual(0, code)
        self.assertEqual(["git", "fetch", "-q", "origin", "a" * 40], calls[0])
        plan = calls[1]
        self.assertEqual(
            ["uvx", "--from", prooft_verify.PROOFT_SOURCE, "prooft"], plan[:4]
        )
        self.assertRegex(prooft_verify.PROOFT_SOURCE, r"@[0-9a-f]{40}$")
        for flag, value in (
            ("--base", "b" * 40),
            ("--head", "a" * 40),
            ("--title", "t"),
        ):
            self.assertEqual(value, plan[plan.index(flag) + 1])
        self.assertIn("--github-output", plan)

    def test_merge_group_plans_actual_pr_and_queue_heads(self) -> None:
        base, queued, pr = "b" * 40, "a" * 40, "c" * 40
        env = {
            **PR_ENV,
            "EVENT_NAME": "merge_group",
            "QUEUE_REF": "refs/heads/gh-readonly-queue/main/pr-42-" + base,
            "GITHUB_REPOSITORY": "FastLED/fbuild",
        }

        def api(argv, **_kwargs):
            self.assertEqual(["gh", "api", "repos/FastLED/fbuild/pulls/42"], argv[:3])
            return subprocess.CompletedProcess(
                argv, 0, f'["{pr}", "FastLED/fbuild", "feature", "open", false]'
            )

        plan = subprocess.CompletedProcess([], 0)
        history = subprocess.CompletedProcess([], 0, base)
        with (
            patch.dict(os.environ, env, clear=True),
            patch.object(prooft_verify, "fetch", return_value=True) as fetch,
            patch.object(
                prooft_verify.subprocess, "run", side_effect=[history, plan]
            ) as run,
            patch.object(prooft_verify, "queue_pr_head", return_value=pr) as lookup,
        ):
            self.assertEqual(0, prooft_verify.main())
        lookup.assert_called_once_with(env["QUEUE_REF"], env["GITHUB_REPOSITORY"])
        self.assertEqual([pr, queued], [call.args[0] for call in fetch.call_args_list])
        self.assertEqual(
            [
                "queue",
                "--base",
                base,
                "--pr-head",
                pr,
                "--queue-head",
                queued,
                "--github-output",
            ],
            run.call_args.args[0][6:],
        )
        with patch.object(prooft_verify.subprocess, "run", api):
            self.assertEqual(
                pr,
                prooft_verify.queue_pr_head(env["QUEUE_REF"], env["GITHUB_REPOSITORY"]),
            )

    def test_merge_method_credits_only_verified_identical_trees(self) -> None:
        base, queued, pr, other = "b" * 40, "a" * 40, "c" * 40, "d" * 40
        tree, changed = "e" * 40, "f" * 40
        cases = (
            ([base, pr], [tree, tree], "plan"),
            ([base, pr], [tree, changed], "queue"),
            ([other, pr], [], "queue"),
            ([base, other], [], None),
        )
        for parents, trees, command in cases:
            with (
                self.subTest(parents=parents, trees=trees),
                patch.object(prooft_verify, "queue_pr_head", return_value=pr),
                patch.object(prooft_verify, "fetch", return_value=True),
                patch.object(prooft_verify, "plan", return_value=0) as plan,
                patch.object(prooft_verify, "run_all", return_value=0) as run_all,
                patch.object(
                    prooft_verify.subprocess,
                    "run",
                    side_effect=[
                        subprocess.CompletedProcess([], 0, " ".join(values))
                        for values in (parents, trees)
                    ],
                ) as git,
            ):
                self.assertEqual(0, prooft_verify.queue(base, queued))
            if command == "plan":
                plan.assert_called_once_with("plan", "--base", base, "--head", pr)
            elif command == "queue":
                plan.assert_called_once_with(
                    "queue",
                    "--base",
                    base,
                    "--pr-head",
                    pr,
                    "--queue-head",
                    queued,
                )
            else:
                plan.assert_not_called()
                run_all.assert_called_once()
            if trees:
                self.assertEqual(
                    ["git", "rev-parse", f"{pr}^{{tree}}", f"{queued}^{{tree}}"],
                    git.call_args.args[0],
                )

    def test_invalid_queue_metadata_runs_everything(self) -> None:
        code, calls, written = self.run_main(
            {**PR_ENV, "EVENT_NAME": "merge_group"}, []
        )
        self.assertEqual((0, []), (code, calls))
        self.assert_runs_everything(written)

    def test_failed_fetch_or_verifier_runs_everything(self) -> None:
        for codes in ([1], [0, 2]):
            code, _, written = self.run_main(PR_ENV, codes)
            self.assertEqual(0, code)
            self.assert_runs_everything(written)


class PolicyTests(unittest.TestCase):
    """ci-attestations.yml must declare lint-only soldr + GATE-020 gates (GATE-019)."""

    def setUp(self) -> None:
        self.policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text())

    def test_ci_minimal_dylint_job_is_mapped_to_rust_all_lint(self) -> None:
        self.assertEqual(
            ["rust/all/lint"], self.policy["jobs"]["ci-minimal.yml:dylint"]
        )
        self.assertEqual("soldr", self.policy["lanes"]["rust"]["run"])
        self.assertEqual("lint", self.policy["lanes"]["rust"]["stage"])

    def test_python_static_gates_are_wired_to_a_skippable_job(self) -> None:
        """#2413 AC1(d): `python/all/*` map to a lint job `verify` can skip.

        Without a job entry the three GATE-020 gates are inert: `./push`
        stamps them, but hosted CI runs basedpyright inside the heavy `check`
        job, which is a test lane and may never be skipped (GATE-019).
        """
        gates = [
            "python/all/basedpyright",
            "python/all/ruff-check",
            "python/all/ruff-format",
        ]
        self.assertEqual(gates, self.policy["jobs"].get("ci-minimal.yml:py_static"))
        workflow = yaml.safe_load(
            (ROOT / ".github/workflows/ci-minimal.yml").read_text(encoding="utf-8")
        )
        verify = workflow["jobs"]["verify"]
        self.assertEqual(
            "${{ steps.verify.outputs.skip_py_static }}",
            # the output is declared so `needs.verify.outputs.skip_py_static`
            # is a real value rather than an empty string
            verify["outputs"]["skip_py_static"],
        )
        job = workflow["jobs"]["py_static"]
        self.assertEqual(["verify"], job["needs"])
        self.assertIn("needs.verify.outputs.skip_py_static == 'true'", job["if"])
        self.assertIn("!cancelled()", job["if"])
        runs = [
            str(step.get("run", ""))
            for step in job["steps"]
            if "check_python_lint.py" in str(step.get("run", ""))
        ]
        self.assertEqual(
            1, len(runs), "the skippable job must run the GATE-020 entrypoint"
        )
        verify_run = "\n".join(str(step.get("run", "")) for step in verify["steps"])
        self.assertIn('echo "skip_py_static=false"', verify_run)

    def test_gate_020_python_lint_gates_are_declared(self) -> None:
        for gate in (
            "python/all/basedpyright",
            "python/all/ruff-check",
            "python/all/ruff-format",
        ):
            self.assertEqual({"lane": "py-static"}, self.policy["gates"][gate])
        commands = check_python_lint.python_lint_commands(["ci/check_python_lint.py"])
        self.assertEqual(3, len(commands))
        self.assertIn("basedpyright", " ".join(commands[0]))
        self.assertIn("--select", commands[1])
        self.assertIn("format", commands[2])

    def test_rust_proof_input_keys_cover_every_workspace_member(self) -> None:
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        inputs = self.policy["lanes"]["rust"]["inputs"]
        for member in workspace["members"]:
            with self.subTest(member=member):
                self.assertIn(f"{member.split('/', 1)[0]}/**", inputs)

    def test_rust_proof_inputs_exclude_render_and_python_surfaces(self) -> None:
        """#2413 AC1(d): only the Rust surface may invalidate the `rust` lane.

        Rendering (`site/**`), the tree-wide CI helpers (`ci/**`) and the
        Python facade (`python/**`) cannot change what `soldr lint` proves, so
        naming them here throws away an otherwise valid attestation on a docs
        or helper edit. `.github/**` stays: an edit there changes the command
        the lane is invoked with, which must invalidate the proof (exact-file
        inputs such as `ci.toml` stay too -- they are not the `ci/**` glob).
        """
        inputs = self.policy["lanes"]["rust"]["inputs"]
        for surface in NON_RUST_SURFACES:
            self.assertNotIn(surface, inputs)
        self.assertIn("ci.toml", inputs)
        for probe in NON_RUST_PROBES:
            self.assertFalse(
                any(input_matches(pattern, probe) for pattern in inputs),
                f"{probe} must not invalidate the rust lane",
            )
        for probe in RUST_PROBES:
            self.assertTrue(
                any(input_matches(pattern, probe) for pattern in inputs),
                f"{probe} must invalidate the rust lane",
            )

    def test_every_mapped_gate_is_declared(self) -> None:
        for job, gates in self.policy["jobs"].items():
            for gate in gates:
                self.assertIn(
                    gate, self.policy["gates"], f"{job} maps undeclared gate {gate}"
                )

    def test_no_test_stage_lanes_or_test_jobs_exist_gate_019(self) -> None:
        for lane, spec in self.policy["lanes"].items():
            self.assertEqual(
                "lint", spec.get("stage"), f"GATE-019: lane {lane} must be stage: lint"
            )
        self.assertNotIn("ci-minimal.yml:linux", self.policy["jobs"])


class PushTests(unittest.TestCase):
    """GATE-014/016/017/019: `./push` delegates to prooft; ci-attestations.yml is lint-only."""

    def setUp(self) -> None:
        self.policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text())
        self.lanes = self.policy["lanes"]

    def stage(self, lane: str) -> str:
        """prooft's rule: the declared stage, else lint when every gate is a lint check."""
        if "stage" in self.lanes[lane]:
            return self.lanes[lane]["stage"]
        checks = {
            gate.rsplit("/", 1)[1]
            for gate, spec in self.policy["gates"].items()
            if spec["lane"] == lane
        }
        return "lint" if checks and checks <= LINT_CHECKS else "test"

    def test_push_execs_the_pinned_prooft_runner_with_the_callers_args(self) -> None:
        with (
            patch.object(sys, "argv", ["push", "--local", "--no-pr"]),
            patch.object(os, "execvp") as execvp,
        ):
            load_push()
        argv = prooft_verify.prooft_argv("--push", "--no-pr")
        execvp.assert_called_once_with(argv[0], argv)
        self.assertEqual(
            ["uvx", "--from", prooft_verify.PROOFT_SOURCE, "prooft"], argv[:4]
        )

    def test_push_enables_remote_build_when_paired(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "forge-ci-registration").write_text("ok\n", encoding="utf-8")
            with (
                patch.dict(os.environ, {"SOLDR_HOME": tmp}, clear=True),
                patch.object(sys, "argv", ["push"]),
                patch.object(os, "execvp") as execvp,
            ):
                load_push()
                self.assertEqual("1", os.environ.get("SOLDR_REMOTE_BUILD"))
            execvp.assert_called_once()

    def test_push_never_publishes_attests_or_skips_lint_itself(self) -> None:
        code = "\n".join(
            line
            for line in (ROOT / "push").read_text().splitlines()
            if not line.lstrip().startswith("#")
        )
        for banned in (
            "git push",
            "gh pr",
            "subprocess",
            "local_gate",
            "--no-lint",
            '"run"',
            '"soldr"',
            '"apply"',
        ):
            self.assertNotIn(banned, code)

    def test_rust_lint_lane_runs_soldr_and_tests_stay_remote(self) -> None:
        self.assertEqual("soldr", self.lanes["rust"]["run"])
        self.assertEqual("lint", self.stage("rust"))
        self.assertEqual("lint", self.stage("py-static"))
        self.assertIn(
            "glibc-floor",
            local_gate.UBUNTU_SELECTION.skipped_jobs,
            "the release cross-link stays remote",
        )


if __name__ == "__main__":
    unittest.main()
