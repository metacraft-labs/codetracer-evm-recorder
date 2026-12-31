## Reprobuild dev env + build recipe for codetracer-evm-recorder.
##
## Mirrors the dev shell declared in ``flake.nix`` (Linux/macOS) and
## the Windows DIY env declared in ``env.ps1``. ``repro build`` /
## ``repro test`` reproduce the same artefacts and the same test set
## that ``just build`` / ``just test`` produce today.
##
## Per ``codetracer-specs/Repo-Requirements.md`` §2.8 the recipe
## expresses build and test execution NATIVELY through typed-tool
## edges (`cargo.build`, `cargo.test`). It does NOT delegate to
## `shell(command = "bash scripts/...")` wrappers for the Rust build /
## test — delegation defeats the engine's incremental-build,
## action-cache, per-test invalidation, and the CI sharding the engine
## grows into per ``reprobuild-specs/CI-Sharding.md``. The ONE
## ``sh.shell`` edge below wraps the repo's CLI-convention verification
## script, which is not a cargo target — it is a POSIX-shell assertion
## harness that ``just test`` runs after ``cargo test`` (see ``Justfile``
## ``test:``), so it is modelled as its own execute edge rather than
## dropped.
##
## On Windows the recipe drives real reprobuild tool provisioning via
## the tarball entries the ``uses:`` packages declare (cargo, rustc,
## nim, nimble, capnp). On Linux/macOS the Nix flake continues to
## supply the same toolchain. Either path produces byte-equivalent
## build outputs and the same test pass/fail set — CI cross-checks this
## through the side-by-side `ci.yml` (nix) + `ci-reprobuild.yml`
## (reprobuild) flow per Repo-Requirements §2.9.
##
## **This repo is a Rust CONSUMER of two sibling crates, but NOT a
## reprobuild ``uses: "<sibling>"`` consumer.** The recorder's
## ``Cargo.toml`` pulls in two crates from the sibling
## ``codetracer-trace-format`` repo via cargo ``path`` dependencies:
## ``codetracer_trace_types`` and ``codetracer_trace_writer_nim``. Both
## are resolved and compiled INSIDE cargo — out of reprobuild's reach —
## so they are NOT reprobuild library-threaded ``uses:`` consumptions
## (the SC-11 develop-mode src-threading applies only to reprobuild's
## own ``nim.c`` edges, and ``codetracer-trace-format`` is a Rust
## workspace, not a Nim-library sibling in the AVAILABLE set). This
## matches how the sibling recorders (circom, cairo, …) model the
## identical dependency: the toolchain floor for the Nim FFI that
## ``codetracer_trace_writer_nim``'s ``build.rs`` compiles at cargo
## build time (``nim`` + ``nimble`` + ``capnp`` + ``zstd``) is declared
## in ``uses:``, and cargo does the cross-crate wiring itself. The lock
## records the published source closure; explicit source inputs bind the consumed crates.
##
## **Per-test platform gating.** ``just test`` is ``cargo test``
## followed by the CLI-convention shell script — no test FILE in this
## repo carries a per-host gate. The ``tests/*.rs`` integration tests
## compile ``.sol`` fixtures via the pinned ``solc`` and drive a local
## ``anvil`` node from ``foundry`` on every host, so the single
## whole-workspace ``cargo.test`` execute edge below matches the repo's
## own ``just test`` one-for-one — there is no per-OS partition to
## model. The shell verify edge is POSIX-portable (``bash``) and is
## likewise unconditional.
##
## **Tool provisioning.** ``defaultToolProvisioning "path"`` matches the
## canonical Rust-recorder recipes: the nix dev shell puts ``cargo`` /
## ``rustc`` / ``nim`` / ``nimble`` / ``capnp`` / ``solc`` / ``anvil`` /
## ``zstd`` on ``PATH`` (and ``PKG_CONFIG_PATH`` for libzstd + openssl),
## so the weak-local PATH resolver is the right default. Without it
## ``repro build`` refuses to run with "typed tool provisioning is
## required for uses declarations".
##
## EVM: tests spawn anvil + invoke solc through Foundry.

import std/os
import repro_project_dsl
import tools/source_inputs
import repro_dsl_stdlib/foreign_env
import repro_dsl_stdlib/packages/sh
import "../codetracer-trace-format-nim/build_writer_artifacts"

when defined(linux):
  import tools/evm_zstd_development

