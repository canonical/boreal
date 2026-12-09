{ self, pkgs }:

let
  rustBin = self.lib.rustBin pkgs;
  defaultToolchain = rustBin.stable.latest.default.override { extensions = [ "rust-analyzer" ]; };
  customToolchain = rustBin.stable.latest.minimal;
  fixture = {
    pname = "rust-test-worker";
    src = ./vm-worker;
    cargoLock.lockFile = ./vm-worker/Cargo.lock;
  };
  shell = args: self.lib.mkDevShell pkgs args;
  worker = args: self.lib.buildRustWorker pkgs (fixture // args);
  vault = args: self.lib.buildRustVault pkgs (fixture // args);
  countInput =
    input: drv:
    builtins.length (
      builtins.filter (candidate: toString candidate == toString input) drv.nativeBuildInputs
    );
  # makeRustPlatform receives the same toolchain for both rustc and cargo.
  usesToolchain = toolchain: drv: countInput toolchain drv == 2;
  usesNixpkgsPlatform =
    drv:
    countInput pkgs.cargo drv == 1
    && countInput pkgs.rustc drv == 1
    && countInput customToolchain drv == 0;
  custom = {
    rustToolchain = customToolchain;
  };
  platformOverride = custom // {
    rustPlatform = pkgs.rustPlatform;
  };
  cached = worker { };
  uncached = worker { cacheDependencies = false; };
  changedSource = worker {
    # Removing a declared Rust target's source changes the final build input,
    # but Crane generates the same stub from the manifest in both cases.
    src = toString (
      pkgs.lib.cleanSourceWith {
        src = fixture.src;
        filter = path: _: path != toString ./vm-worker/src/lib.rs;
      }
    );
  };
  changedFeatures = worker {
    buildFeatures = [ "boreal-sdk/read-secrets" ];
  };
  wrappedVault = vault { runtimeInputs = [ pkgs.hello ]; };
  system = pkgs.stdenv.hostPlatform.system;
  broker = self.packages.${system}.boreal-broker;
  changedBroker = broker.override {
    brokerSrc = pkgs.lib.cleanSourceWith {
      inherit (broker) src;
      inherit (broker.src) name;
      filter = path: _: baseNameOf path != "ledger.rs";
    };
  };
  frameworkPackages = with self.packages.${system}; [
    boreal-admin
    boreal-broker
    boreal-egress
    boreal-shell
    boreal-updater
  ];
  host =
    overrides:
    self.lib.mkHost {
      inherit system;
      modules = [
        {
          boot.isContainer = true;
          networking.hostName = "boreal-rust-check";
          system.stateVersion = "26.05";
        }
        overrides
      ];
    };
in
assert toString defaultToolchain != toString customToolchain;
assert countInput defaultToolchain self.devShells.${system}.default == 1;
assert builtins.all (usesToolchain defaultToolchain) frameworkPackages;
assert countInput defaultToolchain (shell { }) == 1;
assert usesToolchain defaultToolchain (worker { });
assert usesToolchain defaultToolchain (vault { });
assert countInput customToolchain (shell custom) == 1;
assert countInput defaultToolchain (shell custom) == 0;
assert usesToolchain customToolchain (worker custom);
assert usesToolchain customToolchain (vault custom);
assert usesNixpkgsPlatform (worker platformOverride);
assert usesNixpkgsPlatform (vault platformOverride);
assert !(uncached ? cargoArtifacts);
assert (vault { } ? cargoArtifacts);
assert wrappedVault.drvPath != (vault { }).drvPath;
assert wrappedVault.cargoArtifacts.drvPath == (vault { }).cargoArtifacts.drvPath;
assert !(builtins.tryEval (worker { runtimeInputs = [ pkgs.hello ]; }).drvPath).success;
assert cached.drvPath == (worker { cacheDependencies = true; }).drvPath;
assert cached.drvPath != changedSource.drvPath;
assert cached.cargoArtifacts.drvPath == changedSource.cargoArtifacts.drvPath;
assert cached.cargoArtifacts.drvPath != changedFeatures.cargoArtifacts.drvPath;
assert builtins.all
  (
    args:
    let
      automatic = worker args;
      disabled = worker (args // { cacheDependencies = false; });
      required = worker (args // { cacheDependencies = true; });
    in
    !(automatic ? cargoArtifacts)
    && automatic.drvPath == disabled.drvPath
    && !(builtins.tryEval required.drvPath).success
  )
  [
    { patches = [ ./vm-worker/Cargo.toml ]; }
    { cargoVendorDir = "vendor"; }
    { postPatch = "true"; }
    {
      src = ../sdk/catalog;
      version = "0.1.0";
    }
  ];
assert usesToolchain defaultToolchain cached.cargoArtifacts;
assert usesNixpkgsPlatform (worker platformOverride).cargoArtifacts;
assert usesToolchain defaultToolchain broker.cargoArtifacts;
assert broker.drvPath != changedBroker.drvPath;
assert broker.cargoArtifacts.drvPath == changedBroker.cargoArtifacts.drvPath;
assert (host { }).config.boreal.brokerPackage.drvPath == broker.drvPath;
assert
  (host { }).config.boreal.shellPackage.drvPath == self.packages.${system}.boreal-shell.drvPath;
assert
  (host { boreal.shellPackage = pkgs.hello; }).config.boreal.shellPackage.drvPath
  == pkgs.hello.drvPath;
pkgs.runCommand "boreal-rust-check" { } ''
  touch "$out"
''
