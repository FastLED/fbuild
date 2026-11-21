"""The Dylint job's step bodies, shared by dylint.yml and the host local gate.

``.github/workflows/dylint.yml`` runs each step through this module, and
``ci/local_dylint_gate.py`` runs the same functions natively on a Linux x64
host. One implementation means the hosted job and the local proof cannot
drift: the host lane used to replay the workflow inside a 4-CPU act container
that rebuilt the Dylint driver and nightly check tree cold on every run.

Usage (from the repository root):
    uv run --no-project python -m ci.dylint_steps fmt
    uv run --no-project python -m ci.dylint_steps test-libraries
    uv run --no-project python -m ci.dylint_steps workspace --all-targets true
"""

from __future__ import annotations

import argparse
import os
import platform
import subprocess
import sys
import tomllib
from collections.abc import Mapping
from pathlib import Path

from ci.check_rust_toolchain_pins import NIGHTLY_PIN

ROOT = Path(__file__).resolve().parent.parent
HOST = "x86_64-unknown-linux-gnu"
BASELINE = Path("dylints/enforce_platform_boundary/src/baseline.txt")
PREPARE_TOOL_DIR = "soldr: dylint prepare: tool bin dir "
Env = Mapping[str, str]


def run(argv: list[str], env: Env, root: Path = ROOT) -> None:
    print(f"dylint-steps: $ {' '.join(argv)}", flush=True)
    subprocess.run(argv, cwd=root, env=dict(env), check=True)


def python(script: str, *args: str) -> list[str]:
    return ["uv", "run", "--no-project", "python", f"ci/{script}", *args]


def without_toolchain(env: Env) -> dict[str, str]:
    """setup-soldr pins the stable toolchain; Dylint resolves its own nightly."""
    return {key: value for key, value in env.items() if key != "RUSTUP_TOOLCHAIN"}


def with_nightly(env: Env) -> dict[str, str]:
    return {**env, "RUSTUP_TOOLCHAIN": NIGHTLY_PIN}


def lint_manifests(root: Path = ROOT) -> list[str]:
    """`find dylints -mindepth 2 -maxdepth 2 -name Cargo.toml | sort`."""
    return sorted(
        str(path.relative_to(root)) for path in root.glob("dylints/*/Cargo.toml")
    )


def validate_allowlists(env: Env, root: Path = ROOT) -> None:
    run(python("check_dylint_allowlists.py"), env, root)


def validate_ledgers(env: Env, root: Path = ROOT) -> None:
    run(python("enforce_platform_boundary.py", "--print-totals"), env, root)


def validate_policy(env: Env, root: Path = ROOT) -> None:
    validate_allowlists(env, root)
    validate_ledgers(env, root)


def fetch_main(env: Env, root: Path = ROOT) -> list[str]:
    """Fetch main into FETCH_HEAD without unshallowing or shallowing the clone.

    A hosted checkout is shallow, so it fetches one commit as before. A full
    local clone must not gain `--depth`, which would make it shallow.
    """
    shallow = (
        subprocess.run(
            ["git", "rev-parse", "--is-shallow-repository"],
            cwd=root,
            env=dict(env),
            check=True,
            stdout=subprocess.PIPE,
            text=True,
        ).stdout.strip()
        == "true"
    )
    return [
        "git",
        "fetch",
        "--no-tags",
        *(["--depth=1"] if shallow else []),
        "origin",
        "main",
    ]


def shrink_fbuild_allowlist(env: Env, root: Path = ROOT) -> None:
    run(fetch_main(env, root), env, root)
    run(python("check_fbuild_path_baseline.py", "--base", "FETCH_HEAD"), env, root)


