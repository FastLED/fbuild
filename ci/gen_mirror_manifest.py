"""Generate fbuild's server-side download mirror manifest (FastLED/fbuild#1810, #1815).

Lists every object in fbuild's mirror bucket, SHA-256-hashes the ones not yet
recorded (bytes are read from the bucket, never from PlatformIO), and writes
zackees/manifest.json v1 documents under ``site/mirror/``:

- ``manifest.json``: an ``Index`` whose ``tools`` map each bucket owner (the
  first key segment, a registry owner) to a shard
  descriptor ``{url, sha256, size_bytes}``;
- ``shards/<id>.json``: one ``Release`` per owner whose components list, for
  each object, ``urls: [bucket, vendor]`` plus ``size_bytes`` and ``sha256``,
  and in ``provides`` the PlatformIO ``system`` values a host-specific
  archive serves (absent means any host);
- ``shards/names-<h>.json``: listed under the Index keys ``@names-<h>``, one
  component per package with id ``<type>/<name>/<owner>`` and one of its
  archives as the asset, so fbuild can find the owner of an owner-less spec
  such as ``lib_deps = FastLED``. ``<h>`` is the first hex digit of the
  SHA-256 of the ASCII-lowercased name.

Every other ``@``-prefixed Index entry belongs to another tool and is kept
verbatim (FastLED/fbuild#2040): ``@esp-libs`` is written by
``ci/publish_esp_slices.py`` and ``@esp-toolchain`` by
``ci/publish_toolchain_slices.py``. Their shards are never rewritten, renamed
or deleted here, and they stay after the generated entries in committed
order. A listed foreign shard that is missing or no longer matches its
descriptor stops the run before anything is written.

Together these are fbuild's registry index (FastLED/fbuild#1829): fbuild
resolves package versions from them instead of PlatformIO's registry API.
The ``system`` values come from the mirror's own state database
(``_state/manifest.db`` in the bucket, or ``--state-db``).

Each generated shard's ``version`` is the date its content last changed: a
shard whose components are unchanged keeps the version on disk, and a new or
changed one is stamped with ``--version`` (default: today's UTC date,
``YYYY.MM.DD``). An incremental pass that adds one release therefore touches
only that owner's shard, its names shard if that changed, and the Index.

Re-runs are incremental: an object already recorded with the same size -- and,
once the local hash record exists, the same ETag -- is not downloaded again, so
a same-size replacement is still re-hashed (#1825). The record defaults to
``site/.mirror-hashes.tsv`` (one ``size\tetag\tsha256\tkey`` line per object,
git-ignored); it lives beside the published tree, never inside it. Without a
record (a fresh clone) the committed shards are compared by size only, which
avoids re-downloading the whole mirror.

    uv run --no-project --with boto3 python ci/gen_mirror_manifest.py
    uv run --no-project --with boto3 python ci/gen_mirror_manifest.py --check

``--check`` fails when the committed shards are out of date with the bucket,
or when the state database disagrees with the bucket (an object without a
``done`` row, or a ``done`` row without an object).

Listing the bucket needs read credentials: ``--credentials`` (a JSON file
with ``access_key``/``secret_key``) or ``AWS_ACCESS_KEY_ID`` /
``AWS_SECRET_ACCESS_KEY``. Secrets are never printed.

Bucket keys must match ``mirror_path`` in
``crates/fbuild-packages-fetch/src/downloader_mirrors.rs``.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sqlite3
import sys
import tempfile
import threading
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import quote

try:
    from ci import artifact_backend as ab
except ImportError:  # invoked as `python ci/gen_mirror_manifest.py`
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import artifact_backend as ab

ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "site" / "mirror"
BUCKET_NAME = ab.DEFAULT_BUCKET
REGION = ab.DO_SPACES_REGION
BUCKET = f"{ab.DO_SPACES_PUBLIC_BASE}/"
SCHEMA = "https://zackees.github.io/manifest.json/v1/manifest.schema.json"
REGISTRY_PREFIX = "https://dl.registry.platformio.org/download/"
TOOL = "fbuild-download-mirror"
USER_AGENT = "fbuild-mirror-manifest/2"
STATE_DB_KEY = "_state/manifest.db"
# `mirror_path` in downloader_mirrors.rs keeps vendor-host files under this
# first segment; it is not a registry owner and gets no shard.
VENDOR_ROOT = "vendor"
NAMES_KEY = "@names-"  # '@' is escaped in owner keys, so no owner collides
STATE_NAME = ".mirror-hashes.tsv"  # per-key size/ETag/sha256, local only (#1825)


class ForeignShardError(ValueError):
    """The committed Index lists another tool's shard that cannot be kept as is."""


