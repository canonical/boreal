{ pkgs }:

let
  vm = pkgs.writeShellScriptBin "run-fixture-vm" ''
    printf '%s\0' "$NIX_DISK_IMAGE" "$PWD" "$@" > "$fixture/vm-args"
    echo ready
    read -r line && [[ $line == poweroff ]]
  '';
  openssh = pkgs.writeShellScriptBin "ssh" ''
    printf '%s\0' "$@" > "$fixture/ssh-args"
    if [[ $* == *'--input-json'* ]]; then
      cat > "$fixture/stdin"
    fi
  '';
  launcher = import ../lib/vm-tmux.nix {
    pkgs = pkgs // {
      inherit openssh;
    };
    inherit vm;
    sshPort = 2233;
    diskImage = "./default.qcow2";
  };
in
pkgs.runCommand "boreal-vm-tmux-check"
  {
    nativeBuildInputs = [
      pkgs.python3
      pkgs.tmux
    ];
  }
  ''
    python3 ${./vm-tmux.py} ${pkgs.lib.getExe launcher} ${pkgs.lib.getExe pkgs.zsh}
    touch "$out"
  ''
