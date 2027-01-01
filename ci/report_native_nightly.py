"""Open or update an issue when a run that nobody watches did not pass.

Used by the nightly macOS/Windows suites (GEN-050), by each board workflow
dispatched on main, and by the board dispatcher. Anything but ``success``
counts, including a job cancelled while it waited for a runner. One open issue
per title: later failures become comments naming their run and commit.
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


def parse_results(text: str) -> dict[str, Outcome]:
    """``name=result`` words, as a workflow step can write them."""
    return {
        name: parse_outcome(result)
        for name, _, result in (word.partition("=") for word in text.split())
    }


def _gh(*args: str) -> str:
    return subprocess.run(
        ["gh", *args], check=True, capture_output=True, text=True
    ).stdout


def report(
    results: dict[str, Outcome],
    run_url: str,
    gh: Callable[..., str],
    title: str = TITLE,
    commit: str = "",
) -> int:
    bad = {
        name: outcome
        for name, outcome in results.items()
        if outcome is not Outcome.SUCCESS
    }
    if not bad:
        return 0
    body = "\n".join(
        [f"Run: {run_url}", f"Commit: {commit}", ""]
        + [f"- {name}: {outcome}" for name, outcome in bad.items()]
    )
    found = parse_issues(
        gh(
            "issue",
            "list",
            "--state",
            "open",
            "--search",
            f'in:title "{title}"',
            "--json",
            "number,title",
        )
    )
    number = next((issue.number for issue in found if issue.title == title), None)
    if number is None:
        gh("issue", "create", "--title", title, "--body", body)
    else:
        gh("issue", "comment", str(number), "--body", body)
    return 1


def main() -> int:
    return report(
        parse_results(os.environ["RESULTS"]),
        os.environ["RUN_URL"],
        _gh,
        title=os.environ.get("REPORT_TITLE") or TITLE,
        commit=os.environ.get("COMMIT", ""),
    )


if __name__ == "__main__":
    sys.exit(main())
