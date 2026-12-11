{
  description = "rust-docs-mcp - Rust documentation MCP server";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    crane.url = "github:ipetkov/crane";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-analyzer-src.follows = "";
    };
  };

  outputs = inputs @ {
    self,
    flake-parts,
    ...
  }:
    flake-parts.lib.mkFlake {inherit inputs;} {
      systems = ["x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin"];

      perSystem = {
        system,
        inputs',
        pkgs,
        ...
      }: let
        # Read channel and components from rust-toolchain.toml (stable, no nightly pin).
        toolchainConfig = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
        rustToolchain = inputs'.fenix.packages.${toolchainConfig.channel}.withComponents (
          ["cargo" "rustc" "rust-std"] ++ (toolchainConfig.components or [])
        );

        craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;

        crateInfo = craneLib.crateNameFromCargoToml {
          cargoToml = ./Cargo.toml;
        };

        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            (craneLib.filterCargoSources path type)
            || (pkgs.lib.hasInfix "/tests/fixtures" path)
            || (baseNameOf path == "install.sh")
            || (pkgs.lib.hasSuffix "/.github" path)
            || (pkgs.lib.hasInfix "/.github/workflows" path);
        };

        # Nightly toolchain used only by check-time local rustdoc integration tests;
        # the package itself builds on the stable toolchain from rust-toolchain.toml.
        nightlyCheckToolchain = inputs'.fenix.packages.latest.withComponents [
          "cargo"
          "rustc"
          "rust-std"
        ];

        rustupCheckShim = pkgs.writeShellScriptBin "rustup" ''
          if [ "''${1:-}" = "toolchain" ] && [ "''${2:-}" = "list" ]; then
            echo "nightly"
            exit 0
          fi
          if [ "''${1:-}" = "run" ] && [ "''${2:-}" = "nightly" ]; then
            shift 2
            prog="$1"
            shift
            PATH="${nightlyCheckToolchain}/bin:$PATH" exec "${nightlyCheckToolchain}/bin/$prog" "$@"
          fi
          exit 1
        '';

        commonArgs = {
          inherit (crateInfo) pname version;
          inherit src;
          strictDeps = true;
          nativeBuildInputs = [pkgs.cmake];
          nativeCheckInputs = [
            pkgs.cacert
            pkgs.curl
            pkgs.git
            pkgs.jq
            pkgs.python3
            rustupCheckShim
          ];
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        };

        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        rust-docs-mcp = craneLib.buildPackage (commonArgs
          // {
            inherit cargoArtifacts;
          });
      in {
        packages = {
          inherit rust-docs-mcp;
          default = rust-docs-mcp;
        };

        devShells.default = craneLib.devShell {
          checks = self.checks.${system};
          packages = with pkgs; [
            rustToolchain
            rust-analyzer
            cargo-deny
            shellcheck
          ];
        };

        checks = {
          inherit rust-docs-mcp;

          rust-docs-mcp-clippy = craneLib.cargoClippy (commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            });

          rust-docs-mcp-fmt = craneLib.cargoFmt {
            inherit src;
          };

          rust-docs-mcp-nextest = craneLib.cargoNextest (commonArgs
            // {
              inherit cargoArtifacts;
              partitions = 1;
              partitionType = "count";
              cargoNextestExtraArgs = "--no-fail-fast";
            });
        };
      };
    };
}
