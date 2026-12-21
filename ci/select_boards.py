#!/usr/bin/env python3
"""Pick which per-board build workflows a push to main (or a PR) should run.

A board is selected when a changed file matches one of its trigger paths
(`render_workflows.render_paths_for_board`): its own test dir, its family's
crate paths, its own workflow file, and -- for the `core` boards only -- the
shared paths in ci/ci_common_paths.txt. The nightly sweep passes `--all` so
every board's README badge refreshes at least daily.

Prints a JSON array of workflow file names (sorted) for the dispatcher job in
nightly-platforms.yml. An unknown diff (first push, force-push, missing base)
selects every board rather than silently skipping coverage.

``--docs-only`` is the same diff read the other way: it prints ``true`` when
EVERY changed file is documentation (FastLED/fbuild#2413). A documentation-only
pull request cannot affect a compile, so ci-minimal reads this output to skip
the hosted Linux build and the Dylint lane; an unknown diff prints ``false``,
because dropping coverage on a diff it could not read is the one failure mode
this flag must not have.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from functools import lru_cache

from render_workflows import (
    esptool_install,
    execution_boards,
    has_workflow_file,
    load_common_paths,
    load_sot,
    package_cache_fields,
    render_paths_for_board,
    toolchain_cache,
)

ZERO_SHA = "0" * 40


@lru_cache(maxsize=None)
def _compile(pattern: str) -> re.Pattern[str]:
    # GitHub `paths:` semantics: `**` spans directories, `*` stays in one.
    out = []
    i = 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")


def path_matches(pattern: str, path: str) -> bool:
    return _compile(pattern).match(path) is not None


# Test-only paths never select boards (FastLED/fbuild#1577): the Linux test
# job runs them, and a test refactor must not fan out to every platform.
TEST_ONLY_PATTERNS = (
    "crates/*/tests/**",
    "crates/**/*_tests.rs",
    "ci/test_*.py",
)


def is_test_only(path: str) -> bool:
    return any(path_matches(p, path) for p in TEST_ONLY_PATTERNS)


# What the generated documentation mirror (`site/`) is allowed to contain.
SITE_DOCUMENTATION_SUFFIXES = (".json", ".md", ".tsv")


def is_docs_only(path: str) -> bool:
    """True when one changed path can never affect a build (FastLED/fbuild#2413).

    `site/` is the generated documentation mirror and `docs/` is the reference
    tree, so neither carries a source file any lane compiles. `site/` is listed
    by extension, not by prefix: the mirror holds JSON/Markdown/TSV today, and a
    future script under it must not be treated as documentation. A nested
    `README.md` counts too: `path_matches` keeps `*` inside one segment, which
    would miss `crates/x/README.md`.
    """
    stripped = path[2:] if path.startswith("./") else path
    return (
        stripped.lower().endswith(".md")
        or stripped.startswith("docs/")
        or (
            stripped.startswith("site/")
            and stripped.lower().endswith(SITE_DOCUMENTATION_SUFFIXES)
        )
        or stripped.rsplit("/", 1)[-1].lower().startswith(("license", "licence"))
    )


def is_docs_only_change(changed: list[str] | None) -> bool:
    """True only for a KNOWN diff whose every file is documentation."""
    return bool(changed) and all(is_docs_only(path) for path in changed)


def select_workflows(boards, families, common_paths, changed):
    """Workflows to run for `changed` files; `None` means the diff is unknown."""
    if changed is None:
        return sorted(b["workflow"] for b in boards)
    changed = [f for f in changed if not is_test_only(f)]
    selected = []
    for board in boards:
        patterns = render_paths_for_board(board, families, common_paths)
        if any(path_matches(p, f) for p in patterns for f in changed):
            selected.append(board["workflow"])
    return sorted(selected)


def dispatchable(boards, workflows):
    """`workflows` minus the matrix-only boards, which have no file to dispatch."""
    files = {b["workflow"] for b in boards if has_workflow_file(b)}
    return [w for w in workflows if w in files]


def matrix_entries(boards, families, workflows):
    """template_build.yml matrix records for the selected `workflows`.

    Pull requests call the board builds directly (so they report as PR
    checks) instead of dispatching them; identical builds run once.
    """
    chosen = set(workflows)
    return [
        {
            "workflow": b["workflow"],
            "workflow_name": b["workflow_name"],
            "test_dir": b["test_dir"],
            "env_name": b["env_name"],
            "firmware_ext": b["firmware_ext"],
            "toolchain_cache": toolchain_cache(b, families),
            "esptool": esptool_install(b, families),
            **package_cache_fields(b),
        }
        for b in execution_boards([b for b in boards if b["workflow"] in chosen])
    ]


def changed_files(base: str, head: str):
    if not base or base == ZERO_SHA:
        return None
    result = subprocess.run(
        ["git", "diff", "--name-only", base, head],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        print(
            f"git diff {base}..{head} failed; selecting all boards:\n{result.stderr}",
            file=sys.stderr,
        )
        return None
    return [line for line in result.stdout.splitlines() if line]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--all", action="store_true", help="select every board (scheduled sweep)"
    )
    ap.add_argument(
        "--core",
        action="store_true",
        help="select only core release-readiness boards (push to main)",
    )
    ap.add_argument("--base", default="", help="diff base commit (push event `before`)")
    ap.add_argument("--head", default="HEAD", help="diff head commit")
    ap.add_argument(
        "--matrix", action="store_true", help="print template_build.yml matrix records"
    )
    ap.add_argument(
        "--docs-only",
        action="store_true",
        help="print true when every changed file is documentation",
    )
    args = ap.parse_args()

    if args.docs_only:
        changed = changed_files(args.base, args.head)
        print("true" if is_docs_only_change(changed) else "false")
        return 0
    sot = load_sot()
    if args.core:
        workflows = sorted(b["workflow"] for b in sot["boards"] if b.get("core"))
    else:
        changed = None if args.all else changed_files(args.base, args.head)
        workflows = select_workflows(
            sot["boards"], sot["families"], load_common_paths(), changed
        )
    if args.matrix:
        print(json.dumps(matrix_entries(sot["boards"], sot["families"], workflows)))
    else:
        print(json.dumps(dispatchable(sot["boards"], workflows)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