package codetracer_evm_recorder:
  defaultToolProvisioning "path"

  uses:
    # Rust toolchain — declared by version so the tarball-direct
    # provisioning entries in repro_dsl_stdlib/packages/cargo.nim /
    # rustc.nim resolve on Windows. On Linux/macOS the nix flake
    # supplies the same versions.
    "rustc >=1.85"
    "cargo >=1.85"
    # C compiler driver — rustc links through `cc`, and build scripts
    # (cc-rs, the Nim FFI) compile C. Declaring it puts its directory on
    # the declared Cargo edge PATH. Windows links with MSVC instead.
    when defined(linux):
      "gcc"
    elif defined(macosx):
      "clang"

    # Nim toolchain — the sibling ``codetracer_trace_writer_nim`` crate's
    # build.rs compiles a Nim FFI static library at cargo build time via
    # ``nim c``; ``nimble`` resolves that FFI's nimble requirements.
    "nim >=2.2 <3.0"
    "nimble"

    # Cap'n Proto schema compiler used by the trace-format crates'
    # build.rs (``capnpc`` over the trace schema).
    "capnp"

    # libzstd headers + library, needed when linking the Nim FFI
    # static library into the cargo build (the FFI's C output
    # ``#include``s ``zstd.h`` and the CBOR+Zstd writer links libzstd).
    "zstd"
    when defined(linux):
      "evmZstdDevelopment"
    # zstd.h + libzstd for the sibling ct-print edge
    # (``build_writer_artifacts.buildCtPrint`` compiles and links against
    # them; ``zstd`` is the CLI only). The constructor cannot provision a
    # tool from inside ``build:`` and refuses a recipe that omits it. On
    # Windows it is the MinGW libzstd the GCC-built ct-print links.
    "zstd-dev"

    # pkg-config + OpenSSL — openssl-sys consults pkg-config to find
    # OpenSSL on Linux/macOS. The Windows build uses the rustls-tls
    # feature instead so neither is on the windows toolchain floor.
    when not defined(windows):
      "pkg-config"
      "openssl"

    # POSIX shell — drives the CLI-convention verification edge below,
    # the same ``bash tests/verify-cli-convention-no-silent-skip.sh``
    # step ``just test`` runs after ``cargo test``.
    "sh"
    "bash >=4"
    "dirname"
    "grep"
    "git"
    when defined(windows):
      # The owning ctPrint producer uses GCC independently of Cargo MSVC.
      # A range, so that path mode refuses an old gcc found first on PATH
      # (a Windows runner lists Free Pascal's gcc 2.95 ahead of a usable one,
      # which fails every C compile with "<header>: Invalid argument") and
      # falls through to the declared archive (WinLibs).
      "gcc >=12"

    # Language-specific compiler / runtime tools. ``solc`` compiles the
    # Solidity test fixtures the integration tests record against;
    # ``foundry`` (anvil + forge + cast) spins up the local Ethereum
    # node the integration tests drive against.
    "solc"
    "foundry"

    # The trace-format siblings, consumed as SOURCE: the cargo edges below
    # read `../codetracer-trace-format` (`traceRoot`) and the Nim FFI under
    # `../codetracer-trace-format-nim` (`nimRoot`), and the ct-print edge
    # compiles from nim-stew and nim-results, the trace-format Nim package's
    # nimble `requires` (`nimDependencyRoots` below). `uses:` is the one place
    # a dependency is declared, so these lines are what make
    # `repro lock refresh` pin them in repro.lock, and CI clones every
    # sibling from that lock: .github/sibling-repos names them, and
    # tools/prepare-ci-trace-nim-peer.py reads the trace-format-nim entry.
    "codetracer-trace-format >=0"
    "codetracer-trace-format-nim >=0"
    "nim-stew"
    "nim-results"

    # `choco pack` / `choco push` in .github/workflows/publish-chocolatey.yml.
    # Windows-guarded because Chocolatey is a Windows package manager with no
    # POSIX build, so an unguarded entry would fail to resolve on Linux/macOS.
    when defined(windows):
      "chocolatey"

  # The siblings the wdio-integration job (.github/workflows/cross-repo-tests.yml)
  # clones to run the VS Code extension's Solidity tests against this
  # recorder. No edge of this recipe reads them, so they are not `uses:`
  # entries: that would compile each one's recipe into this one and record
  # its whole dependency closure in repro.lock. `pinned:` only records the
  # commit of each checkout in repro.lock, and the job clones them at those
  # commits.
  pinned:
    "codetracer"
    "codetracer-vscode-extension"

  executable codetracerEvmRecorder:
    name: "codetracer-evm-recorder"

  devEnv:
    when not defined(windows):
      useFlakeDevShell()

    activity "default"

  build:
    # ---- Primary build edge (the `default` collection) ----------------
    #
    # Native cargo build for the recorder binary. Enrolled into the
    # conventional ``default`` collection per
    # reprobuild-specs/Build-Graph-Collections.md §"`default`"; this
    # makes ``repro build`` (no positional target) materialise this
    # edge's closure.
    #
    # NB: ``locked = false`` because codetracer-evm-recorder's
    # ``.gitignore`` excludes ``Cargo.lock`` (the repo treats itself as a
    # library by convention). Cargo regenerates the lock file on the
    # first build; cross-repo sibling revisions are pinned by the
    # repo-workspaces workspace lock rather than a committed lock file.
    # Other recorders (circom, cairo, fuel, …) DO check Cargo.lock in and
    # set ``locked = true`` to gate against accidental drift.
    #
    # Explicit inputs bind the actual sibling Cargo crates and Nim FFI
    # source/flags consumed by their build scripts. Cargo depfiles supplement
    # these declarations; they do not replace cold source closure.
    const binarySuffix = (when defined(windows): ".exe" else: "")
    const recorderBinary =
      "target/debug/codetracer-evm-recorder" & binarySuffix

    const nimRoot = "../codetracer-trace-format-nim"
    const traceRoot = "../codetracer-trace-format"
    let traceInputs = @[traceRoot / "codetracer_trace_types",
      traceRoot / "codetracer_trace_writer_nim", traceRoot / "codetracer_trace_reader",
      traceRoot / "codetracer_ctfs", traceRoot / "Cargo.toml", traceRoot / "Cargo.lock",
      nimRoot / "src", nimRoot / "include", nimRoot / "build_ffi.nims",
      nimRoot / "build_ffi_flags.nim", nimRoot / "config.nims", nimRoot / "nim.cfg",
      nimRoot / "codetracer_trace_format.nimble"]
    # Recognized-format depfiles omit runtime fixture reads. Bind every real
    # source file and register recursive provider membership observations.
    let completeTestSourceInputs = completeRegularSourceInputs(
      packageProjectRoot(currentOwningPackage()),
      @["src", "tests", "test-programs", "contracts",
        traceRoot / "codetracer_trace_types", traceRoot / "codetracer_trace_writer_nim",
        traceRoot / "codetracer_trace_reader", traceRoot / "codetracer_ctfs",
        nimRoot / "src", nimRoot / "include"])

    var recorderCompilerEnv: seq[(string, string)] = @[]
    when defined(macosx):
      # These paths are exported by the owning flake, not selected from PATH.
      let declaredCc = getEnv("EVM_DARWIN_CC")
      let declaredSdk = getEnv("EVM_DARWIN_SDKROOT")
      let declaredIconv = getEnv("EVM_DARWIN_ICONV_LIB")
      if not fileExists(declaredCc) or not dirExists(declaredSdk) or
          not dirExists(declaredIconv):
        raise newException(ValueError, "activate the owning Darwin flake toolchain")
      recorderCompilerEnv = @[("CC", declaredCc), ("SDKROOT", declaredSdk),
        ("LIBRARY_PATH", declaredIconv),
        ("CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER", declaredCc),
        ("CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER", declaredCc)]

    let recorderBuild = cargo.build(
      extraEnv = recorderCompilerEnv,
      release = false,
      actionId = "codetracer-evm-recorder.cargo-build",
      extraInputs = @[
        "Cargo.toml",
        "src"
      ] & traceInputs,
      extraOutputs = @[recorderBinary])
    discard collect("default", @[recorderBuild])

    let recorderReleaseBuild = cargo.build(
      extraEnv = recorderCompilerEnv,
      release = true,
      actionId = "codetracer-evm-recorder.cargo-build-release",
      extraInputs = @["Cargo.toml", "src"] & traceInputs,
      extraOutputs = @["target/release/codetracer-evm-recorder" & binarySuffix])
    discard collect("release", @[recorderReleaseBuild])

    # The recorder's own toolchain, recorded on every cargo-driven edge and
    # on the CLI-convention edge below. The C toolchain differs per platform.
    const recorderPlatformToolRefs =
      when defined(linux): @["gcc", "pkg-config", "openssl"]
      elif defined(macosx): @["clang", "pkg-config", "openssl"]
      else: newSeq[string]()
    const recorderToolRefs =
      @["cargo", "rustc", "nim", "nimble", "git", "capnp", "zstd"] & recorderPlatformToolRefs
    for action in [recorderBuild, recorderReleaseBuild]:
      appendRegisteredActionToolIdentityRefs(action.id, recorderToolRefs)
    when defined(linux):
      for action in [recorderBuild, recorderReleaseBuild]:
        appendRegisteredActionToolIdentityRefs(action.id,
          ["evmZstdDevelopment"])

    # Reprobuild runs every `build:` body once more while the provider
    # starts, with no request and so no project root
    # (`activeProviderProjectRoot()` is empty). Only a real invocation
    # registers this package's graph: the startup pass's registrations are
    # reset before it. The decoder's dependency directories are absolute paths
    # under the project root, and `buildCtPrint` refuses any other, so in the
    # startup pass the decoder and the test edges that need it are not
    # constructed. `providerStartupBodyActive()` says which pass this is; an
    # empty root during a real invocation is a planning fault, so it is not
    # tested for.
    if not providerStartupBodyActive():
      # The constructor names the decoder compile's C backend and zstd-dev on
      # its edge itself; this recipe only declares them in uses:.
      # ct-print imports the trace-format Nim package's nimble `requires`
      # (`stew`, `results`). They are compiled from the pinned sibling
      # checkouts named here and from nowhere else: `buildCtPrint` passes
      # `--noNimblePath` with these directories, and Reprobuild compiles Nim on
      # a scratch HOME, so the user's `~/.nimble` (which the cargo build's
      # `build.rs` populates) is never visible to this edge.
      const nimDependencyRoots = ["../nim-stew", "../nim-results"]
      var nimDependencyDirs: seq[string] = @[]
      for dependencyRoot in nimDependencyRoots:
        nimDependencyDirs.add(normalizedPath(activeProviderProjectRoot() / dependencyRoot))
      let decoderBuild = buildCtPrint(nimRoot, nimDependencyDirs = nimDependencyDirs)
      let decoderBinary = ctPrintPath(nimRoot)

      # ---- Test-binary build + run edges (the `test` collection) -------
      #
      # Two-stage shape per Repo-Requirements.md §2.8: `cargo.test(noRun =
      # true)` builds every cargo test binary into
      # `target/debug/deps/<crate>-<hash>` (the engine tracks the deps
      # directory as the build edge's effect set because the hashed
      # filename floats with input content); `cargo.test(noRun = false)`
      # then runs the binaries in one cargo invocation. The execute edge
      # depends on the build edge so the engine only re-runs tests when
      # an input changed since the last successful execution.
      #
      # Per-test execute edges fall out automatically once the
      # ct-test-runner cargo adapter lands per
      # reprobuild-specs/Test-Edges-And-Parallel-Runner.milestones.org
      # §M4 — the whole-binary edge becomes a fan-out point without
      # changing this recipe.

      let testsBuild = cargo.test(
        extraEnv = recorderCompilerEnv,
        noRun = true,
        after = @[decoderBuild],
        actionId = "codetracer-evm-recorder.cargo-test-build",
        extraInputs = @[
          "Cargo.toml",
          "src", "tests", "test-programs", "contracts", decoderBinary
        ] & traceInputs & completeTestSourceInputs,
        extraOutputs = @["target/debug/deps"])

      # The dev environment names the older compiler that one test needs.
      var testsRunEnv = recorderCompilerEnv
      let solcWithoutSourceIds = getEnv("SOLC_0_8_19")
      if solcWithoutSourceIds.len > 0:
        testsRunEnv.add(("SOLC_0_8_19", solcWithoutSourceIds))

      let testsRun = cargo.test(
        extraEnv = testsRunEnv,
        actionId = "codetracer-evm-recorder.cargo-test-run",
        after = @[testsBuild.action, decoderBuild],
        extraInputs = @[
          "Cargo.toml",
          "src", "tests", "test-programs", "contracts",
          "target/debug/deps", decoderBinary
        ] & traceInputs & completeTestSourceInputs)

      # ---- CLI-convention verification edge -----------------------------
      #
      # ``just test`` runs ``bash
      # tests/verify-cli-convention-no-silent-skip.sh`` after ``cargo
      # test``. The script asserts the recorder's ``--help`` / ``--version``
      # surface complies with ``Recorder-CLI-Conventions.md``. It is not a
      # cargo target, so it is modelled as its own ``sh.shell`` execute
      # edge rather than dropped — reproducing the repo's full ``just test``
      # set. The script builds the debug binary and inspects its ``--help``
      # text, so it is re-run every ``repro test`` pass (matching ``just
      # test``); ``after`` the cargo test-run edge preserves canonical ordering and guarantees the binary
      # exists before the script runs.
      let cliVerify = shell(
        command = "bash tests/verify-cli-convention-no-silent-skip.sh",
        actionId = "codetracer-evm-recorder.verify-cli-convention",
        after = @[testsRun.action],
        extraInputs = @[
          "tests/verify-cli-convention-no-silent-skip.sh",
          "Cargo.toml", "src"
        ] & traceInputs & completeTestSourceInputs,
        cacheable = false)

      for action in [testsBuild.action, testsRun.action, cliVerify]:
        appendRegisteredActionToolIdentityRefs(action.id, recorderToolRefs)
      when defined(linux):
        appendRegisteredActionToolIdentityRefs(testsBuild.action.id,
          ["evmZstdDevelopment"])
      appendRegisteredActionToolIdentityRefs(testsRun.action.id, ["solc", "foundry"])
      appendRegisteredActionToolIdentityRefs(cliVerify.id, ["sh", "bash", "dirname", "grep"])
      discard collect("test", @[testsRun.action, cliVerify])
