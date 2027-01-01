#!/usr/bin/env python3
"""Dispatch the per-board workflows with a bounded number in flight.

nightly-platforms.yml dispatches every board as its own run, because a README
badge follows the runs of its own `build-<board>.yml` file. Dispatched all at
once, a sweep asked for ~80 self-hosted slots together and other repositories
on the same pool waited behind it. This keeps at most `--max-in-flight` board
runs alive and dispatches the next one when one of them finishes. Every board
is still dispatched; only the order in time changes.

The waiting happens on the calling job, which runs on a GitHub-hosted runner.
Standard library and `gh` only.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone

# One list call per poll: the repository token allows 1000 requests an hour.
POLL_SECONDS = 30


@dataclass(frozen=True)
class Run:
    id: int
    completed: bool


def parse_run_id(body: str) -> int | None:
    return int(json.loads(body)["workflow_run_id"]) if body.strip() else None


def parse_run(body: str) -> Run:
    run = json.loads(body)
    return Run(int(run["id"]), run["status"] == "completed")


def parse_runs(body: str) -> list[Run]:
    return [
        Run(int(run["id"]), run["status"] == "completed")
        for run in json.loads(body)["workflow_runs"]
    ]


def parse_workflows(text: str) -> list[str]:
    return [str(name) for name in json.loads(text)]


def gh_api(args: list[str]) -> str:
    return subprocess.run(
        ["gh", "api", *args], capture_output=True, text=True, check=True, timeout=60
    ).stdout


def dispatch(
    api, repo: str, workflow: str, ref: str, inputs: dict[str, str]
) -> int | None:
    """Dispatch one workflow. Returns its run id, or None if GitHub gave none."""
    args = [
        "-X",
        "POST",
        f"repos/{repo}/actions/workflows/{workflow}/dispatches",
        "-f",
        f"ref={ref}",
        "-F",
        "return_run_details=true",
    ]
    for key, value in inputs.items():
        args += ["-f", f"inputs[{key}]={value}"]
    return parse_run_id(api(args))


def finished(api, repo: str, run_ids: set[int], since: str) -> set[int]:
    """The members of `run_ids` that have completed."""
    listed = parse_runs(
        api(
            [
                "-X",
                "GET",
                f"repos/{repo}/actions/runs",
                "-f",
                "event=workflow_dispatch",
                "-f",
                f"created=>={since}",
                "-F",
                "per_page=100",
            ]
        )
    )
    done = {run.id: run.completed for run in listed}
    for run_id in run_ids - done.keys():
        # Pushed off the first page by other dispatches: ask for it directly.
        done[run_id] = parse_run(api([f"repos/{repo}/actions/runs/{run_id}"])).completed
    return {run_id for run_id in run_ids if done[run_id]}


def dispatch_all(
    workflows: list[str],
    *,
    repo: str,
    ref: str,
    inputs: dict[str, str],
    max_in_flight: int,
    api=gh_api,
    sleep=time.sleep,
) -> list[str]:
    """Dispatch every workflow. Returns the ones GitHub refused."""
    # A minute of slack for a clock that differs from GitHub's.
    since = (datetime.now(timezone.utc) - timedelta(minutes=1)).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )
    running: set[int] = set()
    failed: list[str] = []
    for workflow in workflows:
        while len(running) >= max_in_flight:
            sleep(POLL_SECONDS)
            try:
                running -= finished(api, repo, running, since)
            except (subprocess.SubprocessError, ValueError, KeyError) as error:
                print(f"::warning::could not read run states, retrying: {error}")
        try:
            run_id = dispatch(api, repo, workflow, ref, inputs)
        except (subprocess.SubprocessError, ValueError) as error:
            detail = getattr(error, "stderr", "") or error
            print(f"::error::failed to dispatch {workflow}: {detail}")
            failed.append(workflow)
            continue
        if run_id is None:
            print(f"::warning::{workflow}: no run id returned, not counted")
        else:
            running.add(run_id)
        print(f"dispatched {workflow} (run {run_id})", flush=True)
    return failed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--workflows", required=True, help="JSON array of file names")
    parser.add_argument("--fbuild-run-id", required=True)
    parser.add_argument("--checkout-ref", required=True)
    parser.add_argument("--max-in-flight", type=int, required=True)
    args = parser.parse_args()
    if args.max_in_flight < 1:
        parser.error("--max-in-flight must be at least 1")
    failed = dispatch_all(
        parse_workflows(args.workflows),
        repo=args.repo,
        ref=args.ref,
        inputs={
            "fbuild-run-id": args.fbuild_run_id,
            "checkout_ref": args.checkout_ref,
        },
        max_in_flight=args.max_in_flight,
    )
    if failed:
        print(f"failed to dispatch: {' '.join(failed)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
