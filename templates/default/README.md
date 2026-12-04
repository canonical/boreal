# Boreal downstream lab starter

Starter flake consuming `github:canonical/boreal`. `boreal.lib.buildRustWorker`
and `boreal.lib.mkDevShell` automatically link `${boreal}/sdk` at
`.boreal/boreal-sdk`, so `flake.lock` is the single source of truth for the
Boreal framework revision.

Develop with the Nix package manager on Linux; the development machine does
not have to run NixOS. Use the QEMU VM for offline workflow execution or to
test deployment behavior. The starter VM targets `x86_64-linux`.

## Quick start

1. Create a new lab project (standalone repository):

   ```sh
   nix flake new my-lab -t github:canonical/boreal
   cd my-lab
   git init && git add .
   ```

   *(Or inside a Boreal checkout as an orphan worktree:
   `git worktree add --orphan -b downstreams/my-lab downstreams/my-lab`, then
   `cd downstreams/my-lab && nix flake init -t ../.. && git add .`.)*

2. Customize workflows and users:
   - Replace or add Temporal worker crates under `temporal/`.
   - Point `boreal.users.<name>.workers.<name>.package` at a worker output.
     `buildRustWorker` runs the `schema` bin and installs `schema.yaml`.
   - Declare lab users, public SSH keys, worker instances, and permissions under
     `boreal.users` in `lab.nix`.

3. Run checks and tests:

   ```sh
   nix flake check
   nix develop
   cargo test --manifest-path temporal/Cargo.toml --workspace --locked
   ```

   *(When testing against local unpushed commits on Boreal's `main` branch, pass
   `--override-input boreal ../.. --no-write-lock-file` to `nix` commands so
   local `file://` paths are not written into `flake.lock`.)*

4. Run workflows locally in the QEMU VM:
   - Add your public SSH key to `boreal.vm.devAuthorizedKeys` in `flake.nix` and
     run `nix run .#vm.tmux`. For offline use, build while connected, keep the
     output link, and launch directly:

     ```sh
     nix build .#vm.tmux --out-link result-vm
     NIX_DISK_IMAGE="$PWD/lab-vm.qcow2" ./result-vm/bin/run-lab-vm-tmux
     ```

   - Use `vm-ssh` in the tmux `shell` window after the VM boots:

     ```sh
     vm-ssh alice run example --input-json '{"message":"hello"}'
     vm-ssh admin services
     vm-ssh admin poweroff  # After the workflow finishes.
     ```

     Use `nix run .#vm` if you just want the stock QEMU launcher without tmux.

5. Deploy and stage updates:
   - Add `./hosts/<hostname>.nix` (importing `hardware-configuration.nix`,
     setting `networking.hostName = "<hostname>";`, and configuring
     `boreal.admin` and `boreal.updater.enable = true;`) and wire
     `nixosConfigurations.<hostname>` in `flake.nix` using `boreal.lib.mkHost`.
   - Clone this repository at `/etc/nixos` on the host tracking your reviewed
     `https://` branch. Commit a remote-resolved `flake.lock` (via
     `nix flake lock` or `nix flake update boreal`), push to the remote branch,
     and run `ssh admin@<host> "updater update"` followed by
     `ssh admin@<host> "updater schedule"`.

## Choosing a Rust toolchain

By default, the development shell and Rust worker builds use the same stable
`latest` toolchain with `rust-analyzer` from Boreal's pinned rust-overlay input.
`latest` is relative to that pinned overlay revision; it does not change until
the pin changes. Review `flake.lock` changes when updating Boreal or its
rust-overlay input.

To select an explicit version for both the shell and worker, add a
`rust-toolchain.toml` at the lab flake root:

```toml
[toolchain]
channel = "1.92.0"
profile = "default"
components = ["rust-analyzer"]
```

Add this file to Git so the flake can access it. The version is an example;
choose one compatible with the lab's locked dependencies.

In the starter's `flake.nix`, define `toolchain` in the `outputs` let block and
use it in both outputs (keeping the other outputs unchanged):

```nix
toolchain = pkgs: (boreal.lib.rustBin pkgs).fromRustupToolchainFile ./rust-toolchain.toml;
```

```nix
devShells = forAllSystems (pkgs: {
  default = boreal.lib.mkDevShell pkgs {
    rustToolchain = toolchain pkgs;
  };
});

packages = forAllSystems (pkgs: {
  example-worker = boreal.lib.buildRustWorker pkgs {
    pname = "example-worker";
    src = ./temporal;
    cargoLock.lockFile = ./temporal/Cargo.lock;
    outputs = [ "out" "example" "schema" ];
    rustToolchain = toolchain pkgs;
  };
  # Retain any other packages, including the VM output, from the starter.
});
```

`buildRustVault` accepts the same `rustToolchain` override. Either build helper
also accepts `rustPlatform`; for example, `rustPlatform = pkgs.rustPlatform`
opts out of Boreal's overlay-backed build platform. If both are supplied, the
platform takes precedence for the build, so choose a matching shell toolchain.

**Security note:** Provision user secrets under `~/.config/boreal/secrets`
(`0700` directory, `0600` files) via `boreal-shell` (`secrets set <name>`).
Never place secrets in Git, the Nix store, command-line arguments, or Temporal
history.
