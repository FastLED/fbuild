"""The artifact-serving bench must measure two distinct arms, or say nothing.

Decision 6 of `docs/design/artifact-serving-decisions.md` asks for one headline
number *with its control arm*: `cold_first_compile_wall_s` with prebuilt libs and
`cold_first_compile_wall_s_source` from a `--no-prebuilt-libs` run in the same
job, plus a gate that fails a regression above 10% on the reference cell.

A ratio computed from two runs that both compiled from source reads exactly like
a 1.00x speedup, and nothing downstream can tell the difference -- decision 6's
whole point is that a served arm which silently fell back is *not* a
measurement. These tests drive the real seams: a real `fbuild` shim that writes
the real `build_info_<env>.json` shape (`{ "<env>": { "prebuilt_libs": ... } }`,
compare `crates/fbuild-build-engine/src/build_info.rs`), real trial caches, real
JSON files.
"""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

from ci import artifact_serving_bench as bench


def mapping(value: object) -> dict[str, object]:
    """`value` as a JSON object, so a test reads fields instead of types."""
    if not isinstance(value, dict):
        raise AssertionError(f"not a JSON object: {value!r}")
    return {str(key): entry for key, entry in value.items()}


def number(value: object) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise AssertionError(f"not a number: {value!r}")
    return float(value)


def trials_of(arms: dict[str, object], name: str) -> list[object]:
    trials = mapping(arms[name])["wall_s"]
    if not isinstance(trials, list):
        raise AssertionError(f"arms.{name}.wall_s is not a list")
    return trials


def argv_of(entry: dict[str, object]) -> list[object]:
    argv = entry["argv"]
    if not isinstance(argv, list):
        raise AssertionError(f"argv is not a list: {argv!r}")
    return argv


SHIM = """#!{python}
import json, os, sys, time

args = sys.argv[1:]
project = args[1]
probe = False
for root, dirs, names in os.walk(project):
    dirs[:] = [d for d in dirs if d not in (".git", ".pio", "build", "node_modules", "target")]
    for name in names:
        if name.endswith((".ino", ".cpp")):
            with open(os.path.join(root, name), encoding="utf-8", errors="ignore") as handle:
                if "fbuild_serving_probe" in handle.read():
                    probe = True
log = os.environ.get("SHIM_LOG")
if log:
    with open(log, "a", encoding="utf-8") as handle:
        handle.write(json.dumps({{"argv": args, "cache": os.environ.get("FBUILD_CACHE_DIR"), "probe": probe}}) + "\\n")

served = "--prebuilt-core" in args
if os.environ.get("SHIM_FORCE_SOURCE") == "1":
    served = False
time.sleep(float(os.environ.get("SHIM_SLEEP", "0.01")))
if probe and os.environ.get("SHIM_FAIL_ON_PROBE") == "1":
    raise SystemExit(9)
env_name = args[args.index("-e") + 1]
if served:
    record = {{
        "used": True,
        "source": "cache" if probe else "https://mirror-two.example/core.tar.zst",
        "key": "arduino-esp32/3.3.12/esp32s3/fp-0123456789abcdef",
        "sha256": "0123456789abcdef",
        "fingerprint": "0123456789abcdef" * 4,
        "reason": None,
        "downloaded": not probe,
    }}
else:
    record = {{
        "used": False,
        "source": "source",
        "key": None,
        "sha256": None,
        "fingerprint": "0123456789abcdef" * 4,
        "reason": "prebuilt core: no published tree for this identity",
    }}
path = os.path.join(project, "build_info_%s.json" % env_name)
with open(path, "w", encoding="utf-8") as handle:
    json.dump({{env_name: {{"prebuilt_libs": record}}}}, handle, indent=2)
raise SystemExit(int(os.environ.get("SHIM_STATUS", "0")))
"""


