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

try:
    from ci import artifact_backend as ab
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import artifact_backend as ab

SCHEMA = "https://zackees.github.io/manifest.json/v1/manifest.schema.json"
BUCKET = ab.DEFAULT_BUCKET
ENDPOINT = ab.DO_SPACES_ENDPOINT
PUBLIC_BASE = ab.R2_PUBLIC_BASE
KEY_ROOT = "v1/espressif/esp32-arduino-libs/release"
NAME = "framework-arduinoespressif32-libs"
SHARD_TOOL = "fbuild-download-mirror/esp-libs"
INDEX_OWNER = "@esp-libs"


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


def downloaded(source: str, scratch: Path) -> Path:
    if not source.startswith(("https://", "http://")):
        return Path(source)
    target = scratch / Path(source).name
    with urllib.request.urlopen(source) as response, target.open("wb") as handle:
        while chunk := response.read(1 << 20):
            handle.write(chunk)
    return target


def upload(
    s3: Any,
    path: Path,
    key: str,
    backend: ab.ArtifactBackend | None = None,
) -> None:
    resolved = backend or ab.resolve_backend(
        "do-spaces",
        bucket=BUCKET,
        endpoint_url=ENDPOINT,
        public_base=PUBLIC_BASE,
    )
    ab.upload_file(s3, resolved, path, key, verify_size=True)


def publish(
    source: str,
    vendor_url: str,
    shard_path: Path,
    index_path: Path,
    credentials: Path | None,
    slices_dir: Path | None = None,
    backend: ab.ArtifactBackend | None = None,
) -> dict:
    version = version_of(vendor_url)
    if not version:
        raise ValueError(f"cannot derive a version from {vendor_url}")
    resolved = backend or ab.resolve_backend(
        None,
        bucket=BUCKET,
        credentials_path=credentials,
    )
    s3 = ab.make_s3_client(resolved, ab.load_credentials(credentials))
    public_base = resolved.public_base.rstrip("/")
    # Preserve the vendor file's suffix so the mirrored whole bundle is not
    # mislabelled (ZIP releases are not tar.xz).
    suffix = Path(vendor_url.rsplit("/", 1)[-1]).suffix
    if Path(vendor_url).suffix == ".xz":
        suffix = ".tar.xz"
    # Mirror the whole bundle in both paths: the published contract requires
    # the bucket copy first so whole-bundle fallback never hits the vendor.
    # With --slices-dir the whole bundle is not on disk, so fetch it from the
    # vendor URL exactly once and upload it.
    with tempfile.TemporaryDirectory(prefix="esp-publish-") as tmp:
        scratch = Path(tmp)
        if slices_dir is not None:
            # Reuse slices produced by an earlier `slice_esp_libs.py` run.
            sliced = json.loads((slices_dir / "slices.json").read_text())
            whole_sha = sliced["source"]["sha256"]
            size_bytes = sliced["source"]["size_bytes"]
            for record in sliced["slices"]:
                key = f"{KEY_ROOT}/{version}/{record['chip']}/{record['name']}"
                upload(s3, slices_dir / record["name"], key, backend=resolved)
            archive = downloaded(source or vendor_url, scratch)
        else:
            archive = downloaded(source, scratch)
            sliced = slice_archive(archive, version, scratch / "slices")
            whole_sha = digest(archive)
            size_bytes = archive.stat().st_size
            for record in sliced["slices"]:
                key = f"{KEY_ROOT}/{version}/{record['chip']}/{record['name']}"
                upload(s3, scratch / "slices" / record["name"], key, backend=resolved)
        whole_key = (
            f"{KEY_ROOT}/{version}/whole/{NAME}-{version}.{whole_sha[:16]}{suffix}"
        )
        upload(s3, archive, whole_key, backend=resolved)
        whole_urls = [f"{public_base}/{whole_key}", vendor_url]
    chips = {}
    for record in sliced["slices"]:
        key = f"{KEY_ROOT}/{version}/{record['chip']}/{record['name']}"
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
            "filename": vendor_url.rsplit("/", 1)[-1],
            "size_bytes": size_bytes,
            "sha256": whole_sha,
            "urls": whole_urls,
            "slices": chips,
        },
    }
    shard = json.loads(shard_path.read_text())
    shard["components"] = [
        c for c in shard["components"] if c.get("id") != component["id"]
    ]
    shard["components"].append(component)
    text = json.dumps(shard, indent=1) + "\n"
    shard_path.write_text(text)
    index = json.loads(index_path.read_text())
    index["tools"][INDEX_OWNER] = {
        "descriptor": {
            "url": f"shards/{shard_path.name}",
            "sha256": hashlib.sha256(text.encode()).hexdigest(),
            "size_bytes": len(text.encode()),
        },
        "kind_hint": "data",
    }
    index_path.write_text(json.dumps(index, indent=1) + "\n")
    return {
        "version": version,
        "chips": len(chips),
        "whole_urls": whole_urls,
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
        default="r2",
        help="artifact backend preset (r2, do-spaces, or custom)",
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
    )
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
