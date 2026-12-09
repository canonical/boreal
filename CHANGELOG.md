# Changelog

## v0.2.0

- Nix reuses compiled Cargo dependencies when rebuilding the Boreal broker
  after a Rust source change. Worker and vault dependency caching is unchanged.
  See [how to keep the dependency output locally](docs/flake-reference.md#cache-compiled-rust-dependencies).

After updating a downstream's Boreal flake pin, enter `nix develop` to relink
the SDK and refresh the SDK entries in the downstream's Cargo lockfile. For
the starter layout, run:

```sh
cargo update --manifest-path temporal/Cargo.toml -p boreal-sdk -p boreal-schema
```

Review and commit the updated lockfiles. The framework version bump does not
change the downstream lab's own version.
