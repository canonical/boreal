{
  description = "Boreal NixOS and Temporal lab framework";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      crane,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      rust = import ./lib/rust.nix { inherit rust-overlay; };
      rustPlatformFor = pkgs: rust.platform pkgs (rust.toolchain pkgs);
      packagesFor = pkgs: rustPlatform: import ./packages { inherit pkgs crane rustPlatform; };
      borealLib = import ./lib {
        inherit
          self
          crane
          nixpkgs
          rust
          ;
      };
      borealModule =
        { pkgs, borealRustPlatform, ... }:
        {
          imports = [ ./modules ];
          _module.args.borealRustPlatform = rustPlatformFor pkgs;
          _module.args.borealPackages = packagesFor pkgs borealRustPlatform;
        };
    in
    {
      lib = borealLib;

      nixosModules = {
        default = borealModule;
        boreal = borealModule;
        vm = import ./modules/vm.nix;
      };

      templates.default = {
        path = ./templates/default;
        description = "Starter Boreal downstream lab with Temporal Rust worker and QEMU VM";
      };

      packages = forAllSystems (pkgs: packagesFor pkgs (rustPlatformFor pkgs));

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages =
            with pkgs;
            [
              nixfmt
              pkg-config
              protobuf
              temporal-cli
            ]
            ++ [ (rust.toolchain pkgs) ];
        };
      });

      checks = forAllSystems (
        pkgs:
        let
          system = pkgs.stdenv.hostPlatform.system;
          templateOutputs = nixpkgs.lib.fix (
            templateSelf:
            (import ./templates/default/flake.nix).outputs {
              self = templateSelf;
              boreal = self;
              inherit nixpkgs;
            }
          );
        in
        {
          modules = import ./tests/modules.nix {
            inherit self nixpkgs pkgs;
          };
          rust = import ./tests/rust.nix { inherit self pkgs; };
          template = builtins.seq templateOutputs.devShells.${system}.default.drvPath (
            templateOutputs.checks.${system}.lab
          );
          artifacts = import ./tests/artifacts.nix { inherit pkgs; };
          vm-tmux = import ./tests/vm-tmux.nix { inherit pkgs; };
        }
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          egress = import ./tests/egress.nix {
            inherit self pkgs;
          };
          vm = import ./tests/vm.nix {
            inherit self pkgs;
          };
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
