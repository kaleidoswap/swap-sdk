# Not checked by CI: run `nix build` after changing this file or flake.lock.
# Releases use the wasm-pack version pinned in CI, not the one in this shell.
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs = {
        nixpkgs.follows = "nixpkgs";
      };
    };
    crane = {
      url = "github:ipetkov/crane";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay, crane }:
    flake-utils.lib.eachDefaultSystem
      (system:
        let
          overlays = [ (import rust-overlay) ];
          pkgs = import nixpkgs {
            inherit system overlays;
          };
          inherit (pkgs) lib;

          rustToolchain = pkgs.pkgsBuildHost.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

          # When filtering sources, we want to allow assets other than .rs files
          src = lib.cleanSourceWith {
            src = ./.; # The original, unfiltered source
            filter = path: type:
              (lib.hasSuffix "\.toml" path) ||
              (lib.hasSuffix "\.md" path) ||
              (lib.hasInfix "/test" path) ||
              (lib.hasInfix "/tests/" path) ||

              # Default filter from crane (allow .rs files)
              (craneLib.filterCargoSources path type)
            ;
          };

          # The build scripts of these dev-dependencies download binaries, which
          # the sandbox does not allow; the dev shell provides them instead.
          skipDownloads = {
            BITCOIND_SKIP_DOWNLOAD = true;
            ELEMENTSD_SKIP_DOWNLOAD = true;
          };

          commonArgs = skipDownloads // {
            inherit src;
            # Name and version come from Cargo.toml, so releases need no edit here.
            inherit (craneLib.crateNameFromCargoToml { cargoToml = ./Cargo.toml; }) pname version;
            strictDeps = true;
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          
          bin = craneLib.buildPackage (commonArgs // {
            inherit cargoArtifacts;
            # Only unit testing, integration testing has more requirements. The
            # skipped test queries public servers, which the sandbox blocks.
            cargoTestExtraArgs = "--lib -- --skip network::esplora::tests::test_esplora_default_clients";
          });

        in
        {
          packages = {
            inherit bin;
            default = bin;
          };

          devShells.default = pkgs.mkShell (skipDownloads // {
            inputsFrom = [ bin ];

            packages = with pkgs; [
              # Additional development tools
              cargo-watch
              cargo-edit

              # WASM / TypeScript package (`make wasm-pack-build`)
              wasm-pack
              binaryen
              nodejs
            ];

            # secp256k1-sys and ring compile C to wasm, which the default
            # compiler wrapper does not support.
            CC_wasm32_unknown_unknown = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
            AR_wasm32_unknown_unknown = "${pkgs.llvmPackages.bintools-unwrapped}/bin/llvm-ar";

            # Environment variables for development
            RUST_LOG = "debug";

            BITCOIND_EXEC = "${pkgs.bitcoind}/bin/bitcoind";
            ELEMENTSD_EXEC = "${pkgs.elementsd}/bin/elementsd";
          });
        }
      );
}
