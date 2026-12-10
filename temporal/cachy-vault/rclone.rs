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
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(55 * 60);
const MAX_TRANSFER_HEADROOM: u64 = 512 * 1024 * 1024;
const MAX_LIST_BYTES: usize = 512 * 1024;
const MAX_LOG_LINE_BYTES: usize = 16 * 1024;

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
    progress: Option<Snapshot>,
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
        }?;
        if let Some(last) = self.progress {
            write!(f, "; last progress: {last}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Operation {
    ListDirectories,
    Stat,
    Size,
    CopyDirectory,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::ListDirectories => "lsd (list build directories)",
            Self::Stat => "lsjson (stat source)",
            Self::Size => "size (measure build)",
            Self::CopyDirectory => "copy (copy build directory)",
        }
    }

    fn error(self, kind: Kind) -> Error {
        Error {
            operation: self,
            kind,
            progress: None,
        }
    }

    fn json<'a, T: Deserialize<'a>>(self, output: &'a [u8]) -> Result<T, Error> {
        serde_json::from_slice(output).map_err(|_| self.error(Kind::InvalidJson))
    }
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
    Interrupted,
    Http,
    TransferLimit,
    LocalWrite,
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
            Self::Interrupted => "interrupted transfer",
            Self::Http => "HTTP server or proxy error",
            Self::TransferLimit => "transfer limit reached",
            Self::LocalWrite => "local write failure (check spool capacity and permissions)",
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
            (
                Self::Interrupted,
                &["unexpected eof", "connection reset by peer", "broken pipe"],
            ),
            (
                Self::Http,
                &[
                    "404 not found",
                    "416 requested range not satisfiable",
                    "416 range not satisfiable",
                    "429 too many requests",
                    "500 internal server error",
                    "502 bad gateway",
                    "503 service unavailable",
                    "504 gateway timeout",
                ],
            ),
            (
                Self::TransferLimit,
                &["max transfer limit", "maximum transfer limit"],
            ),
            (
                Self::LocalWrite,
                &[
                    "no space left on device",
                    "disk quota exceeded",
                    "read-only file system",
                    "file too large",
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
struct Stat {
    is_dir: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct Size {
    pub count: u64,
    pub bytes: u64,
    #[serde(default)]
    pub sizeless: u64,
}

pub struct Progress {
    total: Size,
    latest: Mutex<Option<Snapshot>>,
}

impl Progress {
    pub fn new(total: Size) -> Self {
        Self {
            total,
            latest: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        *self.latest.lock().expect("progress lock poisoned")
    }

    fn update(&self, sample: Sample) -> Snapshot {
        let snapshot = Snapshot {
            bytes: sample.bytes,
            files: sample.transfers,
            total: self.total,
            rate: sample.speed as u64,
        };
        *self.latest.lock().expect("progress lock poisoned") = Some(snapshot);
        snapshot
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    bytes: u64,
    files: u64,
    total: Size,
    rate: u64,
}

impl fmt::Display for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} / {}", Bytes(self.bytes), Bytes(self.total.bytes))?;
        if self.total.bytes != 0 {
            let percent = 100.0 * self.bytes as f64 / self.total.bytes as f64;
            write!(f, " ({percent:.1}%)")?;
        }
        write!(
            f,
            " · {}/{} files · {}/s",
            self.files,
            self.total.count,
            Bytes(self.rate)
        )
    }
}

struct Bytes(u64);

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (divisor, suffix) in [(1_000_000_000, "GB"), (1_000_000, "MB"), (1_000, "KB")] {
            if self.0 >= divisor {
                let amount = self.0 as f64 / divisor as f64;
                let decimals = if amount >= 100.0 {
                    0
                } else if amount >= 10.0 {
                    1
                } else {
                    2
                };
                return write!(f, "{amount:.decimals$} {suffix}");
            }
        }
        write!(f, "{} B", self.0)
    }
}

#[derive(Deserialize)]
struct Sample {
    bytes: u64,
    speed: f64,
    transfers: u64,
}

#[derive(Deserialize)]
struct Log {
    stats: Option<Sample>,
    msg: Option<String>,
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
                None,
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
                None,
            )
            .await?;
        operation.json(&output)
    }

    pub async fn is_directory(
        &self,
        remote: &str,
        stop: impl Future<Output = ()>,
    ) -> Result<bool, Error> {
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
                None,
            )
            .await?;
        operation.json::<Stat>(&output).map(|stat| stat.is_dir)
    }

    pub async fn copy_directory(
        &self,
        remote: &str,
        target: &Path,
        progress: &Progress,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let max_bytes = format!("{}B", transfer_budget(progress.total.bytes));
        self.run(
            Operation::CopyDirectory,
            [
                "copy",
                "--disable-http2",
                "--max-transfer",
                &max_bytes,
                "--use-json-log",
                "--stats",
                "10s",
                "--stats-log-level",
                "ERROR",
                "--create-empty-src-dirs",
                "--",
                remote,
            ]
            .into_iter()
            .map(OsStr::new)
            .chain([target.as_os_str()]),
            0,
            TRANSFER_TIMEOUT,
            stop,
            Some(progress),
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
        progress: Option<&Progress>,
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
                    result = timeout(deadline, read_output(&mut child, limit, run_id, progress)) => result.unwrap_or(Err(Kind::Timeout)),
                };
                if result.is_err() {
                    // Reap before the caller releases the staged config and output guards.
                    let _ = child.kill().await;
                }
                result
            }
        };
        let elapsed = start.elapsed().as_millis();
        match result {
            Ok(output) => {
                eprintln!("workflow_run_id={run_id} rclone {label}: finished ({elapsed} ms)");
                Ok(output)
            }
            Err(kind) => {
                let mut error = operation.error(kind);
                error.progress = progress.and_then(Progress::snapshot);
                eprintln!("workflow_run_id={run_id} {error} ({elapsed} ms)");
                Err(error)
            }
        }
    }
}

