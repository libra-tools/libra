//! Long-running Git `filter.<driver>.process` v2 pkt-line filter client
//! (`CSR2-06` / `#705`).
//!
//! Implements Git's `git-filter-client` / `git-filter-server` version 2
//! pkt-line protocol over stdin/stdout pipes:
//! - Capability negotiation (`clean`, `smudge`, `delay`)
//! - Immediate `clean` and `smudge` requests
//! - Delayed checkout (`can-delay=1` -> `status=delayed`) and
//!   `command=list_available_blobs` drain loop
//! - Bounded pkt-line and payload accumulation (rejecting oversized/malformed
//!   frames fail-closed without OOM)
//! - Clean child process shutdown & reaping (closing stdin, bounded wait,
//!   forced termination fallback so zero zombies leak)
//! - Dual-backend (`SQLite` & `Redb`) `filter.<driver>.process` and
//!   `filter.<driver>.required` configuration lookup via cascaded config.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

use thiserror::Error;

/// Maximum total length of a single Git pkt-line (including 4-byte hex header).
pub const MAX_PKT_LEN: usize = 65_520;
/// Maximum payload bytes inside a single Git pkt-line (`MAX_PKT_LEN - 4`).
pub const MAX_PKT_DATA: usize = MAX_PKT_LEN - 4;
/// Maximum number of header lines permitted in a single pkt-line header block.
const MAX_HEADER_LINES: usize = 64;
/// Maximum total payload bytes accepted from a filter response for one file.
pub const MAX_FILTER_OUTPUT_BYTES: usize = 128 * 1024 * 1024;
/// Maximum number of paths accepted in a single `list_available_blobs` reply.
const MAX_AVAILABLE_BLOBS: usize = 1_000_000;
/// Maximum cumulative pathname bytes accepted in a single `list_available_blobs` reply.
pub const MAX_AVAILABLE_PATHS_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Maximum drain iterations before declaring a stalled/looping filter.
const MAX_DRAIN_ITERATIONS: usize = 100_000;
/// Bounded grace period waiting for a filter process to exit after stdin EOF.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Errors returned by the `filter.<driver>.process` client.
#[derive(Debug, Error)]
pub enum FilterProcessError {
    #[error("failed to read config for filter driver '{driver}': {detail}")]
    Config { driver: String, detail: String },
    #[error("failed to spawn filter process '{command}': {source}")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },
    #[error("filter process I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("filter process protocol error: {0}")]
    Protocol(String),
    #[error("filter process output exceeded maximum allowed size ({limit} bytes)")]
    OutputLimitExceeded { limit: usize },
    #[error("filter process aborted for driver '{driver}': {detail}")]
    Aborted { driver: String, detail: String },
    #[error("filter process exited with non-zero status {status} for driver '{driver}'")]
    NonZeroExit { driver: String, status: String },
}

/// Configuration for a `filter.<driver>` external long-running filter process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterDriverConfig {
    /// Driver name from `.gitattributes` `filter=<driver>`.
    pub driver: String,
    /// Shell command string from `filter.<driver>.process`.
    pub process: String,
    /// Fail-closed flag from `filter.<driver>.required` (defaults to `false`).
    pub required: bool,
}

/// Result of a single `smudge` request sent to a filter process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmudgeOutcome {
    /// Filtered payload returned immediately.
    Immediate(Vec<u8>),
    /// Filter accepted `can-delay=1` and responded with `status=delayed`.
    Delayed,
    /// Filter rejected this single file (`status=error`) while staying alive.
    Rejected(String),
}

/// Negotiated capabilities advertised by the filter server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilterCapabilities {
    pub clean: bool,
    pub smudge: bool,
    pub delay: bool,
}

/// Read `filter.<driver>.process` and `filter.<driver>.required` via cascaded
/// config (honoring `-c` overrides and local/global/system scopes identically
/// on SQLite and pure-Redb).
pub async fn load_filter_driver_config(
    driver: &str,
) -> Result<Option<FilterDriverConfig>, FilterProcessError> {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
    };

    if driver.is_empty() {
        return Ok(None);
    }
    let process_key = format!("filter.{driver}.process");
    let raw_process =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, &process_key)
            .await
            .map_err(|err| FilterProcessError::Config {
                driver: driver.to_string(),
                detail: err.to_string(),
            })?;
    let Some(process) = raw_process.filter(|cmd| !cmd.trim().is_empty()) else {
        return Ok(None);
    };

    let required_key = format!("filter.{driver}.required");
    let required =
        match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, &required_key)
            .await
            .map_err(|err| FilterProcessError::Config {
                driver: driver.to_string(),
                detail: err.to_string(),
            })? {
            Some(val) => parse_git_config_bool(&val).ok_or_else(|| FilterProcessError::Config {
                driver: driver.to_string(),
                detail: format!("bad boolean config value '{val}' for '{required_key}'"),
            })?,
            None => false,
        };

    Ok(Some(FilterDriverConfig {
        driver: driver.to_string(),
        process,
        required,
    }))
}

/// A live long-running `filter.<driver>.process` child speaking Git filter v2.
pub struct FilterProcess {
    driver: String,
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    capabilities: FilterCapabilities,
    aborted: bool,
    reaped: bool,
    max_output_bytes: usize,
    max_available_paths_bytes: usize,
}

