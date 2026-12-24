"""Parity tests for the monocrate guard's hand-maintained allowlists.

The "no new crates" policy is enforced twice, from two different files:

* ``ci/check_workspace_crates.py`` (batch, ``crate-gate.yml``) holds
  ``APPROVED_MEMBERS`` and compares it against the root ``Cargo.toml``
  ``[workspace] members``.
* ``ci/hooks/crate_guard.py`` (real time, PreToolUse) holds
  ``APPROVED_CRATE_DIRS`` and denies an ``Edit``/``Write`` of any
  ``Cargo.toml`` outside it.

Both files tell readers to "keep the two lists in sync", but nothing asserted
it. The real-time list had already drifted: ``dylints/enforce_platform_boundary``
is a ``[workspace] exclude`` entry with a real ``Cargo.toml``, yet it was missing
from ``APPROVED_CRATE_DIRS``, so the hook denied every edit to the permanent
platform-boundary dylint with a "you are creating a new crate" message -- a
blocking false positive, not a policy. That is the same bug class as
FastLED/fbuild#794 ("a worktree of this repo is still this repo with the same
approved-crates contract"): an allowlist that misdescribes the repository.

So this module asserts the repository facts, not the list text:

* the batch allowlist is exactly the workspace ``members`` set;
* every ``[workspace] exclude`` directory that actually contains a
  ``Cargo.toml`` is writable through the hook;
* the hook adds nothing beyond ``members`` + ``exclude`` + the repo root, so a
  stale entry cannot pre-authorize a crate somebody adds later;
* the hook's real decision (allow vs deny JSON) agrees with both directions.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CARGO_TOML = ROOT / "Cargo.toml"
HOOK = ROOT / "ci" / "hooks" / "crate_guard.py"
BATCH_CHECK = ROOT / "ci" / "check_workspace_crates.py"
FROZENSET_RE = r"[^\n]*=\s*frozenset\(\s*\{(.*?)\n\s*\}\s*\)"


def array_values(source: str, key: str) -> list[str]:
    """Extract every quoted string from the ``key = [ ... ]`` array."""
    key_index = source.index(f"{key} = [")
    open_index = source.index("[", key_index)
    close_index = source.index("\n]", open_index)
    body = re.sub(r"#[^\n]*", "", source[open_index:close_index])
    return re.findall(r'"([^"]*)"', body)


def frozenset_values(path: Path, name: str) -> set[str]:
    """Extract a ``frozenset({...})`` literal without importing the module."""
    source = path.read_text(encoding="utf-8")
    match = re.search(name + FROZENSET_RE, source, re.DOTALL)
    if match is None:
        raise AssertionError(f"{path} has no {name} frozenset literal")
    return set(re.findall(r'"([^"]*)"', re.sub(r"#[^\n]*", "", match.group(1))))


def workspace_lists() -> tuple[set[str], set[str]]:
    source = CARGO_TOML.read_text(encoding="utf-8")
    return set(array_values(source, "members")), set(array_values(source, "exclude"))


def approved_members() -> set[str]:
    return frozenset_values(BATCH_CHECK, "APPROVED_MEMBERS")


def hook_dirs() -> set[str]:
    return frozenset_values(HOOK, "APPROVED_CRATE_DIRS")


def cargo_projects(directories: set[str]) -> set[str]:
    return {d for d in directories if (ROOT / d / "Cargo.toml").is_file()}


def run_hook(manifest: Path) -> str:
    """Drive the real hook exactly as the harness does: JSON on stdin."""
    payload = {
        "tool_name": "Write",
        "tool_input": {"file_path": str(manifest)},
    }
    completed = subprocess.run(
        [sys.executable, str(HOOK)],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        cwd=str(ROOT),
        check=False,
    )
    assert completed.returncode == 0, completed.stderr
    return completed.stdout.strip()


def decision(stdout: str) -> str:
    if not stdout:
        return "allow"
    return json.loads(stdout)["hookSpecificOutput"]["permissionDecision"]


class AllowlistParityTests(unittest.TestCase):
    def test_batch_allowlist_is_exactly_the_workspace_members(self) -> None:
        members, _ = workspace_lists()
        self.assertEqual(approved_members(), members)

    def test_every_excluded_cargo_project_is_writable_through_the_hook(self) -> None:
        _, exclude = workspace_lists()
        unapproved = cargo_projects(exclude) - hook_dirs()
        self.assertEqual(unapproved, set())

    def test_hook_allowlist_adds_no_unreviewed_directory(self) -> None:
        members, exclude = workspace_lists()
        extra = hook_dirs() - members - exclude - {""}
        self.assertEqual(extra, set())

    def test_hook_allowlist_has_no_rotted_entry(self) -> None:
        rotted = hook_dirs() - {""} - cargo_projects(hook_dirs() | {""})
        self.assertEqual(rotted, set())


# The 27 lint passes that FastLED/fbuild#2414 folded into one cdylib. Each is
# one module directory under dylints/fbuild_dylints/src/ that exposes a
# `register_lints` constituent; dropping one silently disables a lint.
EXPECTED_LINTS = frozenset(
    {
        "ban_bare_reqwest",
        "ban_deploy_tool_direct_invocation",
        "ban_direct_serialport",
        "ban_env_var_set_after_import",
        "ban_file_based_locks",
        "ban_manual_slash_normalize",
        "ban_poison_panic",
        "ban_print_in_production",
        "ban_process_exit_outside_main",
        "ban_raw_fbuild_path",
        "ban_raw_path_prefix_compare",
        "ban_raw_subprocess",
        "ban_runtime_new_outside_main",
        "ban_std_fs_canonicalize",
        "ban_std_fs_in_async",
        "ban_std_mpsc_in_async_reachable",
        "ban_std_pathbuf",
        "ban_std_sync_mutex_in_async",
        "ban_std_thread_sleep",
        "ban_tokio_fs_direct_import",
        "ban_tokio_mpsc_direct_import",
        "ban_unrooted_tempdir",
        "ban_unwrap_in_production",
        "cli_no_build_deploy_direct_use",
        "enforce_platform_boundary",
        "require_multi_thread_flavor_when_spawning",
        "require_oncelock_install_before_use",
    }
)
DYLINT_LIBRARY = "dylints/fbuild_dylints"


class DylintConsolidationTests(unittest.TestCase):
    """FastLED/fbuild#2414: one Dylint library, every lint preserved."""

    def test_workspace_excludes_exactly_the_consolidated_library(self) -> None:
        _, exclude = workspace_lists()
        self.assertEqual(
            {d for d in exclude if d.startswith("dylints/")}, {DYLINT_LIBRARY}
        )

    def test_dylint_metadata_points_at_the_consolidated_library(self) -> None:
        source = CARGO_TOML.read_text(encoding="utf-8")
        match = re.search(
            r"\[workspace\.metadata\.dylint\]\s*libraries\s*=\s*\[(.*?)\]\s*\n",
            source,
            re.DOTALL,
        )
        self.assertIsNotNone(match)
        assert match is not None
        self.assertEqual(
            re.findall(r'path\s*=\s*"([^"]*)"', match.group(1)), [DYLINT_LIBRARY]
        )

    def test_every_lint_module_is_present_and_registered(self) -> None:
        src = ROOT / DYLINT_LIBRARY / "src"
        modules = {p.parent.name for p in src.glob("*/mod.rs")}
        self.assertEqual(modules, set(EXPECTED_LINTS))
        root_source = (src / "lib.rs").read_text(encoding="utf-8")
        for name in sorted(EXPECTED_LINTS):
            self.assertIn(f"mod {name};", root_source, name)
            self.assertIn(f"{name}::register_lints(", root_source, name)

    def test_no_legacy_per_lint_crate_remains(self) -> None:
        legacy = sorted(
            p.parent.name
            for p in (ROOT / "dylints").glob("*/Cargo.toml")
            if p.parent.name != "fbuild_dylints"
        )
        self.assertEqual(legacy, [])


