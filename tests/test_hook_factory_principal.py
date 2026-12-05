"""The hook factory's executable principals (tools/repro_hook_factory.py,
`principal`), on real files and real stat data, with no mocks.

A principal must be an immutable regular file owned by the one account that
can write where it lives: root outside the Nix store, the store directory's
owner inside it. On a single-user Nix install that owner is the installing
user, not root, and the factory refused the selected repro itself there
("factory principal is not an immutable root-owned file", codetracer run
46191267519).

The single-user store is a real directory this test creates and owns, passed
as `store`; it stands in for nothing but the path a single-user install puts
at /nix/store. The multi-user case reads this host's real /nix/store.
"""
from __future__ import annotations
import importlib.util
import os
from pathlib import Path
import shutil
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
SPEC = importlib.util.spec_from_file_location("repro_hook_factory", ROOT / "tools/repro_hook_factory.py")
factory = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(factory)


class SingleUserStore(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.store = self.dir / "store"
        self.store.mkdir()
        self.package = self.store / "aaaa-reprobuild-0.2.36" / "bin"
        self.package.mkdir(parents=True)
        self.repro = self.package / "repro"
        self.repro.write_text("#!/bin/sh\n")
        self.repro.chmod(0o555)

    def tearDown(self):
        for p in self.dir.rglob("*"):
            if not p.is_symlink():
                p.chmod(0o755 if p.is_dir() else 0o644)
        shutil.rmtree(self.dir)

    def test_a_store_path_owned_by_the_store_owner_is_a_principal(self):
        # The store and the path are this (non-root) user's, as on a
        # single-user install.
        self.assertNotEqual(os.getuid(), 0)
        bound = factory.principal(self.repro, store=self.store)
        # `resolved` is canonical; on macOS the temp dir is reached through
        # the /var -> /private/var link, so compare with the resolved path.
        self.assertEqual(bound["resolved"], str(self.repro.resolve()))
        self.assertEqual(bound["mode"], 0o555)

    def test_a_link_into_the_store_binds_its_target(self):
        link = self.dir / "repro-link"
        link.symlink_to(self.repro)
        bound = factory.principal(link, store=self.store)
        self.assertEqual(bound["resolved"], str(self.repro.resolve()))
        self.assertEqual(bound["link"], str(self.repro))

    def test_a_writable_store_path_is_refused(self):
        self.repro.chmod(0o755)
        with self.assertRaisesRegex(RuntimeError, "not an immutable file"):
            factory.principal(self.repro, store=self.store)

    def test_a_user_file_outside_the_store_still_needs_root(self):
        outside = self.dir / "repro"
        outside.write_text("#!/bin/sh\n")
        outside.chmod(0o555)
        with self.assertRaisesRegex(RuntimeError, "not an immutable file"):
            factory.principal(outside, store=self.store)

    def test_a_user_file_in_a_root_owned_store_is_refused(self):
        # This host's /nix/store, where it is root's: a path inside it that
        # someone else owned would be refused. A user file placed under a
        # path that only names the real store does not count as inside it.
        real = Path("/nix/store")
        if not real.is_dir() or real.stat().st_uid != 0:
            self.skipTest("this host's /nix/store is not root-owned")
        with self.assertRaisesRegex(RuntimeError, "not an immutable file"):
            factory.principal(self.repro, store=real)


class MultiUserStore(unittest.TestCase):
    def test_a_root_owned_store_path_is_a_principal(self):
        python = Path(sys.executable).resolve()
        if not python.is_relative_to("/nix/store") or Path("/nix/store").stat().st_uid != 0:
            self.skipTest("the interpreter is not in a root-owned /nix/store")
        bound = factory.principal(python)
        self.assertEqual(bound["resolved"], str(python))


if __name__ == "__main__":
    unittest.main()
