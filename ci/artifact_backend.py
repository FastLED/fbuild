"""Shared S3-compatible artifact storage backend configuration (FastLED/fbuild#2239).

Centralizes endpoint, region, public base URL, ACL policy, Cache-Control, and
credential loading for every fbuild publisher, mirror, and sync tool so adopting
a new artifact backend (Cloudflare R2, DigitalOcean Spaces, Backblaze B2, AWS S3)
never requires editing five scripts or tripping provider-specific S3 quirks:

- **Cloudflare R2** uses bucket-level public access (``r2.dev`` or a custom
  domain) and rejects per-object ``PutObjectAcl`` / ``ACL="public-read"`` with
  ``501 NotImplemented``; ``ArtifactBackend.acl`` is therefore ``None`` for R2
  and ``"public-read"`` for DigitalOcean Spaces.
- **botocore >= 1.36** defaults to streaming CRC32 checksums that stall or fail
  against R2 unless ``request_checksum_calculation="when_required"`` and
  ``response_checksum_validation="when_required"`` are set.
- **Immutable artifacts** (write-once, read-many) receive
  ``Cache-Control: public, max-age=31536000, immutable`` by default so CDN edges
  serve repeat builds with zero origin churn.
"""

from __future__ import annotations

import hashlib
import json
import os
import urllib.request
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

IMMUTABLE_CACHE_CONTROL = "public, max-age=31536000, immutable"
MUTABLE_CACHE_CONTROL = "public, max-age=60, stale-while-revalidate=300"

DO_SPACES_REGION = "sfo3"
DO_SPACES_ENDPOINT = f"https://{DO_SPACES_REGION}.digitaloceanspaces.com"
DO_SPACES_PUBLIC_BASE = "https://fbuild.sfo3.digitaloceanspaces.com"

R2_PUBLIC_BASE = "https://pub-7c5c27ede6434441a4ba3cd065938e8c.r2.dev"
DEFAULT_BUCKET = "fbuild"

# Ordered mirrors written into `site/mirror/manifest.json` (Decision 5).
DEFAULT_INDEX_MIRRORS: tuple[dict[str, Any], ...] = (
    {"id": "r2", "base_url": R2_PUBLIC_BASE, "weight": 100},
    {"id": "do-sfo3", "base_url": DO_SPACES_PUBLIC_BASE, "weight": 50},
)

_UNSET = object()


@dataclass(frozen=True)
class Credentials:
    """S3-compatible access key pair. Never log or serialize secret_access_key."""

    access_key_id: str
    secret_access_key: str


@dataclass(frozen=True)
class ArtifactBackend:
    """One S3-compatible artifact storage backend."""

    name: str
    bucket: str
    region: str
    endpoint_url: str
    public_base: str
    acl: str | None = None
    cache_control: str | None = IMMUTABLE_CACHE_CONTROL

    def object_url(self, key: str) -> str:
        clean = key.lstrip("/")
        return f"{self.public_base.rstrip('/')}/{clean}"


def parse_env_file(path: Path) -> dict[str, str]:
    """Parse simple ``KEY=VALUE`` lines from a local ``.env`` file."""
    values: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        if line.startswith("export "):
            line = line[len("export ") :].strip()
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
            value = value[1:-1]
        if key:
            values[key] = value
    return values