impl FilterProcess {
    /// Spawn a filter process via the platform shell (`/bin/sh -c` on Unix,
    /// `cmd.exe /V:OFF /S /C` on Windows) with `workdir` as its current
    /// directory and perform the Git filter v2 handshake.
    pub fn spawn(
        driver: impl Into<String>,
        command: &str,
        workdir: &Path,
    ) -> Result<Self, FilterProcessError> {
        Self::spawn_with_limit(driver, command, workdir, MAX_FILTER_OUTPUT_BYTES)
    }

    /// Spawn a filter process with a custom per-file output size limit (useful
    /// for deterministic bounded-read tests).
    pub fn spawn_with_limit(
        driver: impl Into<String>,
        command: &str,
        workdir: &Path,
        max_output_bytes: usize,
    ) -> Result<Self, FilterProcessError> {
        let driver = driver.into();
        let mut cmd = build_shell_command(command).map_err(|source| FilterProcessError::Spawn {
            command: command.to_string(),
            source,
        })?;
        let workdir = filter_process_workdir(workdir);
        cmd.current_dir(&workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd.spawn().map_err(|source| FilterProcessError::Spawn {
            command: command.to_string(),
            source,
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            FilterProcessError::Protocol("failed to capture filter process stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            FilterProcessError::Protocol("failed to capture filter process stdout".to_string())
        })?;

        let mut proc = Self {
            driver,
            child,
            stdin: Some(BufWriter::new(stdin)),
            stdout: BufReader::new(stdout),
            capabilities: FilterCapabilities::default(),
            aborted: false,
            reaped: false,
            max_output_bytes,
            max_available_paths_bytes: MAX_AVAILABLE_PATHS_TOTAL_BYTES,
        };

        if let Err(err) = proc.perform_handshake() {
            proc.aborted = true;
            proc.terminate_now();
            return Err(err);
        }

        Ok(proc)
    }

    /// Return the negotiated server capabilities.
    pub const fn capabilities(&self) -> FilterCapabilities {
        self.capabilities
    }

    /// Return `true` if this filter process aborted or encountered a fatal error.
    pub const fn is_aborted(&self) -> bool {
        self.aborted
    }

    #[cfg(all(test, unix))]
    fn set_max_available_paths_bytes(&mut self, limit: usize) {
        self.max_available_paths_bytes = limit;
    }

    fn perform_handshake(&mut self) -> Result<(), FilterProcessError> {
        // 1. Welcome + version negotiation.
        self.write_pkt_line(b"git-filter-client\n")?;
        self.write_pkt_line(b"version=2\n")?;
        self.write_flush()?;

        let welcome = self.read_header_lines()?;
        let has_welcome = welcome.iter().any(|line| line == "git-filter-server");
        let has_version = welcome.iter().any(|line| line == "version=2");
        if !has_welcome || !has_version {
            return Err(FilterProcessError::Protocol(format!(
                "invalid handshake response from filter '{}': {:?}",
                self.driver, welcome
            )));
        }

        // 2. Capability negotiation.
        self.write_pkt_line(b"capability=clean\n")?;
        self.write_pkt_line(b"capability=smudge\n")?;
        self.write_pkt_line(b"capability=delay\n")?;
        self.write_flush()?;

        let cap_lines = self.read_header_lines()?;
        let mut caps = FilterCapabilities::default();
        for line in cap_lines {
            match line.as_str() {
                "capability=clean" => caps.clean = true,
                "capability=smudge" => caps.smudge = true,
                "capability=delay" => caps.delay = true,
                other if other.starts_with("capability=") => {
                    // Ignore unknown optional capabilities advertised by server.
                }
                other => {
                    return Err(FilterProcessError::Protocol(format!(
                        "unexpected capability header '{other}' from filter '{}'",
                        self.driver
                    )));
                }
            }
        }
        self.capabilities = caps;
        Ok(())
    }

    /// Send a `command=clean` request and return the cleaned bytes.
    pub fn clean(&mut self, pathname: &str, input: &[u8]) -> Result<Vec<u8>, FilterProcessError> {
        if self.aborted {
            return Err(FilterProcessError::Aborted {
                driver: self.driver.clone(),
                detail: "filter process previously aborted".to_string(),
            });
        }
        if !self.capabilities.clean {
            return Err(FilterProcessError::Protocol(format!(
                "filter '{}' does not advertise capability=clean",
                self.driver
            )));
        }
        validate_header_value("pathname", pathname)?;

        let result = (|| -> Result<Vec<u8>, FilterProcessError> {
            self.write_pkt_line(b"command=clean\n")?;
            self.write_pkt_line(format!("pathname={pathname}\n").as_bytes())?;
            self.write_flush()?;
            self.write_payload(input)?;

            let headers = self.read_header_map()?;
            let status = headers.get("status").map(String::as_str).unwrap_or("");
            match status {
                "success" => {
                    let data = self.read_payload()?;
                    let trailing = self.read_header_map()?;
                    let final_status = trailing
                        .get("status")
                        .map(String::as_str)
                        .unwrap_or("success");
                    match final_status {
                        "success" | "" => Ok(data),
                        "error" => Err(FilterProcessError::Protocol(format!(
                            "filter '{}' reported status=error for clean '{pathname}'",
                            self.driver
                        ))),
                        "abort" => {
                            self.aborted = true;
                            Err(FilterProcessError::Aborted {
                                driver: self.driver.clone(),
                                detail: format!("aborted during clean '{pathname}'"),
                            })
                        }
                        other => {
                            self.aborted = true;
                            Err(FilterProcessError::Protocol(format!(
                                "unknown trailing status '{other}' from filter '{}'",
                                self.driver
                            )))
                        }
                    }
                }
                "error" => Err(FilterProcessError::Protocol(format!(
                    "filter '{}' reported status=error for clean '{pathname}'",
                    self.driver
                ))),
                "abort" => {
                    self.aborted = true;
                    Err(FilterProcessError::Aborted {
                        driver: self.driver.clone(),
                        detail: format!("aborted during clean '{pathname}'"),
                    })
                }
                other => {
                    self.aborted = true;
                    Err(FilterProcessError::Protocol(format!(
                        "unexpected clean status '{other}' from filter '{}'",
                        self.driver
                    )))
                }
            }
        })();

        if self.aborted {
            self.terminate_now();
        }
        result
    }

    /// Send a `command=smudge` request for `pathname` (optionally permitting
    /// `can-delay=1` when `can_delay` is true and the server negotiated
    /// `capability=delay`).
    pub fn smudge(
        &mut self,
        pathname: &str,
        blob_oid: Option<&str>,
        input: &[u8],
        can_delay: bool,
    ) -> Result<SmudgeOutcome, FilterProcessError> {
        if self.aborted {
            return Err(FilterProcessError::Aborted {
                driver: self.driver.clone(),
                detail: "filter process previously aborted".to_string(),
            });
        }
        if !self.capabilities.smudge {
            return Err(FilterProcessError::Protocol(format!(
                "filter '{}' does not advertise capability=smudge",
                self.driver
            )));
        }
        validate_header_value("pathname", pathname)?;
        if let Some(oid) = blob_oid {
            validate_header_value("blob", oid)?;
        }

        let delay_enabled = can_delay && self.capabilities.delay;
        let result = (|| -> Result<SmudgeOutcome, FilterProcessError> {
            self.write_pkt_line(b"command=smudge\n")?;
            self.write_pkt_line(format!("pathname={pathname}\n").as_bytes())?;
            if let Some(oid) = blob_oid {
                self.write_pkt_line(format!("blob={oid}\n").as_bytes())?;
            }
            if delay_enabled {
                self.write_pkt_line(b"can-delay=1\n")?;
            }
            self.write_flush()?;
            self.write_payload(input)?;

            self.read_smudge_response(pathname, delay_enabled)
        })();

        if let Err(ref err) = result
            && matches!(
                err,
                FilterProcessError::Io(_)
                    | FilterProcessError::Protocol(_)
                    | FilterProcessError::OutputLimitExceeded { .. }
                    | FilterProcessError::Aborted { .. }
            )
        {
            self.aborted = true;
            self.terminate_now();
        }
        result
    }

    /// Query `command=list_available_blobs` to retrieve pathnames ready for
    /// delayed smudge completion.
    pub fn list_available_blobs(&mut self) -> Result<Vec<String>, FilterProcessError> {
        if self.aborted {
            return Err(FilterProcessError::Aborted {
                driver: self.driver.clone(),
                detail: "filter process previously aborted".to_string(),
            });
        }
        if !self.capabilities.delay {
            return Err(FilterProcessError::Protocol(format!(
                "filter '{}' does not advertise capability=delay",
                self.driver
            )));
        }

        let result = (|| -> Result<Vec<String>, FilterProcessError> {
            self.write_pkt_line(b"command=list_available_blobs\n")?;
            self.write_flush()?;

            let mut paths = Vec::new();
            let mut total_path_bytes: usize = 0;
            while let Some(pkt) = self.read_pkt_line()? {
                if paths.len() >= MAX_AVAILABLE_BLOBS {
                    return Err(FilterProcessError::Protocol(format!(
                        "filter '{}' exceeded max available blob list size",
                        self.driver
                    )));
                }
                let line = decode_header_line(&pkt)?;
                let Some(path) = line.strip_prefix("pathname=") else {
                    return Err(FilterProcessError::Protocol(format!(
                        "unexpected list_available_blobs entry '{line}' from filter '{}'",
                        self.driver
                    )));
                };
                if path.is_empty() {
                    return Err(FilterProcessError::Protocol(format!(
                        "empty pathname in list_available_blobs from filter '{}'",
                        self.driver
                    )));
                }
                let next_total = total_path_bytes
                    .checked_add(path.len())
                    .filter(|&total| total <= self.max_available_paths_bytes)
                    .ok_or_else(|| {
                        FilterProcessError::Protocol(format!(
                            "filter '{}' exceeded max available blob pathname bytes ({} bytes)",
                            self.driver, self.max_available_paths_bytes
                        ))
                    })?;
                total_path_bytes = next_total;
                paths.push(path.to_string());
            }

            let trailing = self.read_header_map()?;
            let status = trailing.get("status").map(String::as_str).unwrap_or("");
            match status {
                "success" => Ok(paths),
                "abort" => {
                    self.aborted = true;
                    Err(FilterProcessError::Aborted {
                        driver: self.driver.clone(),
                        detail: "aborted during list_available_blobs".to_string(),
                    })
                }
                other => {
                    self.aborted = true;
                    Err(FilterProcessError::Protocol(format!(
                        "unexpected list_available_blobs status '{other}' from filter '{}'",
                        self.driver
                    )))
                }
            }
        })();

        if result.is_err() {
            self.aborted = true;
            self.terminate_now();
        }
        result
    }

    /// Fetch a previously delayed blob by sending `command=smudge` with an
    /// empty payload flush (Git's delayed-checkout retrieval phase).
    pub fn fetch_delayed_blob(
        &mut self,
        pathname: &str,
        blob_oid: Option<&str>,
    ) -> Result<SmudgeOutcome, FilterProcessError> {
        if self.aborted {
            return Err(FilterProcessError::Aborted {
                driver: self.driver.clone(),
                detail: "filter process previously aborted".to_string(),
            });
        }
        validate_header_value("pathname", pathname)?;
        if let Some(oid) = blob_oid {
            validate_header_value("blob", oid)?;
        }

        let result = (|| -> Result<SmudgeOutcome, FilterProcessError> {
            self.write_pkt_line(b"command=smudge\n")?;
            self.write_pkt_line(format!("pathname={pathname}\n").as_bytes())?;
            if let Some(oid) = blob_oid {
                self.write_pkt_line(format!("blob={oid}\n").as_bytes())?;
            }
            self.write_flush()?;
            // Empty content payload flush.
            self.write_flush()?;

            self.read_smudge_response(pathname, false)
        })();

        if let Err(ref err) = result
            && matches!(
                err,
                FilterProcessError::Io(_)
                    | FilterProcessError::Protocol(_)
                    | FilterProcessError::OutputLimitExceeded { .. }
                    | FilterProcessError::Aborted { .. }
            )
        {
            self.aborted = true;
            self.terminate_now();
        }
        result
    }

    /// Close stdin, wait with a bounded grace period, and reap the filter child.
    /// Returns an error if the process exited with a non-zero status.
    pub fn shutdown(mut self) -> Result<(), FilterProcessError> {
        self.shutdown_inner()
    }

    fn shutdown_inner(&mut self) -> Result<(), FilterProcessError> {
        if self.reaped {
            return Ok(());
        }
        // Dropping stdin closes the pipe and signals EOF to the filter server.
        let _ = self.stdin.take();

        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    if status.success() || self.aborted {
                        return Ok(());
                    }
                    return Err(FilterProcessError::NonZeroExit {
                        driver: self.driver.clone(),
                        status: status.to_string(),
                    });
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = self.child.kill();
                        let status = self.child.wait()?;
                        self.reaped = true;
                        if self.aborted {
                            return Ok(());
                        }
                        return Err(FilterProcessError::NonZeroExit {
                            driver: self.driver.clone(),
                            status: format!("timed out ({status})"),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    self.reaped = true;
                    return Err(FilterProcessError::Io(err));
                }
            }
        }
    }

    fn terminate_now(&mut self) {
        if self.reaped {
            return;
        }
        let _ = self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }

    fn read_smudge_response(
        &mut self,
        pathname: &str,
        allow_delayed: bool,
    ) -> Result<SmudgeOutcome, FilterProcessError> {
        let headers = self.read_header_map()?;
        let status = headers.get("status").map(String::as_str).unwrap_or("");
        match status {
            "delayed" if allow_delayed => Ok(SmudgeOutcome::Delayed),
            "delayed" => Err(FilterProcessError::Protocol(format!(
                "filter '{}' returned status=delayed when can-delay was not enabled for '{pathname}'",
                self.driver
            ))),
            "success" => {
                let data = self.read_payload()?;
                let trailing = self.read_header_map()?;
                let final_status = trailing
                    .get("status")
                    .map(String::as_str)
                    .unwrap_or("success");
                match final_status {
                    "success" | "" => Ok(SmudgeOutcome::Immediate(data)),
                    "error" => Ok(SmudgeOutcome::Rejected(format!(
                        "filter '{}' failed to smudge '{pathname}'",
                        self.driver
                    ))),
                    "abort" => {
                        self.aborted = true;
                        Err(FilterProcessError::Aborted {
                            driver: self.driver.clone(),
                            detail: format!("aborted while smudging '{pathname}'"),
                        })
                    }
                    other => Err(FilterProcessError::Protocol(format!(
                        "unexpected trailing smudge status '{other}' from filter '{}'",
                        self.driver
                    ))),
                }
            }
            "error" => Ok(SmudgeOutcome::Rejected(format!(
                "filter '{}' reported status=error for smudge '{pathname}'",
                self.driver
            ))),
            "abort" => {
                self.aborted = true;
                Err(FilterProcessError::Aborted {
                    driver: self.driver.clone(),
                    detail: format!("aborted for smudge '{pathname}'"),
                })
            }
            other => Err(FilterProcessError::Protocol(format!(
                "unexpected smudge status '{other}' from filter '{}'",
                self.driver
            ))),
        }
    }

    fn write_pkt_line(&mut self, data: &[u8]) -> Result<(), FilterProcessError> {
        if data.len() > MAX_PKT_DATA {
            return Err(FilterProcessError::Protocol(format!(
                "pkt-line payload length {} exceeds maximum {MAX_PKT_DATA}",
                data.len()
            )));
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(FilterProcessError::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "filter stdin already closed",
            )));
        };
        let total = data.len() + 4;
        write!(stdin, "{total:04x}")?;
        stdin.write_all(data)?;
        Ok(())
    }

    fn write_flush(&mut self) -> Result<(), FilterProcessError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(FilterProcessError::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "filter stdin already closed",
            )));
        };
        stdin.write_all(b"0000")?;
        stdin.flush()?;
        Ok(())
    }

    fn write_payload(&mut self, data: &[u8]) -> Result<(), FilterProcessError> {
        for chunk in data.chunks(MAX_PKT_DATA) {
            self.write_pkt_line(chunk)?;
        }
        self.write_flush()
    }

    /// Read one pkt-line. Returns `Ok(None)` on flush packet (`0000`),
    /// `Ok(Some(bytes))` on data packet, or `Err` on EOF/malformed framing.
    fn read_pkt_line(&mut self) -> Result<Option<Vec<u8>>, FilterProcessError> {
        let mut len_buf = [0u8; 4];
        self.stdout.read_exact(&mut len_buf).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                FilterProcessError::Protocol(format!(
                    "unexpected EOF reading pkt-line header from filter '{}'",
                    self.driver
                ))
            } else {
                FilterProcessError::Io(err)
            }
        })?;
        let len_str = std::str::from_utf8(&len_buf).map_err(|_| {
            FilterProcessError::Protocol(format!(
                "non-ASCII pkt-line length prefix from filter '{}'",
                self.driver
            ))
        })?;
        let len = usize::from_str_radix(len_str, 16).map_err(|_| {
            FilterProcessError::Protocol(format!(
                "invalid hex pkt-line length '{len_str}' from filter '{}'",
                self.driver
            ))
        })?;
        if len == 0 {
            return Ok(None);
        }
        if !(4..=MAX_PKT_LEN).contains(&len) {
            return Err(FilterProcessError::Protocol(format!(
                "out-of-range pkt-line length {len} from filter '{}'",
                self.driver
            )));
        }
        let payload_len = len - 4;
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            self.stdout.read_exact(&mut payload).map_err(|err| {
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    FilterProcessError::Protocol(format!(
                        "truncated pkt-line payload from filter '{}'",
                        self.driver
                    ))
                } else {
                    FilterProcessError::Io(err)
                }
            })?;
        }
        Ok(Some(payload))
    }

    fn read_header_lines(&mut self) -> Result<Vec<String>, FilterProcessError> {
        let mut lines = Vec::new();
        loop {
            let Some(pkt) = self.read_pkt_line()? else {
                return Ok(lines);
            };
            if lines.len() >= MAX_HEADER_LINES {
                return Err(FilterProcessError::Protocol(format!(
                    "filter '{}' exceeded maximum header line count ({MAX_HEADER_LINES})",
                    self.driver
                )));
            }
            lines.push(decode_header_line(&pkt)?);
        }
    }

    fn read_header_map(&mut self) -> Result<HashMap<String, String>, FilterProcessError> {
        let lines = self.read_header_lines()?;
        let mut map = HashMap::with_capacity(lines.len());
        for line in lines {
            if let Some((key, value)) = line.split_once('=') {
                map.insert(key.to_string(), value.to_string());
            } else {
                map.insert(line, String::new());
            }
        }
        Ok(map)
    }

    fn read_payload(&mut self) -> Result<Vec<u8>, FilterProcessError> {
        let mut out = Vec::new();
        loop {
            let Some(pkt) = self.read_pkt_line()? else {
                return Ok(out);
            };
            let new_len = out.len().saturating_add(pkt.len());
            if new_len > self.max_output_bytes {
                return Err(FilterProcessError::OutputLimitExceeded {
                    limit: self.max_output_bytes,
                });
            }
            out.extend_from_slice(&pkt);
        }
    }
}

