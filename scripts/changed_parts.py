#!/usr/bin/env python3
"""Say which parts of the project a change can affect, for CI to test.

Reads changed paths, one per line, and prints `rust=`, `web=` and `desktop=`, the
systems to test the desktop app on. A path that is not known to be documentation,
the web client or the desktop app counts as Rust, which tests everything, so a new
kind of file is tested until it is listed here.
"""
import json
import re
import sys

# No test reads these.
DOCS = re.compile(r"[^/]+\.md|LICENSE|docs/.*|remote/README\.md")
# The web client and the tests that only it is run by.
WEB = re.compile(
    r"web/.*|remote/web/.*|tests/(web|browser)/.*|(jest|playwright)\.config\.cjs|package(-lock)?\.json"
)
DESKTOP = re.compile(r"(tests/)?desktop/.*")
SYSTEMS = ["ubuntu-latest", "macos-latest", "windows-latest"]


def parts(paths):
    affecting = [path for path in paths if path and not DOCS.fullmatch(path)]
    own = any(DESKTOP.fullmatch(path) for path in affecting)
    rust = any(not WEB.fullmatch(path) and not DESKTOP.fullmatch(path) for path in affecting)
    return {
        "rust": rust,
        # Jest also tests the script that the desktop app puts in a preview.
        "web": bool(affecting),
        # The app is built on the other crates: one system shows that it still is.
        "desktop": SYSTEMS if own else SYSTEMS[:1] if rust else [],
    }


if __name__ == "__main__":
    for name, affected in parts(sys.stdin.read().splitlines()).items():
        print(f"{name}={json.dumps(affected)}")
