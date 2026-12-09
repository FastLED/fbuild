# /// script
# requires-python = ">=3.11"
# dependencies = ["boto3>=1.34", "zstandard>=0.23"]
# ///
"""Publish one ESP libs version as per-chip slices plus a shard component.

The hot path is `fbuild`'s: it resolves a vendor archive URL from the platform
manifest, looks that exact URL up in the `@esp-libs` shard, and downloads the
chip slice when the entry carries one. This script performs the server side of
that contract for one version, so covering another platform release is a
command rather than a hand edit.

    uv run --script ci/publish_esp_slices.py \
        --source /path/esp32-core-3.3.11-libs.tar.xz \
        --vendor-url https://github.com/espressif/arduino-esp32/releases/download/3.3.11/esp32-core-3.3.11-libs.tar.xz \
        --shard site/mirror/shards/esp-libs.json \
        --index site/mirror/manifest.json \
        --backend do-spaces \
        --credentials ~/.config/do-spaces/credentials.json

`--source` may be a local archive or an https URL. Objects land under
`v1/espressif/esp32-arduino-libs/release/<version>/<chip>/` with the whole
bundle mirrored under `whole/`, all `public-read` so clients need no auth.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

try:
    from ci import artifact_backend as ab
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import artifact_backend as ab

SCHEMA = "https://zackees.github.io/manifest.json/v1/manifest.schema.json"
BUCKET = ab.DEFAULT_BUCKET
KEY_ROOT = "v1/espressif/esp32-arduino-libs/release"
NAME = "framework-arduinoespressif32-libs"
SHARD_TOOL = "fbuild-download-mirror/esp-libs"
INDEX_OWNER = "@esp-libs"
USER_AGENT = "fbuild-publish-esp-slices/1"

# Explicit allowlist of ESP32 SDK chip targets supported by fbuild; prevents
# stray upstream directories (e.g. esp32s31) from bloating buckets/shards.
KNOWN_ESP32_CHIPS: frozenset[str] = frozenset(
    {
        "esp32",
        "esp32c2",
        "esp32c3",
        "esp32c5",
        "esp32c6",
        "esp32c61",
        "esp32h2",
        "esp32p4",
        "esp32s2",
        "esp32s3",
    }
)


def digest(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def version_of(vendor_url: str) -> str:
    """Derive a stable version token from the vendor filename."""
    name = vendor_url.rsplit("/", 1)[-1]
    # tar.xz: esp32-core-3.3.12-libs.tar.xz -> core-3.3.12
    match = re.match(r"esp32-(core-.+|[\d.]+)-libs\.tar\.xz$", name)
    if match:
        return match.group(1)
    # lib-builder ZIP: esp32-arduino-libs-idf-release_v5.3-083aad99-v2.zip -> 5.3
    match = re.match(
        r"esp32-arduino-libs-idf-release_v?([\d.]+)-[0-9a-f]+(?:-v\d+)?\.zip$", name
    )
    if match:
        return match.group(1)
    # arduino-esp32 ZIP: esp32-arduino-libs-3.0.4.zip -> 3.0.4
    match = re.match(r"esp32-arduino-libs-([\d.]+)\.zip$", name)
    if match:
        return match.group(1)
    raise ValueError(f"cannot derive a version from {name}")


def slice_archive(source: Path, version: str, out_dir: Path) -> dict:
    """Run the slicer as a subprocess so its PEP 723 deps stay independent."""
    script = Path(__file__).with_name("slice_esp_libs.py")
    result = subprocess.run(
        [
            sys.executable,
            str(script),
            str(source),
            "--version",
            version,
            "--out-dir",
            str(out_dir),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(result.stdout)


def slice_object_key(version: str, record: dict[str, Any]) -> str:
    """Content-addressed slice key so 1-year immutable CDN caching stays safe on republish."""
    chip = str(record["chip"])
    sha_prefix = str(record["sha256"])[:16]
    name = str(record["name"])
    if sha_prefix and sha_prefix not in name:
        if name.endswith(".tar.zst"):
            name = f"{name[: -len('.tar.zst')]}.{sha_prefix}.tar.zst"
        else:
            name = f"{name}.{sha_prefix}"
    return f"{KEY_ROOT}/{version}/{chip}/{name}"


def validate_slice_records(
    records: list[dict[str, Any]], *, allow_unknown_chips: bool = False
) -> list[dict[str, Any]]:
    """Reject unknown/malformed chip directories unless explicitly opted in."""
    if not records:
        raise ValueError("refusing to publish zero slices")
    out: list[dict[str, Any]] = []
    for rec in records:
        chip = str(rec.get("chip") or "")
        if not re.fullmatch(r"esp32[a-z0-9_]*", chip):
            raise ValueError(f"invalid chip name {chip!r}")
        if not allow_unknown_chips and chip not in KNOWN_ESP32_CHIPS:
            raise ValueError(
                f"unrecognized chip {chip!r} (known: {sorted(KNOWN_ESP32_CHIPS)}); "
                "pass --allow-unknown-chips to publish new targets"
            )
        out.append(rec)
    return out


def downloaded(source: str, scratch: Path) -> Path:
    if not source.startswith(("https://", "http://")):
        return Path(source)
    clean_name = Path(urlsplit(source).path).name or "archive.bin"
    target = scratch / clean_name
    req = urllib.request.Request(source, headers={"User-Agent": USER_AGENT})
    with (
        urllib.request.urlopen(req, timeout=600) as response,
        target.open("wb") as handle,
    ):
        while chunk := response.read(1 << 20):
            handle.write(chunk)
    return target


def upload(
    s3: Any,
    path: Path,
    key: str,
    backend: ab.ArtifactBackend | None = None,
) -> None:
    resolved = backend or ab.resolve_backend(None, bucket=BUCKET)
    ab.upload_file(s3, resolved, path, key, verify_size=True)


def publish(
    source: str,
    vendor_url: str,
    shard_path: Path,
    index_path: Path,
    credentials: Path | None,
    slices_dir: Path | None = None,
    backend: ab.ArtifactBackend | None = None,
    *,
    s3_client: Any = None,
    allow_unknown_chips: bool = False,
) -> dict:
    version = version_of(vendor_url)
    if not version:
        raise ValueError(f"cannot derive a version from {vendor_url}")
    # Validate the Index before touching the bucket or writing the shard.
    index = json.loads(index_path.read_text(encoding="utf-8"))
    if index.get("kind") != "Index":
        raise ValueError(f"{index_path} is not an Index document")
    resolved = backend or ab.resolve_backend(
        None,
        bucket=BUCKET,
        credentials_path=credentials,
    )
    s3 = s3_client or ab.make_s3_client(
        resolved,
        ab.load_credentials(credentials, backend_name=resolved.name),
    )
    public_base = resolved.public_base.rstrip("/")
    # Preserve the vendor file's suffix so the mirrored whole bundle is not
    # mislabelled (ZIP releases are not tar.xz).
    vendor_path = urlsplit(vendor_url).path
    suffix = Path(vendor_path).suffix
    if vendor_path.endswith(".tar.xz"):
        suffix = ".tar.xz"
    # Mirror the whole bundle in both paths: the published contract requires
    # the bucket copy first so whole-bundle fallback never hits the vendor.
    with tempfile.TemporaryDirectory(prefix="esp-publish-") as tmp:
        scratch = Path(tmp)
        if slices_dir is not None:
            # Reuse slices produced by an earlier `slice_esp_libs.py` run.
            sliced = json.loads(
                (slices_dir / "slices.json").read_text(encoding="utf-8")
            )
            records = validate_slice_records(
                sliced["slices"], allow_unknown_chips=allow_unknown_chips
            )
            whole_sha = str(sliced["source"]["sha256"])
            size_bytes = int(sliced["source"]["size_bytes"])
            archive = downloaded(source or vendor_url, scratch)
            actual_size = archive.stat().st_size
            actual_sha = digest(archive)
            if actual_size != size_bytes or actual_sha != whole_sha:
                raise ValueError(
                    f"whole archive mismatch: slices.json pinned ({size_bytes} B, {whole_sha}), "
                    f"downloaded ({actual_size} B, {actual_sha})"
                )
            for record in records:
                key = slice_object_key(version, record)
                upload(s3, slices_dir / record["name"], key, backend=resolved)
        else:
            archive = downloaded(source, scratch)
            sliced = slice_archive(archive, version, scratch / "slices")
            records = validate_slice_records(
                sliced["slices"], allow_unknown_chips=allow_unknown_chips
            )
            whole_sha = digest(archive)
            size_bytes = archive.stat().st_size
            for record in records:
                key = slice_object_key(version, record)
                upload(s3, scratch / "slices" / record["name"], key, backend=resolved)
        whole_key = (
            f"{KEY_ROOT}/{version}/whole/{NAME}-{version}.{whole_sha[:16]}{suffix}"
        )
        upload(s3, archive, whole_key, backend=resolved)
        whole_urls = [f"{public_base}/{whole_key}", vendor_url]
    chips = {}
    for record in records:
        key = slice_object_key(version, record)
        chips[record["chip"]] = {
            "key": key,
            "url": f"{public_base}/{key}",
            "sha256": record["sha256"],
            "size": record["size_bytes"],
            "format": "tar.zst",
        }
    component = {
        "id": f"{NAME}/{version}",
        "required": False,
        "asset": {
            "key": whole_key,
            "filename": Path(vendor_path).name,
            "size_bytes": size_bytes,
            "sha256": whole_sha,
            "urls": whole_urls,
            "slices": chips,
        },
    }
    shard = json.loads(shard_path.read_text(encoding="utf-8"))
    shard["components"] = [
        c for c in shard["components"] if c.get("id") != component["id"]
    ]
    shard["components"].append(component)
    text = json.dumps(shard, indent=1, ensure_ascii=False) + "\n"
    shard_path.write_text(text, encoding="utf-8")
    new_entry = {
        "descriptor": {
            "url": f"shards/{shard_path.name}",
            "sha256": hashlib.sha256(text.encode("utf-8")).hexdigest(),
            "size_bytes": len(text.encode("utf-8")),
        },
        "kind_hint": "data",
    }
    if index.get("tools", {}).get(INDEX_OWNER) != new_entry:
        index["serial"] = ab.next_manifest_serial(index.get("serial"))
    index["tools"][INDEX_OWNER] = new_entry
    index_path.write_text(
        json.dumps(index, indent=1, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return {
        "version": version,
        "chips": len(chips),
        "whole_urls": whole_urls,
        "serial": index.get("serial"),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--source",
        default="",
        help="local archive or https URL (unused with --slices-dir)",
    )
    parser.add_argument("--vendor-url", required=True, help="exact URL fbuild resolves")
    parser.add_argument("--shard", type=Path, required=True)
    parser.add_argument("--index", type=Path, required=True)
    parser.add_argument(
        "--backend",
        default=None,
        help="artifact backend preset (r2, do-spaces, or custom; env FBUILD_ARTIFACT_BACKEND)",
    )
    parser.add_argument("--bucket", default=None)
    parser.add_argument("--region", default=None)
    parser.add_argument("--endpoint", default=None)
    parser.add_argument("--public-base", default=None)
    parser.add_argument("--credentials", type=Path, default=None)
    parser.add_argument(
        "--slices-dir",
        type=Path,
        default=None,
        help="reuse an existing slice_esp_libs.py output instead of slicing",
    )
    parser.add_argument(
        "--allow-unknown-chips",
        action="store_true",
        help="allow publishing chip directories not in KNOWN_ESP32_CHIPS",
    )
    args = parser.parse_args()
    backend = ab.resolve_backend(
        args.backend,
        bucket=args.bucket,
        region=args.region,
        endpoint_url=args.endpoint,
        public_base=args.public_base,
        credentials_path=args.credentials,
    )
    result = publish(
        args.source,
        args.vendor_url,
        args.shard,
        args.index,
        args.credentials,
        args.slices_dir,
        backend=backend,
        allow_unknown_chips=args.allow_unknown_chips,
    )
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
