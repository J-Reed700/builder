"""CI may only skip a test that a change cannot affect."""
import importlib.util
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("changed_parts", ROOT / "scripts/changed_parts.py")
changed = importlib.util.module_from_spec(spec)
spec.loader.exec_module(changed)

EVERYTHING = {"rust": True, "web": True, "desktop": ["ubuntu-latest"]}
WEB_ONLY = {"rust": False, "web": True, "desktop": []}
NOTHING = {"rust": False, "web": False, "desktop": []}


class ChangedPartsTests(unittest.TestCase):
    def test_documentation_alone_affects_nothing(self):
        self.assertEqual(changed.parts(["README.md", "docs/CLI_GUIDE.md", "remote/README.md", "LICENSE"]), NOTHING)
        self.assertEqual(changed.parts([]), NOTHING)

    def test_the_web_client_alone_affects_the_web_tests(self):
        for path in ["web/src/mission-control/MissionControlApp.tsx", "remote/web/js/app.js", "tests/web/runs.test.cjs", "tests/browser/build.cjs", "package-lock.json"]:
            self.assertEqual(changed.parts([path, "README.md"]), WEB_ONLY, path)

    def test_the_desktop_app_is_tested_on_every_system(self):
        for path in ["desktop/src/main.rs", "desktop/Cargo.lock", "tests/desktop/smoke.py"]:
            for other, rust in [("README.md", False), ("remote/web/style.css", False), ("src/main.rs", True)]:
                self.assertEqual(
                    changed.parts([path, other]), {"rust": rust, "web": True, "desktop": changed.SYSTEMS}, path)

    def test_anything_else_affects_everything(self):
        for path in [
            "src/main.rs", "crates/builder-app/src/lib.rs", "tests/cli/commands.rs", "Cargo.lock",
            ".github/workflows/ci.yml", "scripts/coverage.py", "eval/retrieval/cases.json",
            "crates/builder-app/NOTES.md", "tests/webhook.rs", "src/desktop/mod.rs", "remote/webview.rs", "new-kind-of-file",
        ]:
            self.assertEqual(changed.parts(["docs/TESTING.md", "remote/web/style.css", path]), EVERYTHING, path)


if __name__ == "__main__":
    unittest.main()
