//! Read user-managed values inside a dedicated vault activity.

use std::{
    ffi::CStr,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{Ordering, compiler_fence},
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
        fn geteuid() -> u32;
        fn getpwuid_r(
            uid: u32,
            pwd: *mut Passwd,
            buf: *mut std::ffi::c_char,
            buflen: usize,
            result: *mut *mut Passwd,
        ) -> i32;
    }
    let uid = unsafe { geteuid() };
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
    use std::os::unix::fs::PermissionsExt;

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
        let (uid, _) = current_user_home().unwrap();
        let home = std::env::temp_dir().join(format!("boreal-sdk-secret-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let secrets = home.join(".config/boreal/secrets");
        fs::create_dir_all(&secrets).unwrap();
        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();

        let file = secrets.join("token");
        fs::write(&file, b"test-only-placeholder").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(
            read_from_home(&home, uid, "token").unwrap().expose_bytes(),
            b"test-only-placeholder"
        );
        assert!(read_from_home(&home, uid, "../token").is_err());

        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_from_home(&home, uid, "token").is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_from_home(&home, uid, "token").is_err());

        fs::remove_dir_all(&home).unwrap();
    }
}
