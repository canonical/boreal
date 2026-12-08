# Central vault activities

Each opted-in user has one activity-only `<user>-vault` queue on central. The
vault polls that queue in its owner's namespace and in the additional
namespaces served by its granted workers.
Ordinary replicas still share their original queues. Workflows schedule named
operations on the vault and receive only non-secret results. Neither the
broker nor Temporal reads credentials. There is deliberately no get-secret
operation.

The deployer grants operations by worker name. The gate checks the authenticated
worker binding, destination, operation and delivered workflow-task token before
forwarding a vault schedule. Eager delivery to the scheduling worker is disabled.
The vault gate accepts only activity worker RPCs, and cannot be enrolled remotely
or launched as a workflow. An allowed worker (including a compromised replica)
can invoke its allowed operations with arbitrary inputs: handlers must validate
inputs, fix the credential and destination server-side, sanitize failures, and
make side effects safe to retry. Grants belong to worker identities, not to
individual exported workflows or the SSH caller that launched an execution.

The vault package alone enables `boreal-sdk/read-secrets` in deployed Boreal
builds. Cargo features are additive, so packages are checked and built separately.
This is a build check, not filesystem isolation. On central, ordinary workers
and schedules belonging to a vault-enabled user run under separate systemd
identities with homes hidden. The vault runs as the owner in its own network
namespace, reading their existing SSH-managed secret store. It has no default
external network access. Set `boreal.users.<owner>.vault.egress` to opt into
[hostname-based egress](egress.md) for the vault, independently of its workers.

The vault participates in the existing central updater shutdown. Deploy an
authorized workflow change using normal Temporal replay/versioning rules; do not
change the activity routing of an already-recorded workflow command.
Queues ending in `-vault` are reserved even when disabled. On an existing
cluster, enable the vault only on a fresh namespace or one where that queue
has never been used: pending tasks submitted before the reservation cannot
retroactively be authorized by the broker.

## Configure a vault

Build the vault as its own Cargo package with
`boreal-sdk = { workspace = true, features = [ "read-secrets" ] }`. Use a
regular worker binary that registers activities only, for example by calling
`boreal_sdk::worker::run("vault", |queue| Ok(WorkerOptions::new(queue).register_activities(Vault).build()))`.
Read user-managed values with `boreal_sdk::secret::SecretBytes::read` only
inside vault activities. Use `expose_bytes()` or `expose_str()` to borrow the
value without copying. The guard wipes its own buffer on drop, not any copies
made by callers or subprocesses. The older `secret::read` and `secret::read_bytes`
functions return unguarded values and are deprecated.
No schema binary is needed because the shell cannot launch the vault directly.

If the vault invokes tools at runtime, set `runtimeInputs` on `buildRustVault`,
for example `runtimeInputs = [ pkgs.rclone ];`. The helper wraps the executable
with `PATH` set to those packages' `bin` directories; it does not inherit the
caller's `PATH`. Runtime inputs belong to the executable's closure, not the
compiled Cargo dependency cache. Leave the list empty (the default) to install
the executable without a wrapper.

```nix
let
  vault = boreal.lib.buildRustVault pkgs {
    pname = "lab-vault";
    src = ./temporal;
    cargoLock.lockFile = ./temporal/Cargo.lock;
  };
in {
  boreal.users.alice.vault = {
    package = vault.lab-vault;
    grants.greet = [ "verify-demo-token" ];
  };
}
```

`grants.greet` allows `alice-greet` (central replica and enrolled peripherals)
to schedule exactly `verify-demo-token`. Share the activity definition with the
workflow package, not its implementation. Use Temporal's standard activity
options builder and derive the credential owner from the deployed task queue,
not the run namespace, process configuration, or workflow input:

```rust,ignore
let queue = boreal_sdk::worker::vault_task_queue_for(ctx.task_queue(), "greet")
    .map_err(ApplicationFailure::new)?;
let options = ActivityOptions::with_schedule_to_close_timeout(Duration::from_secs(10))
    .task_queue(queue)
    .do_not_eagerly_execute(true)
    .build();
```

Keep the total activity timeout bounded so an unavailable vault does not stall
the workflow indefinitely.

## Stage a secret for a subprocess

Boreal defaults to a `0700` runtime directory and a `0700` state directory for
each vault. Both are named `boreal-worker-<user>-vault` under their respective
systemd base directories. For a tool such as `rclone` that needs a config file,
pass the directory exported as `RUNTIME_DIRECTORY` to `SecretBytes::stage_file`.
Use `STATE_DIRECTORY` for files that must survive a restart, not for staged
secrets. Neither is shared with the ordinary worker.

```rust,ignore
let config = SecretBytes::read("oem-rclone-config")?.stage_file(runtime_dir)?;
// Pass config.path() to rclone --config. Keep config alive until rclone exits.
```

`StagedSecretFile` owns a `0600` copy, not the Boreal store file. Wait for the
subprocess to exit before dropping the guard, including on Activity cancellation.
Drop attempts to remove the staging directory and any sidecars. It is not secure
erasure and cannot run after a kill; systemd removes the runtime directory when
the service stops. Edits to the staged config are not written back to the vault.
