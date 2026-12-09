{ lib, rustPlatform }:

let
  fs = lib.fileset;
  src = fs.toSource {
    root = ../.;
    fileset =
      fs.difference
        (fs.unions [
          ../common
          ../egress
          ../templates/default/temporal/Cargo.toml
        ])
        (
          fs.unions [
            (fs.maybeMissing ../common/target)
            (fs.maybeMissing ../egress/target)
          ]
        );
  };
in
rustPlatform.buildRustPackage {
  pname = "boreal-egress";
  version = (lib.importTOML ../egress/Cargo.toml).workspace.package.version;
  inherit src;
  sourceRoot = "${src.name}/egress";
  cargoLock.lockFile = ../egress/Cargo.lock;
  meta.mainProgram = "boreal-egress";
}
