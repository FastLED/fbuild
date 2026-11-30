#!/usr/bin/env python3
"""The artifact-serving cold-build benchmark: two arms, one report, one gate.

Decision 6 of `docs/design/artifact-serving-decisions.md` is the last cell of
FastLED/fbuild#1882, and FastLED/fbuild#2196 is the consumer it was waiting for.
It asks for one headline number *with its control arm*:

    cold_first_compile_wall_s          (framework core objects served)
    cold_first_compile_wall_s_source   (``--no-prebuilt-libs`` control, same job)
    speedup_ratio                      source / served

and for a gate: a reference-cell regression above **10 %** fails the check. Raw
JSON is the artifact of record; the page is generated from it later.

Why the control arm is not optional: the two arms are only tellable apart by
what the build itself says it did, and that is now recorded -- cell 4 of #2196
writes `prebuilt_libs: {used, source, key, sha256, fingerprint, reason}` into
`build_info_<env>.json` on every ESP32 build (compare
`crates/fbuild-build-engine/src/prebuilt_record.rs`). A served arm whose record
says `used: false` fell back to source, and a ratio computed from it would read
as a 1.00x "speedup" while measuring nothing. Decision 6 calls that a hard
failure, so this module refuses to produce a report at all: a fallback is not a
measurement.

Cold means cold: every trial runs with its own empty `FBUILD_CACHE_DIR`, so a
trial cannot inherit the previous trial's extracted framework. The caller passes
the project directory; this module never creates a sketch, because the reference
cell must be the same project the site publishes.

Usage (from the repository root, so ``ci`` is importable as a package):

    python3 -m ci.artifact_serving_bench --measure \\
        --project /path/to/reference-cell --env esp32s3 \\
        --trials 3 --out benchmark-measurements/artifact-serving --sha <sha>

    python3 -m ci.artifact_serving_bench --check \\
        --measurements benchmark-measurements/artifact-serving --fail

A nightly cannot measure a tree nobody published, and it must not fail for
that reason: the ladder resolves an *exact* fingerprint, so until a publisher
uploads one for the reference cell every served arm falls back and this module
would refuse to report at all. `--only-if-published` therefore asks the catalog
first (the same index and shard the ladder reads, with the same descriptor
validation) and exits 0 with one notice line when nothing is published for the
cell. `--baseline` points the 10 % gate at the *previous* measurement instead of
the `latest.json` this run just wrote, so a nightly's gate compares two runs
rather than a run against itself.

Warm is not optional either: decision 6 lists `warm_incremental_s` as the
no-regression guard for the non-first-build case. Every trial therefore runs a
SECOND build in the same cache root after one line is appended to the sketch's
main translation unit, and the added declaration is removed again immediately
(the original bytes are restored, and a restore that cannot be proven raises
instead of leaving the caller's project edited). The served arm answers from its
cached tree and the source arm from its installed framework, so the two warm
numbers measure the same thing: link plus one recompiled unit.

`fallback_rung_histogram`, decision 6's mirror-rot early warning, is binned
from each COLD trial's own `prebuilt_libs.source`: the ladder materializes
decision 5's rungs as an ordered URL list, so the URL that answered *is* the
rung that served, `cache` is rung 1 (a tree reused with no request at all), and
`source` is the rung-6 fallback. The record is read immediately after the cold
build, before the warm build overwrites it -- a warm build always answers
`cache`, and reading it late would report a cache reuse for a trial that
downloaded the archive (and the same for `bytes_downloaded`).

`bytes_downloaded` per arm is recorded from the served arm's own
`prebuilt_libs` block (archive size plus whether the archive was transferred).
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
from collections.abc import Iterator
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path

SCHEMA = 1
"""Schema of the measurement document; a reader refuses anything else."""

REFERENCE_CELL_CHIP = "esp32s3"
REFERENCE_PLATFORM_VERSION = "framework-arduinoespressif32-libs/core-3.3.12"
REFERENCE_OS = "ubuntu-22.04"

REGRESSION_BUDGET = 0.10
"""Decision 6: a reference-cell regression **above** 10 % fails the check."""

DATE_FORMAT_LENGTH = len("2026-11-28")
SERVED_FLAG = "--prebuilt-core"
SOURCE_FLAG = "--no-prebuilt-libs"
ARMS = ("served", "source")
PROBE_SUFFIXES = (".ino", ".cpp")
"""Translation units a warm probe may be appended to (a sketch's own sources)."""
PROBE_SKIP_DIRS = frozenset({".git", ".pio", "build", "node_modules", "target"})
"""Directories a probe search never descends into: build output is not source."""

DEFAULT_CATALOG_URLS = (
    "https://fastled.github.io/fbuild/mirror/manifest.json",
    "https://raw.githubusercontent.com/FastLED/fbuild/main/site/mirror/manifest.json",
)
"""The catalogs the serving ladder itself consults, in the ladder's order.

Mirrors `DEFAULT_SOURCES` in `crates/fbuild-packages-fetch/src/prebuilt/reader.rs`:
the probe is only honest if it asks the index the build will ask. Override with
`--catalog-url` (or, as a build does, `FBUILD_MIRROR_MANIFEST_URL`).
"""

CORE_TOOL = "prebuilt-arduino-esp32"
"""`Reader::resolve_inner` looks up `prebuilt-<framework>`; the reference cell's is this."""

CATALOG_LIMIT = 8 * 1024 * 1024
"""The reader's per-document ceiling; a bigger body is not an index it would read."""

SHA_LENGTH = len("0" * 64)

CACHE_SOURCE = "cache"
"""What `prebuilt_libs.source` says when a trial fetched nothing (#1882 rung 1).

Mirrors `CACHE_SOURCE` in `crates/fbuild-build-engine/src/prebuilt_record.rs`.
"""

SOURCE_SOURCE = "source"
"""What a build that compiled from source records: decision 5's rung 6 fallback."""

UNKNOWN_RUNG = "unknown"
"""The bin for a record that names no usable source (never a silent 0)."""


class ReportError(RuntimeError):
    """A measurement document is not one this module can read."""


class ArmError(RuntimeError):
    """One arm could not be measured, so there is no ratio to report."""


@dataclass(frozen=True)
class Cell:
    """One `(platform-version, chip, OS)` cell of the benchmark."""

    chip: str
    platform_version: str
    os: str

    def as_json(self) -> dict[str, str]:
        return {
            "chip": self.chip,
            "platform_version": self.platform_version,
            "os": self.os,
        }

    @classmethod
    def from_json(cls, value: object) -> Cell:
        document = parse_object(value, "cell")
        return cls(
            chip=parse_text(document.get("chip"), "cell.chip"),
            platform_version=parse_text(
                document.get("platform_version"), "cell.platform_version"
            ),
            os=parse_text(document.get("os"), "cell.os"),
        )


REFERENCE_CELL = Cell(
    chip=REFERENCE_CELL_CHIP,
    platform_version=REFERENCE_PLATFORM_VERSION,
    os=REFERENCE_OS,
)


@dataclass(frozen=True)
class Arm:
    """Every trial of one arm, plus what the builds themselves recorded."""

    wall_s: tuple[float, ...]
    bytes_downloaded: int | None
    prebuilt: dict[str, object] | None
    warm_s: tuple[float, ...] = ()
    served_by: tuple[str, ...] = ()

    @property
    def p50_s(self) -> float:
        if not self.wall_s:
            raise ReportError("an arm with no trials has no p50")
        return statistics.median(self.wall_s)

    @property
    def warm_p50_s(self) -> float | None:
        """Median of the warm trials, or `None` when the arm measured none."""
        if not self.warm_s:
            return None
        return statistics.median(self.warm_s)

    def histogram(self) -> dict[str, int]:
        """Decision 6's `fallback_rung_histogram`: one bin per cold trial.

        A bin is the rung that answered -- `cache` for a tree reused with no
        request, the serving host for a transfer, `source` for a rung-6
        fallback -- and the bins are sorted so two documents diff cleanly.
        """
        counts: dict[str, int] = {}
        for bin_name in self.served_by:
            counts[bin_name] = counts.get(bin_name, 0) + 1
        return dict(sorted(counts.items()))

    def as_json(self) -> dict[str, object]:
        return {
            "wall_s": list(self.wall_s),
            "p50_s": round(self.p50_s, 3),
            "bytes_downloaded": self.bytes_downloaded,
            "prebuilt": self.prebuilt,
            "warm_s": list(self.warm_s),
            "warm_incremental_s": (
                None if self.warm_p50_s is None else round(self.warm_p50_s, 3)
            ),
            "served_by": list(self.served_by),
            "fallback_rung_histogram": self.histogram(),
        }

    @classmethod
    def from_json(cls, value: object, name: str) -> Arm:
        document = parse_object(value, f"arms.{name}")
        trials = document.get("wall_s")
        if not isinstance(trials, list) or not trials:
            raise ReportError(f"arms.{name}.wall_s must be a non-empty list of seconds")
        wall = tuple(seconds(entry, f"arms.{name}.wall_s[]") for entry in trials)
        downloaded = document.get("bytes_downloaded")
        if downloaded is not None:
            if isinstance(downloaded, bool) or not isinstance(downloaded, int):
                raise ReportError(
                    f"arms.{name}.bytes_downloaded must be an integer or null"
                )
        prebuilt = document.get("prebuilt")
        if prebuilt is not None:
            prebuilt = parse_object(prebuilt, f"arms.{name}.prebuilt")
        warm = document.get("warm_s", [])
        if not isinstance(warm, list):
            raise ReportError(f"arms.{name}.warm_s must be a list of seconds")
        served_by = document.get("served_by", [])
        if not isinstance(served_by, list):
            raise ReportError(f"arms.{name}.served_by must be a list of bins")
        return cls(
            wall_s=wall,
            bytes_downloaded=downloaded,
            prebuilt=prebuilt,
            warm_s=tuple(seconds(entry, f"arms.{name}.warm_s[]") for entry in warm),
            served_by=tuple(
                parse_text(entry, f"arms.{name}.served_by[]") for entry in served_by
            ),
        )


@dataclass(frozen=True)
class Report:
    """One benchmark run: both arms of one cell, at one point in time."""

    generated_at: str
    sha: str | None
    cell: Cell
    served: Arm
    source: Arm

    def metrics(self) -> dict[str, float]:
        served = self.served.p50_s
        source = self.source.p50_s
        numbers: dict[str, float] = {
            "cold_first_compile_wall_s": round(served, 3),
            "cold_first_compile_wall_s_source": round(source, 3),
            "speedup_ratio": round(source / served, 3),
        }
        warm_served = self.served.warm_p50_s
        warm_source = self.source.warm_p50_s
        if warm_served is not None and warm_source is not None:
            numbers["warm_incremental_s"] = round(warm_served, 3)
            numbers["warm_incremental_s_source"] = round(warm_source, 3)
        return numbers

    def as_json(self) -> dict[str, object]:
        return {
            "schema": SCHEMA,
            "generated_at": self.generated_at,
            "sha": self.sha,
            "cell": self.cell.as_json(),
            "trials": max(len(self.served.wall_s), len(self.source.wall_s)),
            "arms": {"served": self.served.as_json(), "source": self.source.as_json()},
            "metrics": self.metrics(),
            "fallback_rung_histogram": self.served.histogram(),
        }

    @classmethod
    def from_json(cls, value: object) -> Report:
        document = parse_object(value, "measurement document")
        schema = document.get("schema")
        if schema != SCHEMA:
            raise ReportError(
                f"measurement document declares schema {schema!r}, not {SCHEMA}"
            )
        arms = parse_object(document.get("arms"), "arms")
        missing = [name for name in ARMS if name not in arms]
        if missing:
            raise ReportError(f"measurement document has no {', '.join(missing)} arm")
        sha = document.get("sha")
        if sha is not None and not isinstance(sha, str):
            raise ReportError("sha must be a string or null")
        return cls(
            generated_at=parse_text(document.get("generated_at"), "generated_at"),
            sha=sha,
            cell=Cell.from_json(document.get("cell")),
            served=Arm.from_json(arms["served"], "served"),
            source=Arm.from_json(arms["source"], "source"),
        )


def parse_object(value: object, what: str) -> dict[str, object]:
    """`value` as a string-keyed object, or a [`ReportError`] naming it."""
    if not isinstance(value, dict):
        raise ReportError(f"{what} is not a JSON object")
    return {str(key): entry for key, entry in value.items()}


def parse_text(value: object, what: str) -> str:
    if not isinstance(value, str) or not value:
        raise ReportError(f"{what} must be a non-empty string")
    return value


def seconds(value: object, what: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ReportError(f"{what} is not a number")
    measured = float(value)
    if measured <= 0.0:
        raise ReportError(f"{what} must be positive")
    return measured


def load_report(path: Path) -> Report:
    """Read one measurement document; a foreign or truncated one is refused."""
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ReportError(f"{path}: {error}") from error
    return Report.from_json(document)


def measure(
    *,
    fbuild: Path,
    project: Path,
    env_name: str,
    cell: Cell,
    trials: int,
    out_dir: Path,
    environment: dict[str, str] | None = None,
    sleep_between_trials_s: float = 2.0,
    sha: str | None = None,
) -> Report:
    """Run both arms of `cell` and return an unwritten [`Report`].

    Every trial gets its own empty cache root, so `cold_first_compile_wall_s`
    measures a first compile and not a framework reuse. The served arm must
    report `prebuilt_libs.used: true`; a fallback raises [`ArmError`] rather
    than quietly producing a 1.00x row (decision 6).
    """
    if trials < 1:
        raise ArmError("a measurement needs at least one trial")
    measured: dict[str, Arm] = {}
    for name, flag in (("served", SERVED_FLAG), ("source", SOURCE_FLAG)):
        wall: list[float] = []
        warm: list[float] = []
        served_by: list[str] = []
        record: dict[str, object] | None = None
        for index in range(trials):
            if index and sleep_between_trials_s > 0.0:
                time.sleep(sleep_between_trials_s)
            with tempfile.TemporaryDirectory(prefix=f"fbuild-serving-{name}-") as cache:
                wall.append(
                    run_trial(fbuild, project, env_name, name, flag, cache, environment)
                )
                # Read the COLD build's own record here, before the warm build
                # overwrites it: a warm build answers from the cache it just
                # filled, so reading it late would report `cache` and
                # `downloaded: false` for a trial that transferred the archive.
                record = read_prebuilt_record(project, env_name, name)
                enforce_arm(name, record)
                served_by.append(served_bin(record.get("source")))
                # Decision 6's `warm_incremental_s`: one more build, same cache,
                # after a single line changed in the sketch's own source.
                with warmed_source(project, nonce=index + 1):
                    warm.append(
                        run_trial(
                            fbuild,
                            project,
                            env_name,
                            name,
                            flag,
                            cache,
                            environment,
                            phase="warm",
                        )
                    )
        measured[name] = Arm(
            wall_s=tuple(wall),
            bytes_downloaded=None,
            prebuilt=record,
            warm_s=tuple(warm),
            served_by=tuple(served_by),
        )
    return Report(
        generated_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        sha=sha,
        cell=cell,
        served=measured["served"],
        source=measured["source"],
    )


def run_trial(
    fbuild: Path,
    project: Path,
    env_name: str,
    arm: str,
    flag: str,
    cache: str,
    environment: dict[str, str] | None,
    *,
    phase: str = "cold",
) -> float:
    """One build of one arm; its wall-clock seconds, or [`ArmError`].

    `phase` names the build in a failure message: a cold failure and a warm
    failure are different bugs and a log must say which one happened.
    """
    child = dict(os.environ)
    child.pop("FBUILD_PREBUILT_CORE", None)
    child.pop("FBUILD_NO_PREBUILT_LIBS", None)
    child.update(environment or {})
    child["FBUILD_CACHE_DIR"] = cache
    command = [
        str(fbuild),
        "build",
        str(project),
        "-e",
        env_name,
        "--no-timestamp",
        flag,
    ]
    started = time.monotonic()
    completed = subprocess.run(
        command,
        cwd=project,
        capture_output=True,
        text=True,
        check=False,
        env=child,
    )
    elapsed = time.monotonic() - started
    if completed.returncode != 0:
        tail = (completed.stderr or completed.stdout).strip().splitlines()[-3:]
        label = f"the {arm} arm" if phase == "cold" else f"the {arm} {phase} arm"
        raise ArmError(f"{label} exited {completed.returncode}: {' | '.join(tail)}")
    return round(elapsed, 3)


def perturbable_source(project: Path) -> Path:
    """The sketch translation unit a warm probe is appended to.

    Deterministic (the first `.ino`, else the first `.cpp`, in path order) so
    two runs of the benchmark perturb the same file, and build output is never
    mistaken for source.
    """
    candidates = sorted(
        path
        for path in project.rglob("*")
        if path.is_file()
        and path.suffix in PROBE_SUFFIXES
        and not any(part in PROBE_SKIP_DIRS for part in path.relative_to(project).parts)
    )
    if not candidates:
        raise ArmError(
            f"{project} has no {' or '.join(PROBE_SUFFIXES)} file to measure a warm "
            "build on; `warm_incremental_s` needs one source the sketch owns"
        )
    return candidates[0]


@contextlib.contextmanager
def warmed_source(project: Path, *, nonce: int) -> Iterator[Path]:
    """Append one exported definition to the sketch's main unit, then undo it.

    A comment change is worthless here: the compiler's cache hashes what the
    preprocessor produced, so a comment can hit the previous object and report a
    warm build that compiled nothing. The probe is an external-linkage constant,
    which cannot be elided, cannot warn as unused, and changes exactly one unit.

    The original bytes are restored on every exit path, and the restore itself
    is verified -- leaving the caller's project edited is not an acceptable
    failure mode for a measurement.
    """
    path = perturbable_source(project)
    original = path.read_bytes()
    marker = f'\nextern "C" const unsigned fbuild_serving_probe_{nonce} = {nonce}u;\n'
    path.write_bytes(original + marker.encode("utf-8"))
    try:
        yield path
    finally:
        path.write_bytes(original)
        if path.read_bytes() != original:
            raise ArmError(f"could not restore {path} after the warm trial")


def served_bin(source: object) -> str:
    """The histogram bin for one build's `prebuilt_libs.source`.

    The ladder's rungs are realized as an ordered URL list (decision 5), so the
    URL that answered *is* the rung that served: bin by its host, which is the
    unit a provider outage is reported in. `cache` and `source` are their own
    bins; anything unreadable is `unknown` rather than silently dropped.
    """
    if not isinstance(source, str) or not source:
        return UNKNOWN_RUNG
    if source in (CACHE_SOURCE, SOURCE_SOURCE):
        return source
    parsed = urllib.parse.urlsplit(source)
    if parsed.scheme and parsed.hostname:
        return parsed.hostname
    return UNKNOWN_RUNG


def read_prebuilt_record(project: Path, env_name: str, arm: str) -> dict[str, object]:
    """The `prebuilt_libs` block of this build's `build_info_<env>.json`."""
    path = project / f"build_info_{env_name}.json"
    try:
        outer = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ArmError(
            f"the {arm} arm wrote no readable {path.name}: {error}"
        ) from error
    document = parse_object_or_empty(outer, path.name)
    inner = parse_object_or_empty(document.get(env_name), f"{path.name}[{env_name}]")
    record = inner.get("prebuilt_libs")
    if not isinstance(record, dict):
        raise ArmError(f"the {arm} arm's {path.name} has no prebuilt_libs block")
    return {str(key): entry for key, entry in record.items()}


def parse_object_or_empty(value: object, what: str) -> dict[str, object]:
    if not isinstance(value, dict):
        raise ArmError(f"{what} is not a JSON object")
    return {str(key): entry for key, entry in value.items()}


def enforce_arm(name: str, record: dict[str, object]) -> None:
    """A served arm that fell back is a hard failure, not a 1.00x row."""
    used = record.get("used")
    if name == "served" and used is not True:
        reason = record.get("reason")
        raise ArmError(
            "the served arm fell back to source "
            f"({reason or 'no reason recorded'}); a fallback is not a measurement "
            "(#1882 decision 6)"
        )
    if name == "source" and used is not False:
        raise ArmError(
            "the control arm reports a served artifact; --no-prebuilt-libs did not hold"
        )


def write_report(out_dir: Path, report: Report) -> Path:
    """Write `<YYYY-MM-DD>.json` under `out_dir`, atomically."""
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"{report.generated_at[:DATE_FORMAT_LENGTH]}.json"
    staging = path.with_suffix(".json.tmp")
    staging.write_text(json.dumps(report.as_json(), indent=2) + "\n", encoding="utf-8")
    staging.replace(path)
    return path


def merge_latest(out_dir: Path, report: Report) -> Report:
    """Keep `latest.json` on the NEWEST run; an older report never replaces it.

    Two overlapping benchmark runs publish into the same directory (the same
    overlap `ci/publish_bench_site.py` handles for the site overlay), so a run
    that finishes last must not hand the site an older measurement.
    """
    path = out_dir / "latest.json"
    current: Report | None = None
    if path.exists():
        try:
            current = load_report(path)
        except ReportError:
            current = None
    kept = report
    if current is not None and current.generated_at > report.generated_at:
        kept = current
    if kept is report:
        out_dir.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(report.as_json(), indent=2) + "\n", encoding="utf-8")
    return kept


def gate(
    report: Report,
    baseline: Report | None,
    *,
    reference: Cell = REFERENCE_CELL,
    budget: float = REGRESSION_BUDGET,
) -> dict[str, object]:
    """Decision 6's regression gate for one fresh measurement."""
    verdict: dict[str, object] = {
        "verdict": "pass",
        "reference_cell": report.cell == reference,
        "budget": budget,
        "baseline_s": None,
        "change": None,
        "reason": "not the reference cell; reported, never gated",
    }
    if report.cell != reference:
        return verdict
    if baseline is None or baseline.cell != reference:
        verdict["reason"] = "no reference-cell baseline yet"
        return verdict
    previous = baseline.served.p50_s
    current = report.served.p50_s
    change = (current - previous) / previous
    verdict["baseline_s"] = round(previous, 3)
    verdict["change"] = round(change, 6)
    warm_change = warm_regression(report, baseline)
    verdict["warm_change"] = None if warm_change is None else round(warm_change, 6)
    warm_share = 0.0 if warm_change is None else warm_change * 100
    cold_bad = change > budget
    warm_bad = warm_change is not None and warm_change > budget
    if cold_bad and warm_bad:
        verdict["verdict"] = "fail"
        verdict["reason"] = (
            f"cold_first_compile_wall_s regressed {change * 100:.1f}% "
            f"({previous:.1f}s -> {current:.1f}s) and warm_incremental_s "
            f"regressed {warm_share:.1f}% on the reference cell; "
            f"the budget is {budget * 100:.0f}%"
        )
    elif cold_bad:
        verdict["verdict"] = "fail"
        verdict["reason"] = (
            f"cold_first_compile_wall_s regressed {change * 100:.1f}% "
            f"({previous:.1f}s -> {current:.1f}s) on the reference cell; "
            f"the budget is {budget * 100:.0f}%"
        )
    elif warm_bad:
        verdict["verdict"] = "fail"
        verdict["reason"] = (
            f"warm_incremental_s regressed {warm_share:.1f}% on the "
            f"reference cell; the budget is {budget * 100:.0f}%"
        )
    else:
        verdict["reason"] = (
            f"within the {budget * 100:.0f}% budget ({change * 100:+.1f}% cold)"
        )
    return verdict


def warm_regression(report: Report, baseline: Report) -> float | None:
    """Fractional change in the served arm's warm p50, or `None` without one.

    A baseline measured before this document carried warm trials (schema 1 was
    additive) has nothing to compare, and inventing a zero would read as an
    infinite regression.
    """
    previous = baseline.served.warm_p50_s
    current = report.served.warm_p50_s
    if previous is None or current is None or previous <= 0.0:
        return None
    return (current - previous) / previous


def measurement_files(out_dir: Path) -> list[Path]:
    """Every dated measurement document in `out_dir`, newest last."""
    if not out_dir.is_dir():
        return []
    dated = [
        path
        for path in out_dir.glob("*.json")
        if path.name != "latest.json" and len(path.stem) == DATE_FORMAT_LENGTH
    ]
    return sorted(dated, key=lambda path: path.stem)


@dataclass(frozen=True)
class Publication:
    """Whether the catalog offers a tree the served arm could hydrate."""

    present: bool
    reason: str


def catalog_version(platform_version: str = REFERENCE_PLATFORM_VERSION) -> str:
    """The catalog's version for a platform slice key: `.../core-3.3.12` -> `3.3.12`.

    `PrebuiltCorePlan::core_version` is `Esp32Framework::base.version`, the
    framework package's own `3.3.12`, and `Reader::resolve_inner` compares the
    catalog's `channels`/`releases[].version` against exactly that. The `core-`
    prefix belongs to the slice archive's name, not to the version.
    """
    segment = platform_version.rsplit("/", 1)[-1]
    return segment.removeprefix("core-")


def catalog_sources(
    cli_sources: list[str] | None = None,
    environment: dict[str, str] | None = None,
) -> tuple[str, ...]:
    """Where to look for a published tree: flags, then env, then the ladder's defaults."""
    if cli_sources:
        return tuple(cli_sources)
    override = (environment or {}).get("FBUILD_MIRROR_MANIFEST_URL", "")
    split = [part for part in override.replace(",", " ").split() if part]
    return tuple(split) or DEFAULT_CATALOG_URLS


def published_tree(
    sources: tuple[str, ...],
    *,
    version: str,
    arch: str,
    timeout_s: float = 20.0,
) -> Publication:
    """Does any index in `sources` publish a tree for `arch` at `version`?

    Every step mirrors `Reader::resolve_inner`, in its order: the index must be an
    `Index` of the current schema, it must carry a `prebuilt-<framework>` tool,
    the shard it points at must match the descriptor's pinned size **and**
    SHA-256, and that shard must offer a release at `version` with a platform
    entry for this MCU and an `fp-` flavor. An exact fingerprint is only knowable
    after a build, so the flavor is matched by shape: this answers "is anything
    published", never "is *this* tree published" -- the served arm's own
    `prebuilt_libs.used` is what proves the exact match.
    """
    for source in sources:
        body = _fetch_bytes(source, timeout_s)
        if body is None:
            continue
        descriptor = _descriptor_of(_json_object(body), CORE_TOOL)
        if descriptor is None:
            continue
        url, sha256_hex, size = descriptor
        shard = _fetch_bytes(urllib.parse.urljoin(source, url), timeout_s)
        if shard is None or not _matches_descriptor(shard, sha256_hex, size):
            continue
        offer = _offer_of(_json_object(shard), version=version, arch=arch)
        if offer is not None:
            return Publication(present=True, reason=offer)
    return Publication(
        present=False,
        reason=(
            f"no published prebuilt tree for {CORE_TOOL} {version} / {arch} in "
            f"{len(sources)} catalog(s)"
        ),
    )


def _fetch_bytes(url: str, timeout_s: float) -> bytes | None:
    """`url`'s body, or `None` when it is unreachable, huge, or not UTF-8 JSON later."""
    try:
        with urllib.request.urlopen(url, timeout=timeout_s) as response:
            body = response.read(CATALOG_LIMIT + 1)
    except (OSError, ValueError):
        return None
    return body if len(body) <= CATALOG_LIMIT else None


def _json_object(body: bytes) -> dict[str, object] | None:
    try:
        document = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    return _object(document)


def _object(value: object) -> dict[str, object] | None:
    if not isinstance(value, dict):
        return None
    return {str(key): entry for key, entry in value.items()}


def _descriptor_of(
    index: dict[str, object] | None, tool: str
) -> tuple[str, str, int] | None:
    """`(url, sha256, size_bytes)` for `tool`, or `None` when the index is unusable."""
    if (
        index is None
        or index.get("kind") != "Index"
        or index.get("schema_version") != SCHEMA
    ):
        return None
    tools = _object(index.get("tools"))
    entry = _object((tools or {}).get(tool))
    descriptor = _object((entry or {}).get("descriptor"))
    if descriptor is None:
        return None
    url = descriptor.get("url")
    sha256_hex = descriptor.get("sha256")
    size = descriptor.get("size_bytes")
    if not isinstance(url, str) or not _is_sha(sha256_hex):
        return None
    if isinstance(size, bool) or not isinstance(size, int) or size <= 0:
        return None
    return url, str(sha256_hex), size


def _is_sha(value: object) -> bool:
    if not isinstance(value, str) or len(value) != SHA_LENGTH:
        return False
    return all(character in "0123456789abcdef" for character in value)


def _matches_descriptor(body: bytes, sha256_hex: str, size: int) -> bool:
    """The reader's own contract: an exact size and digest, then the `Catalog` shape."""
    if len(body) != size:
        return False
    return hashlib.sha256(body).hexdigest() == sha256_hex


def _offer_of(
    catalog: dict[str, object] | None, *, version: str, arch: str
) -> str | None:
    """One line naming the platform entry that covers this cell, or `None`."""
    if not _is_our_catalog(catalog, version):
        return None
    releases = (catalog or {}).get("releases")
    for entry in releases if isinstance(releases, list) else []:
        release = _object(entry)
        if release is None or release.get("version") != version:
            continue
        platforms = release.get("platforms")
        for covered in platforms if isinstance(platforms, list) else []:
            flavor = _flavor_for(covered, arch)
            if flavor is not None:
                return f"{CORE_TOOL} {version} / {arch} publishes {flavor}"
    return None


def _is_our_catalog(catalog: dict[str, object] | None, version: str) -> bool:
    """`Reader::resolve_inner`'s own catalog identity checks, in its order."""
    if catalog is None or catalog.get("kind") != "Catalog":
        return False
    if catalog.get("schema_version") != SCHEMA or catalog.get("tool") != CORE_TOOL:
        return False
    channels = _object(catalog.get("channels")) or {}
    return channels.get(version) == version


def _flavor_for(covered: object, arch: str) -> str | None:
    """The `fp-` flavor of a platform entry that covers `arch`, or `None`."""
    entry = _object(covered)
    if entry is None:
        return None
    cell = _object(entry.get("platform")) or {}
    flavor = (_object(entry.get("variant")) or {}).get("flavor")
    if cell.get("os") != "none" or cell.get("arch") != arch:
        return None
    if isinstance(flavor, str) and flavor.startswith("fp-"):
        return flavor
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="The artifact-serving cold-build benchmark: two arms, one report, one gate."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--measure", action="store_true", help="run both arms and write a report"
    )
    mode.add_argument(
        "--check", action="store_true", help="gate the newest run against latest"
    )
    parser.add_argument(
        "--measurements", type=Path, help="measurements directory (--check)"
    )
    parser.add_argument("--fail", action="store_true", help="exit 3 on a gate failure")
    parser.add_argument(
        "--fbuild", type=Path, default=Path("fbuild"), help="fbuild binary"
    )
    parser.add_argument("--project", type=Path, help="the reference-cell project")
    parser.add_argument(
        "--env", default="esp32s3", help="PlatformIO environment to build"
    )
    parser.add_argument("--trials", type=int, default=3, help="cold trials per arm")
    parser.add_argument("--out", type=Path, help="measurements directory (--measure)")
    parser.add_argument("--sha", default=None, help="commit the measurement belongs to")
    parser.add_argument(
        "--only-if-published",
        action="store_true",
        help="measure only when the catalog publishes a tree for this cell; else exit 0",
    )
    parser.add_argument(
        "--catalog-url",
        action="append",
        default=None,
        help="mirror index to probe (repeatable; default: the ladder's own sources)",
    )
    parser.add_argument(
        "--catalog-version",
        default=None,
        help="framework version the catalog publishes under (default: from --platform-version)",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="report to gate against (--check); default: latest.json in --measurements",
    )
    parser.add_argument("--chip", default=REFERENCE_CELL_CHIP)
    parser.add_argument("--platform-version", default=REFERENCE_PLATFORM_VERSION)
    parser.add_argument("--os", default=REFERENCE_OS)
    arguments = parser.parse_args(argv)

    if arguments.check:
        return check(
            arguments.measurements, fail=arguments.fail, baseline=arguments.baseline
        )
    if arguments.project is None or arguments.out is None:
        parser.error("--measure needs --project and --out")
    cell = Cell(
        chip=arguments.chip,
        platform_version=arguments.platform_version,
        os=arguments.os,
    )
    if arguments.only_if_published:
        publication = published_tree(
            catalog_sources(arguments.catalog_url),
            version=arguments.catalog_version
            or catalog_version(arguments.platform_version),
            arch=cell.chip,
        )
        if not publication.present:
            print(
                f"artifact-serving bench: skipped -- {publication.reason}; nothing measured"
            )
            return 0
    try:
        report = measure(
            fbuild=arguments.fbuild,
            project=arguments.project,
            env_name=arguments.env,
            cell=cell,
            trials=arguments.trials,
            out_dir=arguments.out,
            sha=arguments.sha,
        )
    except ArmError as error:
        print(f"artifact-serving bench: {error}", file=sys.stderr)
        return 1
    path = write_report(arguments.out, report)
    merge_latest(arguments.out, report)
    metrics = report.metrics()
    print(f"artifact-serving bench: rungs {json.dumps(report.served.histogram())}")
    print(
        f"artifact-serving bench: {cell.chip} served {metrics['cold_first_compile_wall_s']}s "
        f"vs source {metrics['cold_first_compile_wall_s_source']}s "
        f"= {metrics['speedup_ratio']}x -> {path}"
    )
    return 0


def check(
    measurements: Path | None, *, fail: bool, baseline: Path | None = None
) -> int:
    """Gate the newest dated report against `baseline` (default: `latest.json`).

    A nightly cannot use the default: `--measure` has just written `latest.json`,
    so the comparison would be the run against itself and every night would pass
    at 0 %. `--baseline` names the previous measurement instead.
    """
    if measurements is None:
        print("artifact-serving bench: --check needs --measurements", file=sys.stderr)
        return 1
    candidates = measurement_files(measurements)
    if not candidates:
        print(f"artifact-serving bench: no reports in {measurements}; nothing to gate")
        return 0
    latest_path = baseline if baseline is not None else measurements / "latest.json"
    try:
        report = load_report(candidates[-1])
        previous = load_report(latest_path) if latest_path.exists() else None
    except ReportError as error:
        print(f"artifact-serving bench: {error}", file=sys.stderr)
        return 1
    verdict = gate(report, previous)
    print(json.dumps(verdict, indent=2))
    if verdict["verdict"] == "fail":
        print(f"artifact-serving bench: FAIL - {verdict['reason']}", file=sys.stderr)
        return 3 if fail else 0
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
