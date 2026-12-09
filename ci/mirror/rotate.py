#!/usr/bin/env -S uv run --quiet --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["boto3>=1.36", "httpx>=0.27"]
# ///
"""Rotate DO droplets to work around PlatformIO's per-IP daily download cap.

The mirror uploader runs on a droplet; `dl.registry.platformio.org` caps each
source IP at roughly 36 GB / 24 h ("Download limit exceeded. Try again in 24
hours"). The catalog is ~102 GB, so one IP can never finish it. This supervisor
keeps the job moving: when the droplet reports its quota as exhausted (the
uploader writes `/var/lib/fbuild-mirror/quota_until`), it snapshots the SQLite
manifest to Spaces, destroys the capped droplet, creates a fresh one in the same
region (new IP = fresh quota), restores the manifest and restarts the service.

Terminates only when the manifest has no pending/error rows, then snapshots the
final manifest, destroys the droplet and writes a summary to the status file.

The bucket's `_state/manifest.db` is the source of truth (FastLED/fbuild#2040).
A fresh droplet is always restored from it, never from the local work copy; a
local copy that has progress the bucket lacks stops the run before a droplet is
created, and a droplet snapshot that is behind the bucket is never uploaded.
Every write of `_state/manifest.db` is conditional on the ETag read before it
(If-Match), so a concurrent writer makes the upload fail instead of being
overwritten. When the registry refuses the droplet's client (any 403; see
`mirror.RegistryRefused`) the supervisor stops with exit 3 rather than rotating.

Usage:
    FBUILD_MIRROR_UA='PlatformIO/...' uv run --no-project --script ci/mirror/rotate.py  # run the supervisor (long-lived)
    uv run --no-project --script ci/mirror/rotate.py --status            # print the recorded state, no changes
    uv run --no-project --script ci/mirror/rotate.py --print-user-agent  # the UA the droplet will send
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import mirror  # sibling script: ci/mirror/mirror.py

DROPLET_NAME = "fbuild-mirror"
SIZE = "s-1vcpu-1gb"
REGION = "sfo3"
IMAGE = "ubuntu-24-04-x64"
# The DigitalOcean account's SSH key id (`doctl compute ssh-key list`) and the
# matching private key. Account-specific, so never committed.
SSH_KEY_ID = os.environ.get("FBUILD_MIRROR_SSH_KEY_ID", "")
SSH_KEY_PATH = Path(
    os.environ.get("FBUILD_MIRROR_SSH_KEY", str(Path.home() / ".ssh/id_rsa"))
)
SSH_OPTS = [
    "-o",
    "StrictHostKeyChecking=accept-new",
    "-o",
    "LogLevel=ERROR",
    "-o",
    "ConnectTimeout=15",
]

BUCKET = os.environ.get("FBUILD_MIRROR_BUCKET", "fbuild")
BUCKET_REGION = os.environ.get("FBUILD_MIRROR_REGION", "sfo3")
BUCKET_BACKEND = os.environ.get("FBUILD_ARTIFACT_BACKEND", "r2").strip().lower()
BUCKET_ENDPOINT = os.environ.get("FBUILD_MIRROR_ENDPOINT", "").strip()
STATE_PREFIX = "_state/"
# Also read by ci/gen_mirror_manifest.py (its STATE_DB_KEY).
STATE_KEY = STATE_PREFIX + "manifest.db"
# Local supervisor state (status file, manifest snapshots); never in the repo.
LOCAL_DIR = Path(
    os.environ.get(
        "FBUILD_MIRROR_WORKDIR", str(Path.home() / ".local/state/fbuild-mirror")
    )
)
SCRIPT = Path(mirror.__file__).resolve()
CREDS = Path(
    os.environ.get(
        "FBUILD_MIRROR_CREDS",
        str(
            Path.home()
            / (
                ".config/cloudflare/agent.env"
                if BUCKET_BACKEND == "r2"
                else ".config/do-spaces/credentials.json"
            )
        ),
    )
)
STATUS = LOCAL_DIR / "rotation-status.json"
WORK = LOCAL_DIR / "rotation-work"

MAX_ROTATIONS = 40


def log(msg: str) -> None:
    # The launcher redirects stdout into rotation.log; writing here as well would
    # duplicate every line.
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} {msg}", flush=True)


def run(cmd: list[str], *, check: bool = True, input_bytes: bytes | None = None) -> str:
    proc = subprocess.run(cmd, capture_output=True, input=input_bytes, timeout=900)
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"{' '.join(cmd)} -> {proc.returncode}: {proc.stderr.decode()[:400]}"
        )
    return proc.stdout.decode()


def s3() -> Any:
    return mirror.s3_client(
        creds_path=CREDS,
        backend=BUCKET_BACKEND,
        region=BUCKET_REGION,
        endpoint=BUCKET_ENDPOINT,
    )


def ssh(ip: str, payload: str, *, timeout: int = 600) -> str:
    return run(
        [
            "ssh",
            "-i",
            str(SSH_KEY_PATH),
            "-T",
            *SSH_OPTS,
            f"root@{ip}",
            "bash -euo pipefail -s",
        ],
        input_bytes=payload.encode(),
    )


def droplet_backend(ip: str) -> str:
    """The `FBUILD_ARTIFACT_BACKEND` a live droplet's mirror unit uploads to."""
    out = ssh(
        ip,
        "grep -oP '^Environment=FBUILD_ARTIFACT_BACKEND=\\K\\S+' "
        "/etc/systemd/system/fbuild-mirror.service || echo do-spaces\n",
        timeout=60,
    )
    return out.strip().splitlines()[-1].strip().lower() if out.strip() else "do-spaces"


