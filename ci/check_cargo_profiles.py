"""Enforce the workspace Cargo build-profile contract (FastLED/fbuild#2411).

Three settings in the root `Cargo.toml` are load-bearing for CI wall clock and
are invisible to every other gate (they only show up as minutes, never as a
failure), so they are pinned here instead of in a comment:

  * `[profile.test] debug = "line-tables-only"` -- `cargo test` otherwise keeps
    full DWARF while `[profile.dev]` is already slim, so test binaries diverge
    in fingerprint from the `cargo build` artifacts of the same crate.
  * `opt-level = 3` for the hash crates in BOTH `dev` and `test` -- a cold
    daemon/broker start hashes the multi-MB binary with BLAKE3 and SHA-256
    (soldr#3138/#3163 measured 8.9 s unoptimized vs 0.14 s optimized).
  * `[profile.ci-release]` -- the shape the glibc-2.17 floor lane links with.
    That lane only reads the dynamic symbol table, so full release codegen is
    pure wall clock there; the workflow must BUILD and READ `ci-release`.

Usage::

    uv run --no-project python ci/check_cargo_profiles.py [--root REPO]

Exit codes: 0 = the contract holds, 1 = it drifted (each drift is printed).
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ".github/workflows/check-ubuntu.yml"
GLIBC_JOB = "glibc-floor"
TEST_PROFILE_DEBUG = "line-tables-only"
# `[profile.release]`'s DWARF split, pinned because #2504 measured `off` as a
# sidecar-size regression for fbuild (docs/SOLDR_BUILD_PERF.md).
RELEASE_SPLIT_DEBUGINFO = "packed"
# Crates whose cold-start cost is dominated by hashing the binary.
HOT_PACKAGES = ("blake3", "sha2", "constant_time_eq", "arrayvec", "cpufeatures")
HOT_OPT_LEVEL = 3
# `[profile.ci-release]`: same artifact semantics as `release`, cheap codegen.
# Level 2 is the lowest one that shows errors only optimizing builds report.
CI_RELEASE = {
    "inherits": "release",
    "opt-level": 2,
    "lto": False,
    "codegen-units": 16,
    "debug": False,
}
_JOB_KEY_RE = re.compile(r"^  ([A-Za-z0-9_.-]+):\s*$")
_RELEASE_ARTIFACT_RE = re.compile(r"target/[\w.:-]*/release/")


def _table(data: dict, *keys: str) -> dict:
    """Walk nested TOML tables, returning {} when any hop is absent."""
    node = data
    for key in keys:
        if not isinstance(node, dict):
            return {}
        node = node.get(key)
    return node if isinstance(node, dict) else {}


def split_debuginfo_problems(cargo: dict) -> list[str]:
    """FastLED/fbuild#2504 item 1: the shipping DWARF split must stay `packed`.

    Measured: `split-debuginfo = "off"` + the objcopy/strip chain ships
    byte-identical binaries (the workflow already strips every staged binary)
    while growing the attached debug sidecar 2.2x, so `packed` stays. See
    "split-debuginfo: packed stays" in docs/SOLDR_BUILD_PERF.md.
    """
    problems: list[str] = []
    release = _table(cargo, "profile", "release")
    if release.get("split-debuginfo") != RELEASE_SPLIT_DEBUGINFO:
        problems.append(
            f"[profile.release] split-debuginfo must stay "
            f"{RELEASE_SPLIT_DEBUGINFO!r} (the #2504 audit measured `off` as a "
            f"regression: identical shipped bytes, 2.2x sidecar), "
            f"got {release.get('split-debuginfo')!r}"
        )
    # `dist` inherits the setting; an explicit override is the drift. Assert the
    # SHIPPING profiles only -- `ci-release` inherits it for a cheaper link and
    # never ships.
    override = _table(cargo, "profile", "dist").get("split-debuginfo")
    if override is not None and override != RELEASE_SPLIT_DEBUGINFO:
        problems.append(
            f"[profile.dist] must not override split-debuginfo with "
            f"{override!r}; the #2504 audit rejects `off` for every shipping "
            "profile (docs/SOLDR_BUILD_PERF.md)"
        )
    return problems


def cargo_toml_problems(cargo: dict) -> list[str]:
    """Return the `Cargo.toml` profile drifts, empty when the contract holds."""
    problems: list[str] = []
    dev = _table(cargo, "profile", "dev")
    test = _table(cargo, "profile", "test")
    if dev.get("debug") != TEST_PROFILE_DEBUG:
        problems.append(
            f"[profile.dev] debug must be {TEST_PROFILE_DEBUG!r}, "
            f"got {dev.get('debug')!r}"
        )
    if test.get("debug") != TEST_PROFILE_DEBUG:
        problems.append(
            f"[profile.test] debug must be {TEST_PROFILE_DEBUG!r} (aligned with "
            f"[profile.dev]), got {test.get('debug')!r}"
        )
    for profile in ("dev", "test"):
        packages = _table(cargo, "profile", profile, "package")
        for package in HOT_PACKAGES:
            override = packages.get(package)
            if not isinstance(override, dict):
                problems.append(
                    f"[profile.{profile}.package.{package}] is missing; the "
                    f"optimized override must be stated explicitly"
                )
                continue
            level = override.get("opt-level")
            if level != HOT_OPT_LEVEL:
                problems.append(
                    f"[profile.{profile}.package.{package}] opt-level must be "
                    f"{HOT_OPT_LEVEL}, got {level!r}"
                )
    problems.extend(split_debuginfo_problems(cargo))
    ci_release = _table(cargo, "profile", "ci-release")
    if not ci_release:
        problems.append(
            "[profile.ci-release] is missing; the glibc-2.17 floor lane links "
            "with it instead of a full --release build"
        )
    else:
        for key, expected in CI_RELEASE.items():
            actual = ci_release.get(key)
            if actual != expected or type(actual) is not type(expected):
                problems.append(
                    f"[profile.ci-release] {key} must be {expected!r}, got {actual!r}"
                )
    return problems


def glibc_floor_job(text: str) -> str | None:
    """The `glibc-floor:` job block of the Ubuntu workflow, None when absent."""
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if line.rstrip() == f"  {GLIBC_JOB}:":
            block = [line]
            for following in lines[index + 1 :]:
                if _JOB_KEY_RE.match(following):
                    break
                block.append(following)
            return "\n".join(block)
    return None


def workflow_problems(text: str) -> list[str]:
    """Return the Ubuntu-workflow drifts for the floor lane, empty when clean."""
    block = glibc_floor_job(text)
    if block is None:
        return [f"{WORKFLOW} has no `{GLIBC_JOB}:` job"]
    problems: list[str] = []
    if "--profile ci-release" not in block:
        problems.append(
            f"{WORKFLOW}:{GLIBC_JOB} must cross-link with "
            f"`soldr build --profile ci-release` (FastLED/fbuild#2411)"
        )
    if f"{GLIBC_JOB}/" not in block and "ci-release/fbuild" not in block:
        problems.append(f"{WORKFLOW}:{GLIBC_JOB} must read the ci-release artifacts")
    stale = _RELEASE_ARTIFACT_RE.search(block)
    if stale is not None:
        problems.append(
            f"{WORKFLOW}:{GLIBC_JOB} still reads a `release/` artifact "
            f"({stale.group(0)}); the lane builds `ci-release`"
        )
    return problems


def problems(root: Path) -> list[str]:
    """Return every drift under `root`, empty when the contract holds."""
    cargo_path = root / "Cargo.toml"
    workflow_path = root / WORKFLOW
    collected: list[str] = []
    if not cargo_path.is_file():
        return [f"{cargo_path} does not exist"]
    if not workflow_path.is_file():
        return [f"{workflow_path} does not exist"]
    with cargo_path.open("rb") as handle:
        cargo = tomllib.load(handle)
    collected.extend(cargo_toml_problems(cargo))
    collected.extend(workflow_problems(workflow_path.read_text(encoding="utf-8")))
    return collected


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root")
    args = parser.parse_args(argv)
    found = problems(args.root)
    for problem in found:
        print(f"cargo profile drift: {problem}", file=sys.stderr)
    if found:
        return 1
    print("Cargo build-profile contract holds")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
