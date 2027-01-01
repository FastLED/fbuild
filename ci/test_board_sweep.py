"""The board sweep: bounded dispatch and reuse of the fbuild artifact."""

from __future__ import annotations

import hashlib
import io
import json
import subprocess
import tempfile
import unittest
import zipfile
from dataclasses import replace
from pathlib import Path

from ci import dispatch_boards, slot_fbuild_bin

ROOT = Path(__file__).resolve().parents[1]


class FakeGitHub:
    """Each dispatch starts a run; each poll completes the oldest one."""

    def __init__(self, refuse: str = ""):
        self.refuse = refuse
        self.runs: dict[int, str] = {}
        self.dispatched: list[str] = []
        self.peak = 0

    def __call__(self, args: list[str]) -> str:
        url = next(a for a in args if a.startswith("repos/"))
        if url.endswith("/dispatches"):
            workflow = url.split("/")[-2]
            if workflow == self.refuse:
                raise subprocess.CalledProcessError(1, "gh", stderr="HTTP 422")
            run_id = len(self.dispatched) + 1
            self.dispatched.append(workflow)
            self.runs[run_id] = "queued"
            self.peak = max(
                self.peak, sum(s != "completed" for s in self.runs.values())
            )
            return json.dumps({"workflow_run_id": run_id})
        oldest = min(i for i, s in self.runs.items() if s != "completed")
        self.runs[oldest] = "completed"
        return json.dumps(
            {"workflow_runs": [{"id": i, "status": s} for i, s in self.runs.items()]}
        )


class DispatchTests(unittest.TestCase):
    def run_all(self, github: FakeGitHub, count: int, cap: int) -> list[str]:
        return dispatch_boards.dispatch_all(
            [f"build-{n}.yml" for n in range(count)],
            repo="o/r",
            ref="main",
            inputs={},
            max_in_flight=cap,
            api=github,
            sleep=lambda _seconds: None,
        )

    def test_every_board_is_dispatched_and_the_cap_holds(self) -> None:
        github = FakeGitHub()
        self.assertEqual([], self.run_all(github, 20, 8))
        self.assertEqual([f"build-{n}.yml" for n in range(20)], github.dispatched)
        self.assertEqual(8, github.peak)

    def test_a_refused_board_is_reported_and_the_rest_still_run(self) -> None:
        github = FakeGitHub(refuse="build-2.yml")
        self.assertEqual(["build-2.yml"], self.run_all(github, 5, 2))
        self.assertEqual(4, len(github.dispatched))

    def test_the_nightly_dispatcher_uses_the_cap(self) -> None:
        text = (ROOT / ".github/workflows/nightly-platforms.yml").read_text("utf-8")
        self.assertIn("python3 -P ci/dispatch_boards.py", text)
        self.assertIn("--max-in-flight 8", text)
        self.assertNotIn("gh workflow run", text)


class SlotArtifactTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            archive.writestr("fbuild", "the binary")
        self.zip = buffer.getvalue()
        self.artifact = slot_fbuild_bin.Artifact(
            "sha256:" + hashlib.sha256(self.zip).hexdigest(),
            "https://example.invalid/zip",
        )
        self.downloads = 0

    def download(self, _url: str, target: Path) -> None:
        self.downloads += 1
        target.write_bytes(self.zip)

    def fetch(self, job: str) -> bool:
        work = self.root / job
        work.mkdir()
        hit = slot_fbuild_bin.fetch(
            self.artifact, self.root / "cache", work, work / "bin", self.download
        )
        self.assertEqual("the binary", (work / "bin" / "fbuild").read_text())
        return hit

    def test_the_second_job_on_a_slot_downloads_nothing(self) -> None:
        self.assertFalse(self.fetch("first"))
        self.assertTrue(self.fetch("second"))
        self.assertEqual(1, self.downloads)

    def test_a_changed_cache_file_is_downloaded_again_not_used(self) -> None:
        self.fetch("first")
        next((self.root / "cache").glob("*.zip")).write_bytes(b"tampered")
        self.assertFalse(self.fetch("second"))
        self.assertEqual(2, self.downloads)

    def test_a_download_that_does_not_match_its_digest_is_refused(self) -> None:
        self.artifact = replace(self.artifact, digest="sha256:" + "0" * 64)
        with self.assertRaises(ValueError):
            self.fetch("first")
        self.assertEqual([], list((self.root / "cache").glob("*.zip")))


if __name__ == "__main__":
    unittest.main()
