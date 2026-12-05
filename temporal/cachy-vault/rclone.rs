use std::{
    env,
    ffi::OsStr,
    future::Future,
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    time::timeout,
};

const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(55 * 60);
const MAX_LIST_BYTES: usize = 512 * 1024;

#[derive(Debug)]
pub enum Error {
    Cancelled,
    Timeout,
    OutputLimit,
    Command,
    InvalidJson,
    InvalidListing,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Entry {
    pub path: String,
    pub size: i64,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct Size {
    pub count: u64,
    pub bytes: u64,
    #[serde(default)]
    pub sizeless: u64,
}

pub struct Rclone<'a> {
    bin: &'a Path,
    config: &'a Path,
}

impl<'a> Rclone<'a> {
    pub fn find_binary() -> io::Result<PathBuf> {
        // Resolve before clearing the subprocess environment. The Nix wrapper pins PATH.
        env::var_os("PATH")
            .iter()
            .flat_map(env::split_paths)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("rclone"))
            .find(|bin| {
                bin.metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "rclone not on PATH"))
    }

    pub fn new(bin: &'a Path, config: &'a Path) -> Self {
        Self { bin, config }
    }

    pub async fn list_directories(
        &self,
        remote: &str,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<String>, Error> {
        let output = self
            .run(
                ["lsd", "--", remote],
                MAX_LIST_BYTES,
                METADATA_TIMEOUT,
                stop,
            )
            .await?;
        let text = std::str::from_utf8(&output).map_err(|_| Error::InvalidListing)?;
        text.lines()
            .map(|line| directory_name(line).map(str::to_owned))
            .collect()
    }

    pub async fn size(&self, remote: &str, stop: impl Future<Output = ()>) -> Result<Size, Error> {
        let output = self
            .run(
                ["size", "--json", "--", remote],
                4096,
                METADATA_TIMEOUT,
                stop,
            )
            .await?;
        serde_json::from_slice(&output).map_err(|_| Error::InvalidJson)
    }

    pub async fn list(
        &self,
        remote: &str,
        pattern: &str,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<Entry>, Error> {
        let output = self
            .run(
                [
                    "lsjson",
                    "--recursive",
                    "--files-only",
                    "--no-modtime",
                    "--no-mimetype",
                    "--include",
                    pattern,
                    "--",
                    remote,
                ],
                MAX_LIST_BYTES,
                METADATA_TIMEOUT,
                stop,
            )
            .await?;
        serde_json::from_slice(&output).map_err(|_| Error::InvalidJson)
    }

    pub async fn stat(&self, remote: &str, stop: impl Future<Output = ()>) -> Result<Entry, Error> {
        let output = self
            .run(
                [
                    "lsjson",
                    "--stat",
                    "--no-modtime",
                    "--no-mimetype",
                    "--",
                    remote,
                ],
                4096,
                METADATA_TIMEOUT,
                stop,
            )
            .await?;
        serde_json::from_slice(&output).map_err(|_| Error::InvalidJson)
    }

    pub async fn read_small(
        &self,
        remote: &str,
        limit: usize,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<u8>, Error> {
        self.run(
            ["cat", "--count", &(limit + 1).to_string(), "--", remote],
            limit,
            METADATA_TIMEOUT,
            stop,
        )
        .await
    }

    pub async fn copy_file(
        &self,
        remote: &str,
        target: &Path,
        max_bytes: u64,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        self.copy("copyto", &[], remote, target, max_bytes, stop)
            .await
    }

    pub async fn copy_directory(
        &self,
        remote: &str,
        target: &Path,
        max_bytes: u64,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        self.copy(
            "copy",
            &["--create-empty-src-dirs"],
            remote,
            target,
            max_bytes,
            stop,
        )
        .await
    }

    async fn copy(
        &self,
        verb: &str,
        flags: &[&str],
        remote: &str,
        target: &Path,
        max_bytes: u64,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let max_bytes = format!("{}B", max_bytes + 1);
        self.run(
            [verb, "--disable-http2", "--max-transfer", &max_bytes]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["--", remote])
                .map(OsStr::new)
                .chain([target.as_os_str()]),
            0,
            TRANSFER_TIMEOUT,
            stop,
        )
        .await
        .map(|_| ())
    }

    async fn run(
        &self,
        args: impl IntoIterator<Item: AsRef<OsStr>>,
        limit: usize,
        deadline: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<u8>, Error> {
        let mut child = Command::new(self.bin)
            .env_clear()
            .arg("--config")
            .arg(self.config)
            .args(["--retries", "1"])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Error::Command)?;

        let result = tokio::select! {
            biased;
            () = stop => Err(Error::Cancelled),
            result = timeout(deadline, read_output(&mut child, limit)) => result.unwrap_or(Err(Error::Timeout)),
        };
        if result.is_err() {
            // The caller can release its config and output guards only after the process is reaped.
            let _ = child.kill().await;
        }
        result
    }
}

fn directory_name(line: &str) -> Result<&str, Error> {
    let mut rest = line;
    let [size, _, _, count] = [(); 4].map(|()| {
        let value = rest.trim_start_matches([' ', '\t']);
        let end = value.find([' ', '\t']).unwrap_or(value.len());
        rest = &value[end..];
        &value[..end]
    });
    // lsd puts one separator after the count. Preserve any whitespace in the name.
    let name = rest.strip_prefix(' ').ok_or(Error::InvalidListing)?;
    if size.parse::<i64>().is_err() || count.parse::<i64>().is_err() || name.is_empty() {
        return Err(Error::InvalidListing);
    }
    Ok(name)
}

async fn read_output(child: &mut Child, limit: usize) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    let stdout = child.stdout.take().ok_or(Error::Command)?;
    stdout
        .take((limit + 1) as u64)
        .read_to_end(&mut output)
        .await
        .map_err(|_| Error::Command)?;
    if output.len() > limit {
        return Err(Error::OutputLimit);
    }
    if !child.wait().await.map_err(|_| Error::Command)?.success() {
        return Err(Error::Command);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lsd_preserves_full_name_after_metadata() {
        assert_eq!(
            directory_name("   -1 2000-01-01 00:00:00        -1 20261127-1458").unwrap(),
            "20261127-1458"
        );
        assert_eq!(
            directory_name("  512 2026-11-27 14:58:02    3 build with spaces").unwrap(),
            "build with spaces"
        );
        assert_eq!(
            directory_name("  512 2026-11-27 14:58:02    3  leading").unwrap(),
            " leading"
        );
        for invalid in [
            "",
            "bad row",
            "-1 2000-01-01 00:00:00 -1",
            "oops 2000-01-01 00:00:00 2 a",
        ] {
            assert!(matches!(
                directory_name(invalid),
                Err(Error::InvalidListing)
            ));
        }
    }
}
