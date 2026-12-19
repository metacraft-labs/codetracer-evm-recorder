"""Genuine complete hook factory from the declared immutable native package.

Source-only proposal. Private qualification must bind the complete constructor,
all runtime roles, executable chain, legacy/refusal controls and natural drains.
"""
from __future__ import annotations
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import errno
import sys
import tempfile
import time
from types import MappingProxyType

# The selected Reprobuild is the organisation's pin: pins/reprobuild.json in the
# metacraft-github-actions revision this repository's flake.lock records (the
# flake reaches the package through it, with builtins.getFlake). The factory
# admits only a pinned revision reviewed here: the NAR hash of its complete
# source and the sha256 of its hook-factory module. A pin with no entry is
# refused, so moving the lock to a new pin needs a new reviewed entry, and the
# managed bodies of install-canonical-hooks.py measured from that package.
#
# - 37a109c4e1cf650e6eb79b11d9fadf6e49e64614, v0.2.36: narHash from the pin and
#   `nix flake prefetch`; the module digest from `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`,
#   2026-11-26.
# - e6c41d0ab7b5f85cb41059064320c787bc14ca6c, v0.2.38: reviewed 2026-11-29 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 37a109c4 e6c41d0a` of the module: the managed hook-body
#   generator and the hook contract are unchanged; the hook-time changes are
#   the pre-commit re-pin keeping a non-advancing sibling pin with a notice
#   instead of refusing, the pre-push record-store guard warning on (not
#   refusing for) a disagreement between destination refs while still
#   refusing any change to a published record, a pre-push refusal of a
#   tracked develop overlay lock, and the post-commit cache-push trace
#   shape. The new git invocations quote every argument and pass
#   `--end-of-options`. narHash from the pin, recomputed with `nix flake
#   prefetch`; the module digest recomputed from `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 89a3b0f57f7a95a832aff040c38c5ef065545d87, v0.2.38: reviewed 2026-11-30 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff e6c41d0a 89a3b0f5` of the module: the managed hook-body
#   generator and the hook contract are unchanged (the ten bodies differ from
#   e6c41d0a's only in the installing build's store path). The hook-time
#   changes are a separate `mainline-advanced` pre-push refusal for a remote
#   that moved on since the last fetch (still a refusal), develop overrides
#   of an enclosing workspace honoured only for a lock that belongs to it,
#   and lock-pinned producer checkouts given the object id `rev-parse`
#   verified as hex, followed by `--`. `health --fix` now refuses to clone a
#   sibling outside the workspace. The rest is build-engine work (cargo
#   fetch edges, isolated rustc edges, memory-cap reporting, test counts).
#   narHash from the pin, recomputed with `nix flake prefetch`; the module
#   digest recomputed from `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 44152a6de092454d28de1e37192adced0329362b, v0.2.38: reviewed 2026-12-01 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 89a3b0f5 44152a6d` of the module (+553/-117) and of the
#   new companion_locks.nim it imports: the managed hook-body generator and
#   the hook contract are unchanged (the ten bodies differ from 89a3b0f5's
#   only in the installing build's store path). The hook-time changes: the
#   pre-commit lock re-pin and `repro push --sync` also re-pin and stage the
#   project's other committed solve files (`locks/*.lock`), rewriting only
#   their sibling `deps` revisions and integrity, and only when the rewrite
#   reads back as the re-pinned lock; the post-commit cache push records a
#   failed push in the post-commit trace instead of discarding it. The new
#   git invocations pass `--` before every path. The rest is build-engine
#   work (Nix realisation-bound tool identity keys, portable-record
#   bindings, RunQuota placement, `repro lock refresh --repin` reporting).
#   narHash from the pin, recomputed with `nix flake prefetch`; the module
#   digest recomputed from `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - bfcb795f7272b1c3fb878ebea1da044ce154f722, v0.2.38: reviewed 2026-12-02 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 44152a6d bfcb795f` of the module (+149/-9) and of
#   companion_locks.nim (+31): the managed hook-body generator and the hook
#   contract are unchanged (the ten bodies differ from 44152a6d's only in
#   the installing build's store path). The changes are in the lock writers:
#   a sibling that resolves to a directory with no commit or no fetch url is
#   refused by name before the solve, and `repro lock refresh` / `solve
#   --write` re-pin the companion solve files when they write the committed
#   lock. Nothing new runs at hook time. narHash from the pin, recomputed
#   with `nix flake prefetch`; the module digest recomputed from `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 3e219067023a25db49132c427de19227ef2be12c, v0.2.38: reviewed 2026-12-03 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff bfcb795f 3e219067` of the module (+1063/-296, 14
#   commits). The hook contract is unchanged. The body generator only
#   spells the installing build's path with `/` on a Windows host
#   (82574873e4); POSIX bodies differ from bfcb795f's only in the store
#   path. At hook time the post-commit report and the pre-push gate now
#   add `/.repro/` to the root's managed info/exclude block before filing
#   state there (e6acbcab96), hooks are installed in a repo-set primary's
#   members (3e21906702), and the pre-push gate names an engine/recipe SDK
#   mismatch (8ea0625337). The rest is outside the hooks: clone-integrity
#   checks in health and branch, a shared portable provider compile, a
#   probe of the PATH C compiler in path mode, per-user RunQuota daemon
#   recovery, and the HCR wire format. narHash from the pin, recomputed
#   with `nix flake metadata`; the module digest recomputed from `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 7c1fa573fbc9349c979669fb8c20e5d6ca071cc5, v0.2.38: reviewed 2026-12-04 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 3e219067 7c1fa573` of the module (+997/-112, 31 commits
#   in the range). The hook contract and body generator are unchanged;
#   POSIX bodies differ from 3e219067's only in the store path. The pin
#   skips 740ff299 and 8cc989b4: `repro lock update` (5d4fc56354) passed a
#   lock's url and revisions to `git fetch` where git read them as options
#   (command execution, reproduced), and `develop --all` and the workspace
#   VCS clone, fetch and ls-remote did the same. 8cc989b44c and 7c1fa573fb
#   refuse such values before any subprocess, end git's options with
#   --end-of-options and disable ext::; the three attacks were re-run
#   against this build and refused. At hook time the pre-push gate's
#   sibling-pin evidence (ca5ab0461c) and RunQuota refusal text
#   (d28c545ae7) change, and a refused per-user RunQuota daemon gets a
#   daemon beside it (c7e06f0e01). The rest is tool provisioning, Nix
#   realisation, sharded tests and nested-project lock update. narHash
#   recomputed with `nix flake metadata`; the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 966f1503976a41df11c0e693142eb0e971e43058, v0.2.38: reviewed 2026-12-05 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 7c1fa573 966f1503` of the module (+397/-61, 37 commits
#   in the range). The hook contract and body generator are unchanged;
#   POSIX bodies differ from 7c1fa573's only in the store path. New:
#   deletes and checkout writes steered by committed content never go
#   through a symbolic link or junction (9fbd7b500f, 966f150397), and a
#   Nix realisation's receipt names only the derivation's outputs
#   (069635fba5, the cold-store compiler fix). At hook time the pre-push
#   gate judges a linked worktree in its own workspace against that
#   workspace's siblings (75f0d1697f), refuses a solve RunQuota could not
#   serve as gate_runquota_unavailable instead of blaming the recipe
#   (ce5f98f93e), and push --sync refuses a member reached through a link.
#   The lock-update, revision and clone attacks of the 7c1fa573 review
#   are still refused by this build. narHash recomputed with `nix flake
#   metadata`; the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - f4029128638e6016995b8da1f9ec25810c4eaf15, v0.2.38: reviewed 2026-12-07 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 966f1503 f4029128` of the module (+1127/-134, 102
#   commits in the range, 26 of them touching it), in two steps through
#   d525c28b and a3a46136, which were reviewed and not pinned. The hook
#   contract and body generator are unchanged; POSIX bodies differ from
#   966f1503's only in the store path. At hook time:
#   - the managed hooks are never written or chmodded through a link, and a
#     core.hooksPath inside the work tree reached through one is refused
#     (f50808e022, 501cf1112c);
#   - a plain ensure, and the hooks' own self-heal, migrate a body whose
#     contract token an earlier release generated (`migrated-older-body`,
#     829f257d3). The release records it trusts are compiled in from
#     libs/repro_cli_support/src/repro_cli_support/managed_hook_release_
#     contracts.txt, which the narHash covers and source_sha does not. A
#     token no release recorded is still refused;
#   - the pre-push gate is stricter about lock edges (b8bd8f5ef6), judges a
#     project's siblings against that project's own pins (c4b3f27b4), and
#     refuses a member of a workspace recording no projects (963f87c74);
#   - an inherited REPRO_PUBLIC_CLI_PATH is no longer baked into hook
#     bodies (6d2c9de659), and withheld source roots are removed from
#     actions rather than blanked (b2b0c9a7e).
#   The lock-update, revision and clone attacks of the 7c1fa573 review are
#   still refused by this build, and so are a committed hooks-directory
#   link and a managed body slot that is a link. narHash recomputed with
#   `nix flake metadata`; the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 988974bf740dde6612312a72fcc62b3e6a97b764, v0.2.38: reviewed 2026-12-09 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff f4029128 988974bf` of the module (+1055/-145, 41
#   commits in the range, 11 of them touching it), in two steps through
#   630863ad, which was reviewed and not pinned (630863ad..988974bf only
#   names four path literals as constants of the same value), and the
#   new committed_lock_self_pin.nim it calls. The hook contract and body
#   generator are unchanged; POSIX bodies differ from f4029128's only in
#   the store path. At hook time the pre-push gate now refuses a
#   committed repro.lock whose self entry is not an ancestor of the pushed
#   commit (2c9834334). It asks git only locally (no lazy fetch, no
#   protocol), validates every revision as a full object id, passes each
#   value as its own argument after `--end-of-options`, and only reads.
#   The largest change, lock-pinned producers realised once per host under
#   the store (8511cecf3), runs at build time; it keeps the name and
#   revision validation and the containment check of the old cache path.
#   The lock-update, revision and clone attacks of the 7c1fa573 review are
#   still refused by this build, and so are a committed hooks-directory
#   link and a managed body slot that is a link. narHash recomputed with
#   `nix flake metadata`; the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 2075be954a7872f4a9edea8f3e150e6837586170, v0.2.38: reviewed 2026-12-10 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 988974bf 2075be95` of the module (+339/-61, 6 commits).
#   The hook contracts are unchanged. Two changes act at hook time:
#   - 4eed1f123: each dispatcher names itself in REPRO_HOOK_DISPATCHING
#     (`<hooks dir>/<hook>`, matched as a quoted literal) when it runs its
#     chained hook, and a dispatcher that finds its own name there does
#     not run that hook again; a chained hook that execs `pre-commit`/
#     `prek hook-impl` counts as a framework shim. This bounds the
#     re-entry loop of 2026-12-09. The five dispatchers change by this
#     alone; the `.repro-managed` bodies differ from 988974bf's only in
#     the store path.
#   - 6ee69a077: the pre-push gate refuses (exit 2) from a root that a
#     repro-workspace.toml claims but whose manifests are not resolved,
#     where it used to pass as a no-op. It only adds a refusal.
#   The rest runs at build time (lock-pinned catalog git inheriting
#   with the repository bindings and loader controls unset by name,
#   a508543d6 producer admission, `repro stats --fleet`). The
#   lock-update, revision and clone attacks of the 7c1fa573 review are
#   still refused by this build, and so are a committed hooks-directory
#   link and a managed body slot that is a link. narHash recomputed with
#   `nix flake metadata`; the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 7925def1228c7e617739424128fcfb6afc125a5f, v0.2.38: reviewed 2026-12-11 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 2075be95 7925def1` of the module (+216/-36, 3 commits;
#   the library +342/-58 with infra.nim and the CLI help). The hook
#   contracts and the five dispatchers are unchanged; the `.repro-managed`
#   bodies differ from 2075be95's only in the store path. At hook time:
#   - bcd8ad3ea: a plain `hooks ensure`, and the hooks' self-heal, keep
#     the build a managed body names as its installing build when that
#     build is another, still executable, and still services the same
#     contract (probed by running it); the body is re-rendered with that
#     build baked and the outcome is `kept-installing-build`. Only
#     `--re-anchor` moves the anchor, so hooks written by an earlier pin
#     stay on it until then. The probe runs a path the body already
#     runs on every fire, so it crosses no new trust boundary.
#   - 818ec327a: the pre-push gate reads `.github/sibling-repos` as
#     clone-siblings does (a trailing `# comment` is not part of the
#     ref); the ref is still validated as before.
#   It also moves io-mon 5693a90f -> b6b4b79f, which every monitored
#   action the gate runs sees through the shim: the Linux shim no longer
#   exports the Nim runtime (NimMain and two more), a monitored host
#   takes the shim's terminating-signal handlers for the default, a host
#   with no dependency set drops an inherited REPRO_MONITOR_DEP_SHM, and
#   Windows enforces the capture budget. The lock-update, revision and
#   clone attacks, a committed hooks-directory link, a managed body slot
#   that is a link and the dispatcher re-entry loop are still refused or
#   bounded by this build. narHash recomputed with `nix flake prefetch`;
#   the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
# - 59bfc5b74efd5fcc373a90f371a210c67c36664f, v0.2.38: reviewed 2026-12-19 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 7925def1 59bfc5b7` of the module (+256/-52 with
#   cli_description.nim and content_id.nim; 4 commits touch the module).
#   The hook contracts, the body generator and the five dispatchers are
#   unchanged; the `.repro-managed` bodies differ from 7925def1's only in
#   the store path. Nothing in the range acts at hook time; the gate's
#   build steps see:
#   - e1ceb59fc: a store realisation is verified with Git LFS's filters
#     off, and a changed path is accepted only when its committed blob is
#     an LFS pointer whose size and SHA-256 the file matches (no links).
#   - 50d2018c6: build steps that declare no network run confined
#     (netDenied) on Linux, reaching only the blessed harness and RunQuota
#     sockets; a declared escape hatch is keyed and reported.
#   - 7fa982273 (daemon watch exit) and 14f1aa8d4 (a missing path
#     selector is refused before the lock is read).
#   It also moves the Nim fork 7f04ee8e -> 10fef47b and adds the
#   nim-exec-protocols source (4a85aa645). The lock-update, revision and
#   clone attacks, a committed hooks-directory link, a managed body slot
#   that is a link and the dispatcher re-entry loop are still refused or
#   bounded by this build, and a plain ensure keeps hooks 7925def1 wrote.
#   narHash recomputed with `nix flake prefetch`; the module digest with
#   `git show <rev>:libs/repro_cli_support/src/repro_cli_support.nim |
#   sha256sum`.
# - b2b722ef02fbdb65daa045a0eaea39d749b0ffea, v0.2.38: reviewed 2026-12-19 by
#   the ct-review agent (an automated agent review, not a human one), which
#   read `git diff 59bfc5b7 b2b722ef` of the module (164 commits in the
#   range, 10 touch the module). The hook contracts, the body generator
#   and the five dispatchers are unchanged; the `.repro-managed` bodies
#   differ from 59bfc5b7's only in the store path. At hook time:
#   - 01478b3fd: `hooks ensure` and the self-heal move a hook off an
#     installing build that reports an earlier release than this one
#     (`replaced-older-installing-build`); builds of the same release
#     are still kept. A commit-time lock rewrite refuses to write fewer
#     `deps` records than it replaces.
#   - 7436ff585: a hooks path inside the common git directory is exempt
#     from the work-tree link check. It matches the path as spelled, not
#     as resolved, so a committed work-tree link is still refused
#     (re-measured with this build).
#   - 303e82a86: the gate compares an exact flake pin with its checkout
#     only when the shell substitutes that pin.
#   It also carries 4535780dba (the netDenied confinement no longer
#   refuses a racing nscd socket lookup), moves runquota 29032bc8 ->
#   8d9564b7 and nim-exec-protocols to ad6901b8. The lock-update,
#   revision and clone attacks, a managed body slot that is a link and
#   the dispatcher re-entry loop are still refused or bounded, and a
#   plain ensure keeps hooks 59bfc5b7 wrote. narHash recomputed with
#   `nix flake prefetch`; the module digest with `git show
#   <rev>:libs/repro_cli_support/src/repro_cli_support.nim | sha256sum`.
PINS_INPUT = 'metacraft-github-actions'
REVIEWED = MappingProxyType({
    '37a109c4e1cf650e6eb79b11d9fadf6e49e64614': MappingProxyType({
        'narHash': 'sha256-yX3J1U8U9zeexAQUSUhl/Dn3kFlMZAXyFZPsnVKXztg=',
        'source_sha': 'f2eff59eb4474a600f72a8658e99fe03e7584a88ce5d35918eabe933822fd058',
    }),
    'e6c41d0ab7b5f85cb41059064320c787bc14ca6c': MappingProxyType({
        'narHash': 'sha256-kHDYDw8mfx+UbbAxLzXBsWwL+9ZIsOgvuU8UIFoEwTA=',
        'source_sha': 'cb2f5e2faf23a18c4e24faef5f8e7b38f0e9e63e5dd816d97041829aed13d42d',
    }),
    '89a3b0f57f7a95a832aff040c38c5ef065545d87': MappingProxyType({
        'narHash': 'sha256-y9ejdG8r9rYMTsM69/dVErc6qi9DNa8aNXpZKCnhpv0=',
        'source_sha': '7469ea2de571ae45422d542d70f05e77fb74d1deb90dbdb7f63febd8e4b73a3a',
    }),
    '44152a6de092454d28de1e37192adced0329362b': MappingProxyType({
        'narHash': 'sha256-JJzr7/d6qxJGbHULEqs2EcinCrjpa1dok8Yn+QNhKcc=',
        'source_sha': '13023f3aa1cd2a0fa6ff200811bb5567e64db29e050215fa9a8984dbfdf0ce0d',
    }),
    'bfcb795f7272b1c3fb878ebea1da044ce154f722': MappingProxyType({
        'narHash': 'sha256-xdo/5h5mSVvkV3KF7+mmkqlWe2pTrAps8ZkaD2ugvZo=',
        'source_sha': '5a90a46c99665ffb3e2d4043dcfbbafe24be6f7940c54fb35d49d516edcae038',
    }),
    '3e219067023a25db49132c427de19227ef2be12c': MappingProxyType({
        'narHash': 'sha256-7M6itY9OLSzOgMhjbO1gF4X7Xj9giN8XT8vK+t9Zm3o=',
        'source_sha': '228dd4817fb4dfaed88f10e30c8e9f99e7247fc2a3cfe415755dca0c8eb7de38',
    }),
    '7c1fa573fbc9349c979669fb8c20e5d6ca071cc5': MappingProxyType({
        'narHash': 'sha256-io1eB6QP6FSkfSveIjN8OF4AUl7rN2+nkiUgdC36BK0=',
        'source_sha': 'ca6d7799f4064730f838fd5eb32bfa0a9b6bc1fcbf2cbecf386d71aa4624eadb',
    }),
    '966f1503976a41df11c0e693142eb0e971e43058': MappingProxyType({
        'narHash': 'sha256-gqdCO+IOvDlAtjZdagYf1pTF8Lx/bnRqhkZS8t+fDBc=',
        'source_sha': '39b7f5f85b8fb2fa6343ec6ed846026c8b9dd195777202dd5cbdc955cc442f22',
    }),
    'f4029128638e6016995b8da1f9ec25810c4eaf15': MappingProxyType({
        'narHash': 'sha256-Wk5iV7nBYUlH2RDNimg+vEXXWmIfecHSbDhfIYLVI1w=',
        'source_sha': 'bc04261d266836a6260f642d89d01783d010f14fc15ddd5d354d614872bcaf4a',
    }),
    '988974bf740dde6612312a72fcc62b3e6a97b764': MappingProxyType({
        'narHash': 'sha256-GqhuFOCzuH7T6B3zDx7/J0t2K74Tn+f0dnPwx+Uieyw=',
        'source_sha': '96db48ecf8a4859db7802c90271ad7ab532144b11d61f531bf90009b9009feae',
    }),
    '2075be954a7872f4a9edea8f3e150e6837586170': MappingProxyType({
        'narHash': 'sha256-mkqW6IOS6ip1BJcP3z3n+yjnHyI7XLxQBY7ExTsFIZ0=',
        'source_sha': 'b86a769aef71d41fa22594cbbe2b6333ff7ffdc9019fe34e4212e5a65362fb9e',
    }),
    '7925def1228c7e617739424128fcfb6afc125a5f': MappingProxyType({
        'narHash': 'sha256-uGsSOqw4iBTRsbn/tTquYm4kLOGY61LQGWZZ+gMpEAo=',
        'source_sha': '5699c51cbd32f9ee2ed69ab60c5fb3ee5ef079914dffd7b45beb55fcc7dca6c6',
    }),
    '59bfc5b74efd5fcc373a90f371a210c67c36664f': MappingProxyType({
        'narHash': 'sha256-VVHxXeDbDyegX6RrTHt5Q3CQXky99eiJVsS1/UV5lq0=',
        'source_sha': '225d9856d4c43971b8db66cbc2f960abb680d250398b842fb5eed756f0b49de6',
    }),
    'b2b722ef02fbdb65daa045a0eaea39d749b0ffea': MappingProxyType({
        'narHash': 'sha256-Nmm6i+IbrQHvZ8LTpvYK3TKDXPLiGQEDJ59wB3cWOf8=',
        'source_sha': '603a97546a88f81370f531194e5ccafe36cb879373b1992ed0c8ea206738c313',
    }),
})
HOOKS = ('pre-commit', 'pre-push', 'post-commit', 'post-checkout', 'post-merge')


