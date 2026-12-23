#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# ///
"""Delete GitHub Actions cache entries nothing can use any more.

GitHub's cache cap is enforced by *eviction at save time*: an entry is dropped
only when a newer save pushes the repository over its budget. A repo whose
workflows moved their build caches to the shared S3 tier therefore keeps every
old entry forever -- measured on `FastLED/fbuild` 5.5 h after that migration
landed (#2500 offloaded 9 workflows to the Spaces bucket): usage was still
9.55 GiB across 31 entries, i.e. the >4 GiB acceptance criterion of
FastLED/fbuild#2412 cannot be reached by waiting for a "janitor cycle".

Nothing in-repo could delete an entry, so this is the owner: it reads the live
cache list, selects entries that are (a) older than `--min-age-hours` since
either creation or last access, and (b) matched by a key prefix, then deletes
oldest-accessed first until the projected usage is under `--target-gib` (or
`--max-delete` is reached).

Default is a DRY RUN. `--apply` is the only way to delete. `--min-age-hours`
defaults to 12 precisely so a cache a running job just touched is never in
scope; a live release batch keeps a dozen entries warm at any moment.

Usage:
    uv run ci/prune_actions_caches.py                      # plan only
    uv run ci/prune_actions_caches.py --target-gib 4 --apply
    uv run ci/prune_actions_caches.py --prefix fbuild- --json
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import subprocess
import sys
from datetime import UTC, datetime, timedelta

MIB = 1024.0 * 1024.0
GIB = 1024.0 * MIB


@dataclasses.dataclass(frozen=True)
class CacheEntry:
    """One GitHub Actions cache entry, as the API reports it."""

    id: int
    key: str
    size_bytes: int
    created_at: datetime
    last_accessed_at: datetime

    @property
    def size_mib(self) -> float:
        return self.size_bytes / MIB


def parse_timestamp(text: str) -> datetime:
    """Parse GitHub's ISO-8601 timestamps (always UTC, `Z` suffix)."""
    return datetime.fromisoformat(text.replace("Z", "+00:00")).astimezone(UTC)


def parse_caches(payload: dict) -> list[CacheEntry]:
    """Every entry in an `actions/caches` response body."""
    entries = []
    for raw in payload.get("actions_caches") or []:
        entries.append(
            CacheEntry(
                id=int(raw["id"]),
                key=str(raw["key"]),
                size_bytes=int(raw["size_in_bytes"]),
                created_at=parse_timestamp(str(raw["created_at"])),
                last_accessed_at=parse_timestamp(str(raw["last_accessed_at"])),
            )
        )
    return entries


def total_bytes(entries: list[CacheEntry]) -> int:
    return sum(entry.size_bytes for entry in entries)


def age_hours(entry: CacheEntry, now: datetime) -> float:
    """Hours since the cache was last touched (accessed or created)."""
    touched = max(entry.last_accessed_at, entry.created_at)
    return (now - touched).total_seconds() / 3600.0


def select_prunable(
    entries: list[CacheEntry],
    *,
    prefixes: tuple[str, ...],
    keep: re.Pattern[str] | None,
    min_age_hours: float,
    now: datetime,
) -> list[CacheEntry]:
    """Entries old enough, prefix-matched, and not protected by `keep`.

    Sorted oldest-access first: the entry a job has not touched for longest is
    the one worth losing, and it makes `--max-delete` deterministic.
    """
    selected = []
    for entry in entries:
        if keep is not None and keep.search(entry.key):
            continue
        if prefixes and not any(entry.key.startswith(p) for p in prefixes):
            continue
        if age_hours(entry, now) < min_age_hours:
            continue
        selected.append(entry)
    return sorted(selected, key=lambda e: (e.last_accessed_at, e.id))


def plan_deletions(
    candidates: list[CacheEntry],
    *,
    usage_bytes: int,
    target_gib: float | None,
    max_delete: int | None,
) -> list[CacheEntry]:
    """The prefix of `candidates` worth deleting, in deletion order.

    Without `--target-gib` every candidate is in scope (subject to
    `--max-delete`); with it, stop as soon as the projected usage is under the
    budget. Deleting past the target would only throw away warm caches.
    """
    budget = None if target_gib is None else int(target_gib * GIB)
    plan: list[CacheEntry] = []
    remaining = usage_bytes
    for entry in candidates:
        if max_delete is not None and len(plan) >= max_delete:
            break
        if budget is not None and remaining <= budget:
            break
        plan.append(entry)
        remaining -= entry.size_bytes
    return plan


