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

TITLE = "Nightly macOS/Windows suites did not pass"


def _gh(*args: str) -> str:
    return subprocess.run(
        ["gh", *args], check=True, capture_output=True, text=True
    ).stdout


def report(results: dict[str, str], run_url: str, gh: Callable[..., str]) -> int:
    bad = {name: result for name, result in results.items() if result != "success"}
    if not bad:
        return 0
    body = "\n".join(
        [f"Run: {run_url}", ""]
        + [f"- {name}: {result or 'no result'}" for name, result in bad.items()]
    )
    found = json.loads(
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
        or "[]"
    )
    number = next((i["number"] for i in found if i["title"] == TITLE), None)
    if number is None:
        gh("issue", "create", "--title", TITLE, "--body", body)
    else:
        gh("issue", "comment", str(number), "--body", body)
    return 1


def main() -> int:
    return report(
        {
            "windows": os.environ.get("WINDOWS", ""),
            "macos": os.environ.get("MACOS", ""),
        },
        os.environ["RUN_URL"],
        _gh,
    )


if __name__ == "__main__":
    sys.exit(main())
