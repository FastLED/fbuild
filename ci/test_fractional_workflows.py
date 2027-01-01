"""Contract checks for the generated fractional CI entry points."""

import fnmatch
import os
import pathlib
import re
import shlex
import subprocess
import sys
import tempfile
import unittest

import tomllib
import yaml

from ci import check_rust_toolchain_pins, render_workflows
from ci.test_setup_soldr_cache_keys import SETUP_WRAPPER, is_setup_soldr_step

# select_boards.py imports its siblings as top-level modules (`cd ci &&
# python select_boards.py`), so give it the same import root the CI does.
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import select_boards  # noqa: E402

LEVELS = {"none": 0, "read": 1, "write": 2}


def _capable(grant, requested):
    return all(
        LEVELS[level] <= LEVELS[grant.get(scope, "none")]
        for scope, level in requested.items()
    )


def _callee_name(workflows, job):
    name = (job.get("uses") or "").rsplit("/", 1)[-1]
    return name if name in workflows else ""


def _caller_grant(workflow, job):
    return job.get("permissions") or workflow.get("permissions") or {}


def called_workflow_failures(workflows):
    """Permission requests a called workflow makes beyond what its caller grants.

    GitHub enforces this at run startup, so an over-request fails the whole run
    before any job starts: dylint.yml's merge-queue cache janitor asked for
    `actions: write` behind callers granting only `contents: read`, which made
    every release-auto dispatch die with an unexplained `startup_failure`
    (40425964410).
    """
    failures = []

    def visit(name, grant, seen):
        workflow = workflows[name]
        declared = workflow.get("permissions") or {}
        if declared and not _capable(grant, declared):
            failures.append(f"{name} requests {declared}; caller grants {grant}")
        if name in seen:
            return
        for job_name, job in (workflow.get("jobs") or {}).items():
            requested = job.get("permissions") or {}
            if requested and not _capable(grant, requested):
                failures.append(
                    f"{name}:{job_name} requests {requested}; caller grants {grant}"
                )
            nested = _callee_name(workflows, job)
            if nested:
                visit(nested, requested or declared or grant, seen | {name})

    for name, workflow in workflows.items():
        for job in (workflow.get("jobs") or {}).values():
            callee = _callee_name(workflows, job)
            grant = _caller_grant(workflow, job)
            if callee and grant:
                visit(callee, grant, {name})
    return failures


WRAPPER = "uv run --no-project python ci/test_cache_status.py -- "
# The runners the wrapper accepts: `cargo test` (libtest + doctests) and
# `cargo nextest` (#2411). A step must never call either raw (#2178).
TEST_COMMANDS = ("soldr cargo test", "soldr cargo nextest")


def _glob_covers(glob: str, path: str) -> bool:
    """Whether a GitHub Actions `paths:` glob covers a repo-relative path."""
    if glob.endswith("/**"):
        # `dir/**` matches everything under dir, at any depth.
        return path.startswith(glob[:-2])
    if "*" not in glob:
        return path == glob
    return fnmatch.fnmatch(path, glob)


# The tests check-ubuntu.yml names because nextest skips `#[ignore]` ones.
TARGETED_LIB_FILTERS = (
    "optional_framework_archive_preserves_only_referenced_initializers",
    "optional_library_rescans_earlier_dependency_archive",
    "library_assembly",
    "archive_policy_tests",
    "disabling_library_archives_preserves_core_isr_extraction",
    "incremental_policy_toggles_relink_same_elf_through_production_fast_path",
    "large_archive_handles_windows_command_limit_and_quoted_paths",
)


