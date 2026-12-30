"""Installed apps update from what this script writes."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("release", ROOT / "scripts/release.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)

BUILT = [
    "dmg/Buildog_1.2.3_aarch64.dmg",
    "macos/Buildog.app.tar.gz",
    "nsis/Buildog_1.2.3_x64-setup.exe",
    "appimage/Buildog_1.2.3_amd64.AppImage",
    "deb/Buildog_1.2.3_amd64.deb",
]


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)

    def build(self):
        for name in BUILT:
            file = self.folder / "bundle" / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(name)
            if not name.endswith(".dmg"):
                Path(f"{file}.sig").write_text(f"signature of {name}")
        release.collect(self.folder / "bundle", self.folder / "release")
        return self.folder / "release"

    def test_every_update_is_a_file_of_the_release_with_its_own_signature(self):
        out = self.build()
        release.manifest("v1.2.3", out, "owner/project")
        latest = json.loads((out / "latest.json").read_text())
        self.assertEqual(latest["version"], "1.2.3")
        self.assertEqual(set(latest["platforms"]), set(release.UPDATES))
        for platform in latest["platforms"].values():
            address, name = platform["url"].rsplit("/", 1)
            self.assertEqual(address, "https://github.com/owner/project/releases/download/v1.2.3")
            self.assertEqual(platform["signature"], f"signature of {(out / name).read_text()}")
        self.assertEqual({f.name for f in out.iterdir()}, {*release.FILES.values(), "latest.json"})

    def test_a_missing_signature_stops_the_release(self):
        out = self.build()
        (out / "Buildog-Windows.exe.sig").unlink()
        with self.assertRaises(FileNotFoundError):
            release.manifest("v1.2.3", out, "owner/project")

    def test_the_tag_has_the_version_of_both_workspaces(self):
        manifest = self.folder / "Cargo.toml"
        manifest.write_text('[package]\nname = "x"\nversion = "1.2.3"\n[dependencies]\n')
        release.check("v1.2.3", [manifest])
        with self.assertRaises(SystemExit):
            release.check("v1.2.4", [manifest])
        self.assertEqual(*map(release.version_of, release.MANIFESTS))

    def test_the_readme_links_to_files_of_a_release(self):
        readme = (ROOT / "README.md").read_text()
        for name in release.FILES.values():
            if not name.endswith(".app.tar.gz"):
                self.assertIn(f"/releases/latest/download/{name}", readme)


if __name__ == "__main__":
    unittest.main()
