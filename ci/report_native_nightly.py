"""Open or update an issue when the nightly macOS/Windows suites did not pass.

These suites run only nightly and at release (GEN-050), so a red or never-run
nightly has to be put where people look. Anything but ``success`` counts,
including a job cancelled while it waited for a hosted runner.
"""

import json
import os
import subprocess
import sys
from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum

TITLE = "Nightly macOS/Windows suites did not pass"


class Outcome(Enum):
    """A ``needs.<job>.result`` value; anything unknown is ``MISSING``."""

    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    MISSING = "no result"

    def __str__(self) -> str:
        return self.value


@dataclass(frozen=True)
class Issue:
    number: int
    title: str


def parse_outcome(value: str) -> Outcome:
    try:
        return Outcome(value)
    except ValueError:
        return Outcome.MISSING


def parse_issues(text: str) -> list[Issue]:
    return [
        Issue(number=int(item["number"]), title=str(item["title"]))
        for item in json.loads(text or "[]")
    ]


def _gh(*args: str) -> str:
    return subprocess.run(
        ["gh", *args], check=True, capture_output=True, text=True
    ).stdout


def report(results: dict[str, Outcome], run_url: str, gh: Callable[..., str]) -> int:
    bad = {
        name: outcome
        for name, outcome in results.items()
        if outcome is not Outcome.SUCCESS
    }
    if not bad:
        return 0
    body = "\n".join(
        [f"Run: {run_url}", ""]
        + [f"- {name}: {outcome}" for name, outcome in bad.items()]
    )
    found = parse_issues(
        gh(
            "issue",
            "list",
            "--state",
            "open",
            "--search",
            f'in:title "{TITLE}"',
            "--json",
            "number,title",
        )
    )
    number = next((issue.number for issue in found if issue.title == TITLE), None)
    if number is None:
        gh("issue", "create", "--title", TITLE, "--body", body)
    else:
        gh("issue", "comment", str(number), "--body", body)
    return 1


def main() -> int:
    return report(
        {
            "windows": parse_outcome(os.environ.get("WINDOWS", "")),
            "macos": parse_outcome(os.environ.get("MACOS", "")),
        },
        os.environ["RUN_URL"],
        _gh,
    )


if __name__ == "__main__":
    sys.exit(main())
