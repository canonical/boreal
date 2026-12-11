//! Local SQLite backend for durable files or isolated in-memory databases.

use std::{
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::{ArtifactKey, Error, InsertOutcome, NewRecord, PruneReport, RawRecord, Retention};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"BACK");
const SCHEMA_VERSION: u32 = 1;

pub mod backends {
    use std::{
        fs,
        path::{self, Path, PathBuf},
    };

    use crate::Error;

    /// A fresh, private database for the lifetime of the opened backend.
    pub struct Memory;

    /// A database file in an existing, trusted directory.
    pub struct File(PathBuf);

    impl File {
        /// Resolve the parent directory without following a symlink at the file itself.
        pub fn new(path: impl AsRef<Path>) -> Result<Self, Error> {
            let path = path.as_ref();
            let bytes = path.as_os_str().as_encoded_bytes();
            let last = bytes
                .rsplit(|byte| path::is_separator(char::from(*byte)))
                .next();
            if matches!(last, None | Some(b"" | b"." | b".."))
                || bytes.contains(&0)
                || bytes == b":memory:"
                || bytes.starts_with(b"file:")
            {
                return Err(Error::InvalidDatabasePath);
            }
            let name = path.file_name().ok_or(Error::InvalidDatabasePath)?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            // systemd's DynamicUser state directory is exposed through a symlink.
            let parent = fs::canonicalize(parent).map_err(Error::DatabaseDirectory)?;
            if !fs::metadata(&parent)
                .map_err(Error::DatabaseDirectory)?
                .is_dir()
            {
                return Err(Error::InvalidDatabasePath);
            }
            Ok(Self(parent.join(name)))
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    pub enum Target {
        Memory,
        File(File),
    }

    impl From<Memory> for Target {
        fn from(_: Memory) -> Self {
            Self::Memory
        }
    }

    impl From<File> for Target {
        fn from(file: File) -> Self {
            Self::File(file)
        }
    }
}

pub struct Backend {
    connection: Mutex<Connection>,
}

impl Backend {
    /// Open or initialize the selected database. A file error never falls back to memory.
    pub fn open(target: impl Into<backends::Target>) -> Result<Self, Error> {
        let mut connection = match target.into() {
            backends::Target::Memory => Connection::open_in_memory(),
            backends::Target::File(file) => Connection::open_with_flags(
                file.path(),
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            ),
        }
        .map_err(backend_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(backend_error)?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(backend_error)?;

        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend_error)?;
        let application_id: i32 = tx
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .map_err(backend_error)?;
        let version: u32 = tx
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(backend_error)?;
        match (application_id, version) {
            (APPLICATION_ID, SCHEMA_VERSION) => {}
            (0, 0) => {
                let occupied: bool = tx
                    .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                        row.get(0)
                    })
                    .map_err(backend_error)?;
                if occupied {
                    return Err(Error::IncompatibleDatabase);
                }
                tx.execute_batch(
                    "CREATE TABLE records (
                        seq INTEGER PRIMARY KEY,
                        key TEXT NOT NULL UNIQUE,
                        schema_version INTEGER NOT NULL,
                        payload BLOB NOT NULL,
                        keep_forever INTEGER NOT NULL CHECK (keep_forever IN (0, 1))
                     ) STRICT;
                     CREATE INDEX unheld_records ON records (seq DESC) WHERE keep_forever = 0;",
                )
                .map_err(backend_error)?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)
                    .map_err(backend_error)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(backend_error)?;
            }
            _ => return Err(Error::IncompatibleDatabase),
        }
        tx.commit().map_err(backend_error)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, Error> {
        self.connection
            .lock()
            .map_err(|_| Error::Backend("artifact database lock poisoned".into()))
    }
}