def _cloudflare_token_id(api_token: str) -> str:
    """Resolve the token UUID for a Cloudflare API token via /user/tokens/verify."""
    req = urllib.request.Request(
        "https://api.cloudflare.com/client/v4/user/tokens/verify",
        headers={"Authorization": f"Bearer {api_token}"},
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        payload = json.loads(resp.read().decode("utf-8"))
    token_id = (payload.get("result") or {}).get("id")
    if not isinstance(token_id, str) or not token_id:
        raise ValueError("Cloudflare /user/tokens/verify did not return a token id")
    return token_id


def cloudflare_token_to_s3_credentials(
    api_token: str, token_id: str | None = None
) -> Credentials:
    """Derive R2 S3 credentials from a Cloudflare API token.

    Cloudflare R2 S3 tokens use ``accessKeyId = token_id`` and
    ``secretAccessKey = sha256(token_value)``.
    """
    resolved_id = token_id or _cloudflare_token_id(api_token)
    secret = hashlib.sha256(api_token.encode("utf-8")).hexdigest()
    return Credentials(access_key_id=resolved_id, secret_access_key=secret)


def _creds_from_mapping(data: Mapping[str, Any]) -> Credentials | None:
    pairs = (
        ("access_key", "secret_key"),
        ("access_key_id", "secret_access_key"),
        ("accessKeyId", "secretAccessKey"),
        ("R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY"),
        ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"),
    )
    for ak_field, sk_field in pairs:
        ak = data.get(ak_field)
        sk = data.get(sk_field)
        if isinstance(ak, str) and ak and isinstance(sk, str) and sk:
            return Credentials(access_key_id=ak, secret_access_key=sk)
    cf_token = data.get("CLOUDFLARE_API_TOKEN")
    if isinstance(cf_token, str) and cf_token:
        token_id = data.get("CLOUDFLARE_TOKEN_ID")
        return cloudflare_token_to_s3_credentials(
            cf_token, token_id if isinstance(token_id, str) and token_id else None
        )
    return None


def load_credentials(
    credentials_path: Path | None = None,
    env: Mapping[str, str] | None = None,
) -> Credentials:
    """Load S3 credentials from a JSON file, a ``.env`` file, or ``env``."""
    env_map: Mapping[str, str] = os.environ if env is None else env
    if credentials_path is not None:
        text = credentials_path.read_text(encoding="utf-8")
        parsed: Mapping[str, Any]
        if text.lstrip().startswith("{"):
            parsed = json.loads(text)
        else:
            parsed = parse_env_file(credentials_path)
        creds = _creds_from_mapping(parsed)
        if creds is not None:
            return creds
        raise ValueError(
            f"{credentials_path}: no recognized access/secret key fields found"
        )
    creds = _creds_from_mapping(env_map)
    if creds is not None:
        return creds
    raise ValueError(
        "no S3 credentials found; pass --credentials or set "
        "R2_ACCESS_KEY_ID/R2_SECRET_ACCESS_KEY or AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY"
    )


def resolve_backend(
    name: str | None = None,
    *,
    bucket: str | None = None,
    region: str | None = None,
    endpoint_url: str | None = None,
    public_base: str | None = None,
    acl: str | None | object = _UNSET,
    cache_control: str | None | object = _UNSET,
    env: Mapping[str, str] | None = None,
    credentials_path: Path | None = None,
) -> ArtifactBackend:
    """Resolve an :class:`ArtifactBackend` from explicit args, env, and presets."""
    env_map: dict[str, str] = dict(os.environ if env is None else env)
    if credentials_path is not None and credentials_path.is_file():
        text = credentials_path.read_text(encoding="utf-8")
        if not text.lstrip().startswith("{"):
            for k, v in parse_env_file(credentials_path).items():
                env_map.setdefault(k, v)

    backend_name = (
        name or env_map.get("FBUILD_ARTIFACT_BACKEND") or "do-spaces"
    ).strip().lower()

    if backend_name in ("r2", "cloudflare-r2", "cloudflare"):
        resolved_bucket = bucket or env_map.get("FBUILD_MIRROR_BUCKET") or DEFAULT_BUCKET
        resolved_region = region or env_map.get("FBUILD_MIRROR_REGION") or "auto"
        account_id = env_map.get("CLOUDFLARE_ACCOUNT_ID", "").strip()
        default_endpoint = (
            env_map.get("R2_ENDPOINT", "").strip()
            or (f"https://{account_id}.r2.cloudflarestorage.com" if account_id else "")
        )
        resolved_endpoint = (
            endpoint_url
            or env_map.get("FBUILD_MIRROR_ENDPOINT")
            or default_endpoint
        )
        if not resolved_endpoint:
            raise ValueError(
                "R2 backend requires --endpoint, FBUILD_MIRROR_ENDPOINT, R2_ENDPOINT, "
                "or CLOUDFLARE_ACCOUNT_ID"
            )
        resolved_public = (
            public_base
            or env_map.get("FBUILD_MIRROR_PUBLIC_BASE")
            or env_map.get("R2_PUBLIC_BASE")
            or R2_PUBLIC_BASE
        ).rstrip("/")
        default_acl: str | None = None
        canonical_name = "r2"
    elif backend_name in ("do-spaces", "spaces", "digitalocean"):
        resolved_bucket = bucket or env_map.get("FBUILD_MIRROR_BUCKET") or DEFAULT_BUCKET
        resolved_region = (
            region or env_map.get("FBUILD_MIRROR_REGION") or DO_SPACES_REGION
        )
        resolved_endpoint = (
            endpoint_url
            or env_map.get("FBUILD_MIRROR_ENDPOINT")
            or f"https://{resolved_region}.digitaloceanspaces.com"
        )
        resolved_public = (
            public_base
            or env_map.get("FBUILD_MIRROR_PUBLIC_BASE")
            or f"https://{resolved_bucket}.{resolved_region}.digitaloceanspaces.com"
        ).rstrip("/")
        default_acl = "public-read"
        canonical_name = "do-spaces"
    else:
        resolved_bucket = bucket or env_map.get("FBUILD_MIRROR_BUCKET") or DEFAULT_BUCKET
        resolved_region = region or env_map.get("FBUILD_MIRROR_REGION") or "us-east-1"
        resolved_endpoint = endpoint_url or env_map.get("FBUILD_MIRROR_ENDPOINT") or ""
        if not resolved_endpoint:
            raise ValueError(
                f"custom backend {backend_name!r} requires --endpoint or FBUILD_MIRROR_ENDPOINT"
            )
        resolved_public = (
            public_base
            or env_map.get("FBUILD_MIRROR_PUBLIC_BASE")
            or f"{resolved_endpoint.rstrip('/')}/{resolved_bucket}"
        ).rstrip("/")
        default_acl = None
        canonical_name = backend_name

    resolved_acl: str | None = default_acl if acl is _UNSET else (acl if isinstance(acl, str) else None)
    resolved_cc: str | None = (
        IMMUTABLE_CACHE_CONTROL
        if cache_control is _UNSET
        else (cache_control if isinstance(cache_control, str) else None)
    )
    return ArtifactBackend(
        name=canonical_name,
        bucket=resolved_bucket,
        region=resolved_region,
        endpoint_url=resolved_endpoint.rstrip("/"),
        public_base=resolved_public,
        acl=resolved_acl,
        cache_control=resolved_cc,
    )


def build_upload_extra_args(
    backend: ArtifactBackend,
    *,
    content_type: str | None = None,
    metadata: dict[str, str] | None = None,
    cache_control: str | None | object = _UNSET,
) -> dict[str, Any]:
    """Build boto3 ``ExtraArgs`` compatible with both R2 and Spaces."""
    extra: dict[str, Any] = {}
    if backend.acl:
        extra["ACL"] = backend.acl
    cc = backend.cache_control if cache_control is _UNSET else cache_control
    if isinstance(cc, str) and cc:
        extra["CacheControl"] = cc
    if content_type:
        extra["ContentType"] = content_type
    if metadata:
        extra["Metadata"] = metadata
    return extra


def make_s3_client(
    backend: ArtifactBackend,
    credentials: Credentials,
    *,
    max_pool_connections: int = 32,
) -> Any:
    """Create a boto3 S3 client configured for R2 and S3-compatible providers."""
    import boto3  # type: ignore[import-not-found]
    from botocore.config import Config  # type: ignore[import-not-found]

    config_kwargs: dict[str, Any] = {
        "signature_version": "s3v4",
        "retries": {"max_attempts": 5, "mode": "standard"},
        "max_pool_connections": max_pool_connections,
    }
    try:
        cfg = Config(
            **config_kwargs,
            request_checksum_calculation="when_required",
            response_checksum_validation="when_required",
        )
    except TypeError:
        cfg = Config(**config_kwargs)

    return boto3.client(
        "s3",
        region_name=backend.region,
        endpoint_url=backend.endpoint_url,
        aws_access_key_id=credentials.access_key_id,
        aws_secret_access_key=credentials.secret_access_key,
        config=cfg,
    )


def upload_file(
    s3: Any,
    backend: ArtifactBackend,
    local_path: Path,
    key: str,
    *,
    content_type: str | None = None,
    metadata: dict[str, str] | None = None,
    cache_control: str | None | object = _UNSET,
    verify_size: bool = False,
) -> None:
    """Upload ``local_path`` to ``backend`` without sending unsupported ACLs."""
    extra = build_upload_extra_args(
        backend,
        content_type=content_type,
        metadata=metadata,
        cache_control=cache_control,
    )
    if extra:
        s3.upload_file(str(local_path), backend.bucket, key, ExtraArgs=extra)
    else:
        s3.upload_file(str(local_path), backend.bucket, key)
    if verify_size:
        head = s3.head_object(Bucket=backend.bucket, Key=key)
        size = head["ContentLength"] if isinstance(head, dict) else head.content_length
        expected = local_path.stat().st_size
        if size != expected:
            raise ValueError(f"{key}: uploaded {size} bytes, expected {expected}")
