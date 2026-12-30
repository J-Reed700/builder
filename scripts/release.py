#!/usr/bin/env python3
"""Prepare the desktop app's files for a GitHub release.

    release.py check TAG          fail unless both workspaces have the tag's version
    release.py collect FROM TO    copy a build's installers to names that never change
    release.py manifest TAG DIR   write latest.json, which installed apps read to update
"""
import json
import os
from pathlib import Path
import re
import shutil
import sys

ROOT = Path(__file__).resolve().parents[1]
MANIFESTS = [ROOT / "Cargo.toml", ROOT / "desktop/Cargo.toml"]

# What `tauri build` leaves in its bundle folder, and what a release calls it.
FILES = {
    "dmg/*.dmg": "Buildog-macOS.dmg",
    "macos/*.app.tar.gz": "Buildog-macOS.app.tar.gz",
    "nsis/*-setup.exe": "Buildog-Windows.exe",
    "appimage/*.AppImage": "Buildog-Linux.AppImage",
    "deb/*.deb": "Buildog-Linux.deb",
}
# The file each kind of installed app updates from.
UPDATES = {
    "darwin-aarch64": "Buildog-macOS.app.tar.gz",
    "windows-x86_64": "Buildog-Windows.exe",
    "linux-x86_64": "Buildog-Linux.AppImage",
    "linux-x86_64-deb": "Buildog-Linux.deb",
}


def version_of(manifest):
    return re.search(r'^version = "(.+)"$', manifest.read_text(), re.MULTILINE)[1]


def check(tag, manifests=MANIFESTS):
    for manifest in manifests:
        version = version_of(manifest)
        if tag != f"v{version}":
            sys.exit(f"The tag is {tag}, but {manifest} has version {version}.")


def collect(bundles, release):
    release.mkdir(parents=True, exist_ok=True)
    for pattern, name in FILES.items():
        for file in bundles.glob(pattern):
            shutil.copyfile(file, release / name)
            signature = Path(f"{file}.sig")
            if signature.exists():
                shutil.copyfile(signature, release / f"{name}.sig")


def manifest(tag, release, repository):
    """The signatures move into the manifest, so their files are removed."""
    address = f"https://github.com/{repository}/releases/download/{tag}"
    platforms = {}
    for platform, name in UPDATES.items():
        signature = release / f"{name}.sig"
        platforms[platform] = {"url": f"{address}/{name}", "signature": signature.read_text()}
        signature.unlink()
    value = {"version": tag.removeprefix("v"), "platforms": platforms}
    (release / "latest.json").write_text(json.dumps(value, indent=2) + "\n")


def main():
    match sys.argv[1:]:
        case ["check", tag]:
            check(tag)
        case ["collect", bundles, release]:
            collect(Path(bundles), Path(release))
        case ["manifest", tag, release]:
            manifest(tag, Path(release), os.environ["GITHUB_REPOSITORY"])
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main()
