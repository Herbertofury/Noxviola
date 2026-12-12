"""Process-level tests for deployment-free SDK qualification."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tools/check_browser_sdk.py"
PIN = json.loads((ROOT / "docs/sdk/host-v1.json").read_text(encoding="utf-8"))
URL = "https://github.com/Herbertofury/Noxviola.git"


def run(*args, ok=False):
    p = subprocess.run([sys.executable, "-B", str(SCRIPT), "--json", *args],
                       stdin=subprocess.DEVNULL, capture_output=True, timeout=8)
    if ok:
        assert p.returncode == 0 and not p.stderr, p.stderr
        return json.loads(p.stdout)
    assert p.returncode == 2 and not p.stdout, (p.returncode, p.stderr)
    return json.loads(p.stderr)["error"]


class SdkPreflightTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name)
        self.manifest, self.lock = base / "Cargo.toml", base / "Cargo.lock"
        self.cli = ["--manifest", self.manifest, "--lock", self.lock]
        rev = PIN["source_revision"]
        self.dep = f'[dependencies]\nnoxviola-core={{git="{URL}",rev="{rev}",optional=true}}\n'
        self.pkg = (f'[[package]]\nname="noxviola-core"\nversion="{PIN["crate_version"]}"\n'
                    f'source="git+{URL}?rev={rev}#{rev}"\n')
        self.manifest.write_text(self.dep, encoding="utf-8")
        self.lock.write_text(self.pkg, encoding="utf-8")

    def test_pin_is_not_a_runtime(self):
        self.assertEqual(run(ok=True), dict(PIN, source_checked=False, consumer_checked=False,
                                             upstream_checked=False, browser_launched=False))
        self.assertFalse(PIN["runtime_qualified"])

    def test_round_trip_manifest_and_lock(self):
        result = run(*self.cli, ok=True)
        self.assertTrue(result["consumer_checked"])
        self.assertFalse(result["source_checked"])

    def test_refuses_branch_wrong_owner_or_replaced_package(self):
        for dep in (self.dep.replace("rev=", "branch="), self.dep.replace("Herbertofury", "other"),
                    self.dep.replace("optional=true", 'package="another"')):
            self.manifest.write_text(dep, encoding="utf-8")
            self.assertIn("exact direct", run(*self.cli))

    def test_refuses_missing_duplicate_or_replaced_lock(self):
        self.assertIn("together", run("--manifest", self.manifest))
        for content in (self.pkg + self.pkg, self.pkg.replace("#", "#1"), self.pkg.replace("0.1.0", "1.9.9")):
            self.lock.write_text(content, encoding="utf-8")
            self.assertIn("lockfile", run(*self.cli))

    def test_no_runtime_claim_without_sdk(self):
        self.assertIn("exact", run("--require", "rendering"))
        self.assertIn("wrong shared-host", run("--source", ROOT))

    def test_missing_source_does_not_print_personal_path(self):
        self.assertNotIn("private-marker", run("--source", self.manifest.parent / "private-marker"))


if __name__ == "__main__":
    unittest.main()