NIX_STORE = Path('/nix/store')


def trusted_owner(resolved: Path, store: Path = NIX_STORE) -> int:
    """The uid a principal at `resolved` must be owned by.

    Outside the Nix store that is root. Inside it, it is the owner of the store
    directory itself: root on a multi-user (daemon) install, but the installing
    user on a single-user one, where every store path is that user's (a CI
    runner on a single-user install refused the selected repro for this, run
    46191267519). Either way it is the one account that can write the store,
    so a store path owned by anyone else is still refused; only uid 0 being
    the store's owner is not assumed.

    `resolved` is a fully resolved path, so the store is resolved too before
    the two are compared. Otherwise a store reached through a symlink, such
    as anything under macOS's /tmp or /var (links to /private/tmp and
    /private/var), never contains its own resolved paths.
    """
    store = store.resolve()
    if resolved.is_relative_to(store):
        return store.stat().st_uid
    return 0


def principal(path: Path, store: Path = NIX_STORE) -> dict:
    path = path.absolute()
    resolved = path.resolve(strict=True)
    meta = resolved.stat()
    if not stat.S_ISREG(meta.st_mode) or meta.st_uid != trusted_owner(resolved, store) or meta.st_mode & 0o222:
        raise RuntimeError('factory principal is not an immutable file owned by its store (or root): ' + str(path))
    return {'path': str(path), 'resolved': str(resolved),
            'mode': stat.S_IMODE(meta.st_mode), 'sha256': hashlib.sha256(resolved.read_bytes()).hexdigest(),
            'link': os.readlink(path) if path.is_symlink() else None}


