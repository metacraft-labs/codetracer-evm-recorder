"""Exercise genuine Git registration and filesystem ownership, without mocks.

Each case owns a temporary primary/linked worktree populated with the actual
owning declaration bytes. It never changes the production checkout or a user
hook. Native installer/template/default-hook controls remain separate tests.

The workspace cases start from the ten managed bodies a previously selected
package actually wrote, kept byte for byte under
tests/fixtures/legacy-managed-hooks-<revision>/: reprobuild 76659f,
reprobuild v0.2.20 (a650b20), v0.2.23 (9dbf4e7), v0.2.24 (7c670d2),
v0.2.26 (b9cf09b), v0.2.35 (2e0c670), v0.2.36 (37a109c) and v0.2.38
(e6c41d0, 89a3b0f, 44152a6, bfcb795, 3e21906, 7c1fa57, 966f150 and d525c28). They are captured output, not a mock: none of these
packages is part of the declared shell, and each fixture must hash to its
role's entry in that revision's set in the installer's
LEGACY_MANAGED_BODY_SETS before it is used, so a drifted fixture fails the
test instead of being admitted. The v0.2.20,
v0.2.23, v0.2.24, v0.2.26, v0.2.35, v0.2.36 and v0.2.38 (e6c41d0, 89a3b0f, 44152a6, bfcb795, 3e21906, 7c1fa57, 966f150, d525c28, f402912, 988974b, 2075be9, 7925def, 59bfc5b) fixtures are the factory bodies (refusal-record
directory `''`); the workspace cases bake into them the value the real
current engine wrote for the same checkout, as an ensure run of that release
there would have.

The selected package (the organisation pin, v0.2.38 at b2b722ef) carries reprobuild
4c49e746a6 and 829f257d3. A plain `repro hooks ensure --vcs` migrates the
bodies of an older release whose contract token a release recorded
(`migrated-older-body`), and refuses a token no release recorded
(`refused-foreign-contract`; v0.2.35, v0.2.36 and v0.2.38 at e6c41d0,
89a3b0f5, 44152a6d, bfcb795f, 3e219067, 7c1fa573, 966f1503, d525c28b,
f4029128, 988974bf, 2075be95, 7925def1 and 59bfc5b7 share its contract). The installer still admits only bodies of a known set
and re-anchors those deliberately. `test_plain_ensure_migrates_recorded_
release_bodies` and `test_plain_ensure_refuses_bodies_of_no_recorded_release`
hold the engine's two behaviours against the real engine, so the
installer's own refusal is not the only check on an unknown body.
"""
from __future__ import annotations
import importlib.util
import hashlib
import os
import re
import stat
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
LEGACY_FIXTURES = {
    "76659f5730ecf698b1963c656494d2cb66eb256d": ROOT / "tests/fixtures/legacy-managed-hooks-76659f",
    "a650b2034947eba87c809b1a7c9169f489aebd24": ROOT / "tests/fixtures/legacy-managed-hooks-a650b20",
    "9dbf4e710d7cc0b9a79a4bcd54c931afb6849dd0": ROOT / "tests/fixtures/legacy-managed-hooks-9dbf4e7",
    "7c670d248b936188f8aad689f32bb7e64522c5ac": ROOT / "tests/fixtures/legacy-managed-hooks-7c670d2",
    "b9cf09b07e2c780f314c4244e4c8df7988fc2e78": ROOT / "tests/fixtures/legacy-managed-hooks-b9cf09b",
    "2e0c670b3a9f35e24d33a6235cc98de6d76ec3dd": ROOT / "tests/fixtures/legacy-managed-hooks-2e0c670",
    "37a109c4e1cf650e6eb79b11d9fadf6e49e64614": ROOT / "tests/fixtures/legacy-managed-hooks-37a109c",
    "e6c41d0ab7b5f85cb41059064320c787bc14ca6c": ROOT / "tests/fixtures/legacy-managed-hooks-e6c41d0",
    "89a3b0f57f7a95a832aff040c38c5ef065545d87": ROOT / "tests/fixtures/legacy-managed-hooks-89a3b0f",
    "44152a6de092454d28de1e37192adced0329362b": ROOT / "tests/fixtures/legacy-managed-hooks-44152a6",
    "bfcb795f7272b1c3fb878ebea1da044ce154f722": ROOT / "tests/fixtures/legacy-managed-hooks-bfcb795",
    "3e219067023a25db49132c427de19227ef2be12c": ROOT / "tests/fixtures/legacy-managed-hooks-3e21906",
    "7c1fa573fbc9349c979669fb8c20e5d6ca071cc5": ROOT / "tests/fixtures/legacy-managed-hooks-7c1fa57",
    "966f1503976a41df11c0e693142eb0e971e43058": ROOT / "tests/fixtures/legacy-managed-hooks-966f150",
    "d525c28bd5422b41ab669c34ce90ec506b563d38": ROOT / "tests/fixtures/legacy-managed-hooks-d525c28",
    "f4029128638e6016995b8da1f9ec25810c4eaf15": ROOT / "tests/fixtures/legacy-managed-hooks-f402912",
    "988974bf740dde6612312a72fcc62b3e6a97b764": ROOT / "tests/fixtures/legacy-managed-hooks-988974b",
    "2075be954a7872f4a9edea8f3e150e6837586170": ROOT / "tests/fixtures/legacy-managed-hooks-2075be9",
    "7925def1228c7e617739424128fcfb6afc125a5f": ROOT / "tests/fixtures/legacy-managed-hooks-7925def",
    "59bfc5b74efd5fcc373a90f371a210c67c36664f": ROOT / "tests/fixtures/legacy-managed-hooks-59bfc5b",
}
# Releases whose bodies carry the machine-local refusal-record line.
V0220 = "a650b2034947eba87c809b1a7c9169f489aebd24"
V0223 = "9dbf4e710d7cc0b9a79a4bcd54c931afb6849dd0"
V0224 = "7c670d248b936188f8aad689f32bb7e64522c5ac"
V0226 = "b9cf09b07e2c780f314c4244e4c8df7988fc2e78"
V0235 = "2e0c670b3a9f35e24d33a6235cc98de6d76ec3dd"
# The installer imports its sibling helpers the way a script run finds them.
sys.path.insert(0, str(ROOT / "tools"))
SPEC = importlib.util.spec_from_file_location("owned_hook_installer", ROOT / "tools/install-canonical-hooks.py")
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("missing actual owning installer module")
INSTALLER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(INSTALLER)


