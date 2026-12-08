{ suttonMembers }:
{ self, pkgs, ... }:

let
  packages = self.packages.${pkgs.stdenv.hostPlatform.system};
in
{
  boreal.users.sutton = {
    permissions = {
      read = suttonMembers;
      write = suttonMembers;
    };

    workers = {
      image-download = {
        package = packages.image-download.image-download;
        executionNamespaces = suttonMembers;
        stateDirectory.enable = true;
      };
      image-flash = {
        package = packages.image-flash.image-flash;
        executionNamespaces = suttonMembers;
      };
    };

    vault = {
      package = packages.cachy-vault.cachy-vault;
      egress = [ "oem-share.canonical.com" ];
      grants.image-download = [
        "cachy-list-builds"
        "cachy-download-build"
        "cachy-list-images"
        "cachy-download-image"
      ];
    };
  };
}
