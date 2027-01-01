"""macOS and Windows run nightly and at release only (GEN-047, GEN-050).

The checks execute the generated coverage script per event type, and hold the
nightly to: both native suites, plus an issue when either did not succeed.
"""

import os
import pathlib
import subprocess
import tempfile
import unittest

import yaml

from ci import report_native_nightly

WORKFLOWS = pathlib.Path(__file__).resolve().parent.parent / ".github" / "workflows"
NATIVE = ("windows", "macos")


def load(name):
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def coverage(event, native, **override):
    step = load("ci-full.yml")["jobs"]["coverage"]["steps"][0]
    env = dict.fromkeys(step["env"], "success")
    env.update(EVENT_NAME=event, LABEL_PRESENT="true", WINDOWS=native, MACOS=native)
    env.update(override)
    with tempfile.TemporaryDirectory() as tmp:
        env["GITHUB_OUTPUT"] = os.path.join(tmp, "output")
        env["PATH"] = os.environ["PATH"]
        return subprocess.run(
            ["bash", "-eo", "pipefail", "-c", step["run"]], env=env, check=False
        ).returncode


class NativeRunnerTests(unittest.TestCase):
    def test_full_tier_never_selects_native_runners_on_a_pull_request(self):
        jobs = load("ci-full.yml")["jobs"]
        for name in NATIVE:
            self.assertEqual("github.event_name != 'pull_request'", jobs[name]["if"])

    def test_pull_request_coverage_expects_native_jobs_to_be_skipped(self):
        self.assertEqual(0, coverage("pull_request", "skipped"))
        for result in ("success", "failure", "cancelled", ""):
            with self.subTest(result=result):
                self.assertNotEqual(0, coverage("pull_request", result))
        self.assertNotEqual(0, coverage("pull_request", "skipped", LINUX="skipped"))

    def test_release_and_manual_coverage_requires_native_success(self):
        # release-auto.yml reaches ci-full through workflow_call on a dispatch.
        self.assertEqual(0, coverage("workflow_dispatch", "success"))
        for result in ("skipped", "failure", "cancelled", ""):
            for job in ("WINDOWS", "MACOS"):
                with self.subTest(job=job, result=result):
                    override = {job: result}
                    self.assertNotEqual(
                        0, coverage("workflow_dispatch", "success", **override)
                    )

    def test_nightly_runs_native_suites_and_not_on_push(self):
        workflow = load("nightly-platforms.yml")
        self.assertIn("schedule", workflow[True])
        jobs = workflow["jobs"]
        for name, called in zip(NATIVE, ("check-windows.yml", "check-macos.yml")):
            self.assertEqual(f"./.github/workflows/{called}", jobs[name]["uses"])
            self.assertEqual("github.event_name != 'push'", jobs[name]["if"])
            self.assertEqual("${{ github.sha }}", jobs[name]["with"]["ref"])
            self.assertNotIn("needs", jobs[name])
        report = jobs["native-report"]
        self.assertEqual([*NATIVE, "cross-lint"], report["needs"])
        self.assertEqual("always() && github.event_name != 'push'", report["if"])
        self.assertEqual("write", report["permissions"]["issues"])


    def test_nightly_lints_every_target_and_reports_a_failure(self):
        jobs = load("nightly-platforms.yml")["jobs"]
        lint = jobs["cross-lint"]
        self.assertEqual("./.github/workflows/dylint.yml", lint["uses"])
        self.assertEqual("github.event_name != 'push'", lint["if"])
        self.assertIs(True, lint["with"]["all_targets"])
        self.assertIn(
            "cross-lint=${{ needs.cross-lint.result }}",
            jobs["native-report"]["steps"][-1]["env"]["RESULTS"],
        )
        inputs = load("dylint.yml")[True]["workflow_call"]["inputs"]
        self.assertEqual("boolean", inputs["all_targets"]["type"])


class ReportTests(unittest.TestCase):
    def run_report(self, results, existing):
        calls = []

        def gh(*args):
            calls.append(args)
            return existing if args[:2] == ("issue", "list") else ""

        parsed = {
            name: report_native_nightly.parse_outcome(value)
            for name, value in results.items()
        }
        code = report_native_nightly.report(parsed, "https://run", gh)
        return code, calls

    def test_success_files_nothing(self):
        code, calls = self.run_report({"windows": "success", "macos": "success"}, "")
        self.assertEqual((0, []), (code, calls))

    def test_anything_else_opens_an_issue(self):
        for result in ("failure", "cancelled", "skipped", ""):
            with self.subTest(result=result):
                code, calls = self.run_report(
                    {"windows": "success", "macos": result}, "[]"
                )
                self.assertEqual(1, code)
                self.assertEqual(("issue", "create"), calls[-1][:2])

    def test_open_issue_is_commented_on(self):
        _, calls = self.run_report(
            {"windows": "failure", "macos": "success"},
            '[{"number": 7, "title": "%s"}]' % report_native_nightly.TITLE,
        )
        self.assertEqual(("issue", "comment", "7"), calls[-1][:3])


class BoardReportTests(unittest.TestCase):
    """A board dispatched on main is watched by nobody: it must file itself."""

    def test_every_board_workflow_reports_its_failure_with_the_built_commit(self):
        files = sorted(WORKFLOWS.glob("build-*.yml"))
        boards = [f for f in files if "template_build.yml" in f.read_text("utf-8")]
        self.assertGreater(len(boards), 50)
        titles = set()
        for path in boards:
            with self.subTest(workflow=path.name):
                jobs = load(path.name)["jobs"]
                report = jobs["report"]
                self.assertEqual("build", report["needs"])
                for clause in (
                    "always()",
                    "github.event_name == 'workflow_dispatch'",
                    "github.ref == 'refs/heads/main'",
                    "needs.build.result != 'success'",
                ):
                    self.assertIn(clause, report["if"])
                self.assertEqual("write", report["permissions"]["issues"])
                env = report["steps"][-1]["env"]
                self.assertEqual(
                    "${{ inputs.checkout_ref || github.sha }}", env["COMMIT"]
                )
                titles.add(env["REPORT_TITLE"])
        self.assertEqual(len(boards), len(titles), "one issue per board")

    def test_dispatcher_reports_boards_it_never_started(self):
        report = load("nightly-platforms.yml")["jobs"]["dispatch-report"]
        self.assertEqual(["plan", "fbuild_bin", "dispatch"], report["needs"])
        self.assertIn("needs.dispatch.result != 'success'", report["if"])
        self.assertNotIn("github.event_name", report["if"])

    def test_issue_names_the_board_and_the_commit(self):
        calls = []

        def gh(*args):
            calls.append(args)
            return "[]"

        results = report_native_nightly.parse_results("build=failure")
        code = report_native_nightly.report(
            results, "https://run", gh, title="Board build failed", commit="abc"
        )
        self.assertEqual(1, code)
        create = calls[-1]
        self.assertEqual("Board build failed", create[create.index("--title") + 1])
        self.assertIn("Commit: abc", create[create.index("--body") + 1])


if __name__ == "__main__":
    unittest.main()