def _gh_json(args: list[str]) -> dict:
    proc = subprocess.run(["gh", "api", *args], capture_output=True, text=True)
    if proc.returncode != 0:
        raise SystemExit(f"gh api failed: {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def fetch_caches(repo: str) -> dict:
    """Every cache entry of `repo`, across pages of the `actions/caches` list."""
    first = _gh_json([f"repos/{repo}/actions/caches?per_page=100"])
    entries = list(first.get("actions_caches") or [])
    total = int(first.get("total_count") or len(entries))
    page = 2
    while len(entries) < total:
        payload = _gh_json([f"repos/{repo}/actions/caches?per_page=100&page={page}"])
        chunk = payload.get("actions_caches") or []
        if not chunk:
            break
        entries.extend(chunk)
        page += 1
    return {"actions_caches": entries}


def delete_cache(repo: str, entry: CacheEntry) -> str:
    """Delete one entry; return `gh`'s error text, empty on success."""
    proc = subprocess.run(
        ["gh", "api", "-X", "DELETE", f"repos/{repo}/actions/caches/{entry.id}"],
        capture_output=True,
        text=True,
    )
    return "" if proc.returncode == 0 else proc.stderr.strip() or "gh exited nonzero"


def render_plan(
    entries: list[CacheEntry], plan: list[CacheEntry], *, now: datetime
) -> str:
    """The human-readable inventory plus the deletion plan."""
    lines = [
        f"{len(entries)} cache entries, {total_bytes(entries) / GIB:.2f} GiB",
        "",
        f"{'action'}  {'MiB':>8}  {'age(h)':>7}  key",
    ]
    doomed = {entry.id for entry in plan}
    for entry in sorted(entries, key=lambda e: -e.size_bytes):
        action = "DELETE" if entry.id in doomed else "keep  "
        lines.append(
            f"{action}  {entry.size_mib:8.1f}  {age_hours(entry, now):7.1f}  {entry.key}"
        )
    if plan:
        freed = sum(entry.size_bytes for entry in plan)
        projected = (total_bytes(entries) - freed) / GIB
        lines += [
            "",
            f"would free {freed / GIB:.2f} GiB, projected {projected:.2f} GiB",
        ]
    return "\n".join(lines)


def over_budget_without_candidates(
    entries: list[CacheEntry],
    *,
    prefixes: tuple[str, ...],
    keep: re.Pattern[str] | None,
    min_age_hours: float,
    target_gib: float | None,
    now: datetime,
) -> str:
    """Explain a mutating sweep that is over budget but has nothing to delete.

    A green `--apply` run is indistinguishable from a quiet one: when every
    entry is younger than `--min-age-hours` the plan is empty and `main`
    returns 0 while usage stays far above the budget. Measured on
    `FastLED/fbuild` 2026-12-23: the 06:23 UTC sweep reported "87 cache
    entries, 9.65 GiB" with zero `DELETE` rows -- the oldest entry was 9.9 h
    old, i.e. inside the 12 h guard, so the 4 GiB policy read as enforced
    while the repo sat at 9.03 GiB sixteen hours later.

    Returns an empty string when there is nothing to warn about: the repo is
    inside the budget, or a candidate the sweep *could* have deleted exists.
    """
    if target_gib is None or not entries:
        return ""
    budget = int(target_gib * GIB)
    usage = total_bytes(entries)
    if usage <= budget:
        return ""
    candidates = select_prunable(
        entries,
        prefixes=prefixes,
        keep=keep,
        min_age_hours=min_age_hours,
        now=now,
    )
    if candidates:
        return ""
    ages = [age_hours(entry, now) for entry in entries]
    crossing = now + timedelta(hours=min(min_age_hours - age for age in ages))
    return (
        f"WARNING: {usage / GIB:.2f} GiB is over the {target_gib:.2f} GiB budget,"
        f" but none of the {len(entries)} entries is older than"
        f" {min_age_hours:.1f} h (oldest {max(ages):.1f} h): the first becomes"
        f" eligible at {crossing.strftime('%Y-%m-%dT%H:%MZ')}. The sweep is a"
        " no-op until then -- raise the cadence in cache-budget.yml or lower"
        " --min-age-hours."
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default="FastLED/fbuild", help="owner/name")
    parser.add_argument(
        "--prefix",
        action="append",
        default=None,
        help="only keys starting with this prefix (repeatable; default: all)",
    )
    parser.add_argument(
        "--keep", default=None, help="regex; matching keys are never deleted"
    )
    parser.add_argument(
        "--min-age-hours",
        type=float,
        default=12.0,
        help="never touch an entry read or written more recently than this",
    )
    parser.add_argument(
        "--target-gib",
        type=float,
        default=None,
        help="stop deleting once the projected usage is under this",
    )
    parser.add_argument(
        "--max-delete", type=int, default=None, help="delete at most N entries"
    )
    parser.add_argument(
        "--apply", action="store_true", help="actually delete (default: dry run)"
    )
    parser.add_argument("--json", action="store_true", help="machine-readable plan")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    now = datetime.now(UTC)
    entries = parse_caches(fetch_caches(args.repo))
    candidates = select_prunable(
        entries,
        prefixes=tuple(args.prefix or ()),
        keep=re.compile(args.keep) if args.keep else None,
        min_age_hours=args.min_age_hours,
        now=now,
    )
    plan = plan_deletions(
        candidates,
        usage_bytes=total_bytes(entries),
        target_gib=args.target_gib,
        max_delete=args.max_delete,
    )

    # A mutating sweep that deletes nothing is still a green run: say why.
    if args.apply and not plan:
        warning = over_budget_without_candidates(
            entries,
            prefixes=tuple(args.prefix or ()),
            keep=re.compile(args.keep) if args.keep else None,
            min_age_hours=args.min_age_hours,
            target_gib=args.target_gib,
            now=now,
        )
        if warning:
            print(warning, file=sys.stderr)

    if args.json:
        print(
            json.dumps(
                {
                    "repo": args.repo,
                    "usage_bytes": total_bytes(entries),
                    "entries": len(entries),
                    "delete": [
                        {"id": e.id, "key": e.key, "size_bytes": e.size_bytes}
                        for e in plan
                    ],
                },
                indent=2,
            )
        )
    else:
        print(render_plan(entries, plan, now=now))

    if not args.apply or not plan:
        return 0

    failures = 0
    for entry in plan:
        error = delete_cache(args.repo, entry)
        if error:
            failures += 1
            print(f"FAILED {entry.key}: {error}", file=sys.stderr)
        else:
            print(f"deleted {entry.size_mib:.1f} MiB  {entry.key}")
    remaining = parse_caches(fetch_caches(args.repo))
    print(f"now {total_bytes(remaining) / GIB:.2f} GiB, {len(remaining)} entries")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