class LintCoverageTests(unittest.TestCase):
    """FastLED/fbuild#2539: every lint proves it fires on a synthetic violation.

    `soldr lint rust --check` only proves the library compiles and loads, so a
    lint whose detection logic silently stops matching is green everywhere --
    registration is present, the pattern is broken. Each of the 27 modules
    therefore carries either a compiletest UI fixture with a `.stderr` snapshot
    under `ui/<lint>/` (the fixture must trigger *that* lint) or an inline
    `#[test]` in its `mod.rs` that exercises the detection predicate.
    """

    def test_every_lint_module_has_a_synthetic_proof(self) -> None:
        library = ROOT / DYLINT_LIBRARY
        uncovered = [
            name
            for name in sorted(EXPECTED_LINTS)
            if "#[test]"
            not in (library / "src" / name / "mod.rs").read_text(encoding="utf-8")
            and not any((library / "ui" / name).rglob("*.stderr"))
        ]
        self.assertEqual(
            uncovered,
            [],
            "lint modules with neither a UI snapshot nor an inline #[test]: "
            f"{uncovered}",
        )

    def test_every_judged_ui_fixture_asserts_a_diagnostic(self) -> None:
        # A *silent* case proves nothing and is worse than a missing one: an
        # empty (or absent) `.stderr` makes compiletest expect no output, so a
        # lint whose detection silently stopped matching still reports
        # `test ... ok`. `ban_std_thread_sleep` and `ban_std_sync_mutex_in_async`
        # were dead exactly that way -- rustc 1.102 nests the item behind
        # internal grouping modules, so `std::thread::sleep` reports
        # `std::thread::functions::sleep` (FastLED/fbuild#2539).
        #
        # Convention: `disallowed.rs` must produce a diagnostic (snapshot
        # required), `allowed.rs` is the negative control (no snapshot).
        library = ROOT / DYLINT_LIBRARY
        source = (library / "tests" / "ui.rs").read_text(encoding="utf-8")
        cases = [Path(case) for case in re.findall(r'"(\.\/ui/[^"]+)"', source)]
        self.assertTrue(cases, "UI_CASES is empty")
        silent = []
        for case in cases:
            for fixture in sorted((library / case).rglob("*.rs")):
                # `auxiliary/` holds the crates a fixture links, not cases.
                if fixture.stem == "allowed" or fixture.parent.name == "auxiliary":
                    continue
                snapshot = fixture.with_suffix(".stderr")
                if (
                    not snapshot.is_file()
                    or not snapshot.read_text(encoding="utf-8").strip()
                ):
                    silent.append(str(fixture.relative_to(ROOT)))
        self.assertEqual(
            silent,
            [],
            "judged UI fixtures whose `.stderr` snapshot is empty or missing "
            "(compiletest then expects no output, so the case cannot fail and "
            f"proves nothing): {silent}",
        )

    def test_every_ui_snapshot_is_registered_as_a_case(self) -> None:
        # A snapshot nobody runs proves nothing: `ban_unrooted_tempdir` shipped
        # fixtures that were never in `UI_CASES`, so its lint was never judged.
        library = ROOT / DYLINT_LIBRARY
        source = (library / "tests" / "ui.rs").read_text(encoding="utf-8")
        cases = {
            Path(case).relative_to(".")
            for case in re.findall(r'"(\.\/ui/[^"]+)"', source)
        }
        for name in sorted(EXPECTED_LINTS):
            for snapshot in sorted((library / "ui" / name).rglob("*.stderr")):
                parent = snapshot.parent.relative_to(library)
                self.assertIn(
                    parent,
                    cases,
                    f"ui/{name} has a snapshot but {parent} is not in UI_CASES",
                )


