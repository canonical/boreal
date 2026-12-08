use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use temporalio_macros::activities;
use temporalio_sdk::activities::{ActivityContext, ActivityError};

use crate::{
    directory,
    image::{self, Browse, Candidate, Share},
};

const MAX_BYTES: u64 = 64 * 1024;
const FRESH_FOR: Duration = Duration::from_secs(60);

pub struct Cache(Option<PathBuf>);

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Lookup {
    Missing,
    Stale,
    Fresh { candidates: Vec<Candidate> },
}

#[derive(Deserialize, Serialize)]
pub struct Snapshot {
    pub scope: Browse,
    pub candidates: Vec<Candidate>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DirectoryLookup {
    Missing,
    Stale,
    Fresh {
        candidates: Vec<directory::Candidate>,
    },
}

#[derive(Deserialize, Serialize)]
pub struct DirectorySnapshot {
    pub root: String,
    pub candidates: Vec<directory::Candidate>,
}

#[activities]
impl Cache {
    #[activity(name = "cachy-read-build-snapshot")]
    pub async fn lookup_directories(
        self: Arc<Self>,
        _ctx: ActivityContext,
        scope: String,
    ) -> Result<DirectoryLookup, ActivityError> {
        let scope = directory::normalize(&scope)
            .ok_or_else(|| io::Error::other("invalid build snapshot root"))?;
        Ok(match self.0.as_deref() {
            Some(root) => read_directories(root, scope, SystemTime::now())?,
            None => DirectoryLookup::Missing,
        })
    }

    #[activity(name = "cachy-write-build-snapshot")]
    pub async fn publish_directories(
        self: Arc<Self>,
        _ctx: ActivityContext,
        snapshot: DirectorySnapshot,
    ) -> Result<(), ActivityError> {
        if directory::normalize(&snapshot.root) != Some(&snapshot.root) {
            return Err(io::Error::other("invalid build snapshot root").into());
        }
        if let Some(root) = self.0.as_deref() {
            write_snapshot(root, directory_name(&snapshot.root), &snapshot)?;
        }
        Ok(())
    }

    #[activity(name = "cachy-read-image-snapshot")]
    pub async fn lookup(
        self: Arc<Self>,
        _ctx: ActivityContext,
        scope: Browse,
    ) -> Result<Lookup, ActivityError> {
        Ok(match self.0.as_deref() {
            Some(root) => read(root, &scope, SystemTime::now())?,
            None => Lookup::Missing,
        })
    }

    #[activity(name = "cachy-write-image-snapshot")]
    pub async fn publish(
        self: Arc<Self>,
        _ctx: ActivityContext,
        snapshot: Snapshot,
    ) -> Result<(), ActivityError> {
        if let Some(root) = self.0.as_deref() {
            write(root, &snapshot)?;
        }
        Ok(())
    }
}

impl Cache {
    pub fn from_env() -> Self {
        Self(
            std::env::var_os("STATE_DIRECTORY")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
        )
    }
}

fn name(share: Share) -> &'static str {
    match share {
        Share::Sutton => "image-sutton.json",
        Share::Lyoncore => "image-lyoncore.json",
    }
}

fn read(root: &Path, scope: &Browse, now: SystemTime) -> io::Result<Lookup> {
    let Some((snapshot, modified)) = read_snapshot::<Snapshot>(root, name(scope.share))? else {
        return Ok(Lookup::Missing);
    };
    if name(snapshot.scope.share) != name(scope.share)
        || image::directory(&snapshot.scope.directory) != image::directory(&scope.directory)
    {
        return Ok(Lookup::Missing);
    }
    match now.duration_since(modified) {
        Ok(age) if age < FRESH_FOR => Ok(Lookup::Fresh {
            candidates: snapshot.candidates,
        }),
        _ => Ok(Lookup::Stale),
    }
}

fn write(root: &Path, snapshot: &Snapshot) -> io::Result<()> {
    write_snapshot(root, name(snapshot.scope.share), snapshot)
}

