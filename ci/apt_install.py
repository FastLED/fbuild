"""Install Debian runtime packages for CI steps: idempotent and container-fast.

Every Linux lane used to pay two `apt-get` calls that did nothing useful:

* **`apt-get update` on an image that already carries the package.** The
  header set the lanes need (``libudev-dev``, ``pkg-config``) is present on
  ``ubuntu-24.04`` already, so the ~4-20 s index refresh and the install scan
  were pure overhead on the majority of runs (fbuild#2415 proposal 3).
* **Overlayfs fsync storms.** A CI container's filesystem is an ephemeral
  overlay, so dpkg's per-file ``fsync()`` buys no durability and dominates the
  install of anything large (``kernal-api/ci/runner_setup.py`` measured 25-45
  min runs collapsing to ~15 s with ``--force-unsafe-io``).

So the lane asks this module instead of spelling out ``apt-get``:
``sudo python3 -P ci/apt_install.py libudev-dev pkg-config``. The module

1. probes every requested package with ``dpkg-query -W`` and returns 0 without
   touching the network when all of them are ``install ok installed`` (the
   common case, and the only one a hosted runner hits);
2. otherwise runs one ``apt-get update`` plus one ``apt-get install`` with the
   resilience options the workflows already carried and the container-fast
   pair: ``APT::Install-Recommends=false`` (skip the recommended runtime set --
   systemd/udev/docs -- which a build lane never uses) and
   ``Dpkg::Options::=--force-unsafe-io`` (drop the per-file fsync).

Keep the flake surface small: stdlib only, no ``uv``, no Node action, so a
forge-quick job (256 MiB) can run it.

Usage:
    sudo python3 -P ci/apt_install.py libudev-dev pkg-config
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from typing import Callable, Sequence

# Mirror flakiness the workflows already absorbed: retry, and bound every
# acquire so a trickling mirror cannot hang the lane.
APT_RESILIENCE: tuple[str, ...] = (
    "-o",
    "Acquire::Retries=3",
    "-o",
    "Acquire::http::Timeout=30",
    "-o",
    "Acquire::https::Timeout=30",
)

# Skip the recommended runtime set and dpkg's per-file fsync inside an
# ephemeral CI container (kernal-api/ci/runner_setup.py: 25-45 min -> ~15 s).
APT_FAST_CONTAINER: tuple[str, ...] = (
    "-o",
    "APT::Install-Recommends=false",
    "-o",
    "Dpkg::Options::=--force-unsafe-io",
)

APT_OPTIONS: tuple[str, ...] = APT_RESILIENCE + APT_FAST_CONTAINER

INSTALLED_STATUS = "install ok installed"

Runner = Callable[[Sequence[str]], int]


def run(command: Sequence[str]) -> int:
    """Run one command, streaming its output, and return its exit status."""

    print("apt-install: " + " ".join(command), flush=True)
    try:
        return subprocess.run(list(command), check=False).returncode
    except OSError as error:
        print(f"apt-install: cannot run {command[0]}: {error}", file=sys.stderr)
        return 1


def packages_installed(packages: Sequence[str]) -> bool:
    """True when ``dpkg-query`` reports every package as installed.

    A missing ``dpkg-query``, a non-zero status (an unknown package exits 1) or
    any status other than ``install ok installed`` answers False, which only
    means "ask apt" -- the conservative direction.
    """

    if not packages:
        return True
    probe = ["dpkg-query", "-W", "-f=${Status}\\n", *packages]
    try:
        result = subprocess.run(probe, capture_output=True, text=True, check=False)
    except OSError:
        return False
    if result.returncode != 0:
        return False
    statuses = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    return len(statuses) == len(packages) and all(
        status == INSTALLED_STATUS for status in statuses
    )


def apt_commands(packages: Sequence[str]) -> list[list[str]]:
    """The two commands an install needs, with every option the lanes pin."""

    return [
        ["sudo", "apt-get", *APT_OPTIONS, "update"],
        ["sudo", "apt-get", *APT_OPTIONS, "install", "--yes", *packages],
    ]


def apt_install(packages: Sequence[str], runner: Runner = run) -> int:
    """Install ``packages`` unless every one is already present."""

    if packages_installed(packages):
        print("apt-install: already installed: " + " ".join(packages), flush=True)
        return 0
    status = 0
    for command in apt_commands(packages):
        status = runner(command)
        if status != 0:
            break
    return status


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Install Debian packages for CI.")
    parser.add_argument(
        "packages",
        nargs="+",
        metavar="PACKAGE",
        help="a package name, or several; already-installed sets are a no-op",
    )
    arguments = parser.parse_args(argv)
    return apt_install(arguments.packages)


if __name__ == "__main__":
    raise SystemExit(main())
