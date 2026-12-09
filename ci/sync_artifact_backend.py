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
import os
import sys
import tempfile
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import quote, unquote, urlsplit

try:
    from ci import artifact_backend as ab
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import artifact_backend as ab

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


def compare_inventories(src: dict[str, int], dst: dict[str, int]) -> ParityReport:
    """Compare source and destination `key -> size` maps."""
    missing = tuple(sorted(k for k in src if k not in dst))
    extra = tuple(sorted(k for k in dst if k not in src))
    mismatches = tuple(
        sorted((k, src[k], dst[k]) for k in src if k in dst and src[k] != dst[k])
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
    return ab.cache_control_for_key(key, default_cc)


def _stream_body_to_file(body: Any, dest: Path, expected_len: int | None) -> int:
    written = 0
    try:
        with dest.open("wb") as fh:
            if hasattr(body, "iter_chunks"):
                for chunk in body.iter_chunks(chunk_size=1 << 20):
                    fh.write(chunk)
                    written += len(chunk)
            else:
                while True:
                    chunk = body.read(1 << 20)
                    if not chunk:
                        break
                    fh.write(chunk)
                    written += len(chunk)
    finally:
        if hasattr(body, "close"):
            body.close()
    if expected_len is not None and written != expected_len:
        raise RuntimeError(
            f"truncated stream: expected {expected_len} bytes, read {written}"
        )
    return written


def copy_object(
    src_s3: Any,
    src_backend: ab.ArtifactBackend,
    dst_s3: Any,
    dst_backend: ab.ArtifactBackend,
    key: str,
) -> int:
    """Stream a single object from `src_backend` to `dst_backend` with bounded RAM."""
    resp = src_s3.get_object(Bucket=src_backend.bucket, Key=key)
    raw_len = resp.get("ContentLength")
    expected_len = int(raw_len) if isinstance(raw_len, int) else None
    content_type = resp.get("ContentType") or "application/octet-stream"
    raw_meta = resp.get("Metadata")
    metadata: dict[str, str] | None = (
        {str(k): str(v) for k, v in raw_meta.items()}
        if isinstance(raw_meta, dict) and raw_meta
        else None
    )
    cc = cache_control_for_key(key, dst_backend.cache_control)
    extra = ab.build_upload_extra_args(
        dst_backend,
        content_type=content_type,
        metadata=metadata,
        cache_control=cc,
    )
    with tempfile.TemporaryDirectory(prefix="fbuild-sync-") as tmp:
        staged = Path(tmp) / "object.bin"
        written = _stream_body_to_file(resp["Body"], staged, expected_len)
        if hasattr(dst_s3, "upload_file"):
            upload_kwargs: dict[str, Any] = {}
            if extra:
                upload_kwargs["ExtraArgs"] = extra
            try:
                from boto3.s3.transfer import TransferConfig

                upload_kwargs["Config"] = TransferConfig(
                    multipart_threshold=16 << 20,
                    multipart_chunksize=16 << 20,
                    max_concurrency=4,
                )
            except ImportError:
                pass
            dst_s3.upload_file(str(staged), dst_backend.bucket, key, **upload_kwargs)
        else:
            put_kwargs: dict[str, Any] = {
                "Bucket": dst_backend.bucket,
                "Key": key,
                "Body": staged.read_bytes(),
                **extra,
            }
            dst_s3.put_object(**put_kwargs)
    return written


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
    url = f"{public_base.rstrip('/')}/{quote(key.lstrip('/'), safe='/-_.~')}"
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
    connectivity precheck — derived from bucket+region rather than public_base
    so CDN/custom public_base overrides never break Slurper.
    """
    if backend.name == "do-spaces":
        return f"https://{backend.bucket}.{backend.region}.digitaloceanspaces.com"
    return backend.endpoint_url.rstrip("/")


def update_manifest_mirrors(
    manifest_path: Path, mirrors: list[dict[str, Any]]
) -> dict[str, Any]:
    """Set top-level ``mirrors[]`` on ``manifest.json`` and bump ``serial``."""
    validated = ab.validate_mirrors(mirrors)
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    if doc.get("kind") != "Index":
        raise ValueError(f"{manifest_path} is not an Index document")
    next_serial = ab.next_manifest_serial(doc.get("serial"))
    rebuilt: dict[str, Any] = {}
    for key in ("$schema", "kind", "schema_version"):
        if key in doc:
            rebuilt[key] = doc[key]
    rebuilt["serial"] = next_serial
    rebuilt["mirrors"] = validated
    for key, val in doc.items():
        if key not in rebuilt and key != "tools":
            rebuilt[key] = val
    rebuilt["tools"] = doc["tools"]
    manifest_path.write_text(
        json.dumps(rebuilt, indent=1, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    return {"manifest": str(manifest_path), "serial": next_serial, "mirrors": validated}


def _parse_mirror_arg(spec: str) -> dict[str, Any]:
    return ab.parse_mirror_spec(spec)


def _slurper_request(
    account_id: str,
    api_token: str,
    method: str,
    path: str,
    payload: dict[str, Any] | None = None,
) -> dict[str, Any]:
    url = f"https://api.cloudflare.com/client/v4/accounts/{account_id}/{path}"
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {
        "Authorization": f"Bearer {api_token}",
        "User-Agent": USER_AGENT,
    }
    if payload is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            res = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"Cloudflare API HTTP {exc.code}: {body}") from exc
    if res.get("success") is False:
        raise RuntimeError(
            f"Cloudflare API returned success=false: {res.get('errors')}"
        )
    return res


def _add_backend_args(parser: argparse.ArgumentParser, role: str) -> None:
    parser.add_argument(f"--{role}-backend", required=True)
    parser.add_argument(f"--{role}-bucket", default=None)
    parser.add_argument(f"--{role}-region", default=None)
    parser.add_argument(f"--{role}-endpoint", default=None)
    parser.add_argument(f"--{role}-public-base", default=None)
    parser.add_argument(f"--{role}-credentials", type=Path, default=None)


_SINGLE_BACKEND_ENV_KEYS = (
    "FBUILD_ARTIFACT_BACKEND",
    "FBUILD_MIRROR_BUCKET",
    "FBUILD_MIRROR_REGION",
    "FBUILD_MIRROR_ENDPOINT",
    "FBUILD_MIRROR_PUBLIC_BASE",
)


def _isolated_role_env() -> dict[str, str]:
    """Strip single-backend FBUILD_MIRROR_* vars so src and dst cannot cross-contaminate."""
    return {k: v for k, v in os.environ.items() if k not in _SINGLE_BACKEND_ENV_KEYS}


def _backend_from_args(
    args: argparse.Namespace, role: str
) -> tuple[ab.ArtifactBackend, ab.Credentials]:
    creds_path = getattr(args, f"{role}_credentials")
    role_env = _isolated_role_env()
    backend = ab.resolve_backend(
        getattr(args, f"{role}_backend"),
        bucket=getattr(args, f"{role}_bucket"),
        region=getattr(args, f"{role}_region"),
        endpoint_url=getattr(args, f"{role}_endpoint"),
        public_base=getattr(args, f"{role}_public_base"),
        env=role_env,
        credentials_path=creds_path,
    )
    creds = ab.load_credentials(creds_path, env=role_env, backend_name=backend.name)
    return backend, creds


def _raw_key_from_bucket_url(url: str) -> str | None:
    parsed = urlsplit(url)
    host = (parsed.hostname or "").lower()
    if parsed.scheme != "https" or not host or not ab.is_allowlisted_mirror_host(host):
        return None
    if host in (
        "github.com",
        "objects.githubusercontent.com",
        "raw.githubusercontent.com",
        "fastled.github.io",
    ):
        return None
    path = parsed.path.lstrip("/")
    if not path:
        return None
    return unquote(path)


def _pick_slice_check(asset: dict[str, Any]) -> tuple[str, int, str | None] | None:
    slices = sorted(
        (asset.get("slices") or {}).values(),
        key=lambda s: int(s.get("size", 1 << 60)),
    )
    for sl in slices:
        key = sl.get("key") or _raw_key_from_bucket_url(str(sl["url"]))
        if key:
            return (key, int(sl["size"]), str(sl["sha256"]))
    return None


def _pick_asset_check(asset: dict[str, Any]) -> tuple[str, int, str | None] | None:
    urls = asset.get("urls") or []
    if not (urls and asset.get("sha256") and asset.get("size_bytes")):
        return None
    if int(asset["size_bytes"]) > 50_000_000:
        return None
    key = asset.get("key") or next(
        (k for u in urls if (k := _raw_key_from_bucket_url(str(u)))),
        None,
    )
    return (key, int(asset["size_bytes"]), str(asset["sha256"])) if key else None


def _pick_from_shard(
    mirror_dir: Path, tools: dict[str, Any], owner: str, *, pick_slice: bool = False
) -> tuple[str, int, str | None] | None:
    entry = tools.get(owner)
    if not entry:
        return None
    shard = json.loads(
        (mirror_dir / entry["descriptor"]["url"]).read_text(encoding="utf-8")
    )
    for comp in shard.get("components", []):
        asset = comp.get("asset") or {}
        hit = _pick_slice_check(asset) if pick_slice else _pick_asset_check(asset)
        if hit is not None:
            return hit
    return None


def _sample_manifest_checks(
    manifest_path: Path, dst_inv: dict[str, int] | None = None
) -> list[tuple[str, int, str | None]]:
    """Pick representative objects across registry, @esp-libs, @esp-toolchain, and vendor/."""
    mirror_dir = manifest_path.parent
    index = json.loads(manifest_path.read_text(encoding="utf-8"))
    tools = index.get("tools", {})
    checks: list[tuple[str, int, str | None]] = []

    reg_hits = [
        hit
        for owner in (".xyz", "fastled")
        if (hit := _pick_from_shard(mirror_dir, tools, owner)) is not None
    ]
    if not reg_hits:
        fallback = next(
            (
                hit
                for owner in sorted(tools)
                if not owner.startswith("@")
                and (hit := _pick_from_shard(mirror_dir, tools, owner)) is not None
            ),
            None,
        )
        if fallback is not None:
            reg_hits.append(fallback)
    checks.extend(reg_hits)
    for owner in ("@esp-libs", "@esp-toolchain"):
        hit = _pick_from_shard(mirror_dir, tools, owner, pick_slice=True)
        if hit is not None:
            checks.append(hit)
    if dst_inv:
        vendor_candidates = sorted(
            (size, k)
            for k, size in dst_inv.items()
            if k.startswith("vendor/") and size <= 50_000_000
        )
        if vendor_candidates:
            v_size, v_key = vendor_candidates[0]
            checks.append((v_key, v_size, None))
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
    public_ok = True
    if args.manifest is not None:
        samples = _sample_manifest_checks(args.manifest, dst_inv=dst_inv)
        verified: list[dict[str, Any]] = []
        public_errors: list[str] = []
        for key, size, sha in samples:
            try:
                verified.append(
                    verify_public_object(dst_backend.public_base, key, size, sha)
                )
            except Exception as exc:
                public_errors.append(f"{key}: {exc}")
        if not samples:
            public_errors.append("no representative public objects found in manifest")
        result["public_verified"] = verified
        if public_errors:
            result["public_errors"] = public_errors
            public_ok = False
    print(json.dumps(result, indent=2))
    return 0 if (report.is_complete and public_ok) else 1


def cmd_sync(args: argparse.Namespace) -> int:
    src_backend, src_creds = _backend_from_args(args, "src")
    dst_backend, dst_creds = _backend_from_args(args, "dst")
    pool_size = max(32, int(args.workers))
    src_s3 = ab.make_s3_client(src_backend, src_creds, max_pool_connections=pool_size)
    dst_s3 = ab.make_s3_client(dst_backend, dst_creds, max_pool_connections=pool_size)
    src_inv = list_inventory(src_s3, src_backend.bucket, args.prefix)
    dst_inv = list_inventory(dst_s3, dst_backend.bucket, args.prefix)
    report = compare_inventories(src_inv, dst_inv)
    todo = [*report.missing_in_dst, *(k for k, _, _ in report.size_mismatches)]
    if args.dry_run or not todo:
        print(
            json.dumps(
                {
                    "dry_run": args.dry_run,
                    "todo_count": len(todo),
                    "parity": report.to_dict(),
                },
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


def _cloudflare_api_creds(creds_path: Path | None) -> tuple[str, str]:
    env_map: dict[str, str] = dict(os.environ)
    if creds_path is not None:
        if not creds_path.is_file():
            raise FileNotFoundError(f"credentials file not found: {creds_path}")
        text = creds_path.read_text(encoding="utf-8")
        if text.lstrip().startswith("{"):
            parsed = json.loads(text)
            for k, v in parsed.items():
                if isinstance(v, str) and v:
                    env_map[str(k)] = v
        else:
            for k, v in ab.parse_env_file(creds_path).items():
                if v:
                    env_map[k] = v
    account_id = env_map.get("CLOUDFLARE_ACCOUNT_ID", "").strip()
    api_token = env_map.get("CLOUDFLARE_API_TOKEN", "").strip()
    if not account_id or not api_token:
        raise ValueError(
            "slurper requires CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN "
            "(via --dst-credentials or environment)"
        )
    return account_id, api_token


def cmd_slurper(args: argparse.Namespace) -> int:
    account_id, api_token = _cloudflare_api_creds(args.dst_credentials)
    if args.action == "status":
        if not args.job_id:
            raise ValueError("--job-id is required for --action status")
        res = _slurper_request(
            account_id, api_token, "GET", f"slurper/jobs/{args.job_id}/progress"
        )
        print(json.dumps(res, indent=2))
        status = str((res.get("result") or {}).get("status", "")).lower()
        return 1 if status in ("aborted", "error", "failed") else 0
    src_backend, src_creds = _backend_from_args(args, "src")
    dst_backend, dst_creds = _backend_from_args(args, "dst")
    source_spec = {
        "vendor": "r2" if src_backend.name == "r2" else "s3",
        "bucket": src_backend.bucket,
        "endpoint": slurper_source_endpoint(src_backend),
        "region": src_backend.region,
        "secret": {
            "accessKeyId": src_creds.access_key_id,
            "secretAccessKey": src_creds.secret_access_key,
        },
    }
    if getattr(args, "precheck", False):
        pre = _slurper_request(
            account_id,
            api_token,
            "PUT",
            "slurper/source/connectivity-precheck",
            source_spec,
        )
        conn = str((pre.get("result") or {}).get("connectivityStatus", "")).lower()
        if conn != "success":
            print(json.dumps(pre, indent=2))
            return 1
    payload = {
        "overwrite": bool(args.overwrite),
        "source": source_spec,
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
    job_id = (res.get("result") or {}).get("id")
    if getattr(args, "wait", False) and isinstance(job_id, str) and job_id:
        while True:
            prog = _slurper_request(
                account_id, api_token, "GET", f"slurper/jobs/{job_id}/progress"
            )
            status = str((prog.get("result") or {}).get("status", "")).lower()
            if status in ("completed", "aborted", "error", "failed"):
                print(json.dumps(prog, indent=2))
                return 0 if status == "completed" else 1
            time.sleep(10)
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

    p_verify = sub.add_parser(
        "verify", help="verify key+size parity across two buckets"
    )
    _add_backend_args(p_verify, "src")
    _add_backend_args(p_verify, "dst")
    p_verify.add_argument("--prefix", default="")
    p_verify.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help="also fetch and SHA-256-verify representative public objects from this manifest",
    )

    p_sync = sub.add_parser(
        "sync", help="copy missing or mismatched objects src -> dst"
    )
    _add_backend_args(p_sync, "src")
    _add_backend_args(p_sync, "dst")
    p_sync.add_argument("--prefix", default="")
    p_sync.add_argument("--workers", type=int, default=8)
    p_sync.add_argument("--dry-run", action="store_true")

    p_slurper = sub.add_parser(
        "slurper", help="start or poll a Cloudflare R2 Super Slurper job"
    )
    p_slurper.add_argument("--action", choices=("start", "status"), required=True)
    p_slurper.add_argument("--job-id", default=None)
    p_slurper.add_argument("--overwrite", action="store_true")
    p_slurper.add_argument("--precheck", action="store_true")
    p_slurper.add_argument("--wait", action="store_true")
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
    p_slurper.add_argument("--dst-credentials", type=Path, default=None)

    p_mirrors = sub.add_parser(
        "set-mirrors",
        help="update top-level mirrors[] and bump serial on manifest.json",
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
