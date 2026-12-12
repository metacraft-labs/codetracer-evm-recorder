"""`just verify-package` never reports OK for a check that did not run.

The recipe used to be lenient unless CT_VERIFY_STRICT=1 was set: with the
verification tool missing it printed `SKIP: ruby not on PATH`, then
`homebrew ... OK`, and exited 0, and asked to verify a .deb or .rpm that had
never been built it exited 0. It is strict by default now. A tool missing from
PATH, or no built package to inspect, fails the check. CT_VERIFY_STRICT=0 is
the only way to relax that: each check that cannot run then prints a `SKIP:`
line and exits 0, and still prints no OK line. CT_VERIFY_STRICT=1 keeps its
meaning.

The recipe runs through the real `just`, on a copy of the Justfile and
packaging/ in a scratch directory, so a package built locally under
packaging/dist cannot change the outcome. "The tool is not installed" can only
be produced by removing it, so PATH is narrowed to a scratch directory holding
only `python3` (the recipe's interpreter) and `bash`. Where a case needs
`dpkg-deb` or `rpm` present, so that the missing package is the only thing
that can fail the check, it adds an always-succeeding stand-in for them; the
packages the cases build are empty files that only the stand-ins read.
"""
from __future__ import annotations

import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


def which(tool):
    found = shutil.which(tool)
    return os.path.abspath(found) if found else None


JUST = which("just")
PYTHON3 = which("python3")
BASH = which("bash")

# Each check that passed prints `[verify] <channel> <file> OK`.
OK_LINE = re.compile(r" OK$", re.MULTILINE)


def tool_missing(tool):
    """The failure names the missing tool as its reason."""
    return rf"(?<![\w.-]){re.escape(tool)} (is )?(not on PATH|required)"


def nothing_built(channel):
    """The failure names the missing package as its reason."""
    return rf"no \.?{channel}\b"


class Recipe(unittest.TestCase):
    def setUp(self):
        tools = {"just": JUST, "python3": PYTHON3, "bash": BASH}
        missing = [name for name, path in tools.items() if path is None]
        # Not a skip: without these the recipe cannot be checked at all.
        self.assertFalse(
            missing, f"{', '.join(missing)} not on PATH; run from the dev shell"
        )
        self.dir = Path(tempfile.mkdtemp(prefix="verify-package-"))
        self.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        self.repo = self.dir / "repo"
        self.repo.mkdir()
        shutil.copy2(ROOT / "Justfile", self.repo / "Justfile")
        shutil.copytree(
            ROOT / "packaging",
            self.repo / "packaging",
            ignore=shutil.ignore_patterns("dist"),
        )
        self.bin = self.dir / "bin"
        self.bin.mkdir()
        (self.bin / "python3").symlink_to(PYTHON3)
        (self.bin / "bash").symlink_to(BASH)
        self.stubs = self.dir / "stubs"
        self.stubs.mkdir()
        for tool in ("dpkg-deb", "rpm"):
            stub = self.stubs / tool
            stub.write_text(f"#!{BASH}\nexit 0\n")
            stub.chmod(0o755)

    def build(self, channel, where=None):
        """Leave a package where `build-package <channel>` writes it."""
        where = where or self.repo / "packaging" / "dist" / channel
        where.mkdir(parents=True, exist_ok=True)
        package = where / f"codetracer-evm-recorder.{channel}"
        package.write_bytes(b"")
        return package

    def verify(self, *args, strict=None, stubs=False):
        """Run `just verify-package <args>` on the narrowed PATH."""
        path = [str(self.stubs), str(self.bin)] if stubs else [str(self.bin)]
        env = {
            "PATH": os.pathsep.join(path),
            "HOME": str(self.dir),
            "TMPDIR": tempfile.gettempdir(),
        }
        if strict is not None:
            env["CT_VERIFY_STRICT"] = strict
        result = subprocess.run(
            [JUST, "verify-package", *args],
            cwd=self.repo,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            timeout=120,
        )
        return result.returncode, result.stdout

    def assertFails(self, run, reason):
        rc, out = run
        self.assertNotEqual(rc, 0, f"a check that did not run passed:\n{out}")
        self.assertIsNone(
            OK_LINE.search(out), f"OK for a check that did not run:\n{out}"
        )
        # The stated reason, so that `just` or the interpreter failing to
        # start cannot pass for the check failing.
        self.assertRegex(out, reason)

    def assertSkips(self, run):
        rc, out = run
        self.assertEqual(rc, 0, f"CT_VERIFY_STRICT=0 must exit 0:\n{out}")
        self.assertRegex(out, r"SKIP:")
        self.assertIsNone(OK_LINE.search(out), f"OK for a skipped check:\n{out}")

    def assertPasses(self, run, channel):
        rc, out = run
        self.assertEqual(rc, 0, out)
        self.assertRegex(out, rf"(?m)^\[verify\] {channel} \S+ OK$")


