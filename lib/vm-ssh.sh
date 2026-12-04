if [[ ! ${1-} =~ ^[a-z][a-z0-9_-]*$ ]]; then
  printf 'Usage: vm-ssh USER [COMMAND [ARG ...]]\n' >&2
  exit 2
fi

user=$1
shift
options=(-p "$ssh_port" -l "$user" -o HostName=127.0.0.1 -o ProxyCommand=none)
if (( $# == 0 )); then
  exec "$ssh_client" "${options[@]}" -t 127.0.0.1
fi

# OpenSSH joins command arguments with spaces. Build one shlex-compatible
# command so the restricted guest shell sees the original argument boundaries.
args=()
for arg in "$@"; do
  args+=("'${arg//\'/\'\\\'\'}'")
done
exec "$ssh_client" "${options[@]}" -T 127.0.0.1 "${args[*]}"