class HookDecisionTests(unittest.TestCase):
    def test_workspace_root_manifest_is_allowed(self) -> None:
        self.assertEqual(decision(run_hook(CARGO_TOML)), "allow")

    def test_excluded_dylint_manifest_is_allowed(self) -> None:
        manifest = ROOT / "dylints" / "fbuild_dylints" / "Cargo.toml"
        self.assertEqual(decision(run_hook(manifest)), "allow")

    def test_brand_new_crate_manifest_is_denied(self) -> None:
        manifest = ROOT / "crates" / "fbuild-not-approved" / "Cargo.toml"
        self.assertEqual(decision(run_hook(manifest)), "deny")


sys.path.insert(0, str(Path(__file__).resolve().parent))

from check_workspace_crates import (  # noqa: E402
    RATCHET_LINTS,
    inherits_workspace_lints,
    lint_inheritance_errors,
    parse_members,
)

WORKSPACE_LINTS = """
[workspace.lints.clippy]
cognitive_complexity = "warn"
too_many_lines = "warn"
"""

INHERITING = """
[lints]
workspace = true
"""


def synthetic_workspace(
    root: Path, members: dict[str, str], lints: str = WORKSPACE_LINTS
) -> Path:
    """Write a minimal root manifest plus one manifest per named member."""
    body = "".join(f'    "{name}",\n' for name in members)
    manifest = f"[workspace]\nmembers = [\n{body}]\n{lints}"
    (root / "Cargo.toml").write_text(manifest, encoding="utf-8")
    for name, text in members.items():
        directory = root / name
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "Cargo.toml").write_text(text, encoding="utf-8")
    return root