@dataclass(frozen=True)
class ListedObject:
    """One bucket object exactly as the listing reported it."""

    size: int
    etag: str | None


@dataclass(frozen=True)
class RecordedObject:
    """What an earlier run (or a committed shard) knows about one object.

    ``etag`` is ``None`` for shards, which carry only size and SHA-256."""

    size: int
    etag: str | None
    sha256: str


def vendor_url(key: str) -> str:
    """Original registry URL for a bucket key; inverse of ``mirror_path``.

    Keys hold the registry path decoded (``dmytro korniienko/...``), so it is
    re-escaped the way the registry's own download URLs are; an existing
    ``%XX`` is kept as is."""
    return REGISTRY_PREFIX + quote(key, safe="/%")


def bucket_url(key: str, public_base: str | None = None) -> str:
    # Keys copied from registry paths can hold a literal ``%20``; the URL
    # must escape it so S3-compatible backends find the key as stored.
    base = (public_base.rstrip("/") + "/") if public_base else BUCKET
    return base + quote(key, safe="/")


def is_registry_key(key: str) -> bool:
    """``<owner>/<type>/<name>/<version>/<file>``: the registry layout the
    bucket mirrors. Anything else (bucket bookkeeping such as ``_state/``)
    is not a download and is left out, and so is the ``vendor/<host>/<path>``
    root of non-registry downloads (FastLED/fbuild#2029), at any depth."""
    parts = key.split("/")
    return (
        len(parts) == 5
        and all(parts)
        and not parts[0].startswith("_")
        and parts[0] != VENDOR_ROOT
    )


def owner_of(key: str) -> str:
    """Index key for ``key``: its first segment, escaped like the URL fbuild
    downloads, so the client can take it straight from that URL."""
    return quote(key.split("/", 1)[0], safe="%")


def shard_id(owner: str) -> str:
    return hashlib.sha256(owner.encode()).hexdigest()[:16]


def s3_client(
    credentials: Path | None,
    backend: ab.ArtifactBackend | None = None,
):
    resolved = backend or ab.resolve_backend(
        "do-spaces",
        bucket=BUCKET_NAME,
        region=REGION,
    )
    creds = ab.load_credentials(credentials, backend_name=resolved.name)
    return ab.make_s3_client(resolved, creds)


def etag_value(raw: object) -> str | None:
    """Normalize a listing ETag: S3 quotes it, multipart appends ``-<n>``."""
    if not isinstance(raw, str):
        return None
    return raw.strip('"') or None


def list_bucket(s3, bucket_name: str | None = None) -> dict[str, ListedObject]:
    """``key -> (size, etag)`` for every registry object in the bucket."""
    target_bucket = bucket_name or BUCKET_NAME
    objects: dict[str, ListedObject] = {}
    for page in s3.get_paginator("list_objects_v2").paginate(Bucket=target_bucket):
        for obj in page.get("Contents", []):
            if is_registry_key(obj["Key"]):
                objects[obj["Key"]] = ListedObject(
                    obj["Size"], etag_value(obj.get("ETag"))
                )
    return objects


def load_systems(
    s3, state_db: Path | None, bucket_name: str | None = None
) -> dict[str, list[str]]:
    """``key -> systems`` from the mirror's state database; ``[]`` means any
    host. Read from ``state_db`` or downloaded from the bucket."""
    target_bucket = bucket_name or BUCKET_NAME
    with tempfile.TemporaryDirectory() as tmp:
        if state_db is None:
            state_db = Path(tmp) / "manifest.db"
            s3.download_file(target_bucket, STATE_DB_KEY, str(state_db))
        db = sqlite3.connect(f"file:{state_db}?mode=ro", uri=True)
        try:
            rows = db.execute(
                "select key, system from files where state = 'done'"
            ).fetchall()
        finally:
            db.close()
    systems: dict[str, list[str]] = {}
    for key, system in rows:
        if system in (None, "", "*"):
            systems[key] = []
            continue
        value = json.loads(system) if system.startswith("[") else [system]
        if not isinstance(value, list) or not all(
            isinstance(v, str) and v for v in value
        ):
            raise ValueError(f"{key}: unreadable system {system!r}")
        systems[key] = [] if "*" in value else value
    return systems


