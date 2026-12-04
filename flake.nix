{
  description = "Beijing Boreal lab and image worker packages";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    boreal = {
      url = "github:canonical/boreal";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    lanzaboote = {
      url = "github:nix-community/lanzaboote/v1.2.0";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      boreal,
      lanzaboote,
      nixpkgs,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      devShells = forAllSystems (pkgs: {
        default = boreal.lib.mkDevShell pkgs {
          extraPackages = [
            pkgs.openssl
            pkgs.rclone
          ];
        };
      });

      packages = forAllSystems (
        pkgs:
        {
          cachy-vault = boreal.lib.buildRustVault pkgs {
            pname = "cachy-vault";
            src = ./temporal;
            cargoLock.lockFile = ./temporal/Cargo.lock;
            buildInputs = [ pkgs.rclone ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postInstall = ''
              # Boreal moves the launcher from out/bin to the executable output.
              vault_out="$(printenv cachy-vault)"
              mkdir -p "$vault_out/libexec"
              mv "$out/bin/cachy-vault" "$vault_out/libexec/cachy-vault"
              makeWrapper "$vault_out/libexec/cachy-vault" "$out/bin/cachy-vault" \
                --set PATH ${nixpkgs.lib.escapeShellArg (nixpkgs.lib.makeBinPath [ pkgs.rclone ])}
            '';
          };
        }
        // nixpkgs.lib.genAttrs [ "image-download" "image-flash" ] (
          pname:
          boreal.lib.buildRustWorker pkgs (
            {
              inherit pname;
              src = ./temporal;
              cargoLock.lockFile = ./temporal/Cargo.lock;
              outputs = [
                "out"
                pname
                "schema"
              ];
            }
            # Keep the existing deployment pin usable until the framework change is published.
            // nixpkgs.lib.optionalAttrs (pname == "image-download" && boreal.inputs ? crane) {
              cacheDependencies = true;
            }
          )
        )
        // nixpkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
          vm = self.nixosConfigurations.vm.config.system.build.vm;
        }
      );

      nixosConfigurations = {
        chopstick = boreal.lib.mkHost {
          system = "x86_64-linux";
          specialArgs = { inherit self; };
          modules = [
            lanzaboote.nixosModules.lanzaboote
            ./lab.nix
            ./hosts/chopstick.nix
          ];
        };

        vm = boreal.lib.mkVm {
          system = "x86_64-linux";
          specialArgs = { inherit self; };
          modules = [
            ./lab.nix
            {
              boreal.role = "central";
              boreal.vm = {
                systemName = "beijing";
                hostName = "beijing-vm";
                diskImage = "./beijing-vm.qcow2";
              };
            }
          ];
        };

      };

      checks = forAllSystems (pkgs: {
        lab =
          assert import ./tests/authorized-keys.nix { inherit (pkgs) lib; };
          boreal.lib.mkLabCheck {
            inherit pkgs;
            specialArgs = { inherit self; };
            modules = [ ./lab.nix ];
          };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
