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
import re
import urllib.error
import urllib.request
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import quote, urlsplit

IMMUTABLE_CACHE_CONTROL = "public, max-age=31536000, immutable"
MUTABLE_CACHE_CONTROL = "public, max-age=60, stale-while-revalidate=300"
NO_STORE_CACHE_CONTROL = "no-store"

USER_AGENT = "fbuild-artifact-backend/1"

# Must stay in exact parity with `crates/fbuild-packages-fetch/src/downloader_mirror_manifest.rs`.
ALLOWED_MIRROR_EXACT_HOSTS: frozenset[str] = frozenset(
    {
        "artifacts.fbuild.dev",
        "fastled.github.io",
        "fbuild.zachvorhies.com",
        "github.com",
        "objects.githubusercontent.com",
        "raw.githubusercontent.com",
    }
)
ALLOWED_MIRROR_HOST_SUFFIXES: tuple[str, ...] = (
    ".r2.dev",
    ".r2.cloudflarestorage.com",
    ".digitaloceanspaces.com",
    ".backblazeb2.com",
    ".s3.amazonaws.com",
)

_TOKEN_ID_CACHE: dict[str, str] = {}

DO_SPACES_REGION = "sfo3"
DO_SPACES_ENDPOINT = f"https://{DO_SPACES_REGION}.digitaloceanspaces.com"
DO_SPACES_PUBLIC_BASE = "https://fbuild.sfo3.digitaloceanspaces.com"

# Production custom domain on the R2 `fbuild` bucket (FastLED/fbuild#2262).
# The bucket's public `r2.dev` endpoint is disabled.
R2_PUBLIC_BASE = "https://fbuild.zachvorhies.com"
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
        return f"{self.public_base.rstrip('/')}/{quote(clean, safe='/-_.~')}"


def cache_control_for_key(key: str, default_cc: str | None) -> str | None:
    """Choose Cache-Control by key prefix so mutable state is never immutable."""
    clean = key.lstrip("/")
    if clean.startswith("_state/"):
        return NO_STORE_CACHE_CONTROL
    if clean.startswith("meta/") or clean == "manifest.json":
        return MUTABLE_CACHE_CONTROL
    return default_cc


def next_manifest_serial(prev: Any) -> int:
    """Monotonically increment manifest serial (initializing to 1 when absent)."""
    if isinstance(prev, int) and not isinstance(prev, bool) and prev >= 0:
        return prev + 1
    return 1


def is_allowlisted_mirror_host(host: str) -> bool:
    """True when ``host`` matches the Rust client's compiled-in allowlist."""
    lower = host.lower()
    if lower in ALLOWED_MIRROR_EXACT_HOSTS:
        return True
    return any(
        lower.endswith(suffix) and len(lower) > len(suffix)
        for suffix in ALLOWED_MIRROR_HOST_SUFFIXES
    )


def canonicalize_mirror_base(base_url: str) -> str:
    """Validate and canonicalize a ``mirrors[]`` ``base_url`` matching Rust."""
    raw = base_url.strip()
    if (
        "\\" in raw
        or any(ch.isspace() or ord(ch) < 32 for ch in raw)
        or not raw.startswith("https://")
    ):
        raise ValueError(f"mirror base_url {base_url!r} must be a clean https:// URL")
    rest = raw[len("https://") :]
    if not rest or rest.startswith("/"):
        raise ValueError(f"mirror base_url {base_url!r} is missing a hostname")
    parsed = urlsplit(raw)
    if (
        parsed.username is not None
        or parsed.password is not None
        or parsed.query
        or parsed.fragment
    ):
        raise ValueError(
            f"mirror base_url {base_url!r} must not include credentials, query, or fragment"
        )
    if parsed.port is not None and parsed.port != 443:
        raise ValueError(
            f"mirror base_url {base_url!r} uses disallowed port {parsed.port}"
        )
    host = (parsed.hostname or "").lower()
    if not host or not is_allowlisted_mirror_host(host):
        raise ValueError(
            f"mirror host {host!r} is not on the fbuild Rust client allowlist"
        )
    path_segs = [s for s in parsed.path.split("/") if s]
    if any(s in (".", "..") for s in path_segs):
        raise ValueError(f"mirror base_url {base_url!r} contains dot path segments")
    path = "/" + "/".join(path_segs) if path_segs else ""
    return f"https://{host}{path}"


def parse_mirror_spec(spec: str) -> dict[str, Any]:
    """Parse ``id=https://base[@weight]`` and validate against Rust allowlist."""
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
    canonical = canonicalize_mirror_base(base)
    return {"id": mirror_id, "base_url": canonical, "weight": weight}


# The Rust reader parses `weight` as `u32`; publish only that range (#2263).
MAX_MIRROR_WEIGHT = 2**32 - 1


