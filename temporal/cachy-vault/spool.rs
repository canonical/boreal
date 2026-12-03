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
}
