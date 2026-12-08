# Worker egress

Central workers and vaults have no direct network route. Opt a service into
outbound access with an exact hostname allowlist:

```nix
boreal.users.alice.workers.build.egress = [
  "github.com"
  "http://builds.lab.example"
  "ssh://git.lab.example:2222"
];
```

Set `boreal.users.<owner>.vault.egress` instead when the vault performs the
network operation. Grant access to the service that actually connects, not to
the workflow submitter. An empty list does not create a proxy listener.

| Rule | Default port | Client request |
| --- | --- | --- |
| `github.com` or `https://github.com` | 443 | HTTP `CONNECT` |
| `http://builds.lab.example` | 80 | Plain HTTP forward proxy |
| `ssh://git.lab.example` | 22 | HTTP `CONNECT` via an SSH proxy command |

Use fully qualified DNS names. With a scheme, you can specify a different
port. Rules do not match IP literals, subdomains, or redirects to other names.
Allow any redirect or artifact hosts you actually need as separate entries.
HTTP clients that honor the standard proxy environment need no additional
setup. For OpenSSH, include an OpenBSD `nc` in the worker's runtime and use:

```sh
ssh -o 'ProxyCommand=nc -X connect -x 127.0.0.1:18080 %h %p' -p 2222 git@git.lab.example
```

SSH host-key verification and HTTPS certificate verification still happen in
the client. Plain HTTP is unencrypted and does not support upgrades or
trailers. The gateway checks destination names and ports; it does not verify
what protocol a client speaks inside a tunnel or what data it sends to an
approved service.

## Boundary

The standalone `boreal-egress` service binds a loopback listener in each
opted-in service's network namespace before dropping setup privileges. Each
listener is bound to a single policy shared by processes in that namespace,
including the worker's schedule service if present. The gateway resolves
approved names in the host namespace and dials the checked address. It does
not change worker routes, NAT, or the Temporal broker. The gateway refuses local,
loopback, link-local, multicast, and other non-routable special addresses;
approved private-network endpoints can be reached when the host can route to
them. The gateway does not prevent access to other hosts on the network if
they are explicitly allowed, or detect forwarding performed by an approved
service. A proxy failure does not grant direct access. On a worker with both
central and peripheral placements, the rules apply only to the central
replica. A peripheral-only worker cannot set rules. A privileged operator
can check startup failures with `journalctl -u boreal-egress`.

The [disposable VM check](../tests/egress.nix) exercises the gateway without
real lab endpoints: `nix build --no-link .#checks.x86_64-linux.egress`.
