//! Durable, typed artifact records with explicit count-based retention.

use std::{fmt, io, num::NonZeroU32};

use serde::{Serialize, de::DeserializeOwned};

pub mod sqlite;

/// A durable record. Its Rust type and schema version do not namespace the key.
pub trait Artifact: Serialize + DeserializeOwned {
    const SCHEMA_VERSION: u32;
}

#[derive(Debug, PartialEq, Eq)]
pub struct ArtifactKey(String);

impl ArtifactKey {
    /// Validate an exact UTF-8 key, without trimming or normalizing it.
    pub fn new(key: impl AsRef<str>) -> Result<Self, Error> {
        let key = key.as_ref();
        if key.is_empty() || key.len() > 1024 || key.chars().any(char::is_control) {
            return Err(Error::InvalidKey);
        }
        Ok(Self(key.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<ArtifactKey> for ArtifactKey {
    fn as_ref(&self) -> &ArtifactKey {
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Retention {
    #[default]
    Forever,
    MaxCount(NonZeroU32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertOutcome {
    Inserted,
    AlreadyPresent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: u64,
}

pub struct NewRecord<'a> {
    pub schema_version: u32,
    pub payload: &'a [u8],
    pub keep_forever: bool,
}

pub struct RawRecord {
    pub schema_version: u32,
    pub payload: Vec<u8>,
    pub keep_forever: bool,
}

#[derive(Debug)]
pub enum Error {
    InvalidKey,
    InvalidDatabasePath,
    DatabaseDirectory(io::Error),
    IncompatibleDatabase,
    Conflict,
    NotFound,
    UnsupportedVersion { expected: u32, actual: u32 },
    Encode(serde_json::Error),
    Decode(serde_json::Error),
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str("artifact key must be 1–1024 bytes with no controls"),
            Self::InvalidDatabasePath => f.write_str("artifact database requires a file path"),
            Self::DatabaseDirectory(_) => {
                f.write_str("could not resolve artifact database directory")
            }
            Self::IncompatibleDatabase => f.write_str("incompatible artifact database"),
            Self::Conflict => f.write_str("artifact key already has a different record"),
            Self::NotFound => f.write_str("artifact not found"),
            Self::UnsupportedVersion { expected, actual } => {
                write!(
                    f,
                    "artifact schema version {actual} is not supported (expected {expected})"
                )
            }
            Self::Encode(_) => f.write_str("could not encode artifact record"),
            Self::Decode(_) => f.write_str("could not decode artifact record"),
            Self::Backend(_) => f.write_str("artifact backend operation failed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DatabaseDirectory(err) => Some(err),
            Self::Encode(err) | Self::Decode(err) => Some(err),
            Self::Backend(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

/// Storage operations over opaque records in one keyspace.
pub trait Backend: Send + Sync {
    /// Atomically insert. Identical version and bytes are a retry and must not
    /// change the insertion order or hold. Other duplicates return `Conflict`.
    fn insert(&self, key: &ArtifactKey, record: NewRecord<'_>) -> Result<InsertOutcome, Error>;

    fn get(&self, key: &ArtifactKey) -> Result<Option<RawRecord>, Error>;

    /// Change the hold on an existing record, or return `NotFound`.
    fn set_hold(&self, key: &ArtifactKey, keep_forever: bool) -> Result<(), Error>;

    /// Atomically keep the newest N unheld records plus all held records.
    /// Order is by first successful insertion. `Forever` is a no-op.
    fn prune(&self, retention: Retention) -> Result<PruneReport, Error>;
}

/// JSON encoding and schema checks over an artifact backend.
pub struct Store<B> {
    backend: B,
}

impl<B: Backend> Store<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn insert<A: Artifact>(
        &self,
        key: &impl AsRef<ArtifactKey>,
        artifact: &A,
        keep_forever: bool,
    ) -> Result<InsertOutcome, Error> {
        let payload = serde_json::to_vec(artifact).map_err(Error::Encode)?;
        self.backend.insert(
            key.as_ref(),
            NewRecord {
                schema_version: A::SCHEMA_VERSION,
                payload: &payload,
                keep_forever,
            },
        )
    }

    pub fn get<A: Artifact>(&self, key: &impl AsRef<ArtifactKey>) -> Result<Option<A>, Error> {
        let Some(record) = self.backend.get(key.as_ref())? else {
            return Ok(None);
        };
        if record.schema_version != A::SCHEMA_VERSION {
            return Err(Error::UnsupportedVersion {
                expected: A::SCHEMA_VERSION,
                actual: record.schema_version,
            });
        }
        serde_json::from_slice(&record.payload)
            .map(Some)
            .map_err(Error::Decode)
    }

    pub fn set_hold(&self, key: &impl AsRef<ArtifactKey>, keep_forever: bool) -> Result<(), Error> {
        self.backend.set_hold(key.as_ref(), keep_forever)
    }

    pub fn prune(&self, retention: Retention) -> Result<PruneReport, Error> {
        self.backend.prune(retention)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_validation_preserves_exact_spelling() {
        let valid = "oem-26.04b/Build 1";
        assert_eq!(ArtifactKey::new(valid).unwrap().as_str(), valid);
        assert!(ArtifactKey::new("é".repeat(512)).is_ok());
        for invalid in [
            "".to_owned(),
            "key\0".into(),
            "key\n".into(),
            "é".repeat(513),
        ] {
            assert!(matches!(ArtifactKey::new(invalid), Err(Error::InvalidKey)));
        }
    }
}
