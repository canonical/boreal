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
  srcPath = toString args.src;
  unsupportedReason =
    if (args.patches or [ ]) != [ ] || (args.cargoPatches or [ ]) != [ ] then
      "requires an unpatched Cargo workspace"
    else if
      (args.cargoDeps or null) != null
      || (args.cargoVendorDir or null) != null
      || (args.cargoDepsHook or "") != ""
    then
      "requires vendoring through cargoLock"
    else if
      (args.cargoRoot or null) != null
      || (args.sourceRoot or null) != null
      || (args.srcs or [ ]) != [ ]
      || (args.dontCargoSetupPostUnpack or false) != false
      || builtins.any (name: (args.${name} or "") != "") [
        "setSourceRoot"
        "unpackPhase"
        "preUnpack"
        "postUnpack"
        "patchPhase"
        "prePatch"
        "postPatch"
      ]
    then
      "requires the standard source layout and unpack and patch hooks"
    # Do not realize a generated source just to decide whether to cache it.
    else if
      builtins.any (entry: entry ? outputs || entry ? allOutputs) (
        builtins.attrValues (builtins.getContext srcPath)
      )
    then
      "requires a source tree available at evaluation time"
    else if
      !(builtins.pathExists (srcPath + "/Cargo.toml")) || !(builtins.pathExists (srcPath + "/Cargo.lock"))
    then
      "requires Cargo.toml and Cargo.lock at the root of src"
    else
      null;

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
    assert pkgs.lib.assertMsg (unsupportedReason == null) "cacheDependencies ${unsupportedReason}";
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
  inherit cargoArtifacts unsupportedReason;
  buildAttrs = {
    inherit cargoArtifacts cargoBuildFlags;
    nativeBuildInputs = cacheInputs ++ [ craneLib.inheritCargoArtifactsHook ];
    postPatch = normalizeVendorTimes;
  };
}