def prepare(env: Env, root: Path = ROOT) -> list[str]:
    """Prepare the prebuilt tools; return the tool bin dirs soldr reports."""
    argv = ["soldr", "dylint", "prepare"]
    print(f"dylint-steps: $ {' '.join(argv)}", flush=True)
    result = subprocess.run(
        argv,
        cwd=root,
        env=without_toolchain(env),
        check=False,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    print(result.stdout, end="", flush=True)
    result.check_returncode()
    return [
        line.removeprefix(PREPARE_TOOL_DIR).strip()
        for line in result.stdout.splitlines()
        if line.startswith(PREPARE_TOOL_DIR)
    ]


def install_rustfmt(env: Env, root: Path = ROOT) -> None:
    run(
        ["soldr", "rustup", "component", "add", "--toolchain", NIGHTLY_PIN, "rustfmt"],
        env,
        root,
    )


def check_formatting(env: Env, root: Path = ROOT) -> None:
    for manifest in lint_manifests(root):
        run(
            [
                "soldr",
                "cargo",
                "fmt",
                "--manifest-path",
                manifest,
                "--all",
                "--",
                "--check",
            ],
            with_nightly(env),
            root,
        )


def host_triple(env: Env, root: Path = ROOT) -> str:
    verbose = subprocess.run(
        ["soldr", "rustc", "-vV"],
        cwd=root,
        env=with_nightly(env),
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout
    return next(
        line.removeprefix("host: ")
        for line in verbose.splitlines()
        if line.startswith("host: ")
    )


def library_test_env(env: Env, root: Path = ROOT) -> dict[str, str]:
    """Stage the driver and short nightly name the Dylint UI runner reads.

    UI fixtures launch nested Cargo outside soldr's Dylint front door, so the
    rustup proxy must be visible and the verified driver (DYLINT_DRIVER_PATH)
    must exist under both the host-qualified and the short nightly names.
    """
    cargo_bin = Path(env.get("CARGO_HOME") or Path.home() / ".cargo") / "bin"
    driver_path = env.get("DYLINT_DRIVER_PATH")
    if not driver_path:
        raise SystemExit(
            "DYLINT_DRIVER_PATH must name the verified Dylint driver directory"
        )
    rustup_home = Path(env.get("RUSTUP_HOME") or Path.home() / ".rustup")
    qualified = f"{NIGHTLY_PIN}-{host_triple(env, root)}"
    for required in (Path(driver_path) / qualified, Path(driver_path) / NIGHTLY_PIN):
        if not (required / "dylint-driver").is_file():
            raise SystemExit(f"missing Dylint driver: {required / 'dylint-driver'}")
    toolchains = rustup_home / "toolchains"
    if not (toolchains / qualified).is_dir():
        raise SystemExit(f"missing Dylint toolchain: {toolchains / qualified}")
    # The driver reads RUSTUP_HOME/toolchains/$RUSTUP_TOOLCHAIN literally.
    run(["ln", "-sfnT", qualified, str(toolchains / NIGHTLY_PIN)], env, root)
    return {
        **with_nightly(env),
        "PATH": f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}",
        "CARGO_TARGET_DIR": str(root / "target" / "dylint-tests"),
    }


def test_libraries(env: Env, root: Path = ROOT) -> None:
    test_env = library_test_env(env, root)
    for manifest in lint_manifests(root):
        run(["soldr", "cargo", "test", "--manifest-path", manifest], test_env, root)


def platform_packages(baseline: str) -> list[str]:
    """Crates with target-specific source in the boundary baseline.

    An empty baseline is legitimate (nothing to police cross-target); a
    non-empty one whose rows stop naming crates is a parse regression.
    """
    rows = [
        line.split("\t")
        for line in baseline.splitlines()
        if line and not line.startswith("#")
    ]
    if any(not row[0].startswith("crates/") for row in rows):
        raise SystemExit("platform-boundary baseline row does not name a crate")
    packages = sorted({row[0].split("/")[1] for row in rows})
    if not rows:
        print(
            "platform-boundary baseline is empty: no cross-target passes needed",
            flush=True,
        )
    return packages


def shipping_targets(root: Path = ROOT) -> list[str]:
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    return list(manifest["workspace"]["metadata"]["soldr"]["targets"])


def workspace_targets(
    all_targets: bool, full_targets: bool, packages: list[str], root: Path = ROOT
) -> list[str]:
    if all_targets:
        return shipping_targets(root)
    if full_targets and packages:
        return [HOST, "x86_64-pc-windows-msvc", "x86_64-apple-darwin"]
    return [HOST]


def dylint_pass(
    triple: str, all_targets: bool, packages: list[str]
) -> tuple[list[str], dict[str, str]]:
    """The `soldr dylint` argv and extra env for one target pass."""
    cross = (
        {"PYO3_CROSS": "1", "PYO3_CROSS_PYTHON_VERSION": "3.10"}
        if all_targets and triple != HOST
        else {}
    )
    scope = (
        ["--workspace"]
        if all_targets or triple == HOST
        else [arg for package in packages for arg in ("--package", package)]
    )
    return [
        "soldr",
        "dylint",
        "--all",
        "--",
        *scope,
        "--all-targets",
        "--target",
        triple,
    ], cross


def lint_workspace(
    env: Env, all_targets: bool, full_targets: bool, root: Path = ROOT
) -> None:
    packages = platform_packages((root / BASELINE).read_text(encoding="utf-8"))
    # A soldr verdict hit would skip the pass and leave no observation TSVs.
    base = {**without_toolchain(env), "SOLDR_VERDICTS": "off"}
    failed: list[str] = []
    for triple in workspace_targets(all_targets, full_targets, packages, root):
        argv, cross = dylint_pass(triple, all_targets, packages)
        observed = root / "target" / f"platform-boundary-dylint-observed-{triple}.tsv"
        observed.unlink(missing_ok=True)
        pass_env = {**base, **cross, "FBUILD_PLATFORM_BOUNDARY_OBSERVED": str(observed)}
        try:
            run(argv, pass_env, root)
            run(
                python(
                    "enforce_platform_boundary.py",
                    "--dylint-observed",
                    str(observed),
                    "--print-totals",
                ),
                base,
                root,
            )
        except subprocess.CalledProcessError:
            failed.append(triple)
    if failed:
        raise SystemExit(f"Dylint failed for: {', '.join(failed)}")


def flag(value: str) -> bool:
    return value == "true"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="step", required=True)
    sub.add_parser("fmt")
    sub.add_parser("test-libraries")
    workspace = sub.add_parser("workspace")
    workspace.add_argument("--all-targets", default="false")
    workspace.add_argument("--full-targets", default="false")
    args = parser.parse_args(argv)
    if platform.system() != "Linux":
        raise SystemExit("Dylint steps run on a Linux builder")
    env = dict(os.environ)
    if args.step == "fmt":
        check_formatting(env)
    elif args.step == "test-libraries":
        test_libraries(env)
    else:
        lint_workspace(env, flag(args.all_targets), flag(args.full_targets))
    return 0


if __name__ == "__main__":
    sys.exit(main())
