#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# ///
"""SessionStart hook: captures repo state fingerprint.

Saves a fingerprint of the current git status so the Stop hook
can determine whether any changes were made during this session.

Exit codes:
  0 - Always succeeds
"""

import hashlib
import json
import subprocess
import sys
from pathlib import Path

SCRIPT_DIR = Path(__file__).parent.resolve()
PROJECT_ROOT = SCRIPT_DIR.parent.parent
SESSION_FINGERPRINT_FILE = PROJECT_ROOT / ".cache" / "session_fingerprint.json"


def run_cmd(cmd):
    """Run a command rooted at PROJECT_ROOT.

    FastLED/fbuild#812: 60-second watchdog. A stuck filesystem can wedge
    `git status` on Windows; without the cap the SessionStart hook
    would silently hang the entire session.
    """
    return subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        cwd=str(PROJECT_ROOT),
        timeout=60,
    )


def get_current_fingerprint():
    """Get MD5 fingerprint of current git status."""
    result = run_cmd(["git", "status", "--porcelain"])
    if result.returncode != 0 or not result.stdout.strip():
        return None
    return hashlib.md5(result.stdout.encode()).hexdigest()


def save_session_fingerprint(fingerprint):
    SESSION_FINGERPRINT_FILE.parent.mkdir(parents=True, exist_ok=True)
    SESSION_FINGERPRINT_FILE.write_text(
        json.dumps(
            {
                "fingerprint": fingerprint,
                "description": "Captured at session start",
            }
        )
    )


def cleanup_session_markers():
    """Remove markers from previous session."""
    review_marker = PROJECT_ROOT / ".cache" / "code_review_done"
    if review_marker.exists():
        review_marker.unlink()


def main():
    cleanup_session_markers()
    fingerprint = get_current_fingerprint()
    if fingerprint is None:
        if SESSION_FINGERPRINT_FILE.exists():
            SESSION_FINGERPRINT_FILE.unlink()
        return 0
    save_session_fingerprint(fingerprint)
    return 0


if __name__ == "__main__":
    sys.exit(main())
