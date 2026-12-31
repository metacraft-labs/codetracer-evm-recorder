{
  description = "CodeTracer EVM Recorder development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # The organisation's tool pins. The dev shell, the hook factory and CI
    # run the Reprobuild that pins/reprobuild.json names; this lock records
    # which revision of the pins, so `nix flake update metacraft-github-actions`
    # is what moves it (tools/repro_hook_factory.py must then have a reviewed
    # entry for the new revision).
    metacraft-github-actions.url = "github:metacraft-labs/metacraft-github-actions/dev";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      metacraft-github-actions,
    }:
    let
      # The pin's flakeRef carries its rev and narHash, so it is locked.
      reprobuild = builtins.getFlake metacraft-github-actions.pins.reprobuild.flakeRef;
    in
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
        # Darwin's direnv Makefile requires external Go linking. Its pinned
        # static build disables CGO, so enable it only for this Darwin package.
        ciDirenv =
          if pkgs.stdenv.isDarwin then
            pkgs.direnv.overrideAttrs (old: {
              env = (old.env or { }) // {
                CGO_ENABLED = 1;
              };
            })
          else
            pkgs.direnv;
        # A test needs a compiler from before 0.8.20, whose combined-json has no
        # source ids. Upstream has no arm64 binaries of that age, so those come
        # from the two builds that Foundry's own compiler manager (svm) installs.
        solcWithoutSourceIds =
          let
            version = "0.8.19";
            builds = {
              x86_64-linux = {
                url = "https://binaries.soliditylang.org/linux-amd64/solc-linux-amd64-v0.8.19+commit.7dd6d404";
                sha256 = "7a5c1d3dc9a8eba62bb2ec37192c9178ae5fe8a54a56e5573fd3c9c17cd9eb48";
              };
              aarch64-linux = {
                url = "https://raw.githubusercontent.com/nikitastupin/solc/2287d4326237172acf91ce42fd7ec18a67b7f512/linux/aarch64/solc-v0.8.19";
                sha256 = "e5c06bf72eda1a50fd7f91eb3d717f0a4bd9b0c01257c3e7ca905fc073aca5f1";
              };
              x86_64-darwin = {
                url = "https://binaries.soliditylang.org/macosx-amd64/solc-macosx-amd64-v0.8.19+commit.7dd6d404";
                sha256 = "38c8523ab67e0b3e21c48189d6bfb99ad6879b9ce02e0d802ec8be598bb2622d";
              };
              aarch64-darwin = {
                url = "https://raw.githubusercontent.com/alloy-rs/solc-builds/e4b80d33bc4d015b2fc3583e217fbf248b2014e1/macosx/aarch64/solc-v0.8.19";
                sha256 = "49e1ae5534cd0e5d47a7c0fb8febe645bb02c1c2d509263342afbb042a0df7ae";
              };
            };
          in
          pkgs.stdenv.mkDerivation {
            pname = "solc-without-source-ids";
            inherit version;
            src = pkgs.fetchurl (builds.${system} // { name = "solc-${version}"; });
            dontUnpack = true;
            dontStrip = true;
            nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.autoPatchelfHook ];
            buildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.stdenv.cc.cc.lib ];
            installPhase = ''
              runHook preInstall
              install -Dm755 "$src" "$out/bin/solc"
              runHook postInstall
            '';
            doInstallCheck = true;
            installCheckPhase = ''
              "$out/bin/solc" --version | grep -F "${version}"
            '';
          };
      in
      {
        packages.solc-without-source-ids = solcWithoutSourceIds;
        packages.ci-checkout-git = pkgs.git;
        packages.ci-provision-git = pkgs.writeShellScriptBin "git" ''
          exec ${pkgs.python3}/bin/python3 -B -I ${./nix/ci-provision-git.py} \
            ${pkgs.git}/bin/git "$@"
        '';

        apps.prepare-ci-checkout = {
          type = "app";
          program = toString (
            pkgs.writeShellScript "prepare-ci-checkout" ''
              exec ${pkgs.python3}/bin/python3 -I ${./nix/ci-declared-checkout.py} \
                ${pkgs.git}/bin/git ${pkgs.git}/share/git-core/templates "$@"
            ''
          );
        };

        apps.prepare-ci-trace-nim-peer = {
          type = "app";
          program = toString (
            pkgs.writeShellScript "prepare-ci-trace-nim-peer" ''
              exec ${pkgs.python3}/bin/python3 -I ${./tools/prepare-ci-trace-nim-peer.py} \
                ${pkgs.nix}/bin/nix "$@"
            ''
          );
        };

        devShells.default = pkgs.mkShell (
          {
            REPROBUILD_REPRO = "${reprobuild.packages.${system}.default}/bin/repro";
            REPROBUILD_NATIVE_PACKAGE = "${reprobuild.packages.${system}.default}";
            REPROBUILD_NATIVE_SOURCE = "${reprobuild.outPath}";

            EVM_CI_GIT = "${pkgs.git}/bin/git";
            EVM_CI_DIRENV = "${ciDirenv}/bin/direnv";
            EVM_CI_PYTHON = "${pkgs.python3}/bin/python3";

            # The older compiler of tests/test_multi_source_review.rs.
            SOLC_0_8_19 = "${solcWithoutSourceIds}/bin/solc";

            # `repro.nim` declares `zstd-dev` (zstd.h and libzstd for the
            # ct-print decoder edge). With `--tool-provisioning=path`, which
            # the macOS legs use, reprobuild realizes that package only from
            # the prefix `ZSTD_DEV_PREFIX` names. The prefix must hold both
            # `include/zstd.h` and `lib/libzstd`, and nixpkgs splits them
            # across zstd's `dev` and `out` outputs, so the shell exports a
            # joined prefix. Nix provisioning does not consult it.
            ZSTD_DEV_PREFIX = "${pkgs.symlinkJoin {
              name = "zstd-dev-prefix";
              paths = [
                pkgs.zstd.dev
                pkgs.zstd.out
              ];
            }}";
            packages =
              with pkgs;
              [
                # Solidity/EVM tools
                # Expected versions: solc 0.8.28+, foundry 1.1.0+ (forge, cast, anvil)
                solc
                foundry

                # Rust build dependencies
                rustc
                cargo
                rustfmt
                clippy
                capnproto
                pkg-config
                openssl

                # Required by libcodetracer_trace_writer (Nim FFI static lib).
                # Without it, link fails with `ld: cannot find -lzstd`.
                zstd

                # Nim toolchain for codetracer_trace_writer_nim's
                # build.rs (compiles the Nim FFI sources to a static
                # library at cargo build time).
                nim
                nimble
                # `git` from nixpkgs, ahead of the host's. On macOS the host's
                # `/usr/bin/git` is an xcode-select trampoline that runs
                # `$DEVELOPER_DIR/usr/bin/xcrun`; in this shell DEVELOPER_DIR is the
                # nixpkgs apple-sdk, whose xcrun (xcbuild) prints "warning: unhandled
                # Platform key FamilyDisplayName" on every call. nimble reads git's
                # stderr together with its stdout, so with that git `nimble install` would
                # reject `git rev-parse HEAD` as "not a valid sha1 hash value".
                git
                # The original decoder recipe activates its owning shell.
                ciDirenv

                # Just for the `just lint` / `just test` entry points.
                just

                # Complete selected CLI package required by the existing hook installer.
                reprobuild.packages.${system}.default

                # Native portable hook SDK; rules remain tracked in the owning repo.
                prek
                uv
                python3
                editorconfig-checker
                nixfmt
                nodePackages.prettier
                opentofu
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
                pkgs.apple-sdk
                pkgs.libiconv
              ];

            # `cargo <subcommand>` looks for `cargo-<subcommand>` in
            # `$CARGO_HOME/bin` BEFORE it searches PATH. On any machine with
            # rustup — including the self-hosted macOS runner — that directory
            # holds rustup's proxies, so `cargo fmt` and `cargo clippy` run
            # rustup's `cargo-fmt` / `cargo-clippy` instead of the rustfmt and
            # clippy above, and fail with "'cargo-fmt' is not installed for the
            # toolchain".
            #
            # The shell therefore gets its own CARGO_HOME with an empty `bin/`,
            # so subcommand lookup falls through to PATH. `registry/` and `git/`
            # are symlinks to the real CARGO_HOME, and so are its config and
            # credentials when present: the download cache is shared, and only
            # the proxy directory is left behind.
            shellHook = ''
              _ct_hook_root="$(${pkgs.git}/bin/git rev-parse --show-toplevel 2>/dev/null || true)"
              if [ -n "$_ct_hook_root" ] && [ "$PWD" = "$_ct_hook_root" ] \
                && [ -f "$_ct_hook_root/flake.nix" ] \
                && [ "$(${pkgs.coreutils}/bin/sha256sum "$_ct_hook_root/flake.nix" | ${pkgs.coreutils}/bin/cut -d' ' -f1)" = "${builtins.hashFile "sha256" ./flake.nix}" ]; then
                _ct_matching_repro="''${REPROBUILD_REPRO:-$(command -v repro)}"
                # `nix develop --command` runs this file as a script and an
                # interactive `nix develop` sources it, so `return` is wrong in
                # the first case (it is an error and execution continues).
                # `exit` fails the declared entrypoint in both: the command is
                # never run, and an interactive entry is refused rather than
                # left half-initialized.
                if ! ${pkgs.python3}/bin/python3 tools/install-canonical-hooks.py --repro "$_ct_matching_repro" --bootstrap-managed \
                  || ! ${pkgs.python3}/bin/python3 tools/install-canonical-hooks.py --repro "$_ct_matching_repro"; then
                  echo "codetracer-evm-recorder: hook installer failed; refusing to enter the dev shell" >&2
                  exit 1
                fi
                unset _ct_matching_repro
              fi
              unset _ct_hook_root
              _ct_real_cargo_home="''${CARGO_HOME:-$HOME/.cargo}"
              _ct_cargo_home="''${XDG_CACHE_HOME:-$HOME/.cache}/codetracer-evm-recorder/cargo-home"
              if [ "$_ct_real_cargo_home" != "$_ct_cargo_home" ]; then
                mkdir -p "$_ct_cargo_home" \
                  "$_ct_real_cargo_home/registry" "$_ct_real_cargo_home/git"
                # Re-pointed on every entry, so a changed CARGO_HOME is followed
                # rather than left sharing the previous one's cache. Only a link
                # is ever replaced; a real file placed here is left alone.
                for _ct_entry in registry git config.toml credentials.toml; do
                  if [ -e "$_ct_real_cargo_home/$_ct_entry" ] &&
                    { [ -L "$_ct_cargo_home/$_ct_entry" ] ||
                      [ ! -e "$_ct_cargo_home/$_ct_entry" ]; }; then
                    ln -sfn "$_ct_real_cargo_home/$_ct_entry" "$_ct_cargo_home/$_ct_entry"
                  fi
                done
                export CARGO_HOME="$_ct_cargo_home"
              fi
              unset _ct_real_cargo_home _ct_cargo_home _ct_entry
              echo "CodeTracer EVM Recorder dev shell"
              echo "solc: $(solc --version | tail -1)"
              echo "forge: $(forge --version)"
              echo "anvil: $(anvil --version)"
            '';
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.isDarwin {
            # Bind Rust build scripts and linking to this shell's declared SDK.
            EVM_DARWIN_CC = "${pkgs.stdenv.cc}/bin/clang";
            EVM_DARWIN_SDKROOT = pkgs.apple-sdk.sdkroot;
            EVM_DARWIN_ICONV_LIB = "${pkgs.lib.getLib pkgs.libiconv}/lib";
            CC = "${pkgs.stdenv.cc}/bin/clang";
            SDKROOT = pkgs.apple-sdk.sdkroot;
            LIBRARY_PATH = "${pkgs.lib.getLib pkgs.libiconv}/lib";
            CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER = "${pkgs.stdenv.cc}/bin/clang";
            CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER = "${pkgs.stdenv.cc}/bin/clang";
          }
        );
      }
    );
}