def is_generated(index_key: str) -> bool:
    """Does this generator own the Index entry? Owners and ``@names-*`` only;
    any other ``@`` key is published by another tool."""
    return not index_key.startswith("@") or index_key.startswith(NAMES_KEY)


def foreign_entries(out_dir: Path) -> dict[str, dict]:
    """Committed Index entries another tool owns, in committed order."""
    index = out_dir / "manifest.json"
    if not index.exists():
        return {}
    tools = json.loads(index.read_text(encoding="utf-8")).get("tools", {})
    return {key: entry for key, entry in tools.items() if not is_generated(key)}


def foreign_paths(out_dir: Path, foreign: dict[str, dict]) -> set[Path]:
    return {out_dir / entry["descriptor"]["url"] for entry in foreign.values()}


def verify_foreign(out_dir: Path, foreign: dict[str, dict]) -> None:
    """Every kept entry must still describe the shard bytes on disk."""
    for key, entry in foreign.items():
        rel = entry["descriptor"]["url"]
        path = out_dir / rel
        if not path.is_file():
            raise ForeignShardError(
                f"{key}: the committed Index lists {rel}, which does not exist"
            )
        data = path.read_bytes()
        actual = {"sha256": hashlib.sha256(data).hexdigest(), "size_bytes": len(data)}
        expected = {field: entry["descriptor"].get(field) for field in actual}
        if actual != expected:
            raise ForeignShardError(
                f"{key}: descriptor {expected} does not describe {rel} {actual}"
            )


def generated_shards(out_dir: Path) -> list[Path]:
    """Owner shards on disk: no names shards, no other tool's shards."""
    foreign = foreign_paths(out_dir, foreign_entries(out_dir))
    return [
        shard
        for shard in (out_dir / "shards").glob("*.json")
        if not shard.name.startswith("names-") and shard not in foreign
    ]


def load_existing(out_dir: Path) -> dict[str, RecordedObject]:
    """``key -> recorded`` from the shards already on disk (no ETags there)."""
    known: dict[str, RecordedObject] = {}
    for shard in generated_shards(out_dir):
        for component in json.loads(shard.read_text()).get("components", []):
            asset = component.get("asset")
            if asset is None:
                continue
            known[component["id"]] = RecordedObject(
                asset["size_bytes"], None, asset["sha256"]
            )
    return known


def committed_shard_prefix(out_dir: Path) -> str | None:
    """The bucket URL prefix the committed shards already point at, or ``None``.

    Read back from the first asset so a later run in a fresh process keeps
    the backend the shards were published against instead of resetting to
    the process-default bucket (#2263)."""
    for shard in generated_shards(out_dir):
        for component in json.loads(shard.read_text()).get("components", []):
            asset = component.get("asset")
            urls = asset.get("urls") if isinstance(asset, dict) else None
            if not urls:
                continue
            tail = quote(component["id"], safe="/")
            first = urls[0]
            if (
                isinstance(first, str)
                and first.endswith(tail)
                and len(first) > len(tail)
            ):
                return first[: -len(tail)]
    return None


def today_version(now: float | None = None) -> str:
    """The stamp for shards whose content changed: the UTC date, ``YYYY.MM.DD``."""
    return time.strftime("%Y.%m.%d", time.gmtime(now))


def committed_shards(out_dir: Path) -> dict[str, str]:
    """``shards/<file>`` -> text for every shard this generator owns on disk."""
    shards_dir = out_dir / "shards"
    names = list(shards_dir.glob("names-*.json")) if shards_dir.is_dir() else []
    return {
        f"shards/{path.name}": path.read_text(encoding="utf-8")
        for path in [*generated_shards(out_dir), *names]
    }


def stamped(doc: dict, version: str, previous: str | None) -> str:
    """Render ``doc``; keep ``previous`` (and its version) if only the stamp differs."""
    if previous is not None:
        try:
            old = json.loads(previous).get("version")
        except json.JSONDecodeError:
            old = None
        if isinstance(old, str) and render({**doc, "version": old}) == previous:
            return previous
    return render({**doc, "version": version})


def default_state_path(out_dir: Path) -> Path:
    """Hash/ETag record for the next run; beside, never inside, the site."""
    return out_dir.parent / STATE_NAME


