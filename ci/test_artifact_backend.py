"""Unit tests for ``ci/artifact_backend.py`` (FastLED/fbuild#2239)."""

from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from ci import artifact_backend as ab


class FakeS3:
    def __init__(self) -> None:
        self.uploads: list[tuple[str, str, str, dict[str, Any] | None]] = []
        self.acl_calls: list[tuple[str, str, str]] = []
        self.sizes: dict[str, int] = {}

    def upload_file(
        self,
        filename: str,
        bucket: str,
        key: str,
        ExtraArgs: dict[str, Any] | None = None,
    ) -> None:
        self.uploads.append((filename, bucket, key, ExtraArgs))
        self.sizes[key] = Path(filename).stat().st_size

    def put_object_acl(self, Bucket: str, Key: str, ACL: str) -> None:
        self.acl_calls.append((Bucket, Key, ACL))

    def head_object(self, Bucket: str, Key: str) -> dict[str, int]:
        return {"ContentLength": self.sizes[Key]}


class ArtifactBackendTests(unittest.TestCase):
    def test_r2_preset_disables_acl_and_sets_immutable_cache_control(self) -> None:
        backend = ab.resolve_backend(
            "r2",
            env={"CLOUDFLARE_ACCOUNT_ID": "abc123"},
        )
        self.assertEqual(backend.name, "r2")
        self.assertEqual(backend.region, "auto")
        self.assertEqual(backend.bucket, "fbuild")
        self.assertEqual(backend.endpoint_url, "https://abc123.r2.cloudflarestorage.com")
        self.assertEqual(backend.public_base, ab.R2_PUBLIC_BASE)
        self.assertIsNone(backend.acl)
        self.assertEqual(backend.cache_control, ab.IMMUTABLE_CACHE_CONTROL)
        self.assertEqual(
            backend.object_url("/v1/a/b.tar.zst"),
            f"{ab.R2_PUBLIC_BASE}/v1/a/b.tar.zst",
        )

    def test_do_spaces_preset_keeps_public_read_acl(self) -> None:
        backend = ab.resolve_backend("do-spaces", env={})
        self.assertEqual(backend.name, "do-spaces")
        self.assertEqual(backend.region, "sfo3")
        self.assertEqual(backend.endpoint_url, "https://sfo3.digitaloceanspaces.com")
        self.assertEqual(backend.public_base, "https://fbuild.sfo3.digitaloceanspaces.com")
        self.assertEqual(backend.acl, "public-read")

    def test_upload_to_r2_never_sends_acl_or_calls_put_object_acl(self) -> None:
        backend = ab.resolve_backend("r2", endpoint_url="https://acct.r2.cloudflarestorage.com", env={})
        s3 = FakeS3()
        with tempfile.TemporaryDirectory() as tmp:
            artifact = Path(tmp) / "slice.tar.zst"
            artifact.write_bytes(b"hello-r2")
            ab.upload_file(s3, backend, artifact, "v1/test/slice.tar.zst", verify_size=True)
        self.assertEqual(s3.acl_calls, [])
        self.assertEqual(len(s3.uploads), 1)
        _, bucket, key, extra = s3.uploads[0]
        self.assertEqual(bucket, "fbuild")
        self.assertEqual(key, "v1/test/slice.tar.zst")
        self.assertIsNotNone(extra)
        assert extra is not None
        self.assertNotIn("ACL", extra)
        self.assertEqual(extra["CacheControl"], ab.IMMUTABLE_CACHE_CONTROL)

    def test_upload_to_do_spaces_sends_public_read_acl_and_cache_control(self) -> None:
        backend = ab.resolve_backend("do-spaces", env={})
        s3 = FakeS3()
        with tempfile.TemporaryDirectory() as tmp:
            artifact = Path(tmp) / "pkg.tar.gz"
            artifact.write_bytes(b"hello-spaces")
            ab.upload_file(
                s3,
                backend,
                artifact,
                "o/lib/p/1.0/p.tar.gz",
                metadata={"x-test": "1"},
            )
        _, _, _, extra = s3.uploads[0]
        assert extra is not None
        self.assertEqual(extra["ACL"], "public-read")
        self.assertEqual(extra["CacheControl"], ab.IMMUTABLE_CACHE_CONTROL)
        self.assertEqual(extra["Metadata"], {"x-test": "1"})

    def test_load_credentials_supports_json_env_file_and_cf_token(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            json_file = Path(tmp) / "creds.json"
            json_file.write_text(json.dumps({"access_key": "AK", "secret_key": "SK"}))
            self.assertEqual(
                ab.load_credentials(json_file, env={}),
                ab.Credentials("AK", "SK"),
            )

            env_file = Path(tmp) / "r2.env"
            env_file.write_text("R2_ACCESS_KEY_ID='RAK'\nR2_SECRET_ACCESS_KEY=\"RSK\"\n")
            self.assertEqual(
                ab.load_credentials(env_file, env={}),
                ab.Credentials("RAK", "RSK"),
            )

            cf_file = Path(tmp) / "agent.env"
            cf_file.write_text("CLOUDFLARE_TOKEN_ID=tid-1\nCLOUDFLARE_API_TOKEN=tok-secret\n")
            expected_secret = hashlib.sha256(b"tok-secret").hexdigest()
            self.assertEqual(
                ab.load_credentials(cf_file, env={}),
                ab.Credentials("tid-1", expected_secret),
            )

    def test_r2_backend_requires_endpoint_or_account_id(self) -> None:
        with self.assertRaises(ValueError):
            ab.resolve_backend("r2", env={})


if __name__ == "__main__":
    unittest.main()
