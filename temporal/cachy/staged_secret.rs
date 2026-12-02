use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// A temporary copy of a secret for a subprocess. Keep it alive until the
/// child exits. Drop removes the copy and any sidecars, but does not erase it
/// securely or run after a kill.
pub(crate) struct StagedSecretFile {
    path: PathBuf,
}

impl StagedSecretFile {
    /// `runtime_dir` must be a trusted, service-owned directory, not the secret
    /// store. Use a service-managed runtime directory to clean up after crashes.
    pub(crate) fn new(runtime_dir: &Path, bytes: &[u8]) -> io::Result<Self> {
        let meta = fs::symlink_metadata(runtime_dir)?;
        if !runtime_dir.is_absolute()
            || !meta.is_dir()
            || meta.permissions().mode() & 0o777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "secret staging needs an absolute, private runtime directory",
            ));
        }

        let dir = create_private_dir(runtime_dir)?;
        let staged = Self {
            path: dir.join("secret"),
        };
        OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(&staged.path)?
            .write_all(bytes)?;
        Ok(staged)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagedSecretFile {
    fn drop(&mut self) {
        if let Some(dir) = self.path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn create_private_dir(parent: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..128 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("cachy-stage-{pid}-{id}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a private staging directory",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, process::Command};

    struct Runtime(PathBuf);

    impl Runtime {
        fn new() -> Self {
            Self(create_private_dir(&std::env::temp_dir()).unwrap())
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_staging_is_private_and_drop_removes_sidecars() {
        let runtime = Runtime::new();
        let bytes = b"fixture\0\xff\n";
        let staged = StagedSecretFile::new(&runtime.0, bytes).unwrap();
        let other = StagedSecretFile::new(&runtime.0, b"other fixture").unwrap();
        let dir = staged.path().parent().unwrap().to_owned();
        assert_ne!(staged.path(), other.path());
        assert_eq!(fs::read(staged.path()).unwrap(), bytes);
        assert_eq!(
            fs::metadata(staged.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        fs::write(dir.join("secret.old"), bytes).unwrap();
        drop(staged);
        assert!(!dir.exists());
        assert!(other.path().is_file());
    }

    #[test]
    fn test_staging_rejects_nonprivate_or_symlink_parent() {
        let runtime = Runtime::new();
        let public = runtime.0.join("public");
        fs::create_dir(&public).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
        let link = runtime.0.join("link");
        symlink(&runtime.0, &link).unwrap();

        for dir in [public, link] {
            assert!(matches!(
                StagedSecretFile::new(&dir, b"fixture"),
                Err(err) if err.kind() == io::ErrorKind::InvalidInput
            ));
        }
    }

    #[test]
    #[ignore = "requires rclone on PATH; uses only the local backend"]
    fn test_rclone_reads_staged_config() {
        let runtime = Runtime::new();
        let staged = StagedSecretFile::new(&runtime.0, b"[fixture]\ntype = local\n").unwrap();
        let input = runtime.0.join("input");
        let output = runtime.0.join("output");
        fs::write(&input, b"fixture image").unwrap();
        let result = Command::new("rclone")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .arg("--config")
            .arg(staged.path())
            .arg("copyto")
            .arg(format!("fixture:{}", input.display()))
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "fixture rclone failed: {:?}",
            result
        );
        assert_eq!(fs::read(output).unwrap(), b"fixture image");
    }
}
