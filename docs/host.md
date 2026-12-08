# Downstream host and lab configuration

## Delegate a worker without transferring run ownership

Use `executionNamespaces` to list the other accounts a worker may serve. An
SSH launch still requires the worker's `permissions.write`; `run worker/user`
starts the execution in the SSH caller's namespace. The returned run belongs
to the caller, not the worker owner. No run history is moved on upgrade.
When upgrading an existing lab, add `executionNamespaces` to each worker that
already accepts delegated launches. A `write` grant alone no longer starts a
run in the worker owner's namespace.

Use `childWorkflows` on the **source** worker for explicit child routes. Keys
are `worker/user` selectors and values are lists of exported **Temporal type
names**, not shell aliases. For example, alongside the worker packages:

```nix
{
  boreal.users.sutton.workers = {
    image-download = {
      executionNamespaces = [ "pseudoc" ];
      permissions.write = [ "pseudoc" ];
    };
    image-deploy.executionNamespaces = [ "pseudoc" ];
    checkbox-run.executionNamespaces = [ "pseudoc" ];
  };
  boreal.users.pseudoc.workers.sanity-test.childWorkflows = {
    "image-deploy/sutton" = [ "image-deploy" ];
    "checkbox-run/sutton" = [ "checkbox-run" ];
  };
}
```

The parent uses ordinary Temporal child workflow options with the explicit
task queues `sutton-image-deploy`, `sutton-checkbox-run`, and
`pseudoc-bughamster-report`. The children stay in the parent's namespace.
Calling another worker in the same owner's home namespace does not need a
child grant; the worker's vault grants still apply. A child grant is a
capability of the source worker, not a way to inherit the run owner's
permissions or vault access. Review which callers can start an orchestrator.

Use an SDK build that supports `BOREAL_EXECUTION_NAMESPACES` for workers and
vaults that serve additional namespaces. Drain before removing a route or
changing how existing workflow code chooses a task queue.

## Configure a lab

A downstream flake (bootstrapped with `nix flake new my-lab -t github:canonical/boreal`
or maintained on a `downstreams/<name>` orphan branch) takes `boreal` as an
input, defines a shared `lab.nix` for both its disposable test VM and
bare-metal hosts, and wires host-specific settings separately. Both
`boreal.lib.buildRustWorker` and `boreal.lib.mkDevShell` automatically link
`${boreal}/sdk` at `.boreal/boreal-sdk` from the revision locked in
`flake.lock`, so downstream Rust crates only pin `boreal` in `flake.nix` /
`flake.lock`:

```nix
# lab.nix
{ self, pkgs, ... }:
let
  packages = self.packages.${pkgs.stdenv.hostPlatform.system};
in
{
  boreal = {
    enable = true;

    users = {
      alice = {
        keys = [ ]; # Add Alice's public SSH key.
        permissions = { read = true; write = false; };
        workers = {
          greet = {
            package = packages.lab-worker.greet;
            schedule = {
              enable = true;
              package = packages.lab-worker.greet-schedule;
            };
            permissions.write = [ "bob" ];
          };
          count = {
            package = packages.lab-worker.count;
            permissions.read = [ "bob" ];
          };
        };
      };
      bob = {
        keys = [ ]; # Add Bob's public SSH key.
        editMode = "vi"; # Optional: "emacs" (default), "vi", or "helix" (~/.borealrc).
        workers = {
          greet.package = packages.lab-worker.greet;
          count.package = packages.lab-worker.count;
        };
      };
    };
  };
}
```

In the downstream `flake.nix`, combine `lab.nix` with hardware/network modules,
restricted `boreal.admin`, and bounded `boreal.updater` using
`boreal.lib.mkHost`, and validate the policy in CI with
`boreal.lib.mkLabCheck`:

```nix
# flake.nix (excerpt)
inputs = {
  nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  boreal = {
    url = "github:canonical/boreal";
    inputs.nixpkgs.follows = "nixpkgs";
  };
};

# Inside outputs:
nixosConfigurations.lab-metal-01 = boreal.lib.mkHost {
  system = "x86_64-linux";
  specialArgs = { inherit self; };
  modules = [
    ./lab.nix
    ./hosts/lab-metal-01.nix
    {
      boreal.admin = {
        enable = true;
        keys = [ "ssh-ed25519 AAAAC3Nza..." ];
      };
      boreal.updater.enable = true;
    }
  ];
};
```

For a fleet with remote replicas, use [central and peripheral hosts](remote-workers.md)
and validate the evaluated host set with `boreal.lib.mkFleetCheck`.

For user `<user>` and worker `<worker>`, Boreal isolates PostgreSQL and
`services.temporal` inside `/run/netns/boreal-internal` and configures
`boreal-worker-<user>-<worker>.service` inside
`/run/netns/boreal-worker-<user>-<worker>` with `TEMPORAL_ADDRESS`
(`boreal.temporalAddress`, default `127.0.0.1:7233`),
and `TEMPORAL_NAMESPACE=<user>`. Both worker and schedule executables receive
`<worker>` as their first argument. Use `boreal_sdk::worker::task_queue(worker)`
to derive `<user>-<worker>` from the Temporal namespace and deployed worker
name. Do not mix differently registered worker packages on the same queue.

