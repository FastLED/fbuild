"""GATE-020 static Python lint entrypoint: basedpyright, ruff check (-I), and ruff format."""

from __future__ import annotations

import argparse
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from check_python_complexity import (  # noqa: E402
    RUFF_VERSION,
    RatchetError,
    tracked_python_files,
)
from check_python_types import BASEDPYRIGHT_VERSION, basedpyright_command  # noqa: E402


def python_lint_commands(paths: Sequence[str]) -> list[list[str]]:
    """Return the three GATE-020 static Python lint commands for ``paths``."""
    return [
        basedpyright_command(paths),
        [
            "uv",
            "run",
            "--no-project",
            "--with",
            RUFF_VERSION,
            "ruff",
            "check",
            "--select",
            "I",
            *paths,
        ],
        [
            "uv",
            "run",
            "--no-project",
            "--with",
            RUFF_VERSION,
            "ruff",
            "format",
            "--check",
            *paths,
        ],
    ]


def _lint_tool_declarations() -> tuple[tuple[str, ...], ...]:
    """Static tool inventory for GATE-020 AST discovery."""
    return (
        ("uv", "run", "--no-project", "--with", BASEDPYRIGHT_VERSION, "basedpyright"),
        (
            "uv",
            "run",
            "--no-project",
            "--with",
            RUFF_VERSION,
            "ruff",
            "check",
            "--select",
            "I",
        ),
        (
            "uv",
            "run",
            "--no-project",
            "--with",
            RUFF_VERSION,
            "ruff",
            "format",
            "--check",
        ),
    )


def check(root: Path) -> int:
    """Run all three GATE-020 static Python checks over tracked ``.py`` files."""
    try:
        paths = tracked_python_files(root)
    except RatchetError as error:
        print(error, file=sys.stderr)
        return 1
    for command in python_lint_commands(paths):
        result = subprocess.run(command, cwd=root, check=False)
        if result.returncode != 0:
            return result.returncode
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo", type=Path, default=Path(__file__).resolve().parents[1]
    )
    return check(parser.parse_args().repo.resolve())


if __name__ == "__main__":
    raise SystemExit(main())