def adoption_mismatch(worker_backend: str, local_backend: str) -> str | None:
    """Why an existing droplet must not be adopted, or None when it may be.

    A droplet uploading to another backend would mark rows `done` whose objects
    live only there; snapshotting its DB into this bucket would make later runs
    skip them for good (FastLED/fbuild#2266 review).
    """
    if worker_backend == local_backend:
        return None
    return (
        f"existing droplet uploads to {worker_backend!r} but this run targets "
        f"{local_backend!r}; destroy it or set FBUILD_ARTIFACT_BACKEND={worker_backend} "
        "until its objects and state are migrated together"
    )


def droplets() -> list[dict[str, Any]]:
    raw = (
        run(["doctl", "compute", "droplet", "list", "--output", "json"], check=False)
        or "[]"
    )
    try:
        items = json.loads(raw)
    except json.JSONDecodeError:
        return []
    return [d for d in items if d.get("name") == DROPLET_NAME]


def public_ip(droplet: dict[str, Any]) -> str:
    for net in (droplet.get("networks") or {}).get("v4") or []:
        if net.get("type") == "public":
            return str(net.get("ip_address"))
    return ""


def create_droplet() -> dict[str, Any]:
    raw = run(
        [
            "doctl",
            "compute",
            "droplet",
            "create",
            DROPLET_NAME,
            "--size",
            SIZE,
            "--image",
            IMAGE,
            "--region",
            REGION,
            "--ssh-keys",
            SSH_KEY_ID,
            "--output",
            "json",
        ]
    )
    created = json.loads(raw)
    droplet = created[0] if isinstance(created, list) else created
    did = droplet["id"]
    log(f"created droplet {did}")
    for _ in range(60):
        time.sleep(10)
        got = run(
            ["doctl", "compute", "droplet", "get", str(did), "--output", "json"],
            check=False,
        )
        try:
            info = json.loads(got)
            info = info[0] if isinstance(info, list) else info
        except json.JSONDecodeError:
            continue
        if info.get("status") == "active" and public_ip(info):
            log(f"droplet {did} active at {public_ip(info)}")
            return info
    raise RuntimeError(f"droplet {did} never became reachable")


