{ vm, chopstick }:

let
  guest =
    (vm.extendModules {
      modules = [
        ({ lib, ... }: {
          users.users.pseudoc.openssh.authorizedKeys.keyFiles = lib.mkForce [
            (builtins.toFile "fixture-lab-admin.pub" "lab-admin-key\n")
          ];
          boreal.vm.adminKeys = [ "vm-admin-key" ];
          boreal.vm.devAuthorizedKeys = [ "vm-developer-key" ];
        })
      ];
    }).config;
  ssh = guest.services.openssh.settings;
  root = guest.users.users.root;
  keys = user: guest.users.users.${user}.openssh.authorizedKeys.keys;
in
assert ssh.PermitRootLogin == "yes";
assert ssh.AuthenticationMethods == "publickey";
assert !ssh.PasswordAuthentication && !ssh.KbdInteractiveAuthentication;
assert root.initialPassword == null && root.hashedPassword == "!";
assert
  keys "root" == [
    "lab-admin-key"
    "vm-admin-key"
  ];
assert builtins.elem "vm-developer-key" (keys "admin");
assert builtins.elem "vm-developer-key" (keys "pseudoc");
assert (builtins.head guest.virtualisation.forwardPorts).host.address == "127.0.0.1";
assert chopstick.config.services.openssh.settings.PermitRootLogin == "no";
assert chopstick.config.users.users.root.openssh.authorizedKeys.keys == [ ];
true
