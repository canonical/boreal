{ lib }:

let
  keyFile = builtins.toFile "test-authorized-keys" ''
    # Test fixture, not real SSH keys.
    inline-key

      file-key
  '';
  check =
    keys: keyFiles: expected:
    let
      lab = import ../keys.nix { suttonMembers = [ "pseudoc" ]; } {
        inherit lib;
        config.boreal.users.pseudoc = { inherit keys; };
        config.users.users.pseudoc.openssh.authorizedKeys = {
          keys = keys ++ [ "vm-developer-only" ];
          inherit keyFiles;
        };
      };
    in
    lab.boreal.admin.keys == expected && lab.boreal.users.sutton.keys == expected;
in
assert check [ ] [ ] [ ];
assert check [ ] [ keyFile ] [ "inline-key" "file-key" ];
assert check [ "inline-key" ] [ keyFile keyFile ] [ "inline-key" "file-key" ];
true