def wait_for_ssh(ip: str, timeout: int = 300) -> None:
    """`active` from the API does not mean sshd is listening; poll before giving up."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        probe_cmd = [
            "ssh",
            "-i",
            str(SSH_KEY_PATH),
            "-T",
            *SSH_OPTS,
            f"root@{ip}",
            "true",
        ]
        if subprocess.run(probe_cmd, capture_output=True, timeout=60).returncode == 0:
            log(f"ssh ready on {ip}")
            return
        time.sleep(10)
    raise RuntimeError(f"ssh never became ready on {ip} within {timeout}s")


def destroy_droplet(did: int | str) -> None:
    run(["doctl", "compute", "droplet", "delete", str(did), "--force"], check=False)
    log(f"destroyed droplet {did}")


@dataclass(frozen=True)
class ManifestSummary:
    """How far a state DB has got: `files` rows, `done` rows, newest `updated_at`."""

    rows: int
    done: int
    newest: int

    def ahead_of(self, other: ManifestSummary) -> list[str]:
        """The measures in which this copy has progress `other` lacks."""
        return [
            name
            for name in ("rows", "done", "newest")
            if getattr(self, name) > getattr(other, name)
        ]


class ManifestConflict(RuntimeError):
    """Two copies of the state DB disagree in a way a human must resolve."""


@dataclass(frozen=True)
class BucketCopy:
    """The bucket's state DB as downloaded: its progress and the ETag read."""

    summary: ManifestSummary
    etag: str


def summarize_manifest(path: Path) -> ManifestSummary:
    conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        rows, done, newest = conn.execute(
            "select count(*), coalesce(sum(state = 'done'), 0),"
            " coalesce(max(updated_at), 0) from files"
        ).fetchone()
    finally:
        conn.close()
    return ManifestSummary(rows, done, newest)


def check_restore_sources(
    local: ManifestSummary | None, bucket: ManifestSummary | None
) -> bool:
    """Whether to restore the bucket copy (`False`: first-ever run, start empty).

    The bucket is the source of truth. A local copy is never restored; it only
    stops the run when it holds progress the bucket lacks (a snapshot that never
    reached the bucket), because restoring the bucket copy would then lose it and
    the next snapshot would make that permanent."""
    if bucket is None:
        if local is not None:
            raise ManifestConflict(
                f"the bucket has no {STATE_KEY} but a local copy exists ({local});"
                " upload it deliberately or remove it before rotating"
            )
        return False
    if local is not None:
        ahead = local.ahead_of(bucket)
        if ahead:
            raise ManifestConflict(
                f"the local manifest copy ({local}) is ahead of the bucket's"
                f" ({bucket}) in {', '.join(ahead)}; a snapshot probably failed to"
                " upload. Inspect both and upload the right one deliberately."
            )
    return True


def check_snapshot_upload(
    snapshot: ManifestSummary, bucket: ManifestSummary | None
) -> None:
    """Refuse to overwrite the bucket copy with one that is behind it."""
    if bucket is None:
        return
    behind = bucket.ahead_of(snapshot)
    if behind:
        raise ManifestConflict(
            f"refusing to upload a droplet snapshot ({snapshot}): the bucket copy"
            f" ({bucket}) is ahead in {', '.join(behind)}"
        )


def _error_code(exc: Any) -> str:
    return str(getattr(exc, "response", {}).get("Error", {}).get("Code", ""))


def download_bucket_manifest(dest: Path) -> BucketCopy | None:
    """Fetch the bucket's state DB to `dest`; `None` only when there is none.

    Any other failure raises: treating a transient error as "no snapshot" would
    start an empty manifest whose first snapshot overwrites the real one. The
    body and the ETag come from one GET, so the ETag describes these bytes."""
    from botocore.exceptions import ClientError

    try:
        obj = s3().get_object(Bucket=BUCKET, Key=STATE_KEY)
    except ClientError as exc:
        if _error_code(exc) in ("404", "NoSuchKey"):
            return None
        raise
    with dest.open("wb") as fh:
        shutil.copyfileobj(obj["Body"], fh)
    return BucketCopy(summarize_manifest(dest), obj["ETag"])


def put_bucket_manifest(path: Path, read: BucketCopy | None) -> None:
    """Upload `path` as the bucket's state DB, but only over the copy `read`
    (If-Match on its ETag), or only if there still is none (If-None-Match)."""
    from botocore.exceptions import ClientError

    condition = {"IfMatch": read.etag} if read else {"IfNoneMatch": "*"}
    try:
        s3().put_object(
            Bucket=BUCKET,
            Key=STATE_KEY,
            Body=path.read_bytes(),
            ContentType="binary/octet-stream",
            CacheControl="no-store",
            **condition,
        )
    except ClientError as exc:
        if _error_code(exc) in (
            "PreconditionFailed",
            "412",
            "ConditionalRequestConflict",
        ):
            raise ManifestConflict(
                f"the bucket's {STATE_KEY} changed since it was read"
                f" ({condition}); not overwriting it. {path} holds this run's copy."
            ) from exc
        raise