impl Drop for FilterProcess {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.shutdown_inner();
        }
    }
}

/// Manages lazily-spawned `filter.<driver>.process` instances and delayed
/// checkout queues across a single checkout/restore pass.
pub struct FilterCheckoutPool {
    workdir: PathBuf,
    /// Cached driver config lookups (`None` = no `filter.<driver>.process`).
    configs: HashMap<String, Option<FilterDriverConfig>>,
    /// Active filter processes keyed by driver name.
    processes: HashMap<String, FilterProcess>,
    /// Delayed pathnames awaiting drain, grouped by driver name.
    /// Stores `pathname -> optional blob OID`.
    delayed: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

impl FilterCheckoutPool {
    /// Create a new filter pool rooted at `workdir`.
    pub fn new(workdir: PathBuf) -> Self {
        Self {
            workdir,
            configs: HashMap::new(),
            processes: HashMap::new(),
            delayed: BTreeMap::new(),
        }
    }

    /// Look up (and cache) the `filter.<driver>.process` configuration.
    pub async fn driver_config(
        &mut self,
        driver: &str,
    ) -> Result<Option<FilterDriverConfig>, FilterProcessError> {
        if let Some(cached) = self.configs.get(driver) {
            return Ok(cached.clone());
        }
        let loaded = load_filter_driver_config(driver).await?;
        self.configs.insert(driver.to_string(), loaded.clone());
        Ok(loaded)
    }

