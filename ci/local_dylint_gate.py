"""Prove the hosted Dylint workflow locally, extended to every shipping target.

The default runs dylint.yml's steps natively through ``ci.dylint_steps`` --
the module the workflow itself runs -- so the host's warm soldr/zccache caches
and every CPU apply. ``--via-bosn`` keeps the act-container replay that
ci-lint's replay-qualified shadow lane consumes.
"""

from __future__ import annotations

import json
import os
import platform
import subprocess
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

from ci import dylint_steps
from ci.local_gate import (
    JsonValue,
    RunProof,
    RunSelection,
    bosn_command,
    document,
    output,
    replay_concurrency,
    submitted_run_id,
    verify_run,
    wire_string,
)

SELECTION = RunSelection(
    ".github/workflows/dylint.yml",
    None,
    "workflow_dispatch",
    frozenset({"policy", "dylint", "gate"}),
    # The end-of-queue cache janitor is confined to `merge_group` by its own
    # guard, so a dispatch replay reports it explicitly skipped.
    frozenset({"queue-cache-janitor"}),
)


@dataclass(frozen=True)
class RequiredSteps:
    job: str
    names: tuple[str, ...]


REQUIRED_STEPS = (
    RequiredSteps("policy", ("Validate Dylint policy files",)),
    RequiredSteps(
        "dylint",
        (
            "Validate Dylint allowlist paths",
            "Enforce shrink-only .fbuild allowlist",
            "Validate platform-boundary ledgers",
            "Prepare prebuilt Dylint tools and driver",
            "Install rustfmt for the Dylint toolchain",
            "Check Dylint library formatting",
            "Test Dylint libraries",
            "Run dylint over workspace",
        ),
    ),
)


@dataclass(frozen=True)
class StepProof:
    job: str
    name: str
    stage: str
    status: str
    conclusion: str | None


def read_steps(raw: dict[str, JsonValue]) -> tuple[StepProof, ...]:
    tree = raw.get("tree")
    if not isinstance(tree, dict) or not isinstance(groups := tree.get("groups"), list):
        raise ValueError("Dylint proof lacks job groups")
    steps: list[StepProof] = []
    for group in groups:
        if not isinstance(group, dict) or not isinstance(
            jobs := group.get("jobs"), list
        ):
            raise ValueError("invalid Dylint job group")
        for job in jobs:
            if not isinstance(job, dict) or not isinstance(
                sections := job.get("sections"), list
            ):
                raise ValueError("Dylint proof lacks step evidence")
            job_id = wire_string(job, "job_id")
            for section in sections:
                if not isinstance(section, dict):
                    raise ValueError("invalid Dylint step evidence")
                conclusion = section.get("conclusion")
                if conclusion is not None and not isinstance(conclusion, str):
                    raise ValueError("invalid Dylint step conclusion")
                steps.append(
                    StepProof(
                        job_id,
                        wire_string(section, "name"),
                        wire_string(section, "stage"),
                        wire_string(section, "status"),
                        conclusion,
                    )
                )
    return tuple(steps)


def verify_dylint(raw: dict[str, JsonValue], workspace: Path, sha: str) -> None:
    verify_run(RunProof.from_json(raw), workspace, sha, SELECTION)
    verify_steps(read_steps(raw))


def verify_steps(steps: tuple[StepProof, ...]) -> None:
    for required in REQUIRED_STEPS:
        for name in required.names:
            matching = [
                step
                for step in steps
                if step.job == required.job
                and step.name == name
                and step.stage == "Main"
            ]
            if (
                len(matching) != 1
                or matching[0].status != "completed"
                or matching[0].conclusion != "success"
            ):
                raise ValueError(
                    f"required Dylint step did not pass: {required.job}/{name}"
                )


StepAction = Callable[[dict[str, str]], None]


@dataclass(frozen=True)
class HostStep:
    """One dylint.yml step, run natively through the shared ``ci.dylint_steps``."""

    job: str
    name: str
    action: StepAction