def backup_bucket_manifest(read: BucketCopy) -> str:
    """Server-side copy of the state DB, only if it is still the copy `read`."""
    from botocore.exceptions import ClientError

    key = f"{STATE_KEY}.bak-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}"
    try:
        s3().copy_object(
            Bucket=BUCKET,
            Key=key,
            CopySource={"Bucket": BUCKET, "Key": STATE_KEY},
            CopySourceIfMatch=read.etag,
        )
    except ClientError as exc:
        if _error_code(exc) in (
            "PreconditionFailed",
            "412",
            "ConditionalRequestConflict",
        ):
            raise ManifestConflict(
                f"the bucket's {STATE_KEY} changed before backup ({read.etag})"
            ) from exc
        raise
    return key


BACKUP_PREFIX = STATE_KEY + ".bak-"


@dataclass(frozen=True)
class Backup:
    """One `_state/manifest.db.bak-*` object; `mtime` is its LastModified."""

    key: str
    size: int
    mtime: float


def list_backups() -> list[Backup]:
    """Every state DB backup in the bucket, oldest first (read-only)."""
    found: list[Backup] = []
    client = s3()
    kwargs: dict[str, Any] = {"Bucket": BUCKET, "Prefix": BACKUP_PREFIX}
    while True:
        page = client.list_objects_v2(**kwargs)
        for obj in page.get("Contents", []):
            found.append(
                Backup(obj["Key"], int(obj["Size"]), obj["LastModified"].timestamp())
            )
        if not page.get("IsTruncated"):
            break
        kwargs["ContinuationToken"] = page["NextContinuationToken"]
    return sorted(found, key=lambda b: (b.mtime, b.key))


def plan_backup_prune(backups: list[Backup], keep: int) -> list[Backup]:
    """The backups to delete so only the newest `keep` remain, newest first.

    Pure: deciding is separate from deleting, so a dry run shows exactly what
    `delete_backups` would remove. At least one backup is always kept, and
    anything that is not a `.bak-` copy is refused rather than skipped."""
    if keep < 1:
        raise ValueError(f"keep must be at least 1, got {keep}")
    for backup in backups:
        if not backup.key.startswith(BACKUP_PREFIX):
            raise ValueError(f"{backup.key} is not a state DB backup")
    newest_first = sorted(backups, key=lambda b: (b.mtime, b.key), reverse=True)
    return newest_first[keep:]


def delete_backups(doomed: list[Backup]) -> None:
    if not doomed:
        return
    client = s3()
    for backup in doomed:
        if not backup.key.startswith(BACKUP_PREFIX):
            raise ValueError(f"{backup.key} is not a state DB backup")
        client.delete_object(Bucket=BUCKET, Key=backup.key)
        log(f"deleted {backup.key}")


def plan_restore() -> Path | None:
    """The DB to restore onto a fresh droplet (the bucket copy), or `None`."""
    WORK.mkdir(parents=True, exist_ok=True)
    fetched = WORK / "manifest.bucket.db"
    read = download_bucket_manifest(fetched)
    bucket = read.summary if read else None
    local_path = WORK / "manifest.db"
    local = None
    if local_path.exists() and local_path.stat().st_size:
        local = summarize_manifest(local_path)
    if not check_restore_sources(local, bucket):
        log("no manifest in the bucket; starting a fresh catalog")
        return None
    if local is not None and bucket is not None and bucket.ahead_of(local):
        log(
            f"ignoring the stale local manifest ({local}); restoring the bucket's ({bucket})"
        )
    return fetched


