{
  pkgs,
  vm,
  sshPort,
  diskImage,
}:

let
  inherit (pkgs.lib) escapeShellArg getExe;

  vmSsh = pkgs.writeShellScriptBin "vm-ssh" ''
    ssh_client=${escapeShellArg (getExe pkgs.openssh)}
    ssh_port=${toString sshPort}
    ${builtins.readFile ./vm-ssh.sh}
  '';

  shellRc = pkgs.writeText "boreal-vm-bashrc" ''
    if [[ -r ~/.bashrc ]]; then
      source ~/.bashrc
    fi
    export PATH=${escapeShellArg "${vmSsh}/bin"}:"$PATH"
  '';
in
pkgs.writeShellScriptBin "${vm.meta.mainProgram}-tmux" ''
  tmux_bin=${escapeShellArg (getExe pkgs.tmux)}
  bash_bin=${escapeShellArg (getExe pkgs.bashInteractive)}
  coreutils=${escapeShellArg "${pkgs.coreutils}/bin"}
  vm_runner=${escapeShellArg (getExe vm)}
  shell_rc=${escapeShellArg (toString shellRc)}
  disk_default=${escapeShellArg (toString diskImage)}
  ssh_port=${toString sshPort}
  ${builtins.readFile ./vm-tmux.sh}
''