class Fixture:
    """A throwaway project plus an executable `fbuild` shim that records argv."""

    def __init__(self, tmp: Path) -> None:
        self.root = tmp
        self.project = tmp / "project"
        self.project.mkdir()
        self.sketch = self.project / "project.ino"
        self.sketch.write_text("void setup() {}\n\nvoid loop() {}\n", encoding="utf-8")
        self.log = tmp / "shim.jsonl"
        self.fbuild = tmp / "fbuild"
        self.fbuild.write_text(SHIM.format(python=sys.executable), encoding="utf-8")
        self.fbuild.chmod(0o755)
        self.out = tmp / "measurements"
        self.out.mkdir()

    def environment(self) -> dict[str, str]:
        return {"SHIM_LOG": str(self.log)}

    def invocations(self) -> list[dict[str, object]]:
        if not self.log.exists():
            return []
        return [
            json.loads(line)
            for line in self.log.read_text(encoding="utf-8").splitlines()
        ]

    def measure(self, trials: int = 2, cell: bench.Cell = bench.REFERENCE_CELL):
        return bench.measure(
            fbuild=self.fbuild,
            project=self.project,
            env_name="esp32s3",
            cell=cell,
            trials=trials,
            out_dir=self.out,
            environment=self.environment(),
            sleep_between_trials_s=0.0,
        )


class MeasureTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.fixture = Fixture(Path(self.tmp.name))

    def test_a_report_carries_both_arms_their_p50s_and_the_ratio(self) -> None:
        report = self.fixture.measure(trials=3)
        document = report.as_json()
        arms = mapping(document["arms"])
        self.assertEqual(document["schema"], bench.SCHEMA)
        self.assertEqual(document["trials"], 3)
        self.assertEqual(len(trials_of(arms, "served")), 3)
        self.assertEqual(len(trials_of(arms, "source")), 3)
        metrics = mapping(document["metrics"])
        served = number(metrics["cold_first_compile_wall_s"])
        source = number(metrics["cold_first_compile_wall_s_source"])
        self.assertEqual(served, report.served.p50_s)
        self.assertGreater(source, 0.0)
        self.assertAlmostEqual(
            number(metrics["speedup_ratio"]), source / served, places=3
        )

    def test_each_trial_gets_its_own_empty_cache_root(self) -> None:
        self.fixture.measure(trials=2)
        caches = [str(entry["cache"]) for entry in self.fixture.invocations()]
        # Two arms x two trials x (one cold build + one warm build).
        self.assertEqual(len(caches), 8)
        self.assertEqual(len(set(caches)), 4)
        for cache in set(caches):
            self.assertEqual(caches.count(cache), 2)
        for cache in caches:
            self.assertTrue(cache)

    def test_the_accounting_comes_from_the_cold_build_not_the_warm_one(self) -> None:
        # The warm build answers from the cache the cold build just filled, so a
        # record read after it would report `cache`/`downloaded: false` for a
        # trial that really transferred the archive.
        report = self.fixture.measure(trials=1)
        assert report.served.prebuilt is not None
        self.assertEqual(
            report.served.prebuilt["source"], "https://mirror-two.example/core.tar.zst"
        )
        self.assertIs(report.served.prebuilt["downloaded"], True)

    def test_every_cold_trial_is_binned_by_the_rung_that_answered(self) -> None:
        report = self.fixture.measure(trials=2)
        self.assertEqual(
            report.served.served_by, ("mirror-two.example", "mirror-two.example")
        )
        self.assertEqual(report.served.histogram(), {"mirror-two.example": 2})
        document = report.as_json()
        self.assertEqual(document["fallback_rung_histogram"], {"mirror-two.example": 2})
        self.assertEqual(
            mapping(mapping(document["arms"])["served"])["served_by"],
            ["mirror-two.example", "mirror-two.example"],
        )
        self.assertEqual(report.source.histogram(), {"source": 2})

    def test_the_control_arm_passes_the_public_opt_out_and_the_served_arm_opt_in(
        self,
    ) -> None:
        self.fixture.measure(trials=1)
        commands = [
            " ".join(str(part) for part in argv_of(entry))
            for entry in self.fixture.invocations()
        ]
        served = [argv for argv in commands if "--prebuilt-core" in argv]
        source = [argv for argv in commands if "--no-prebuilt-libs" in argv]
        # One cold and one warm build per arm.
        self.assertEqual(len(served), 2)
        self.assertEqual(len(source), 2)
        self.assertNotIn("--prebuilt-core", source[0])

    def test_a_served_arm_that_fell_back_to_source_is_not_a_measurement(self) -> None:
        environment = self.fixture.environment() | {"SHIM_FORCE_SOURCE": "1"}
        with self.assertRaises(bench.ArmError) as caught:
            bench.measure(
                fbuild=self.fixture.fbuild,
                project=self.fixture.project,
                env_name="esp32s3",
                cell=bench.REFERENCE_CELL,
                trials=1,
                out_dir=self.fixture.out,
                environment=environment,
                sleep_between_trials_s=0.0,
            )
        self.assertIn("fell back", str(caught.exception))

    def test_a_failed_build_names_the_arm_and_the_status(self) -> None:
        environment = self.fixture.environment() | {"SHIM_STATUS": "7"}
        with self.assertRaises(bench.ArmError) as caught:
            bench.measure(
                fbuild=self.fixture.fbuild,
                project=self.fixture.project,
                env_name="esp32s3",
                cell=bench.REFERENCE_CELL,
                trials=1,
                out_dir=self.fixture.out,
                environment=environment,
                sleep_between_trials_s=0.0,
            )
        self.assertIn("served arm exited 7", str(caught.exception))

    def test_a_warm_trial_rebuilds_after_one_unit_changed_and_restores_it(
        self,
    ) -> None:
        original = self.fixture.sketch.read_bytes()
        self.fixture.measure(trials=1)
        self.assertEqual(self.fixture.sketch.read_bytes(), original)
        probes = [bool(entry["probe"]) for entry in self.fixture.invocations()]
        # Per arm: the cold build sees the pristine sketch, the warm build sees
        # exactly one appended unit.
        self.assertEqual(probes.count(True), 2)
        self.assertEqual(probes.count(False), 2)

    def test_warm_incremental_is_reported_per_arm(self) -> None:
        report = self.fixture.measure(trials=2)
        document = report.as_json()
        arms = mapping(document["arms"])
        for name, arm in (("served", report.served), ("source", report.source)):
            entry = mapping(arms[name])
            self.assertEqual(len(entry["warm_s"]), 2)  # type: ignore[arg-type]
            recorded = number(entry["warm_incremental_s"])
            self.assertIsNotNone(arm.warm_p50_s)
            self.assertEqual(recorded, round(number(arm.warm_p50_s), 3))
        metrics = mapping(document["metrics"])
        self.assertEqual(
            number(metrics["warm_incremental_s"]),
            round(number(report.served.warm_p50_s), 3),
        )
        self.assertIn("warm_incremental_s_source", metrics)

    def test_a_project_with_no_sketch_source_refuses_to_measure(self) -> None:
        self.fixture.sketch.unlink()
        (self.fixture.project / "header_only.h").write_text(
            "// nothing to rebuild\n", encoding="utf-8"
        )
        with self.assertRaises(bench.ArmError) as caught:
            self.fixture.measure(trials=1)
        self.assertIn("no .ino", str(caught.exception))

    def test_a_warm_failure_names_the_warm_phase(self) -> None:
        environment = self.fixture.environment() | {"SHIM_FAIL_ON_PROBE": "1"}
        with self.assertRaises(bench.ArmError) as caught:
            bench.measure(
                fbuild=self.fixture.fbuild,
                project=self.fixture.project,
                env_name="esp32s3",
                cell=bench.REFERENCE_CELL,
                trials=1,
                out_dir=self.fixture.out,
                environment=environment,
                sleep_between_trials_s=0.0,
            )
        self.assertIn("served warm arm exited 9", str(caught.exception))
        self.assertEqual(
            self.fixture.sketch.read_text(encoding="utf-8"),
            "void setup() {}\n\nvoid loop() {}\n",
        )

    def test_the_report_is_written_and_latest_follows_the_newest_run(self) -> None:
        report = self.fixture.measure(trials=1)
        path = bench.write_report(self.fixture.out, report)
        self.assertTrue(path.exists())
        self.assertEqual(bench.load_report(path).cell, bench.REFERENCE_CELL)
        latest = bench.merge_latest(self.fixture.out, bench.load_report(path))
        self.assertEqual(latest.cell, bench.REFERENCE_CELL)
        self.assertTrue((self.fixture.out / "latest.json").exists())