def snapshot_manifest(ip: str) -> Path | None:
    """Consistent-copy the SQLite manifest off the box and push it to Spaces."""
    WORK.mkdir(parents=True, exist_ok=True)
    local = WORK / "manifest.db"
    pulled = WORK / "manifest.snapshot.db"
    try:
        # sqlite3's backup API gives a consistent copy even with the uploader writing.
        ssh(
            ip,
            "python3 - <<'PY'\n"
            "import sqlite3\n"
            "src = sqlite3.connect('/var/lib/fbuild-mirror/manifest.db')\n"
            "dst = sqlite3.connect('/tmp/manifest-snapshot.db')\n"
            "src.backup(dst)\n"
            "dst.close(); src.close()\n"
            "PY\n",
            timeout=300,
        )
    except Exception as exc:  # a dying box may refuse; keep the last good copy
        log(f"WARNING manifest snapshot failed: {exc}")
        return None
    try:
        run(
            [
                "scp",
                "-i",
                str(SSH_KEY_PATH),
                *SSH_OPTS[2:],
                f"root@{ip}:/tmp/manifest-snapshot.db",
                str(pulled),
            ]
        )
    except Exception as exc:
        log(f"WARNING manifest download failed: {exc}")
        return None
    if pulled.stat().st_size == 0:
        log("WARNING manifest snapshot was empty")
        return None
    snapshot = summarize_manifest(pulled)
    read = download_bucket_manifest(WORK / "manifest.bucket.db")
    check_snapshot_upload(snapshot, read.summary if read else None)
    put_bucket_manifest(pulled, read)
    pulled.replace(local)
    log(f"manifest snapshot uploaded ({local.stat().st_size} bytes, {snapshot})")
    return local


def restore_manifest(ip: str, source: Path) -> None:
    raw = source.read_bytes()
    run(
        [
            "ssh",
            "-i",
            str(SSH_KEY_PATH),
            "-T",
            *SSH_OPTS,
            f"root@{ip}",
            "cat > /var/lib/fbuild-mirror/manifest.db",
        ],
        input_bytes=raw,
    )
    log(f"manifest restored on {ip} ({len(raw)} bytes from {source.name})")


def b64_payload(data: bytes, dest: str) -> str:
    import base64

    encoded = base64.b64encode(data).decode()
    return f"printf '%s' '{encoded}' | base64 -d > {dest}\n"


def _validate_unit_value(name: str, value: str) -> str:
    if any(ch in value for ch in ('"', "\n", "\r", "\\", "'")):
        raise ValueError(f"unsafe character in systemd unit env {name}")
    return value