For worker-local files, set `boreal.users.<user>.workers.<worker>.stateDirectory.enable`
for persistent state or `runtimeDirectory.enable` on the same worker for
temporary files. Both default to off. Systemd creates `0700` directories named
`boreal-worker-<user>-<worker>` and exports their paths as `STATE_DIRECTORY`
and `RUNTIME_DIRECTORY`, respectively. Runtime files are removed when the
service stops. Each central or peripheral replica has its own directories;
they do not share files and these options do not apply to schedule units.
Artifact-enabled workers reuse the runtime directory if it is enabled.

Central workers and vaults can opt into [hostname-based egress](egress.md)
without getting a direct network route.

Build the worker crate with `boreal.lib.buildRustWorker` and list every bin as
an output, plus `schema`:

```nix
outputs = [ "out" "greet" "greet-schedule" "count" "schema" ];
```

`out` is only the Cargo install prefix. Each other name except `schema` is a
bin moved to `$<name>/bin/<name>`. The `schema` bin is a build-time
intermediate: `postInstall` runs it and installs `schema.yaml` as the `schema`
output. The module writes those directories to `/etc/boreal/schemas.yaml`.

To register Temporal schedules, set `schedule.enable = true` and
`schedule.package` to the schedule output. The module starts
`boreal-schedule-<user>-<worker>.service`, a oneshot in that worker's network
namespace. The binary should call `boreal_sdk::client::connect()`, upsert schedules
with the stock Temporal client, and exit. Schedules are rows in Temporal, not a
timer: the server starts the workflows, and the worker unit executes them.

## Pin SSH keys from GitHub and Launchpad

On the central host, `boreal.users.<user>.keys` adds manual public keys to the
keys from every entry in `boreal.users.<user>.accounts`. Entry names are local
labels: use as many GitHub or Launchpad accounts as you need.

```nix
boreal.users.pseudoc = {
  keys = [ ]; # Optional extra OpenSSH public keys.
  accounts = {
    personal = {
      name = "gh:pseudocc";
      keyHash = "sha256-...";
    };
    packages = {
      name = "lp:pseudoc";
      keyHash = "sha256-...";
    };
  };
};
```

Replace the placeholders with the `hash` from each command. Review **all** the
public keys in the reported `storePath` before trusting the hash:

```sh
nix store prefetch-file --json https://github.com/pseudocc.keys
nix store prefetch-file --json https://launchpad.net/~pseudoc/+sshkeys
```

Nix pins the exact response bytes, including comments and newlines. SSH never
fetches keys at login. If a provider changes its key list, the existing
generation keeps its keys; a fresh fetch must match the pinned hash. To rotate
or revoke access, review the new list, update the hash or remove the account,
and activate the new configuration. These options do not change `admin` keys
or add SSH logins on peripheral hosts.

## User secrets and restricted administration

Lab users connect over SSH into `boreal-shell` and manage their own secrets
without exposing secret contents on command lines or in Temporal history:

```sh
ssh alice@lab-metal-01 "secrets set api_token" < ./api_token
ssh alice@lab-metal-01
```

By contract, the downstream lab repository is cloned at `/etc/nixos` (owned by
`root`, tracking an `https://` upstream branch, with committed `flake.lock`
free of local `file://` or `path` overrides) and defines
`nixosConfigurations.<networking.hostName>`. Administrators operate allowlisted
services and two-step updates (`updater update` to hard-reset `/etc/nixos` to
upstream and prebuild the generation, then `updater schedule` to switch in the
background once no pipeline is running) through the restricted `admin` SSH
interface:

```sh
ssh admin@lab-metal-01 services
ssh admin@lab-metal-01 "updater update"
ssh admin@lab-metal-01 "updater schedule"
ssh admin@lab-metal-01 "updater status"
```

See [the updater documentation](../updater/README.md) for drain and recovery
semantics.

## Build and label a generation without activating it

Both SSH shells show the deployed **downstream** revision, not the revision of
the Boreal framework input. Use the updater for production updates. To build
without activating, run `boreal-build` from the root of a downstream Git
checkout with a committed `HEAD` and a tracked, resolved `flake.lock`:

```sh
nix run github:canonical/boreal#boreal-build -- . lab-metal-01
# From the starter lab, build the configured VM instead:
nix run github:canonical/boreal#boreal-build -- . vm vm
```

The second argument is a key under `nixosConfigurations`; the third argument
selects the VM output instead of the host system. The command creates a
`result` link and does not activate the generation.

The label uses an exact version tag such as `v1.2.3`, including annotated tags.
If more than one matches, it uses the first in lexical order. Without a tag it
shows the seven-character commit hash. If tracked files have staged or unstaged
changes, it shows `<hash>+`, even if `HEAD` is tagged. Git flake builds do not
include untracked files.

Plain flake builds can use revision metadata when the downstream passes
`specialArgs = { inherit self; };`, but do not see Git tags and may lose the
revision when the effective lock changes. Append `--override-input boreal FLAKE`
to the `boreal-build` arguments to use a local framework override without
changing the downstream label or rewriting the lockfile. Sources without
revision metadata show `unknown`.
