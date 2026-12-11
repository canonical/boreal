# Artifact store

`artifact-store` stores typed records in a worker-local SQLite database. Use a
file for persistent records or a private in-memory database for temporary
records. The crate has no Temporal dependency. Use it from an Activity, not
from workflow code: database operations block and can depend on external state.

## Use it in a worker

Add `artifact-store = { path = "../artifact-store" }` to the worker's dependencies.
Enable `stateDirectory.enable` on the worker and open the database under
`STATE_DIRECTORY` at runtime. The parent must be an existing private directory.
The file target resolves its parent (including systemd's state-directory
symlink) but SQLite refuses a symlink at the database file itself. Each worker
replica has its own files; this is not a shared artifact service.

```rust
use std::{num::NonZeroU32, path::Path};

use artifact_store::{Artifact, ArtifactKey, Error, Retention, Store, sqlite::{self, backends}};
use serde::{Deserialize, Serialize};

struct Build(ArtifactKey);

impl Build {
    fn new(release: &str, id: &str) -> Result<Self, Error> {
        ArtifactKey::new(format!("{release}/{id}")).map(Self)
    }
}

impl AsRef<ArtifactKey> for Build {
    fn as_ref(&self) -> &ArtifactKey {
        &self.0
    }
}

#[derive(Serialize, Deserialize)]
struct NightlyBuild {
    source: String,
}

impl Artifact for NightlyBuild {
    const SCHEMA_VERSION: u32 = 1;
}

fn record_build(state_dir: &Path) -> Result<Option<NightlyBuild>, Error> {
    let file = backends::File::new(state_dir.join("artifacts.sqlite3"))?;
    let store = Store::new(sqlite::Backend::open(file)?);
    let key = Build::new("oem-26.04b", "20261112-1558")?;
    let record = NightlyBuild { source: "example:builds/20261112-1558".into() };

    store.insert(&key, &record, true)?;
    store.get::<NightlyBuild>(&key)
}

fn cleanup(store: &Store<sqlite::Backend>) -> Result<u64, Error> {
    let keep = NonZeroU32::new(30).unwrap();
    Ok(store.prune(Retention::MaxCount(keep))?.removed)
}
```

Pass `false` to `insert` for ordinary retention. Use `store.set_hold(&key,
false)` to release an existing hold, or `store.set_hold(&key, true)` to add one.

For temporary records, `Store::new(sqlite::Backend::open(backends::Memory)?)`
uses the same API. Each open creates an independent database, and its records
disappear when the backend is dropped, including records marked `keep_forever`.

## Storage contract

- **One keyspace per database.** The key is the full identity. Its spelling is
  exact, and an ID prefix is not a retention bucket. The Rust type only selects
  how to encode or decode a record. Incompatible record versions are errors, not
  missing records, and v1 does not migrate or replace records in place.
- **Immutable records.** While a key exists, retrying an insert with the same
  version and encoded payload returns `AlreadyPresent` without changing the
  hold or insertion order.
  A different payload or version at the same key returns `Conflict`. For
  retriable inserts, use deterministic serialization (e.g. `BTreeMap` rather
  than `HashMap` for map fields).
- **Explicit retention.** `MaxCount(n)` prunes to the newest `n` unheld records
  plus every held record, across the entire database. “Newest” means first
  successful insertion order, not an ID or timestamp. `Forever` is a no-op.
  Nothing runs cleanup automatically. Deleted rows free pages for reuse but
  need not immediately shrink the database file.
- **Records, not artifact bytes.** A record can point to an ISO, a directory,
  or a Nix store path, but the hold does not protect the target and pruning does
  not delete it. Manage the target's lifetime separately. Do not store secrets.

For a different storage plan, implement the public `Backend` trait and pass it
to `Store::new`. It operates on validated keys and opaque versioned bytes. A
backend must make pruning atomic with respect to inserts and hold updates, and
must resolve duplicate inserts atomically. The default SQLite implementation
uses bundled SQLite and does not expose SQLite types through the store API.

From the Beijing checkout:

```sh
cargo test --locked --manifest-path temporal/Cargo.toml -p artifact-store
```
