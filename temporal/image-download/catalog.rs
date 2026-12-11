use std::{env, io, path::PathBuf, sync::Arc};

use artifact_store::{Artifact, ArtifactKey, Store, sqlite};
use cachy::directory;
use serde::{Deserialize, Serialize};
use temporalio_macros::activities;
use temporalio_sdk::activities::{ActivityContext, ActivityError};

const DATABASE: &str = "builds.sqlite3";

#[derive(Deserialize, Serialize)]
struct Build {
    source: String,
}

impl Artifact for Build {
    const SCHEMA_VERSION: u32 = 1;
}

pub struct Catalog;

#[activities]
impl Catalog {
    #[activity(name = "cachy-record-builds")]
    pub fn record_builds(
        self: Arc<Self>,
        _ctx: ActivityContext,
        sources: Vec<String>,
    ) -> Result<(), ActivityError> {
        // Validate the full batch before writing any records.
        let builds = sources
            .into_iter()
            .map(build_entry)
            .collect::<Result<Vec<_>, _>>()?;
        let root = env::var_os("STATE_DIRECTORY")
            .map(PathBuf::from)
            .filter(|root| root.is_absolute())
            .ok_or_else(|| io::Error::other("build catalog requires STATE_DIRECTORY"))?;
        let backend = sqlite::backends::File::new(root.join(DATABASE))
            .and_then(sqlite::Backend::open)
            .map_err(|_| io::Error::other("could not open build catalog"))?;
        let store = Store::new(backend);
        builds.iter().try_for_each(|(key, build)| {
            store
                .insert(key, build, false)
                .map(|_| ())
                .map_err(|_| io::Error::other("could not record build").into())
        })
    }
}

fn build_entry(source: String) -> io::Result<(ArtifactKey, Build)> {
    if directory::normalize(&source) != Some(source.as_str()) {
        return Err(io::Error::other("invalid build catalog source"));
    }
    let key =
        ArtifactKey::new(&source).map_err(|_| io::Error::other("invalid build catalog key"))?;
    Ok((key, Build { source }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_catalog_identity_is_full_normalized_source() {
        for source in [
            "oem-share.sutton:releases/oem-26.04c/20261112-1558",
            "oem-share.lyoncore:custom/20261112-1558",
        ] {
            let (key, build) = build_entry(source.into()).unwrap();
            assert_eq!(key.as_str(), source);
            assert_eq!(build.source, source);
        }
        for invalid in ["other:builds/a", "oem-share.sutton:builds/a/"] {
            assert!(build_entry(invalid.into()).is_err());
        }
    }
}
