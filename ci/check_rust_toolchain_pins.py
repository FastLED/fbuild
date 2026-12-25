"""Reject drift among fbuild-owned Rust MSRV/toolchain declarations."""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# What the crates promise to compile on (`rust-version`, Clippy's `msrv`).
MSRV = "1.98.1"
# The one compiler for builds, Clippy, Dylint and tests. Clippy and Dylint share
# compiled dependencies only while the root equals the lint library's nightly
# (forge-ci/soldr#5277). A new date needs a catalogued Dylint driver.
PIN = "nightly-2026-11-13"
OLD_PIN = "1.94" + ".1"
OWNED_FILES = (
    ".clippy.toml",
    "Cargo.toml",
    "rust-toolchain.toml",
    "CLAUDE.md",
    "docs/DEVELOPMENT.md",
    ".github/workflows/fmt.yml",
    ".github/workflows/dylint.yml",
    ".github/workflows/template_native_build.yml",
    ".github/workflows/platform-boundary-research.yml",
    ".github/workflows/README.md",
    "ci/docker-test-serial/run-test.sh",
    "ci/docker-mac-cross/README.md",
    "dylints/README.md",
)
HISTORICAL_1941 = {
    "docs/SOLDR_BUILD_PERF.md",
    "docs/platform-boundary-research.md",
    "tasks/baseline-205.md",
}
PIN_SCAN_EXCLUDED = HISTORICAL_1941 | {
    "ci/check_rust_toolchain_pins.py",
    "ci/test_rust_toolchain_pins.py",
}
SELECTOR = r"(?P<selector>[A-Za-z0-9][A-Za-z0-9._-]*)"
PATH_SELECTOR = (
    r"(?P<selector>\d+(?:\.\d+){0,2}|stable|beta|nightly(?:-\d{4}-\d{2}-\d{2})?)"
)
MSRV_FIELD = re.compile(
    rf"^\s*(?:rust-version|msrv)\s*=\s*[\"']?{SELECTOR}", re.IGNORECASE
)
PIN_FIELD_PATTERNS = tuple(
    re.compile(pattern, re.IGNORECASE)
    for pattern in (
        rf"^\s*toolchain\s*:\s*[\"']?{SELECTOR}",
        rf"\brustup\s+toolchain\s+install\s+{SELECTOR}",
        rf"--default-toolchain(?:=|\s+){SELECTOR}",
        rf"\btoolchains/{PATH_SELECTOR}-",
    )
)
PIN_FILE_CHANNEL = re.compile(rf"^\s*channel\s*=\s*[\"']?{SELECTOR}", re.IGNORECASE)
# Soldr derives the Dylint release from the installed binary; the lint
# library must track it, or `dylint prepare` installs `rustc-dev` and
# builds the driver from source (FastLED/fbuild#2530 follow-up).
DYLINT_RELEASE = "6.6.0"
DYLINT_CRATE = "dylints/fbuild_dylints/Cargo.toml"
NIGHTLY_ANY = re.compile(r"\bnightly-\d{4}-\d{2}-\d{2}\b")
DYLINT_DEP_VERSION = re.compile(
    r"^dylint_(?:linting|testing)\s*=\s*(?:\{ version = )?\"=(?P<version>[^\"]+)\""
)

PIN_PATTERNS = {
    ".clippy.toml": (r'^msrv\s*=\s*"{msrv}"$',),
    "Cargo.toml": (r'^rust-version\s*=\s*"{msrv}"$',),
    "rust-toolchain.toml": (r'^channel\s*=\s*"{pin}"$',),
    ".github/workflows/dylint.yml": (r"^\s+toolchain: {pin}$",),
    ".github/workflows/platform-boundary-research.yml": (r"^\s+toolchain: {pin}$",),
    ".github/workflows/template_native_build.yml": (
        r"rustup toolchain install {pin} --profile minimal",
        r'TOOLCHAIN_DIR="\$RUSTUP_HOME/toolchains/{pin}-',
    ),
    ".github/workflows/fmt.yml": (r"pinned {pin}",),
    ".github/workflows/README.md": (r"MSRV is {msrv}; every lane compiles on {pin}",),
    "CLAUDE.md": (r"MSRV: {msrv} .* Toolchain: {pin} pinned",),
    "docs/DEVELOPMENT.md": (
        r"MSRV: {msrv}",
        r"Toolchain: {pin} pinned",
    ),
    "ci/docker-test-serial/run-test.sh": (r"--default-toolchain {pin}",),
    "ci/docker-mac-cross/README.md": (r"pinned {pin} channel",),
    "dylints/README.md": (r"workspace builds on\s+`{pin}`",),
}