    /// Run `smudge` for `pathname` through `driver`, spawning the long-running
    /// filter process lazily if needed. When `can_delay` is true and the filter
    /// responds with `status=delayed`, records `pathname` in the pending queue.
    pub async fn smudge_for_checkout(
        &mut self,
        driver: &str,
        pathname: &str,
        blob_oid: Option<&str>,
        raw_blob: &[u8],
        can_delay: bool,
    ) -> Result<Option<SmudgeOutcome>, FilterProcessError> {
        let Some(cfg) = self.driver_config(driver).await? else {
            return Ok(None);
        };

        if !self.processes.contains_key(driver) {
            match FilterProcess::spawn(driver, &cfg.process, &self.workdir) {
                Ok(proc) => {
                    self.processes.insert(driver.to_string(), proc);
                }
                Err(err) => {
                    return if cfg.required { Err(err) } else { Ok(None) };
                }
            }
        }

        let Some(proc) = self.processes.get_mut(driver) else {
            return Ok(None);
        };
        if proc.is_aborted() {
            return if cfg.required {
                Err(FilterProcessError::Aborted {
                    driver: driver.to_string(),
                    detail: "filter process previously aborted".to_string(),
                })
            } else {
                Ok(None)
            };
        }
        if !proc.capabilities().smudge {
            return Ok(None);
        }

        match proc.smudge(pathname, blob_oid, raw_blob, can_delay) {
            Ok(SmudgeOutcome::Delayed) => {
                self.delayed
                    .entry(driver.to_string())
                    .or_default()
                    .insert(pathname.to_string(), blob_oid.map(ToString::to_string));
                Ok(Some(SmudgeOutcome::Delayed))
            }
            Ok(SmudgeOutcome::Immediate(bytes)) => Ok(Some(SmudgeOutcome::Immediate(bytes))),
            Ok(SmudgeOutcome::Rejected(msg)) => {
                if cfg.required {
                    Err(FilterProcessError::Aborted {
                        driver: driver.to_string(),
                        detail: msg,
                    })
                } else {
                    Ok(None)
                }
            }
            Err(err) => {
                if cfg.required {
                    Err(err)
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Return the total number of delayed paths currently queued across all drivers.
    pub fn delayed_count(&self) -> usize {
        self.delayed.values().map(BTreeMap::len).sum()
    }

    /// Drain all queued delayed blobs via `list_available_blobs` + follow-up
    /// `smudge`, invoking `on_blob(driver, pathname, filtered_bytes)` for each
    /// retrieved file.
    pub fn drain_delayed<F>(&mut self, mut on_blob: F) -> Result<(), FilterProcessError>
    where
        F: FnMut(&str, &str, Vec<u8>) -> Result<(), FilterProcessError>,
    {
        let drivers: Vec<String> = self.delayed.keys().cloned().collect();
        for driver in drivers {
            let required = self
                .configs
                .get(&driver)
                .and_then(|opt| opt.as_ref())
                .is_some_and(|cfg| cfg.required);
            let mut pending = self.delayed.remove(&driver).unwrap_or_default();
            let mut iterations = 0usize;

            while !pending.is_empty() {
                iterations += 1;
                if iterations > MAX_DRAIN_ITERATIONS {
                    let err = FilterProcessError::Protocol(format!(
                        "filter '{driver}' exceeded maximum delayed checkout drain iterations"
                    ));
                    if required {
                        return Err(err);
                    }
                    break;
                }

                let available = {
                    let Some(proc) = self.processes.get_mut(&driver) else {
                        if required {
                            return Err(FilterProcessError::Aborted {
                                driver: driver.clone(),
                                detail: "filter process missing during delayed drain".to_string(),
                            });
                        }
                        break;
                    };
                    match proc.list_available_blobs() {
                        Ok(list) => list,
                        Err(err) => {
                            if required {
                                return Err(err);
                            }
                            break;
                        }
                    }
                };

                if available.is_empty() {
                    let err = FilterProcessError::Protocol(format!(
                        "filter '{driver}' returned no available blobs while {} delayed path(s) remain",
                        pending.len()
                    ));
                    if required {
                        return Err(err);
                    }
                    break;
                }

                let mut seen_this_round: HashSet<String> = HashSet::with_capacity(available.len());
                for path in available {
                    if !seen_this_round.insert(path.clone()) {
                        continue;
                    }
                    let Some(blob_oid) = pending.remove(&path) else {
                        let err = FilterProcessError::Protocol(format!(
                            "filter '{driver}' reported unexpected delayed pathname '{path}'"
                        ));
                        if required {
                            return Err(err);
                        }
                        continue;
                    };

                    let outcome = {
                        let Some(proc) = self.processes.get_mut(&driver) else {
                            if required {
                                return Err(FilterProcessError::Aborted {
                                    driver: driver.clone(),
                                    detail: "filter process missing during delayed fetch"
                                        .to_string(),
                                });
                            }
                            break;
                        };
                        proc.fetch_delayed_blob(&path, blob_oid.as_deref())
                    };

                    match outcome {
                        Ok(SmudgeOutcome::Immediate(bytes)) => {
                            on_blob(&driver, &path, bytes)?;
                        }
                        Ok(SmudgeOutcome::Rejected(msg)) => {
                            if required {
                                return Err(FilterProcessError::Aborted {
                                    driver: driver.clone(),
                                    detail: msg,
                                });
                            }
                        }
                        Ok(SmudgeOutcome::Delayed) => {
                            let err = FilterProcessError::Protocol(format!(
                                "filter '{driver}' re-delayed '{path}' during delayed fetch"
                            ));
                            if required {
                                return Err(err);
                            }
                        }
                        Err(err) => {
                            if required {
                                return Err(err);
                            }
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Gracefully shut down and reap all spawned filter processes. Fails closed
    /// if any `required=true` filter exits with a non-zero status.
    pub fn shutdown_all(mut self) -> Result<(), FilterProcessError> {
        let mut first_required_err: Option<FilterProcessError> = None;
        for (driver, proc) in self.processes.drain() {
            let required = self
                .configs
                .get(&driver)
                .and_then(|opt| opt.as_ref())
                .is_some_and(|cfg| cfg.required);
            if let Err(err) = proc.shutdown()
                && required
                && first_required_err.is_none()
            {
                first_required_err = Some(err);
            }
        }
        if let Some(err) = first_required_err {
            return Err(err);
        }
        Ok(())
    }
}

fn validate_header_value(name: &str, value: &str) -> Result<(), FilterProcessError> {
    if value.contains('\n') || value.contains('\0') {
        return Err(FilterProcessError::Protocol(format!(
            "filter header '{name}' contains forbidden control character"
        )));
    }
    Ok(())
}

fn decode_header_line(bytes: &[u8]) -> Result<String, FilterProcessError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| FilterProcessError::Protocol("non-UTF-8 filter header packet".to_string()))?;
    Ok(text.strip_suffix('\n').unwrap_or(text).to_string())
}

#[cfg(unix)]
fn build_shell_command(command: &str) -> io::Result<Command> {
    if command.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filter process command contains an interior NUL byte",
        ));
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command);
    Ok(cmd)
}

fn filter_process_workdir(workdir: &Path) -> PathBuf {
    // cmd.exe cannot use a verbatim `\\?\` working directory and silently
    // falls back to C:\Windows; Git for Windows' sh handles the stripped form.
    crate::utils::util::normalize_canonical_path(workdir.to_path_buf())
}

#[cfg(windows)]
fn build_shell_command(command: &str) -> io::Result<Command> {
    use std::os::windows::process::CommandExt as _;

    if command.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filter process command is empty",
        ));
    }
    let mut cmd =
        crate::utils::shell_cmd::build_git_posix_shell_script(std::ffi::OsStr::new(command))?;
    cmd.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
    Ok(cmd)
}

#[cfg(not(any(unix, windows)))]
fn build_shell_command(_command: &str) -> io::Result<Command> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "filter process shell execution is unsupported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[cfg(unix)]
    fn write_test_filter_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        fs::write(&path, body).expect("write filter script");
        let mut perms = fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod +x");
        path
    }

