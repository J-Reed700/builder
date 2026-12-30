#!/usr/bin/env python3
"""Start the real desktop app and wait for its pages to load.

Usage: smoke.py path/to/builder-desktop. Uses a temporary home, and no model.
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

TIMEOUT = 60


def main():
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
        root = Path(folder).resolve()
        projects = [root / "one", root / "two"]
        for path in [root / "home", *projects]:
            path.mkdir()
        environment = {**os.environ, "BUILDER_HOME": str(root / "home")}
        lines = []

        def start(project):
            return subprocess.Popen(
                [binary, project], cwd=root, env=environment, text=True, encoding="utf-8",
                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
            )

        def opened(project):
            deadline = time.monotonic() + TIMEOUT
            while not any(line.startswith("Opened ") and line.strip().endswith(project.name) for line in lines):
                if app.poll() is not None or time.monotonic() > deadline:
                    sys.exit(f"{project.name} did not open (exit code {app.poll()}):\n{''.join(lines)}")
                time.sleep(0.1)

        app = start(projects[0])
        threading.Thread(target=lambda: lines.extend(app.stderr), daemon=True).start()
        try:
            opened(projects[0])
            # A second start hands its folder to the first and quits.
            second = start(projects[1])
            _, said = second.communicate(timeout=TIMEOUT)
            if second.returncode:
                sys.exit(f"The second start failed ({second.returncode}):\n{said}")
            opened(projects[1])
        finally:
            app.kill()
            app.wait()
    print("Desktop smoke test passed: the app opened two projects in one process.")


if __name__ == "__main__":
    main()
