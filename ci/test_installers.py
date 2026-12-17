"""Contract and end-to-end tests for native installer workflows and scripts."""

from __future__ import annotations

import functools
import hashlib
import http.server
import os
import stat
import subprocess
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

import yaml

REPO = Path(__file__).resolve().parent.parent
WORKFLOWS = REPO / ".github" / "workflows"
LINUX_INSTALLER = REPO / "ci" / "installers" / "linux-install.sh"
MAC_SCRIPT = REPO / "ci" / "installers" / "mac.sh"
WINDOWS_WXS = REPO / "ci" / "installers" / "windows.wxs"


def _load_workflow(name: str) -> dict[Any, Any]:
    data = yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))
    assert isinstance(data, dict)
    return data


def _make_fake_release(
    root: Path,
    tag: str,
    target: str,
    *,
    corrupt_checksum: bool = False,
    omit_checksum: bool = False,
) -> Path:
    release_dir = root / tag
    release_dir.mkdir(parents=True, exist_ok=True)
    archive_name = f"fbuild-{tag}-{target}.tar.gz"
    archive_path = release_dir / archive_name
    pkg_dir = f"fbuild-{tag}-{target}"

    staging = root / "_staging"
    staging.mkdir(parents=True, exist_ok=True)
    fake_cli = staging / "fbuild"
    fake_cli.write_text(
        f"#!/bin/sh\necho 'fbuild {tag.lstrip('v')}'\n", encoding="utf-8"
    )
    fake_cli.chmod(0o755)
    fake_daemon = staging / "fbuild-daemon"
    fake_daemon.write_text("#!/bin/sh\necho 'fbuild-daemon'\n", encoding="utf-8")
    fake_daemon.chmod(0o755)

    with tarfile.open(archive_path, "w:gz") as tf:
        tf.add(fake_cli, arcname=f"{pkg_dir}/fbuild")
        tf.add(fake_daemon, arcname=f"{pkg_dir}/fbuild-daemon")

    digest = hashlib.sha256(archive_path.read_bytes()).hexdigest()
    if corrupt_checksum:
        digest = "0" * 64
    sums_path = release_dir / f"fbuild-{tag}-SHA256SUMS.txt"
    if omit_checksum:
        sums_path.write_text(f"{'a' * 64}  other-file.tar.gz\n", encoding="utf-8")
    else:
        sums_path.write_text(f"{digest}  {archive_name}\n", encoding="utf-8")
    return archive_path


class _QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return


class InstallerWorkflowTests(unittest.TestCase):
    def test_installers_workflow_supports_call_and_dispatch_and_attaches_all_platforms(
        self,
    ) -> None:
        wf = _load_workflow("installers.yml")
        triggers = wf[True]
        self.assertIn("workflow_call", triggers)
        self.assertIn("workflow_dispatch", triggers)
        self.assertTrue(triggers["workflow_call"]["inputs"]["tag"]["required"])
        self.assertFalse(triggers["workflow_dispatch"]["inputs"]["tag"]["required"])

        jobs = wf["jobs"]
        for required_job in (
            "resolve",
            "windows",
            "windows-arm64-verify",
            "mac",
            "linux-install-smoke",
            "publish",
        ):
            self.assertIn(required_job, jobs)

        self.assertEqual("windows-2025", jobs["windows"]["runs-on"])
        self.assertEqual("windows-11-arm", jobs["windows-arm64-verify"]["runs-on"])

        mac_matrix = jobs["mac"]["strategy"]["matrix"]["include"]
        self.assertEqual(
            {("arm64", "macos-15"), ("x64", "macos-15-intel")},
            {(cell["arch_label"], cell["runner"]) for cell in mac_matrix},
        )
        self.assertEqual("fbuild-mac-signing", jobs["mac"]["environment"])

        publish = jobs["publish"]
        self.assertEqual({"contents": "write"}, publish["permissions"])
        for job_id, job in jobs.items():
            for step in job.get("steps", []):
                run_cmd = str(step.get("run", ""))
                if "gh release " in run_cmd:
                    with self.subTest(job=job_id, step=step.get("name")):
                        env = step.get("env") or {}
                        self.assertEqual("${{ github.repository }}", env.get("GH_REPO"))
        self.assertEqual(
            {
                "resolve",
                "windows",
                "windows-arm64-verify",
                "mac",
                "linux-install-smoke",
            },
            set(publish["needs"]),
        )
        publish_run = publish["steps"][-1]["run"]
        for expected in (
            "windows-x64.msi",
            "windows-arm64.msi",
            "macos-arm64.dmg",
            "macos-x64.dmg",
            "installers-SHA256SUMS.txt",
            "gh release upload",
            "--clobber",
        ):
            self.assertIn(expected, publish_run)

    def test_installers_workflow_pins_all_third_party_actions_by_sha(self) -> None:
        wf = _load_workflow("installers.yml")
        for job_id, job in wf["jobs"].items():
            for step in job.get("steps", []):
                uses = step.get("uses")
                if not uses:
                    continue
                with self.subTest(job=job_id, uses=uses):
                    ref = str(uses).rsplit("@", 1)[-1]
                    self.assertRegex(ref, r"^[0-9a-f]{40}$")

    def test_release_auto_wires_publish_installers_after_publish(self) -> None:
        release = _load_workflow("release-auto.yml")
        job = release["jobs"]["publish-installers"]
        self.assertEqual("./.github/workflows/installers.yml", job["uses"])
        self.assertEqual("${{ needs.prepare.outputs.version }}", job["with"]["tag"])
        self.assertEqual("inherit", job["secrets"])
        self.assertEqual({"prepare", "publish", "full-ci"}, set(job["needs"]))
        self.assertIn("should_publish_github == 'true'", job["if"])
        self.assertIn("needs.full-ci.outputs.coverage == 'true'", job["if"])
        self.assertEqual({"contents": "write", "id-token": "write"}, job["permissions"])

    def test_windows_wxs_and_mac_sh_support_multiple_architectures(self) -> None:
        wxs = WINDOWS_WXS.read_text(encoding="utf-8")
        self.assertIn("$(var.SourceDir)/fbuild.exe", wxs)
        self.assertIn("$(var.CliGuid)", wxs)
        self.assertIn("$(var.DaemonGuid)", wxs)
        self.assertIn('Win64="yes"', wxs)

        mac = MAC_SCRIPT.read_text(encoding="utf-8")
        self.assertIn('arch_label="${ARCH_LABEL:-arm64}"', mac)
        self.assertIn('lipo_arch="${LIPO_ARCH:-arm64}"', mac)
        self.assertIn('lipo "$tool" -verify_arch "$lipo_arch"', mac)