def prepare_host(env: dict[str, str], root: Path) -> None:
    """`soldr dylint prepare` into a gate-owned driver dir, then expose its tools.

    setup-soldr exports DYLINT_DRIVER_PATH on the hosted runner; locally the
    gate owns one under the ignored target tree so soldr stages the verified
    driver under both the qualified and short nightly names the UI runner reads.
    """
    env.setdefault(
        "DYLINT_DRIVER_PATH", str(root / "target" / "dylint-gate" / "drivers")
    )
    tool_dirs = dylint_steps.prepare(env, root)
    env["PATH"] = os.pathsep.join([*tool_dirs, env.get("PATH", "")])


def host_steps(root: Path) -> tuple[HostStep, ...]:
    """dylint.yml's policy, dylint and gate jobs with `all_targets=true`."""
    return (
        HostStep(
            "policy",
            "Validate Dylint policy files",
            lambda env: dylint_steps.validate_policy(env, root),
        ),
        HostStep(
            "dylint",
            "Validate Dylint allowlist paths",
            lambda env: dylint_steps.validate_allowlists(env, root),
        ),
        HostStep(
            "dylint",
            "Enforce shrink-only .fbuild allowlist",
            lambda env: dylint_steps.shrink_fbuild_allowlist(env, root),
        ),
        HostStep(
            "dylint",
            "Validate platform-boundary ledgers",
            lambda env: dylint_steps.validate_ledgers(env, root),
        ),
        HostStep(
            "dylint",
            "Prepare prebuilt Dylint tools and driver",
            lambda env: prepare_host(env, root),
        ),
        HostStep(
            "dylint",
            "Install rustfmt for the Dylint toolchain",
            lambda env: dylint_steps.install_rustfmt(env, root),
        ),
        HostStep(
            "dylint",
            "Check Dylint library formatting",
            lambda env: dylint_steps.check_formatting(env, root),
        ),
        HostStep(
            "dylint",
            "Test Dylint libraries",
            lambda env: dylint_steps.test_libraries(env, root),
        ),
        HostStep(
            "dylint",
            "Run dylint over workspace",
            lambda env: dylint_steps.lint_workspace(env, True, True, root),
        ),
        # The gate job only requires that the two jobs above succeeded.
        HostStep("gate", "Require successful Dylint jobs", lambda env: None),
    )


def execute_host_steps(
    steps: tuple[HostStep, ...], env: dict[str, str]
) -> tuple[StepProof, ...]:
    """Run steps in order; after a failure the rest are skipped, as in Actions."""
    proofs: list[StepProof] = []
    failed = False
    for step in steps:
        if failed:
            proofs.append(
                StepProof(step.job, step.name, "Main", "completed", "skipped")
            )
            continue
        print(f"::group::{step.job}/{step.name}", flush=True)
        started = time.monotonic()
        try:
            step.action(env)
        except (
            subprocess.CalledProcessError,
            SystemExit,
            OSError,
            ValueError,
        ) as error:
            print(
                f"dylint host gate: {step.job}/{step.name} failed: {error}",
                file=sys.stderr,
                flush=True,
            )
            failed = True
        conclusion = "failure" if failed else "success"
        print(
            f"::endgroup:: {conclusion} in {time.monotonic() - started:.1f}s",
            flush=True,
        )
        proofs.append(StepProof(step.job, step.name, "Main", "completed", conclusion))
    return tuple(proofs)


