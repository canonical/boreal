use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub struct Stage {
    dir: PathBuf,
}

impl Stage {
    pub fn new(root: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let meta = fs::symlink_metadata(root)?;
        if !root.is_absolute() || !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 {
            return Err(io::Error::other(
                "spool is not an absolute private directory",
            ));
        }
        for _ in 0..128 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!(".transfer-{}-{id}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self { dir }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::other("could not create spool staging directory"))
    }

    pub fn file(&self) -> PathBuf {
        self.dir.join("image.iso")
    }

    fn directory(&self) -> PathBuf {
        self.dir.join("build")
    }

    pub fn create_directory(&self) -> io::Result<PathBuf> {
        let dir = self.directory();
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(dir)
    }

    pub fn verify_directory(&self, count: u64, bytes: u64) -> io::Result<()> {
        let mut dirs = vec![fs::read_dir(self.directory())?];
        let (mut remaining_files, mut remaining_bytes) = (count, bytes);
        while let Some(dir) = dirs.last_mut() {
            let Some(entry) = dir.next().transpose()? else {
                dirs.pop();
                continue;
            };
            let meta = entry.metadata()?;
            let invalid =
                || io::Error::other("downloaded build does not match its file count and size");
            if meta.is_dir() {
                dirs.push(fs::read_dir(entry.path())?);
            } else if meta.is_file() {
                remaining_files = remaining_files.checked_sub(1).ok_or_else(invalid)?;
                remaining_bytes = remaining_bytes
                    .checked_sub(meta.len())
                    .ok_or_else(invalid)?;
            } else {
                return Err(io::Error::other(
                    "downloaded build contains a non-regular entry",
                ));
            }
        }
        if count == 0 || remaining_files != 0 || remaining_bytes != 0 {
            return Err(io::Error::other(
                "downloaded build does not match its file count and size",
            ));
        }
        Ok(())
    }

    pub fn publish_directory(&self, run_id: &str) -> io::Result<String> {
        if !valid_run_id(run_id) {
            return Err(io::Error::other("invalid workflow run ID"));
        }
        let root = self.dir.parent().expect("stage created below spool root");
        let output = root.join(run_id);
        match fs::symlink_metadata(&output) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "build already published",
                ));
            }
        }
        // Verified builds are nonempty, so rename also cannot replace a concurrently published build.
        fs::rename(self.directory(), output)?;
        Ok(format!("cachy-local-dir:{run_id}"))
    }

    pub fn publish(&self, run_id: &str, bytes: u64) -> io::Result<String> {
        if !valid_run_id(run_id) {
            return Err(io::Error::other("invalid workflow run ID"));
        }
        let staged = self.file();
        verify(&staged, bytes)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
        let root = self.dir.parent().expect("stage created below spool root");
        let output = root.join(format!("{run_id}.iso"));
        match fs::hard_link(&staged, &output) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => verify(&output, bytes)?,
            Err(err) => return Err(err),
        }
        Ok(format!("cachy-local:{run_id}"))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn verify(path: &Path, bytes: u64) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_file() && meta.len() == bytes {
        Ok(())
    } else {
        Err(io::Error::other(
            "image is not a regular file of the expected size",
        ))
    }
}

fn valid_run_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_partial_image_never_published() {
        let dir = std::env::temp_dir().join(format!("cachy-spool-test-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let stage = Stage::new(&dir).unwrap();
        let id = "00000000-0000-0000-0000-000000000001";
        let published = dir.join(format!("{id}.iso"));
        fs::write(stage.file(), b"fixture").unwrap();
        assert!(stage.publish(id, 8).is_err());
        assert!(stage.publish("../escape", 7).is_err());
        assert!(!published.exists());
        assert_eq!(stage.publish(id, 7).unwrap(), format!("cachy-local:{id}"));
        assert_eq!(stage.publish(id, 7).unwrap(), format!("cachy-local:{id}"));
        let scratch = stage.dir.clone();
        drop(stage);
        assert!(!scratch.exists());
        assert_eq!(fs::read(&published).unwrap(), b"fixture");
        assert_eq!(
            fs::metadata(&published).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_directory_verification_and_atomic_publication() {
        let dir =
            std::env::temp_dir().join(format!("cachy-build-spool-test-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let stage = Stage::new(&dir).unwrap();
        let build = stage.create_directory().unwrap();
        fs::create_dir(build.join("metadata")).unwrap();
        fs::write(build.join("metadata/SHA256SUMS"), b"sums").unwrap();
        fs::write(build.join("a.iso"), b"image").unwrap();
        assert!(stage.verify_directory(2, 10).is_err());
        assert!(stage.verify_directory(1, 9).is_err());
        let link = build.join("link");
        std::os::unix::fs::symlink("a.iso", &link).unwrap();
        assert!(stage.verify_directory(2, 9).is_err());
        fs::remove_file(link).unwrap();
        stage.verify_directory(2, 9).unwrap();
        let id = "00000000-0000-0000-0000-000000000002";
        let output = dir.join(id);
        assert!(!output.exists());
        assert!(stage.publish_directory("../escape").is_err());
        assert_eq!(
            stage.publish_directory(id).unwrap(),
            format!("cachy-local-dir:{id}")
        );
        assert!(stage.publish_directory(id).is_err());
        drop(stage);
        assert_eq!(
            fs::read(output.join("metadata/SHA256SUMS")).unwrap(),
            b"sums"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