fn directory_name(scope: &str) -> &'static str {
    use directory::Source;
    [
        (Source::Bootstrap, "build-bootstrap.json"),
        (Source::Oem2604A, "build-oem-a.json"),
        (Source::Oem2604B, "build-oem-b.json"),
    ]
    .into_iter()
    .find_map(|(preset, name)| (preset.root() == Some(scope)).then_some(name))
    .unwrap_or("build-custom.json")
}

fn read_directories(root: &Path, scope: &str, now: SystemTime) -> io::Result<DirectoryLookup> {
    let Some((snapshot, modified)) =
        read_snapshot::<DirectorySnapshot>(root, directory_name(scope))?
    else {
        return Ok(DirectoryLookup::Missing);
    };
    if snapshot.root != scope {
        return Ok(DirectoryLookup::Missing);
    }
    match now.duration_since(modified) {
        Ok(age) if age < FRESH_FOR => Ok(DirectoryLookup::Fresh {
            candidates: snapshot.candidates,
        }),
        _ => Ok(DirectoryLookup::Stale),
    }
}

fn read_snapshot<T: serde::de::DeserializeOwned>(
    root: &Path,
    name: &str,
) -> io::Result<Option<(T, SystemTime)>> {
    let file = match File::open(root.join(name)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(io::Error::other("invalid cache snapshot file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("cache snapshot exceeds size limit"));
    }
    let snapshot =
        serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid cache snapshot"))?;
    Ok(Some((snapshot, meta.modified()?)))
}

fn write_snapshot(root: &Path, name: &str, snapshot: &impl Serialize) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let bytes = serde_json::to_vec(snapshot).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("cache snapshot exceeds size limit"));
    }
    let tmp = root.join(format!(
        ".image-snapshot-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| fs::rename(&tmp, root.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_snapshot_is_scoped_to_resolved_root() {
        let root = std::env::temp_dir().join(format!("build-cache-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let scope = "oem-share.sutton:custom/builds";
        let other = "oem-share.lyoncore:custom/builds";
        let name = directory_name(scope);
        assert_eq!(name, directory_name(other));
        assert_ne!(
            directory_name(directory::Source::Oem2604A.root().unwrap()),
            name
        );
        write_snapshot(
            &root,
            name,
            &DirectorySnapshot {
                root: scope.to_owned(),
                candidates: Vec::new(),
            },
        )
        .unwrap();
        let modified = fs::metadata(root.join(name)).unwrap().modified().unwrap();
        assert!(matches!(
            read_directories(&root, scope, modified).unwrap(),
            DirectoryLookup::Fresh { .. }
        ));
        assert!(matches!(
            read_directories(&root, scope, modified + FRESH_FOR).unwrap(),
            DirectoryLookup::Stale
        ));
        assert!(matches!(
            read_directories(&root, other, modified).unwrap(),
            DirectoryLookup::Missing
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_snapshot_scope_and_freshness() {
        let root = std::env::temp_dir().join(format!("image-cache-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let scope = Browse {
            share: Share::Sutton,
            directory: "latest".into(),
        };
        assert!(matches!(
            read(&root, &scope, SystemTime::now()).unwrap(),
            Lookup::Missing
        ));
        write(
            &root,
            &Snapshot {
                scope: scope.clone(),
                candidates: Vec::new(),
            },
        )
        .unwrap();
        let modified = fs::metadata(root.join(name(scope.share)))
            .unwrap()
            .modified()
            .unwrap();
        assert!(matches!(
            read(&root, &scope, modified).unwrap(),
            Lookup::Fresh { .. }
        ));
        assert!(matches!(
            read(&root, &scope, modified + FRESH_FOR).unwrap(),
            Lookup::Stale
        ));
        let different = Browse {
            directory: "build-1".into(),
            ..scope
        };
        assert!(matches!(
            read(&root, &different, modified).unwrap(),
            Lookup::Missing
        ));
        fs::remove_dir_all(root).unwrap();
    }
}