class ServedBinTests(unittest.TestCase):
    """One build's `prebuilt_libs.source` becomes one histogram bin."""

    def test_a_rung_that_answered_is_binned_by_its_host(self) -> None:
        self.assertEqual(
            bench.served_bin("https://artifacts.fbuild.dev/prebuilt/x/core.tar.zst"),
            "artifacts.fbuild.dev",
        )
        self.assertEqual(
            bench.served_bin("https://fbuild.sfo3.digitaloceanspaces.com/a/b.tar.zst"),
            "fbuild.sfo3.digitaloceanspaces.com",
        )
        self.assertEqual(
            bench.served_bin(
                "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev/v1/a/b.tar.zst"
            ),
            "pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev",
        )

    def test_cache_and_source_are_their_own_bins(self) -> None:
        self.assertEqual(bench.served_bin(bench.CACHE_SOURCE), "cache")
        self.assertEqual(bench.served_bin(bench.SOURCE_SOURCE), "source")

    def test_an_unreadable_source_is_unknown_never_dropped(self) -> None:
        for value in (None, "", 7, "not a url", "file:///tmp/core.tar.zst"):
            self.assertEqual(bench.served_bin(value), bench.UNKNOWN_RUNG, repr(value))


class GateTests(unittest.TestCase):
    def report(
        self, served_p50: float, cell: bench.Cell = bench.REFERENCE_CELL
    ) -> bench.Report:
        arm_served = bench.Arm(
            wall_s=(served_p50,), bytes_downloaded=None, prebuilt={"used": True}
        )
        arm_source = bench.Arm(
            wall_s=(served_p50 * 2.0,), bytes_downloaded=None, prebuilt={"used": False}
        )
        return bench.Report(
            generated_at="2026-11-28T15:00:00Z",
            sha="bc1c3d96",
            cell=cell,
            served=arm_served,
            source=arm_source,
        )

    def report_with_warm(
        self,
        served_p50: float,
        warm_p50: float,
        cell: bench.Cell = bench.REFERENCE_CELL,
    ) -> bench.Report:
        arm_served = bench.Arm(
            wall_s=(served_p50,),
            bytes_downloaded=None,
            prebuilt={"used": True},
            warm_s=(warm_p50,),
        )
        arm_source = bench.Arm(
            wall_s=(served_p50 * 2.0,),
            bytes_downloaded=None,
            prebuilt={"used": False},
            warm_s=(warm_p50 * 2.0,),
        )
        return bench.Report(
            generated_at="2026-11-28T15:00:00Z",
            sha="bc1c3d96",
            cell=cell,
            served=arm_served,
            source=arm_source,
        )

    def test_a_warm_regression_alone_fails_the_gate(self) -> None:
        verdict = bench.gate(
            self.report_with_warm(100.0, 130.0), self.report_with_warm(100.0, 100.0)
        )
        self.assertEqual(verdict["verdict"], "fail")
        self.assertIn("warm_incremental_s regressed", str(verdict["reason"]))
        self.assertAlmostEqual(number(verdict["warm_change"]), 0.3, places=6)

    def test_a_baseline_without_warm_trials_does_not_gate_warm(self) -> None:
        verdict = bench.gate(self.report_with_warm(100.0, 300.0), self.report(100.0))
        self.assertEqual(verdict["verdict"], "pass")
        self.assertIsNone(verdict["warm_change"])

    def test_a_report_loads_when_it_carries_no_warm_trials(self) -> None:
        document = self.report(100.0).as_json()
        arms = mapping(document["arms"])
        for name in ("served", "source"):
            entry = mapping(arms[name])
            self.assertEqual(entry["warm_s"], [])
            self.assertIsNone(entry["warm_incremental_s"])
        reloaded = bench.Report.from_json(document)
        self.assertEqual(reloaded.served.warm_s, ())
        self.assertIsNone(reloaded.served.warm_p50_s)

    def test_exactly_ten_percent_is_inside_the_budget(self) -> None:
        verdict = bench.gate(self.report(110.0), self.report(100.0))
        self.assertEqual(verdict["verdict"], "pass")
        self.assertAlmostEqual(number(verdict["change"]), 0.1, places=6)

    def test_more_than_ten_percent_fails_and_names_both_numbers(self) -> None:
        verdict = bench.gate(self.report(110.5), self.report(100.0))
        self.assertEqual(verdict["verdict"], "fail")
        self.assertIn("110.5", str(verdict["reason"]))
        self.assertIn("100.0", str(verdict["reason"]))

    def test_a_measurement_that_got_faster_passes(self) -> None:
        verdict = bench.gate(self.report(80.0), self.report(100.0))
        self.assertEqual(verdict["verdict"], "pass")

    def test_a_non_reference_cell_is_reported_but_never_gated(self) -> None:
        other = bench.Cell(
            chip="esp32dev", platform_version="core-3.3.12", os="ubuntu-22.04"
        )
        verdict = bench.gate(self.report(400.0, other), self.report(100.0))
        self.assertEqual(verdict["verdict"], "pass")
        self.assertFalse(verdict["reference_cell"])

    def test_the_first_run_has_no_baseline_and_passes(self) -> None:
        verdict = bench.gate(self.report(100.0), None)
        self.assertEqual(verdict["verdict"], "pass")
        self.assertIsNone(verdict["baseline_s"])


class ReportDocumentTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.fixture = Fixture(Path(self.tmp.name))
        self.directory = self.fixture.out
        self.report = self.fixture.measure(trials=1)
        self.path = bench.write_report(self.directory, self.report)

    def rewrite(self, mutate) -> Path:
        document = json.loads(self.path.read_text(encoding="utf-8"))
        mutate(document)
        target = self.directory / "broken.json"
        target.write_text(json.dumps(document), encoding="utf-8")
        return target

    def test_a_document_missing_an_arm_is_refused(self) -> None:
        orphan = self.rewrite(lambda document: document["arms"].pop("source"))
        with self.assertRaises(bench.ReportError):
            bench.load_report(orphan)

    def test_a_foreign_schema_is_refused(self) -> None:
        foreign = self.rewrite(lambda document: document.update({"schema": 2}))
        with self.assertRaises(bench.ReportError):
            bench.load_report(foreign)

    def test_an_empty_trial_list_is_refused(self) -> None:
        empty = self.rewrite(
            lambda document: document["arms"]["served"].update({"wall_s": []})
        )
        with self.assertRaises(bench.ReportError):
            bench.load_report(empty)

    def test_a_document_without_served_by_bins_still_loads(self) -> None:
        stripped = self.rewrite(
            lambda document: document["arms"]["served"].pop("served_by")
        )
        loaded = bench.load_report(stripped)
        self.assertEqual(loaded.served.histogram(), {})

    def test_latest_never_goes_backwards_in_time(self) -> None:
        newer = self.report.as_json() | {"generated_at": "2026-11-29T00:00:00Z"}
        (self.directory / "newer.json").write_text(json.dumps(newer), encoding="utf-8")
        kept = bench.merge_latest(
            self.directory, bench.load_report(self.directory / "newer.json")
        )
        older = self.report.as_json() | {"generated_at": "2026-11-27T00:00:00Z"}
        (self.directory / "older.json").write_text(json.dumps(older), encoding="utf-8")
        kept_after = bench.merge_latest(
            self.directory, bench.load_report(self.directory / "older.json")
        )
        self.assertEqual(kept.generated_at, "2026-11-29T00:00:00Z")
        self.assertEqual(kept_after.generated_at, "2026-11-29T00:00:00Z")


class CommandTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.fixture = Fixture(Path(self.tmp.name))

    def test_check_gates_the_newest_run_against_latest(self) -> None:
        baseline = self.fixture.measure(trials=1)
        baseline = bench.Report(
            generated_at="2026-11-27T00:00:00Z",
            sha=baseline.sha,
            cell=baseline.cell,
            served=bench.Arm((100.0,), None, {"used": True}),
            source=baseline.source,
        )
        bench.merge_latest(self.fixture.out, baseline)
        served = bench.Arm((150.0,), None, {"used": True})
        fresh = bench.Report(
            generated_at="2026-11-28T00:00:00Z",
            sha="bc1c3d96",
            cell=bench.REFERENCE_CELL,
            served=served,
            source=bench.Arm((300.0,), None, {"used": False}),
        )
        bench.write_report(self.fixture.out, fresh)
        code = bench.main(
            ["--check", "--measurements", str(self.fixture.out), "--fail"]
        )
        self.assertEqual(code, 3)
        code = bench.main(["--check", "--measurements", str(self.fixture.out)])
        self.assertEqual(code, 0)

    def test_check_without_any_report_passes(self) -> None:
        self.assertEqual(
            bench.main(["--check", "--measurements", str(self.fixture.out)]), 0
        )


