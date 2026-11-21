"""The local Dylint lane proves every job of the workflow PRs actually run."""

import copy
import os
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

from ci import dylint_steps, local_dylint_gate
from ci.local_dylint_gate import (
    REQUIRED_STEPS,
    SELECTION,
    HostStep,
    StepAction,
    execute_host_steps,
    host_proof,
    verify_dylint,
    verify_host_dylint,
)
from ci.local_gate import JsonValue

ROOT = Path(__file__).resolve().parent.parent


def completed_record() -> dict[str, JsonValue]:
    jobs: list[JsonValue] = []
    for job_id in sorted(SELECTION.required_jobs):
        names = next(
            (required.names for required in REQUIRED_STEPS if required.job == job_id),
            (),
        )
        jobs.append(
            {
                "job_id": job_id,
                "status": "completed",
                "conclusion": "success",
                "sections": [
                    {
                        "name": name,
                        "stage": "Main",
                        "status": "completed",
                        "conclusion": "success",
                    }
                    for name in names
                ],
            }
        )
    for job_id in sorted(SELECTION.skipped_jobs):
        jobs.append(
            {
                "job_id": job_id,
                "status": "completed",
                "conclusion": "skipped",
                "sections": [],
            }
        )
    return {
        "workspace": "/repo",
        "sha": "a" * 40,
        "dirty": None,
        "engine": "act",
        "act_version": "0.2.89-act2.7",
        "workflow": SELECTION.workflow,
        "job": None,
        "mode": "minimal",
        "event": SELECTION.event,
        "state": "done",
        "conclusion": "success",
        "exit_code": 0,
        "jobs": {
            "total": len(SELECTION.required_jobs) + len(SELECTION.skipped_jobs),
            "completed": len(SELECTION.required_jobs) + len(SELECTION.skipped_jobs),
            "failed": 0,
        },
        "tree": {"malformed_lines": 0, "groups": [{"jobs": jobs}]},
    }


class DylintSelectionTests(unittest.TestCase):
    def test_selection_matches_the_declared_replay_selection(self) -> None:
        """The module's SELECTION and local-gate.toml must not drift.

        They are separate declarations of one replay, and drift between them is
        how #2086 happened: the TOML and the module both asked for a
        `pull_request` event the workflow had stopped declaring, so the lane
        failed on every commit while every other test stayed green.
        """
        raw = tomllib.loads(
            (Path(__file__).resolve().parent.parent / "local-gate.toml").read_text()
        )
        selected = [
            item
            for item in raw["gate"]["replay"]["selections"]
            if item["lane"] == "dylint"
        ]
        self.assertEqual(len(selected), 1)
        self.assertEqual(
            ".github/workflows/" + selected[0]["workflow"], SELECTION.workflow
        )
        self.assertIsNone(SELECTION.job)
        self.assertTrue(selected[0]["all-jobs"])
        self.assertEqual(selected[0]["event"], SELECTION.event)
        self.assertEqual(
            frozenset({"policy", "dylint", "gate"}), SELECTION.required_jobs
        )


