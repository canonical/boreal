# Boreal flake reference

Downstreams consume the framework flake as `boreal` and pin it in their own
`flake.lock`. Boreal's framework flake tracks `nixos-26.05`; its `flake.lock`
selects the nixpkgs revision. Update pins deliberately rather than resolving
moving branches during deployment.

## Template and modules

| Output | Purpose |
| --- | --- |
| `templates.default` | Starter lab flake with an example worker and a QEMU VM. |
| `nixosModules.default` (alias `nixosModules.boreal`) | Lab service module, including `boreal.enable`, `boreal.users`, `boreal.admin`, and `boreal.updater`. |
| `nixosModules.vm` | Disposable QEMU guest settings under `boreal.vm`. |

## Library helpers

| Helper | Purpose |
| --- | --- |
| `mkHost { system, modules, specialArgs ? {} }` | Build a NixOS configuration with the default Boreal module. |
| `mkVm { system ? "x86_64-linux", modules, specialArgs ? {} }` | Build a QEMU guest configuration for offline execution and deployment checks. |
| `mkLabCheck { pkgs, modules, specialArgs ? {} }` | Validate NixOS assertions and generated policy and schema catalogs in `nix flake check`. |
| `mkFleetCheck { pkgs, hosts }` | Validate that evaluated hosts agree on worker placement and have exactly one central host. |
| `rustBin pkgs` | Access the pinned rust-overlay `rust-bin` toolchains for the supplied package set. |
| `mkDevShell pkgs { ... }` | Create the Rust development shell and link the pinned SDK at `.boreal/boreal-sdk`. |
| `buildRustWorker pkgs { ... }` | Build Temporal worker binaries and schema outputs using the pinned SDK. |
| `buildRustVault pkgs { ... }` | Build a separate, activity-only [vault worker package](vault.md#configure-a-vault). |

`mkVm` exposes the stock QEMU launcher as `config.system.build.vm` and the
optional tmux launcher as `config.system.build.vmTmux`. See the [VM guide](vm.md#launch-with-tmux)
for the `nix run .#vm.tmux` package wiring.

### Rust toolchains

`mkDevShell`, `buildRustWorker`, and `buildRustVault` default to the same
rust-overlay stable `latest` toolchain with `rust-analyzer`. Here `latest` is
selected by the pinned rust-overlay revision, not resolved anew on each build.
Review changes to the Boreal and rust-overlay inputs in the downstream
`flake.lock` when updating pins.

Boreal's own Rust packages and the default NixOS service packages also use
this overlay-backed toolchain. Explicit NixOS package options remain available
for downstream overrides.

Each helper accepts `rustToolchain` to override that default. The build helpers
also accept `rustPlatform`; supplying it takes precedence over `rustToolchain`
for the build. Set `rustPlatform = pkgs.rustPlatform` to opt out of the default
overlay-backed build platform and use the caller's nixpkgs platform instead.
Keep the shell toolchain aligned with the build platform when overriding it.
See the [starter guide](../templates/default/README.md#choosing-a-rust-toolchain)
for a shared toolchain-file example.

### Cache compiled Rust dependencies

`buildRustWorker` and `buildRustVault` cache compiled Cargo dependencies by
default for unpatched source trees available at evaluation time, with
`Cargo.toml` and `Cargo.lock` at the root, standard unpack and patch hooks, and
vendoring through `cargoLock`. The first build compiles dependencies into a
separate Nix output. On a Rust-only edit the final build reuses that output,
compiles the real sources, and runs the same tests, feature checks, and
installation hooks. Lockfile, feature, and toolchain changes can invalidate
the cache.

Unsupported layouts keep the uncached build by default. Set
`cacheDependencies = false;` to opt out or `cacheDependencies = true;` to
require caching and get an error if the layout isn't supported. Keep local
path dependencies inside `src` (apart from the Boreal SDK) and don't rewrite
manifests or vendor files in build hooks when caching is enabled. The cache
does not precompile test-only dependencies. To inspect or prebuild it, use
the package's `cargoArtifacts` attribute (for example,
`nix build .#example-worker.cargoArtifacts --no-link`).

The framework's `boreal-broker` likewise reuses its compiled dependencies across
Rust source edits. Its dependency output is `.#boreal-broker.cargoArtifacts`.
The flake package and the default NixOS broker service use the same build. No
remote cache is required. To prebuild the broker's dependency output and keep
it in the local Nix store across garbage collection, leave this result link in
place:

```sh
nix build .#boreal-broker.cargoArtifacts --out-link result-broker-deps
```

For a worker, use its own `cargoArtifacts` attribute and a separate result link.

For examples, see [host configuration](host.md), [VM configuration](vm.md),
[workflow artifacts](artifacts.md), and the [Boreal SDK](../sdk/README.md).

## Packages

`packages.<system>` exposes `boreal-broker`, `boreal-egress`, `boreal-shell`,
`boreal-admin`, `boreal-build`, and `boreal-updater` on `x86_64-linux` and
`aarch64-linux`.