def load_state(path: Path | None) -> dict[str, RecordedObject]:
    """Objects a previous run recorded (``size\tetag\tsha256\tkey`` lines).

    Three-column lines from the old checkpoint format are still read; they
    carry no ETag, so they compare by size exactly as before."""
    if not path or not path.exists():
        return {}
    done: dict[str, RecordedObject] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        fields = line.split("\t")
        if len(fields) == 3:
            size, sha, key = fields
            etag = None
        else:
            size, etag, sha, key = fields[0], fields[1] or None, fields[2], fields[3]
        done[key] = RecordedObject(int(size), etag, sha)
    return done


def hash_object(
    key: str,
    size: int,
    *,
    s3=None,
    bucket_name: str | None = None,
) -> str:
    """Hash ``key`` via authenticated S3 ``get_object`` when available, avoiding
    stale immutable CDN cache hits and public ``r2.dev`` rate limits."""
    digest = hashlib.sha256()
    seen = 0
    if s3 is not None:
        resp = s3.get_object(Bucket=bucket_name or BUCKET_NAME, Key=key)
        body = resp["Body"]
        try:
            if hasattr(body, "iter_chunks"):
                for chunk in body.iter_chunks(chunk_size=1 << 20):
                    digest.update(chunk)
                    seen += len(chunk)
            else:
                while chunk := body.read(1 << 20):
                    digest.update(chunk)
                    seen += len(chunk)
        finally:
            if hasattr(body, "close"):
                body.close()
    else:
        request = urllib.request.Request(
            bucket_url(key), headers={"User-Agent": USER_AGENT}
        )
        with urllib.request.urlopen(request, timeout=600) as resp:
            while chunk := resp.read(1 << 20):
                digest.update(chunk)
                seen += len(chunk)
    if seen != size:
        raise RuntimeError(f"{key}: read {seen} bytes, listing said {size}")
    return digest.hexdigest()


def is_stale(listed: ListedObject, recorded: RecordedObject | None) -> bool:
    """Must this object be hashed again?

    A size change is decisive. When both sides know an ETag, an identical
    size with a different ETag is a replaced object that must be re-hashed
    (#1825); the shards carry no ETag, so a mirror recorded before this rule
    compares by size only and is not downloaded again in full."""
    if recorded is None or recorded.size != listed.size:
        return True
    if recorded.etag is None or listed.etag is None:
        return False
    return recorded.etag != listed.etag


def stale_keys(
    objects: dict[str, ListedObject], known: dict[str, RecordedObject]
) -> list[str]:
    return sorted(
        key for key, listed in objects.items() if is_stale(listed, known.get(key))
    )


def hash_missing(
    objects: dict[str, ListedObject],
    known: dict[str, RecordedObject],
    workers: int,
    state: Path | None,
    *,
    s3=None,
    bucket_name: str | None = None,
) -> dict[str, RecordedObject]:
    """Download and hash every object that is new, resized or replaced."""
    known = {**known, **load_state(state)}
    todo = {
        k: listed for k, listed in objects.items() if is_stale(listed, known.get(k))
    }
    total = sum(listed.size for listed in todo.values())
    print(
        f"{len(todo)} of {len(objects)} objects need hashing ({total / 1e9:.1f} GB)",
        file=sys.stderr,
    )
    result = {k: v for k, v in known.items() if k in objects and k not in todo}
    log = state.open("a", encoding="utf-8") if state else None
    try:
        failures = _hash_all(
            todo, result, workers, log, total, s3=s3, bucket_name=bucket_name
        )
    finally:
        if log:
            log.close()
    if failures:
        print(f"{len(failures)} objects failed to hash:", file=sys.stderr)
        for line in failures[:50]:
            print("  " + line, file=sys.stderr)
    return result


def _hash_all(
    todo: dict[str, ListedObject],
    result: dict[str, RecordedObject],
    workers: int,
    log,
    total: int,
    *,
    s3=None,
    bucket_name: str | None = None,
) -> list[str]:
    """Fill ``result`` from the pool; returns one line per failed object."""
    done_bytes = 0
    lock = threading.Lock()
    failures: list[str] = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = {
            pool.submit(hash_object, k, listed.size, s3=s3, bucket_name=bucket_name): (
                k,
                listed,
            )
            for k, listed in todo.items()
        }
        for n, future in enumerate(as_completed(futures), 1):
            key, listed = futures[future]
            size, etag = listed.size, listed.etag
            try:
                sha256 = future.result()
                result[key] = RecordedObject(size, etag, sha256)
                if log:
                    log.write(f"{size}\t{etag or ''}\t{sha256}\t{key}\n")
                    log.flush()
            except Exception as exc:  # report and keep going
                failures.append(f"{key}: {exc}")
            with lock:
                done_bytes += size
            if n % 500 == 0 or n == len(futures):
                print(
                    f"  {n}/{len(futures)} ({done_bytes / 1e9:.1f}/{total / 1e9:.1f} GB)",
                    file=sys.stderr,
                )
    return failures


