"""Contract checks for the generated fractional CI entry points."""

import unittest
import os
import shlex
import subprocess
import tempfile
import tomllib

import yaml

from ci import render_workflows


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
            "soldr cargo run -p fbuild-cli --bin fbuild -- install",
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
        self.assertEqual(
            2, script.count("soldr cargo run -p fbuild-cli --bin fbuild -- install")
        )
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
            "soldr cargo run -p fbuild-cli --bin fbuild -- install",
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
        self.assertEqual(
            2, script.count("soldr cargo run -p fbuild-cli --bin fbuild -- install")
        )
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
        steps = self.load("ci-minimal.yml")["jobs"]["verify"]["steps"]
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
        # Run the generated shell decision itself. A refused attestation must
        # report a warning on a PR; dispatch does not require one.
        script = "uvx() { return 7; }\n" + verifier["run"]
        for event, expected in (("pull_request", 0), ("workflow_dispatch", 0)):
            with self.subTest(event=event), tempfile.TemporaryFile() as stream:
                result = subprocess.run(
                    ["bash", "-e", "-c", script],
                    env={
                        **os.environ,
                        "GATE_EVENT": event,
                        "CI_LINT_SOURCE": verifier["env"]["CI_LINT_SOURCE"],
                    },
                    stdout=stream,
                    stderr=stream,
                )
                self.assertEqual(expected, result.returncode)

    def test_ubuntu_build_cache_writers_receive_final_job_status(self):
        jobs = self.load("check-ubuntu.yml")["jobs"]
        for job_id in ("check", "python-facade-tests"):
            steps = [
                step
                for step in jobs[job_id]["steps"]
                if "zackees/setup-soldr@" in step.get("uses", "")
            ]
            self.assertEqual(1, len(steps))
            self.assertEqual("${{ job.status }}", steps[0]["with"].get("job-status"))
            self.assertEqual(
                "${{ job.status == 'failure' && steps.tests.outputs.assertion_failure_only == 'true' }}",
                steps[0]["with"].get("save-on-failure"),
            )
        setup = next(
            step
            for step in jobs["check"]["steps"]
            if "zackees/setup-soldr@" in step.get("uses", "")
        )
        self.assertEqual("check-ubuntu-py312-v1", setup["with"]["cache-key-suffix"])

    def test_local_gate_keeps_required_ubuntu_commands_and_shadow_verification(self):
        minimal = self.load("ci-minimal.yml")["jobs"]
        verifier = minimal["verify"]
        self.assertTrue(verifier.get("continue-on-error"))
        self.assertTrue(
            any(
                "local-gate verify" in step.get("run", "") for step in verifier["steps"]
            )
        )
        for job_id in ("linux", "board_plan", "test", "full", "reuse_decision"):
            self.assertNotIn("verify", minimal[job_id].get("needs", []))
        jobs = self.load("check-ubuntu.yml")["jobs"]
        for job_id, command in (
            ("check", "soldr cargo clippy --workspace --all-targets -- -D warnings"),
            ("check", "soldr cargo test --workspace"),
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
            if command == "soldr cargo test --workspace":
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

    def test_dylint_call_is_skipped_only_on_a_prooft_credit(self):
        """`./push` stamps Ci-Attestation trailers; ci-minimal's `prooft` job
        judges them from the PR base and the Dylint call is skipped only when
        every dylint.yml job it would run is credited. A failed or missing
        verdict must run Dylint, never skip it."""
        minimal = self.load("ci-minimal.yml")["jobs"]
        prooft = minimal["prooft"]
        self.assertEqual(
            ["uv run --no-project python -m ci.prooft_verify"],
            [s["run"] for s in prooft["steps"] if "run" in s],
        )
        plan = next(s for s in prooft["steps"] if s.get("id") == "plan")
        self.assertEqual(
            "hashFiles('ci/prooft_verify.py') != ''",
            plan["if"],
            "a base without the verifier must not fail the job",
        )
        checkout = prooft["steps"][0]
        self.assertIn("pull_request.base.sha", checkout["with"]["ref"])
        for job in ("policy", "dylint", "gate"):
            self.assertIn(f"skip_{job}", prooft["outputs"])
        dylint = minimal["dylint"]
        self.assertEqual(["prooft"], dylint["needs"])
        condition = dylint["if"]
        self.assertIn("!cancelled()", condition)
        self.assertIn("needs.prooft.result == 'success'", condition)
        for job in ("policy", "dylint", "gate"):
            self.assertIn(f"needs.prooft.outputs.skip_{job} == 'true'", condition)
        self.assertIn("prooft", minimal["ci-summary"]["needs"])
        self.assertIn("prooft", minimal["queue-cache-janitor"]["needs"])

    def load(self, name):
        # PyYAML treats `on` as a YAML 1.1 boolean; inspect its True key.
        return yaml.safe_load((render_workflows.WORKFLOWS_DIR / name).read_text())

    def test_board_workflows_have_no_independent_pr_or_main_trigger(self):
        for board in render_workflows.load_sot()["boards"]:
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
        self.assertEqual("Dylint", dylint["jobs"]["gate"]["name"])
        self.assertEqual("always()", dylint["jobs"]["gate"]["if"])
        self.assertNotIn("if", dylint["jobs"]["policy"])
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
            if step.get("uses", "").startswith("zackees/setup-soldr@")
        )
        self.assertEqual("dylint-unified-v2", setup["with"]["cache-key-suffix"])
        self.assertEqual("Dylint policy", dylint["jobs"]["policy"]["name"])
        self.assertNotIn("if", dylint["jobs"]["dylint"])
        lint_job = dylint["jobs"]["dylint"]
        self.assertEqual("ubuntu-latest", lint_job["runs-on"])
        self.assertNotIn("strategy", lint_job)
        lint_run = next(
            step["run"]
            for step in lint_job["steps"]
            if step.get("name") == "Run dylint over workspace"
        )
        # The target selection is the shared step module the local gate also runs.
        self.assertIn("python -m ci.dylint_steps workspace", lint_run)
        from ci.dylint_steps import workspace_targets

        self.assertEqual(
            [
                "x86_64-unknown-linux-gnu",
                "x86_64-pc-windows-msvc",
                "x86_64-apple-darwin",
            ],
            workspace_targets(False, True, ["fbuild-core"]),
        )
        self.assertIn(
            "inputs.ref != ''",
            next(
                step
                for step in lint_job["steps"]
                if step.get("name") == "Run dylint over workspace"
            )["env"]["FULL_TARGETS"],
        )
        # Soldr provisions the cross-target rust-std itself (zackees/soldr#3426);
        # the temporary explicit `rustup target add` bridge must stay gone (#1527).
        self.assertNotIn(
            "rustup target add",
            "\n".join(step.get("run", "") for step in lint_job["steps"]),
        )
        setup = next(
            step
            for step in lint_job["steps"]
            if step.get("uses", "").startswith("zackees/setup-soldr@")
        )
        # The nightly target tree is what makes Dylint slow: a different
        # compiler from the stable build, so its check artifacts were never
        # persisted. setup-soldr's output cache (commit-free key since
        # setup-soldr#540) saves target/dylint/{libraries,target}/<nightly>-<host>;
        # it supersedes the bespoke short-path library cache and its symlink.
        self.assertIs(setup["with"]["dylint-output-cache"], True)
        # soldr < 0.9.52 rebuilt every lint library per cross target (the
        # cross-target library dir was not linked to the shared host build).
        # setup-soldr@v0 defaults to 0.9.52 since its promotion to a2c1d423
        # (which also keys this output cache by soldr version, setup-soldr#678),
        # so the floating tag is used as-is: no RUST-013 version pin.
        self.assertEqual("zackees/setup-soldr@v0", setup["uses"])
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
            if step.get("name") == "Test Dylint libraries"
        )
        self.assertIn("git diff --quiet FETCH_HEAD HEAD -- dylints", ui_tests["run"])
        gate = dylint["jobs"]["gate"]
        self.assertEqual("Dylint", gate["name"])
        self.assertEqual({"policy", "dylint"}, set(gate["needs"]))
        self.assertIn("always()", gate["if"])
        self.assertIn("needs.dylint.result", gate["steps"][0]["env"]["FULL_DYLINT"])
        gate_script = gate["steps"][0]["run"]
        for policy_result, dylint_result, expected in (
            ("success", "success", 0),
            ("failure", "success", 1),
            ("success", "failure", 1),
            ("success", "skipped", 1),
        ):
            with self.subTest(policy=policy_result, dylint=dylint_result):
                result = subprocess.run(
                    ["bash", "-e", "-c", gate_script],
                    env={
                        **os.environ,
                        "POLICY": policy_result,
                        "FULL_DYLINT": dylint_result,
                    },
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(expected, result.returncode)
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
        for job, workflow_name in (
            ("fmt", "fmt.yml"),
            ("validate_boards", "validate-boards.yml"),
            ("crate_gate", "crate-gate.yml"),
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
            if workflow_name == "fmt.yml":
                self.assertEqual(
                    "${{ inputs.ref || github.event.pull_request.head.sha }}",
                    jobs["fmt"]["steps"][0]["with"]["ref"],
                )
            else:
                self.assertEqual(
                    "${{ inputs.ref }}",
                    next(iter(jobs.values()))["steps"][0]["with"]["ref"],
                )
            self.assertIn(
                "inputs.ref != ''", self.load(workflow_name)["concurrency"]["group"]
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
        self.assertEqual({"plan", "fbuild_bin", "dispatch"}, set(nightly["jobs"]))
        self.assertEqual(["main"], nightly[True]["push"]["branches"])
        self.assertIn("schedule", nightly[True])
        self.assertIn("select_boards.py", nightly["jobs"]["plan"]["steps"][2]["run"])
        self.assertEqual("write", nightly["jobs"]["dispatch"]["permissions"]["actions"])
        run = nightly["jobs"]["dispatch"]["steps"][0]["run"]
        self.assertIn("gh workflow run", run)
        self.assertIn('fbuild-run-id="$GITHUB_RUN_ID"', run)

    def test_board_workflows_reuse_a_dispatched_fbuild_binary(self):
        for board in render_workflows.load_sot()["boards"]:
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

    def test_toolchain_cache_is_opt_in_with_a_recorded_measurement(self):
        for name, family in render_workflows.load_sot()["families"].items():
            with self.subTest(family=name):
                if family.get("toolchain_cache"):
                    self.assertIn("_toolchain_cache_why", family)

    def test_ordinary_minimal_and_opt_in_test_are_distinct(self):
        minimal = self.load("ci-minimal.yml")
        fast = self.load("ci-test.yml")
        self.assertIn("push", minimal[True])
        self.assertIn("pull_request", minimal[True])
        self.assertEqual(
            {
                "cancel-superseded",
                "verify",
                "linux",
                "glibc_floor",
                "board_plan",
                "fbuild_bin",
                "pr_boards",
                "reuse_decision",
                "test",
                "full",
                "selected-coverage",
                "queue-cache-janitor",
                "prooft",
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
            "github.event_name == 'push' || github.event_name == 'workflow_dispatch'",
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
        # Path-selected boards run only on the default PR tier.
        plan_if = minimal["jobs"]["board_plan"]["if"]
        self.assertIn("pull_request", plan_if)
        self.assertIn("ci-test", plan_if)
        self.assertIn("ci-full", plan_if)
        self.assertIn("--matrix", minimal["jobs"]["board_plan"]["steps"][-1]["run"])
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

    def test_selected_coverage_requires_every_requested_tier(self):
        minimal = self.load("ci-minimal.yml")
        job = minimal["jobs"]["selected-coverage"]
        self.assertEqual(
            {"linux", "prooft", "test", "full", "pr_boards"}, set(job["needs"])
        )
        self.assertIn("always()", job["if"])
        script = job["steps"][0]["run"]
        base = {
            **os.environ,
            "LINUX": "success",
            "LINUX_ATTESTED": "false",
            "TEST_SELECTED": "false",
            "TEST_RESULT": "skipped",
            "FULL_SELECTED": "false",
            "FULL_RESULT": "skipped",
            "FULL_COVERAGE": "",
            "PR_BOARDS": "skipped",
        }
        cases = [
            ({}, 0),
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
            ({"LINUX": "skipped", "LINUX_ATTESTED": "true"}, 0),
            ({"LINUX": "failure", "LINUX_ATTESTED": "true"}, 1),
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
                "fmt",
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
                    "FMT",
                    "VALIDATE_BOARDS",
                    "CRATE_GATE",
                )
            }
        )
        with tempfile.NamedTemporaryFile() as output:
            env["GITHUB_OUTPUT"] = output.name
            for missing in ("FMT", "VALIDATE_BOARDS", "CRATE_GATE"):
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

    def test_called_workflows_fit_inside_their_callers_grant(self):
        workflows = {
            path.name: self.load(path.name)
            for path in render_workflows.WORKFLOWS_DIR.glob("*.yml")
        }
        failures = called_workflow_failures(workflows)
        self.assertEqual([], failures, "\n".join(failures))


if __name__ == "__main__":
    unittest.main()