    #[cfg(unix)]
    #[test]
    fn handshake_clean_smudge_and_delayed_checkout_roundtrip() {
        let dir = tempdir().expect("tempdir");
        let script = write_test_filter_script(
            dir.path(),
            "delay-filter.py",
            r#"#!/usr/bin/env python3
import sys

def read_pkt():
    hdr = sys.stdin.buffer.read(4)
    if not hdr or len(hdr) < 4:
        return None
    n = int(hdr, 16)
    if n == 0:
        return b""
    return sys.stdin.buffer.read(n - 4)

def write_pkt(b):
    sys.stdout.buffer.write(f"{len(b) + 4:04x}".encode() + b)

def flush():
    sys.stdout.buffer.write(b"0000")
    sys.stdout.buffer.flush()

def read_headers():
    h = {}
    while True:
        p = read_pkt()
        if p is None:
            return None
        if p == b"":
            return h
        s = p.decode().rstrip("\n")
        if "=" in s:
            k, v = s.split("=", 1)
            h[k] = v
        else:
            h[s] = ""

def read_body():
    out = bytearray()
    while True:
        p = read_pkt()
        if p is None or p == b"":
            break
        out.extend(p)
    return bytes(out)

assert read_headers() == {"git-filter-client": "", "version": "2"}
write_pkt(b"git-filter-server\n")
write_pkt(b"version=2\n")
flush()
read_headers()
write_pkt(b"capability=clean\n")
write_pkt(b"capability=smudge\n")
write_pkt(b"capability=delay\n")
flush()

delayed = {}
while True:
    hdr = read_headers()
    if hdr is None:
        break
    cmd = hdr.get("command")
    if cmd == "clean":
        body = read_body()
        write_pkt(b"status=success\n")
        flush()
        write_pkt(b"CLEAN:" + body)
        flush()
        flush()
    elif cmd == "smudge":
        body = read_body()
        path = hdr["pathname"]
        if hdr.get("can-delay") == "1" and path not in delayed:
            delayed[path] = b"DELAYED:" + body
            write_pkt(b"status=delayed\n")
            flush()
        else:
            payload = delayed.pop(path, b"IMMEDIATE:" + body)
            write_pkt(b"status=success\n")
            flush()
            write_pkt(payload)
            flush()
            flush()
    elif cmd == "list_available_blobs":
        for p in sorted(delayed.keys()):
            write_pkt(f"pathname={p}\n".encode())
        flush()
        write_pkt(b"status=success\n")
        flush()
"#,
        );

        let mut proc = FilterProcess::spawn("delay", &script.to_string_lossy(), dir.path())
            .expect("spawn filter");
        assert!(proc.capabilities().clean);
        assert!(proc.capabilities().smudge);
        assert!(proc.capabilities().delay);

        // Clean
        let cleaned = proc.clean("a.r", b"hello").expect("clean");
        assert_eq!(cleaned, b"CLEAN:hello");

        // Immediate smudge (can_delay = false)
        let imm = proc
            .smudge("b.r", None, b"world", false)
            .expect("immediate smudge");
        assert_eq!(imm, SmudgeOutcome::Immediate(b"IMMEDIATE:world".to_vec()));

        // Delayed smudge (can_delay = true)
        let del = proc
            .smudge("c.r", Some("deadbeef"), b"payload", true)
            .expect("delayed smudge");
        assert_eq!(del, SmudgeOutcome::Delayed);

        let avail = proc.list_available_blobs().expect("list available");
        assert_eq!(avail, vec!["c.r".to_string()]);

        let fetched = proc
            .fetch_delayed_blob("c.r", Some("deadbeef"))
            .expect("fetch delayed");
        assert_eq!(
            fetched,
            SmudgeOutcome::Immediate(b"DELAYED:payload".to_vec())
        );

        proc.shutdown().expect("clean shutdown");
    }

