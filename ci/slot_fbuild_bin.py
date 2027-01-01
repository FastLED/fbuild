#!/usr/bin/env python3
"""Keep the shared `fbuild` artifact on a self-hosted slot between board jobs.

Every board job downloads the same artifact of one nightly-platforms.yml run.
On the self-hosted pool that took 58-274 s a job (4 s on a GitHub runner), and
was about half of a sweep's runner time. A slot keeps the zip it downloaded and
the next board job on that slot reads it from disk.

The zip is used only if its SHA-256 equals the digest GitHub reports for the
artifact, checked on a private copy, so a changed file on the shared disk is
never executed. Any failure exits non-zero and the workflow falls back to
actions/download-artifact. Standard library only.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import sys
import urllib.error
import urllib.request
import zipfile
from dataclasses import dataclass
from pathlib import Path

API = "https://api.github.com"
KEEP = 2


@dataclass(frozen=True)
class Artifact:
    digest: str
    url: str


def parse_artifact(body: bytes) -> Artifact:
    """The one artifact of a `runs/<id>/artifacts?name=` answer."""
    artifacts = json.loads(body)["artifacts"]
    if len(artifacts) != 1:
        raise LookupError(f"{len(artifacts)} artifacts match, expected one")
    found = artifacts[0]
    return Artifact(str(found.get("digest") or ""), str(found["archive_download_url"]))


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _request(url: str, token: str) -> urllib.request.Request:
    return urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
        },
    )


def find_artifact(repo: str, run_id: str, name: str, token: str) -> Artifact:
    url = f"{API}/repos/{repo}/actions/runs/{run_id}/artifacts?name={name}"
    with urllib.request.urlopen(_request(url, token), timeout=60) as response:
        return parse_artifact(response.read())


def download(url: str, token: str, target: Path) -> None:
    """Fetch an artifact zip. The storage URL it redirects to gets no token."""
    try:
        urllib.request.build_opener(_NoRedirect).open(
            _request(url, token), timeout=60
        ).close()
        raise LookupError("the artifact URL did not redirect")
    except urllib.error.HTTPError as redirect:
        if redirect.code not in (301, 302, 303, 307):
            raise
        location = redirect.headers["Location"]
    with urllib.request.urlopen(location, timeout=120) as response:
        with target.open("wb") as out:
            shutil.copyfileobj(response, out, 1 << 20)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return "sha256:" + digest.hexdigest()


def fetch(artifact: Artifact, cache: Path, work: Path, dest: Path, downloader) -> bool:
    """Unpack `artifact` into `dest`. Returns True when the slot already had it."""
    digest = artifact.digest
    if not digest.startswith("sha256:"):
        raise LookupError("the artifact has no sha256 digest")
    cache.mkdir(parents=True, exist_ok=True)
    entry = cache / f"{digest.removeprefix('sha256:')}.zip"
    private = work / "fbuild-bin.zip"
    hit = False
    if entry.is_file():
        shutil.copyfile(entry, private)
        hit = sha256(private) == digest
    if not hit:
        downloader(artifact.url, private)
        if sha256(private) != digest:
            raise ValueError("the downloaded artifact does not match its digest")
        partial = entry.with_suffix(f".{os.getpid()}.part")
        shutil.copyfile(private, partial)
        os.replace(partial, entry)
    os.utime(entry)
    dest.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(private) as archive:
        archive.extractall(dest)
    private.unlink()
    for old in sorted(cache.glob("*.zip"), key=lambda p: p.stat().st_mtime)[:-KEEP]:
        old.unlink(missing_ok=True)
    return hit


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--work", required=True, type=Path)
    parser.add_argument("--dest", required=True, type=Path)
    args = parser.parse_args()
    token = os.environ["GH_TOKEN"]
    artifact = find_artifact(args.repo, args.run_id, args.name, token)
    hit = fetch(
        artifact,
        args.cache,
        args.work,
        args.dest,
        lambda url, target: download(url, token, target),
    )
    print(f"{args.name}: {'reused from this slot' if hit else 'downloaded'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
