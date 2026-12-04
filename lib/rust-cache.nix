{
  pkgs,
  crane,
  rustPlatform,
  pname,
  args,
  common,
  linkSdk,
  borealSdkSrc,
}:

let
  craneLib = (crane.mkLib pkgs).overrideScope (
    final: _: {
      # Boreal already uses remarshal for schema checks. Do not bootstrap a
      # second Rust toolchain just to serialize the stub manifests.
      writeTOML = final.writeTOMLViaRemarshal;
    }
  );
  # Use nixpkgs' Cargo hooks for both stages so vendoring, target flags, and
  # the selected Rust platform match. Crane handles stubbing and artifact reuse.
  cacheInputs = common.nativeBuildInputs ++ [ pkgs.zstd ];
  compileArgs = builtins.intersectAttrs {
    auditable = null;
    buildFeatures = null;
    buildInputs = null;
    buildNoDefaultFeatures = null;
    buildType = null;
    env = null;
    RUSTFLAGS = null;
  } args;
  cargoBuildFlags = common.cargoBuildFlags ++ [ "--locked" ];
  normalizeVendorTimes = ''
    # nixpkgs copies the vendor directory during unpack. Preserve the store
    # timestamp so Cargo build scripts do not see fresh input files on reuse.
    find "$NIX_BUILD_TOP/$(stripHash "$cargoDeps")" -exec touch -h -d @1 {} +
  '';
  cargoArtifacts =
    assert pkgs.lib.assertMsg (
      (args.patches or [ ]) == [ ] && (args.cargoPatches or [ ]) == [ ]
    ) "cacheDependencies requires an unpatched Cargo workspace";
    assert pkgs.lib.assertMsg (
      (args.cargoDeps or null) == null && (args.cargoVendorDir or null) == null
    ) "cacheDependencies requires vendoring through cargoLock";
    rustPlatform.buildRustPackage (
      common
      // compileArgs
      // {
        inherit cargoBuildFlags;
        pname = "${pname}-deps";
        src = craneLib.mkDummySrc { inherit (common) src; };
        postUnpack = linkSdk (craneLib.mkDummySrc { src = borealSdkSrc; });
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
    postPatch = normalizeVendorTimes + (args.postPatch or "");
  };
}