def validate_owned_text(relative: str, text: str) -> list[str]:
    failures: list[str] = []
    if OLD_PIN in text:
        failures.append(f"stale fbuild-owned {OLD_PIN} pin in {relative}")
    for template in PIN_PATTERNS.get(relative, ()):
        pattern = template.format(pin=re.escape(PIN), msrv=re.escape(MSRV))
        if not re.search(pattern, text, re.MULTILINE):
            failures.append(f"canonical pin field drifted in {relative}: {template}")
    failures.extend(validate_discovered_pins(relative, text))
    return failures


def validate_discovered_pins(relative: str, text: str) -> list[str]:
    """Reject every noncanonical Rust pin field, including in new files."""
    if relative in PIN_SCAN_EXCLUDED:
        return []
    failures: list[str] = []
    patterns = list(PIN_FIELD_PATTERNS)
    if Path(relative).name in {"rust-toolchain", "rust-toolchain.toml"}:
        patterns.append(PIN_FILE_CHANNEL)
    for line_number, line in enumerate(text.splitlines(), 1):
        versions: set[str] = set()
        for pattern in patterns:
            if pattern is PIN_FIELD_PATTERNS[0] and Path(relative).suffix not in {
                ".yml",
                ".yaml",
            }:
                # `toolchain:` is also an ordinary Rust struct field; only
                # workflow YAML declares a Rust toolchain with that spelling.
                continue
            match = pattern.search(line)
            if match is not None:
                versions.add(match.group("selector"))
        for version in versions:
            if version != PIN:
                failures.append(
                    f"noncanonical Rust pin {version} in {relative}:{line_number}"
                )
        msrv = MSRV_FIELD.search(line)
        if msrv is not None and msrv.group("selector") != MSRV:
            failures.append(
                f"noncanonical MSRV {msrv.group('selector')} in {relative}:{line_number}"
            )
    failures.extend(validate_nightly_dates(relative, text))
    failures.extend(validate_lint_library_release(relative, text))
    return failures


def validate_nightly_dates(relative: str, text: str) -> list[str]:
    """Reject any nightly that is not the catalogued driver channel.

    A nightly date anywhere is a driver channel: one stale date in a README or
    a workflow `short=` silently re-opens the from-source driver build.
    """
    failures: list[str] = []
    for line_number, line in enumerate(text.splitlines(), 1):
        for match in NIGHTLY_ANY.finditer(line):
            if match.group(0) != PIN:
                failures.append(
                    f"stale Dylint nightly {match.group(0)} in {relative}:{line_number}"
                )
    return failures


def validate_lint_library_release(relative: str, text: str) -> list[str]:
    """The lint library must track the Dylint release the installed soldr ships."""
    if relative != DYLINT_CRATE:
        return []
    failures: list[str] = []
    for line_number, line in enumerate(text.splitlines(), 1):
        match = DYLINT_DEP_VERSION.search(line)
        if match is not None and match.group("version") != DYLINT_RELEASE:
            failures.append(
                f"lint library Dylint release {match.group('version')} "
                f"!= {DYLINT_RELEASE} in {relative}:{line_number}"
            )
    return failures


def validate(root: Path = ROOT) -> list[str]:
    failures: list[str] = []
    for relative in OWNED_FILES:
        text = (root / relative).read_text(encoding="utf-8")
        failures.extend(validate_owned_text(relative, text))

    cargo = (root / "Cargo.toml").read_text(encoding="utf-8")
    toolchain = (root / "rust-toolchain.toml").read_text(encoding="utf-8")
    if not re.search(rf'^rust-version\s*=\s*"{re.escape(MSRV)}"$', cargo, re.MULTILINE):
        failures.append("workspace rust-version does not equal the selected MSRV")
    if not re.search(rf'^channel\s*=\s*"{re.escape(PIN)}"$', toolchain, re.MULTILINE):
        failures.append("rust-toolchain channel does not equal the selected pin")
    clippy = (root / ".clippy.toml").read_text(encoding="utf-8")
    if not re.search(rf'^msrv\s*=\s*"{re.escape(MSRV)}"$', clippy, re.MULTILINE):
        failures.append("Clippy MSRV does not equal the selected MSRV")

    for path in root.rglob("*"):
        if not path.is_file() or {
            ".git",
            ".cargo",
            ".venv",
            ".extern-repos",
            ".clud",
            ".fbuild",
            "node_modules",
            "target",
        } & set(path.parts):
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        relative = path.relative_to(root).as_posix()
        failures.extend(validate_discovered_pins(relative, text))
        if OLD_PIN not in text:
            continue
        if relative not in HISTORICAL_1941:
            failures.append(f"unexpected {OLD_PIN} declaration in {relative}")
    return sorted(set(failures))


def main() -> int:
    failures = validate()
    for failure in failures:
        print(f"rust-toolchain-pins: {failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