def validate_mirrors(mirrors: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Validate and canonicalize a non-empty list of ``mirrors[]`` entries."""
    if not mirrors:
        raise ValueError("mirrors list must not be empty")
    seen_ids: set[str] = set()
    seen_urls: set[str] = set()
    out: list[dict[str, Any]] = []
    for entry in mirrors:
        mirror_id = str(entry.get("id") or "").strip()
        if not mirror_id:
            raise ValueError(f"mirror entry {entry!r} has an empty id")
        if mirror_id in seen_ids:
            raise ValueError(f"duplicate mirror id {mirror_id!r}")
        canonical = canonicalize_mirror_base(str(entry.get("base_url") or ""))
        if canonical in seen_urls:
            raise ValueError(f"duplicate mirror base_url {canonical!r}")
        weight = entry.get("weight", 100)
        if (
            isinstance(weight, bool)
            or not isinstance(weight, int)
            or not 0 <= weight <= MAX_MIRROR_WEIGHT
        ):
            raise ValueError(f"mirror {mirror_id!r} has invalid weight {weight!r}")
        seen_ids.add(mirror_id)
        seen_urls.add(canonical)
        out.append({"id": mirror_id, "base_url": canonical, "weight": weight})
    return out


def _strip_env_value(raw_value: str) -> str:
    value = raw_value.strip()
    if not value:
        return ""
    if value[0] in ("'", '"'):
        quote_ch = value[0]
        end = value.find(quote_ch, 1)
        if end != -1:
            return value[1:end]
    # Unquoted: strip trailing inline comment (` # ...`).
    return re.split(r"\s+#", value, maxsplit=1)[0].strip()


def parse_env_file(path: Path) -> dict[str, str]:
    """Parse ``KEY=VALUE`` lines from a local ``.env`` file (handles ``export`` and inline comments)."""
    values: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = re.sub(r"^export\s+", "", raw.strip())
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, raw_value = line.split("=", 1)
        key = key.strip()
        if key and not key.startswith("#"):
            values[key] = _strip_env_value(raw_value)
    return values


def _cloudflare_token_id(api_token: str) -> str:
    """Resolve the token UUID for a Cloudflare API token via /user/tokens/verify."""
    cache_key = hashlib.sha256(api_token.encode("utf-8")).hexdigest()
    cached = _TOKEN_ID_CACHE.get(cache_key)
    if cached:
        return cached
    req = urllib.request.Request(
        "https://api.cloudflare.com/client/v4/user/tokens/verify",
        headers={
            "Authorization": f"Bearer {api_token}",
            "User-Agent": USER_AGENT,
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raise ValueError(
            f"Cloudflare /user/tokens/verify failed (HTTP {exc.code}); "
            "set CLOUDFLARE_TOKEN_ID or R2_ACCESS_KEY_ID/R2_SECRET_ACCESS_KEY directly"
        ) from exc
    if payload.get("success") is not True:
        raise ValueError("Cloudflare /user/tokens/verify returned success=false")
    result = payload.get("result") or {}
    status = result.get("status")
    if isinstance(status, str) and status.lower() != "active":
        raise ValueError(f"Cloudflare API token is not active (status={status!r})")
    token_id = result.get("id")
    if not isinstance(token_id, str) or not token_id:
        raise ValueError("Cloudflare /user/tokens/verify did not return a token id")
    _TOKEN_ID_CACHE[cache_key] = token_id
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


_R2_PAIR = ("R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY")
_AWS_PAIR = ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY")


def _creds_from_mapping(
    data: Mapping[str, Any],
    *,
    allow_cloudflare_token: bool = True,
    prefer_aws: bool = False,
) -> Credentials | None:
    # Provider-specific pairs are ordered by the requested backend so an
    # environment holding both R2_* and AWS_* (Spaces) keys hands each
    # endpoint its own pair (#2263).
    provider_pairs = (_AWS_PAIR, _R2_PAIR) if prefer_aws else (_R2_PAIR, _AWS_PAIR)
    pairs = (
        ("access_key", "secret_key"),
        ("access_key_id", "secret_access_key"),
        ("accessKeyId", "secretAccessKey"),
        *provider_pairs,
    )
    for ak_field, sk_field in pairs:
        ak = data.get(ak_field)
        sk = data.get(sk_field)
        if isinstance(ak, str) and ak and isinstance(sk, str) and sk:
            return Credentials(access_key_id=ak, secret_access_key=sk)
    if allow_cloudflare_token:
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
    *,
    backend_name: str | None = None,
) -> Credentials:
    """Load S3 credentials from a JSON file, a ``.env`` file, or ``env``."""
    env_map: Mapping[str, str] = os.environ if env is None else env
    allow_cf = backend_name is None or backend_name.strip().lower() in (
        "r2",
        "cloudflare-r2",
        "cloudflare",
    )
    prefer_aws = not allow_cf
    if credentials_path is not None:
        text = credentials_path.read_text(encoding="utf-8")
        parsed: Mapping[str, Any]
        if text.lstrip().startswith("{"):
            parsed = json.loads(text)
        else:
            parsed = parse_env_file(credentials_path)
        creds = _creds_from_mapping(
            parsed, allow_cloudflare_token=allow_cf, prefer_aws=prefer_aws
        )
        if creds is not None:
            return creds
        raise ValueError(
            f"{credentials_path}: no recognized access/secret key fields found"
        )
    creds = _creds_from_mapping(
        env_map, allow_cloudflare_token=allow_cf, prefer_aws=prefer_aws
    )
    if creds is not None:
        return creds
    raise ValueError(
        "no S3 credentials found; pass --credentials or set "
        "R2_ACCESS_KEY_ID/R2_SECRET_ACCESS_KEY or AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY"
    )


def _merge_backend_env(
    env: Mapping[str, str] | None, credentials_path: Path | None
) -> dict[str, str]:
    env_map: dict[str, str] = dict(os.environ if env is None else env)
    if credentials_path is None:
        return env_map
    if not credentials_path.is_file():
        raise FileNotFoundError(f"credentials file not found: {credentials_path}")
    text = credentials_path.read_text(encoding="utf-8")
    if not text.lstrip().startswith("{"):
        for k, v in parse_env_file(credentials_path).items():
            if v:
                env_map[k] = v
    return env_map


def _resolve_r2_fields(
    env_map: Mapping[str, str],
    bucket: str | None,
    region: str | None,
    endpoint_url: str | None,
    public_base: str | None,
) -> tuple[str, str, str, str, str | None, str]:
    resolved_bucket = (
        bucket
        or env_map.get("R2_BUCKET")
        or env_map.get("FBUILD_MIRROR_BUCKET")
        or DEFAULT_BUCKET
    )
    env_region = env_map.get("FBUILD_MIRROR_REGION", "").strip()
    if env_region == DO_SPACES_REGION:
        env_region = ""
    resolved_region = region or env_map.get("R2_REGION") or env_region or "auto"
    account_id = env_map.get("CLOUDFLARE_ACCOUNT_ID", "").strip()
    default_endpoint = env_map.get("R2_ENDPOINT", "").strip() or (
        f"https://{account_id}.r2.cloudflarestorage.com" if account_id else ""
    )
    resolved_endpoint = (
        endpoint_url or env_map.get("FBUILD_MIRROR_ENDPOINT") or default_endpoint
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
    return (
        "r2",
        resolved_bucket,
        resolved_region,
        resolved_endpoint,
        None,
        resolved_public,
    )


def _resolve_preset_fields(
    backend_name: str,
    env_map: Mapping[str, str],
    bucket: str | None,
    region: str | None,
    endpoint_url: str | None,
    public_base: str | None,
) -> tuple[str, str, str, str, str | None, str]:
    if backend_name in ("r2", "cloudflare-r2", "cloudflare"):
        return _resolve_r2_fields(env_map, bucket, region, endpoint_url, public_base)
    if backend_name in ("do-spaces", "spaces", "digitalocean"):
        resolved_bucket = (
            bucket or env_map.get("FBUILD_MIRROR_BUCKET") or DEFAULT_BUCKET
        )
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
        return (
            "do-spaces",
            resolved_bucket,
            resolved_region,
            resolved_endpoint,
            "public-read",
            resolved_public,
        )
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
    return (
        backend_name,
        resolved_bucket,
        resolved_region,
        resolved_endpoint,
        None,
        resolved_public,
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
    """Resolve an :class:`ArtifactBackend` from explicit args, creds file, env, and presets."""
    env_map = _merge_backend_env(env, credentials_path)
    backend_name = (
        (name or env_map.get("FBUILD_ARTIFACT_BACKEND") or "r2").strip().lower()
    )
    (
        canonical_name,
        resolved_bucket,
        resolved_region,
        resolved_endpoint,
        default_acl,
        resolved_public,
    ) = _resolve_preset_fields(
        backend_name, env_map, bucket, region, endpoint_url, public_base
    )
    if env_map.get("FBUILD_MIRROR_NO_ACL", "").strip().lower() in ("1", "true", "yes"):
        default_acl = None
    resolved_acl: str | None = (
        default_acl if acl is _UNSET else (acl if isinstance(acl, str) else None)
    )
    env_cc = env_map.get("FBUILD_MIRROR_CACHE_CONTROL")
    default_cc: str | None = (
        env_cc.strip() if env_cc is not None else IMMUTABLE_CACHE_CONTROL
    ) or None
    resolved_cc: str | None = (
        default_cc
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
    import boto3
    from botocore.config import Config

    config_kwargs: dict[str, Any] = {
        "signature_version": "s3v4",
        "retries": {"max_attempts": 5, "mode": "standard"},
        "max_pool_connections": max_pool_connections,
    }
    if backend.name == "r2":
        config_kwargs["s3"] = {"addressing_style": "path"}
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
    effective_cc: str | None | object = (
        cache_control_for_key(key, backend.cache_control)
        if cache_control is _UNSET
        else cache_control
    )
    extra = build_upload_extra_args(
        backend,
        content_type=content_type,
        metadata=metadata,
        cache_control=effective_cc,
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
