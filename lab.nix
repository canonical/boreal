let
  suttonMembers = [ "pseudoc" ];
in
{
  imports = [
    (import ./keys.nix { inherit suttonMembers; })
    (import ./workers.nix { inherit suttonMembers; })
  ];

  boreal.enable = true;
}
