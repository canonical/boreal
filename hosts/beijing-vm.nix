{
  config,
  lib,
  labAdminKeys,
  ...
}:

{
  boreal.role = "central";
  boreal.vm = {
    systemName = "beijing";
    hostName = "beijing-vm";
    diskImage = "./beijing-vm.qcow2";
  };

  users.users.root.openssh.authorizedKeys.keys = lib.unique (
    labAdminKeys ++ config.boreal.vm.adminKeys
  );

  services.openssh.settings = {
    # Override the framework's mkForce (priority 50) on this debug VM only.
    PermitRootLogin = lib.mkOverride 40 "yes";
    AuthenticationMethods = "publickey";
    PasswordAuthentication = false;
    KbdInteractiveAuthentication = false;
  };
}