class StrictByDefault(Recipe):
    """CT_VERIFY_STRICT unset: a check that cannot run fails."""

    def test_homebrew_without_ruby_fails(self):
        self.assertFails(self.verify("homebrew"), tool_missing("ruby"))

    def test_nix_without_nix_instantiate_fails(self):
        self.assertFails(self.verify("nix"), tool_missing("nix-instantiate"))

    def test_deb_without_dpkg_deb_fails(self):
        self.build("deb")
        self.assertFails(self.verify("deb"), tool_missing("dpkg-deb"))

    def test_rpm_without_rpm_fails(self):
        self.build("rpm")
        self.assertFails(self.verify("rpm"), tool_missing("rpm"))

    def test_deb_with_nothing_built_fails(self):
        self.assertFails(self.verify("deb", stubs=True), nothing_built("deb"))

    def test_rpm_with_nothing_built_fails(self):
        self.assertFails(self.verify("rpm", stubs=True), nothing_built("rpm"))

    def test_every_value_but_zero_is_strict(self):
        for value in ("1", "", "true", "false", "no", "off", "2"):
            with self.subTest(CT_VERIFY_STRICT=value):
                self.assertFails(
                    self.verify("homebrew", strict=value), tool_missing("ruby")
                )


class LenientOnlyWithZero(Recipe):
    """CT_VERIFY_STRICT=0: a check that cannot run says SKIP:, never OK."""

    def test_homebrew_without_ruby_skips(self):
        self.assertSkips(self.verify("homebrew", strict="0"))

    def test_nix_without_nix_instantiate_skips(self):
        self.assertSkips(self.verify("nix", strict="0"))

    def test_deb_with_nothing_built_skips(self):
        self.assertSkips(self.verify("deb", strict="0", stubs=True))

    def test_rpm_without_rpm_skips(self):
        self.build("rpm")
        self.assertSkips(self.verify("rpm", strict="0"))


class ChecksThatCanRun(Recipe):
    """A check that runs and passes still reports OK, strict or not."""

    def test_channels_needing_only_python_and_bash_pass(self):
        for channel in ("aur", "scoop", "chocolatey"):
            with self.subTest(channel=channel):
                self.assertPasses(self.verify(channel), channel)

    def test_deb_and_rpm_with_tool_and_package_pass(self):
        for channel in ("deb", "rpm"):
            with self.subTest(channel=channel):
                self.build(channel)
                self.assertPasses(self.verify(channel, stubs=True), channel)

    def test_deb_and_rpm_check_the_directory_given(self):
        for channel in ("deb", "rpm"):
            with self.subTest(channel=channel):
                # A package in the default directory does not satisfy a
                # directory given explicitly.
                self.build(channel)
                given = self.dir / f"given-{channel}"
                given.mkdir()
                self.assertFails(
                    self.verify(channel, str(given), stubs=True),
                    nothing_built(channel),
                )
                self.build(channel, given)
                self.assertPasses(
                    self.verify(channel, str(given), stubs=True), channel
                )


if __name__ == "__main__":
    unittest.main()
