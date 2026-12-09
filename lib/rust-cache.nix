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

  cached =
    assert pkgs.lib.assertMsg (unsupportedReason == null) "cacheDependencies ${unsupportedReason}";
    import ./cargo-artifacts.nix {
      inherit
        pkgs
        crane
        rustPlatform
        pname
        common
        ;
      compileArgs = builtins.intersectAttrs {
        auditable = null;
        buildFeatures = null;
        buildInputs = null;
        buildNoDefaultFeatures = null;
        buildType = null;
        env = null;
        RUSTFLAGS = null;
      } args;
      dummyPostUnpack =
        mkDummySrc:
        linkSdk (mkDummySrc {
          src = borealSdkSrc;
        });
    };
in
{
  inherit unsupportedReason;
  inherit (cached) cargoArtifacts buildAttrs;
}
