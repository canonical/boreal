{ suttonMembers }:
{ config, lib, ... }:

let
  authorizedKeys =
    users:
    let
      readKeyFile = file: lib.splitString "\n" (builtins.readFile file);
      perUser =
        user:
        # VM developer keys are added to the final OpenSSH keys, not to Boreal's keys.
        config.boreal.users.${user}.keys
        ++ lib.concatMap readKeyFile config.users.users.${user}.openssh.authorizedKeys.keyFiles;
      lines = map lib.trim (lib.concatMap perUser users);
    in
    lib.unique (builtins.filter (line: line != "" && !lib.hasPrefix "#" line) lines);

  labAdminKeys = authorizedKeys [ "pseudoc" ];
in
{
  # The VM needs the lab admin keys before Boreal adds its general developer keys.
  _module.args = { inherit labAdminKeys; };

  boreal = {
    admin.keys = labAdminKeys;
    users.sutton.keys = authorizedKeys suttonMembers;
    users.pseudoc.accounts.github = {
      name = "gh:pseudocc";
      keyHash = "sha256-mkqqirN8HTatqcqfpYv4dth6YMko8N4IJ6Zm2nNHl7A=";
    };
  };
}