def render_service_unit(
    user_agent: str,
    *,
    bucket: str | None = None,
    region: str | None = None,
    backend: str | None = None,
    endpoint: str | None = None,
    creds_remote: str = "/etc/fbuild-mirror/creds",
    account_id: str | None = None,
    no_acl: str | None = None,
    cache_control: str | None = None,
) -> str:
    """Render `/etc/systemd/system/fbuild-mirror.service` forwarding backend config."""
    eff_bucket = _validate_unit_value("FBUILD_MIRROR_BUCKET", bucket or BUCKET)
    eff_backend = _validate_unit_value(
        "FBUILD_ARTIFACT_BACKEND", (backend or BUCKET_BACKEND).strip().lower()
    )
    raw_region = region if region is not None else BUCKET_REGION
    eff_region = _validate_unit_value(
        "FBUILD_MIRROR_REGION",
        "auto"
        if mirror._is_r2_backend(eff_backend) and raw_region == "sfo3"
        else raw_region,
    )
    eff_endpoint = (endpoint if endpoint is not None else BUCKET_ENDPOINT).strip()
    if not eff_endpoint and mirror._is_r2_backend(eff_backend):
        # The local client also honours R2_ENDPOINT (env or creds file); the
        # droplet unit only reads FBUILD_MIRROR_ENDPOINT, so forward it (#2263).
        eff_endpoint = (
            mirror._creds_env_map(CREDS).get("R2_ENDPOINT")
            or os.environ.get("R2_ENDPOINT")
            or ""
        ).strip()
    eff_creds_remote = _validate_unit_value("FBUILD_MIRROR_CREDS", creds_remote)
    env_lines = [
        "Environment=PATH=/root/.local/bin:/usr/local/bin:/usr/bin:/bin",
        "Environment=FBUILD_MIRROR_STATE=/var/lib/fbuild-mirror",
        f"Environment=FBUILD_MIRROR_CREDS={eff_creds_remote}",
        f"Environment=FBUILD_ARTIFACT_BACKEND={eff_backend}",
        f"Environment=FBUILD_MIRROR_BUCKET={eff_bucket}",
        f"Environment=FBUILD_MIRROR_REGION={eff_region}",
    ]
    if eff_endpoint:
        env_lines.append(
            f'Environment="FBUILD_MIRROR_ENDPOINT={_validate_unit_value("FBUILD_MIRROR_ENDPOINT", eff_endpoint)}"'
        )
    eff_account = (
        account_id
        if account_id is not None
        else os.environ.get("CLOUDFLARE_ACCOUNT_ID", "").strip()
    )
    if eff_account:
        env_lines.append(
            f"Environment=CLOUDFLARE_ACCOUNT_ID={_validate_unit_value('CLOUDFLARE_ACCOUNT_ID', eff_account)}"
        )
    eff_no_acl = (
        no_acl
        if no_acl is not None
        else os.environ.get("FBUILD_MIRROR_NO_ACL", "").strip()
    )
    if eff_no_acl:
        env_lines.append(
            f"Environment=FBUILD_MIRROR_NO_ACL={_validate_unit_value('FBUILD_MIRROR_NO_ACL', eff_no_acl)}"
        )
    eff_cc = (
        cache_control
        if cache_control is not None
        else os.environ.get("FBUILD_MIRROR_CACHE_CONTROL", "").strip()
    )
    if eff_cc:
        env_lines.append(
            f'Environment="FBUILD_MIRROR_CACHE_CONTROL={_validate_unit_value("FBUILD_MIRROR_CACHE_CONTROL", eff_cc)}"'
        )
    env_lines.extend(
        [
            "Environment=FBUILD_MIRROR_CONCURRENCY=6",
            "Environment=UV_HTTP_TIMEOUT=120",
            f'Environment="{mirror.UA_ENV}={user_agent}"',
        ]
    )
    env_block = "\n".join(env_lines)
    return (
        "[Unit]\n"
        f"Description=fbuild open-source package mirror (PlatformIO registry -> {eff_backend} bucket {eff_bucket})\n"
        "After=network-online.target\n"
        "Wants=network-online.target\n\n"
        "[Service]\n"
        "Type=simple\n"
        f"{env_block}\n"
        "ExecStart=/root/.local/bin/uv run --quiet /opt/fbuild-mirror/mirror.py run\n"
        "Restart=always\n"
        "RestartSec=15\n"
        f"# mirror.py exits {mirror.EXIT_REFUSED} when the registry refuses the client; restarting\n"
        "# cannot fix that, and rotate.py stops on the marker file instead.\n"
        f"RestartPreventExitStatus={mirror.EXIT_REFUSED}\n"
        "StandardOutput=append:/var/log/fbuild-mirror.log\n"
        "StandardError=append:/var/log/fbuild-mirror.log\n\n"
        "[Install]\n"
        "WantedBy=multi-user.target\n"
    )


def provision(ip: str, source: Path | None, user_agent: str) -> None:
    setup = b64_payload(SCRIPT.read_bytes(), "/tmp/mirror.py")
    creds_remote = (
        "/etc/fbuild-mirror/creds.env"
        if CREDS.suffix == ".env"
        else "/etc/fbuild-mirror/spaces.json"
    )
    creds = b64_payload(CREDS.read_bytes(), creds_remote)
    unit = render_service_unit(user_agent, creds_remote=creds_remote)
    payload = (
        "set -euo pipefail\n"
        "export DEBIAN_FRONTEND=noninteractive\n"
        "install -d -m 755 /opt/fbuild-mirror /var/lib/fbuild-mirror\n"
        "install -d -m 700 /etc/fbuild-mirror\n"
        + setup
        + creds
        + f"chmod 600 {creds_remote}\n"
        "chmod 644 /tmp/mirror.py\n"
        "mv /tmp/mirror.py /opt/fbuild-mirror/mirror.py\n"
        "rm -f /var/lib/fbuild-mirror/quota_until\n"
        "if ! command -v uv >/dev/null; then curl -LsSf https://astral.sh/uv/install.sh | sh -s -- -q; fi\n"
        "if ! swapon --show | grep -q swap; then fallocate -l 2G /swapfile && chmod 600 /swapfile"
        " && mkswap -q /swapfile && swapon /swapfile && echo '/swapfile none swap sw 0 0' >> /etc/fstab; fi\n"
        f"cat > /etc/systemd/system/fbuild-mirror.service <<'UNIT'\n{unit}UNIT\n"
        "systemctl daemon-reload\n"
    )
    ssh(ip, payload)
    # Restore the manifest BEFORE the service starts so the two never race on the DB.
    if source is not None:
        restore_manifest(ip, source)
    ssh(
        ip,
        "systemctl enable fbuild-mirror.service\n"
        "systemctl restart fbuild-mirror.service\n"
        "sleep 12\n"
        "systemctl is-active fbuild-mirror.service\n",
    )