def host_proof(
    workspace: Path, sha: str, dirty: str | None, proofs: tuple[StepProof, ...]
) -> dict[str, JsonValue]:
    """A step record in the shape `read_steps` reads from a bosn report."""
    jobs: list[JsonValue] = []
    for job_id in dict.fromkeys(proof.job for proof in proofs):
        sections: list[JsonValue] = [
            {
                "name": p.name,
                "stage": p.stage,
                "status": p.status,
                "conclusion": p.conclusion,
            }
            for p in proofs
            if p.job == job_id
        ]
        jobs.append({"job_id": job_id, "sections": sections})
    return {
        "engine": "host",
        "workspace": str(workspace),
        "sha": sha,
        "dirty": dirty,
        "workflow": SELECTION.workflow,
        "event": SELECTION.event,
        "inputs": {"all_targets": "true"},
        "tree": {"groups": [{"jobs": jobs}]},
    }


def verify_host_dylint(raw: dict[str, JsonValue], workspace: Path, sha: str) -> None:
    if (
        raw.get("engine") != "host"
        or raw.get("workspace") != str(workspace)
        or raw.get("sha") != sha
        or raw.get("dirty") is not None
        or raw.get("workflow") != SELECTION.workflow
        or raw.get("event") != SELECTION.event
        or raw.get("inputs") != {"all_targets": "true"}
    ):
        raise ValueError(
            "host Dylint record does not prove this clean all-target source"
        )
    steps = read_steps(raw)
    if any(step.conclusion != "success" for step in steps):
        raise ValueError("host Dylint record includes a step that did not pass")
    verify_steps(steps)


def tree_state(workspace: Path) -> tuple[str, str]:
    def git(*args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=workspace, check=True, stdout=subprocess.PIPE, text=True
        ).stdout.strip()

    return git("rev-parse", "HEAD"), git(
        "status", "--porcelain", "--untracked-files=normal"
    )


def run_dylint_on_host(workspace: Path, sha: str) -> None:
    """Run dylint.yml's jobs natively with the host's warm soldr caches."""
    if platform.system() != "Linux" or platform.machine().lower() not in {
        "x86_64",
        "amd64",
    }:
        raise ValueError("the host Dylint lane requires a native Linux x64 host")
    if tree_state(workspace) != (sha, ""):
        raise ValueError(
            "the host Dylint lane needs a clean checkout of the proved SHA"
        )
    proofs = execute_host_steps(host_steps(workspace), dict(os.environ))
    head, status = tree_state(workspace)
    dirty = (status or None) if head == sha else f"HEAD moved to {head}"
    record = host_proof(workspace, sha, dirty, proofs)
    report = workspace / "target" / "dylint-gate" / "host-proof.json"
    report.parent.mkdir(parents=True, exist_ok=True)
    report.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    print(f"dylint host gate: step record {report}", flush=True)
    verify_host_dylint(record, workspace, sha)


def run_dylint(workspace: Path, sha: str, *, via_bosn: bool = False) -> None:
    if via_bosn:
        run_dylint_via_bosn(workspace, sha)
    else:
        run_dylint_on_host(workspace, sha)


def run_dylint_via_bosn(workspace: Path, sha: str) -> None:
    """Replay dylint.yml in bosn's act container (ci-lint's replay-qualified lane)."""
    submitted = document(
        bosn_command(
            "ci",
            "run",
            "--workspace",
            str(workspace),
            "--workflow",
            SELECTION.workflow,
            "--event",
            "workflow_dispatch",
            "--input",
            "all_targets=true",
            *replay_concurrency(),
            "--mode",
            "minimal",
            "--sha",
            sha,
            "--timeout-secs",
            "7200",
            "--json",
        )
    )
    run_id = submitted_run_id(submitted)
    print(f"bosn dispatch Dylint run: {run_id}", flush=True)
    subprocess.run(bosn_command("ci", "wait", run_id), cwd=workspace, check=True)
    report = output(bosn_command("ci", "show", run_id, "--json"))
    raw: JsonValue = json.loads(report)
    if not isinstance(raw, dict):
        raise ValueError("bosn returned a non-object Dylint report")
    verify_dylint(raw, workspace, sha)
    report_path = os.environ.get("CI_LINT_GATE_REPLAY_REPORT")
    if report_path:
        Path(report_path).write_text(report, encoding="utf-8")
