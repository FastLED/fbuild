# /// script
# requires-python = ">=3.11"
# dependencies = ["boto3>=1.34"]
# ///
"""Verify, sync, and migrate fbuild's artifact datalake across S3-compatible backends.

Designed for zero-downtime migrations (e.g. DigitalOcean Spaces -> Cloudflare R2,
FastLED/fbuild#2239) and ongoing cross-backend parity checks:

    # 1. Compare every object key + byte size between DO Spaces and Cloudflare R2
    uv run --no-project --with boto3 python ci/sync_artifact_backend.py verify \
        --src-backend do-spaces --src-credentials ~/.config/do-spaces/credentials.json \
        --dst-backend r2 --dst-credentials ~/.config/cloudflare/agent.env \
        --manifest site/mirror/manifest.json

    # 2. Incrementally copy any missing or size-mismatched objects
    uv run --no-project --with boto3 python ci/sync_artifact_backend.py sync \
        --src-backend do-spaces --src-credentials ~/.config/do-spaces/credentials.json \
        --dst-backend r2 --dst-credentials ~/.config/cloudflare/agent.env

    # 3. Trigger or inspect a Cloudflare R2 Super Slurper cloud-to-cloud job
    uv run --no-project python ci/sync_artifact_backend.py slurper \
        --action status --job-id <id> --dst-credentials ~/.config/cloudflare/agent.env

    # 4. Update `mirrors[]` and bump `serial` in `site/mirror/manifest.json`
    uv run --no-project python ci/sync_artifact_backend.py set-mirrors \
        --manifest site/mirror/manifest.json \
        --mirror r2=https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev@100 \
        --mirror do-sfo3=https://fbuild.sfo3.digitaloceanspaces.com@50
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import quote

try:
    from ci import artifact_backend as ab
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import artifact_backend as ab  # type: ignore[import-not-found,no-redef]

USER_AGENT = "fbuild-artifact-sync/1"


@dataclass(frozen=True)
class ParityReport:
    """Comparison of two bucket object maps (`key -> size_bytes`)."""

    src_count: int
    dst_count: int
    src_bytes: int
    dst_bytes: int
    missing_in_dst: tuple[str, ...]
    extra_in_dst: tuple[str, ...]
    size_mismatches: tuple[tuple[str, int, int], ...]

    @property
    def is_complete(self) -> bool:
        return not self.missing_in_dst and not self.size_mismatches

    def to_dict(self) -> dict[str, Any]:
        return {
            "complete": self.is_complete,
            "src_count": self.src_count,
            "dst_count": self.dst_count,
            "src_bytes": self.src_bytes,
            "dst_bytes": self.dst_bytes,
            "missing_count": len(self.missing_in_dst),
            "extra_count": len(self.extra_in_dst),
            "size_mismatch_count": len(self.size_mismatches),
            "missing_sample": list(self.missing_in_dst[:20]),
            "extra_sample": list(self.extra_in_dst[:20]),
            "size_mismatch_sample": [
                {"key": k, "src_size": s, "dst_size": d}
                for k, s, d in self.size_mismatches[:20]
            ],
        }


def compare_inventories(
    src: dict[str, int], dst: dict[str, int]
) -> ParityReport:
    """Compare source and destination `key -> size` maps."""
    missing = tuple(sorted(k for k in src if k not in dst))
    extra = tuple(sorted(k for k in dst if k not in src))
    mismatches = tuple(
        sorted(
            (k, src[k], dst[k])
            for k in src
            if k in dst and src[k] != dst[k]
        )
    )
    return ParityReport(
        src_count=len(src),
        dst_count=len(dst),
        src_bytes=sum(src.values()),
        dst_bytes=sum(dst.values()),
        missing_in_dst=missing,
        extra_in_dst=extra,
        size_mismatches=mismatches,
    )


def list_inventory(s3: Any, bucket: str, prefix: str = "") -> dict[str, int]:
    """Return `{key: size_bytes}` for every object in `bucket` under `prefix`."""
    out: dict[str, int] = {}
    kwargs: dict[str, Any] = {"Bucket": bucket}
    if prefix:
        kwargs["Prefix"] = prefix
    for page in s3.get_paginator("list_objects_v2").paginate(**kwargs):
        for obj in page.get("Contents", []):
            out[obj["Key"]] = int(obj["Size"])
    return out


def cache_control_for_key(key: str, default_cc: str | None) -> str | None:
    """Mutable state objects must not get year-long immutable caching."""
    if key.startswith("_state/") or key.startswith("meta/"):
        return ab.MUTABLE_CACHE_CONTROL
    return default_cc


def copy_object(
    src_s3: Any,
    src_backend: ab.ArtifactBackend,
    dst_s3: Any,
    dst_backend: ab.ArtifactBackend,
    key: str,
) -> int:
    """Copy a single object from `src_backend` to `dst_backend`."""
    resp = src_s3.get_object(Bucket=src_backend.bucket, Key=key)
    body = resp["Body"].read()
    content_type = resp.get("ContentType") or "application/octet-stream"
    put_kwargs: dict[str, Any] = {
        "Bucket": dst_backend.bucket,
        "Key": key,
        "Body": body,
        "ContentType": content_type,
    }
    if dst_backend.acl:
        put_kwargs["ACL"] = dst_backend.acl
    cc = cache_control_for_key(key, dst_backend.cache_control)
    if cc:
        put_kwargs["CacheControl"] = cc
    dst_s3.put_object(**put_kwargs)
    return len(body)


def sync_missing(
    src_s3: Any,
    src_backend: ab.ArtifactBackend,
    dst_s3: Any,
    dst_backend: ab.ArtifactBackend,
    keys: list[str],
    *,
    workers: int = 8,
) -> tuple[int, list[str]]:
    """Copy `keys` concurrently. Returns `(bytes_copied, errors)`."""
    copied_bytes = 0
    errors: list[str] = []
    with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        futures = {
            pool.submit(copy_object, src_s3, src_backend, dst_s3, dst_backend, key): key
            for key in keys
        }
        for future in as_completed(futures):
            key = futures[future]
            try:
                copied_bytes += future.result()
            except Exception as exc:
                errors.append(f"{key}: {exc}")
    return copied_bytes, errors


def verify_public_object(
    public_base: str,
    key: str,
    expected_size: int,
    expected_sha256: str | None = None,
) -> dict[str, Any]:
    """Fetch `public_base/key` anonymously and verify HTTP 200, size, and sha256."""
    url = f"{public_base.rstrip('/')}/{quote(key.lstrip('/'), safe='/')}"
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    hasher = hashlib.sha256()
    seen = 0
    with urllib.request.urlopen(req, timeout=120) as resp:
        status = int(resp.status)
        if status != 200:
            raise RuntimeError(f"{url}: HTTP {status}")
        while chunk := resp.read(1 << 20):
            hasher.update(chunk)
            seen += len(chunk)
    actual_sha = hasher.hexdigest()
    if seen != expected_size:
        raise RuntimeError(
            f"{url}: size mismatch (expected {expected_size}, got {seen})"
        )
    if expected_sha256 and actual_sha != expected_sha256.lower():
        raise RuntimeError(
            f"{url}: sha256 mismatch (expected {expected_sha256}, got {actual_sha})"
        )
    return {"key": key, "url": url, "size": seen, "sha256": actual_sha}


def slurper_source_endpoint(backend: ab.ArtifactBackend) -> str:
    """Endpoint format Cloudflare Super Slurper expects for S3-compatible sources.

    DigitalOcean Spaces requires the virtual-hosted bucket URL
    (``https://{bucket}.{region}.digitaloceanspaces.com``) for Slurper's
    connectivity precheck.
    """
    if backend.name == "do-spaces":
        return backend.public_base.rstrip("/")
    return backend.endpoint_url.rstrip("/")


def update_manifest_mirrors(
    manifest_path: Path, mirrors: list[dict[str, Any]]
) -> dict[str, Any]:
    """Set top-level ``mirrors[]`` on ``manifest.json`` and bump ``serial``."""
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    if doc.get("kind") != "Index":
        raise ValueError(f"{manifest_path} is not an Index document")
    prev_serial = doc.get("serial")
    next_serial = (prev_serial + 1) if isinstance(prev_serial, int) else 1
    rebuilt: dict[str, Any] = {
        "$schema": doc["$schema"],
        "kind": doc["kind"],
        "schema_version": doc["schema_version"],
        "serial": next_serial,
        "mirrors": mirrors,
        "tools": doc["tools"],
    }
    manifest_path.write_text(
        json.dumps(rebuilt, indent=1, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    return {"manifest": str(manifest_path), "serial": next_serial, "mirrors": mirrors}


def _parse_mirror_arg(spec: str) -> dict[str, Any]:
    if "=" not in spec:
        raise ValueError(f"mirror spec {spec!r} must be id=https://base[@weight]")
    mirror_id, rest = spec.split("=", 1)
    mirror_id = mirror_id.strip()
    if not mirror_id:
        raise ValueError(f"mirror spec {spec!r} has an empty id")
    weight = 100
    base = rest.strip()
    if "@" in base:
        candidate, weight_str = base.rsplit("@", 1)
        if weight_str.isdigit():
            base = candidate.strip()
            weight = int(weight_str)
    base = base.rstrip("/")
    if not base.startswith("https://"):
        raise ValueError(f"mirror {mirror_id!r} base_url must start with https://")
    return {"id": mirror_id, "base_url": base, "weight": weight}


def _slurper_request(
    account_id: str,
    api_token: str,
    method: str,
    path: str,
    payload: dict[str, Any] | None = None,
) -> dict[str, Any]:
    url = f"https://api.cloudflare.com/client/v4/accounts/{account_id}/{path}"
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Authorization": f"Bearer {api_token}"}
    if payload is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"Cloudflare API HTTP {exc.code}: {body}") from exc


def _add_backend_args(parser: argparse.ArgumentParser, role: str) -> None:
    parser.add_argument(f"--{role}-backend", required=True)
    parser.add_argument(f"--{role}-bucket", default=None)
    parser.add_argument(f"--{role}-region", default=None)
    parser.add_argument(f"--{role}-endpoint", default=None)
    parser.add_argument(f"--{role}-public-base", default=None)
    parser.add_argument(f"--{role}-credentials", type=Path, default=None)


def _backend_from_args(args: argparse.Namespace, role: str) -> tuple[ab.ArtifactBackend, ab.Credentials]:
    creds_path = getattr(args, f"{role}_credentials")
    backend = ab.resolve_backend(
        getattr(args, f"{role}_backend"),
        bucket=getattr(args, f"{role}_bucket"),
        region=getattr(args, f"{role}_region"),
        endpoint_url=getattr(args, f"{role}_endpoint"),
        public_base=getattr(args, f"{role}_public_base"),
        credentials_path=creds_path,
    )
    creds = ab.load_credentials(creds_path)
    return backend, creds


def _sample_manifest_checks(manifest_path: Path) -> list[tuple[str, int, str]]:
    """Pick representative objects across registry, @esp-libs, and @esp-toolchain."""
    mirror_dir = manifest_path.parent
    index = json.loads(manifest_path.read_text(encoding="utf-8"))
    tools = index.get("tools", {})
    checks: list[tuple[str, int, str]] = []

    def add_from_shard(owner: str, pick_slice: bool = False) -> None:
        entry = tools.get(owner)
        if not entry:
            return
        shard = json.loads(
            (mirror_dir / entry["descriptor"]["url"]).read_text(encoding="utf-8")
        )
        for comp in shard.get("components", []):
            asset = comp.get("asset") or {}
            if pick_slice and asset.get("slices"):
                for sl in asset["slices"].values():
                    url = str(sl["url"])
                    key = sl.get("key") or url.split("://", 1)[1].split("/", 1)[1]
                    checks.append((key, int(sl["size"]), str(sl["sha256"])))
                    return
            urls = asset.get("urls") or []
            if urls and asset.get("sha256") and asset.get("size_bytes"):
                url = str(urls[0])
                key = asset.get("key") or url.split("://", 1)[1].split("/", 1)[1]
                if int(asset["size_bytes"]) <= 50_000_000:
                    checks.append((key, int(asset["size_bytes"]), str(asset["sha256"])))
                    return

    add_from_shard(".xyz")
    add_from_shard("fastled")
    add_from_shard("@esp-libs", pick_slice=True)
    return checks


def cmd_verify(args: argparse.Namespace) -> int:
    src_backend, src_creds = _backend_from_args(args, "src")
    dst_backend, dst_creds = _backend_from_args(args, "dst")
    src_s3 = ab.make_s3_client(src_backend, src_creds)
    dst_s3 = ab.make_s3_client(dst_backend, dst_creds)
    src_inv = list_inventory(src_s3, src_backend.bucket, args.prefix)
    dst_inv = list_inventory(dst_s3, dst_backend.bucket, args.prefix)
    report = compare_inventories(src_inv, dst_inv)
    result: dict[str, Any] = {"parity": report.to_dict()}
    if args.manifest is not None:
        verified = []
        for key, size, sha in _sample_manifest_checks(args.manifest):
            verified.append(
                verify_public_object(dst_backend.public_base, key, size, sha)
            )
        result["public_verified"] = verified
    print(json.dumps(result, indent=2))
    return 0 if report.is_complete else 1


def cmd_sync(args: argparse.Namespace) -> int:
    src_backend, src_creds = _backend_from_args(args, "src")
    dst_backend, dst_creds = _backend_from_args(args, "dst")
    src_s3 = ab.make_s3_client(src_backend, src_creds)
    dst_s3 = ab.make_s3_client(dst_backend, dst_creds)
    src_inv = list_inventory(src_s3, src_backend.bucket, args.prefix)
    dst_inv = list_inventory(dst_s3, dst_backend.bucket, args.prefix)
    report = compare_inventories(src_inv, dst_inv)
    todo = [*report.missing_in_dst, *(k for k, _, _ in report.size_mismatches)]
    if args.dry_run or not todo:
        print(
            json.dumps(
                {"dry_run": args.dry_run, "todo_count": len(todo), "parity": report.to_dict()},
                indent=2,
            )
        )
        return 0
    copied_bytes, errors = sync_missing(
        src_s3, src_backend, dst_s3, dst_backend, todo, workers=args.workers
    )
    print(
        json.dumps(
            {
                "copied_count": len(todo) - len(errors),
                "copied_bytes": copied_bytes,
                "errors": errors[:50],
            },
            indent=2,
        )
    )
    return 1 if errors else 0


def cmd_slurper(args: argparse.Namespace) -> int:
    env_map = ab.parse_env_file(args.dst_credentials) if args.dst_credentials else {}
    account_id = env_map.get("CLOUDFLARE_ACCOUNT_ID") or ""
    api_token = env_map.get("CLOUDFLARE_API_TOKEN") or ""
    if not account_id or not api_token:
        raise ValueError(
            "slurper requires --dst-credentials pointing to an env file with "
            "CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN"
        )
    if args.action == "status":
        if not args.job_id:
            raise ValueError("--job-id is required for --action status")
        res = _slurper_request(
            account_id, api_token, "GET", f"slurper/jobs/{args.job_id}/progress"
        )
        print(json.dumps(res, indent=2))
        return 0
    src_backend, src_creds = _backend_from_args(args, "src")
    dst_backend, dst_creds = _backend_from_args(args, "dst")
    payload = {
        "overwrite": bool(args.overwrite),
        "source": {
            "vendor": "s3",
            "bucket": src_backend.bucket,
            "endpoint": slurper_source_endpoint(src_backend),
            "region": src_backend.region,
            "secret": {
                "accessKeyId": src_creds.access_key_id,
                "secretAccessKey": src_creds.secret_access_key,
            },
        },
        "target": {
            "vendor": "r2",
            "bucket": dst_backend.bucket,
            "secret": {
                "accessKeyId": dst_creds.access_key_id,
                "secretAccessKey": dst_creds.secret_access_key,
            },
        },
    }
    res = _slurper_request(account_id, api_token, "POST", "slurper/jobs", payload)
    print(json.dumps(res, indent=2))
    return 0


def cmd_set_mirrors(args: argparse.Namespace) -> int:
    mirrors = [_parse_mirror_arg(spec) for spec in args.mirror]
    result = update_manifest_mirrors(args.manifest, mirrors)
    print(json.dumps(result, indent=2))
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_verify = sub.add_parser("verify", help="verify key+size parity across two buckets")
    _add_backend_args(p_verify, "src")
    _add_backend_args(p_verify, "dst")
    p_verify.add_argument("--prefix", default="")
    p_verify.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help="also fetch and SHA-256-verify representative public objects from this manifest",
    )

    p_sync = sub.add_parser("sync", help="copy missing or mismatched objects src -> dst")
    _add_backend_args(p_sync, "src")
    _add_backend_args(p_sync, "dst")
    p_sync.add_argument("--prefix", default="")
    p_sync.add_argument("--workers", type=int, default=8)
    p_sync.add_argument("--dry-run", action="store_true")

    p_slurper = sub.add_parser("slurper", help="start or poll a Cloudflare R2 Super Slurper job")
    p_slurper.add_argument("--action", choices=("start", "status"), required=True)
    p_slurper.add_argument("--job-id", default=None)
    p_slurper.add_argument("--overwrite", action="store_true")
    p_slurper.add_argument("--src-backend", default="do-spaces")
    p_slurper.add_argument("--src-bucket", default=None)
    p_slurper.add_argument("--src-region", default=None)
    p_slurper.add_argument("--src-endpoint", default=None)
    p_slurper.add_argument("--src-public-base", default=None)
    p_slurper.add_argument("--src-credentials", type=Path, default=None)
    p_slurper.add_argument("--dst-backend", default="r2")
    p_slurper.add_argument("--dst-bucket", default=None)
    p_slurper.add_argument("--dst-region", default=None)
    p_slurper.add_argument("--dst-endpoint", default=None)
    p_slurper.add_argument("--dst-public-base", default=None)
    p_slurper.add_argument("--dst-credentials", type=Path, required=True)

    p_mirrors = sub.add_parser(
        "set-mirrors", help="update top-level mirrors[] and bump serial on manifest.json"
    )
    p_mirrors.add_argument("--manifest", type=Path, required=True)
    p_mirrors.add_argument("--mirror", action="append", required=True)

    args = parser.parse_args(argv)
    if args.command == "verify":
        return cmd_verify(args)
    if args.command == "sync":
        return cmd_sync(args)
    if args.command == "slurper":
        return cmd_slurper(args)
    return cmd_set_mirrors(args)


if __name__ == "__main__":
    sys.exit(main())