def render(doc: dict) -> str:
    return json.dumps(doc, indent=1, ensure_ascii=False) + "\n"


def asset_of(key: str, size: int, sha: str, systems: list[str]) -> dict:
    asset = {
        "filename": key.rsplit("/", 1)[-1],
        "size_bytes": size,
        "sha256": sha,
        "urls": [bucket_url(key), vendor_url(key)],
    }
    if systems:
        asset["provides"] = systems
    return asset


def descriptor(rel: str, text: str) -> dict:
    data = text.encode()
    return {
        "descriptor": {
            "url": rel,
            "sha256": hashlib.sha256(data).hexdigest(),
            "size_bytes": len(data),
        },
        "kind_hint": "data",
    }


def names_bucket(name: str) -> str:
    """Names shard for a package name; mirrors ``names_key`` in the client."""
    return hashlib.sha256(name.encode().lower()).hexdigest()[0]


def names_documents(
    hashed: dict[str, tuple[int, str]],
    systems: dict[str, list[str]],
    version: str,
    previous: dict[str, str] | None = None,
) -> dict[str, str]:
    """Bucket digit -> rendered names shard."""
    first_key: dict[str, str] = {}
    for key in sorted(hashed):
        owner, kind, name = key.split("/")[:3]
        first_key.setdefault(f"{kind}/{name}/{owner}", key)
    buckets: dict[str, list[dict]] = {}
    for package, key in sorted(first_key.items()):
        buckets.setdefault(names_bucket(package.split("/")[1]), []).append(
            {
                "id": package,
                "required": False,
                "asset": asset_of(key, *hashed[key], systems[key]),
            }
        )
    previous = previous or {}
    return {
        bucket: stamped(
            {
                "$schema": SCHEMA,
                "kind": "Release",
                "schema_version": 1,
                "tool": f"{TOOL}/names-{bucket}",
                "version": version,
                "components": components,
            },
            version,
            previous.get(f"shards/names-{bucket}.json"),
        )
        for bucket, components in sorted(buckets.items())
    }


def existing_index_metadata(out_dir: Path) -> tuple[list[dict] | None, int | None]:
    """Read preserved ``mirrors`` and ``serial`` from the committed Index."""
    index = out_dir / "manifest.json"
    if not index.exists():
        return None, None
    doc = json.loads(index.read_text(encoding="utf-8"))
    mirrors = doc.get("mirrors") if isinstance(doc.get("mirrors"), list) else None
    raw_serial = doc.get("serial")
    serial = (
        raw_serial
        if isinstance(raw_serial, int) and not isinstance(raw_serial, bool)
        else None
    )
    return mirrors, serial


def parse_mirror_spec(spec: str) -> dict[str, object]:
    """Parse ``id=https://base[@weight]`` and validate against the Rust allowlist."""
    return ab.parse_mirror_spec(spec)


