{
  lib,
  openssl,
  pkg-config,
  protobuf,
  rustPlatform,
  pkgs,
  crane,
  brokerSrc ? null,
}:

let
  fs = lib.fileset;
  pname = "boreal-broker";
  common = {
    version = (lib.importTOML ../broker/Cargo.toml).package.version;
    src =
      if brokerSrc != null then
        brokerSrc
      else
        fs.toSource {
          root = ../.;
          fileset =
            fs.difference
              (fs.unions [
                ../common
                ../broker
                ../templates/default/temporal/Cargo.toml
              ])
              (
                fs.unions [
                  (fs.maybeMissing ../common/target)
                  (fs.maybeMissing ../broker/target)
                ]
              );
        };
    sourceRoot = "${common.src.name}/broker";
    cargoLock.lockFile = ../broker/Cargo.lock;
    nativeBuildInputs = [
      pkg-config
      protobuf
    ];
  };
  cached = import ../lib/cargo-artifacts.nix {
    inherit
      pkgs
      crane
      rustPlatform
      pname
      common
      ;
    # Keep the broker and its sibling path dependency in the same layout.
    # Crane only copies a lockfile at the source root by default.
    dummyArgs.extraDummyScript = ''
      cp ${common.cargoLock.lockFile} "$out/broker/Cargo.lock"
    '';
  };
in
rustPlatform.buildRustPackage (
  common
  // cached.buildAttrs
  // {
    inherit pname;
    nativeCheckInputs = [ openssl ];
    checkFlags = [ "--include-ignored" ];
    passthru = { inherit (cached) cargoArtifacts; };
    meta.mainProgram = pname;
  }
)
