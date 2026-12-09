"""Unit tests for ``ci/sync_artifact_backend.py`` (FastLED/fbuild#2239)."""

from __future__ import annotations

import hashlib
import io
import json
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

from ci import artifact_backend as ab
from ci import sync_artifact_backend as sync


class FakeS3Bucket:
    def __init__(self, initial: dict[str, bytes] | None = None) -> None:
        self.objects: dict[str, bytes] = dict(initial or {})
        self.puts: list[dict[str, Any]] = []

    def get_object(self, Bucket: str, Key: str) -> dict[str, Any]:
        return {
            "Body": io.BytesIO(self.objects[Key]),
            "ContentType": "application/octet-stream",
        }

    def put_object(self, **kwargs: Any) -> None:
        self.puts.append(kwargs)
        self.objects[kwargs["Key"]] = kwargs["Body"]


class SyncArtifactBackendTests(unittest.TestCase):
    def test_compare_inventories_detects_missing_extra_and_size_mismatch(self) -> None:
        report = sync.compare_inventories(
            {"a": 10, "b": 20, "c": 30},
            {"a": 10, "b": 25, "d": 40},
        )
        self.assertFalse(report.is_complete)
        self.assertEqual(report.missing_in_dst, ("c",))
        self.assertEqual(report.extra_in_dst, ("d",))
        self.assertEqual(report.size_mismatches, (("b", 20, 25),))

    def test_compare_inventories_complete_when_all_src_keys_match(self) -> None:
        report = sync.compare_inventories(
            {"a": 10, "b": 20}, {"a": 10, "b": 20, "extra": 5}
        )
        self.assertTrue(report.is_complete)
        self.assertEqual(report.src_bytes, 30)
        self.assertEqual(report.dst_bytes, 35)

    def test_sync_missing_copies_to_r2_without_acl_and_sets_cache_control(self) -> None:
        src_backend = ab.resolve_backend("do-spaces", env={})
        dst_backend = ab.resolve_backend(
            "r2", endpoint_url="https://acct.r2.cloudflarestorage.com", env={}
        )
        src_s3 = FakeS3Bucket(
            {
                "v1/espressif/slice.tar.zst": b"slice-bytes",
                "_state/manifest.db": b"sqlite-bytes",
            }
        )
        dst_s3 = FakeS3Bucket()
        copied, errors = sync.sync_missing(
            src_s3,
            src_backend,
            dst_s3,
            dst_backend,
            ["v1/espressif/slice.tar.zst", "_state/manifest.db"],
            workers=2,
        )
        self.assertEqual(errors, [])
        self.assertEqual(copied, len(b"slice-bytes") + len(b"sqlite-bytes"))
        self.assertEqual(dst_s3.objects, src_s3.objects)
        puts_by_key = {p["Key"]: p for p in dst_s3.puts}
        self.assertNotIn("ACL", puts_by_key["v1/espressif/slice.tar.zst"])
        self.assertEqual(
            puts_by_key["v1/espressif/slice.tar.zst"]["CacheControl"],
            ab.IMMUTABLE_CACHE_CONTROL,
        )
        self.assertEqual(
            puts_by_key["_state/manifest.db"]["CacheControl"],
            ab.NO_STORE_CACHE_CONTROL,
        )

    def test_slurper_source_endpoint_uses_virtual_hosted_host_for_do_spaces(
        self,
    ) -> None:
        spaces = ab.resolve_backend("do-spaces", env={})
        self.assertEqual(
            sync.slurper_source_endpoint(spaces),
            "https://fbuild.sfo3.digitaloceanspaces.com",
        )

    def test_update_manifest_mirrors_preserves_tools_and_bumps_serial(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            manifest = Path(tmp) / "manifest.json"
            manifest.write_text(
                json.dumps(
                    {
                        "$schema": "https://zackees.github.io/manifest.json/v1/manifest.schema.json",
                        "kind": "Index",
                        "schema_version": 1,
                        "tools": {
                            "fastled": {
                                "descriptor": {
                                    "url": "shards/x.json",
                                    "sha256": "0" * 64,
                                    "size_bytes": 2,
                                }
                            }
                        },
                    }
                )
            )
            mirrors = [
                {"id": "r2", "base_url": ab.R2_PUBLIC_BASE, "weight": 100},
                {"id": "do-sfo3", "base_url": ab.DO_SPACES_PUBLIC_BASE, "weight": 50},
            ]
            res1 = sync.update_manifest_mirrors(manifest, mirrors)
            self.assertEqual(res1["serial"], 1)
            res2 = sync.update_manifest_mirrors(manifest, mirrors)
            self.assertEqual(res2["serial"], 2)
            doc = json.loads(manifest.read_text())
            self.assertEqual(doc["serial"], 2)
            self.assertEqual(doc["mirrors"], mirrors)
            self.assertIn("fastled", doc["tools"])

    def test_verify_public_object_checks_size_and_sha256(self) -> None:
        payload = b"hello-from-r2"
        sha = hashlib.sha256(payload).hexdigest()

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: Any) -> None:
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            base = f"http://127.0.0.1:{server.server_port}"
            verified = sync.verify_public_object(
                base, "v1/a.tar.zst", len(payload), sha
            )
            self.assertEqual(verified["sha256"], sha)
            with self.assertRaises(RuntimeError):
                sync.verify_public_object(base, "v1/a.tar.zst", len(payload), "0" * 64)
        finally:
            server.shutdown()
            server.server_close()

    def test_raw_key_from_bucket_url_unquotes_percent25_without_double_encoding(
        self,
    ) -> None:
        url = (
            "https://fbuild.sfo3.digitaloceanspaces.com/"
            "gpstartechnologies/library/GPStar%2520Audio/1.0.0/a.tar.gz"
        )
        raw_key = sync._raw_key_from_bucket_url(url)
        self.assertEqual(
            raw_key, "gpstartechnologies/library/GPStar%20Audio/1.0.0/a.tar.gz"
        )

    def test_slurper_source_endpoint_uses_bucket_and_region_not_cdn_public_base(
        self,
    ) -> None:
        spaces = ab.resolve_backend(
            "do-spaces",
            bucket="fbuild",
            region="sfo3",
            public_base="https://artifacts.fbuild.dev",
            env={},
        )
        self.assertEqual(
            sync.slurper_source_endpoint(spaces),
            "https://fbuild.sfo3.digitaloceanspaces.com",
        )

    def test_update_manifest_mirrors_rejects_disallowed_hosts_and_preserves_extra_keys(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            manifest = Path(tmp) / "manifest.json"
            manifest.write_text(
                json.dumps(
                    {
                        "$schema": "https://zackees.github.io/manifest.json/v1/manifest.schema.json",
                        "kind": "Index",
                        "schema_version": 1,
                        "custom_note": "keep-me",
                        "tools": {},
                    }
                )
            )
            with self.assertRaises(ValueError):
                sync.update_manifest_mirrors(
                    manifest,
                    [{"id": "bad", "base_url": "https://evil.example", "weight": 100}],
                )
            sync.update_manifest_mirrors(
                manifest, [{"id": "r2", "base_url": ab.R2_PUBLIC_BASE, "weight": 100}]
            )
            doc = json.loads(manifest.read_text())
            self.assertEqual(doc["custom_note"], "keep-me")


if __name__ == "__main__":
    unittest.main()