def build_documents(
    hashed: dict[str, tuple[int, str]],
    systems: dict[str, list[str]],
    version: str,
    foreign: dict[str, dict] | None = None,
    previous: dict[str, str] | None = None,
    *,
    mirrors: list[dict] | None = None,
    serial: int | None = None,
) -> dict[str, str]:
    """Relative path -> rendered document.

    ``foreign`` entries are appended to the Index verbatim, after the
    generated ones; their shards are not among the returned documents.
    A shard whose content equals its ``previous`` text apart from the
    version is returned as that text; others are stamped ``version``."""
    previous = previous or {}
    unknown = sorted(set(hashed) - set(systems))
    if unknown:
        raise ValueError(
            f"{len(unknown)} objects have no system in the state db, e.g. {unknown[:3]}"
        )
    by_owner: dict[str, list[str]] = {}
    for key in hashed:
        by_owner.setdefault(owner_of(key), []).append(key)
    docs: dict[str, str] = {}
    tools: dict[str, dict] = {}
    for owner in sorted(by_owner):
        components = [
            {
                "id": key,
                "required": False,
                "asset": asset_of(key, *hashed[key], systems[key]),
            }
            for key in sorted(by_owner[owner])
        ]
        rel = f"shards/{shard_id(owner)}.json"
        shard = stamped(
            {
                "$schema": SCHEMA,
                "kind": "Release",
                "schema_version": 1,
                "tool": f"{TOOL}/{owner}",
                "version": version,
                "components": components,
            },
            version,
            previous.get(rel),
        )
        docs[rel] = shard
        tools[owner] = descriptor(rel, shard)
    for bucket, text in names_documents(hashed, systems, version, previous).items():
        rel = f"shards/names-{bucket}.json"
        docs[rel] = text
        tools[NAMES_KEY + bucket] = descriptor(rel, text)
    for key, entry in (foreign or {}).items():
        if key in tools:
            raise ForeignShardError(
                f"{key}: generated here and also listed as another tool's entry"
            )
        tools[key] = entry
    index_doc: dict[str, object] = {
        "$schema": SCHEMA,
        "kind": "Index",
        "schema_version": 1,
    }
    if serial is not None:
        index_doc["serial"] = serial
    if mirrors:
        index_doc["mirrors"] = mirrors
    index_doc["tools"] = tools
    docs["manifest.json"] = render(index_doc)
    return docs


def write_site(
    out_dir: Path,
    hashed: dict[str, tuple[int, str]],
    systems: dict[str, list[str]],
    version: str,
    *,
    mirrors: list[dict] | None = None,
) -> None:
    """Write the documents under ``out_dir`` and delete shards no longer listed.

    Unchanged shards keep the version on disk; new and changed ones get
    ``version``. Other tools' entries and shards are kept as committed; one
    that cannot be kept raises :class:`ForeignShardError` before any file is
    touched. Existing ``mirrors`` and monotonic ``serial`` are preserved."""
    foreign = foreign_entries(out_dir)
    verify_foreign(out_dir, foreign)
    prev_mirrors, prev_serial = existing_index_metadata(out_dir)
    active_mirrors = (
        ab.validate_mirrors(mirrors) if mirrors is not None else prev_mirrors
    )
    prev_index = (
        (out_dir / "manifest.json").read_text(encoding="utf-8")
        if (out_dir / "manifest.json").exists()
        else None
    )
    initial_serial = (
        prev_serial if prev_serial is not None else (1 if active_mirrors else None)
    )
    docs = build_documents(
        hashed,
        systems,
        version,
        foreign,
        committed_shards(out_dir),
        mirrors=active_mirrors,
        serial=initial_serial,
    )
    if prev_index is not None and json.loads(docs["manifest.json"]) != json.loads(
        prev_index
    ):
        index_obj = json.loads(docs["manifest.json"])
        if prev_serial is not None or active_mirrors:
            next_serial = ab.next_manifest_serial(prev_serial)
            rebuilt_index: dict[str, object] = {
                "$schema": index_obj["$schema"],
                "kind": index_obj["kind"],
                "schema_version": index_obj["schema_version"],
                "serial": next_serial,
            }
            if index_obj.get("mirrors"):
                rebuilt_index["mirrors"] = index_obj["mirrors"]
            rebuilt_index["tools"] = index_obj["tools"]
            docs["manifest.json"] = render(rebuilt_index)
    shards_dir = out_dir / "shards"
    shards_dir.mkdir(parents=True, exist_ok=True)
    keep = {out_dir / rel for rel in docs} | foreign_paths(out_dir, foreign)
    for old in shards_dir.glob("*.json"):
        if old not in keep:
            old.unlink()
    for rel, text in docs.items():
        (out_dir / rel).write_text(text, encoding="utf-8")
    print(
        f"wrote {len(docs) - 1} shards covering {len(hashed)} objects", file=sys.stderr
    )


def state_db_drift(
    objects: dict[str, ListedObject], systems: dict[str, list[str]]
) -> tuple[list[str], list[str]]:
    """``(objects without a done row, done rows without an object)``.

    Only registry-layout keys count; the state DB may also hold ``external/``
    rows for files the registry does not host itself."""
    recorded = {key for key in systems if is_registry_key(key)}
    return sorted(set(objects) - recorded), sorted(recorded - set(objects))