class CommonHooksOwnership(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="evm-hook-ownership-")
        self.addCleanup(self.temporary.cleanup)
        self.base = Path(self.temporary.name)
        self.primary = self.base / "primary"
        self.linked = self.base / "linked"
        self.primary.mkdir()
        self.git = shutil.which("git")
        if self.git is None:
            self.fail("missing declared native Git")
        self.command("init", "-q")
        self.command("config", "user.name", "Owned hook fixture")
        self.command("config", "user.email", "owned-hook-fixture@example.invalid")
        for name in INSTALLER.OWNING_DECLARATIONS:
            source = ROOT / name
            if source.is_symlink() or not source.is_file():
                self.fail(f"missing regular owning declaration: {name}")
            target = self.primary / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(source.read_bytes())
        self.command("add", "--", *INSTALLER.OWNING_DECLARATIONS)
        self.command("commit", "-q", "-m", "Own exact declaration fixture")
        self.command("worktree", "add", "--detach", str(self.linked), "HEAD")

    def command(self, *args: str) -> str:
        return subprocess.check_output([self.git, *args], cwd=self.primary, text=True, stderr=subprocess.STDOUT).strip()

    def inventory(self) -> dict[str, tuple[str, int, str]]:
        result = {}
        for path in sorted(self.primary.rglob("*")):
            mode = stat.S_IMODE(path.lstat().st_mode)
            if path.is_symlink():
                result[str(path.relative_to(self.primary))] = ("link", mode, os.readlink(path))
            elif path.is_file():
                result[str(path.relative_to(self.primary))] = ("file", mode, hashlib.sha256(path.read_bytes()).hexdigest())
            elif path.is_dir():
                result[str(path.relative_to(self.primary))] = ("directory", mode, "")
            else:
                self.fail(f"unexpected special fixture path: {path}")
        return result

    def assert_installer_refuses(self, expected: str, extra_env: dict[str, str] | None = None, bootstrap: bool = False) -> None:
        repro = os.environ.get("REPROBUILD_REPRO") or shutil.which("repro")
        if not repro:
            self.fail("missing declared matching native Repro for real installer refusal control")
        env = os.environ.copy()
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        if extra_env:
            env.update(extra_env)
        before = self.inventory()
        result = subprocess.run(
            [os.sys.executable, str(self.primary / "tools/install-canonical-hooks.py"), "--repro", repro]
            + (["--bootstrap-managed"] if bootstrap else []),
            cwd=self.primary, env=env, capture_output=True, text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(expected, result.stdout + result.stderr)
        self.assertEqual(self.inventory(), before, "refused installation changed owned filesystem bytes/types/modes")

    def test_missing_managed_bootstrap_refuses_before_writes(self) -> None:
        self.assert_installer_refuses("must be established by ownership-checked caller bootstrap")

    def test_real_fresh_matching_bootstrap(self) -> None:
        repro = os.environ.get("REPROBUILD_REPRO") or shutil.which("repro")
        if not repro:
            self.fail("missing declared matching engine")
        env = os.environ.copy()
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        source_before = {name: (self.primary / name).read_bytes() for name in INSTALLER.OWNING_DECLARATIONS}
        result = subprocess.run(
            [os.sys.executable, str(self.primary / "tools/install-canonical-hooks.py"),
                "--bootstrap-managed", "--repro", repro], cwd=self.primary,
            env=env, capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Ownership-checked matching managed bootstrap complete", result.stdout)
        hooks = self.primary / ".git/hooks"
        self.assertEqual(set(INSTALLER.pre_push_inventory(hooks, INSTALLER.selected_tool("prek"))), {"pre-push", "pre-push.repro-managed", "pre-push.sample"})
        for name, expected in INSTALLER.KNOWN_MANAGED_BODIES.items():
            target = hooks / name
            self.assertFalse(target.is_symlink())
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o755)
            self.assertEqual(hashlib.sha256(target.read_bytes()).hexdigest(), expected)
        self.assertEqual({name: (self.primary / name).read_bytes() for name in INSTALLER.OWNING_DECLARATIONS}, source_before)

    def test_shell_entry_installation_leaves_working_tree_clean(self) -> None:
        # Run the installer exactly as the flake shell hook does: the real
        # interpreter, no -B, and PYTHONDONTWRITEBYTECODE removed, so nothing
        # but the installer itself can stop Python from caching the bytecode
        # of its sibling imports under tools/. The other real-installer cases
        # set PYTHONDONTWRITEBYTECODE and would hide such a write. The
        # pre-push gate counts untracked files, so entering the declared
        # environment must leave the working tree as clean as it found it.
        repro = os.environ.get("REPROBUILD_REPRO") or shutil.which("repro")
        if not repro:
            self.fail("missing declared matching engine")
        env = os.environ.copy()
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        self.assertEqual(self.command("status", "--porcelain", "--untracked-files=all", "--ignored"), "")
        for extra in (["--bootstrap-managed"], []):
            result = subprocess.run(
                [os.sys.executable, "tools/install-canonical-hooks.py", "--repro", repro, *extra],
                cwd=self.primary, env=env, capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(
            (self.primary / "tools/__pycache__").exists(),
            "installer wrote a bytecode cache into the working tree",
        )
        self.assertEqual(self.command("status", "--porcelain", "--untracked-files=all", "--ignored"), "")

    def test_unknown_hook_refuses_before_bootstrap_writes(self) -> None:
        hook = self.primary / ".git/hooks/pre-commit"
        hook.write_bytes(b"#!/bin/sh\necho genuinely unknown owned fixture\n")
        hook.chmod(0o755)
        self.assert_installer_refuses("unknown or modified owning local hook body", bootstrap=True)

    def test_modified_native_sample_body_and_mode_refuse_before_bootstrap(self) -> None:
        sample = self.primary / ".git/hooks/pre-push.sample"
        original = sample.read_bytes()
        original_mode = stat.S_IMODE(sample.stat().st_mode)
        for mutation in ("body", "mode"):
            with self.subTest(mutation=mutation):
                try:
                    if mutation == "body":
                        sample.write_bytes(original + b"# genuinely modified sample\n")
                    else:
                        sample.chmod(0o644)
                    self.assert_installer_refuses("modified pre-push hook body or mode", bootstrap=True)
                finally:
                    sample.write_bytes(original)
                    sample.chmod(original_mode)
                self.assertEqual(sample.read_bytes(), original)
                self.assertEqual(stat.S_IMODE(sample.stat().st_mode), original_mode)

    def test_samples_another_git_build_wrote_bootstrap(self) -> None:
        # A CI runner's Git writes its own SHELL_PATH and PERL_PATH into the
        # samples of a clone it makes; the shell's Git then finds samples it
        # did not write itself. Rewrite this checkout's samples the way such
        # a build writes them (/bin/sh-style interpreter, /usr/bin/perl): the
        # bootstrap still runs and leaves every sample byte for byte.
        hooks = self.primary / ".git/hooks"
        samples = sorted(hooks.glob("*.sample"))
        self.assertTrue(samples, "git init wrote no samples")
        for sample in samples:
            first, newline, rest = sample.read_bytes().partition(b"\n")
            interpreter = b"#!/usr/bin/perl" if first.endswith(b"/perl") else b"#!/run/current-system/sw/bin/sh"
            rest = re.sub(rb"[^\s'\"]*/perl(?=\s)", b"/usr/bin/perl", rest)
            sample.write_bytes(interpreter + newline + rest)
            sample.chmod(0o755)
        written = {sample.name: sample.read_bytes() for sample in samples}
        repro = os.environ.get("REPROBUILD_REPRO") or shutil.which("repro")
        if not repro:
            self.fail("missing declared matching engine")
        env = os.environ.copy()
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        result = subprocess.run(
            [os.sys.executable, str(self.primary / "tools/install-canonical-hooks.py"),
                "--bootstrap-managed", "--repro", repro], cwd=self.primary,
            env=env, capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual({sample.name: sample.read_bytes() for sample in samples}, written)

    def test_unknown_managed_body_refuses_before_writes(self) -> None:
        hook = self.primary / ".git/hooks/pre-commit"
        hook.write_bytes(b"#!/usr/bin/env sh\n# reprobuild hook dispatcher protocol=2\n# deliberate modified fixture\n")
        hook.chmod(0o755)
        self.assert_installer_refuses("unknown or modified managed hook template")

    def test_broken_existing_and_local_links_refuse_before_writes(self) -> None:
        for name in ("pre-commit", "pre-commit.repro-local"):
            with self.subTest(name=name):
                hook = self.primary / ".git/hooks" / name
                hook.symlink_to(self.base / "genuinely-absent-hook")
                try:
                    self.assert_installer_refuses("symlink")
                finally:
                    hook.unlink()

    def test_external_effective_global_path_refuses_before_writes(self) -> None:
        external = self.base / "external-hooks"
        external.mkdir()
        config = self.base / "private-global-gitconfig"
        subprocess.run([self.git, "config", "--file", str(config), "core.hooksPath", str(external)], check=True)
        original_config = config.read_bytes()
        self.assert_installer_refuses(
            "nonowning or unqualified hooks directory",
            {"GIT_CONFIG_GLOBAL": str(config), "GIT_CONFIG_NOSYSTEM": "1"},
        )
        self.assertEqual(config.read_bytes(), original_config)
        self.assertEqual(list(external.iterdir()), [])

    def test_symlink_common_hooks_refuses_before_writes(self) -> None:
        hooks = self.primary / ".git/hooks"
        backup = self.primary / ".git/hooks-fixture-backup"
        hooks.rename(backup)
        external = self.base / "external-hooks"
        external.mkdir()
        hooks.symlink_to(external, target_is_directory=True)
        self.assert_installer_refuses("own hooks directory is symlink")
        self.assertEqual(list(external.iterdir()), [])

    def test_primary_and_registered_linked_worktree(self) -> None:
        expected = self.primary / ".git"
        self.assertEqual(INSTALLER.owned_common_directory(self.git, self.primary), expected)
        self.assertEqual(INSTALLER.owned_common_directory(self.git, self.linked), expected)

    def test_different_config_refuses_without_changes(self) -> None:
        config = self.linked / ".pre-commit-config.yaml"
        original = config.read_bytes()
        config.write_bytes(original + b"\n# deliberately different owned fixture\n")
        before = self.command("config", "--local", "--list")
        with self.assertRaisesRegex(RuntimeError, "declaration differs"):
            INSTALLER.owned_common_directory(self.git, self.linked)
        self.assertEqual(self.command("config", "--local", "--list"), before)
        self.assertEqual(config.read_bytes(), original + b"\n# deliberately different owned fixture\n")

    def test_different_sdk_refuses(self) -> None:
        sdk = self.linked / "flake.nix"
        sdk.write_bytes(sdk.read_bytes() + b"\n# deliberately different SDK fixture\n")
        before = self.inventory()
        sdk_before = sdk.read_bytes()
        with self.assertRaisesRegex(RuntimeError, "declaration differs"):
            INSTALLER.owned_common_directory(self.git, self.linked)
        self.assertEqual(self.inventory(), before)
        self.assertEqual(sdk.read_bytes(), sdk_before)

    def test_other_managed_hooks_refuse_body_mode_and_extra_before_writes(self) -> None:
        self.test_real_fresh_matching_bootstrap()
        hooks = self.primary / ".git/hooks"
        for name in ("post-commit", "post-commit.repro-managed", "post-checkout", "post-checkout.repro-managed", "post-merge", "post-merge.repro-managed"):
            for mutation in ("body", "mode", "extra"):
                with self.subTest(name=name, mutation=mutation):
                    entry = hooks / (name + ".unqualified" if mutation == "extra" else name)
                    source = hooks / name
                    original = source.read_bytes()
                    # Use the genuinely bootstrapped managed body, then alter only this boundary.
                    if not source.is_file() or source.is_symlink():
                        self.fail(f"missing real owning managed hook source: {name}")
                    entry.write_bytes(source.read_bytes() + (b"\n# unknown modification\n" if mutation == "body" else b""))
                    entry.chmod(0o644 if mutation == "mode" else 0o755)
                    try:
                        self.assert_installer_refuses("unknown or modified", bootstrap=True)
                    finally:
                        if mutation == "extra":
                            entry.unlink()
                        else:
                            entry.write_bytes(original)
                            entry.chmod(0o755)

    def test_unregistered_link_refuses(self) -> None:
        unregistered = self.base / "unregistered"
        unregistered.mkdir()
        (unregistered / ".git").write_bytes((self.linked / ".git").read_bytes())
        with self.assertRaisesRegex(RuntimeError, "not registered"):
            INSTALLER.owned_common_directory(self.git, unregistered)

    def test_symlink_declaration_refuses(self) -> None:
        config = self.linked / ".pre-commit-config.yaml"
        config.unlink()
        config.symlink_to(self.primary / ".pre-commit-config.yaml")
        with self.assertRaisesRegex(RuntimeError, "not regular"):
            INSTALLER.owned_common_directory(self.git, self.linked)


    def test_configured_owner_native_generation_preserves_config(self) -> None:
        hooks = self.primary / ".git/hooks"
        self.command("config", "core.hooksPath", str(hooks))
        original = (self.primary / ".git/config").read_bytes()
        env = INSTALLER.native_install_environment(os.environ.copy(), self.git, self.primary, hooks)
        prek = shutil.which("prek")
        self.assertIsNotNone(prek, "missing declared native Prek")
        subprocess.run([prek, "install"], cwd=self.primary, env=env, check=True)
        generated = hooks / "pre-commit"
        self.assertEqual(generated.read_bytes(), INSTALLER.native_generated_body(prek))
        self.assertEqual(stat.S_IMODE(generated.stat().st_mode), 0o755)
        self.assertEqual((self.primary / ".git/config").read_bytes(), original)
        self.assertEqual(self.command("config", "--get", "core.hooksPath"), str(hooks))

    def test_ambiguous_command_configuration_refuses_without_writes(self) -> None:
        original = self.inventory()
        for key in ("GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0"):
            env = os.environ.copy()
            env[key] = "1"
            with self.assertRaisesRegex(RuntimeError, "ambiguous inherited"):
                INSTALLER.native_install_environment(env, self.git, self.primary, self.primary / ".git/hooks")
            self.assertEqual(self.inventory(), original)

    # --- Reprobuild v0.2.20/v0.2.23/v0.2.24/v0.2.26/v0.2.35/v0.2.36 successors: legacy sets
    # --- and the one machine-local managed line. ---

    def make_workspace_checkout(self) -> None:
        # A real workspace checkout: the parent directory holds a workspace
        # .repro/ and the repository commits its own repro.lock, so
        # `repro hooks ensure` bakes a non-empty refusal-record directory.
        (self.base / ".repro").mkdir()
        shutil.copyfile(ROOT / "repro.lock", self.primary / "repro.lock")
        self.command("add", "--", "repro.lock")
        self.command("commit", "-q", "-m", "Commit the workspace lock")

    def install_legacy_bodies(self, revision: str, value: bytes | None = None) -> None:
        """Write one revision's captured legacy bodies, optionally baking `value`
        into the refusal-record assignment of each body that carries one."""
        hooks = self.primary / ".git/hooks"
        fixtures = LEGACY_FIXTURES[revision]
        expected = INSTALLER.LEGACY_MANAGED_BODY_SETS[revision]
        names = sorted(p.name for p in fixtures.iterdir())
        self.assertEqual(names, sorted(expected))
        # A release may leave some roles byte-identical: v0.2.24 -> v0.2.26
        # changed only the five `.repro-managed` bodies, not the dispatchers.
        # Such a role is simply current. The set as a whole must still differ
        # from the current one, or a migration from it would prove nothing.
        self.assertTrue(
            any(expected[name] != INSTALLER.KNOWN_MANAGED_BODIES.get(name) for name in names),
            f"legacy {revision[:7]} bodies all equal the current ones")
        for name in names:
            body = (fixtures / name).read_bytes()
            self.assertEqual(
                hashlib.sha256(body).hexdigest(), expected[name],
                f"legacy fixture is not the qualified {revision[:7]} body: {name}")
            if value is not None and INSTALLER.split_refusal_record_dir(body)[1] is not None:
                body = INSTALLER.render_refusal_record_dir(body, value)
            (hooks / name).write_bytes(body)
            (hooks / name).chmod(0o755)

    def test_legacy_sets_are_explicit_and_distinct(self) -> None:
        self.assertEqual(set(INSTALLER.LEGACY_MANAGED_BODY_SETS), set(LEGACY_FIXTURES))
        for revision, bodies in INSTALLER.LEGACY_MANAGED_BODY_SETS.items():
            with self.subTest(revision=revision):
                self.assertEqual(set(bodies), set(INSTALLER.KNOWN_MANAGED_BODIES))
                for name, digest in bodies.items():
                    self.assertIn(digest, INSTALLER.LEGACY_MANAGED_BODIES[name])
                    self.assertTrue(INSTALLER.qualified_managed_prior(name, digest))
        self.assertFalse(INSTALLER.qualified_managed_prior("pre-push.repro-managed", "0" * 64))

    def run_installer(self, bootstrap: bool) -> subprocess.CompletedProcess:
        repro = os.environ.get("REPROBUILD_REPRO") or shutil.which("repro")
        if not repro:
            self.fail("missing declared matching engine")
        env = os.environ.copy()
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        return subprocess.run(
            [os.sys.executable, str(self.primary / "tools/install-canonical-hooks.py"), "--repro", repro]
            + (["--bootstrap-managed"] if bootstrap else []),
            cwd=self.primary, env=env, capture_output=True, text=True,
        )

    def migrate(self) -> dict[str, bytes]:
        for bootstrap in (True, False):
            result = self.run_installer(bootstrap)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return self.current_values()

    def migrated_workspace_values(self) -> dict[str, bytes]:
        self.make_workspace_checkout()
        self.install_legacy_bodies("76659f5730ecf698b1963c656494d2cb66eb256d")
        return self.migrate()

    def current_values(self) -> dict[str, bytes]:
        hooks = self.primary / ".git/hooks"
        values = {}
        for name, digest in INSTALLER.KNOWN_MANAGED_BODIES.items():
            target = hooks / name
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o755)
            canonical, value = INSTALLER.split_refusal_record_dir(target.read_bytes())
            self.assertEqual(hashlib.sha256(canonical).hexdigest(), digest, name)
            if value is not None:
                values[name] = value
        return values

    def test_workspace_checkout_migrates_legacy_bodies_to_current(self) -> None:
        values = self.migrated_workspace_values()
        self.assertEqual(len(values), 5, values)
        self.assertEqual(len(set(values.values())), 1, values)
        value = next(iter(values.values()))
        self.assertNotEqual(value, b"''", "workspace checkout did not exercise a baked refusal-record directory")
        INSTALLER.validate_refusal_record_dir(value, self.primary.resolve())
        record = Path(os.fsdecode(INSTALLER.unquote_shell_posix_word(value)))
        self.assertIn(record.parents[4], {self.primary.resolve(), *self.primary.resolve().parents})

    def assert_release_bodies_migrate(self, revision: str) -> None:
        # The real current engine writes this checkout's refusal-record value
        # first; the release's bodies then carry that same value, exactly as
        # that release's ensure in this workspace checkout would have left them.
        value = next(iter(self.migrated_workspace_values().values()))
        self.assertNotEqual(value, b"''")
        self.install_legacy_bodies(revision, value)
        hooks = self.primary / ".git/hooks"
        for name, digest in INSTALLER.LEGACY_MANAGED_BODY_SETS[revision].items():
            canonical, carried = INSTALLER.split_refusal_record_dir((hooks / name).read_bytes())
            self.assertEqual(hashlib.sha256(canonical).hexdigest(), digest, name)
            self.assertIn(carried, (None, value), name)
        values = self.migrate()
        self.assertEqual(len(values), 5, values)
        self.assertEqual(set(values.values()), {value})

    def assert_release_body_with_foreign_value_refuses(self, revision: str) -> None:
        self.make_workspace_checkout()
        outside = INSTALLER.quote_shell_posix(
            b"/nonexistent-elsewhere/.repro/build/reports/managed-hook-refusals/" + b"0" * 64)
        self.install_legacy_bodies(revision, outside)
        self.assert_installer_refuses("outside the checkout and its ancestors", bootstrap=True)

    def test_workspace_checkout_migrates_v0220_bodies_to_current(self) -> None:
        self.assert_release_bodies_migrate(V0220)

    def test_v0220_body_with_foreign_value_refuses(self) -> None:
        self.assert_release_body_with_foreign_value_refuses(V0220)

    def test_workspace_checkout_migrates_v0223_bodies_to_current(self) -> None:
        self.assert_release_bodies_migrate(V0223)

    def test_v0223_body_with_foreign_value_refuses(self) -> None:
        self.assert_release_body_with_foreign_value_refuses(V0223)

    def test_workspace_checkout_migrates_v0224_bodies_to_current(self) -> None:
        self.assert_release_bodies_migrate(V0224)

    def test_v0224_body_with_foreign_value_refuses(self) -> None:
        self.assert_release_body_with_foreign_value_refuses(V0224)

    def test_workspace_checkout_migrates_v0226_bodies_to_current(self) -> None:
        self.assert_release_bodies_migrate(V0226)

    def test_v0226_body_with_foreign_value_refuses(self) -> None:
        self.assert_release_body_with_foreign_value_refuses(V0226)

    def test_workspace_checkout_migrates_v0235_bodies_to_current(self) -> None:
        self.assert_release_bodies_migrate(V0235)

    def test_v0235_body_with_foreign_value_refuses(self) -> None:
        self.assert_release_body_with_foreign_value_refuses(V0235)

    # --- Engine migration (reprobuild 829f257d3, `migrated-older-body`) and
    # re-anchoring (4c49e746a6, `refused-foreign-contract`). ---

    def selected_engine(self) -> str:
        repro = os.environ.get("REPROBUILD_REPRO") or shutil.which("repro")
        if not repro:
            self.fail("missing declared matching engine")
        return repro

    def test_plain_ensure_migrates_recorded_release_bodies(self) -> None:
        # The selected engine's plain ensure replaces the bodies of an earlier
        # release whose contract tokens its compiled-in release records hold
        # (v0.2.26's are), with no --re-anchor, and leaves exactly the current
        # bodies.
        self.install_legacy_bodies(V0226)
        result = subprocess.run(
            [self.selected_engine(), "hooks", "ensure", "--vcs", "."],
            cwd=self.primary,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("migrated-older-body", result.stdout + result.stderr)
        self.current_values()

    def test_plain_ensure_refuses_bodies_of_no_recorded_release(self) -> None:
        # The refusal the installer's own check backs up: a body demanding a
        # token no release recorded (a different, possibly newer build) is left
        # untouched by a plain ensure, which fails. If this stops holding, an
        # unknown body is guarded by the installer alone.
        self.install_legacy_bodies(V0226)
        hooks = self.primary / ".git/hooks"
        for target in sorted(hooks.glob("*.repro-managed")):
            body = target.read_bytes()
            foreign = re.sub(
                rb"(reprobuild\.managed-hook\.v1\.[a-z-]+\.)[0-9a-f]{16}",
                rb"\g<1>0123456789abcdef",
                body,
            )
            self.assertNotEqual(foreign, body, target.name)
            target.write_bytes(foreign)
        before = self.inventory()
        result = subprocess.run(
            [self.selected_engine(), "hooks", "ensure", "--vcs", "."],
            cwd=self.primary,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("refused-foreign-contract", result.stdout + result.stderr)
        self.assertNotIn("migrated-older-body", result.stdout + result.stderr)
        self.assertEqual(self.inventory(), before)

    def test_reanchor_is_chosen_only_for_known_older_bodies(self) -> None:
        hooks = self.primary / ".git/hooks"
        prek = INSTALLER.selected_tool("prek")
        self.assertEqual(INSTALLER.superseded_managed_roles(hooks, prek), [])
        self.assertNotIn("--re-anchor", INSTALLER.ensure_argv(Path("repro"), []))
        for revision in LEGACY_FIXTURES:
            with self.subTest(revision=revision[:7]):
                self.install_legacy_bodies(revision)
                legacy = INSTALLER.LEGACY_MANAGED_BODY_SETS[revision]
                expected = sorted(
                    name for name, digest in legacy.items()
                    if digest != INSTALLER.KNOWN_MANAGED_BODIES[name])
                superseded = INSTALLER.superseded_managed_roles(hooks, prek)
                self.assertEqual(superseded, expected)
                self.assertIn("--re-anchor", INSTALLER.ensure_argv(Path("repro"), superseded))
        # The repository's own Prek scripts in a dispatcher slot carry no
        # contract and are never a reason to re-anchor.
        for name in INSTALLER.KNOWN_MANAGED_BODIES:
            (hooks / name).unlink()
        for hook_type in ("pre-commit", "pre-push"):
            (hooks / hook_type).write_bytes(INSTALLER.canonical_body(prek, hook_type))
        self.assertEqual(INSTALLER.superseded_managed_roles(hooks, prek), [])
        # A body of no known set is refused, never re-anchored.
        target = hooks / "post-merge.repro-managed"
        target.write_bytes((LEGACY_FIXTURES[V0226] / "post-merge.repro-managed").read_bytes() + b"# foreign\n")
        with self.assertRaisesRegex(RuntimeError, "unknown or modified managed hook template"):
            INSTALLER.superseded_managed_roles(hooks, prek)

    def test_bootstrap_reports_reanchoring_older_bodies_and_not_current_ones(self) -> None:
        self.install_legacy_bodies(V0226)
        result = self.run_installer(True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Re-anchoring managed hooks an older selected Repro wrote:", result.stdout)
        self.current_values()
        again = self.run_installer(True)
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertNotIn("Re-anchoring", again.stdout)
        self.current_values()

    def test_foreign_contract_body_of_no_known_set_is_refused_not_reanchored(self) -> None:
        # A managed body with a valid shape but a contract token no selected
        # package produced (a different, possibly newer build) is refused by
        # the installer before any write, exactly as before re-anchoring.
        self.install_legacy_bodies(V0226)
        target = self.primary / ".git/hooks/pre-push.repro-managed"
        body = target.read_bytes()
        foreign = re.sub(rb"(reprobuild\.managed-hook\.v1\.[a-z-]+\.)[0-9a-f]{16}", rb"\g<1>0123456789abcdef", body)
        self.assertNotEqual(foreign, body)
        target.write_bytes(foreign)
        self.assert_installer_refuses("unknown or modified", bootstrap=True)

    def rewrite_refusal_value(self, name: str, value: bytes) -> None:
        target = self.primary / ".git/hooks" / name
        canonical, _ = INSTALLER.split_refusal_record_dir(target.read_bytes())
        target.write_bytes(INSTALLER.render_refusal_record_dir(canonical, value))

    def test_workspace_refusal_dir_faults_refuse_by_name(self) -> None:
        values = self.migrated_workspace_values()
        hooks = self.primary / ".git/hooks"
        originals = {name: (hooks / name).read_bytes() for name in INSTALLER.KNOWN_MANAGED_BODIES}
        outside = INSTALLER.quote_shell_posix(
            b"/nonexistent-elsewhere/.repro/build/reports/managed-hook-refusals/" + b"0" * 64)
        faults = {
            "outside the checkout and its ancestors": lambda: [self.rewrite_refusal_value(n, outside) for n in values],
            "carry different refusal-record directories": lambda: self.rewrite_refusal_value("post-merge.repro-managed", b"''"),
            "unknown or modified managed hook template": lambda: (hooks / "pre-push.repro-managed").write_bytes(
                originals["pre-push.repro-managed"].replace(b"set +x\n", b"set -x\n", 1)),
        }
        for expected, inject in faults.items():
            with self.subTest(fault=expected):
                inject()
                try:
                    self.assert_installer_refuses(expected, bootstrap=True)
                finally:
                    for name, body in originals.items():
                        (hooks / name).write_bytes(body)
                        (hooks / name).chmod(0o755)

    def test_refusal_dir_admits_only_canonical_values_beneath_the_checkout(self) -> None:
        key = b"a" * 64
        root = self.primary.resolve()
        tail = b"/.repro/build/reports/managed-hook-refusals/" + key
        for workspace in (root, root.parent):
            INSTALLER.validate_refusal_record_dir(INSTALLER.quote_shell_posix(os.fsencode(workspace) + tail), root)
        INSTALLER.validate_refusal_record_dir(b"''", root)
        refused = {
            "outside the checkout and its ancestors": INSTALLER.quote_shell_posix(os.fsencode(root / "nested") + tail),
            "not canonical shell quoting": b"'" + os.fsencode(root) + tail + b"'",
            "not 64 lowercase hex": INSTALLER.quote_shell_posix(os.fsencode(root) + tail[:-1] + b"A"),
            "not beneath .repro/build/reports/managed-hook-refusals": INSTALLER.quote_shell_posix(os.fsencode(root) + b"/.repro/other/" + key),
            "normalized absolute path": INSTALLER.quote_shell_posix(os.fsencode(root) + b"/../x" + tail),
        }
        for expected, value in refused.items():
            with self.subTest(expected=expected):
                with self.assertRaisesRegex(RuntimeError, expected):
                    INSTALLER.validate_refusal_record_dir(value, root)
        with self.assertRaisesRegex(RuntimeError, "more than once"):
            INSTALLER.split_refusal_record_dir(b"REPRO_REFUSAL_RECORD_DIR=''\nREPRO_REFUSAL_RECORD_DIR=''\n")

    def test_installer_child_drops_leaked_launcher_path(self) -> None:
        # A reprobuild launcher's self-reference leaked from the shell must not
        # reach the selected engine; unrelated variables, including other
        # REPRO_* settings, pass through unchanged.
        inherited = {
            "PATH": "/declared/bin",
            "REPRO_PUBLIC_CLI_PATH": "/other/reprobuild/bin/repro",
            "REPROBUILD_REPRO": "/selected/bin/repro",
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "http.extraHeader",
            "GIT_CONFIG_VALUE_0": "secret",
        }
        isolated = INSTALLER.local_installer_child_environment(inherited)
        self.assertNotIn("REPRO_PUBLIC_CLI_PATH", isolated)
        self.assertEqual(isolated, {"PATH": "/declared/bin", "REPROBUILD_REPRO": "/selected/bin/repro"})
        self.assertNotEqual(isolated, inherited, "the installer would not re-launch itself without the leaked path")

if __name__ == "__main__":
    unittest.main()
