"""The hook installer never asks Reprobuild to re-anchor.

The installer runs from the dev shell's entry. Reprobuild reserves
`repro hooks ensure --vcs --re-anchor` for a deliberate operator command and
migrates managed bodies an earlier release wrote on its own, under plain
`ensure`. So the argument vector the installer hands Reprobuild is the plain
ensure for every installed inventory, whichever legacy bodies it holds.

The superseded-role inventory below comes from the installer's own
LEGACY_MANAGED_BODY_SETS and KNOWN_MANAGED_BODIES, not from a mock: for each
previously selected revision it is exactly the roles whose body differs from
the current one.

The re-anchoring case is an expected failure until the selected Reprobuild
release migrates older bodies itself and the installer stops passing the flag.
"""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
SPEC = importlib.util.spec_from_file_location("owned_hook_installer", ROOT / "tools/install-canonical-hooks.py")
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("missing actual owning installer module")
INSTALLER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(INSTALLER)
REPRO = Path("repro")


def superseded_roles(revision: str) -> list[str]:
    legacy = INSTALLER.LEGACY_MANAGED_BODY_SETS[revision]
    return sorted(name for name, digest in legacy.items() if digest != INSTALLER.KNOWN_MANAGED_BODIES[name])


class InstallerNeverReAnchors(unittest.TestCase):
    def test_all_current_inventory_runs_plain_ensure(self) -> None:
        # Control: holds today.
        self.assertEqual(INSTALLER.ensure_argv(REPRO, []), ["repro", "hooks", "ensure", "--vcs", "."])

    @unittest.expectedFailure
    def test_older_bodies_are_left_to_plain_ensure(self) -> None:
        revisions = [revision for revision in INSTALLER.LEGACY_MANAGED_BODY_SETS if superseded_roles(revision)]
        self.assertTrue(revisions, "no legacy set differs from the current bodies")
        for revision in revisions:
            with self.subTest(revision=revision[:7]):
                argv = INSTALLER.ensure_argv(REPRO, superseded_roles(revision))
                self.assertNotIn("--re-anchor", argv, f"installer re-anchors the bodies {revision[:7]} wrote")


if __name__ == "__main__":
    unittest.main()
