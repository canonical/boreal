//! Read and stage user-managed values inside a dedicated vault activity.

use std::{
    ffi::CStr,
    fmt,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering, compiler_fence},
};

pub type Result<T> = std::result::Result<T, crate::Error>;

const MAX_SECRET_BYTES: usize = 64 * 1024;

#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(not(target_arch = "aarch64"))]
const O_NOFOLLOW: i32 = 0o400000;

/// Owns a secret buffer and wipes it on drop. Copies made by callers are not wiped.
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    /// Reads a user-managed value inside a vault activity. Never include the value
    /// in Temporal payloads, failures, heartbeats, or logs.
    pub fn read(name: &str) -> Result<Self> {
        let (uid, home) = current_user_home()?;
        read_from_home(&home, uid, name)
    }

    pub fn expose_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Borrows the value as UTF-8 without copying. Errors omit the source bytes.
    pub fn expose_str(&self) -> std::result::Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.expose_bytes())
    }

    /// Writes a private copy for a subprocess. `runtime_dir` must be a trusted,
    /// absolute, service-owned directory with mode `0700`, not the secret store.
    /// Use a service-managed directory to clean up after crashes.
    pub fn stage_file(&self, runtime_dir: &Path) -> io::Result<StagedSecretFile> {
        // Rebuild the last component so a trailing slash cannot hide a symlink.
        let Some((parent, name)) = runtime_dir
            .parent()
            .zip(runtime_dir.file_name())
            .filter(|_| runtime_dir.is_absolute())
        else {
            return Err(invalid_runtime_dir());
        };
        let runtime_dir = parent.join(name);
        let meta = fs::symlink_metadata(&runtime_dir)?;
        if !meta.is_dir() || meta.uid() != effective_uid() || meta.mode() & 0o777 != 0o700 {
            return Err(invalid_runtime_dir());
        }

        let staged = StagedSecretFile {
            path: create_private_dir(&runtime_dir)?.join("secret"),
        };
        OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(&staged.path)?
            .write_all(self.expose_bytes())?;
        Ok(staged)
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBytes([redacted])")
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // SAFETY: Each byte is initialized and exclusively borrowed.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// A temporary copy of a secret for a subprocess. Keep it alive until the
/// child exits, including on cancellation. Drop attempts to remove the copy
/// and any sidecars; it does not securely erase them or run after a kill.
pub struct StagedSecretFile {
    path: PathBuf,
}

impl StagedSecretFile {
    /// Returns only the staged path, never the path to the secret store.
    pub fn path(&self) -> &Path {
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

fn invalid_runtime_dir() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "secret staging needs an absolute, non-symlink 0700 directory owned by the service user",
    )
}

fn create_private_dir(parent: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..128 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("boreal-staged-secret-{pid}-{id}"));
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

/// Reads a value into a plain buffer that is not wiped on drop.
#[deprecated(note = "use SecretBytes::read and expose_bytes instead")]
pub fn read_bytes(name: &str) -> Result<Vec<u8>> {
    let mut secret = SecretBytes::read(name)?;
    Ok(std::mem::take(&mut secret.0))
}

/// Reads a UTF-8 value into a plain string that is not wiped on drop.
#[deprecated(note = "use SecretBytes::read and expose_str instead")]
pub fn read(name: &str) -> Result<String> {
    Ok(SecretBytes::read(name)?.expose_str()?.to_owned())
}

fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid takes no arguments and does not access caller memory.
    unsafe { geteuid() }
}

fn current_user_home() -> Result<(u32, PathBuf)> {
    #[repr(C)]
    struct Passwd {
        pw_name: *mut std::ffi::c_char,
        pw_passwd: *mut std::ffi::c_char,
        pw_uid: u32,
        pw_gid: u32,
        pw_gecos: *mut std::ffi::c_char,
        pw_dir: *mut std::ffi::c_char,
        pw_shell: *mut std::ffi::c_char,
    }
    unsafe extern "C" {
        fn getpwuid_r(
            uid: u32,
            pwd: *mut Passwd,
            buf: *mut std::ffi::c_char,
            buflen: usize,
            result: *mut *mut Passwd,
        ) -> i32;
    }
    let uid = effective_uid();
    let mut buf = vec![0u8; 16384];
    let mut pwd = std::mem::MaybeUninit::<Passwd>::zeroed();
    let mut out: *mut Passwd = std::ptr::null_mut();
    let rc = unsafe {
        getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &raw mut out,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc).into());
    }
    if out.is_null() {
        return Err(format!("no passwd entry for uid {uid}").into());
    }
    let pwd = unsafe { pwd.assume_init() };
    if pwd.pw_dir.is_null() {
        return Err("missing home directory in passwd entry".into());
    }
    let home = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_str()?;
    if home.is_empty() {
        return Err("empty home directory in passwd entry".into());
    }
    Ok((uid, PathBuf::from(home)))
}