def check(
    s3,
    args: argparse.Namespace,
    objects: dict[str, ListedObject],
    *,
    bucket_name: str | None = None,
) -> int:
    """``--check``: committed shards and the state DB both match the bucket."""
    state = args.checkpoint or default_state_path(args.out_dir)
    known = {**load_existing(args.out_dir), **load_state(state)}
    stale = stale_keys(objects, known)
    gone = sorted(set(known) - set(objects))
    unrecorded, orphaned = state_db_drift(
        objects, load_systems(s3, args.state_db, bucket_name)
    )
    status = 0
    if stale or gone:
        print(
            f"{len(stale)} unhashed/changed and {len(gone)} removed objects; rerun",
            file=sys.stderr,
        )
        status = 1
    if unrecorded or orphaned:
        print(
            f"state db: {len(unrecorded)} objects have no done row"
            f" (e.g. {unrecorded[:3]}), {len(orphaned)} done rows have no object"
            f" (e.g. {orphaned[:3]})",
            file=sys.stderr,
        )
        status = 1
    return status


def main() -> int:
    global BUCKET, BUCKET_NAME, REGION
    assert __doc__ is not None
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out-dir", type=Path, default=OUT_DIR)
    parser.add_argument(
        "--backend",
        default=None,
        help="artifact backend preset (r2, do-spaces, or custom; env FBUILD_ARTIFACT_BACKEND)",
    )
    parser.add_argument("--bucket", default=None, help="override bucket name")
    parser.add_argument("--region", default=None, help="override S3 region")
    parser.add_argument("--endpoint", default=None, help="override S3 endpoint URL")
    parser.add_argument(
        "--public-base", default=None, help="override public HTTPS base URL"
    )
    parser.add_argument(
        "--shard-public-base",
        default=None,
        help="override URL prefix written into shard urls[0] (defaults to existing committed prefix to avoid rewriting all shards on backend switch)",
    )
    parser.add_argument(
        "--mirror",
        action="append",
        default=None,
        metavar="ID=URL[@WEIGHT]",
        help="declare Index mirrors[] entries in priority order (repeatable)",
    )
    parser.add_argument(
        "--credentials",
        type=Path,
        help="JSON or .env credentials file (supports R2, Spaces, or Cloudflare agent.env)",
    )
    parser.add_argument(
        "--state-db", type=Path, help=f"local copy of the bucket's {STATE_DB_KEY}"
    )
    parser.add_argument(
        "--version",
        help="version for new or changed shards; unchanged shards keep theirs"
        " (default: today's UTC date, YYYY.MM.DD)",
    )
    parser.add_argument("--workers", type=int, default=32)
    parser.add_argument(
        "--checkpoint",
        type=Path,
        help=f"record hashes/ETags here as they finish and reuse them on rerun (default: {STATE_NAME})",
    )
    parser.add_argument(
        "--check", action="store_true", help="fail if the documents are out of date"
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
    BUCKET_NAME = backend.bucket
    REGION = backend.region
    # Keep existing committed shard URL prefix when switching S3 backends so
    # an incremental run against R2 does not rewrite all ~14,000 shards
    # (Decision 5 uses manifest.json mirrors[] for single-file switchover).
    if args.shard_public_base:
        BUCKET = args.shard_public_base.rstrip("/") + "/"
    elif args.public_base:
        BUCKET = backend.public_base.rstrip("/") + "/"
    else:
        committed = (
            committed_shard_prefix(args.out_dir)
            if (args.out_dir / "shards").is_dir()
            else None
        )
        BUCKET = committed or backend.public_base.rstrip("/") + "/"
    mirrors = [parse_mirror_spec(spec) for spec in args.mirror] if args.mirror else None

    s3 = s3_client(args.credentials, backend=backend)
    objects = list_bucket(s3, backend.bucket)
    if args.check:
        return check(s3, args, objects, bucket_name=backend.bucket)
    state = args.checkpoint or default_state_path(args.out_dir)
    known = {**load_existing(args.out_dir), **load_state(state)}

    recorded = hash_missing(
        objects, known, args.workers, state, s3=s3, bucket_name=backend.bucket
    )
    hashed = {key: (seen.size, seen.sha256) for key, seen in recorded.items()}
    missing = set(objects) - set(hashed)
    version = args.version or today_version()
    write_site(
        args.out_dir,
        hashed,
        load_systems(s3, args.state_db, backend.bucket),
        version,
        mirrors=mirrors,
    )
    if missing:
        print(f"{len(missing)} objects left unhashed; rerun to retry", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
