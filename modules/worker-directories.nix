{ lib }:

let
  name = key: "boreal-worker-${key}";
in
{
  inherit name;

  serviceConfig =
    key:
    { state, runtime }:
    lib.optionalAttrs state {
      StateDirectory = name key;
      StateDirectoryMode = "0700";
    }
    // lib.optionalAttrs runtime {
      RuntimeDirectory = name key;
      RuntimeDirectoryMode = "0700";
    };
}