class LinuxInstallScriptTests(unittest.TestCase):
    def test_posix_syntax(self) -> None:
        result = subprocess.run(
            ["sh", "-n", str(LINUX_INSTALLER)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(0, result.returncode, result.stderr)

    def _run_with_server(
        self,
        serve_dir: Path,
        args: list[str],
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        handler = functools.partial(_QuietHandler, directory=str(serve_dir))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            env = os.environ.copy()
            env["FBUILD_OS"] = "Linux"
            env["FBUILD_ARCH"] = "x86_64"
            if extra_env:
                env.update(extra_env)
            return subprocess.run(
                [
                    "sh",
                    str(LINUX_INSTALLER),
                    "--base-url",
                    f"http://127.0.0.1:{port}",
                    *args,
                ],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

    def test_installs_verified_release_and_upgrades_existing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            serve = root / "serve"
            dest = root / "bin"
            _make_fake_release(serve, "v2.5.58", "x86_64-unknown-linux-musl")

            res = self._run_with_server(
                serve, ["--version", "2.5.58", "--dir", str(dest)]
            )
            self.assertEqual(0, res.returncode, res.stderr)
            self.assertIn("Installed fbuild 2.5.58", res.stdout)
            cli = dest / "fbuild"
            daemon = dest / "fbuild-daemon"
            self.assertTrue(cli.is_file())
            self.assertTrue(daemon.is_file())
            self.assertTrue(bool(cli.stat().st_mode & stat.S_IXUSR))
            self.assertTrue(bool(daemon.stat().st_mode & stat.S_IXUSR))
            ver = subprocess.run(
                [str(cli), "--version"], capture_output=True, text=True, check=True
            )
            self.assertIn("2.5.58", ver.stdout)

            # Re-install / upgrade over existing binaries succeeds cleanly.
            res2 = self._run_with_server(
                serve, ["--version", "v2.5.58", "--dir", str(dest)]
            )
            self.assertEqual(0, res2.returncode, res2.stderr)

    def test_rejects_checksum_mismatch_without_installing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            serve = root / "serve"
            dest = root / "bin"
            _make_fake_release(
                serve, "v2.5.58", "x86_64-unknown-linux-musl", corrupt_checksum=True
            )
            res = self._run_with_server(
                serve, ["--version", "v2.5.58", "--dir", str(dest)]
            )
            self.assertNotEqual(0, res.returncode)
            self.assertIn("SHA-256 mismatch", res.stderr)
            self.assertFalse((dest / "fbuild").exists())
            self.assertFalse((dest / "fbuild-daemon").exists())

    def test_rejects_missing_checksum_entry(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            serve = root / "serve"
            dest = root / "bin"
            _make_fake_release(
                serve, "v2.5.58", "x86_64-unknown-linux-musl", omit_checksum=True
            )
            res = self._run_with_server(
                serve, ["--version", "v2.5.58", "--dir", str(dest)]
            )
            self.assertNotEqual(0, res.returncode)
            self.assertIn("checksum entry", res.stderr)

    def test_rejects_invalid_version_tag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "bin"
            res = subprocess.run(
                [
                    "sh",
                    str(LINUX_INSTALLER),
                    "--version",
                    "v2.5.58-rc1",
                    "--dir",
                    str(dest),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(0, res.returncode)
            self.assertIn("invalid stable release tag", res.stderr)

    def test_refuses_to_overwrite_existing_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            serve = root / "serve"
            dest = root / "bin"
            dest.mkdir()
            (dest / "fbuild").symlink_to("/bin/true")
            _make_fake_release(serve, "v2.5.58", "x86_64-unknown-linux-musl")

            res = self._run_with_server(
                serve, ["--version", "v2.5.58", "--dir", str(dest)]
            )
            self.assertNotEqual(0, res.returncode)
            self.assertIn("refusing to overwrite existing symlink", res.stderr)


if __name__ == "__main__":
    unittest.main()