fn transfer_budget(bytes: u64) -> u64 {
    // rclone caps cumulative traffic, not the size of the tree we publish.
    bytes.saturating_add((bytes / 10).clamp(1, MAX_TRANSFER_HEADROOM))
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

async fn read_output(
    child: &mut Child,
    limit: usize,
    run_id: &str,
    progress: Option<&Progress>,
) -> Result<Vec<u8>, Kind> {
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let (output, hint) = tokio::try_join!(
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
        read_diagnostics(stderr, run_id, progress),
    )?;
    let status = child
        .wait()
        .await
        .map_err(|error| Kind::Wait(error.kind()))?;
    if !status.success() {
        return Err(Kind::Exit(status, hint));
    }
    Ok(output)
}

async fn read_diagnostics(
    stderr: impl AsyncRead + Unpin,
    run_id: &str,
    progress: Option<&Progress>,
) -> Result<Option<Hint>, Kind> {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::with_capacity(MAX_LOG_LINE_BYTES + 1);
    let mut discard = false;
    let mut hint = None;
    loop {
        line.clear();
        if (&mut stderr)
            .take(MAX_LOG_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| Kind::Read(error.kind()))?
            == 0
        {
            return Ok(hint);
        }
        // Drain oversized lines in bounded chunks without parsing a suffix as a new record.
        let skip = discard || line.len() > MAX_LOG_LINE_BYTES;
        discard = !line.ends_with(b"\n");
        if skip {
            continue;
        }
        if let Some(progress) = progress
            && let Ok(log) = serde_json::from_slice::<Log>(&line)
        {
            if let Some(sample) = log.stats {
                let snapshot = progress.update(sample);
                eprintln!("workflow_run_id={run_id} rclone copy progress: {snapshot}");
            } else if let Some(message) = log.msg {
                hint = Hint::classify(message.as_bytes()).or(hint);
            }
        } else {
            hint = Hint::classify(&line).or(hint);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transfer_budget_allows_bounded_overhead() {
        let gib = 1024 * 1024 * 1024;
        for (size, budget) in [(0, 1), (1024, 1126), (32 * gib, 32 * gib + gib / 2)] {
            assert_eq!(transfer_budget(size), budget);
        }
    }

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
            ("read: unexpected EOF", Some(Hint::Interrupted)),
            ("GET: 502 Bad Gateway", Some(Hint::Http)),
            ("max transfer limit reached", Some(Hint::TransferLimit)),
            ("write: no space left on device", Some(Hint::LocalWrite)),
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

    #[tokio::test]
    async fn test_progress_recovers_after_oversized_and_malformed_records() {
        let progress = Progress::new(Size {
            count: 6,
            bytes: 6_810_940_675,
            sizeless: 0,
        });
        let mut input = br#"{"stats":{"bytes":203054339,"speed":5931192,"transfers":2,"totalBytes":1024,"totalTransfers":3}}
"#
        .to_vec();
        input.resize(input.len() + MAX_LOG_LINE_BYTES + 1, b'x');
        input.extend_from_slice(
            br#"{"stats":{"bytes":9999,"speed":1,"transfers":1}}
{"stats":{"bytes":"invalid","speed":1,"transfers":3}}
{"msg":"remote file: unexpected EOF"}"#,
        );
        let hint = read_diagnostics(input.as_slice(), "test-run", Some(&progress))
            .await
            .unwrap();
        assert_eq!(hint, Some(Hint::Interrupted));
        assert_eq!(
            progress.snapshot().unwrap().to_string(),
            "203 MB / 6.81 GB (3.0%) · 2/6 files · 5.93 MB/s"
        );
    }

    #[test]
    fn test_zero_byte_build_reports_file_progress_without_a_percentage() {
        let total = Size {
            count: 2,
            bytes: 0,
            sizeless: 0,
        };
        let progress = Progress::new(total).update(Sample {
            bytes: 0,
            speed: 0.0,
            transfers: 1,
        });
        assert_eq!(progress.to_string(), "0 B / 0 B · 1/2 files · 0 B/s");
    }
}
