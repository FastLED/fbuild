"""Contract checks for `ci/apt_install.py` and every workflow's apt step.

The helper exists so that a lane's package install is (a) a no-op when the
image already carries the headers and (b) not dominated by overlayfs fsync
(#2415 proposal 3). Both halves are policy, and both are invisible when
broken: a re-inlined `apt-get` step keeps the job green while re-buying the
wall clock, and a dropped `--force-unsafe-io` only looks like a slow job. So
the unit cells pin the command vector and the short-circuit, and the sweep cell
fails on ANY `apt-get` left in a workflow.
"""

import pathlib
import subprocess
import unittest.mock

import yaml

from ci import apt_install

WORKFLOWS = pathlib.Path(__file__).resolve().parent.parent / ".github" / "workflows"


class CommandVectorTests(unittest.TestCase):
    """The install must carry the options both halves of the policy depend on."""

    def test_update_then_one_install_with_every_pinned_option(self):
        commands = apt_install.apt_commands(["libudev-dev", "pkg-config"])
        self.assertEqual(len(commands), 2)
        update, install = commands
        self.assertEqual(update[-1], "update")
        self.assertEqual(
            install[install.index("install") :],
            ["install", "--yes", "libudev-dev", "pkg-config"],
        )
        for command in commands:
            self.assertEqual(command[:3], ["sudo", "apt-get", "-o"])
            # Resilience the workflows always carried: a trickling mirror must
            # retry and must not hang the lane.
            self.assertIn("Acquire::Retries=3", command)
            self.assertIn("Acquire::http::Timeout=30", command)
            self.assertIn("Acquire::https::Timeout=30", command)
            # Container-fast pair: no recommended runtime set, no per-file
            # fsync on an ephemeral overlayfs.
            self.assertIn("APT::Install-Recommends=false", command)
            self.assertIn("Dpkg::Options::=--force-unsafe-io", command)

    def test_install_is_idempotent_so_a_rerun_does_no_work(self):
        # --yes is what makes a re-run of the step non-interactive; a
        # `--no-install-recommends`-style flag would instead be a per-call
        # spelling the helper has to keep in one place.
        install = apt_install.apt_commands(["llvm"])[1]
        self.assertIn("--yes", install)
        self.assertNotIn("--no-install-recommends", install)


class ProbeTests(unittest.TestCase):
    """`dpkg-query` decides install-vs-skip; every misread must be conservative."""

    def probe(self, returncode=0, stdout="", error=None):
        def fake_run(command, capture_output=True, text=True, check=False):
            if error is not None:
                raise error
            return subprocess.CompletedProcess(command, returncode, stdout, "")

        with unittest.mock.patch.object(apt_install.subprocess, "run", fake_run):
            return apt_install.packages_installed(["libudev-dev", "pkg-config"])

    def test_all_installed_is_true(self):
        self.assertTrue(
            self.probe(stdout="install ok installed\ninstall ok installed\n")
        )

    def test_unknown_package_status_is_false(self):
        # dpkg-query exits 1 for a name it cannot resolve.
        self.assertFalse(self.probe(returncode=1, stdout=""))

    def test_any_non_installed_status_is_false(self):
        self.assertFalse(
            self.probe(stdout="install ok installed\ndeinstall ok installed\n")
        )

    def test_a_short_answer_is_false(self):
        # dpkg-query answers with the fields it could format; a missing line
        # must not be read as "installed".
        self.assertFalse(self.probe(stdout="install ok installed\n"))

    def test_missing_dpkg_query_is_false(self):
        self.assertFalse(self.probe(error=FileNotFoundError("dpkg-query")))

    def test_no_packages_is_true(self):
        self.assertTrue(apt_install.packages_installed([]))


class InstallTests(unittest.TestCase):
    """The short-circuit is the point: an installed set must not touch apt."""

    def install(self, installed, statuses=(0, 0)):
        calls = []
        remaining = list(statuses)

        def fake_runner(command):
            calls.append(list(command))
            return remaining.pop(0)

        with unittest.mock.patch.object(
            apt_install, "packages_installed", lambda packages: installed
        ):
            status = apt_install.apt_install(["libudev-dev"], runner=fake_runner)
        return status, calls

    def test_already_installed_runs_nothing(self):
        status, calls = self.install(installed=True)
        self.assertEqual(status, 0)
        self.assertEqual(calls, [])

    def test_missing_package_runs_update_then_install(self):
        status, calls = self.install(installed=False)
        self.assertEqual(status, 0)
        self.assertEqual([call[-1] for call in calls], ["update", "libudev-dev"])

    def test_a_failed_update_stops_before_the_install(self):
        status, calls = self.install(installed=False, statuses=(1, 0))
        self.assertEqual(status, 1)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][-1], "update")


class WorkflowSweepTests(unittest.TestCase):
    """No workflow may spell out apt-get again: the helper owns the policy."""

    def workflows(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            text = path.read_text(encoding="utf-8")
            yield path, yaml.safe_load(text), text

    def test_no_workflow_invokes_apt_get(self):
        # Whole-line comments are prose: qemu-linux-runtime.yml documents the
        # deliberate absence of an apt step ("There is deliberately NO apt-get
        # step here"), which is not an invocation.
        offenders = [
            f"{path.name}:{number}"
            for path, _, text in self.workflows()
            for number, line in enumerate(text.splitlines(), 1)
            if "apt-get" in line and not line.lstrip().startswith("#")
        ]
        self.assertEqual(offenders, [], f"raw apt-get steps remain: {offenders}")

    def test_install_steps_go_through_the_helper(self):
        invocations = []
        for path, workflow, _ in self.workflows():
            for job_id, job in (workflow.get("jobs") or {}).items():
                for step in job.get("steps") or []:
                    script = step.get("run") or ""
                    if "apt_install.py" in script:
                        invocations.append((path.name, job_id, script.strip()))
        self.assertTrue(invocations, "no workflow runs ci/apt_install.py")
        for workflow_name, job_id, script in invocations:
            # A step may be a whole shell script (template_native_build.yml's
            # dsymutil probe); what matters is that every invocation line is the
            # helper itself and names a package, not a wrapped `apt-get`.
            lines = [
                line.strip()
                for line in script.splitlines()
                if "ci/apt_install.py" in line and not line.strip().startswith("#")
            ]
            for line in lines:
                self.assertTrue(
                    line.startswith("sudo python3 -P ci/apt_install.py "),
                    f"{workflow_name}:{job_id} must run the helper: {line}",
                )
                self.assertGreater(
                    len(line.split()), 3, f"{workflow_name}:{job_id} names no package"
                )

    def test_the_rendered_fbuild_bin_service_uses_it(self):
        # ci-minimal/ci-full/ci-test/nightly-platforms render this block from
        # ci/render_workflows.py, so a template regression would silently
        # reintroduce the two apt-get calls in four workflows at once.
        for name in (
            "ci-minimal.yml",
            "ci-full.yml",
            "ci-test.yml",
            "nightly-platforms.yml",
        ):
            job = yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))
            steps = job["jobs"]["fbuild_bin"]["steps"]
            runs = [step.get("run") or "" for step in steps]
            self.assertIn(
                "sudo python3 -P ci/apt_install.py libudev-dev pkg-config",
                runs,
                f"{name}:fbuild_bin must install through ci/apt_install.py",
            )


if __name__ == "__main__":
    unittest.main()