def write_catalog(
    root: Path,
    *,
    version: str = bench.catalog_version(),
    arch: str = bench.REFERENCE_CELL_CHIP,
    flavor: str = "fp-0123456789abcdef",
    tool: str = bench.CORE_TOOL,
) -> Path:
    """A real index + shard pair on disk, with the descriptor the reader demands.

    The shard's descriptor carries the *real* SHA-256 and size of its bytes, so a
    probe that skips the digest check would still pass here -- the tampered-shard
    test is what proves the check is load-bearing.
    """
    import hashlib

    shard = {
        "kind": "Catalog",
        "schema_version": 1,
        "tool": tool,
        "channels": {version: version},
        "releases": [
            {
                "tool": tool,
                "version": version,
                "platforms": [
                    {
                        "platform": {"os": "none", "arch": arch, "abi": "s3"},
                        "variant": {"flavor": flavor},
                        "asset": {"urls": ["core.tar.zst"], "sha256": "1" * 64},
                    }
                ],
            }
        ],
    }
    shard_path = root / "prebuilt-shard.json"
    shard_bytes = json.dumps(shard).encode("utf-8")
    shard_path.write_bytes(shard_bytes)
    index = {
        "kind": "Index",
        "schema_version": 1,
        "tools": {
            bench.CORE_TOOL: {
                "descriptor": {
                    "url": shard_path.name,
                    "sha256": hashlib.sha256(shard_bytes).hexdigest(),
                    "size_bytes": len(shard_bytes),
                }
            }
        },
    }
    index_path = root / "manifest.json"
    index_path.write_text(json.dumps(index), encoding="utf-8")
    return index_path


class PublicationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def test_the_reference_cell_is_reported_published_with_its_flavor(self) -> None:
        index = write_catalog(self.root)
        publication = bench.published_tree(
            (index.as_uri(),), version="3.3.12", arch="esp32s3"
        )
        self.assertTrue(publication.present)
        self.assertIn("fp-0123456789abcdef", publication.reason)

    def test_another_mcu_is_not_this_cell(self) -> None:
        index = write_catalog(self.root, arch="esp32c3")
        publication = bench.published_tree(
            (index.as_uri(),), version="3.3.12", arch="esp32s3"
        )
        self.assertFalse(publication.present)
        self.assertIn("esp32s3", publication.reason)

    def test_another_version_is_not_this_cell(self) -> None:
        index = write_catalog(self.root, version="3.3.13")
        publication = bench.published_tree(
            (index.as_uri(),), version="3.3.12", arch="esp32s3"
        )
        self.assertFalse(publication.present)

    def test_a_shard_that_does_not_match_its_descriptor_is_not_a_publication(
        self,
    ) -> None:
        index = write_catalog(self.root)
        shard = self.root / "prebuilt-shard.json"
        # Same LENGTH, different BYTES: the descriptor's size still matches, so
        # only the SHA-256 check can refuse this shard. Swapping the flavor for
        # another same-length one would also satisfy arch/version, which is what
        # makes the digest -- not the size -- the load-bearing check.
        tampered = shard.read_text(encoding="utf-8").replace(
            "fp-0123456789abcdef", "fp-fedcba9876543210"
        )
        self.assertNotEqual(tampered, shard.read_text(encoding="utf-8"))
        shard.write_text(tampered, encoding="utf-8")
        publication = bench.published_tree(
            (index.as_uri(),), version="3.3.12", arch="esp32s3"
        )
        self.assertFalse(publication.present)

    def test_an_index_without_the_tool_is_not_a_publication(self) -> None:
        index = write_catalog(self.root)
        index.write_text(
            json.dumps({"kind": "Index", "schema_version": 1, "tools": {}}),
            encoding="utf-8",
        )
        publication = bench.published_tree(
            (index.as_uri(),), version="3.3.12", arch="esp32s3"
        )
        self.assertFalse(publication.present)

    def test_an_unreachable_source_is_skipped_for_the_next_one(self) -> None:
        index = write_catalog(self.root)
        missing = (self.root / "absent" / "manifest.json").as_uri()
        publication = bench.published_tree(
            (missing, index.as_uri()), version="3.3.12", arch="esp32s3"
        )
        self.assertTrue(publication.present)

    def test_the_catalog_version_is_the_frameworks_own_version(self) -> None:
        # `prebuilt_pack` publishes `channels["3.3.12"]`/`releases[].version` while
        # the archive is named `arduino-esp32-core-3.3.12-...`; the `core-` prefix
        # is the archive's, not the version's.
        self.assertEqual(
            bench.catalog_version("framework-arduinoespressif32-libs/core-3.3.12"),
            "3.3.12",
        )
        self.assertEqual(bench.catalog_version("3.3.12"), "3.3.12")
        self.assertEqual(bench.catalog_version(), "3.3.12")

    def test_a_manifest_url_in_the_environment_replaces_the_defaults(self) -> None:
        index = write_catalog(self.root)
        self.assertEqual(
            bench.catalog_sources(None, {"FBUILD_MIRROR_MANIFEST_URL": index.as_uri()}),
            (index.as_uri(),),
        )
        self.assertEqual(bench.catalog_sources(None, {}), bench.DEFAULT_CATALOG_URLS)


