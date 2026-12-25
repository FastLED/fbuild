"""Contract tests for the local Rust lint entry point."""

import runpy
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Callable
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent


class LintEntrypointTests(unittest.TestCase):
    def setUp(self) -> None:
        self.module = runpy.run_path(str(ROOT / "lint"))
        self.commands: list[list[str]] = []

    def run_command(self, args: list[str]) -> int:
        self.commands.append(args)
        return 0

    def failing_command(self, needle: str, code: int) -> Callable[[list[str]], int]:
        """Every command succeeds except the ones mentioning `needle`."""

        def run(args: list[str]) -> int:
            self.commands.append(args)
            return code if any(needle in part for part in args) else 0

        return run

    def main_with(self, run: Callable[[list[str]], int], argv: list[str]) -> int:
        main = self.module["main"]
        with (
            patch.object(sys, "argv", argv),
            patch.dict(main.__globals__, {"run": run}),
        ):
            return main()

    def test_full_lint_runs_soldr_lint(self) -> None:
        main = self.module["main"]
        with (
            patch.object(sys, "argv", ["lint"]),
            patch.dict(main.__globals__, {"run": self.run_command}),
        ):
            self.assertEqual(0, main())
        self.assertEqual(
            ["soldr", "lint", "rust", "--host-only", "--check"], self.commands[-1]
        )

    def test_fix_mode_runs_fmt_then_soldr_lint(self) -> None:
        main = self.module["main"]
        with (
            patch.object(sys, "argv", ["lint", "--fix"]),
            patch.dict(main.__globals__, {"run": self.run_command}),
        ):
            self.assertEqual(0, main())
        self.assertEqual(["soldr", "cargo", "fmt", "--all"], self.commands[0])
        self.assertEqual(
            ["soldr", "lint", "rust", "--host-only", "--check"], self.commands[-1]
        )

    def test_single_file_runs_soldr_lint_for_package(self) -> None:
        main = self.module["main"]
        file_arg = ROOT / "crates" / "fbuild-core" / "src" / "lib.rs"
        with (
            patch.object(sys, "argv", ["lint", str(file_arg)]),
            patch.dict(main.__globals__, {"run": self.run_command}),
        ):
            self.assertEqual(0, main())
        self.assertEqual(
            ["soldr", "lint", "rust", "--host-only", "--check", "-p", "fbuild-core"],
            self.commands[-1],
        )

    def test_policy_precheck_failure_blocks_every_rust_step(self) -> None:
        """A failing toolchain-pin or boundary check must stop the run before Rust."""
        rc = self.main_with(
            self.failing_command("check_rust_toolchain_pins.py", 1), ["lint"]
        )
        self.assertEqual(1, rc)
        self.assertEqual(1, len(self.commands), self.commands)
        self.assertIn("check_rust_toolchain_pins.py", self.commands[0][-1])

    def test_shellcheck_covers_every_tracked_shell_script(self) -> None:
        self.assertEqual(0, self.main_with(self.run_command, ["lint"]))
        (command,) = [c for c in self.commands if "shellcheck" in c]
        self.assertIn("shellcheck-py==0.11.0.1", command)
        tracked = subprocess.run(
            ["git", "ls-files", "*.sh"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            check=True,
        ).stdout.split()
        self.assertGreater(len(tracked), 5)
        self.assertEqual(tracked, command[command.index("info") + 1 :])

    def test_shellcheck_failure_stops_before_rust(self) -> None:
        rc = self.main_with(self.failing_command("shellcheck", 1), ["lint"])
        self.assertEqual(1, rc)
        self.assertNotIn("soldr", [c[0] for c in self.commands])

    def test_soldr_lint_failure_is_propagated(self) -> None:
        rc = self.main_with(self.failing_command("lint", 2), ["lint"])
        self.assertEqual(2, rc)

    def test_fix_format_failure_skips_soldr_lint(self) -> None:
        rc = self.main_with(self.failing_command("fmt", 3), ["lint", "--fix"])
        self.assertEqual(3, rc)
        self.assertEqual(1, len(self.commands), self.commands)

    def test_missing_file_fails_before_running_anything(self) -> None:
        rc = self.main_with(
            self.run_command, ["lint", str(ROOT / "crates" / "gone.rs")]
        )
        self.assertEqual(1, rc)
        self.assertEqual([], self.commands)


if __name__ == "__main__":
    unittest.main()
