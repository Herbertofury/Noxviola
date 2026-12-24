"""Process-level tests for deployment-free SDK qualification."""
import json
import os
import io
import runpy
import shutil
import shlex
from contextlib import redirect_stdout, redirect_stderr
from unittest.mock import Mock, patch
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


class SourceIndexTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.source = Path(tmp.name)
        self.core = self.source / "native/core"
        self.host = self.core / "src/host.rs"
        self.host.parent.mkdir(parents=True)
        self.host.write_text("// trusted fixture\n", encoding="utf-8")
        (self.core / "Cargo.lock").write_text("version = 3\n", encoding="utf-8")
        (self.core / "Cargo.toml").write_text(
            '[package]\nname="noxviola-core"\nversion="0.1.0"\nlicense="GPL-3.0-only"\n',
            encoding="utf-8")
        self.outside = self.source / "outside.txt"
        self.outside.write_text("fixture\n", encoding="utf-8")
        # Use a disposable repository, no hooks, real remotes or personal Git configuration.
        self.environment = patch.dict(os.environ, {
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_TERMINAL_PROMPT": "0",
        })
        self.environment.start()
        self.addCleanup(self.environment.stop)
        self.git("init", "-q", "--template=")
        self.git("config", "core.autocrlf", "false")
        self.git("add", "--", "native/core", "outside.txt")
        self.git("-c", "user.name=SDK Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "commit.gpgSign=false", "commit", "-qm", "synthetic source")
        self.pin = dict(PIN, source_revision=self.git("rev-parse", "HEAD"),
                        core_tree=self.git("rev-parse", "HEAD:native/core"))
        self.main = runpy.run_path(str(SCRIPT))["main"]

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.source), *args],
                              stdin=subprocess.DEVNULL, capture_output=True, check=True,
                              timeout=8, text=True).stdout.strip()

    def preflight(self, *, ok, source=None):
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.dict(self.main.__globals__, {"read_pin": lambda: self.pin}), \
                redirect_stdout(stdout), redirect_stderr(stderr):
            code = self.main(["--json", "--source", str(source or self.source)])
        self.assertEqual(code, 0 if ok else 2, stderr.getvalue())
        if ok:
            self.assertEqual(stderr.getvalue(), "")
            self.assertTrue(json.loads(stdout.getvalue())["source_checked"])
            return None
        self.assertEqual(stdout.getvalue(), "")
        return json.loads(stderr.getvalue())["error"]

    def test_normal_source_and_visible_edit(self):
        self.preflight(ok=True)
        self.host.write_text("// changed fixture\n", encoding="utf-8")
        self.assertIn("local changes", self.preflight(ok=False))

    def test_hidden_flags_do_not_qualify_changed_tracked_sdk_bytes(self):
        for flag in ("assume-unchanged", "skip-worktree"):
            with self.subTest(flag=flag):
                self.git("update-index", f"--{flag}", "--", "native/core/src/host.rs")
                self.host.write_text("// hidden fixture modification\n", encoding="utf-8")
                try:
                    self.assertEqual(self.git("status", "--porcelain", "--", "native/core"), "")
                    before = self.git("ls-files", "-v", "--", "native/core")
                    self.assertIn("hidden index flags", self.preflight(ok=False))
                    self.assertEqual(self.git("ls-files", "-v", "--", "native/core"), before)
                finally:
                    self.git("update-index", f"--no-{flag}", "--", "native/core/src/host.rs")
                    self.host.write_text("// trusted fixture\n", encoding="utf-8")

    def test_ignored_nested_copy_cannot_inherit_parent_checkout_receipt(self):
        nested = self.source / "ignored-copy"
        shutil.copytree(self.core, nested / "native/core")
        (nested / "native/core/src/host.rs").write_text("// unreviewed nested fixture\n", encoding="utf-8")
        exclude = self.source / ".git/info/exclude"
        exclude.parent.mkdir(parents=True, exist_ok=True)
        with exclude.open("a", encoding="utf-8") as ignored:
            ignored.write("\n/ignored-copy/\n")
        def nested_git(*args):
            return subprocess.run(["git", "-C", str(nested), *args],
                                  stdin=subprocess.DEVNULL, capture_output=True,
                                  check=True, timeout=8, text=True).stdout.strip()
        # Prove the old checks could combine the ancestor's exact commit
        # and core tree with empty path-relative status/index results.
        self.assertEqual(nested_git("rev-parse", "--verify", "HEAD"),
                         self.pin["source_revision"])
        self.assertEqual(nested_git("rev-parse", "--verify", "HEAD:native/core"),
                         self.pin["core_tree"])
        self.assertEqual(nested_git("ls-files", "-v", "--", "native/core"), "")
        self.assertEqual(nested_git("status", "--porcelain", "--", "native/core"), "")
        self.assertIn("checkout root", self.preflight(ok=False, source=nested))
        self.preflight(ok=True)

    def test_explicit_source_ignores_ambient_repository_context(self):
        # A caller can launch from another Git operation. Its repository
        # variables do not describe the selected local SDK checkout.
        missing = str(self.source / "missing-repository")
        with patch.dict(os.environ, {"GIT_DIR": missing, "GIT_WORK_TREE": missing,
                                    "GIT_INDEX_FILE": missing, "GIT_COMMON_DIR": missing,
                                    "GIT_OBJECT_DIRECTORY": missing,
                                    "GIT_CONFIG_COUNT": "1",
                                    "GIT_CONFIG_KEY_0": "core.worktree",
                                    "GIT_CONFIG_VALUE_0": missing}):
            self.preflight(ok=True)

    def test_local_fsmonitor_hook_is_not_executed_or_reconfigured(self):
        script = self.source / "synthetic-fsmonitor.py"
        marker = script.with_suffix(".called")
        script.write_text(
            "from pathlib import Path\nPath(__file__).with_suffix('.called').write_text('called')\nraise SystemExit(1)\n",
            encoding="utf-8",
        )
        command = shlex.quote(Path(sys.executable).as_posix()) + " " + shlex.quote(script.as_posix())
        self.git("config", "core.fsmonitor", command)
        self.git("update-index", "--fsmonitor")
        marker.unlink(missing_ok=True)
        # Control uses only our harmless synthetic fixture command.
        self.git("status", "--porcelain", "--", "native/core")
        self.assertTrue(marker.is_file(), "synthetic monitor control did not execute")
        marker.unlink()
        self.preflight(ok=True)
        self.assertFalse(marker.exists(), "preflight executed the configured monitor")
        self.assertEqual(self.git("config", "--get", "core.fsmonitor"), command)

    def test_active_clean_filter_is_refused_without_executing_it(self):
        script = self.source / "synthetic-filter.py"
        marker = script.with_suffix(".called")
        script.write_text(
            "import sys\nfrom pathlib import Path\nPath(__file__).with_suffix('.called').write_text('called')\n"
            "sys.stdout.buffer.write(sys.stdin.buffer.read())\n",
            encoding="utf-8",
        )
        command = shlex.quote(Path(sys.executable).as_posix()) + " " + shlex.quote(script.as_posix())
        self.git("config", "filter.synthetic.clean", command)
        self.git("config", "filter.synthetic.required", "true")
        attributes = self.source / ".git/info/attributes"
        attributes.parent.mkdir(parents=True, exist_ok=True)
        attributes.write_text("native/core/src/host.rs filter=synthetic\n", encoding="utf-8")
        # Different sizes let status report dirty without hashing or filtering.
        before = self.host.stat()
        self.host.write_text("// changed fixture\n", encoding="utf-8")
        self.assertEqual(before.st_size, self.host.stat().st_size)
        os.utime(self.host, ns=(before.st_atime_ns, before.st_mtime_ns + 2_000_000_000))
        self.assertEqual(self.git("check-attr", "filter", "--", "native/core/src/host.rs"),
                         "native/core/src/host.rs: filter: synthetic")
        # Control invokes the generated harmless command on synthetic text.
        self.assertIn("native/core/src/host.rs", self.git("status", "--porcelain", "--", "native/core"))
        self.assertTrue(marker.is_file(), "synthetic clean-filter control did not execute")
        marker.unlink()
        self.assertIn("active Git filter attributes", self.preflight(ok=False))
        self.assertFalse(marker.exists(), "preflight executed a clean filter before refusing")
        self.assertEqual(self.git("config", "--get", "filter.synthetic.clean"), command)

        # Unset filters and filters exclusively outside the SDK scope do
        # not invalidate or execute during a clean core qualification.
        self.host.write_text("// trusted fixture\n", encoding="utf-8")
        attributes.write_text("native/core/src/host.rs -filter\noutside.txt filter=synthetic\n",
                              encoding="utf-8")
        before = self.outside.stat()
        self.outside.write_text("changed\n", encoding="utf-8")
        self.assertEqual(before.st_size, self.outside.stat().st_size)
        os.utime(self.outside, ns=(before.st_atime_ns, before.st_mtime_ns + 2_000_000_000))
        self.assertIn("outside.txt", self.git("status", "--porcelain", "--", "outside.txt"))
        self.assertTrue(marker.is_file(), "outside filter control did not execute")
        marker.unlink()
        self.preflight(ok=True)
        self.assertFalse(marker.exists(), "preflight executed a filter outside the SDK scope")

    def test_flags_outside_the_sdk_do_not_invalidate_its_clean_source(self):
        self.git("update-index", "--assume-unchanged", "--", "outside.txt")
        self.outside.write_text("unrelated hidden edit\n", encoding="utf-8")
        self.preflight(ok=True)