    #[cfg(unix)]
    #[test]
    fn malformed_and_oversized_filter_responses_fail_closed() {
        let dir = tempdir().expect("tempdir");

        // 1. Bad handshake
        let bad = write_test_filter_script(
            dir.path(),
            "bad-handshake.sh",
            "#!/bin/sh\nprintf '0009bogus\n0000'\n",
        );
        let err = FilterProcess::spawn("bad", &bad.to_string_lossy(), dir.path())
            .err()
            .expect("bad handshake must fail");
        assert!(
            matches!(err, FilterProcessError::Protocol(_)),
            "expected protocol error, got {err:?}"
        );

        // 2. Oversized payload exceeds limit without OOM
        let big = write_test_filter_script(
            dir.path(),
            "big-filter.py",
            r#"#!/usr/bin/env python3
import sys
def read_pkt():
    h = sys.stdin.buffer.read(4)
    if not h or len(h) < 4: return None
    n = int(h, 16)
    return b"" if n == 0 else sys.stdin.buffer.read(n - 4)
def drain():
    while True:
        p = read_pkt()
        if p is None or p == b"": break
def wp(b): sys.stdout.buffer.write(f"{len(b)+4:04x}".encode() + b)
def fl(): sys.stdout.buffer.write(b"0000"); sys.stdout.buffer.flush()
drain(); wp(b"git-filter-server\n"); wp(b"version=2\n"); fl()
drain(); wp(b"capability=smudge\n"); fl()
drain(); drain()
wp(b"status=success\n"); fl()
wp(b"x" * 2048); fl(); fl()
"#,
        );
        let mut proc =
            FilterProcess::spawn_with_limit("big", &big.to_string_lossy(), dir.path(), 1024)
                .expect("spawn big");
        let err = proc
            .smudge("f.r", None, b"hi", false)
            .expect_err("oversized payload must fail");
        assert!(
            matches!(err, FilterProcessError::OutputLimitExceeded { limit: 1024 }),
            "expected OutputLimitExceeded, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_available_blobs_enforces_aggregate_pathname_byte_cap() {
        let dir = tempdir().expect("tempdir");
        let script = write_test_filter_script(
            dir.path(),
            "many-paths-filter.py",
            r#"#!/usr/bin/env python3
import sys

def read_pkt():
    h = sys.stdin.buffer.read(4)
    if not h or len(h) < 4:
        return None
    n = int(h, 16)
    return b"" if n == 0 else sys.stdin.buffer.read(n - 4)

def read_headers():
    h = {}
    while True:
        p = read_pkt()
        if p is None:
            return None
        if p == b"":
            return h
        s = p.decode().rstrip("\n")
        if "=" in s:
            k, v = s.split("=", 1)
            h[k] = v
        else:
            h[s] = ""

def wp(b):
    sys.stdout.buffer.write(f"{len(b)+4:04x}".encode() + b)

def fl():
    sys.stdout.buffer.write(b"0000")
    sys.stdout.buffer.flush()

read_headers()
wp(b"git-filter-server\n")
wp(b"version=2\n")
fl()
read_headers()
wp(b"capability=delay\n")
fl()

calls = 0
while True:
    hdr = read_headers()
    if hdr is None:
        break
    if hdr.get("command") == "list_available_blobs":
        calls += 1
        if calls == 1:
            # Exactly 1024 pathname bytes total (2 x 512 bytes) -> fits cap.
            wp(b"pathname=" + b"a" * 512 + b"\n")
            wp(b"pathname=" + b"b" * 512 + b"\n")
            fl()
            wp(b"status=success\n")
            fl()
        else:
            # 1025 pathname bytes total -> exceeds 1024-byte cap.
            wp(b"pathname=" + b"a" * 512 + b"\n")
            wp(b"pathname=" + b"b" * 512 + b"\n")
            wp(b"pathname=c\n")
            fl()
            wp(b"status=success\n")
            fl()
"#,
        );

        let mut proc = FilterProcess::spawn("delay-cap", &script.to_string_lossy(), dir.path())
            .expect("spawn filter");
        assert_eq!(
            proc.max_available_paths_bytes,
            MAX_AVAILABLE_PATHS_TOTAL_BYTES
        );
        proc.set_max_available_paths_bytes(1024);

        let within_cap = proc
            .list_available_blobs()
            .expect("exact-cap pathname list must succeed");
        assert_eq!(within_cap.len(), 2);
        assert_eq!(within_cap.iter().map(String::len).sum::<usize>(), 1024);

        let err = proc
            .list_available_blobs()
            .expect_err("aggregate pathname bytes over cap must fail closed");
        assert!(
            matches!(err, FilterProcessError::Protocol(ref msg) if msg.contains("max available blob pathname bytes")),
            "expected protocol byte-cap error, got {err:?}"
        );
        assert!(
            proc.is_aborted(),
            "filter process must abort after exceeding pathname byte cap"
        );
    }

    #[test]
    fn filter_process_rejects_interior_nul_command_without_panicking() {
        let dir = tempdir().expect("tempdir");
        let error = FilterProcess::spawn("bad", "filter\0command", dir.path())
            .err()
            .expect("interior NUL must be rejected before spawn");
        assert!(matches!(error, FilterProcessError::Spawn { .. }));
    }

    #[cfg(windows)]
    #[test]
    fn windows_filter_process_rejects_empty_command() {
        let dir = tempdir().expect("tempdir");
        let error = FilterProcess::spawn("empty", "   ", dir.path())
            .err()
            .expect("empty filter command must be rejected before spawn");
        assert!(matches!(error, FilterProcessError::Spawn { .. }));
    }

    #[cfg(windows)]
    #[test]
    fn windows_filter_process_strips_verbatim_workdir_prefix() {
        assert_eq!(
            filter_process_workdir(Path::new(r"\\?\C:\repo\work")),
            PathBuf::from(r"C:\repo\work")
        );
    }
}