class PublishedGateTests(unittest.TestCase):
    """`--only-if-published` and `--baseline`, driven through `main`."""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.fixture = Fixture(Path(self.tmp.name))

    def test_nothing_published_skips_without_building_anything(self) -> None:
        missing = (self.fixture.root / "absent.json").as_uri()
        code = bench.main(
            [
                "--measure",
                "--only-if-published",
                "--catalog-url",
                missing,
                "--project",
                str(self.fixture.project),
                "--out",
                str(self.fixture.out),
                "--fbuild",
                str(self.fixture.fbuild),
            ]
        )
        self.assertEqual(code, 0)
        self.assertEqual(self.fixture.invocations(), [])
        self.assertEqual(bench.measurement_files(self.fixture.out), [])

    def test_a_published_tree_is_measured(self) -> None:
        index = write_catalog(self.fixture.root)
        code = bench.main(
            [
                "--measure",
                "--only-if-published",
                "--catalog-url",
                index.as_uri(),
                "--trials",
                "1",
                "--project",
                str(self.fixture.project),
                "--out",
                str(self.fixture.out),
                "--fbuild",
                str(self.fixture.fbuild),
            ]
        )
        self.assertEqual(code, 0)
        written = bench.measurement_files(self.fixture.out)
        self.assertEqual(len(written), 1)
        report = bench.load_report(written[0])
        self.assertEqual(len(report.served.wall_s), 1)
        self.assertEqual(len(report.source.wall_s), 1)
        self.assertTrue(mapping(report.served.prebuilt)["used"])
        self.assertFalse(mapping(report.source.prebuilt)["used"])

    def test_check_gates_against_an_explicit_baseline(self) -> None:
        old = bench.Report(
            generated_at="2026-11-26T00:00:00Z",
            sha="bc1c3d96",
            cell=bench.REFERENCE_CELL,
            served=bench.Arm((100.0,), None, {"used": True}),
            source=bench.Arm((200.0,), None, {"used": False}),
        )
        fresh = bench.Report(
            generated_at="2026-11-28T00:00:00Z",
            sha="c205c448",
            cell=bench.REFERENCE_CELL,
            served=bench.Arm((150.0,), None, {"used": True}),
            source=bench.Arm((300.0,), None, {"used": False}),
        )
        baseline_path = bench.write_report(self.fixture.out, old)
        bench.write_report(self.fixture.out, fresh)
        code = bench.main(
            [
                "--check",
                "--measurements",
                str(self.fixture.out),
                "--baseline",
                str(baseline_path),
                "--fail",
            ]
        )
        self.assertEqual(code, 3)


if __name__ == "__main__":
    unittest.main()