def os_observer_principal(path: Path) -> dict:
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or not info.st_mode & 0o111 or info.st_mode & 0o022:
        raise RuntimeError('OS observer is not a root-owned executable with protected group/other modes')
    return {'path': str(path), 'dev': info.st_dev, 'ino': info.st_ino,
            'mode': stat.S_IMODE(info.st_mode), 'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}


def session_census(sid: int) -> dict:
    # Frontend scope only: same UID, live non-zombie session members.
    remaining, unknown = [], []
    try:
        if sys.platform.startswith('linux'):
            for entry in Path('/proc').iterdir():
                if not entry.name.isdigit():
                    continue
                try:
                    if entry.stat().st_uid != os.getuid():
                        continue
                    raw = (entry / 'stat').read_text()
                    fields = raw[raw.rindex(')') + 2:].split()
                    if int(fields[3]) == sid and fields[0] != 'Z':
                        remaining.append(int(entry.name))
                except OSError as error:
                    if error.errno not in (errno.ESRCH, errno.ENOENT):
                        unknown.append({'pid': entry.name, 'error': repr(error)})
                except (ValueError, IndexError) as error:
                    unknown.append({'pid': entry.name, 'error': repr(error)})
        elif sys.platform == 'darwin':
            result = subprocess.run(['/bin/ps', '-axo', 'pid=,uid=,stat='], capture_output=True, text=True)
            if result.returncode:
                unknown.append({'observer': 'ps', 'exit': result.returncode})
            else:
                for line in result.stdout.splitlines():
                    try:
                        pid, uid, state = line.split()
                        if int(uid) == os.getuid() and not state.startswith('Z') and os.getsid(int(pid)) == sid:
                            remaining.append(int(pid))
                    except OSError as error:
                        if error.errno not in (errno.ESRCH, errno.ENOENT):
                            unknown.append({'observer': 'ps', 'line': line, 'error': repr(error)})
                    except ValueError as error:
                        unknown.append({'observer': 'ps', 'line': line, 'error': repr(error)})
        else:
            unknown.append({'unsupportedPlatform': sys.platform})
    except OSError as error:
        unknown.append({'observer': 'session census', 'error': repr(error)})
    return {'remaining': sorted(remaining), 'unknown': unknown}


def terminal(argv: list[str], cwd: Path, env: dict[str, str]) -> str:
    # Capture to ordinary exclusive files, so the child cannot block on pipes.
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        child = subprocess.Popen(argv, cwd=cwd, env=env, stdout=out, stderr=err, start_new_session=True)
        identity_error = None
        try:
            if os.getsid(child.pid) != child.pid:
                raise RuntimeError('new direct child does not own the expected session')
        except (OSError, RuntimeError) as error:
            identity_error = error
        interrupted = None
        try:
            while True:
                try:
                    code = child.wait()
                    break
                except (KeyboardInterrupt, InterruptedError) as error:
                    interrupted = interrupted or error
        finally:
            while child.poll() is None:
                try:
                    child.wait()
                except (KeyboardInterrupt, InterruptedError) as error:
                    interrupted = interrupted or error
        out.seek(0)
        err.seek(0)
        stdout, stderr = out.read(), err.read()
        census = session_census(child.pid)
        while census['remaining'] and not census['unknown']:
            try:
                time.sleep(0.1)
            except (KeyboardInterrupt, InterruptedError) as error:
                interrupted = interrupted or error
            census = session_census(child.pid)
        if census != {'remaining': [], 'unknown': []}:
            raise RuntimeError('real factory child session did not naturally drain: ' + repr(census))
        if identity_error is not None:
            raise RuntimeError('child session identity unavailable before kernel reap: ' + repr(identity_error))
        if interrupted is not None:
            raise interrupted
        if code != 0:
            raise RuntimeError('real factory command failed: ' + repr(argv) + '\n' + stderr.decode(errors='replace'))
        return stdout.decode().strip()


from types import MappingProxyType


# `nix derivation show` has printed four JSON shapes across the Nix releases
# this repository is entered with. Each is identified by its whole structure,
# not by a version key alone, because the oldest shape has no version key and
# a shape is only accepted when every distinguishing property agrees:
#
#   schema         top level                     body version  name spelling  inputs
#   legacy         {"/nix/store/<x>.drv": body}  absent        absolute       inputDrvs+inputSrcs
#   v3             {"<x>.drv": body}             3             basename       inputDrvs+inputSrcs
#   v4 (bare)      {"<x>.drv": body}             4             basename       inputs
#   v4 (envelope)  {"version": 4,                4             basename       inputs
#                   "derivations": {...}}
#
# Measured 2026-10-31 on one .drv: legacy from Nix 2.28.5 (the Nix Repro 0.2.17
# drives) and 2.31.5, v3 from 2.32.6, bare v4 from
# 2.33pre20251107, envelope v4 from 2.34.7 and 2.35pre20260504. The captured
# outputs are tests/fixtures/nix-derivation-show/. Nix documents the formats in
# its manual under "Derivation JSON Format"
# (https://nix.dev/manual/nix/latest/protocols/json/derivation).
DERIVATION_SCHEMAS = MappingProxyType({
    # schema: (body version, store paths spelled absolute, input keys)
    'legacy': (None, True, frozenset({'inputDrvs', 'inputSrcs'})),
    'v3': (3, False, frozenset({'inputDrvs', 'inputSrcs'})),
    'v4': (4, False, frozenset({'inputs'})),
})
DERIVATION_BODY_KEYS = frozenset({'args', 'builder', 'env', 'name', 'outputs', 'system'})
# Present in every schema only for a __structuredAttrs derivation.
OPTIONAL_DERIVATION_BODY_KEYS = frozenset({'structuredAttrs'})


def derivation_schema(body, enveloped):
    """Name the schema of one derivation body, or raise naming what is unknown."""
    if not isinstance(body, dict):
        raise RuntimeError('package constructor body is not an object')
    version = body.get('version')
    if 'version' in body and type(version) is not int:
        raise RuntimeError('package constructor body version is not an integer')
    keys = set(body) - OPTIONAL_DERIVATION_BODY_KEYS
    for schema, (expected_version, _, input_keys) in DERIVATION_SCHEMAS.items():
        expected_keys = DERIVATION_BODY_KEYS | input_keys | (set() if expected_version is None else {'version'})
        if version == expected_version and keys == expected_keys:
            # Only the v4 schema is ever wrapped in the version envelope.
            if enveloped and schema != 'v4':
                break
            return schema
    raise RuntimeError(
        'unsupported package constructor derivation JSON: body version ' + repr(version)
        + ' with keys ' + repr(sorted(body)) + (' inside a version envelope' if enveloped else '')
        + '; supported are the legacy (Nix <= 2.31), v3 (Nix 2.32) and v4 (Nix >= 2.33) schemas')


class _Members(list):
    """The (name, value) members of one decoded JSON object, in document order."""


def _refuse_repeated_members(value, path):
    if isinstance(value, _Members):
        members = {}
        for name, member in value:
            if name in members:
                raise RuntimeError('package constructor JSON repeats member ' + json.dumps(name) + ' in object ' + path)
            members[name] = _refuse_repeated_members(member, path + '[' + json.dumps(name) + ']')
        return members
    if isinstance(value, list):
        return [_refuse_repeated_members(item, path + '[' + str(index) + ']') for index, item in enumerate(value)]
    return value


def decode_derivation_show(text):
    """Decode the stdout of `nix derivation show`, refusing a repeated member name.

    json.loads keeps only the last of two members with one name, so the shape
    checks of selected_derivation_body would never see the first one. Refuse
    the repetition at every nesting level, before any key set is compared,
    naming the member and the path of the object that repeats it."""
    return _refuse_repeated_members(json.loads(text, object_pairs_hook=_Members), '$')


def selected_derivation_body(decoded, drv):
    """Return the body of the one derivation `nix derivation show <drv>` printed.

    Accepts exactly the schemas in DERIVATION_SCHEMAS and refuses anything
    else, including a shape whose parts belong to different schemas."""
    if not isinstance(decoded, dict):
        raise RuntimeError('package constructor JSON is not an object')
    enveloped = 'version' in decoded or 'derivations' in decoded
    if enveloped:
        if set(decoded) != {'version', 'derivations'} or type(decoded['version']) is not int or decoded['version'] != 4:
            raise RuntimeError('unsupported package constructor JSON envelope')
        entries = decoded['derivations']
        if not isinstance(entries, dict):
            raise RuntimeError('package constructor derivations is not an object')
    else:
        entries = decoded
    if len(entries) != 1:
        raise RuntimeError('ambiguous package constructor')
    name, body = next(iter(entries.items()))
    schema = derivation_schema(body, enveloped)
    absolute = DERIVATION_SCHEMAS[schema][1]
    if name != (str(drv) if absolute else drv.name):
        raise RuntimeError('package constructor does not name the exact selected derivation')
    outputs = body['outputs']
    if not isinstance(outputs, dict) or not isinstance(outputs.get('out'), dict) or not isinstance(outputs['out'].get('path'), str):
        raise RuntimeError('package constructor has no out output path')
    if outputs['out']['path'].startswith('/nix/store/') != absolute:
        raise RuntimeError('package constructor output path spelling disagrees with its ' + schema + ' schema')
    if not isinstance(body['env'], dict):
        raise RuntimeError('package constructor env is not an object')
    return body


def selected_pin(owner: Path, nix: Path, env: dict[str, str]) -> dict:
    """The reviewed Reprobuild pin the owning flake.lock selects."""
    lock = json.loads((owner / 'flake.lock').read_text())
    node = lock['nodes']['root']['inputs'].get(PINS_INPUT)
    if not isinstance(node, str):
        raise RuntimeError('owning lock does not select the tool pins input')
    locked = lock['nodes'][node]['locked']
    if (locked.get('type'), locked.get('owner'), locked.get('repo')) != ('github', 'metacraft-labs', 'metacraft-github-actions') \
            or not re.fullmatch(r'[0-9a-f]{40}', str(locked.get('rev'))) or not str(locked.get('narHash', '')).startswith('sha256-'):
        raise RuntimeError('owning lock does not select an immutable tool pins revision')
    attrs = ' '.join(f'{key} = {json.dumps(locked[key])};' for key in ('type', 'owner', 'repo', 'rev', 'narHash'))
    tree = Path(terminal([str(nix), 'eval', '--raw', '--expr', '(builtins.fetchTree { ' + attrs + ' }).outPath'], owner, env))
    if tree.parent != Path('/nix/store'):
        raise RuntimeError('tool pins revision is outside immutable store authority')
    pin = json.loads((tree / 'pins/reprobuild.json').read_text())
    if (pin.get('schema'), pin.get('tool'), pin.get('owner'), pin.get('repo')) != (1, 'reprobuild', 'metacraft-labs', 'reprobuild'):
        raise RuntimeError('tool pins revision has no Reprobuild pin of the known schema')
    reviewed = REVIEWED.get(pin.get('rev'))
    if reviewed is None:
        raise RuntimeError('the pinned Reprobuild revision ' + str(pin.get('rev')) + ' has no reviewed hook-factory entry')
    if pin.get('narHash') != reviewed['narHash']:
        raise RuntimeError('the pinned Reprobuild source differs from the reviewed one')
    return {'rev': pin['rev'], 'narHash': reviewed['narHash'], 'source_sha': reviewed['source_sha']}


class SelectedFactory:
    def __init__(self, repro: Path, git: Path, owner: Path):
        self.owner = owner
        self.env = os.environ.copy()
        package = Path(self.env['REPROBUILD_NATIVE_PACKAGE']).absolute()
        source = Path(self.env['REPROBUILD_NATIVE_SOURCE']).absolute()
        if any(not str(p).startswith('/nix/store/') for p in (package, source)):
            raise RuntimeError('declared factory package/source/derivation must be immutable Nix store roles')
        if repro.absolute() != package / 'bin/repro':
            raise RuntimeError('selected executable differs from the declared complete package')
        nix = Path(shutil.which('nix') or '')
        nix_store = Path(shutil.which('nix-store') or '')
        self.pin = selected_pin(owner, nix, self.env)
        module = source / 'libs/repro_cli_support/src/repro_cli_support.nim'
        if hashlib.sha256(module.read_bytes()).hexdigest() != self.pin['source_sha']:
            raise RuntimeError('declared actual factory source bytes differ')
        self.principals = {str(p): principal(p) for p in (repro, git, nix, nix_store, module)}
        if sys.platform == 'darwin':
            self.os_observer = Path('/bin/ps')
            self.os_observer_identity = os_observer_principal(self.os_observer)
        wrapper = repro.read_text()
        first = wrapper.splitlines()[0]
        shebang = re.fullmatch(r'#! ?(/nix/store/[^ /]+/bin/bash)( -e)?', first)
        if shebang is None:
            raise RuntimeError('unsupported native package interpreter binding')
        interpreter = Path(shebang.group(1))
        self.interpreter_argument = shebang.group(2)
        targets = re.findall(r'^exec -a "\$0" "([^\"]+)"', wrapper, re.MULTILINE)
        if targets != [str(package / 'bin/.repro-wrapped')]:
            raise RuntimeError('unsupported or nonpackage wrapped executable binding')
        for p in (interpreter, Path(targets[0])):
            self.principals[str(p)] = principal(p)
        # The runtime controller additionally binds ELF/Mach-O loader/dependency
        # closure before qualification; wrapper resolution alone is insufficient.
        if terminal([str(nix), 'hash', 'path', '--sri', str(source)], owner, self.env) != self.pin['narHash']:
            raise RuntimeError('complete selected source NAR differs from the reviewed immutable input')
        # Query the actual selected output's supported metadata instead of
        # injecting .drvPath string context into the consuming dev shell.
        deriver_value = terminal([str(nix_store), '--query', '--deriver', str(package)], owner, self.env)
        drv = Path(deriver_value)
        valid_deriver_path = drv.is_absolute() and drv.parent == Path('/nix/store') and drv.suffix == '.drv'
        if deriver_value == 'unknown-deriver' or (valid_deriver_path and not drv.is_file()):
            # A substituted output may lack optional derivation metadata. Resolve
            # the declared immutable constructor; never accept the missing metadata.
            owner_bindings = {str(p): hashlib.sha256(p.read_bytes()).hexdigest()
                                for p in (owner / 'flake.nix', owner / 'flake.lock', Path(__file__))}
            principal_bindings = dict(self.principals)
            expression = ('let f = builtins.getFlake ' + json.dumps(str(owner)) + '; '
                            'r = builtins.getFlake f.inputs.' + PINS_INPUT + '.pins.reprobuild.flakeRef; '
                            'p = r.packages.${builtins.currentSystem}.default; '
                            'in { drv = p.drvPath; out = p.outPath; source = toString r; }')
            evaluated = json.loads(terminal([str(nix), 'eval', '--impure', '--json', '--expr', expression], owner, self.env))
            if set(evaluated) != {'drv', 'out', 'source'} or evaluated['out'] != str(package):
                raise RuntimeError('declared constructor does not select the exact actual output')
            restored_drv = Path(evaluated['drv'])
            if not restored_drv.is_absolute() or restored_drv.parent != Path('/nix/store') or restored_drv.suffix != '.drv' or not restored_drv.is_file():
                raise RuntimeError('declared constructor metadata was not actually materialized')
            if valid_deriver_path and restored_drv != drv:
                raise RuntimeError('declared constructor differs from retained output deriver metadata')
            evaluated_source = Path(evaluated['source'])
            if not str(evaluated_source).startswith('/nix/store/') or terminal([str(nix), 'hash', 'path', '--sri', str(evaluated_source)], owner, self.env) != self.pin['narHash']:
                raise RuntimeError('declared constructor input differs from the exact locked source')
            if owner_bindings != {str(p): hashlib.sha256(p.read_bytes()).hexdigest()
                                    for p in (owner / 'flake.nix', owner / 'flake.lock', Path(__file__))} or any(principal(Path(p)) != value for p, value in principal_bindings.items()):
                raise RuntimeError('constructor reconstruction source or principal changed')
            drv = restored_drv
        elif not valid_deriver_path:
            raise RuntimeError('selected complete package has no actual immutable constructor authority: ' + repr({'package': str(package), 'source': str(source), 'deriver': deriver_value}))
        self.principals[str(drv)] = principal(drv)
        printed = terminal([str(nix), 'derivation', 'show', str(drv)], owner, self.env)
        try:
            body = selected_derivation_body(decode_derivation_show(printed), drv)
        except RuntimeError as error:
            # `nix` comes from the entering environment's PATH, so say which one.
            raise RuntimeError(str(error) + ' (printed by ' + str(nix) + ')') from error
        constructed_source = Path(body['env']['src'])
        if not str(constructed_source).startswith('/nix/store/'):
            raise RuntimeError('constructor source is outside immutable store authority')
        # Nix copies the input path under a new store name; full NAR identity,
        # not lexical path equality, binds every byte, mode and link target.
        if terminal([str(nix), 'hash', 'path', '--sri', str(constructed_source)], owner, self.env) != self.pin['narHash']:
            raise RuntimeError('complete constructor source differs from locked input')
        constructed_module = constructed_source / 'libs/repro_cli_support/src/repro_cli_support.nim'
        self.principals[str(constructed_module)] = principal(constructed_module)
        if self.principals[str(constructed_module)]['sha256'] != self.pin['source_sha']:
            raise RuntimeError('actual constructor factory module differs')
        output = body['outputs']['out']['path']
        # This selected Nix schema reports a store basename; accept precisely
        # that basename or its canonical absolute spelling, no arbitrary paths.
        if output not in (package.name, str(package)):
            raise RuntimeError('constructor output differs from selected package')
        self.constructed_source = constructed_source
        self.constructor_sha = hashlib.sha256(json.dumps(body, sort_keys=True).encode()).hexdigest()
        self.bindings = {str(p): hashlib.sha256(p.read_bytes()).hexdigest()
                            for p in (owner / 'flake.nix', owner / 'flake.lock', Path(__file__))}
        self.guard()
        root = Path(tempfile.mkdtemp(prefix='evm-selected-real-hook-factory-'))
        root_identity = (root.stat().st_dev, root.stat().st_ino)
        cleanup_safe = False
        try:
            # Only this new, exclusive Git metadata context ignores inherited
            # command configuration; owning repository configuration is untouched.
            env = self.env.copy()
            for key in list(env):
                if key.startswith('GIT_'):
                    del env[key]
            env['GIT_CONFIG_NOSYSTEM'] = '1'
            env['GIT_CONFIG_GLOBAL'] = os.devnull
            terminal([str(git), 'init', '--quiet', str(root)], root, env)
            samples = {p.name: (p.read_bytes(), stat.S_IMODE(p.stat().st_mode))
                        for p in (root / '.git/hooks').iterdir() if p.is_file() and not p.is_symlink()}
            if len(samples) != 14 or any(not n.endswith('.sample') or m != 0o755 for n, (_, m) in samples.items()):
                raise RuntimeError('exclusive factory starts with unexpected active hooks')
            env['REPROBUILD_REPRO'] = str(repro)
            terminal([str(repro), 'hooks', 'ensure', '--vcs', str(root)], root, env)
            directory = root / '.git/hooks'
            expected = {n for hook in HOOKS for n in (hook, hook + '.repro-managed')}
            if {p.name for p in directory.iterdir()} != set(samples) | expected:
                raise RuntimeError('actual selected factory does not produce the complete ten roles')
            # Exact generated bytes/modes from this same checked Git factory.
            self.samples = MappingProxyType(samples)
            self.bodies = {}
            for name in expected:
                p = directory / name
                if p.is_symlink() or not p.is_file() or stat.S_IMODE(p.stat().st_mode) != 0o755:
                    raise RuntimeError('invalid actual factory role: ' + name)
                self.bodies[name] = p.read_bytes()
            for name, (data, mode) in samples.items():
                p = directory / name
                if p.is_symlink() or p.read_bytes() != data or stat.S_IMODE(p.stat().st_mode) != mode:
                    raise RuntimeError('factory changed genuine Git sample: ' + name)
            self.hashes = {n: hashlib.sha256(b).hexdigest() for n, b in self.bodies.items()}
            contracts = re.findall(rb'reprobuild\.managed-hook\.v1\.pre-commit\.[0-9a-f]{16}', self.bodies['pre-commit.repro-managed'])
            if len(set(contracts)) != 1:
                raise RuntimeError('ambiguous actual selected factory contract')
            self.contract = contracts[0].decode()
            if terminal([str(repro), 'hooks', 'protocol', '--require=2', '--hook-contract=' + self.contract], root, env) != '2':
                raise RuntimeError('selected factory protocol refused its actual complete body')
            self.guard()
            cleanup_safe = True
        finally:
            if cleanup_safe:
                info = root.lstat()
                if not stat.S_ISDIR(info.st_mode) or (info.st_dev, info.st_ino) != root_identity:
                    self.retained_factory = str(root)
                    raise RuntimeError('exclusive factory directory identity changed before cleanup')
                shutil.rmtree(root)
            else:
                self.retained_factory = str(root)
        self.guard()

    def guard(self):
        if hasattr(self, 'os_observer') and os_observer_principal(self.os_observer) != self.os_observer_identity:
            raise RuntimeError('Darwin OS observer identity changed')
        if any(principal(Path(p)) != value for p, value in self.principals.items()):
            raise RuntimeError('factory executable/source principal changed')
        if any(hashlib.sha256(Path(p).read_bytes()).hexdigest() != value for p, value in self.bindings.items()):
            raise RuntimeError('owning factory declarations changed')
