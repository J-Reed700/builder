#!/usr/bin/env python3
"""Say which parts of the project a change can affect, for CI to test.

Reads changed paths, one per line, and prints `rust=` and `web=`. A path that is
not known to be documentation or the web client counts as Rust, which tests
everything, so a new kind of file is tested until it is listed here.
"""
import re
import sys

# No test reads these.
DOCS = re.compile(r"[^/]+\.md|LICENSE|docs/.*|remote/README\.md")
# The web client and the tests that only it is run by.
WEB = re.compile(
    r"remote/web/.*|tests/(web|browser)/.*|(jest|playwright)\.config\.cjs|package(-lock)?\.json"
)


def parts(paths):
    affecting = [path for path in paths if path and not DOCS.fullmatch(path)]
    return {
        "rust": any(not WEB.fullmatch(path) for path in affecting),
        "web": bool(affecting),
    }


if __name__ == "__main__":
    for name, affected in parts(sys.stdin.read().splitlines()).items():
        print(f"{name}={str(affected).lower()}")