impl crate::Backend for Backend {
    fn insert(&self, key: &ArtifactKey, record: NewRecord<'_>) -> Result<InsertOutcome, Error> {
        let mut connection = self.connection()?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend_error)?;
        let args = params![
            key.as_str(),
            record.schema_version,
            record.payload,
            record.keep_forever,
        ];
        let changed = tx
            .execute(
                "INSERT INTO records (key, schema_version, payload, keep_forever)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(key) DO NOTHING",
                args,
            )
            .map_err(backend_error)?;
        let outcome = if changed == 1 {
            InsertOutcome::Inserted
        } else {
            let identical: bool = tx
                .query_row(
                    "SELECT schema_version = ?2 AND payload = ?3 FROM records WHERE key = ?1",
                    params![key.as_str(), record.schema_version, record.payload],
                    |row| row.get(0),
                )
                .map_err(backend_error)?;
            if !identical {
                return Err(Error::Conflict);
            }
            InsertOutcome::AlreadyPresent
        };
        tx.commit().map_err(backend_error)?;
        Ok(outcome)
    }

    fn get(&self, key: &ArtifactKey) -> Result<Option<RawRecord>, Error> {
        self.connection()?
            .query_row(
                "SELECT schema_version, payload, keep_forever FROM records WHERE key = ?1",
                [key.as_str()],
                |row| {
                    Ok(RawRecord {
                        schema_version: row.get(0)?,
                        payload: row.get(1)?,
                        keep_forever: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(backend_error)
    }

    fn set_hold(&self, key: &ArtifactKey, keep_forever: bool) -> Result<(), Error> {
        match self
            .connection()?
            .execute(
                "UPDATE records SET keep_forever = ?2 WHERE key = ?1",
                params![key.as_str(), keep_forever],
            )
            .map_err(backend_error)?
        {
            0 => Err(Error::NotFound),
            _ => Ok(()),
        }
    }

    fn prune(&self, retention: Retention) -> Result<PruneReport, Error> {
        let Retention::MaxCount(count) = retention else {
            return Ok(PruneReport::default());
        };
        // Selecting and deleting in the same statement serializes against hold updates.
        let removed = self
            .connection()?
            .execute(
                "DELETE FROM records WHERE seq IN (
                    SELECT seq FROM records WHERE keep_forever = 0
                    ORDER BY seq DESC LIMIT -1 OFFSET ?1
                 )",
                [count.get()],
            )
            .map_err(backend_error)?;
        Ok(PruneReport {
            removed: removed as u64,
        })
    }
}

fn backend_error(error: rusqlite::Error) -> Error {
    Error::Backend(Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        fs, io,
        num::NonZeroU32,
        path::{Path, PathBuf},
        sync::{
            Barrier,
            atomic::{AtomicU64, Ordering},
        },
        thread,
    };

    use serde::{Deserialize, Serialize};

    use crate::{Artifact, Store};

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct BuildRecord<const VERSION: u32> {
        source: String,
    }

    impl<const VERSION: u32> Artifact for BuildRecord<VERSION> {
        const SCHEMA_VERSION: u32 = VERSION;
    }

    type NightlyBuild = BuildRecord<1>;

    struct Build(ArtifactKey);

    impl Build {
        fn new(release: &str, id: &str) -> Self {
            Self(ArtifactKey::new(format!("{release}/{id}")).unwrap())
        }
    }

    impl AsRef<ArtifactKey> for Build {
        fn as_ref(&self) -> &ArtifactKey {
            &self.0
        }
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir();
            loop {
                let path = root.join(format!(
                    "artifact-store-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("could not create fixture directory: {err}"),
                }
            }
        }

        fn database(&self) -> PathBuf {
            self.0.join("artifacts.sqlite3")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open_file(path: impl AsRef<Path>) -> Result<Backend, Error> {
        Backend::open(backends::File::new(path)?)
    }

    #[test]
    fn test_typed_lookup_after_reopen_and_conflicting_insert() {
        let scratch = Scratch::new();
        let key = Build::new("oem-26.04b", "20261112-1558");
        let record = NightlyBuild {
            source: "fixture:build".into(),
        };
        {
            let store = Store::new(open_file(scratch.database()).unwrap());
            assert_eq!(store.get::<NightlyBuild>(&key).unwrap(), None);
            assert!(matches!(store.set_hold(&key, true), Err(Error::NotFound)));
            assert_eq!(
                store.insert(&key, &record, false).unwrap(),
                InsertOutcome::Inserted
            );
        }
        let store = Store::new(open_file(scratch.database()).unwrap());
        assert_eq!(
            store.get::<NightlyBuild>(&key).unwrap().as_ref(),
            Some(&record)
        );
        assert!(matches!(
            store.get::<BuildRecord<2>>(&key),
            Err(Error::UnsupportedVersion {
                expected: 2,
                actual: 1
            })
        ));
        assert!(matches!(
            store.insert(
                &key,
                &BuildRecord::<2> {
                    source: record.source.clone()
                },
                false
            ),
            Err(Error::Conflict)
        ));
        assert!(matches!(
            store.insert(
                &key,
                &NightlyBuild {
                    source: "fixture:other".into()
                },
                false
            ),
            Err(Error::Conflict)
        ));
        assert_eq!(store.get::<NightlyBuild>(&key).unwrap(), Some(record));
    }

    #[test]
    fn test_prune_keeps_newest_unheld_records_and_preserves_holds() {
        let store = Store::new(Backend::open(backends::Memory).unwrap());
        let keys =
            ["z-old", "y-held", "b-recent", "a-newest"].map(|id| ArtifactKey::new(id).unwrap());
        let [old, held, recent, newest] = &keys;
        let record = NightlyBuild {
            source: "fixture:build".into(),
        };
        for (key, hold) in [(old, false), (held, true), (recent, false), (newest, false)] {
            assert_eq!(
                store.insert(key, &record, hold).unwrap(),
                InsertOutcome::Inserted
            );
        }
        for (key, hold) in [(old, true), (held, false)] {
            assert_eq!(
                store.insert(key, &record, hold).unwrap(),
                InsertOutcome::AlreadyPresent
            );
        }

        assert_eq!(store.prune(Retention::Forever).unwrap().removed, 0);
        let keep_two = Retention::MaxCount(NonZeroU32::new(2).unwrap());
        assert_eq!(store.prune(keep_two).unwrap().removed, 1);
        assert_eq!(store.get::<NightlyBuild>(old).unwrap(), None);
        for key in [held, recent, newest] {
            assert!(store.get::<NightlyBuild>(key).unwrap().is_some());
        }
        store.set_hold(held, false).unwrap();
        assert_eq!(store.prune(keep_two).unwrap().removed, 1);
        assert_eq!(store.get::<NightlyBuild>(held).unwrap(), None);
        assert_eq!(store.prune(keep_two).unwrap().removed, 0);
    }

    #[test]
    fn test_memory_targets_do_not_share_records() {
        let key = ArtifactKey::new("build").unwrap();
        let record = NightlyBuild {
            source: "fixture:build".into(),
        };
        let store = Store::new(Backend::open(backends::Memory).unwrap());
        store.insert(&key, &record, true).unwrap();
        let separate = Store::new(Backend::open(backends::Memory).unwrap());
        assert_eq!(separate.get::<NightlyBuild>(&key).unwrap(), None);
        assert_eq!(store.get::<NightlyBuild>(&key).unwrap(), Some(record));
    }

    #[test]
    fn test_raw_records_and_concurrent_retry_across_connections() {
        let scratch = Scratch::new();
        let path = scratch.database();
        let ready = Barrier::new(2);
        let key = ArtifactKey::new("non-json-record").unwrap();
        let payload = b"\x00\xff";
        let insert = || {
            ready.wait();
            let backend = open_file(&path).unwrap();
            crate::Backend::insert(
                &backend,
                &key,
                NewRecord {
                    schema_version: 1,
                    payload,
                    keep_forever: true,
                },
            )
            .unwrap()
        };
        let (first, second) = thread::scope(|scope| {
            let first = scope.spawn(insert);
            let second = insert();
            (first.join().unwrap(), second)
        });
        assert_ne!(first, second);

        let backend = open_file(&path).unwrap();
        let record = crate::Backend::get(&backend, &key).unwrap().unwrap();
        assert_eq!(record.payload, payload);
        assert!(record.keep_forever);
        assert!(matches!(
            Store::new(backend).get::<NightlyBuild>(&key),
            Err(Error::Decode(_))
        ));
    }

    #[test]
    fn test_prune_observes_hold_committed_by_another_connection() {
        let scratch = Scratch::new();
        let path = scratch.database();
        let store = Store::new(open_file(&path).unwrap());
        let key = ArtifactKey::new("old").unwrap();
        let newest = ArtifactKey::new("new").unwrap();
        let record = NightlyBuild {
            source: "fixture:build".into(),
        };
        store.insert(&key, &record, false).unwrap();
        store.insert(&newest, &record, false).unwrap();

        let mut connection = Connection::open(&path).unwrap();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("UPDATE records SET keep_forever = 1 WHERE key = 'old'", [])
            .unwrap();
        let ready = Barrier::new(2);
        thread::scope(|scope| {
            let prune = scope.spawn(|| {
                ready.wait();
                store.prune(Retention::MaxCount(NonZeroU32::MIN)).unwrap()
            });
            ready.wait();
            tx.commit().unwrap();
            assert_eq!(prune.join().unwrap().removed, 0);
        });
        assert!(store.get::<NightlyBuild>(&key).unwrap().is_some());
    }

    #[test]
    fn test_file_target_validates_name_and_parent() {
        for path in [
            "",
            ":memory:",
            "file:fixture?mode=memory",
            "catalog/",
            "catalog/.",
            "\0",
        ] {
            assert!(matches!(
                backends::File::new(path),
                Err(Error::InvalidDatabasePath)
            ));
        }
        assert!(backends::File::new("artifacts.sqlite3").is_ok());

        let scratch = Scratch::new();
        let absent = scratch.0.join("absent");
        assert!(matches!(
            backends::File::new(absent.join("db.sqlite3")),
            Err(Error::DatabaseDirectory(err)) if err.kind() == io::ErrorKind::NotFound
        ));
        fs::write(&absent, []).unwrap();
        assert!(matches!(
            backends::File::new(absent.join("db.sqlite3")),
            Err(Error::InvalidDatabasePath)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_file_target_resolves_parent_but_refuses_a_database_symlink() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new();
        let real_dir = scratch.0.join("private").join("catalog");
        fs::create_dir_all(&real_dir).unwrap();
        let state_directory = scratch.0.join("catalog");
        symlink("private/catalog", &state_directory).unwrap();

        let file_name = "builds.sqlite3";
        drop(open_file(state_directory.join(file_name)).unwrap());
        assert!(real_dir.join(file_name).is_file());

        symlink(file_name, real_dir.join("alias.sqlite3")).unwrap();
        assert!(matches!(
            open_file(state_directory.join("alias.sqlite3")),
            Err(Error::Backend(_))
        ));
    }

    #[test]
    fn test_rejects_foreign_and_future_databases() {
        let scratch = Scratch::new();
        let foreign = scratch.0.join("foreign.sqlite3");
        Connection::open(&foreign)
            .unwrap()
            .execute("CREATE TABLE foreign_data (name TEXT)", [])
            .unwrap();
        assert!(matches!(
            open_file(foreign),
            Err(Error::IncompatibleDatabase)
        ));

        let path = scratch.database();
        drop(open_file(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(matches!(open_file(path), Err(Error::IncompatibleDatabase)));
    }
}
