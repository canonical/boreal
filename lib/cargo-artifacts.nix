{
  pkgs,
  crane,
  rustPlatform,
  pname,
  common,
  compileArgs ? { },
  dummyArgs ? { },
  dummyPostUnpack ? (_: ""),
}:

let
  craneLib = (crane.mkLib pkgs).overrideScope (
    final: _: {
      # Reuse remarshal instead of bootstrapping a second Rust toolchain.
      writeTOML = final.writeTOMLViaRemarshal;
    }
  );
  # Use nixpkgs' Cargo hooks in both stages so vendoring and target flags match.
  cacheInputs = common.nativeBuildInputs ++ [ pkgs.zstd ];
  cargoBuildFlags = (common.cargoBuildFlags or [ ]) ++ [ "--locked" ];
  normalizeVendorTimes = ''
    # nixpkgs copies the vendor directory during unpack. Preserve the store
    # timestamp so Cargo build scripts do not see fresh input files on reuse.
    find "$NIX_BUILD_TOP/$(stripHash "$cargoDeps")" -exec touch -h -d @1 {} +
  '';
  cargoArtifacts = rustPlatform.buildRustPackage (
    common
    // compileArgs
    // {
      inherit cargoBuildFlags;
      pname = "${pname}-deps";
      src = craneLib.mkDummySrc ({ inherit (common) src; } // dummyArgs);
      postUnpack = dummyPostUnpack craneLib.mkDummySrc;
      postPatch = normalizeVendorTimes;
      nativeBuildInputs = cacheInputs ++ [ craneLib.installCargoArtifactsHook ];
      doCheck = false;
      dontFixup = true;
      dontCargoInstall = true;
      installPhase = ''
        prepareAndInstallCargoArtifactsDir
      '';
    }
  );
in
{
  inherit cargoArtifacts;
  buildAttrs = {
    inherit cargoArtifacts cargoBuildFlags;
    nativeBuildInputs = cacheInputs ++ [ craneLib.inheritCargoArtifactsHook ];
    postPatch = normalizeVendorTimes;
  };
}
