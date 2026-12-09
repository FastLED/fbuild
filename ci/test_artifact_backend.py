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
        self.assertEqual(
            backend.endpoint_url, "https://abc123.r2.cloudflarestorage.com"
        )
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
        self.assertEqual(
            backend.public_base, "https://fbuild.sfo3.digitaloceanspaces.com"
        )
        self.assertEqual(backend.acl, "public-read")

    def test_upload_to_r2_never_sends_acl_or_calls_put_object_acl(self) -> None:
        backend = ab.resolve_backend(
            "r2", endpoint_url="https://acct.r2.cloudflarestorage.com", env={}
        )
        s3 = FakeS3()
        with tempfile.TemporaryDirectory() as tmp:
            artifact = Path(tmp) / "slice.tar.zst"
            artifact.write_bytes(b"hello-r2")
            ab.upload_file(
                s3, backend, artifact, "v1/test/slice.tar.zst", verify_size=True
            )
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
            env_file.write_text(
                "R2_ACCESS_KEY_ID='RAK'\nR2_SECRET_ACCESS_KEY=\"RSK\"\n"
            )
            self.assertEqual(
                ab.load_credentials(env_file, env={}),
                ab.Credentials("RAK", "RSK"),
            )

            cf_file = Path(tmp) / "agent.env"
            cf_file.write_text(
                "CLOUDFLARE_TOKEN_ID=tid-1\nCLOUDFLARE_API_TOKEN=tok-secret\n"
            )
            expected_secret = hashlib.sha256(b"tok-secret").hexdigest()
            self.assertEqual(
                ab.load_credentials(cf_file, env={}),
                ab.Credentials("tid-1", expected_secret),
            )

    def test_load_credentials_selects_pair_for_requested_backend(self) -> None:
        env = {
            "R2_ACCESS_KEY_ID": "RAK",
            "R2_SECRET_ACCESS_KEY": "RSK",
            "AWS_ACCESS_KEY_ID": "DAK",
            "AWS_SECRET_ACCESS_KEY": "DSK",
        }
        self.assertEqual(
            ab.load_credentials(env=env, backend_name="r2"),
            ab.Credentials("RAK", "RSK"),
        )
        self.assertEqual(
            ab.load_credentials(env=env, backend_name="do-spaces"),
            ab.Credentials("DAK", "DSK"),
        )
        # Generic credentials still win for any backend.
        generic = {**env, "access_key": "GAK", "secret_key": "GSK"}
        self.assertEqual(
            ab.load_credentials(env=generic, backend_name="do-spaces"),
            ab.Credentials("GAK", "GSK"),
        )
        # A Spaces backend with only R2_* keys still falls back to them.
        only_r2 = {"R2_ACCESS_KEY_ID": "RAK", "R2_SECRET_ACCESS_KEY": "RSK"}
        self.assertEqual(
            ab.load_credentials(env=only_r2, backend_name="do-spaces"),
            ab.Credentials("RAK", "RSK"),
        )

    def test_validate_mirrors_rejects_weight_outside_u32(self) -> None:
        base = {"id": "r2", "base_url": ab.R2_PUBLIC_BASE}
        ok = ab.validate_mirrors([{**base, "weight": ab.MAX_MIRROR_WEIGHT}])
        self.assertEqual(ok[0]["weight"], 2**32 - 1)
        with self.assertRaises(ValueError):
            ab.validate_mirrors([{**base, "weight": 2**32}])

    def test_r2_backend_requires_endpoint_or_account_id(self) -> None:
        with self.assertRaises(ValueError):
            ab.resolve_backend("r2", env={})

    def test_parse_env_file_handles_inline_comments_tabs_and_export(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "test.env"
            env_file.write_text(
                "export\tCLOUDFLARE_ACCOUNT_ID=acct123 # prod\n"
                'R2_BUCKET="my-bucket" # comment\n'
                "export # ignored=1\n"
                "R2_REGION='auto'\n",
                encoding="utf-8",
            )
            parsed = ab.parse_env_file(env_file)
            self.assertEqual(
                parsed,
                {
                    "CLOUDFLARE_ACCOUNT_ID": "acct123",
                    "R2_BUCKET": "my-bucket",
                    "R2_REGION": "auto",
                },
            )

    def test_credentials_path_overrides_env_and_missing_file_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "nope.env"
            with self.assertRaises(FileNotFoundError):
                ab.resolve_backend("r2", credentials_path=missing, env={})
            creds = Path(tmp) / "r2.env"
            creds.write_text("CLOUDFLARE_ACCOUNT_ID=from-file\nR2_BUCKET=bkt-file\n")
            backend = ab.resolve_backend(
                "r2",
                credentials_path=creds,
                env={
                    "CLOUDFLARE_ACCOUNT_ID": "from-env",
                    "FBUILD_MIRROR_REGION": "sfo3",
                },
            )
            self.assertEqual(
                backend.endpoint_url, "https://from-file.r2.cloudflarestorage.com"
            )
            self.assertEqual(backend.bucket, "bkt-file")
            self.assertEqual(backend.region, "auto")

    def test_mirror_allowlist_and_state_cache_control(self) -> None:
        self.assertEqual(
            ab.cache_control_for_key("_state/manifest.db", ab.IMMUTABLE_CACHE_CONTROL),
            ab.NO_STORE_CACHE_CONTROL,
        )
        self.assertEqual(
            ab.canonicalize_mirror_base("https://ARTIFACTS.FBUILD.DEV/"),
            "https://artifacts.fbuild.dev",
        )
        for bad in (
            "https://evil.example",
            "https://attacker.example\\.r2.dev",
            "https://pub-a.r2.dev:8443",
            "http://pub-a.r2.dev",
        ):
            with self.assertRaises(ValueError):
                ab.canonicalize_mirror_base(bad)
        with self.assertRaises(ValueError):
            ab.validate_mirrors(
                [
                    {"id": "a", "base_url": ab.R2_PUBLIC_BASE, "weight": 100},
                    {"id": "a", "base_url": ab.DO_SPACES_PUBLIC_BASE, "weight": 50},
                ]
            )
        r2 = ab.resolve_backend("r2", env={"CLOUDFLARE_ACCOUNT_ID": "acct"})
        self.assertEqual(
            r2.object_url("owner/library/GPStar%20Audio/1.0/a.tar.gz"),
            f"{ab.R2_PUBLIC_BASE}/owner/library/GPStar%2520Audio/1.0/a.tar.gz",
        )


if __name__ == "__main__":
    unittest.main()