fn read_from_home(home: &Path, owner_uid: u32, name: &str) -> Result<SecretBytes> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("invalid secret name".into());
    }
    let dir = home.join(".config/boreal/secrets");
    let dir_meta = fs::symlink_metadata(&dir)?;
    if dir_meta.file_type().is_symlink()
        || !dir_meta.is_dir()
        || dir_meta.uid() != owner_uid
        || dir_meta.mode() & 0o777 != 0o700
    {
        return Err("secrets directory must be a non-symlink 0700 directory owned by user".into());
    }
    let path = dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(&path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != owner_uid || meta.mode() & 0o777 != 0o600 {
        return Err("secret file must be a regular 0600 file owned by user".into());
    }
    read_sized(file, meta.len())
}

fn read_sized(mut input: impl Read, len: u64) -> Result<SecretBytes> {
    if len > MAX_SECRET_BYTES as u64 {
        return Err("secret exceeds maximum permitted size".into());
    }
    let len = len as usize;
    // Guard the buffer before reading; even the EOF probe must not leave a copy.
    let mut secret = SecretBytes(vec![0; len + 1]);
    let (value, probe) = secret.0.split_at_mut(len);
    input.read_exact(value)?;
    match input.read_exact(probe) {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            secret.0.truncate(len);
            Ok(secret)
        }
        Ok(()) => Err("secret grew while being read".into()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            Self(create_private_dir(&std::env::temp_dir()).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_secret_views_and_debug() {
        let secret = read_sized(&b"fixture"[..], 7).unwrap();
        assert_eq!(secret.expose_str().unwrap(), "fixture");
        assert_eq!(secret.expose_bytes(), b"fixture");
        assert_eq!(format!("{secret:?}"), "SecretBytes([redacted])");
        let binary = read_sized(&b"\xff"[..], 1).unwrap();
        assert!(binary.expose_str().is_err());
    }

    #[test]
    fn test_read_rejects_size_changes_and_oversized_secrets() {
        let max = vec![b'x'; MAX_SECRET_BYTES];
        assert_eq!(
            read_sized(&max[..], MAX_SECRET_BYTES as u64)
                .unwrap()
                .expose_bytes(),
            max
        );
        for (input, len) in [
            (&b"short"[..], 6),
            (&b"long"[..], 3),
            (&max[..], MAX_SECRET_BYTES as u64 + 1),
        ] {
            assert!(read_sized(input, len).is_err());
        }
    }

    #[test]
    fn test_read_enforces_directory_and_file_modes() {
        let uid = effective_uid();
        let scratch = Scratch::new();
        let home = &scratch.0;
        let secrets = home.join(".config/boreal/secrets");
        fs::create_dir_all(&secrets).unwrap();
        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();

        let file = secrets.join("token");
        fs::write(&file, b"test-only-placeholder").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(
            read_from_home(home, uid, "token").unwrap().expose_bytes(),
            b"test-only-placeholder"
        );
        assert!(read_from_home(home, uid, "../token").is_err());

        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_from_home(home, uid, "token").is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_from_home(home, uid, "token").is_err());
    }

    #[test]
    fn test_staging_is_private_and_drop_removes_sidecars() {
        let runtime = Scratch::new();
        let bytes = b"fixture\0\xff\n";
        let secret = SecretBytes(bytes.to_vec());
        let staged = secret.stage_file(&runtime.0).unwrap();
        let other = secret.stage_file(&runtime.0).unwrap();
        drop(secret);
        let dir = staged.path().parent().unwrap().to_owned();
        assert_ne!(staged.path(), other.path());
        assert_eq!(fs::read(staged.path()).unwrap(), bytes);
        assert_eq!(fs::metadata(staged.path()).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);

        fs::write(dir.join("secret.old"), bytes).unwrap();
        drop(staged);
        assert!(!dir.exists());
        assert!(other.path().is_file());
    }

    #[test]
    fn test_staging_rejects_nonprivate_or_symlink_parent() {
        let runtime = Scratch::new();
        let public = runtime.0.join("public");
        fs::create_dir(&public).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
        let link = runtime.0.join("link");
        symlink(&runtime.0, &link).unwrap();
        let link_with_slash = link.join("");
        let secret = SecretBytes(b"fixture".to_vec());

        for dir in [public, link, link_with_slash, PathBuf::from("relative")] {
            assert!(matches!(
                secret.stage_file(&dir),
                Err(err) if err.kind() == io::ErrorKind::InvalidInput
            ));
        }
    }

    #[test]
    #[ignore = "requires rclone on PATH; uses only the local backend"]
    fn test_rclone_reads_staged_config() {
        let runtime = Scratch::new();
        let staged = SecretBytes(b"[fixture]\ntype = local\n".to_vec())
            .stage_file(&runtime.0)
            .unwrap();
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
        assert!(result.status.success(), "fixture rclone failed: {result:?}");
        assert_eq!(fs::read(output).unwrap(), b"fixture image");
    }
}