class LintInheritanceTests(unittest.TestCase):
    """RUST-018 (FastLED/fbuild#1639): inheritance is a checked invariant."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="lint-inheritance-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def errors(
        self, members: dict[str, str], lints: str = WORKSPACE_LINTS
    ) -> list[str]:
        return lint_inheritance_errors(synthetic_workspace(self.root, members, lints))

    def test_real_workspace_inherits_every_ratchet(self) -> None:
        members = parse_members(CARGO_TOML.read_text(encoding="utf-8"))
        # 20 crates/* plus bench/fastled-examples: the inheritance half of
        # #1639 claimed all 21 members, so a shrinking loop cannot pass.
        self.assertEqual(len(members), 21)
        for member in members:
            self.assertTrue((ROOT / member / "Cargo.toml").is_file(), member)
            self.assertTrue(
                inherits_workspace_lints(
                    (ROOT / member / "Cargo.toml").read_text(encoding="utf-8")
                ),
                f"{member} lost its [lints] workspace = true",
            )
        self.assertEqual(lint_inheritance_errors(ROOT), [])

    def test_member_without_lints_table_is_named(self) -> None:
        errors = self.errors(
            {"crates/a": INHERITING, "crates/b": '[package]\nname = "b"\n'}
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("crates/b", errors[0])
        self.assertNotIn("crates/a", errors[0])

    def test_commented_out_inheritance_is_not_accepted(self) -> None:
        errors = self.errors({"crates/a": "# [lints]\n# workspace = true\n"})
        self.assertEqual(len(errors), 1)
        self.assertIn("crates/a", errors[0])

    def test_workspace_false_is_not_inheritance(self) -> None:
        errors = self.errors({"crates/a": "[lints]\nworkspace = false\n"})
        self.assertEqual(len(errors), 1)
        self.assertIn("crates/a", errors[0])

    def test_dotted_form_and_trailing_comment_are_accepted(self) -> None:
        errors = self.errors(
            {
                "crates/a": "lints.workspace = true\n",
                "crates/b": INHERITING.replace(
                    "workspace = true", "workspace = true  # RUST-018"
                ),
            }
        )
        self.assertEqual(errors, [])

    def test_ratchet_downgrade_to_allow_is_reported(self) -> None:
        downgraded = WORKSPACE_LINTS.replace(
            'cognitive_complexity = "warn"', 'cognitive_complexity = "allow"'
        )
        errors = self.errors({"crates/a": INHERITING}, downgraded)
        self.assertEqual(len(errors), 1)
        self.assertIn("cognitive_complexity", errors[0])
        self.assertIn("allow", errors[0])

    def test_missing_ratchet_lint_is_reported(self) -> None:
        dropped = WORKSPACE_LINTS.replace(
            'cognitive_complexity = "warn"\n', ""
        ).replace('too_many_lines = "warn"', 'too_many_lines = "warn"')
        self.assertNotIn("cognitive_complexity", dropped)
        errors = self.errors({"crates/a": INHERITING}, dropped)
        self.assertEqual(len(errors), 1)
        self.assertIn(RATCHET_LINTS[0], errors[0])


if __name__ == "__main__":
    unittest.main()
