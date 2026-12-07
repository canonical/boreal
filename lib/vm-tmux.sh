set -euo pipefail

socket="boreal-vm-$ssh_port"
session=lab
target="=$session"
tmux=("$tmux_bin" -L "$socket")

disk=${NIX_DISK_IMAGE:-$disk_default}
if [[ -n $disk ]]; then
  disk=$("$coreutils/realpath" -m -- "$disk")
fi

# A port has at most one Boreal session. Do not silently attach to a different
# lab or disk just because it forwards SSH to the same port.
launch_id=$(printf '%s\0' "$vm_runner" "$disk" "$PWD" "$@" | "$coreutils/sha256sum")
launch_id=${launch_id%% *}
cwd=${PWD//#/##} # tmux expands formats in -c.
vm_args=(-c "$cwd" -e "NIX_DISK_IMAGE=$disk" "$coreutils/env" -- "$vm_runner" "$@")

if ! "${tmux[@]}" has-session -t "$target" 2>/dev/null; then
  host_shell=${SHELL:-$bash_bin}
  if [[ $host_shell != /* || ! -f $host_shell || ! -x $host_shell ]]; then
    host_shell=$bash_bin
  fi
  shell_args=(-c "$cwd" -e "BOREAL_VM_LAUNCH_ID=$launch_id"
    "$coreutils/env" -- "SHELL=$host_shell" "PATH=$vm_ssh_bin:$PATH" "$host_shell" -i)

  # tmux treats a trailing semicolon in an argument as a command separator.
  if ! "${tmux[@]}" -f /dev/null new-session -d -s "$session" -n shell "${shell_args[@]/%;/\\;}" \; \
    set-option -g remain-on-exit failed \; \
    set-option -w -t "$target:shell" remain-on-exit off \; \
    new-window -d -t "$target:" -n vm "${vm_args[@]/%;/\\;}"; then
    # Another launcher may have created the session in the meantime.
    "${tmux[@]}" has-session -t "$target"
  fi
fi

if [[ $("${tmux[@]}" show-environment -t "$target" BOREAL_VM_LAUNCH_ID) != "BOREAL_VM_LAUNCH_ID=$launch_id" ]]; then
  printf 'A different VM session already uses SSH port %s. Close it or select another boreal.vm.sshPort.\n' "$ssh_port" >&2
  exit 1
fi

if [[ -t 0 && -t 1 ]]; then
  # This is a separate tmux server, even if launched from an existing client.
  unset TMUX
  exec "${tmux[@]}" attach-session -t "$target"
fi
printf 'VM session is detached. Attach with: %q -L %q attach-session -t %q\n' "$tmux_bin" "$socket" "$target"