class DylintProofTests(unittest.TestCase):
    def test_complete_workflow_and_executed_steps_pass(self) -> None:
        verify_dylint(completed_record(), Path("/repo"), "a" * 40)

    def test_full_selected_job_or_another_workflow_cannot_prove_the_jobs(self) -> None:
        # A single selected job, a full-mode run and a caller's entry workflow
        # all execute a different graph than every job of dylint.yml.
        for change in (
            {"mode": "full"},
            {"job": "dylint"},
            {"workflow": ".github/workflows/ci-minimal.yml"},
            {"event": "pull_request"},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_dylint({**completed_record(), **change}, Path("/repo"), "a" * 40)

    def test_green_job_with_missing_skipped_or_unfinished_workspace_step_fails(
        self,
    ) -> None:
        for verdict in ("skipped", "failure", None):
            raw = completed_record()
            tree = raw["tree"]
            assert isinstance(tree, dict)
            groups = tree["groups"]
            assert isinstance(groups, list) and isinstance(groups[0], dict)
            jobs = groups[0]["jobs"]
            assert isinstance(jobs, list)
            dylint = next(
                job
                for job in jobs
                if isinstance(job, dict) and job["job_id"] == "dylint"
            )
            assert isinstance(dylint, dict) and isinstance(dylint["sections"], list)
            workspace = dylint["sections"][-1]
            assert isinstance(workspace, dict)
            workspace["conclusion"] = verdict
            with self.subTest(verdict=verdict), self.assertRaises(ValueError):
                verify_dylint(raw, Path("/repo"), "a" * 40)
            dylint["sections"].pop()
            with self.assertRaises(ValueError):
                verify_dylint(raw, Path("/repo"), "a" * 40)

    def test_event_confined_janitor_must_skip_and_cannot_disappear(self) -> None:
        """dylint.yml's janitor is `merge_group`-only; a dispatch replay must show it skipped."""
        raw = completed_record()
        tree = raw["tree"]
        assert isinstance(tree, dict)
        groups = tree["groups"]
        assert isinstance(groups, list) and isinstance(groups[0], dict)
        jobs = groups[0]["jobs"]
        assert isinstance(jobs, list)
        janitor = next(
            job
            for job in jobs
            if isinstance(job, dict) and job["job_id"] == "queue-cache-janitor"
        )
        janitor["conclusion"] = "success"
        with self.assertRaises(ValueError):
            verify_dylint(raw, Path("/repo"), "a" * 40)

        raw = completed_record()
        tree = raw["tree"]
        assert isinstance(tree, dict) and isinstance(tree["groups"], list)
        group = tree["groups"][0]
        assert isinstance(group, dict) and isinstance(group["jobs"], list)
        group["jobs"] = [
            job
            for job in group["jobs"]
            if not (isinstance(job, dict) and job["job_id"] == "queue-cache-janitor")
        ]
        with self.assertRaises(ValueError):
            verify_dylint(raw, Path("/repo"), "a" * 40)

    def test_duplicate_successful_step_is_not_unambiguous_evidence(self) -> None:
        raw = completed_record()
        tree = raw["tree"]
        assert isinstance(tree, dict) and isinstance(tree["groups"], list)
        group = tree["groups"][0]
        assert isinstance(group, dict) and isinstance(group["jobs"], list)
        job = group["jobs"][0]
        assert isinstance(job, dict) and isinstance(job["sections"], list)
        job["sections"].append(copy.deepcopy(job["sections"][0]))
        with self.assertRaises(ValueError):
            verify_dylint(raw, Path("/repo"), "a" * 40)


def passing(env: dict[str, str]) -> None:
    del env


def failing(env: dict[str, str]) -> None:
    del env
    raise subprocess.CalledProcessError(1, ["soldr", "dylint"])


def host_steps(
    action: StepAction = passing, failing_name: str = ""
) -> tuple[HostStep, ...]:
    return tuple(
        HostStep(step.job, step.name, failing if step.name == failing_name else action)
        for step in local_dylint_gate.host_steps(Path("/repo"))
    )


def host_record(failing_name: str = "") -> dict[str, JsonValue]:
    proofs = execute_host_steps(host_steps(failing_name=failing_name), {})
    return host_proof(Path("/repo"), "a" * 40, None, proofs)


class HostDylintTests(unittest.TestCase):
    """The default lane runs dylint.yml's steps natively, not in an act container."""

    def test_host_steps_cover_every_required_workflow_step_in_order(self) -> None:
        workflow = (ROOT / SELECTION.workflow).read_text(encoding="utf-8")
        steps = local_dylint_gate.host_steps(ROOT)
        for required in REQUIRED_STEPS:
            names = [step.name for step in steps if step.job == required.job]
            self.assertEqual(list(required.names), names)
            for name in names:
                self.assertTrue(f"- name: {name}\n" in workflow, name)

    def test_workflow_runs_the_shared_step_module(self) -> None:
        """dylint.yml and the host gate run one implementation of the heavy steps."""
        workflow = (ROOT / SELECTION.workflow).read_text(encoding="utf-8")
        for step in ("fmt", "test-libraries", "workspace"):
            self.assertTrue(f"python -m ci.dylint_steps {step}" in workflow, step)

    def test_successful_host_run_proves_the_lane(self) -> None:
        verify_host_dylint(host_record(), Path("/repo"), "a" * 40)

    def test_failed_step_stops_the_run_and_cannot_prove_the_lane(self) -> None:
        proofs = execute_host_steps(
            host_steps(failing_name="Test Dylint libraries"), {}
        )
        verdicts = {proof.name: proof.conclusion for proof in proofs}
        self.assertEqual("failure", verdicts["Test Dylint libraries"])
        self.assertEqual("skipped", verdicts["Run dylint over workspace"])
        self.assertEqual("skipped", verdicts["Require successful Dylint jobs"])
        with self.assertRaises(ValueError):
            verify_host_dylint(
                host_proof(Path("/repo"), "a" * 40, None, proofs),
                Path("/repo"),
                "a" * 40,
            )

    def test_other_source_dirty_tree_or_bosn_record_cannot_prove_the_lane(self) -> None:
        changes: tuple[dict[str, JsonValue], ...] = (
            {"sha": "b" * 40},
            {"workspace": "/elsewhere"},
            {"dirty": " M crates/x.rs"},
            {"engine": "act"},
            {"inputs": {"all_targets": "false"}},
            {"workflow": ".github/workflows/ci-minimal.yml"},
        )
        for change in changes:
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_host_dylint({**host_record(), **change}, Path("/repo"), "a" * 40)

    def test_prepare_exports_the_tools_and_a_gate_owned_driver_dir(self) -> None:
        env: dict[str, str] = {"PATH": "/usr/bin"}
        with mock.patch.object(
            dylint_steps, "prepare", return_value=["/t/a", "/t/b"]
        ) as prepare:
            local_dylint_gate.prepare_host(env, Path("/repo"))
        self.assertEqual("/repo/target/dylint-gate/drivers", env["DYLINT_DRIVER_PATH"])
        self.assertEqual(f"/t/a{os.pathsep}/t/b{os.pathsep}/usr/bin", env["PATH"])
        self.assertEqual(
            "/repo/target/dylint-gate/drivers",
            prepare.call_args.args[0]["DYLINT_DRIVER_PATH"],
        )


class DylintStepTests(unittest.TestCase):
    """The shared step bodies keep the workflow's target and package selection."""

    def test_baseline_packages_are_derived_and_parse_regressions_fail(self) -> None:
        baseline = "# header\ncrates/fbuild-serial/src/a.rs\tx\ncrates/fbuild-core/src/b.rs\ty\ncrates/fbuild-core/c.rs\tz\n"
        self.assertEqual(
            ["fbuild-core", "fbuild-serial"], dylint_steps.platform_packages(baseline)
        )
        self.assertEqual([], dylint_steps.platform_packages("# only a header\n"))
        with self.assertRaises(SystemExit):
            dylint_steps.platform_packages("src/lib.rs\tx\n")

    def test_target_selection_matches_the_workflow_inputs(self) -> None:
        shipping = dylint_steps.shipping_targets(ROOT)
        self.assertIn(dylint_steps.HOST, shipping)
        self.assertEqual(
            shipping, dylint_steps.workspace_targets(True, False, [], ROOT)
        )
        self.assertEqual(
            [dylint_steps.HOST, "x86_64-pc-windows-msvc", "x86_64-apple-darwin"],
            dylint_steps.workspace_targets(False, True, ["fbuild-core"], ROOT),
        )
        self.assertEqual(
            [dylint_steps.HOST], dylint_steps.workspace_targets(False, True, [], ROOT)
        )
        self.assertEqual(
            [dylint_steps.HOST],
            dylint_steps.workspace_targets(False, False, ["x"], ROOT),
        )

    def test_cross_passes_scope_packages_and_pyo3_like_the_workflow(self) -> None:
        argv, env = dylint_steps.dylint_pass(
            "x86_64-apple-darwin", True, ["fbuild-core"]
        )
        self.assertIn("--workspace", argv)
        self.assertEqual({"PYO3_CROSS": "1", "PYO3_CROSS_PYTHON_VERSION": "3.10"}, env)
        argv, env = dylint_steps.dylint_pass(
            "x86_64-apple-darwin", False, ["fbuild-core"]
        )
        self.assertEqual(["--package", "fbuild-core"], argv[4:6])
        self.assertEqual({}, env)
        argv, env = dylint_steps.dylint_pass(dylint_steps.HOST, True, ["fbuild-core"])
        self.assertEqual(
            [
                "soldr",
                "dylint",
                "--all",
                "--",
                "--workspace",
                "--all-targets",
                "--target",
                dylint_steps.HOST,
            ],
            argv,
        )
        self.assertEqual({}, env)

    def test_lint_manifests_match_the_workflow_find(self) -> None:
        manifests = dylint_steps.lint_manifests(ROOT)
        self.assertEqual(sorted(manifests), manifests)
        self.assertTrue(manifests)
        self.assertTrue(all(len(Path(item).parts) == 3 for item in manifests))

    def test_fetch_never_shallows_a_full_clone(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            subprocess.run(["git", "init", "-q", temp], check=True)
            argv = dylint_steps.fetch_main(dict(os.environ), Path(temp))
        self.assertEqual(["git", "fetch", "--no-tags", "origin", "main"], argv)


if __name__ == "__main__":
    unittest.main()