class FractionalWorkflowTests(unittest.TestCase):
    def test_windows_checks_real_modern_esptool_source_install(self):
        job = self.load("check-windows.yml")["jobs"]["check"]
        smoke = next(
            step for step in job["steps"] if step.get("id") == "modern-esptool"
        )
        self.assertEqual("windows-latest", job["runs-on"])
        self.assertEqual("pwsh", smoke["shell"])
        self.assertNotIn("if", smoke)
        self.assertFalse(smoke.get("continue-on-error", False))
        script = smoke["run"]
        for contract in (
            "$env:RUNNER_TEMP",
            "[guid]::NewGuid()",
            "$env:FBUILD_CACHE_DIR",
            'SetEnvironmentVariable("FBUILD_ESPTOOL_PATH", $null, "Process")',
            "https://github.com/pioarduino/platform-espressif32/releases/download/55.03.35/platform-espressif32.zip",
            "board = esp32-c6-devkitc-1",
            "framework = arduino",
            "& $env:FBUILD_CLI install",
            "--check --json",
            "$LASTEXITCODE -ne 0",
            "ConvertFrom-Json",
            'name -eq "tool-esptoolpy"',
            'version -ne "5.1.0"',
            'status -ne "fetched"',
            'status -ne "present"',
            "https://github.com/pioarduino/esptool/releases/download/v5.1.0/esptool.zip",
            "Test-Path -LiteralPath $coldTool.install_path -PathType Leaf",
            "$warmTool.install_path -ne $coldTool.install_path",
        ):
            self.assertIn(contract, script)
        self.assertEqual(2, script.count("& $env:FBUILD_CLI install"))
        self.assertEqual(2, script.count("$LASTEXITCODE -ne 0"))

    def test_macos_lipo_places_input_before_variadic_architectures(self):
        job = self.load("release-auto.yml")["jobs"]["macos-release-smoke"]
        script = next(
            step["run"] for step in job["steps"] if "lipo " in step.get("run", "")
        )
        commands = [
            shlex.split(line)
            for line in script.splitlines()
            if line.strip().startswith("lipo ")
        ]
        self.assertEqual(2, len(commands))
        self.assertEqual(
            {"$extension", ".wheel-smoke/bin/fbuild"},
            {command[1] for command in commands},
        )
        for command in commands:
            # Apple's -verify_arch consumes every remaining argument as an
            # architecture; putting the input last makes its path an arch.
            self.assertEqual(["-verify_arch", "$EXPECTED_ARCH"], command[2:])

    def test_windows_checks_real_legacy_esptool_install(self):
        job = self.load("check-windows.yml")["jobs"]["check"]
        self.assertEqual("windows-latest", job["runs-on"])
        steps = job["steps"]
        smoke = next(step for step in steps if step.get("id") == "legacy-esptool")
        self.assertEqual("pwsh", smoke["shell"])
        self.assertNotIn("if", smoke)
        self.assertFalse(smoke.get("continue-on-error", False))
        self.assertTrue(
            any(
                "astral-sh/setup-uv@" in step.get("uses", "")
                for step in steps[: steps.index(smoke)]
            )
        )
        script = smoke["run"]
        for contract in (
            "$env:RUNNER_TEMP",
            "[guid]::NewGuid()",
            "$env:FBUILD_CACHE_DIR",
            'SetEnvironmentVariable("FBUILD_ESPTOOL_PATH", $null, "Process")',
            "platform = espressif32@4.4.0",
            "board = esp32dev",
            "framework = arduino",
            "& $env:FBUILD_CLI install",
            "--check --json",
            "$LASTEXITCODE -ne 0",
            "ConvertFrom-Json",
            'name -eq "tool-esptoolpy"',
            'version -ne "1.30300.0"',
            'status -ne "fetched"',
            'status -ne "present"',
            "Test-Path -LiteralPath $coldTool.install_path -PathType Leaf",
            "$warmTool.install_path -ne $coldTool.install_path",
        ):
            self.assertIn(contract, script)
        self.assertEqual(2, script.count("& $env:FBUILD_CLI install"))
        self.assertNotIn("continue-on-error", script)
        self.assertNotRegex(script, r"(?im)^\s*&?\s*esptool(?:\.py|\.exe)?\s")

    def test_macos_wheels_use_matching_native_artifacts(self):
        from ci import publish

        cases = (
            ("x86_64-apple-darwin", "macosx_10_12_x86_64"),
            ("aarch64-apple-darwin", "macosx_11_0_arm64"),
        )
        for target, tag in cases:
            with self.subTest(target=target):
                artifact = f"binaries-{target}"
                self.assertIn(artifact, publish.ARTIFACT_MAP)
                subdir = publish.ARTIFACT_MAP[artifact]
                self.assertEqual([tag], publish.PLATFORMS[subdir])

    def test_pr_verifier_is_advisory_without_gating_dispatch(self):
        config = tomllib.loads(
            (render_workflows.WORKFLOWS_DIR.parents[1] / "local-gate.toml").read_text()
        )
        self.assertEqual("shadow", config["gate"]["mode"])
        verify_job = self.load("ci-minimal.yml")["jobs"]["verify"]
        self.assertEqual(
            "${{ steps.verify.outputs.skip_dylint }}",
            verify_job["outputs"]["skip_dylint"],
        )
        steps = verify_job["steps"]
        verifier = next(
            step for step in steps if "local-gate verify" in step.get("run", "")
        )
        self.assertNotIn("if", verifier)
        contract = tomllib.loads((render_workflows.REPO / "ci.toml").read_text())
        self.assertEqual(
            "git+https://github.com/" + contract["linter"],
            verifier["env"]["CI_LINT_SOURCE"],
        )
        self.assertEqual("${{ github.event_name }}", verifier["env"]["GATE_EVENT"])
        self.assertIn("--trust --github-output", verifier["run"])
        # Non-PR / non-merge_group events emit skip_dylint=false without failing.
        with tempfile.NamedTemporaryFile() as out, tempfile.TemporaryFile() as stream:
            result = subprocess.run(
                ["bash", "-e", "-c", verifier["run"]],
                env={
                    **os.environ,
                    "GATE_EVENT": "workflow_dispatch",
                    "CI_LINT_SOURCE": verifier["env"]["CI_LINT_SOURCE"],
                    "GITHUB_OUTPUT": out.name,
                },
                stdout=stream,
                stderr=stream,
            )
            self.assertEqual(0, result.returncode)
            self.assertIn("skip_dylint=false", out.read().decode())

    def test_ubuntu_build_cache_writers_receive_final_job_status(self):
        jobs = self.load("check-ubuntu.yml")["jobs"]
        for job_id in ("check", "python-facade-tests"):
            steps = [
                step for step in jobs[job_id]["steps"] if is_setup_soldr_step(step)
            ]
            self.assertEqual(1, len(steps))
            self.assertEqual("${{ job.status }}", steps[0]["with"].get("job-status"))
            self.assertEqual(
                "${{ job.status == 'failure' && steps.tests.outputs.assertion_failure_only == 'true' }}",
                steps[0]["with"].get("save-on-failure"),
            )
        setup = next(
            step for step in jobs["check"]["steps"] if is_setup_soldr_step(step)
        )
        self.assertEqual("check-ubuntu-py312-v1", setup["with"]["cache-key-suffix"])

    def test_ubuntu_debug_test_jobs_cook_dev_profile_while_glibc_floor_uses_release(
        self,
    ):
        """setup-soldr defaults prebuild-deps-flags to --release (#2395).

        check and python-facade-tests run `soldr cargo test` in the dev
        profile, so they must explicitly clear prebuild-deps-flags (`""`) for
        soldr-cook to match; glibc-floor runs `soldr build --release` and
        keeps the default.
        """
        jobs = self.load("check-ubuntu.yml")["jobs"]
        for job_id in ("check", "python-facade-tests"):
            steps = [
                step for step in jobs[job_id]["steps"] if is_setup_soldr_step(step)
            ]
            self.assertEqual(1, len(steps))
            self.assertEqual(
                "",
                steps[0]["with"].get("prebuild-deps-flags"),
                f'check-ubuntu.yml:{job_id} must set prebuild-deps-flags: ""',
            )
        glibc_steps = [
            step for step in jobs["glibc-floor"]["steps"] if is_setup_soldr_step(step)
        ]
        self.assertEqual(1, len(glibc_steps))
        self.assertNotIn("prebuild-deps-flags", glibc_steps[0]["with"])

    def test_python_facade_tests_exports_pyo3_before_setup_soldr(self):
        """Export PYO3_PYTHON/PYTHONHOME before soldr cook runs (#2397).

        If Setup soldr runs before Python 3.10 is installed and exported,
        soldr cook compiles pyo3 crates without PYO3_PYTHON and every test
        invocation misses the cooked cache.
        """
        steps = self.load("check-ubuntu.yml")["jobs"]["python-facade-tests"]["steps"]
        pyo3_indices = [
            idx
            for idx, step in enumerate(steps)
            if "uv python install 3.10" in step.get("run", "")
            and "PYO3_PYTHON=" in step.get("run", "")
            and "PYTHONHOME=" in step.get("run", "")
        ]
        setup_soldr_indices = [
            idx for idx, step in enumerate(steps) if is_setup_soldr_step(step)
        ]
        self.assertEqual(1, len(pyo3_indices))
        self.assertEqual(1, len(setup_soldr_indices))
        self.assertLess(
            pyo3_indices[0],
            setup_soldr_indices[0],
            "python-facade-tests must export PYO3_PYTHON/PYTHONHOME before Setup soldr",
        )

    def test_python_facade_tests_timeout_allows_cold_cache_build(self):
        """Cold soldr-cook builds need headroom so build-cache can save (#2397).

        python-facade-tests previously hit 20m during cold cook and cancelled
        before saving cache; check previously hit 45m on cold cook (20-28m
        cook + 14-16m workspace tests + ~10m native-GCC steps = 45-54m).
        """
        jobs = self.load("check-ubuntu.yml")["jobs"]
        self.assertGreaterEqual(jobs["python-facade-tests"]["timeout-minutes"], 45)
        self.assertGreaterEqual(jobs["check"]["timeout-minutes"], 60)

    def test_heavy_ubuntu_pr_jobs_cancel_the_run_on_failure(self):
        """A red PR releases its runners instead of finishing the run (#2413).

        `check` and `python-facade-tests` are the proofs of the Ubuntu lane.
        A job that `needs` them starts only once every dependency has finished,
        which is too late to cancel anything -- so the cancel is the LAST STEP
        of the failing job itself (kernal-api ci.yml precedent). Pull requests
        only: on `push`/`merge_group` a cancelled run would erase the record of
        which job failed.
        """
        jobs = self.load("check-ubuntu.yml")["jobs"]
        for job_id in ("check", "python-facade-tests"):
            with self.subTest(job=job_id):
                steps = jobs[job_id]["steps"]
                cancel = steps[-1]
                self.assertEqual("Cancel the run (this job failed)", cancel["name"])
                self.assertIn("gh run cancel ${{ github.run_id }}", cancel["run"])
                self.assertIn("failure()", cancel["if"])
                self.assertIn("!cancelled()", cancel["if"])
                self.assertIn("github.event_name == 'pull_request'", cancel["if"])
                self.assertEqual("${{ github.token }}", cancel["env"]["GH_TOKEN"])
                self.assertEqual("${{ github.repository }}", cancel["env"]["GH_REPO"])
                # `gh run cancel` is an `actions: write` call. The repository's
                # default workflow grant is write, so an explicit job-level
                # `permissions:` block must not narrow it away silently.
                permissions = jobs[job_id].get("permissions") or {}
                if permissions:
                    self.assertEqual("write", permissions.get("actions"))

    def test_dylint_job_cancels_the_run_on_pr_failure(self):
        """A red PR releases its dylint runner instead of finishing the run (#2413).

        `dylint` is the last build-cheap gate of the PR lane: `linux` and
        `ci-summary` wait for it, so nothing downstream can cancel anything in
        time -- the cancel must be the LAST STEP of the failing job itself
        (kernal-api ci.yml precedent). Pull requests only: on `push`/
        `merge_group` a cancelled run would erase the record of which job
        failed. `gh run cancel` is an `actions: write` call and dylint.yml
        narrows the workflow token to `contents: read`, so the job re-grants it
        explicitly -- the same pattern as its `queue-cache-janitor`.
        """
        job = self.load("dylint.yml")["jobs"]["dylint"]
        cancel = job["steps"][-1]
        self.assertEqual("Cancel the run (this job failed)", cancel["name"])
        self.assertIn("gh run cancel ${{ github.run_id }}", cancel["run"])
        self.assertIn("failure()", cancel["if"])
        self.assertIn("!cancelled()", cancel["if"])
        self.assertIn("github.event_name == 'pull_request'", cancel["if"])
        self.assertEqual("${{ github.token }}", cancel["env"]["GH_TOKEN"])
        self.assertEqual("${{ github.repository }}", cancel["env"]["GH_REPO"])
        permissions = job.get("permissions") or {}
        self.assertEqual("read", permissions.get("contents"))
        self.assertEqual("write", permissions.get("actions"))

    def test_ubuntu_setup_uv_steps_do_not_pass_unsupported_python_version(self):
        """astral-sh/setup-uv@v3 rejects python-version with schema warnings (#2397)."""
        jobs = self.load("check-ubuntu.yml")["jobs"]
        uv_steps = [
            (job_id, step)
            for job_id, job in jobs.items()
            for step in job.get("steps", [])
            if step.get("uses", "").startswith("astral-sh/setup-uv@")
        ]
        self.assertGreaterEqual(len(uv_steps), 3)
        for job_id, step in uv_steps:
            with self.subTest(job=job_id, step=step.get("name")):
                self.assertNotIn("python-version", step.get("with") or {})

    def test_dylint_job_cooks_dev_profile_dependencies(self):
        """dylint.yml's lint job runs in the dev profile (#2398).

        `soldr dylint prepare`, `soldr cargo test` and `soldr lint rust` all
        use the dev profile, but setup-soldr defaults `prebuild-deps-flags` to
        `--release` (#2395). Without an explicit clear, the soldr-cook layer is
        cooked for a profile this job never uses, wasting the pool's cache
        budget on a merge-queue critical path.
        """
        jobs = self.load("dylint.yml")["jobs"]
        setups = {}
        for job_id in ("dylint", "pool"):
            steps = [
                step for step in jobs[job_id]["steps"] if is_setup_soldr_step(step)
            ]
            if steps:
                setups[job_id] = steps
        self.assertIn("dylint", setups, "dylint.yml:dylint must run setup-soldr")
        for job_id, steps in setups.items():
            self.assertEqual(1, len(steps))
            self.assertEqual(
                "",
                steps[0]["with"].get("prebuild-deps-flags"),
                f'dylint.yml:{job_id} must set prebuild-deps-flags: ""',
            )

    def test_every_ubuntu_cargo_test_step_runs_through_the_daemon_retry_wrapper(self):
        """A targeted `--ignored` step compiles too, so it needs the retry (#2178).

        Both #2197 merge-queue deaths landed in "Test library assembly and
        archive policies with native GCC", which called `soldr` raw: the
        job-level FBUILD_CI_DAEMON_DEATH_RETRY=1 was armed and never consumed,
        because only the "Test" step was wrapped. A raw `soldr cargo test`
        anywhere in this workflow is that defect regrowing.
        """

        jobs = self.load("check-ubuntu.yml")["jobs"]
        raw, wrapped = [], []
        for job_id, job in jobs.items():
            for step in job.get("steps", []):
                for line in step.get("run", "").splitlines():
                    command = line.strip()
                    if command.startswith(TEST_COMMANDS):
                        raw.append(f"{job_id} / {step.get('name')}: {command}")
                    elif command.startswith(WRAPPER) and any(
                        f" {prefix} " in command for prefix in TEST_COMMANDS
                    ):
                        wrapped.append(command)
        self.assertEqual([], raw)
        # Deleting a targeted step must not satisfy the check above.
        self.assertTrue(
            any("--include-ignored" in command for command in wrapped), wrapped
        )
        self.assertTrue(
            any("--workspace --test it" in command for command in wrapped), wrapped
        )
        # Dropping a targeted test filter must not pass either.
        words = {word for command in wrapped for word in command.split()}
        self.assertLessEqual(set(TARGETED_LIB_FILTERS), words)
        # The workspace sweep itself must be the nextest runner (#2411); a
        # doctest-only step proves `cargo test` still reaches the wrapper but
        # not that the sweep moved.
        self.assertTrue(
            any(
                command.rsplit(" -- ", 1)[-1] == "soldr cargo nextest run --workspace"
                for command in wrapped
            ),
            wrapped,
        )

    def test_ubuntu_targeted_lib_tests_share_one_cargo_invocation(self):
        """Each `cargo test --workspace --lib` relinks about ten crates (~28 s).

        Seven invocations cost about 200 s for a few seconds of tests; libtest
        takes several filters at once and runs a test matching any of them.
        """
        jobs = self.load("check-ubuntu.yml")["jobs"]
        lib_runs = [
            line.strip()
            for step in jobs["check"]["steps"]
            for line in step.get("run", "").splitlines()
            if "soldr cargo test --workspace --lib " in line
        ]
        self.assertEqual(1, len(lib_runs), lib_runs)
        self.assertIn(" --include-ignored ", lib_runs[0])

    def _assert_follow_up_tests_reuse_workspace_graph(
        self, jobs: dict, *, min_follow_ups: int
    ) -> None:
        """Assert that any job sweeping `--workspace` keeps all `cargo test` steps on it.

        `soldr cargo nextest run --workspace` IS the sweep since #2411: nextest
        builds its binaries with `cargo test --no-run`, so feature unification
        across the selected packages is identical.
        """
        sweeps = ("soldr cargo test --workspace", "soldr cargo nextest run --workspace")
        feature_flags = ("--features", "--no-default-features", "--all-features")
        swept_jobs: list[str] = []
        follow_ups: list[str] = []
        for job_id, job in jobs.items():
            commands: list[tuple[str, str]] = []
            for step in job.get("steps", []):
                for line in step.get("run", "").splitlines():
                    command = line.strip()
                    if command.startswith(WRAPPER):
                        command = command[len(WRAPPER) :]
                    if command.startswith(TEST_COMMANDS):
                        commands.append((str(step.get("name", "")), command))
            if not any(cmd in sweeps for _, cmd in commands):
                continue
            swept_jobs.append(job_id)
            workspace_seen = False
            for step_name, command in commands:
                subject = f"{job_id} / {step_name}: {command}"
                if command in sweeps:
                    workspace_seen = True
                    continue
                self.assertTrue(
                    workspace_seen,
                    f"targeted test before workspace sweep breaks graph reuse: {subject}",
                )
                self.assertNotIn(" -p ", f" {command} ", subject)
                self.assertNotIn(" --package ", f" {command} ", subject)
                self.assertTrue(
                    command.startswith("soldr cargo test --workspace "), subject
                )
                cargo_args = command.split(" -- ", 1)[0]
                for flag in feature_flags:
                    self.assertNotIn(
                        flag,
                        cargo_args,
                        f"follow-up step changes Cargo feature flags ({flag}): {subject}",
                    )
                follow_ups.append(subject)
        self.assertIn("check", swept_jobs, "no `soldr cargo test --workspace` step")
        self.assertGreaterEqual(len(follow_ups), min_follow_ups, follow_ups)

    def test_ubuntu_follow_up_tests_reuse_the_workspace_graph(self):
        """A follow-up `--ignored` step must not switch to `-p <crate>` or alter features.

        Cargo unifies features across the SELECTED packages, so a `-p <crate>`
        step after `soldr cargo test --workspace` re-resolves the feature graph
        and recompiles `serde_core`, `serde_json`, `tempfile`, `icu_*`, `url`,
        `serialport` and `bincode` for that one package (FastLED/fbuild#2409).
        """
        self._assert_follow_up_tests_reuse_workspace_graph(
            # The doctests, the one targeted lib call and the linker test.
            self.load("check-ubuntu.yml")["jobs"],
            min_follow_ups=3,
        )

    def test_windows_follow_up_tests_and_probes_reuse_workspace_and_single_build(self):
        """check-windows.yml reuses the workspace graph and builds CLI/daemon once (#2487)."""
        jobs = self.load("check-windows.yml")["jobs"]
        self._assert_follow_up_tests_reuse_workspace_graph(jobs, min_follow_ups=5)

        steps = jobs["check"]["steps"]
        cargo_runs = [
            step.get("name") for step in steps if "cargo run" in step.get("run", "")
        ]
        self.assertEqual([], cargo_runs, f"unexpected cargo run steps: {cargo_runs}")

        build_indices = [
            i
            for i, step in enumerate(steps)
            if "soldr cargo build -p fbuild-cli -p fbuild-daemon --bins"
            in step.get("run", "")
        ]
        self.assertEqual(
            1, len(build_indices), f"expected 1 bin build step: {build_indices}"
        )
        build_idx = build_indices[0]
        for consumer_name in (
            "Install and recheck legacy ESP32 source tools",
            "Install and recheck ESP32-C6 source tools",
            "Windows long-path repair and fallback smoke",
        ):
            consumer_idx = next(
                i for i, step in enumerate(steps) if step.get("name") == consumer_name
            )
            self.assertLess(build_idx, consumer_idx, consumer_name)
            self.assertIn(
                "$env:FBUILD_CLI",
                steps[consumer_idx].get("run", ""),
                consumer_name,
            )

    def test_windows_and_macos_check_lanes_sweep_with_nextest(self):
        """The Windows/macOS `check` jobs must sweep with nextest (#2504).

        #2411 scoped the runner swap to check-ubuntu.yml:check, so these two
        lanes kept `soldr cargo test --workspace` and libtest's shared thread
        pool. A swap is incomplete without the doctest half: `cargo test` runs
        doc examples and nextest never does, so each lane needs its own
        `soldr cargo test --workspace --doc` step. The `#[ignore]` hardware
        steps stay on `cargo test` -- they are not silently converted.
        """
        for workflow, job_id in (
            ("check-windows.yml", "check"),
            ("check-macos.yml", "test"),
        ):
            with self.subTest(workflow=workflow):
                self._assert_nextest_sweep_lane(
                    self.load(workflow)["jobs"][job_id], workflow
                )

    def _assert_nextest_sweep_lane(self, job: dict, workflow: str) -> None:
        sweep = "soldr cargo nextest run --workspace"
        doctest = "soldr cargo test --workspace --doc"
        commands: list[tuple[str, str]] = []
        for step in job.get("steps", []):
            for line in step.get("run", "").splitlines():
                command = line.strip()
                if command.startswith(WRAPPER):
                    command = command[len(WRAPPER) :]
                if command.startswith(TEST_COMMANDS):
                    commands.append((str(step.get("name", "")), command))
        sweeps = [name for name, command in commands if command == sweep]
        self.assertEqual(
            1, len(sweeps), f"{workflow}: expected one `{sweep}`: {commands}"
        )
        # soldr measures test admission from CPU + memory headroom; an inherited
        # job environment can pin all three knobs and defeat the measurement.
        sweep_step = next(step for step in job["steps"] if sweep in step.get("run", ""))
        self.assertIn(
            "unset CARGO_BUILD_JOBS SOLDR_JOBS NEXTEST_TEST_THREADS",
            sweep_step["run"].splitlines(),
            workflow,
        )
        # libtest must not also run the whole workspace: that is the sweep the
        # swap exists to remove (and it doubles the wall clock).
        legacy = [
            name
            for name, command in commands
            if command == "soldr cargo test --workspace"
        ]
        self.assertEqual(
            [], legacy, f"{workflow}: libtest workspace sweep kept: {legacy}"
        )
        doctests = [name for name, command in commands if command == doctest]
        self.assertEqual(1, len(doctests), f"{workflow}: expected one `{doctest}`")
        ignored = [command for _, command in commands if "--ignored" in command]
        # The `#[ignore]` hardware steps are the reason the swap is scoped: they
        # are not silently converted, so they must still be libtest commands.
        self.assertEqual(
            [], [command for command in ignored if "nextest" in command], workflow
        )
        if workflow == "check-windows.yml":
            self.assertGreaterEqual(
                len(ignored), 5, f"{workflow}: hardware steps disappeared: {commands}"
            )

    def test_workspace_graph_guard_rejects_package_and_feature_drift(self):
        """Negative fixtures: guard catches `-p <crate>` AND `--workspace` feature-flag drift."""
        for bad_cmd in (
            "soldr cargo test -p fbuild-build --test it samd_acceptance:: -- --ignored",
            "soldr cargo test --workspace --features extra --test it samd_acceptance:: -- --ignored",
            "soldr cargo test --workspace --no-default-features --test it samd_acceptance:: -- --ignored",
            "soldr cargo test --workspace --all-features --test it samd_acceptance:: -- --ignored",
        ):
            fake_jobs = {
                "check": {
                    "steps": [
                        {"name": "Test", "run": "soldr cargo test --workspace"},
                        {"name": "Follow-up", "run": bad_cmd},
                    ]
                }
            }
            with self.subTest(bad_cmd=bad_cmd):
                with self.assertRaises(AssertionError):
                    self._assert_follow_up_tests_reuse_workspace_graph(
                        fake_jobs, min_follow_ups=1
                    )

    def test_local_gate_keeps_required_ubuntu_commands_and_shadow_verification(self):
        minimal = self.load("ci-minimal.yml")["jobs"]
        verifier = minimal["verify"]
        self.assertTrue(
            any(
                "local-gate verify" in step.get("run", "") for step in verifier["steps"]
            )
        )
        for job_id in ("linux", "board_plan", "test", "full", "reuse_decision"):
            self.assertNotIn("verify", minimal[job_id].get("needs", []))
        jobs = self.load("check-ubuntu.yml")["jobs"]
        # Consolidated Rust lint (fmt + Clippy + Dylint) lives in dylint.yml
        # via `soldr lint`; check-ubuntu.yml and check-windows.yml run tests only.
        dylint = self.load("dylint.yml")["jobs"]["dylint"]
        soldr_lint = [
            step for step in dylint["steps"] if "soldr lint rust" in step.get("run", "")
        ]
        self.assertEqual(1, len(soldr_lint))
        self.assertNotIn("if", soldr_lint[0])
        self.assertFalse(
            any("clippy" in step.get("run", "") for step in jobs["check"]["steps"])
        )
        windows_steps = self.load("check-windows.yml")["jobs"]["check"]["steps"]
        self.assertFalse(any("clippy" in step.get("run", "") for step in windows_steps))
        self.assertFalse(
            any("soldr lint" in step.get("run", "") for step in windows_steps)
        )
        for job_id, command in (
            ("check", "soldr cargo nextest run --workspace"),
            (
                "python-facade-tests",
                "soldr cargo test -p fbuild-python --test python_facades -- --ignored",
            ),
        ):
            allowed = {
                command,
                "uv run --no-project python ci/test_cache_status.py -- " + command,
            }
            steps = [
                step
                for step in jobs[job_id]["steps"]
                if step.get("run", "").strip().splitlines()[-1:]
                and step["run"].strip().splitlines()[-1] in allowed
            ]
            self.assertEqual(1, len(steps))
            self.assertNotIn("if", steps[0])
            self.assertFalse(steps[0].get("continue-on-error", False))
            if command == "soldr cargo nextest run --workspace":
                self.assertIn("umask 022", steps[0]["run"].splitlines())

    def test_release_cross_link_is_a_sibling_job(self):
        minimal = self.load("ci-minimal.yml")["jobs"]
        # The `linux` binding must be a literal, never an event expression:
        # ci-lint's replay proof resolves a callee job `if:` only from a literal
        # caller binding. An expression puts `check-ubuntu.yml:glibc-floor` into
        # every linux-minimal replay graph, which the local proof lane cannot
        # attest -- that is GATE-001 on unmodified main (FastLED/fbuild#1629)
        # and it silently reddens `ci.test_shared_replay` (local-gate only).
        self.assertIs(False, minimal["linux"]["with"]["glibc_floor"])
        floor = minimal["glibc_floor"]
        self.assertEqual("./.github/workflows/check-ubuntu.yml", floor["uses"])
        self.assertIs(True, floor["with"]["glibc_floor"])
        self.assertIn("glibc_floor", minimal["ci-summary"]["needs"])
        self.assertIn("glibc_floor", minimal["queue-cache-janitor"]["needs"])

    def test_glibc_floor_lane_disables_the_shared_ubuntu_checks(self):
        """A push must not run the Ubuntu checks twice in one ci-minimal run.

        ci-minimal calls check-ubuntu.yml twice on push/dispatch: the `linux`
        lane with `glibc_floor: false` and the `glibc_floor` lane with true.
        Both lanes entered `check` and `python-facade-tests` with the same
        `lease-job`, so push:main ran both jobs twice and the two lanes asked
        for the SAME lease id -- one lane then waited behind its own sibling
        (FastLED/fbuild#2409). The release lane keeps only the glibc
        cross-link; `run_checks: false` is a literal caller binding so the
        replay proof can still resolve the skipped jobs (GATE-001).
        """
        minimal = self.load("ci-minimal.yml")["jobs"]
        ubuntu = self.load("check-ubuntu.yml")
        self.assertIs(False, minimal["linux"]["with"]["glibc_floor"])
        self.assertNotIn("run_checks", minimal["linux"]["with"])
        self.assertIs(True, minimal["glibc_floor"]["with"]["glibc_floor"])
        self.assertIs(False, minimal["glibc_floor"]["with"]["run_checks"])
        on = ubuntu[True]
        for trigger in ("workflow_dispatch", "workflow_call"):
            declared = on[trigger]["inputs"]["run_checks"]
            self.assertEqual("boolean", declared["type"])
            self.assertIs(True, declared["default"])
        for job_name in ("check", "python-facade-tests"):
            condition = ubuntu["jobs"][job_name].get("if", "")
            self.assertIn("inputs.run_checks", condition, job_name)
        # The one selector job gates each reservation the same way.
        steps = {step["id"]: step for step in ubuntu["jobs"]["pool"]["steps"]}
        for lease in ("select-check", "select-facade"):
            self.assertIn("inputs.run_checks", steps[lease]["if"], lease)
        # The floor lane keeps its own guarded jobs: the release cross-link
        # still runs on the glibc_floor call.
        self.assertIn("inputs.glibc_floor", ubuntu["jobs"]["glibc-floor"]["if"])
        self.assertIn("inputs.glibc_floor", steps["select-glibc"]["if"])

    def test_validate_boards_is_scoped_to_the_inputs_it_reads(self):
        """FastLED/fbuild#2413 AC1(a): the PlatformIO lane is not a per-PR lane.

        `validate-boards.yml` cold-installs PlatformIO plus seven platform
        packages (1.5-4 min hosted) and compares fbuild's enriched board JSONs
        against them. It reads four inputs, so the `pull_request` trigger
        declares a `paths:` filter for exactly those and an ordinary PR no
        longer pays the install. Release readiness is unaffected: `push` to main
        reaches the workflow through `ci-minimal.yml`'s `validate_boards` job
        (`workflow_call`, where no path filter applies).
        """
        reads = (
            "ci/board_families.json",
            "ci/check_flash_offsets.py",
            "ci/validate_boards.py",
            "crates/fbuild-config/assets/boards/json/uno.json",
            "crates/fbuild-config/assets/boards/json/esp32dev.json",
        )
        workflow = self.load("validate-boards.yml")
        trigger = workflow[True]["pull_request"]
        globs = trigger.get("paths")
        self.assertIsInstance(globs, list, "validate-boards.yml has no paths: filter")
        for path in reads:
            with self.subTest(read=path):
                self.assertTrue(
                    any(_glob_covers(glob, path) for glob in globs),
                    f"paths: filter does not cover {path}",
                )
        # The filter has to actually scope the lane, not merely exist: an
        # ordinary source edit must not cold-install PlatformIO.
        self.assertNotIn("push", workflow[True])
        self.assertIn("workflow_call", workflow[True])
        for unrelated in (
            "crates/fbuild-deploy/src/deploy.rs",
            "site/mirror/manifest.json",
            "docs/DEVELOPMENT.md",
        ):
            with self.subTest(unrelated=unrelated):
                self.assertFalse(
                    any(_glob_covers(glob, unrelated) for glob in globs),
                    f"paths: filter wrongly covers {unrelated}",
                )

    def test_validate_boards_caches_the_platform_tarballs(self):
        """FastLED/fbuild#2413 proposal 1: PlatformIO package caching.

        `validate-boards.yml` cold-downloads seven platform packages before it
        can diff a board JSON (measured 2026-12-23: 31.0 s cold vs 7.1 s with
        `~/.platformio/.cache` restored on an idle host). Cache the ARCHIVES,
        not the unpacked `~/.platformio/platforms` tree: the tarballs are
        ~16 MiB while the unpacked tree is ~363 MiB (ststm32 alone ships a
        331 MiB `misc/`), so a restored archive set unpacks locally and a miss
        still has to download.
        """
        workflow = self.load("validate-boards.yml")
        job = workflow["jobs"]["validate-boards"]
        versions = sorted(
            name
            for name in job["env"]
            if name.startswith("PLATFORMIO_") and name.endswith("_VERSION")
        )
        steps = job["steps"]
        by_id = {step["id"]: step for step in steps if step.get("id")}
        self.assertIn(
            "platformio-cache", by_id, "validate-boards.yml has no PlatformIO cache"
        )
        restore = by_id["platformio-cache"]
        self.assertEqual("actions/cache/restore@v5", restore["uses"])
        self.assertEqual("~/.platformio/.cache", restore["with"]["path"])
        # A self-hosted slot keeps its own persistent cache: restoring a GHA
        # layer there is dead weight (FastLED/fbuild#2410 item 3).
        self.assertIn("runner.environment != 'self-hosted'", restore["if"])
        # The restore has to land before the first download, or it buys nothing.
        self.assertLess(
            steps.index(restore),
            next(
                i
                for i, step in enumerate(steps)
                if step.get("name") == "Install PlatformIO"
            ),
        )
        key = restore["with"]["key"]
        self.assertNotIn("restore-keys", restore["with"], "a cross-key restore")
        for version in versions:
            with self.subTest(version=version):
                self.assertIn(f"env.{version}", key)
        by_name = {step["name"]: step for step in steps if step.get("name")}
        self.assertIn(
            "Save the PlatformIO download cache",
            by_name,
            "validate-boards.yml never saves the PlatformIO cache",
        )
        save = by_name["Save the PlatformIO download cache"]
        self.assertEqual("actions/cache/save@v5", save["uses"])
        self.assertEqual(key, save["with"]["key"])
        # Default branch only, and only on a miss: re-saving an entry another
        # branch already wrote evicts it (CACHE-003).
        self.assertIn("github.ref == 'refs/heads/main'", save["if"])
        self.assertIn("steps.platformio-cache.outputs.cache-hit != 'true'", save["if"])

    def test_dylint_concurrency_distinguishes_each_call_site(self):
        """A ci-full PR calls dylint.yml twice in ONE run: the lanes must differ.

        ci-minimal calls dylint.yml directly, and ci-full calls it again from its
        own `dylint` job. A called workflow's `github` context belongs to the
        TOP-LEVEL caller, so `github.run_id` -- and `github.workflow` too -- are
        identical for both jobs: keyed on either alone, the second call cancelled
        the first and `dylint / Dylint` failed on every ci-full PR (#1874).
        """
        minimal = self.load("ci-minimal.yml")["jobs"]
        full = self.load("ci-full.yml")["jobs"]
        self.assertEqual("./.github/workflows/dylint.yml", minimal["dylint"]["uses"])
        self.assertEqual("./.github/workflows/dylint.yml", full["dylint"]["uses"])
        lanes = {minimal["dylint"]["with"]["lane"], full["dylint"]["with"]["lane"]}
        self.assertEqual(2, len(lanes), f"call sites share a concurrency lane: {lanes}")
        dylint = self.load("dylint.yml")
        self.assertIn("lane", dylint[True]["workflow_call"]["inputs"])
        self.assertIn("inputs.lane", dylint["concurrency"]["group"])

    def test_dylint_call_is_skipped_only_on_a_verified_attestation(self):
        """`./push` stamps optional Ci-Attestation trailers; ci-minimal's `verify`
        job judges them from the PR base via ci-lint and skips `dylint` only when
        `skip_dylint == 'true'`. Tests (`linux`) always run in CI (GATE-019)."""
        minimal = self.load("ci-minimal.yml")["jobs"]
        verify = minimal["verify"]
        self.assertIn("skip_dylint", verify["outputs"])
        dylint = minimal["dylint"]
        self.assertEqual(["verify", "board_plan", "pool"], dylint["needs"])
        condition = dylint["if"]
        self.assertIn("!cancelled()", condition)
        self.assertIn("needs.verify.result == 'success'", condition)
        self.assertIn("needs.verify.outputs.skip_dylint == 'true'", condition)
        self.assertIn("ci-full", condition)
        self.assertNotIn("skip_linux", minimal["linux"]["if"])
        self.assertIn("verify", minimal["ci-summary"]["needs"])
        self.assertIn("verify", minimal["queue-cache-janitor"]["needs"])

    def load(self, name):
        # PyYAML treats `on` as a YAML 1.1 boolean; inspect its True key.
        return yaml.safe_load((render_workflows.WORKFLOWS_DIR / name).read_text())

    def test_board_workflows_have_no_independent_pr_or_main_trigger(self):
        for board in filter(
            render_workflows.has_workflow_file, render_workflows.load_sot()["boards"]
        ):
            with self.subTest(board=board["workflow"]):
                events = self.load(board["workflow"])[True]
                self.assertNotIn("push", events)
                self.assertNotIn("pull_request", events)
                self.assertIn("workflow_call", events)

    def test_full_matrix_matches_every_supported_board(self):
        boards = render_workflows.load_sot()["boards"]
        full = self.load("ci-full.yml")
        self.assertNotIn("paths", full[True].get("pull_request", {}))
        matrix = full["jobs"]["boards"]["strategy"]["matrix"]["include"]
        self.assertEqual(
            {b["workflow"] for b in boards},
            {alias for b in matrix for alias in b["workflow_aliases"]},
        )
        self.assertEqual(len(render_workflows.execution_boards(boards)), len(matrix))
        self.assertEqual(
            len(matrix),
            len({(b["test_dir"], b["env_name"], b["firmware_ext"]) for b in matrix}),
        )
        self.assertFalse(full["jobs"]["boards"]["strategy"]["fail-fast"])
        self.assertEqual(
            "./.github/workflows/check-ubuntu.yml", full["jobs"]["linux"]["uses"]
        )
        self.assertEqual(
            "./.github/workflows/check-windows.yml", full["jobs"]["windows"]["uses"]
        )
        self.assertEqual(
            "./.github/workflows/check-macos.yml", full["jobs"]["macos"]["uses"]
        )
        self.assertNotIn("macos", self.load("ci-minimal.yml")["jobs"])
        self.assertNotIn("macos", self.load("ci-test.yml")["jobs"])
        macos = self.load("check-macos.yml")
        self.assertEqual(
            {"macos-15-intel", "macos-15"},
            set(macos["jobs"]["test"]["strategy"]["matrix"]["runner"]),
        )
        self.assertEqual(
            "./.github/workflows/dylint.yml", full["jobs"]["dylint"]["uses"]
        )
        self.assertNotIn("run_full", full["jobs"]["dylint"]["with"])
        dylint = self.load("dylint.yml")
        # Only `CI summary` is required now; PRs, the merge queue and main
        # pushes all reach Dylint via ci-minimal's workflow_call, so no
        # duplicate triggers. A standalone push run shared ci-minimal's Dylint
        # output-cache key and, being Linux-only and faster, always won the
        # save, so the three-target tree was never persisted.
        self.assertNotIn("push", dylint[True])
        self.assertNotIn("merge_group", dylint[True])
        self.assertNotIn("pull_request", dylint[True])
        dylint_janitor = dylint["jobs"]["queue-cache-janitor"]
        self.assertEqual(
            set(dylint["jobs"]) - {"queue-cache-janitor"}, set(dylint_janitor["needs"])
        )
        self.assertEqual(
            "always() && github.event_name == 'merge_group' && github.workflow == 'Dylint'",
            dylint_janitor["if"],
        )
        setup = next(
            step
            for step in dylint["jobs"]["dylint"]["steps"]
            if is_setup_soldr_step(step)
        )
        self.assertEqual("dylint-unified-nightly", setup["with"]["cache-key-suffix"])
        lint_job = dylint["jobs"]["dylint"]
        self.assertEqual("${{ !cancelled() }}", lint_job["if"])
        self.assertEqual("pool", lint_job["needs"])
        self.assertEqual(
            "${{ inputs.runs_on != '' && fromJSON(inputs.runs_on) || needs.pool.result == 'success' && fromJSON(needs.pool.outputs.runs-on || '\"ubuntu-latest\"') || 'ubuntu-latest' }}",
            lint_job["runs-on"],
        )
        self.assertNotIn("strategy", lint_job)
        selector = dylint["jobs"]["pool"]
        self.assertEqual("Select runner", selector["name"])
        self.assertIn("vars.FORGE_POOL_LABELS", selector["if"])
        self.assertIn("ubuntu-latest", selector["outputs"]["runs-on"])
        lint_run = next(
            step["run"]
            for step in lint_job["steps"]
            if step.get("name") == "Soldr lint"
        )
        self.assertIn("soldr lint rust --host-only --check", lint_run)
        self.assertIn("soldr lint rust --check --cross-dylint", lint_run)
        self.assertNotIn(
            "rustup target add",
            "\n".join(step.get("run", "") for step in lint_job["steps"]),
        )
        self.assertIs(setup["with"]["dylint-output-cache"], True)
        self.assertEqual(SETUP_WRAPPER, setup["uses"])
        self.assertNotIn("version", setup["with"])
        names = {step.get("name") for step in lint_job["steps"]}
        for retired in (
            "Restore compiled Dylint libraries",
            "Reuse cached Dylint library tree",
            "Save compiled Dylint libraries",
        ):
            self.assertNotIn(retired, names)
        ui_tests = next(
            step
            for step in lint_job["steps"]
            if step.get("name") == "Check and test Dylint libraries when changed"
        )
        self.assertIn("git diff --quiet FETCH_HEAD HEAD -- dylints", ui_tests["run"])
        fmt_workflow = self.load("fmt.yml")
        self.assertNotIn("pull_request", fmt_workflow[True])
        self.assertNotIn("push", fmt_workflow[True])
        for job, workflow in (
            ("acceptance", "acceptance-205.yml"),
            ("bench", "bench-205.yml"),
            ("qemu", "qemu-linux-runtime.yml"),
        ):
            self.assertEqual(
                f"./.github/workflows/{workflow}", full["jobs"][job]["uses"]
            )
            self.assertEqual(
                "${{ needs.verify.outputs.candidate_sha }}",
                full["jobs"][job]["with"]["ref"],
            )
            self.assertNotIn("pull_request", self.load(workflow)[True])
        self.assertEqual(
            "${{ needs.verify.outputs.candidate_sha }}",
            full["jobs"]["boards"]["with"]["checkout_ref"],
        )
        for job, workflow_name, file_job in (
            ("validate_boards", "validate-boards.yml", "validate-boards"),
            ("crate_gate", "crate-gate.yml", "crate-gate"),
        ):
            self.assertEqual(
                f"./.github/workflows/{workflow_name}", full["jobs"][job]["uses"]
            )
            self.assertEqual(
                "${{ needs.verify.outputs.candidate_sha }}",
                full["jobs"][job]["with"]["ref"],
            )
            self.assertIn("workflow_call", self.load(workflow_name)[True])
            jobs = self.load(workflow_name)["jobs"]
            self.assertEqual(
                "${{ inputs.ref }}", jobs[file_job]["steps"][0]["with"]["ref"]
            )
            self.assertIn(
                "inputs.ref != ''", self.load(workflow_name)["concurrency"]["group"]
            )

    def test_full_tier_does_not_duplicate_the_fmt_lane(self):
        # FastLED/fbuild#2413 AC1(a): dylint.yml runs `soldr lint`, whose steps
        # are [fmt, clippy, dylint] (Cargo.toml [workspace.metadata.soldr.lint]),
        # so a second `fmt.yml` call in ci-full re-checked the same bytes on a
        # second runner. Assert the duplicate is gone AND that the covering step
        # is still declared -- otherwise the test would pass on a deleted gate.
        full = self.load("ci-full.yml")
        self.assertNotIn("fmt", full["jobs"])
        called = {str(job.get("uses")) for job in full["jobs"].values()}
        self.assertNotIn("./.github/workflows/fmt.yml", called)
        self.assertIn("./.github/workflows/dylint.yml", called)
        lint = tomllib.loads(
            (render_workflows.REPO / "Cargo.toml").read_text(encoding="utf-8")
        )["workspace"]["metadata"]["soldr"]["lint"]
        self.assertEqual(["fmt", "clippy", "dylint"], lint["steps"])
        lint_run = next(
            step["run"]
            for step in self.load("dylint.yml")["jobs"]["dylint"]["steps"]
            if step.get("name") == "Soldr lint"
        )
        self.assertIn("soldr lint rust --check --cross-dylint", lint_run)
        # fmt.yml stays dispatchable on its own by hand; it must not regain a
        # PR/push trigger (that would be the same duplication from the other side).
        fmt = self.load("fmt.yml")
        self.assertNotIn("pull_request", fmt[True])
        self.assertNotIn("push", fmt[True])
        self.assertIn("workflow_dispatch", fmt[True])

    def test_lightweight_aggregators_ask_forge_quick_not_a_build_lease(self):
        # FastLED/fbuild#2413 AC1(b): `ci-summary` and the end-of-queue janitor
        # are python-only seconds-long jobs with an ALREADY sparse checkout, so
        # they can ask the forge-quick tier (hosted fallback unchanged) instead
        # of a Dell build lease. `verify` and `board_plan` need the whole tree
        # and cannot fit a forge-quick runner's 256 MiB job budget yet.
        minimal = self.load("ci-minimal.yml")
        quick = render_workflows.QUICK_RUNS_ON
        self.assertIn("FORGE_QUICK_LABELS", quick)
        self.assertIn("ubuntu-latest", quick)
        for job_id in ("ci-summary", "queue-cache-janitor", "selected-coverage"):
            with self.subTest(job=job_id):
                self.assertEqual(quick, minimal["jobs"][job_id]["runs-on"])
        # The `needs:`-only coverage aggregators carry no checkout and no
        # `uses:` step at all -- they are a single shell test over the upstream
        # job results -- so they belong on the same tier instead of paying a
        # hosted runner spin-up on every push:main and merge_group run.
        for name, job_id in (
            ("ci-full.yml", "coverage"),
            ("ci-test.yml", "coverage"),
            ("ci-minimal.yml", "selected-coverage"),
        ):
            job = self.load(name)["jobs"][job_id]
            with self.subTest(workflow=name, job=job_id):
                self.assertEqual(quick, job["runs-on"])
                self.assertEqual(
                    [step for step in job["steps"] if step.get("uses")],
                    [],
                    f"{name}:{job_id} is a needs-only aggregator; it must not "
                    "check out or run an action",
                )
        # Scoped per JOB, not per file: FastLED/fbuild#2415 routed the rendered
        # `fbuild_bin` compile onto the lease pool, so ci-minimal.yml now also
        # carries a `pool` selector. The contract is that no forge-quick job
        # asks for a build lease -- a file-level scan would forbid the build
        # job the runner it belongs on.
        for job_id in ("ci-summary", "queue-cache-janitor", "selected-coverage"):
            job = minimal["jobs"][job_id]
            with self.subTest(job=job_id):
                # A `pool` entry in `needs` is only a dependency (the janitor
                # waits for every job); the lease would show in `runs-on`.
                self.assertEqual(quick, job["runs-on"])
                for step in job.get("steps") or []:
                    self.assertNotIn(
                        "pool-select", str(step.get("uses", "")), f"ci-minimal:{job_id}"
                    )

    def test_partial_clone_checkouts_are_blobless(self):
        # FastLED/fbuild#2413 AC1(c): a `fetch-depth: 0` clone pulls every blob
        # in the repo's history, and an already-sparse checkout still pays for
        # the full pack before it prunes the working tree. Both want
        # `filter: blob:none`, which downloads blobs lazily -- the whole tree for
        # a full checkout, only the listed paths for a sparse one. This is the
        # prerequisite for moving tree-checkout gates onto the memory-capped
        # forge-quick tier (AC1(b) moved the two already-sparse aggregators).
        inspected = 0
        blobless = 0
        for path in sorted(render_workflows.WORKFLOWS_DIR.glob("*.yml")):
            workflow = yaml.safe_load(path.read_text(encoding="utf-8"))
            for job_name, job in (workflow.get("jobs") or {}).items():
                for step in job.get("steps") or []:
                    if not str(step.get("uses") or "").startswith("actions/checkout@"):
                        continue
                    with_ = step.get("with") or {}
                    wants_partial = str(with_.get("fetch-depth", "")) == "0"
                    wants_partial = wants_partial or "sparse-checkout" in with_
                    if not wants_partial:
                        continue
                    inspected += 1
                    with self.subTest(workflow=path.name, job=job_name):
                        self.assertEqual(
                            "blob:none",
                            with_.get("filter"),
                            f"{path.name}:{job_name} clones without "
                            "`filter: blob:none`",
                        )
                    blobless += 1
        # The gate must not pass on an empty set: these five workflows carry the
        # full-history checkouts (a candidate SHA needs real history) and the
        # three aggregators/janitors carry the sparse ones.
        self.assertGreaterEqual(blobless, 10)
        for name in (
            "ci-minimal.yml",
            "check-ubuntu.yml",
            "loc-gate.yml",
            "nightly-platforms.yml",
            "dylint.yml",
        ):
            workflow = yaml.safe_load(
                (render_workflows.WORKFLOWS_DIR / name).read_text(encoding="utf-8")
            )
            steps = [
                step
                for job in (workflow.get("jobs") or {}).values()
                for step in (job.get("steps") or [])
            ]
            self.assertTrue(
                any(
                    step.get("with", {}).get("filter") == "blob:none" for step in steps
                ),
                f"{name} lost its blobless checkout",
            )

    def test_platform_boundary_research_is_bounded_to_its_surface(self):
        # FastLED/fbuild#2413 proposal 1: platform-boundary-research.yml had no
        # `paths:` filter, so EVERY PR cold-installed setup-soldr on a hosted
        # ubuntu AND windows runner (~2m 40s) to re-run a source walker whose
        # inputs had not moved -- while its linux half duplicates the ledger
        # step dylint.yml already runs. The trigger must stay bounded to the
        # walker's surface (crates/**, the manifests, the ledger/allowlist and
        # its tests) and to the files ci/check_rust_toolchain_pins.py parses.
        workflow = self.load("platform-boundary-research.yml")
        trigger = workflow[True]
        self.assertIn("workflow_dispatch", trigger)
        paths = trigger["pull_request"]["paths"]
        for expected in (
            "crates/**",
            "Cargo.toml",
            "rust-toolchain.toml",
            "ci/platform_boundary_ledger.tsv",
            "ci/enforce_platform_boundary.py",
            ".github/workflows/platform-boundary-research.yml",
        ):
            with self.subTest(path=expected):
                self.assertIn(expected, paths)
        # A concrete entry that names a file which no longer exists would
        # shrink the trigger to nothing while this test kept passing.
        repo = render_workflows.REPO
        missing = [
            name
            for name in paths
            if not name.endswith("**") and not (repo / name).exists()
        ]
        self.assertEqual([], missing)
        # The pin checker parses each OWNED_FILE; none may fall outside the
        # filter, or a scattered pin would only be caught by a dispatch.
        for name in check_rust_toolchain_pins.OWNED_FILES:
            with self.subTest(owned=name):
                self.assertTrue(
                    any(fnmatch.fnmatch(name, pattern) for pattern in paths),
                    f"OWNED_FILE {name} is outside the paths filter",
                )
        self.assertEqual({"inventory"}, set(workflow["jobs"]))

    def test_platform_boundary_research_windows_leg_leaves_the_pr_path(self):
        # GEN-050: the PR-triggered workflow names no Windows runner. The
        # Windows inventory runs inside check-windows.yml, which the nightly,
        # a dispatch and the release (through ci-full.yml) all reach.
        linux_workflow = self.load("platform-boundary-research.yml")
        self.assertIn("schedule", linux_workflow[True])
        linux = linux_workflow["jobs"]["inventory"]
        self.assertEqual("ubuntu-latest", linux["runs-on"])
        self.assertNotIn("if", linux)
        windows_workflow = self.load("check-windows.yml")
        self.assertEqual(
            {"workflow_call", "workflow_dispatch"}, set(windows_workflow[True])
        )
        windows = windows_workflow["jobs"]["inventory"]
        self.assertEqual("windows-latest", windows["runs-on"])
        self.assertNotIn("if", windows)
        self.assertEqual(
            "./.github/workflows/check-windows.yml",
            self.load("nightly-platforms.yml")["jobs"]["windows"]["uses"],
        )

        # The two hosts must keep proving the same thing.
        def commands(job):
            return [
                step["run"].replace("windows", "<host>").replace("linux", "<host>")
                for step in job["steps"]
                if "run" in step
            ]

        self.assertEqual(commands(linux), commands(windows))
        self.assertIn(
            "--host-label windows",
            "\n".join(s.get("run", "") for s in windows["steps"]),
        )

    def test_fast_matrix_matches_selected_boards(self):
        selected = [
            b["workflow"]
            for b in render_workflows.load_sot()["boards"]
            if b.get("fractional")
        ]
        fast = self.load("ci-test.yml")
        matrix = fast["jobs"]["boards"]["strategy"]["matrix"]["include"]
        self.assertEqual(selected, [b["workflow"] for b in matrix])
        self.assertEqual(1, len(matrix))
        full_matrix = self.load("ci-full.yml")["jobs"]["boards"]["strategy"]["matrix"][
            "include"
        ]
        for cell in matrix:
            self.assertIn(cell, full_matrix)

    def test_nightly_dispatches_board_workflows_as_their_own_runs(self):
        # Badges track runs of each build-<board>.yml file, so the nightly /
        # push-to-main path must dispatch them (not build in a matrix).
        nightly = self.load("nightly-platforms.yml")
        # `pool` is the #2415 lease selector the dispatched fbuild binary is
        # built on (a real Rust compile, not a board build).
        self.assertEqual(
            {"plan", "pool", "fbuild_bin", "dispatch"}
            | {"windows", "macos", "native-report", "dispatch-report"},
            set(nightly["jobs"]),
        )
        self.assertEqual(["main"], nightly[True]["push"]["branches"])
        self.assertIn("schedule", nightly[True])
        self.assertIn("select_boards.py", nightly["jobs"]["plan"]["steps"][2]["run"])
        self.assertEqual("write", nightly["jobs"]["dispatch"]["permissions"]["actions"])
        run = nightly["jobs"]["dispatch"]["steps"][0]["run"]
        self.assertIn("gh workflow run", run)
        self.assertIn('fbuild-run-id="$GITHUB_RUN_ID"', run)

    def test_board_workflows_reuse_a_dispatched_fbuild_binary(self):
        for board in filter(
            render_workflows.has_workflow_file, render_workflows.load_sot()["boards"]
        ):
            with self.subTest(workflow=board["workflow"]):
                wf = self.load(board["workflow"])
                self.assertIn("fbuild-run-id", wf[True]["workflow_dispatch"]["inputs"])
                with_ = wf["jobs"]["build"]["with"]
                self.assertEqual("${{ inputs.fbuild-run-id }}", with_["fbuild-run-id"])
                self.assertEqual(board["test_dir"], with_["test-dir"])
                self.assertEqual(
                    render_workflows.toolchain_cache(
                        board, render_workflows.load_sot()["families"]
                    ),
                    with_["toolchain-cache"],
                )

    def test_esptool_install_budget_absorbs_a_cold_pip_build(self):
        """A 3-minute cap redded board builds that never had a problem.

        esptool 5.x ships no wheel for the runner's interpreter, so the step
        resolves ~9 deps and builds one (~22 s on an idle node). On a loaded
        pooled node the whole step measured 2m57s and the cap fired on the line
        right after `esptool version` had already printed, so the board job
        read as a broken install (Build ESP32 Dev dispatch, load 63.56/64).
        Keep a guard -- a bounded step still fails a real hang -- but never
        re-tighten it below a cold source install.
        """

        wf = self.load("template_build.yml")
        steps = [
            step
            for step in wf["jobs"]["build"]["steps"]
            if step.get("name") == "Install esptool (ESP32 firmware conversion)"
        ]
        self.assertEqual(1, len(steps), steps)
        self.assertGreaterEqual(
            steps[0]["timeout-minutes"],
            8,
            "a cold esptool source install does not fit a 3-minute budget",
        )
        self.assertIn("pip install --timeout 60 esptool", steps[0]["run"])
        # The install is only proven by running it, not by pip's exit code.
        self.assertIn("esptool version", steps[0]["run"])

    def test_esptool_install_is_gated_to_the_esp_families(self):
        """`pip install esptool` ran for every `.bin` board, not only ESP ones.

        `template_build.yml` gated the step on `inputs.firmware-ext == 'bin'`,
        so ~45 non-Espressif boards (MGM240, STM32, CH32V, SAMD, RP2040, LPC,
        Renesas, Teensy ...) paid a 25-53s cold pip source build per sweep for
        a tool that only the ESP families shell out to (FastLED/fbuild#2415).
        The opt-in belongs in the SOT next to `toolchain_cache`, and every
        call site -- the `build-<board>.yml` jobs and the ci-full/ci-minimal
        matrices -- must pass it, because the matrices never read the board
        workflow files.
        """

        sot = render_workflows.load_sot()
        families = sot["families"]
        opted_in = {
            name: bool(family.get("esptool", False))
            for name, family in families.items()
        }
        self.assertEqual(
            {"esp32", "esp8266"},
            {name for name, flag in opted_in.items() if flag},
            "esptool converts Espressif ELFs only: no other family may opt in",
        )
        declared = self.load("template_build.yml")[True]["workflow_call"]["inputs"]
        self.assertEqual("boolean", declared["esptool"]["type"])
        self.assertFalse(declared["esptool"]["default"])
        steps = [
            step
            for step in self.load("template_build.yml")["jobs"]["build"]["steps"]
            if step.get("name") == "Install esptool (ESP32 firmware conversion)"
        ]
        self.assertEqual(1, len(steps), steps)
        self.assertEqual("inputs.esptool", steps[0]["if"].strip())

        family_of = {board["workflow"]: board["family"] for board in sot["boards"]}
        for board in filter(render_workflows.has_workflow_file, sot["boards"]):
            with self.subTest(workflow=board["workflow"]):
                with_ = self.load(board["workflow"])["jobs"]["build"]["with"]
                self.assertEqual(opted_in[board["family"]], with_["esptool"])
        for name in ("ci-full.yml", "ci-test.yml"):
            matrix = self.load(name)["jobs"]["boards"]["strategy"]["matrix"]["include"]
            for entry in matrix:
                workflow = entry["workflow_aliases"][0]
                with self.subTest(workflow=workflow, tier=name):
                    self.assertEqual(opted_in[family_of[workflow]], entry["esptool"])

        # ci-minimal builds its matrix at run time (ci/select_boards.py), so
        # the rendered entries prove nothing there: assert both the forwarding
        # in the workflow and the value the selector hands it.
        pr_boards = self.load("ci-minimal.yml")["jobs"]["pr_boards"]["with"]
        self.assertEqual("${{ matrix.esptool }}", pr_boards["esptool"])
        workflows = [board["workflow"] for board in sot["boards"]]
        entries = select_boards.matrix_entries(sot["boards"], families, workflows)
        self.assertEqual(
            {entry["workflow"] for entry in entries},
            {
                entry["workflow"]
                for entry in render_workflows.execution_boards(sot["boards"])
            },
        )
        for entry in entries:
            with self.subTest(workflow=entry["workflow"], tier="ci-minimal"):
                self.assertEqual(
                    opted_in[family_of[entry["workflow"]]], entry["esptool"]
                )

    def test_toolchain_cache_is_opt_in_with_a_recorded_measurement(self):
        for name, family in render_workflows.load_sot()["families"].items():
            with self.subTest(family=name):
                if family.get("toolchain_cache"):
                    self.assertIn("_toolchain_cache_why", family)

    def test_toolchain_cache_key_hashes_the_pinned_toolchain(self):
        """A toolchain cache must be keyed on what it holds, not on the board.

        The MGM240 entry was keyed on `hashFiles(platformio.ini)` alone, so it
        never invalidated on a toolchain/framework bump: on 2026-12-10 it
        restored 659 MB in 94s and then re-downloaded arm-gcc (148 MB) +
        silabs-core (473 MB) in 830s (FastLED/fbuild#2410 item 3). Key it on
        the pinning sources, and drop the cross-key fallback for the reason the
        vendor package cache has none (FastLED/fbuild#1463): a fallback
        restores a different pinned tree under the same name.
        """
        steps = self.load("template_build.yml")["jobs"]["build"]["steps"]
        restore = next(
            step for step in steps if step.get("name") == "Restore fbuild toolchains"
        )
        save = next(
            step for step in steps if step.get("name") == "Save fbuild toolchains"
        )
        for step in (restore, save):
            key = step["with"]["key"]
            self.assertIn("platformio.ini", key)
            self.assertIn("inputs.toolchain-cache-hash-files", key)
            self.assertNotIn("restore-keys", step["with"])
        self.assertIn("inputs.toolchain-cache", restore["if"])
        self.assertIn("runner.environment != 'self-hosted'", restore["if"])

        declared = self.load("template_build.yml")[True]["workflow_call"]["inputs"]
        self.assertIn("toolchain-cache-hash-files", declared)

        # Somebody has to write the entry PRs restore. Only a hosted run on
        # main can (a Dell slot has no ~/.fbuild/prod/cache), so a cached board
        # must not be leased to Dell, or nothing is ever saved.
        pool = self.load("template_build.yml")["jobs"]["pool"]
        self.assertIn("!inputs.toolchain-cache", pool["if"])
        self.assertIn("github.ref == 'refs/heads/main'", save["if"])
        self.assertIn("runner.environment != 'self-hosted'", save["if"])
        self.assertIn("steps.toolchain-cache.outputs.cache-hit", save["if"])
        self.assertEqual("toolchain-cache", restore["id"])
        self.assertEqual(restore["with"]["path"], save["with"]["path"])

        sot = render_workflows.load_sot()
        root = render_workflows.WORKFLOWS_DIR.parents[1]
        pinned = {
            board["workflow"]: sot["families"][board["family"]][
                "toolchain_cache_hash_files"
            ]
            for board in sot["boards"]
            if sot["families"][board["family"]].get("toolchain_cache")
        }
        # The opt-in tracks the PlatformIO platform, not the family label: a
        # Silicon Labs EFM32 board cold-downloads the ~480 MB silabs-core
        # archive whatever family it is filed under. `build-thingplusmatter.yml`
        # was filed under `sam`, so its 2026-12-22 release job spent the whole
        # 30 minute budget on that download and was cancelled by its own
        # timeout while extracting (FastLED/fbuild#2551).
        expected = set()
        for board in sot["boards"]:
            ini = root / board["test_dir"] / "platformio.ini"
            platform = re.search(
                r"^platform\s*=\s*(\S+)", ini.read_text(encoding="utf-8"), re.M
            )
            if platform and "siliconlabsefm32" in platform.group(1):
                expected.add(board["workflow"])
        self.assertTrue(expected, "no board is detected as Silicon Labs EFM32")
        self.assertEqual(expected, set(pinned))
        for workflow, files in pinned.items():
            with self.subTest(workflow=workflow):
                passed = self.load(workflow)["jobs"]["build"]["with"]
                self.assertEqual(files, passed["toolchain-cache-hash-files"])
                patterns = [p for p in files.replace(",", " ").split() if p]
                self.assertGreaterEqual(len(patterns), 2, "one pin per cached package")
                for pattern in patterns:
                    source = (root / pattern).read_text(encoding="utf-8")
                    # The pinning file must actually pin: a version or URL
                    # literal, not a comment pointing at one.
                    self.assertRegex(
                        source, r'\bconst [A-Z0-9_]*(?:VERSION|URL)[A-Z0-9_]*: &str = "'
                    )

        # A merge-queue MGM240 build runs from ci-full's matrix, so the same
        # files must reach that job or it forms a different key from nightly.
        entry = next(
            row
            for row in self.load("ci-full.yml")["jobs"]["boards"]["strategy"]["matrix"][
                "include"
            ]
            if row["workflow"] == "build-mgm240.yml"
        )
        self.assertEqual(
            pinned["build-mgm240.yml"], entry["toolchain_cache_hash_files"]
        )
        with_ = self.load("ci-full.yml")["jobs"]["boards"]["with"]
        self.assertEqual(
            "${{ matrix.toolchain_cache_hash_files }}",
            with_["toolchain-cache-hash-files"],
        )

    def test_ordinary_minimal_and_opt_in_test_are_distinct(self):
        minimal = self.load("ci-minimal.yml")
        fast = self.load("ci-test.yml")
        self.assertIn("push", minimal[True])
        self.assertIn("pull_request", minimal[True])
        self.assertEqual(
            {
                "cancel-superseded",
                "verify",
                "py_static",
                "linux",
                "glibc_floor",
                "validate_boards",
                "board_plan",
                # #2415: the leased selector `fbuild_bin` consumes.
                "pool",
                "fbuild_bin",
                "pr_boards",
                "reuse_decision",
                "test",
                "full",
                "selected-coverage",
                "queue-cache-janitor",
                "dylint",
                "ci-summary",
            },
            set(minimal["jobs"]),
        )
        # The single required context: always() on every event, every other
        # job but the janitor in needs, and the run's full job list via the API.
        summary = minimal["jobs"]["ci-summary"]
        self.assertEqual("CI summary", summary["name"])
        self.assertEqual("always()", summary["if"])
        self.assertIn("merge_group", minimal[True])
        self.assertEqual(
            set(minimal["jobs"])
            - {"ci-summary", "queue-cache-janitor", "reuse_decision"},
            set(summary["needs"]),
        )
        self.assertIn("ci-summary", minimal["jobs"]["queue-cache-janitor"]["needs"])
        self.assertIn("ci/gate_jobs.py", summary["steps"][-1]["run"])
        self.assertEqual("read", summary["permissions"]["actions"])
        # The glibc release cross-link stays off the PR and merge-queue path:
        # the shared Ubuntu call binds it false and a sibling job adds it on
        # push/dispatch only (see test_release_cross_link_is_a_sibling_job).
        self.assertIs(False, minimal["jobs"]["linux"]["with"]["glibc_floor"])
        self.assertEqual(
            "${{ !cancelled() && (github.event_name == 'push'"
            " || github.event_name == 'workflow_dispatch') }}",
            minimal["jobs"]["glibc_floor"]["if"],
        )
        # GEN-021 shadow decision (zackees/ci.yml#162): main pushes only, never
        # consumed by another job, and unable to fail the run.
        reuse = minimal["jobs"]["reuse_decision"]
        self.assertIn("github.event_name == 'push'", reuse["if"])
        self.assertTrue(reuse.get("continue-on-error"))
        self.assertTrue(all(step.get("continue-on-error") for step in reuse["steps"]))
        # A stall must end as a tolerated step timeout, never a job cancellation.
        step_budget = sum(step["timeout-minutes"] for step in reuse["steps"])
        self.assertLess(step_budget, reuse["timeout-minutes"])
        self.assertIn("--mode shadow", reuse["steps"][-1]["run"])
        # GEN-022's end-of-queue janitor (forge-ci/ci.yml#405) is the one job that
        # needs it: it must run after every other job of a merge_group run.
        self.assertFalse(
            any(
                "reuse_decision" in str(job.get("needs", ""))
                for name, job in minimal["jobs"].items()
                if name != "queue-cache-janitor"
            )
        )
        # GEN-022: queue runs, cancel superseded queue runs (#409), and end with
        # the cache janitor that needs every other job (#405).
        self.assertIn("merge_group", minimal[True])
        cancel = minimal["jobs"]["cancel-superseded"]
        self.assertNotIn("needs", cancel)
        self.assertIn("github.event_name == 'merge_group'", cancel["if"])
        self.assertEqual("write", cancel["permissions"]["actions"])
        janitor = minimal["jobs"]["queue-cache-janitor"]
        self.assertEqual(
            set(minimal["jobs"]) - {"queue-cache-janitor"}, set(janitor["needs"])
        )
        self.assertEqual(
            "always() && github.event_name == 'merge_group'", janitor["if"]
        )
        self.assertEqual(
            {"group": "cache-janitor", "cancel-in-progress": False},
            janitor["concurrency"],
        )
        self.assertIn("cache janitor", janitor["steps"][-1]["run"])
        # Path-selected boards run on the default PR tier, core boards on a
        # dispatch (FastLED/fbuild#2476). A push leaves its boards to
        # nightly-platforms.yml, which would otherwise build them twice.
        plan_if = minimal["jobs"]["board_plan"]["if"]
        self.assertIn("pull_request", plan_if)
        self.assertIn("github.event_name == 'push'", plan_if)
        self.assertIn("ci-test", plan_if)
        self.assertIn("ci-full", plan_if)
        self.assertNotIn("merge_group", plan_if)
        for job_id in ("fbuild_bin", "pr_boards"):
            with self.subTest(job=job_id):
                condition = minimal["jobs"][job_id]["if"]
                self.assertIn("github.event_name != 'push'", condition)
                self.assertNotIn("pull_request", condition)
        self.assertNotIn("'push'", minimal["jobs"]["pool"]["if"])
        plan_run = minimal["jobs"]["board_plan"]["steps"][-1]["run"]
        self.assertIn("--matrix", plan_run)
        self.assertIn("--core", plan_run)
        val_boards = minimal["jobs"]["validate_boards"]
        self.assertEqual("./.github/workflows/validate-boards.yml", val_boards["uses"])
        self.assertEqual(
            "${{ !cancelled() && (github.event_name == 'push'"
            " || github.event_name == 'workflow_dispatch') }}",
            val_boards["if"],
        )
        self.assertIn("validate_boards", minimal["jobs"]["ci-summary"]["needs"])
        validate_wf = self.load("validate-boards.yml")
        self.assertNotIn("push", validate_wf[True])
        self.assertIn("pull_request", validate_wf[True])
        self.assertIn("workflow_call", validate_wf[True])
        self.assertEqual(
            "fbuild-bin-linux-debug",
            minimal["jobs"]["pr_boards"]["with"]["fbuild-artifact"],
        )
        self.assertIn(
            "github.event.pull_request.head.sha",
            minimal["jobs"]["linux"]["with"]["ref"],
        )
        self.assertIn("ci-test", minimal["jobs"]["linux"]["if"])
        self.assertIn("ci-full", minimal["jobs"]["linux"]["if"])
        self.assertNotIn("push", fast[True])
        self.assertIn("workflow_call", fast[True])
        self.assertIn("ci-test", fast["jobs"]["boards"]["if"])

    def test_a_scheduled_run_owns_the_default_branch_cache_writes(self):
        """GEN-021 clause 6 (FastLED/fbuild#2413): the writers keep running.

        A reused default-branch push may skip validation only when the jobs
        that write default-branch caches keep running, or when those writes
        move to a scheduled default-branch run. In this repository the writers
        ARE the validation -- `linux` / Check saves the check-ubuntu uv cache,
        `dylint` saves the soldr lint cache, `fbuild_bin` saves
        fbuild-rust-debug -- so the daily schedule is that run. Without it,
        shadow -> enforce would silently stop every `main` cache write.
        """
        minimal = self.load("ci-minimal.yml")
        self.assertIn("schedule", minimal[True])
        self.assertEqual([{"cron": "0 9 * * *"}], minimal[True]["schedule"])
        # The writer jobs must be admissible on a schedule: none of them may
        # exclude the event, and board_plan has to answer so `fbuild_bin` runs.
        plan_if = str(minimal["jobs"]["board_plan"]["if"])
        self.assertIn("github.event_name == 'schedule'", plan_if)
        for job_id in ("linux", "dylint", "fbuild_bin"):
            condition = str(minimal["jobs"][job_id]["if"])
            with self.subTest(job=job_id):
                self.assertIn("!cancelled()", condition)
                self.assertNotIn("github.event_name != 'schedule'", condition)
                self.assertNotIn("github.event_name == 'push' &&", condition)
        # nightly-platforms.yml is already the daily full board sweep (GEN-026
        # clause 2): the scheduled ci-minimal writes caches, it does not build
        # a second board matrix.
        self.assertIn(
            "github.event_name != 'schedule'", minimal["jobs"]["pr_boards"]["if"]
        )
        # A merge group has no board plan and so no consumer of the binary:
        # neither the compile nor its runner lease may start there.
        self.assertNotIn("merge_group", plan_if)
        self.assertIn(
            "needs.board_plan.result == 'success'",
            minimal["jobs"]["fbuild_bin"]["if"],
        )
        self.assertNotIn("merge_group", minimal["jobs"]["pool"]["if"])
        # The decision itself stays a push-only shadow: the writer run is what
        # makes enforcement legal, so it can never skip on its own reuse.
        self.assertEqual(
            "github.event_name == 'push' && github.ref == 'refs/heads/main'",
            minimal["jobs"]["reuse_decision"]["if"],
        )

    def test_labeled_tiers_follow_head_sha_and_invalidate_removed_labels(self):
        minimal = self.load("ci-minimal.yml")
        self.assertEqual(
            ["opened", "labeled", "unlabeled", "synchronize", "reopened"],
            minimal[True]["pull_request"]["types"],
        )
        for tier in ("test", "full"):
            with self.subTest(tier=tier):
                workflow = self.load(f"ci-{tier}.yml")
                self.assertNotIn("pull_request", workflow[True])
                selected = minimal["jobs"][tier]
                self.assertIn(f"'ci-{tier}'", selected["if"])
                self.assertEqual(f"./.github/workflows/ci-{tier}.yml", selected["uses"])
                self.assertEqual(
                    "${{ github.event.pull_request.head.sha }}",
                    selected["with"]["candidate_sha"],
                )
                if tier == "test":
                    self.assertIn(
                        "!contains(github.event.pull_request.labels.*.name, 'ci-full')",
                        selected["if"],
                    )
                self.assertTrue(
                    workflow[True]["workflow_dispatch"]["inputs"]["candidate_sha"][
                        "required"
                    ]
                )
                self.assertTrue(
                    workflow[True]["workflow_call"]["inputs"]["candidate_sha"][
                        "required"
                    ]
                )
                self.assertIn(
                    "github.event.pull_request.head.sha",
                    workflow["jobs"]["verify"]["steps"][0]["with"]["ref"],
                )
                verify_step = workflow["jobs"]["verify"]["steps"][1]
                self.assertEqual(
                    "${{ github.sha }}", verify_step["env"]["WORKFLOW_SHA"]
                )
                self.assertIn('"$CANDIDATE_SHA" != "$WORKFLOW_SHA"', verify_step["run"])
                self.assertIn("always()", workflow["jobs"]["coverage"]["if"])
                self.assertIn(
                    "complete=false", workflow["jobs"]["coverage"]["steps"][0]["run"]
                )
                self.assertNotIn("invalidate", workflow["jobs"])
                self.assertEqual(
                    ["verify", "fbuild_bin"], workflow["jobs"]["boards"]["needs"]
                )
                self.assertEqual(
                    "fbuild-bin-linux-debug",
                    workflow["jobs"]["boards"]["with"]["fbuild-artifact"],
                )
                self.assertEqual(
                    "${{ needs.verify.outputs.candidate_sha }}",
                    workflow["jobs"]["fbuild_bin"]["steps"][0]["with"]["ref"],
                )
                self.assertEqual(
                    "${{ needs.verify.outputs.candidate_sha }}",
                    workflow["jobs"]["boards"]["with"]["checkout_ref"],
                )

    def test_docs_only_pr_skips_the_compile_lanes(self):
        """FastLED/fbuild#2413 proposal 3: a documentation-only PR costs no build.

        `ci-minimal.yml` used to compile and Dylint every PR, so a README edit
        paid the same hosted Linux build as a Rust change. The path selector
        (`ci/select_boards.py --docs-only`) reads the same diff the board matrix
        reads, and only a KNOWN all-documentation diff may skip. Every skip is
        an output of a selector job, never a fan-out: `!cancelled()` keeps the
        gated job running on the events where the selector itself is skipped
        (merge queue, `ci-test`/`ci-full` tiers), where the output is empty.
        """
        minimal = self.load("ci-minimal.yml")["jobs"]
        plan = minimal["board_plan"]
        self.assertEqual(
            "${{ steps.select.outputs.docs_only }}", plan["outputs"]["docs_only"]
        )
        run = plan["steps"][-1]["run"]
        self.assertIn("--docs-only", run)
        # A push to main re-proves the tree: it may never skip on a path.
        self.assertIn("docs_only=false", run)
        self.assertIn('echo "docs_only=$docs_only" >> "$GITHUB_OUTPUT"', run)
        for job in ("linux", "dylint"):
            with self.subTest(job=job):
                condition = minimal[job]["if"]
                self.assertIn("board_plan", minimal[job]["needs"])
                self.assertIn("needs.board_plan.outputs.docs_only != 'true'", condition)
                self.assertIn("!cancelled()", condition)
        # The selector must answer from the selector module, not from a second
        # path filter that could drift from it.
        self.assertIn("board_plan", minimal["selected-coverage"]["needs"])
        coverage = minimal["selected-coverage"]["steps"][0]
        self.assertEqual(
            "${{ needs.board_plan.outputs.docs_only }}", coverage["env"]["DOCS_ONLY"]
        )
        self.assertIn('test "$DOCS_ONLY" = true', coverage["run"])
        # A merge-queue or labeled-tier run gets no board_plan output at all, so
        # the gate must fail closed on an empty DOCS_ONLY.
        self.assertNotIn("DOCS_ONLY != 'false'", coverage["run"])

    def test_board_jobs_survive_a_skipped_pool_selector(self):
        # `pool` is skipped on every pull request. GitHub then skips each job
        # below it, also through `fbuild_bin`, unless that job's own `if:` calls
        # a status function: no PR built its selected boards from 72591c88 on.
        for name, job_id, sources in (
            ("ci-minimal.yml", "pr_boards", ("board_plan", "fbuild_bin")),
            ("ci-full.yml", "boards", ("verify", "fbuild_bin")),
            ("ci-test.yml", "boards", ("verify", "fbuild_bin")),
            ("nightly-platforms.yml", "dispatch", ("plan", "fbuild_bin")),
        ):
            job = self.load(name)["jobs"][job_id]
            with self.subTest(workflow=name, job=job_id):
                self.assertEqual(set(sources), set(job["needs"]))
                condition = str(job.get("if"))
                self.assertIn("!cancelled()", condition)
                # The status function drops the implicit success(), so the
                # jobs whose outputs this one reads are named instead.
                for source in sources:
                    self.assertIn(f"needs.{source}.result == 'success'", condition)

    def test_selected_coverage_requires_every_requested_tier(self):
        minimal = self.load("ci-minimal.yml")
        job = minimal["jobs"]["selected-coverage"]
        self.assertEqual(
            {"board_plan", "linux", "test", "full", "pr_boards"}, set(job["needs"])
        )
        self.assertIn("always()", job["if"])
        script = job["steps"][0]["run"]
        base = {
            **os.environ,
            "LINUX": "success",
            "TEST_SELECTED": "false",
            "TEST_RESULT": "skipped",
            "FULL_SELECTED": "false",
            "FULL_RESULT": "skipped",
            "FULL_COVERAGE": "",
            "PR_BOARDS": "skipped",
            "BOARD_MATRIX": "",
            "EVENT_NAME": "pull_request",
            "DOCS_ONLY": "",
        }
        selected = '[{"env_name": "uno"}]'
        cases = [
            ({}, 0),
            ({"BOARD_MATRIX": "[]"}, 0),
            ({"BOARD_MATRIX": selected}, 1),
            ({"BOARD_MATRIX": selected, "PR_BOARDS": "success"}, 0),
            ({"BOARD_MATRIX": selected, "PR_BOARDS": "failure"}, 1),
            ({"BOARD_MATRIX": selected, "EVENT_NAME": "schedule"}, 0),
            ({"BOARD_MATRIX": selected, "EVENT_NAME": "push"}, 0),
            ({"BOARD_MATRIX": selected, "EVENT_NAME": "workflow_dispatch"}, 1),
            ({"BOARD_MATRIX": "", "EVENT_NAME": "merge_group"}, 0),
            (
                {
                    "BOARD_MATRIX": selected,
                    "EVENT_NAME": "push",
                    "PR_BOARDS": "failure",
                },
                1,
            ),
            ({"TEST_SELECTED": "true", "TEST_RESULT": "skipped"}, 1),
            (
                {"TEST_SELECTED": "true", "TEST_RESULT": "success", "LINUX": "skipped"},
                0,
            ),
            ({"FULL_SELECTED": "true", "FULL_RESULT": "skipped"}, 1),
            (
                {
                    "FULL_SELECTED": "true",
                    "FULL_RESULT": "success",
                    "FULL_COVERAGE": "false",
                },
                1,
            ),
            (
                {
                    "FULL_SELECTED": "true",
                    "FULL_RESULT": "success",
                    "FULL_COVERAGE": "true",
                    "LINUX": "skipped",
                },
                0,
            ),
            (
                {
                    "TEST_SELECTED": "true",
                    "TEST_RESULT": "skipped",
                    "FULL_SELECTED": "true",
                    "FULL_RESULT": "success",
                    "FULL_COVERAGE": "true",
                    "LINUX": "skipped",
                },
                0,
            ),
            ({"LINUX": "failure"}, 1),
            ({"LINUX": "skipped"}, 1),
            # A documentation-only PR skips the Linux build on purpose; nothing
            # else may turn a skipped Linux job into a complete tier.
            ({"LINUX": "skipped", "DOCS_ONLY": "true"}, 0),
            ({"LINUX": "skipped", "DOCS_ONLY": "false"}, 1),
            ({"LINUX": "skipped", "DOCS_ONLY": "true", "PR_BOARDS": "failure"}, 1),
            ({"PR_BOARDS": "success"}, 0),
            ({"PR_BOARDS": "failure"}, 1),
            ({"PR_BOARDS": "cancelled"}, 1),
        ]
        for overrides, expected in cases:
            with self.subTest(overrides=overrides):
                result = subprocess.run(
                    ["bash", "-e", "-c", script],
                    env={**base, **overrides},
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(expected, result.returncode)

    def test_full_coverage_sentinel_and_release_gate(self):
        full = self.load("ci-full.yml")
        self.assertEqual(
            {
                "verify",
                "boards",
                "linux",
                "windows",
                "macos",
                "dylint",
                "acceptance",
                "bench",
                "qemu",
                "validate_boards",
                "crate_gate",
            },
            set(full["jobs"]["coverage"]["needs"]),
        )
        self.assertEqual(
            "${{ jobs.coverage.outputs.complete }}",
            full[True]["workflow_call"]["outputs"]["coverage"]["value"],
        )
        script = full["jobs"]["coverage"]["steps"][0]["run"]
        env = {**os.environ, "EVENT_NAME": "workflow_call", "LABEL_PRESENT": "false"}
        env.update(
            {
                key: "success"
                for key in (
                    "VERIFY",
                    "BOARDS",
                    "LINUX",
                    "WINDOWS",
                    "MACOS",
                    "DYLINT",
                    "ACCEPTANCE",
                    "BENCH",
                    "QEMU",
                    "VALIDATE_BOARDS",
                    "CRATE_GATE",
                )
            }
        )
        with tempfile.NamedTemporaryFile() as output:
            env["GITHUB_OUTPUT"] = output.name
            for missing in ("VALIDATE_BOARDS", "CRATE_GATE"):
                with self.subTest(missing=missing):
                    result = subprocess.run(
                        ["bash", "-e", "-c", script],
                        env={**env, missing: "skipped"},
                        capture_output=True,
                        text=True,
                    )
                    self.assertNotEqual(0, result.returncode)
            self.assertNotIn("complete=true", output.read().decode())
        release = self.load("release-auto.yml")
        self.assertEqual(
            "${{ needs.prepare.outputs.release_ref }}",
            release["jobs"]["full-ci"]["with"]["candidate_sha"],
        )
        self.assertEqual(
            {"macos-15-intel", "macos-15"},
            {
                cell["runner"]
                for cell in release["jobs"]["macos-release-smoke"]["strategy"][
                    "matrix"
                ]["include"]
            },
        )
        self.assertIn("macos-release-smoke", release["jobs"]["publish"]["needs"])
        self.assertIn("macos-release-smoke", release["jobs"]["build-pypi"]["needs"])
        for job in ("publish", "publish-pypi"):
            self.assertIn(
                "needs.full-ci.outputs.coverage == 'true'", release["jobs"][job]["if"]
            )

    def test_release_publication_waits_for_full_validation(self):
        release = self.load("release-auto.yml")
        full = release["jobs"]["full-ci"]
        self.assertEqual("./.github/workflows/ci-full.yml", full["uses"])
        self.assertEqual(
            "${{ needs.prepare.outputs.release_ref }}", full["with"]["candidate_sha"]
        )
        self.assertEqual(
            "${{ needs.prepare.outputs.release_ref }}",
            release["jobs"]["build"]["with"]["ref"],
        )
        prepare_script = next(
            step["run"]
            for step in release["jobs"]["prepare"]["steps"]
            if step.get("id") == "prepare"
        )
        self.assertIn("git rev-parse 'FETCH_HEAD^{commit}'", prepare_script)
        self.assertIn('[[ ! "$release_ref" =~ ^[0-9a-f]{40}$ ]]', prepare_script)
        self.assertIn("full-ci", release["jobs"]["publish"]["needs"])
        self.assertIn("full-ci", release["jobs"]["publish-pypi"]["needs"])

    def test_release_requires_explicit_exact_candidate(self):
        release = self.load("release-auto.yml")
        events = release[True]
        self.assertNotIn("push", events)
        self.assertNotIn("pull_request", events)
        self.assertTrue(
            events["workflow_dispatch"]["inputs"]["candidate_sha"]["required"]
        )
        self.assertEqual(
            "${{ inputs.candidate_sha }}",
            release["jobs"]["prepare"]["steps"][0]["with"]["ref"],
        )
        prepare_script = next(
            step["run"]
            for step in release["jobs"]["prepare"]["steps"]
            if step.get("id") == "prepare"
        )
        self.assertIn('[[ ! "$CANDIDATE_SHA" =~ ^[0-9a-f]{40}$ ]]', prepare_script)
        self.assertIn('"$CANDIDATE_SHA" != "$WORKFLOW_SHA"', prepare_script)
        prepare_step = next(
            step
            for step in release["jobs"]["prepare"]["steps"]
            if step.get("id") == "prepare"
        )
        self.assertEqual("${{ github.sha }}", prepare_step["env"]["WORKFLOW_SHA"])
        self.assertIn('if [ "$commit_sha" != "$CANDIDATE_SHA" ]', prepare_script)
        self.assertNotIn(
            'if [ "${GITHUB_EVENT_NAME}" != "workflow_dispatch" ]', prepare_script
        )

    def test_publication_uses_software_validation_without_hardware_gate(self):
        release = self.load("release-auto.yml")
        self.assertNotIn("runtime-coverage", release["jobs"])
        self.assertEqual({"contents": "read"}, release["permissions"])
        self.assertEqual("prepare", release["jobs"]["build"]["needs"])
        self.assertEqual("prepare", release["jobs"]["full-ci"]["needs"])
        self.assertNotIn(
            "runtime_coverage", release[True]["workflow_dispatch"]["inputs"]
        )
        for job in ("publish", "build-pypi", "publish-pypi"):
            self.assertIn("full-ci", release["jobs"][job]["needs"])
            self.assertIn(
                "needs.full-ci.outputs.coverage == 'true'", release["jobs"][job]["if"]
            )
            self.assertNotIn("runtime-coverage", release["jobs"][job]["needs"])
        self.assertEqual(
            {"contents": "write", "attestations": "write", "id-token": "write"},
            release["jobs"]["publish"]["permissions"],
        )
        self.assertEqual(
            {"contents": "read", "attestations": "write", "id-token": "write"},
            release["jobs"]["build"]["permissions"],
        )
        self.assertEqual(
            {"contents": "read", "id-token": "write"},
            release["jobs"]["publish-pypi"]["permissions"],
        )

    def test_board_workflows_pass_only_declared_template_inputs(self):
        """A reusable workflow rejects an undeclared input at run startup.

        Every `build-*.yml` entry point forwards its board configuration to
        `template_build.yml`, and GitHub fails the whole run before the first
        step when a caller passes an input the callee does not declare (or
        omits a required one). Nothing read the two lists together, so a new
        optional input -- like the package cache below -- could be added to
        the template and dropped by the one board that needs it, silently
        leaving that board on the uncached path.
        """
        declared = self.load("template_build.yml")[True]["workflow_call"]["inputs"]
        required = {name for name, spec in declared.items() if spec.get("required")}
        callers = 0
        for workflow in sorted(render_workflows.WORKFLOWS_DIR.glob("build-*.yml")):
            for job_name, job in self.load(workflow.name)["jobs"].items():
                if job.get("uses") != "./.github/workflows/template_build.yml":
                    continue
                callers += 1
                passed = set(job.get("with") or {})
                self.assertEqual(
                    set(),
                    passed - set(declared),
                    f"{workflow.name}:{job_name} passes undeclared template inputs",
                )
                self.assertEqual(
                    set(),
                    required - passed,
                    f"{workflow.name}:{job_name} omits required template inputs",
                )
        # A glob that matches nothing would satisfy every assertion above.
        self.assertGreater(callers, 50)

    def test_vendor_package_cache_is_opted_in_whole(self):
        """Half a package cache is worse than none: it restores nothing useful.

        `package-cache-path`/`package-cache-hash-files` only work as a pair --
        the key hashes the file that pins the package's URL and checksum, so a
        board that sets one alone either cannot form a key or (with a
        restore-keys fallback) restores a different vendor archive under the
        pinned name. teknic.com lost the ClearCore core for a gate run on
        2026-11-07 (FastLED/fbuild#1463 is the earlier loss), which is why that
        board is the one opt-in.
        """
        steps = self.load("template_build.yml")["jobs"]["build"]["steps"]
        restore = next(
            step for step in steps if step.get("id") == "board-package-cache"
        )
        save = next(
            step for step in steps if step.get("name") == "Save board package cache"
        )
        for step in (restore, save):
            key = step["with"]["key"]
            self.assertIn("hashFiles(inputs.package-cache-hash-files)", key)
            self.assertIn("${{ inputs.env-name }}", key)
            self.assertNotIn("restore-keys", step["with"])
        self.assertIn("inputs.package-cache-path", restore["if"])
        self.assertIn("always()", save["if"])
        self.assertIn("cache-hit != 'true'", save["if"])

        board_cache = {
            board["workflow"]: board["package_cache"]
            for board in render_workflows.load_sot()["boards"]
            if board.get("package_cache")
        }
        self.assertEqual({"build-clearcore.yml"}, set(board_cache))
        root = render_workflows.WORKFLOWS_DIR.parents[1]
        for workflow, cache in board_cache.items():
            passed = self.load(workflow)["jobs"]["build"]["with"]
            self.assertEqual(cache["path"], passed["package-cache-path"])
            self.assertEqual(cache["hash_files"], passed["package-cache-hash-files"])
            # The downloader only skips its fetch when the installed tree sits
            # at {cache_root}/platforms/<stem>/<hash>/<version> with the
            # `.install_complete` sentinel, and the runners' root is prod.
            self.assertTrue(cache["path"].startswith("~/.fbuild/prod/cache/platforms/"))
            pinned = (root / cache["hash_files"]).read_text()
            # The pinning file must actually pin: a URL and a sha256 literal.
            self.assertIn("https://", pinned)
            self.assertRegex(pinned, r"\b[0-9a-f]{64}\b")

            # A pull request and a merge-queue entry run the board MATRIX, not
            # build-<board>.yml, and those jobs pass template inputs from
            # matrix values -- a cache that only the per-board workflow sets
            # never reaches the jobs that gate the merge. Carry it on the
            # matrix too, in every tier.
            expected = {
                "package_cache_path": cache["path"],
                "package_cache_hash_files": cache["hash_files"],
            }
            for matrix_job, workflow_file in (
                ("pr_boards", "ci-minimal.yml"),
                ("boards", "ci-test.yml"),
                ("boards", "ci-full.yml"),
            ):
                with self.subTest(matrix_job=f"{workflow_file}:{matrix_job}"):
                    passed = self.load(workflow_file)["jobs"][matrix_job]["with"]
                    self.assertEqual(
                        "${{ matrix.package_cache_path }}", passed["package-cache-path"]
                    )
                    self.assertEqual(
                        "${{ matrix.package_cache_hash_files }}",
                        passed["package-cache-hash-files"],
                    )
            include = self.load("ci-full.yml")["jobs"]["boards"]["strategy"]["matrix"][
                "include"
            ]
            entry = next(row for row in include if row["workflow"] == workflow)
            for key, value in expected.items():
                self.assertEqual(value, entry[key], f"ci-full board matrix {key}")

        # The renderer must refuse a half record instead of emitting half a pair.
        for broken in (
            {"path": "~/.fbuild/prod/cache/platforms/x", "note": "n"},
            {"path": "/elsewhere", "hash_files": "Cargo.toml", "note": "n"},
        ):
            with self.subTest(broken=broken), self.assertRaises(ValueError):
                render_workflows.validate_source_paths(
                    {
                        "families": {},
                        "boards": [{"workflow": "x.yml", "package_cache": broken}],
                    },
                    [],
                )

    # --- Dell persistent cache wiring (FastLED/fbuild#2410 AC2) -------------
    #
    # A Dell forge-pool slot mounts /opt/forge-cache but the daemon wrote its
    # cache into an ephemeral $HOME, so every board job re-downloaded its
    # toolchain (ESP32 Dev: 697s of install there against 103s hosted). The
    # workflow has to export the persistent root, keep the daemon-owned sweeps
    # off -- sibling slots share that root -- and stop spending GHA cache time
    # on a directory the build no longer reads.

    DELL_CACHE_CONTRACTS = (
        "FBUILD_CACHE_DIR=$root/cache",
        "FBUILD_CACHE_HIGH_WATERMARK=30G",
        "FBUILD_CACHE_INSTALLED_BUDGET=20G",
        "FBUILD_CACHE_ARCHIVE_BUDGET=10G",
        "FBUILD_INSTALL_LOCK_STALE_SECS=600",
        "FBUILD_DISABLE_BACKGROUND_GC=1",
        "FBUILD_ZCCACHE_ROOT=$zccache",
    )

    def assert_dell_cache_step(self, workflow, job_name):
        steps = workflow["jobs"][job_name]["steps"]
        matches = [
            step
            for step in steps
            if step.get("name") == "Configure the persistent runner cache"
        ]
        self.assertEqual(1, len(matches), f"{job_name} must configure the cache once")
        step = matches[0]
        self.assertIn("runner.environment == 'self-hosted'", step["if"])
        self.assertIn("runner.os == 'Linux'", step["if"])
        for contract in self.DELL_CACHE_CONTRACTS:
            self.assertIn(contract, step["run"])
        # One SHARED index root, one zccache root PER SLOT: the embedded
        # zccache holds an exclusive writer lock per root.
        self.assertIn(
            'shared="${FBUILD_WORKFLOW_SHARED_ROOT:-/opt/forge-cache}"',
            step["run"],
        )
        self.assertIn(
            'slots="${FBUILD_WORKFLOW_SLOTS_ROOT:-/var/cache/obs-runner/slots}"',
            step["run"],
        )
        # The shared root is PROBED, never assumed: a root-owned
        # /opt/forge-cache must fall back, not fail the job (#2492).
        self.assertIn('mkdir -p "$shared/fbuild/cache" 2>/dev/null', step["run"])
        self.assertIn("no writable persistent cache on this runner", step["run"])

    def test_self_hosted_board_builds_use_the_persistent_cache(self):
        workflow = self.load("template_build.yml")
        self.assert_dell_cache_step(workflow, "build")
        steps = workflow["jobs"]["build"]["steps"]
        toolchain = next(
            step for step in steps if step.get("name") == "Restore fbuild toolchains"
        )
        self.assertIn("runner.environment != 'self-hosted'", toolchain["if"])
        artifacts = next(
            step
            for step in steps
            if step.get("name") == "Restore platform build artifacts"
        )
        self.assertEqual("runner.environment != 'self-hosted'", artifacts["if"])

    def test_self_hosted_acceptance_gates_use_the_persistent_cache(self):
        self.assert_dell_cache_step(self.load("acceptance-205.yml"), "acceptance")

    def test_the_cache_step_survives_a_root_owned_persistent_root(self):
        """The step must never fail a board job on a permissions surprise.

        Every core board lane went red at 452d60fa because the step assumed
        /opt/forge-cache was writable and its `mkdir` exited 1 (#2492). Run
        the real block against temp roots and assert all three outcomes.
        """
        step = next(
            step
            for step in self.load("template_build.yml")["jobs"]["build"]["steps"]
            if step.get("name") == "Configure the persistent runner cache"
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            shared = tmp_path / "shared"
            slots = tmp_path / "slots"
            locked = tmp_path / "locked"
            for path in (shared, slots, locked):
                path.mkdir()
            if os.geteuid() == 0:
                self.skipTest("root can write a 0555 directory")
            locked.chmod(0o555)

            def run_block(
                shared_root: pathlib.Path, slots_root: pathlib.Path
            ) -> tuple[int, dict[str, str]]:
                env_file = tmp_path / "github_env"
                env_file.write_text("")
                result = subprocess.run(
                    ["bash", "-e", "-c", step["run"]],
                    env={
                        **os.environ,
                        "GITHUB_ENV": str(env_file),
                        "FBUILD_WORKFLOW_SHARED_ROOT": str(shared_root),
                        "FBUILD_WORKFLOW_SLOTS_ROOT": str(slots_root),
                        "FORGE_SLOT_NAME": "slot-a",
                        "RUNNER_NAME": "runner-a",
                    },
                    capture_output=True,
                    text=True,
                )
                values: dict[str, str] = {}
                for line in env_file.read_text().splitlines():
                    key, _, value = line.partition("=")
                    values[key] = value
                return result.returncode, values

            # 1. A writable shared root wins, with the slot's own zccache root.
            code, env = run_block(shared, slots)
            self.assertEqual(0, code)
            self.assertEqual(f"{shared}/fbuild/cache", env["FBUILD_CACHE_DIR"])
            self.assertEqual(
                f"{slots}/slot-a/fbuild-zccache", env["FBUILD_ZCCACHE_ROOT"]
            )

            # 2. A root-owned shared root (the 452d60fa shape) falls back to the
            # runner's own slot cache instead of failing the job.
            code, env = run_block(locked, slots)
            self.assertEqual(0, code)
            self.assertEqual(
                f"{slots}/slot-a/fbuild-cache/cache", env["FBUILD_CACHE_DIR"]
            )

            # 3. Nothing writable: keep the ephemeral default and still pass.
            code, env = run_block(tmp_path / "absent", locked)
            self.assertEqual(0, code)
            self.assertEqual({}, env)

    def test_the_daemon_entry_calls_both_cache_maintenance_spawns(self):
        """The policy is unit-tested; this guards the CALL SITE.

        `cache_maintenance::plan()` is only a decision. Deleting either spawn
        call in `run()` would leave every unit test green and quietly
        re-enable a sweep over a cache root shared with sibling slots, and
        dropping the `operation_in_progress` argument would leave the sweep
        running over a tree a live build is using (#2556) -- also green.
        """
        entry = (
            render_workflows.REPO
            / "crates"
            / "fbuild-daemon"
            / "src"
            / "bin"
            / "entry"
            / "mod.rs"
        ).read_text()
        self.assertIn("cache_maintenance::plan_from_env()", entry)
        self.assertIn("spawn_startup_reconciliation(maintenance)", entry)
        # Tolerant of wrapping: the call grew a third argument (#2556), and a
        # formatter may split it across lines at any point.
        call = re.search(r"spawn_periodic_gc\((?:[^()]|\([^()]*\))*\)", entry)
        if call is None:
            self.fail("the 5-minute background GC loop is no longer spawned")
        arguments = call.group(0)
        self.assertIn("maintenance", arguments)
        self.assertIn("context.gc_mutex.clone()", arguments)
        # The whole point of #2556: the sweep must see live operations.
        self.assertIn("context.operation_in_progress.clone()", arguments)

    def test_called_workflows_fit_inside_their_callers_grant(self):
        workflows = {
            path.name: self.load(path.name)
            for path in render_workflows.WORKFLOWS_DIR.glob("*.yml")
        }
        failures = called_workflow_failures(workflows)
        self.assertEqual([], failures, "\n".join(failures))


if __name__ == "__main__":
    unittest.main()