PROBE = r"""
python3 - <<'PY'
import json, os, sqlite3
db = "/var/lib/fbuild-mirror/manifest.db"
out = {"quota": os.path.exists("/var/lib/fbuild-mirror/quota_until")}
if os.path.exists("/var/lib/fbuild-mirror/registry_refused"):
    out["refused"] = open("/var/lib/fbuild-mirror/registry_refused").read()[:400]
try:
    c = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=20)
    out["state"] = dict(c.execute("select state, count(*) from files group by state").fetchall())
    out["bytes_done"] = c.execute("select coalesce(sum(size),0) from files where state='done'").fetchone()[0]
except Exception as exc:
    out["error"] = str(exc)
print(json.dumps(out))
PY
"""


def probe(ip: str) -> dict[str, Any] | None:
    try:
        raw = ssh(ip, PROBE, timeout=120).strip().splitlines()
    except Exception:  # unreachable box == rotate
        return None
    for line in reversed(raw):
        line = line.strip()
        if line.startswith("{"):
            try:
                return json.loads(line)
            except json.JSONDecodeError:
                return None
    return None


def write_status(**fields: Any) -> None:
    STATUS.write_text(json.dumps(fields, indent=1, sort_keys=True))


def _start_droplet(user_agent: str) -> tuple[int, str] | None:
    """Create and provision a fresh droplet; `None` if it had to be destroyed."""
    # Decide what to restore before paying for a droplet: a conflict stops here.
    source = plan_restore()
    drip = create_droplet()
    did, ip = int(drip["id"]), public_ip(drip)
    for attempt in range(2):
        try:
            wait_for_ssh(ip)
            # Restore the manifest whenever a snapshot exists (i.e. not the very
            # first droplet), then resume where the last box stopped.
            provision(ip, source, user_agent)
            return did, ip
        except Exception as exc:
            log(f"provision attempt {attempt + 1} failed on droplet {did}: {exc}")
            time.sleep(30)
    log(f"giving up on droplet {did}; rotating")
    destroy_droplet(did)
    return None


def _record_progress(
    ip: str, did: int, rotations: int, info: dict[str, Any]
) -> tuple[int, int, int]:
    states = info.get("state") or {}
    done = int(states.get("done", 0))
    pending = int(states.get("pending", 0))
    error = int(states.get("error", 0))
    write_status(
        ip=ip,
        droplet_id=did,
        rotations=rotations,
        phase="monitoring",
        done=done,
        pending=pending,
        error=error,
        bytes_done=info.get("bytes_done", 0),
        quota=bool(info.get("quota")),
    )
    log(
        f"progress done={done} pending={pending} error={error} {(info.get('bytes_done') or 0) / 1e9:.2f}GB"
    )
    return done, pending, error


def stall_action(unchanged: int, restarted: bool) -> str | None:
    """`"restart"` / `"rotate"` once progress has stalled for long enough."""
    if unchanged >= 3 and not restarted:
        return "restart"
    if unchanged >= 6:
        return "rotate"
    return None