class GitVersionBoundaryTests(unittest.TestCase):
    def test_old_or_unknown_git_refuses_before_local_checkout_invocation(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        for version in ("git version 2.35.1", "git version 2.26.0",
                        "git version 2.35.2-rc0", "unknown version"):
            with self.subTest(version=version):
                git = Mock(return_value=version)
                with patch.dict(main.__globals__, {"git": git}):
                    with self.assertRaisesRegex(ValueError, "Git 2.35.2 or newer"):
                        main.__globals__["check_source"](ROOT, PIN)
                git.assert_called_once_with("--version")

    def test_modern_git_version_formats_are_accepted(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        for version in ("git version 2.35.2", "git version 2.56.1.windows.2",
                        "git version 2.39.5 (Apple Git-154)"):
            with self.subTest(version=version):
                git = Mock(return_value=version)
                with patch.dict(main.__globals__, {"git": git}):
                    main.__globals__["require_safe_local_git"]()
                git.assert_called_once_with("--version")


class PinWireTests(unittest.TestCase):
    def test_cli_rejects_ambiguous_or_mistyped_pin(self):
        # Exercise main and the real pin decoder without rewriting the tracked SDK pin.
        main = runpy.run_path(str(SCRIPT))["main"]
        original = json.dumps(PIN)
        malformed = [
            original.replace('"protocol": 1', '"protocol": 2, "protocol": 1'),
            original.replace('"protocol": 1', '"prot\\u006fcol": 2, "protocol": 1'),
            original.replace('"protocol": 1', '"protocol": true'),
            original.replace('"protocol": 1', '"protocol": 1.0'),
            json.dumps(dict(PIN, verified_contracts=PIN["verified_contracts"] + ["input-budget"])),
            json.dumps(dict(PIN, verified_contracts=dict.fromkeys(PIN["verified_contracts"], True))),
        ]
        for index, raw in enumerate(malformed):
            with self.subTest(case=index):
                pin_path = Mock()
                pin_path.read_text.return_value = raw
                stdout, stderr = io.StringIO(), io.StringIO()
                with patch.dict(main.__globals__, {"PIN": pin_path}), redirect_stdout(stdout), redirect_stderr(stderr):
                    result = main(["--json"])
                self.assertEqual(result, 2)
                self.assertEqual(stdout.getvalue(), "")
                self.assertIn("error", json.loads(stderr.getvalue()))

    def test_unique_contracts_keep_existing_pin_summary(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        pin_path = Mock()
        pin_path.read_text.return_value = json.dumps(PIN)
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.dict(main.__globals__, {"PIN": pin_path}), redirect_stdout(stdout), redirect_stderr(stderr):
            result = main(["--json"])
        self.assertEqual(result, 0)
        self.assertEqual(stderr.getvalue(), "")
        self.assertEqual(json.loads(stdout.getvalue()), dict(PIN, source_checked=False, consumer_checked=False,
                                                           upstream_checked=False, browser_launched=False))


if __name__ == "__main__":
    unittest.main()
