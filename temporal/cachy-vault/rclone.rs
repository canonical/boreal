use std::{
    env,
    ffi::OsStr,
    fmt,
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::{Duration, Instant},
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
const MAX_DIAGNOSTIC_BYTES: u64 = 8 * 1024;

pub fn configured_https_proxy() -> io::Result<Option<String>> {
    env::var_os("BOREAL_EGRESS_PROXY")
        .as_deref()
        .map(https_proxy_url)
        .transpose()
}

fn https_proxy_url(value: &OsStr) -> io::Result<String> {
    value
        .to_str()
        .and_then(|value| value.parse::<SocketAddrV4>().ok())
        .filter(|address| *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0)
        .map(|address| format!("http://{address}"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "BOREAL_EGRESS_PROXY must be a loopback address (127.0.0.1) and a nonzero port",
            )
        })
}

#[derive(Debug)]
pub struct Error {
    operation: Operation,
    kind: Kind,
}

impl Error {
    pub fn is_cancelled(&self) -> bool {
        matches!(self.kind, Kind::Cancelled)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rclone {}: ", self.operation.label())?;
        match self.kind {
            Kind::Cancelled => f.write_str("cancelled"),
            Kind::Timeout => f.write_str("OEM share operation timed out"),
            Kind::OutputLimit => f.write_str("OEM share response exceeded the size limit"),
            Kind::Spawn(kind) => write!(f, "could not start process ({kind})"),
            Kind::Read(kind) => write!(f, "could not read process output ({kind})"),
            Kind::Wait(kind) => write!(f, "could not wait for process ({kind})"),
            Kind::Exit(status, hint) => {
                write!(f, "{status}")?;
                if let Some(hint) = hint {
                    write!(f, "; possible {}", hint.label())?;
                }
                Ok(())
            }
            Kind::InvalidJson => f.write_str("invalid metadata"),
            Kind::InvalidListing => f.write_str("invalid directory listing"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Operation {
    ListDirectories,
    ListFiles,
    Stat,
    Size,
    ReadMarker,
    Copy(Transfer),
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::ListDirectories => "lsd (list build directories)",
            Self::ListFiles => "lsjson (list files)",
            Self::Stat => "lsjson (stat source)",
            Self::Size => "size (measure build)",
            Self::ReadMarker => "cat (read latest marker)",
            Self::Copy(Transfer::File) => "copyto (copy ISO)",
            Self::Copy(Transfer::Directory) => "copy (copy build directory)",
        }
    }

    fn error(self, kind: Kind) -> Error {
        Error {
            operation: self,
            kind,
        }
    }

    fn json<'a, T: Deserialize<'a>>(self, output: &'a [u8]) -> Result<T, Error> {
        serde_json::from_slice(output).map_err(|_| self.error(Kind::InvalidJson))
    }
}

#[derive(Clone, Copy, Debug)]
enum Transfer {
    File,
    Directory,
}

#[derive(Debug)]
enum Kind {
    Cancelled,
    Timeout,
    OutputLimit,
    Spawn(io::ErrorKind),
    Read(io::ErrorKind),
    Wait(io::ErrorKind),
    Exit(ExitStatus, Option<Hint>),
    InvalidJson,
    InvalidListing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hint {
    RemoteConfig,
    Dns,
    Connectivity,
    Timeout,
    Tls,
    Authorization,
}

impl Hint {
    fn label(self) -> &'static str {
        match self {
            Self::RemoteConfig => "missing named remote in the vault config",
            Self::Dns => "DNS resolution failure (check vault egress)",
            Self::Connectivity => "network connection failure (check vault egress)",
            Self::Timeout => "network timeout (check vault egress)",
            Self::Tls => "TLS failure",
            Self::Authorization => "credential or remote permission failure",
        }
    }

    fn classify(stderr: &[u8]) -> Option<Self> {
        // rclone can include URLs and credentials in stderr. Only emit fixed hints.
        let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
        [
            (
                Self::RemoteConfig,
                &["didn't find section in config file"][..],
            ),
            (
                Self::Dns,
                &["no such host", "temporary failure in name resolution"],
            ),
            (
                Self::Connectivity,
                &[
                    "network is unreachable",
                    "no route to host",
                    "connection refused",
                ],
            ),
            (
                Self::Timeout,
                &[
                    "i/o timeout",
                    "context deadline exceeded",
                    "tls handshake timeout",
                ],
            ),
            (Self::Tls, &["x509:", "tls:"]),
            (
                Self::Authorization,
                &[
                    "401 unauthorized",
                    "403 forbidden",
                    "status code: 401",
                    "status code: 403",
                    "invalid_grant",
                ],
            ),
        ]
        .into_iter()
        .find_map(|(hint, patterns)| {
            patterns
                .iter()
                .any(|pattern| text.contains(pattern))
                .then_some(hint)
        })
    }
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
    run_id: &'a str,
    https_proxy: Option<&'a str>,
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

    pub fn new(
        bin: &'a Path,
        config: &'a Path,
        run_id: Option<&'a str>,
        https_proxy: Option<&'a str>,
    ) -> Self {
        Self {
            bin,
            config,
            run_id: run_id.unwrap_or("unknown"),
            https_proxy,
        }
    }

    pub async fn list_directories(
        &self,
        remote: &str,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<String>, Error> {
        let operation = Operation::ListDirectories;
        let output = self
            .run(
                operation,
                ["lsd", "--", remote],
                MAX_LIST_BYTES,
                METADATA_TIMEOUT,
                stop,
            )
            .await?;
        let invalid = || operation.error(Kind::InvalidListing);
        let text = std::str::from_utf8(&output).map_err(|_| invalid())?;
        text.lines()
            .map(|line| directory_name(line).map(str::to_owned).ok_or_else(invalid))
            .collect()
    }

    pub async fn size(&self, remote: &str, stop: impl Future<Output = ()>) -> Result<Size, Error> {
        let operation = Operation::Size;
        let output = self
            .run(
                operation,
                ["size", "--json", "--", remote],
                4096,
                METADATA_TIMEOUT,
                stop,
            )
            .await?;
        operation.json(&output)
    }

    pub async fn list(
        &self,
        remote: &str,
        pattern: &str,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<Entry>, Error> {
        let operation = Operation::ListFiles;
        let output = self
            .run(
                operation,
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
        operation.json(&output)
    }

    pub async fn stat(&self, remote: &str, stop: impl Future<Output = ()>) -> Result<Entry, Error> {
        let operation = Operation::Stat;
        let output = self
            .run(
                operation,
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
        operation.json(&output)
    }

    pub async fn read_small(
        &self,
        remote: &str,
        limit: usize,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<u8>, Error> {
        self.run(
            Operation::ReadMarker,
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
        self.copy(Transfer::File, remote, target, max_bytes, stop)
            .await
    }

    pub async fn copy_directory(
        &self,
        remote: &str,
        target: &Path,
        max_bytes: u64,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        self.copy(Transfer::Directory, remote, target, max_bytes, stop)
            .await
    }

    async fn copy(
        &self,
        transfer: Transfer,
        remote: &str,
        target: &Path,
        max_bytes: u64,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let (verb, flags): (_, &[_]) = match transfer {
            Transfer::File => ("copyto", &[]),
            Transfer::Directory => ("copy", &["--create-empty-src-dirs"]),
        };
        let max_bytes = format!("{}B", max_bytes + 1);
        self.run(
            Operation::Copy(transfer),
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
        operation: Operation,
        args: impl IntoIterator<Item: AsRef<OsStr>>,
        limit: usize,
        deadline: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<Vec<u8>, Error> {
        let start = Instant::now();
        let run_id = self.run_id;
        let label = operation.label();
        eprintln!("workflow_run_id={run_id} rclone {label}: starting");
        let mut command = Command::new(self.bin);
        command.env_clear();
        // Use the service's private listener without inheriting proxy overrides or credentials.
        if let Some(proxy) = self.https_proxy {
            command.env("HTTPS_PROXY", proxy);
        }
        let child = command
            .arg("--config")
            .arg(self.config)
            .args(["--retries", "1", "--log-level", "ERROR"])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn();

        let result = match child {
            Err(error) => Err(Kind::Spawn(error.kind())),
            Ok(mut child) => {
                let result = tokio::select! {
                    biased;
                    () = stop => Err(Kind::Cancelled),
                    result = timeout(deadline, read_output(&mut child, limit)) => result.unwrap_or(Err(Kind::Timeout)),
                };
                if result.is_err() {
                    // Reap before the caller releases the staged config and output guards.
                    let _ = child.kill().await;
                }
                result
            }
        };
        let elapsed = start.elapsed().as_millis();
        match result.map_err(|kind| operation.error(kind)) {
            Ok(output) => {
                eprintln!("workflow_run_id={run_id} rclone {label}: finished ({elapsed} ms)");
                Ok(output)
            }
            Err(error) => {
                eprintln!("workflow_run_id={run_id} {error} ({elapsed} ms)");
                Err(error)
            }
        }
    }
}

fn directory_name(line: &str) -> Option<&str> {
    let mut rest = line;
    let [size, _, _, count] = [(); 4].map(|()| {
        let value = rest.trim_start_matches([' ', '\t']);
        let end = value.find([' ', '\t']).unwrap_or(value.len());
        rest = &value[end..];
        &value[..end]
    });
    // lsd puts one separator after the count. Preserve any whitespace in the name.
    let name = rest.strip_prefix(' ')?;
    (size.parse::<i64>().is_ok() && count.parse::<i64>().is_ok() && !name.is_empty())
        .then_some(name)
}

async fn read_output(child: &mut Child, limit: usize) -> Result<Vec<u8>, Kind> {
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let (output, diagnostic) = tokio::try_join!(
        async {
            let mut output = Vec::new();
            stdout
                .take((limit + 1) as u64)
                .read_to_end(&mut output)
                .await
                .map_err(|error| Kind::Read(error.kind()))?;
            if output.len() > limit {
                return Err(Kind::OutputLimit);
            }
            Ok(output)
        },
        async {
            let mut diagnostic = Vec::new();
            (&mut stderr)
                .take(MAX_DIAGNOSTIC_BYTES)
                .read_to_end(&mut diagnostic)
                .await
                .map_err(|error| Kind::Read(error.kind()))?;
            // Drain the remainder so even a noisy subprocess cannot block on stderr.
            tokio::io::copy(&mut stderr, &mut tokio::io::sink())
                .await
                .map_err(|error| Kind::Read(error.kind()))?;
            Ok(diagnostic)
        },
    )?;
    let status = child
        .wait()
        .await
        .map_err(|error| Kind::Wait(error.kind()))?;
    if !status.success() {
        return Err(Kind::Exit(status, Hint::classify(&diagnostic)));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_https_proxy_requires_an_explicit_local_listener() {
        assert_eq!(
            https_proxy_url(OsStr::new("127.0.0.1:18080")).unwrap(),
            "http://127.0.0.1:18080"
        );
        for invalid in [
            "",
            "127.0.0.1:0",
            "192.0.2.10:18080",
            "http://127.0.0.1:18080",
        ] {
            assert_eq!(
                https_proxy_url(OsStr::new(invalid)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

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
            assert_eq!(directory_name(invalid), None);
        }
    }

    #[test]
    fn test_diagnostics_render_only_fixed_hints() {
        use std::os::unix::process::ExitStatusExt;

        for (stderr, hint) in [
            ("lookup test.invalid: NO SUCH HOST", Some(Hint::Dns)),
            ("dial tcp: network is unreachable", Some(Hint::Connectivity)),
            ("GET: context deadline exceeded", Some(Hint::Timeout)),
            (
                "x509: certificate signed by unknown authority",
                Some(Hint::Tls),
            ),
            ("HTTP 403 Forbidden", Some(Hint::Authorization)),
            (
                "didn't find section in config file",
                Some(Hint::RemoteConfig),
            ),
            ("unexpected backend error", None),
        ] {
            let diagnostic = format!("https://test.invalid/?token=PRIVATE {stderr}");
            assert_eq!(Hint::classify(diagnostic.as_bytes()), hint);
            let error =
                Operation::ListDirectories.error(Kind::Exit(ExitStatus::from_raw(1 << 8), hint));
            let rendered = error.to_string();
            assert!(rendered.starts_with("rclone lsd (list build directories): exit status: 1"));
            assert!(!rendered.contains("test.invalid") && !rendered.contains("PRIVATE"));
        }
    }
}