def _monitor(ip: str, did: int, rotations: int) -> str | None:
    """Watch one droplet: `"complete"`, `"capped"` (rotate it), `"refused"`
    (stop: a new IP will not help), or `None` (still healthy)."""
    last_seen: tuple[int, int, int] | None = None
    unchanged = 0
    restarted = False
    for _ in range(600):
        info = probe(ip)
        if info is None:
            log("droplet unreachable; rotating")
            return "capped"
        done, pending, error = now_seen = _record_progress(ip, did, rotations, info)
        if pending == 0 and error == 0 and done > 0:
            log("catalog fully mirrored — finishing")
            snapshot_manifest(ip)
            destroy_droplet(did)
            write_status(phase="complete", done=done, ip=ip)
            return "complete"
        if info.get("refused"):
            log(f"REGISTRY REFUSED THE MIRROR CLIENT; stopping: {info['refused']}")
            return "refused"
        if info.get("quota"):
            log("quota exhausted on this droplet; rotating")
            return "capped"
        unchanged = unchanged + 1 if now_seen == last_seen else 0
        last_seen = now_seen
        action = stall_action(unchanged, restarted)
        if action == "restart":
            # A process parked in a long sleep looks identical to a healthy one
            # from the outside; bounce the unit before spending a rotation.
            log("no progress for 3 probes; restarting the uploader service")
            ssh(ip, "systemctl restart fbuild-mirror.service\n", timeout=120)
            restarted = True
            unchanged = 0
        elif action == "rotate":
            log("still no progress after a restart; rotating")
            return "capped"
        time.sleep(60)
    return None


def full_pass_user_agent(
    env: Mapping[str, str], cargo_toml: Path = mirror.REPO_CARGO_TOML
) -> str:
    """The UA for a full pass: `FBUILD_MIRROR_UA`, which must be set explicitly.

    The CDN refused the `fbuild-mirror` UA after a ~102 GB pass. Running the
    next bulk pass under fbuild's production UA by default would risk the same
    refusal for every real fbuild client's registry fallback, so the operator
    has to choose the string. The small incremental pass (`update.py`) keeps
    the production default (FastLED/fbuild#2040)."""
    if not env.get(mirror.UA_ENV, "").strip():
        raise ValueError(
            f"a full pass needs {mirror.UA_ENV} set explicitly; it does not default"
            " to fbuild's production User-Agent, which real clients depend on"
            " (`--print-user-agent` prints that default)"
        )
    return mirror.resolve_user_agent(env, cargo_toml)


def _preflight() -> str | None:
    """Handle the read-only flags; the UA to run with, or `None` when done."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--status", action="store_true")
    ap.add_argument("--print-user-agent", action="store_true")
    args = ap.parse_args()
    if args.status:
        print(STATUS.read_text() if STATUS.exists() else "no status yet")
        return None
    if args.print_user_agent:
        print(mirror.resolve_user_agent(os.environ))
        return None
    try:
        user_agent = full_pass_user_agent(os.environ)
    except ValueError as exc:
        raise SystemExit(f"error: {exc}") from exc
    if not SSH_KEY_ID:
        raise SystemExit("set FBUILD_MIRROR_SSH_KEY_ID (doctl compute ssh-key list)")
    return user_agent


def main() -> int:
    user_agent = _preflight()
    if user_agent is None:
        return 0
    LOCAL_DIR.mkdir(parents=True, exist_ok=True)
    WORK.mkdir(parents=True, exist_ok=True)
    rotations = 0
    while rotations <= MAX_ROTATIONS:
        live = droplets()
        if live:
            did, ip = int(live[0]["id"]), public_ip(live[0])
            if not ip:
                log(f"droplet {did} has no public IP yet; waiting")
                time.sleep(20)
                continue
            reason = adoption_mismatch(droplet_backend(ip), BUCKET_BACKEND)
            if reason is not None:
                log(reason)
                write_status(
                    phase="backend-mismatch", droplet_id=did, rotations=rotations
                )
                return 2
        else:
            started = _start_droplet(user_agent)
            if started is None:
                rotations += 1
                continue
            did, ip = started
        write_status(ip=ip, droplet_id=did, rotations=rotations, phase="monitoring")
        log(f"monitoring droplet {did} at {ip}")
        outcome = _monitor(ip, did, rotations)
        if outcome == "complete":
            return 0
        if outcome in ("capped", "refused"):
            snapshot_manifest(ip)
            destroy_droplet(did)
            if outcome == "refused":
                write_status(phase="refused", rotations=rotations)
                return mirror.EXIT_REFUSED
            rotations += 1
            write_status(phase="rotating", rotations=rotations)
        # None: long-running, healthy box: keep monitoring.
    log("rotation budget exhausted")
    return 1


if __name__ == "__main__":
    sys.exit(main())
