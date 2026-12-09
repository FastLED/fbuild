"""Unit tests for ci/publish_esp_slices.py (FastLED/fbuild#2241)."""

from __future__ import annotations

import hashlib
import json
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

from ci import artifact_backend as ab
from ci import publish_esp_slices as pub


class FakeS3:
    def __init__(self) -> None:
        self.uploads: list[tuple[str, str, dict[str, Any] | None, bytes]] = []

    def upload_file(
        self,
        filename: str,
        bucket: str,
        key: str,
        ExtraArgs: dict[str, Any] | None = None,
    ) -> None:
        data = Path(filename).read_bytes()
        self.uploads.append((bucket, key, ExtraArgs, data))

    def head_object(self, Bucket: str, Key: str) -> dict[str, int]:
        for b, k, _, data in reversed(self.uploads):
            if b == Bucket and k == Key:
                return {"ContentLength": len(data)}
        raise KeyError(Key)


class PublishEspSlicesTests(unittest.TestCase):
    def test_chip_allowlist_rejects_unknown_chips_unless_opted_in(self) -> None:
        bad = [
            {
                "chip": "esp32s31",
                "name": "a.tar.zst",
                "sha256": "a" * 64,
                "size_bytes": 10,
            }
        ]
        with self.assertRaises(ValueError):
            pub.validate_slice_records(bad)
        self.assertEqual(pub.validate_slice_records(bad, allow_unknown_chips=True), bad)

    def test_slice_object_key_is_content_addressed(self) -> None:
        rec = {
            "chip": "esp32s3",
            "name": "esp32-arduino-libs-3.3.12-esp32s3.tar.zst",
            "sha256": "0123456789abcdef" + "0" * 48,
        }
        key = pub.slice_object_key("core-3.3.12", rec)
        self.assertEqual(
            key,
            "v1/espressif/esp32-arduino-libs/release/core-3.3.12/esp32s3/"
            "esp32-arduino-libs-3.3.12-esp32s3.0123456789abcdef.tar.zst",
        )

    def test_downloaded_sends_explicit_user_agent_and_strips_query(self) -> None:
        seen_ua: list[str] = []
        body = b"esp-archive-bytes"

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                seen_ua.append(self.headers.get("User-Agent") or "")
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                path = pub.downloaded(
                    f"http://127.0.0.1:{server.server_port}/esp32-core-3.3.12-libs.tar.xz?sig=abc",
                    Path(tmp),
                )
                self.assertEqual(path.name, "esp32-core-3.3.12-libs.tar.xz")
                self.assertEqual(path.read_bytes(), body)
        finally:
            server.shutdown()
            server.server_close()
        self.assertTrue(seen_ua and seen_ua[0].startswith("fbuild-publish-esp-slices/"))

    def test_publish_slices_dir_verifies_whole_sha_bumps_serial_and_omits_acl_on_r2(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            whole_bytes = b"whole-esp32-libs-bundle"
            whole_sha = hashlib.sha256(whole_bytes).hexdigest()
            whole_file = root / "esp32-core-3.3.12-libs.tar.xz"
            whole_file.write_bytes(whole_bytes)

            slice_bytes = b"esp32s3-slice"
            slice_sha = hashlib.sha256(slice_bytes).hexdigest()
            slices_dir = root / "slices"
            slices_dir.mkdir()
            slice_name = "esp32-arduino-libs-core-3.3.12-esp32s3.tar.zst"
            (slices_dir / slice_name).write_bytes(slice_bytes)
            (slices_dir / "slices.json").write_text(
                json.dumps(
                    {
                        "source": {"sha256": whole_sha, "size_bytes": len(whole_bytes)},
                        "slices": [
                            {
                                "chip": "esp32s3",
                                "name": slice_name,
                                "sha256": slice_sha,
                                "size_bytes": len(slice_bytes),
                            }
                        ],
                    }
                )
            )
            shard = root / "esp-libs.json"
            shard.write_text(
                json.dumps(
                    {
                        "$schema": pub.SCHEMA,
                        "kind": "Release",
                        "schema_version": 1,
                        "tool": pub.SHARD_TOOL,
                        "version": "1",
                        "components": [],
                    }
                )
            )
            index = root / "manifest.json"
            index.write_text(
                json.dumps(
                    {
                        "$schema": pub.SCHEMA,
                        "kind": "Index",
                        "schema_version": 1,
                        "serial": 4,
                        "mirrors": list(ab.DEFAULT_INDEX_MIRRORS),
                        "tools": {},
                    }
                )
            )

            r2 = ab.resolve_backend("r2", env={"CLOUDFLARE_ACCOUNT_ID": "acct123"})
            fake_s3 = FakeS3()
            res = pub.publish(
                str(whole_file),
                "https://github.com/espressif/arduino-esp32/releases/download/3.3.12/esp32-core-3.3.12-libs.tar.xz",
                shard,
                index,
                None,
                slices_dir=slices_dir,
                backend=r2,
                s3_client=fake_s3,
            )
            self.assertEqual(res["serial"], 5)
            self.assertEqual(len(fake_s3.uploads), 2)
            for _, _, extra, _ in fake_s3.uploads:
                assert extra is not None
                self.assertNotIn("ACL", extra)
                self.assertEqual(extra["CacheControl"], ab.IMMUTABLE_CACHE_CONTROL)
            updated_index = json.loads(index.read_text())
            self.assertEqual(updated_index["serial"], 5)
            self.assertEqual(updated_index["mirrors"], list(ab.DEFAULT_INDEX_MIRRORS))

            # Tampered whole bundle must fail before uploading anything.
            whole_file.write_bytes(b"corrupted-whole")
            with self.assertRaisesRegex(ValueError, "whole archive mismatch"):
                pub.publish(
                    str(whole_file),
                    "https://github.com/espressif/arduino-esp32/releases/download/3.3.12/esp32-core-3.3.12-libs.tar.xz",
                    shard,
                    index,
                    None,
                    slices_dir=slices_dir,
                    backend=r2,
                    s3_client=FakeS3(),
                )


if __name__ == "__main__":
    unittest.main()
