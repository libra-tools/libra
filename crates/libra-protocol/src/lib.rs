//! Protocol abstraction for Git transport with shared advertisement parsing and traits implemented by HTTPS, local, and LFS clients.

use std::{cell::RefCell, collections::BTreeSet, io::Error as IoError};

use bytes::{Bytes, BytesMut};
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
};
use libra_core::internal::{branch::Branch, object_format};
use url::Url;

use crate::git_protocol::{
    PKT_LINE_PROTOCOL_ERROR_PREFIX, ServiceType, add_pkt_line_string, read_pkt_line,
};

pub mod agent_capture; // plan-20260916 CAP-01: Mega remote Agent Capture wire types, URL, uid, transport trait
pub mod allow_policy; // issues/1048 I1048-01: ext:: transport allow policy & strict cascade
pub mod bundle_client;
pub mod bundle_format; // MEM16-04: shared Git v2 bundle header/pack validation helpers
pub mod ext_template; // issues/1048 I1048-03: git-remote-ext template parser
pub mod git_client; // to support git server protocol (git://) over TCP
pub mod git_protocol; // Git wire protocol pkt-line framing
pub mod https_client;
pub mod lfs_client;
pub mod lfs_structs; // Git LFS batch/lock wire types
pub mod local_client;
pub mod local_push; // issues/480 HP-07: local path push target (Libra)
pub mod local_push_git; // issues/480 HP-08: local path push target (Git)
pub mod mega2_auth; // plan-20260912 MB-04: mega2 write-token resolution (ADR-MB-03)
pub mod mega2_blob;
pub mod mega2_diag; // plan-20261001 MN-01: machine-readable details for mega2 HTTP failures
pub mod mega2_entry; // plan-20260912 MB-04: bounded POST /api/v1/create-entry directory client
pub mod mega2_mutate; // plan-20260912 MB-07: bounded delete-entry / move-entry client
pub mod mega2_tag; // plan-20260912 MB-10: tag_router list/create/get/delete client
pub mod mega2_traces; // plan-20261015 LTR-11: typed TraceRepo transport
pub mod mega2_traces_git; // plan-20261015 LTR-16/17: archive locator and pack closure
pub mod mega2_tree; // plan-20260912: bounded mega2 /api/v1/tree listing client
pub mod namespace; // issues/1048 I1048-14/I1048-11: Git namespace parser & namespace_reference CAS/listing
pub mod repository_arg; // issues/480 HP-06: shared fetch/pull/push repository-arg parsing
#[doc(hidden)]
pub mod root_internal; // MEM16-04: cross-crate helpers for root `libra` only (never re-exported)
pub mod ssh_client; // to support SSH transport (ssh:// and git@host:path)
pub(crate) mod ssh_github_port443; // opt-in `ssh.github.com:443` repair after a cut GitHub SSH connection
pub mod v2; // issues/15: Git wire protocol v2 negotiation, ls-refs and fetch over smart HTTP

/// Internal workspace test-support helpers enabled ONLY by root `[dev-dependencies]`.
/// Never re-exported by `libra::internal::protocol`.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use std::{io::Error as IoError, time::Duration};

    use bytes::Bytes;
    use tokio::io::AsyncRead;

    pub use crate::ssh_client::{
        SSH_PROTOCOL_OUTPUT_LIMIT, SSH_STDERR_LIMIT, SshCaptureTask, SshCapturedBytes, SshProcess,
        SshProcessOutput, SshProtocolReadExit, describe_process_output,
        finish_ssh_discovery_read_result, finish_ssh_read_result, finish_stderr_capture,
        ssh_connection_failure_line_for_tests, ssh_discovery_read_error_for_tests,
        ssh_host_key_unconfirmed, wrap_ssh_read_error,
    };

    pub async fn read_git_advertisement<R: AsyncRead + Unpin>(
        client: &crate::git_client::GitClient,
        stream: &mut R,
    ) -> Result<Bytes, IoError> {
        client.read_advertisement(stream).await
    }

    pub async fn read_ssh_test_stream<R: AsyncRead + Unpin>(
        stream: &mut R,
        idle: Duration,
    ) -> Result<Bytes, IoError> {
        let client = crate::ssh_client::SshClient::from_ssh_spec("git@fixture.invalid:repo")
            .expect("valid fixture ssh spec")
            .with_idle_timeout(idle);
        client.read_advertisement(stream, &mut false).await
    }

    pub async fn read_ssh_frame_fixture(mut input: &[u8]) -> Result<Bytes, IoError> {
        read_ssh_test_stream(&mut input, Duration::from_secs(1)).await
    }
}

/// `GIT_TRACE_PACKET` and `GIT_TRACE_PACKFILE` wire/packfile trace helpers
/// (`CFP-01` / `DEFER-CLN-02` / `t5558`).
pub mod packet_trace {
    use std::{
        fs::{self, OpenOptions},
        io::{self, Read, Write},
        path::{Path, PathBuf},
    };

    use chrono::Local;

    use super::DiscRef;
    use crate::git_protocol::{PktFrame, read_pkt_frame};

    pub const GIT_TRACE_PACKET_ENV: &str = "GIT_TRACE_PACKET";
    pub const GIT_TRACE_PACKFILE_ENV: &str = "GIT_TRACE_PACKFILE";
    const MAX_TRACE_FD: u32 = 1023;
    const MAX_TRACED_PACKETS_PER_BUFFER: usize = 16_384;

    #[derive(Debug, Clone)]
    struct TraceContext {
        tag: &'static str,
        packet_path_override: Option<PathBuf>,
        packfile_path_override: Option<PathBuf>,
    }

    tokio::task_local! {
        static ACTIVE_TRACE_CONTEXT: TraceContext;
    }

    fn parse_disabled_or_path(raw: &str) -> Option<&str> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed == "0"
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed.eq_ignore_ascii_case("off")
        {
            return None;
        }
        Some(trimmed)
    }

    fn resolve_file_target_against(raw: &str, base_dir: &Path) -> Option<PathBuf> {
        let trimmed = parse_disabled_or_path(raw)?;
        if trimmed == "1"
            || trimmed == "2"
            || trimmed.eq_ignore_ascii_case("true")
            || (trimmed.bytes().all(|b| b.is_ascii_digit())
                && trimmed.parse::<u32>().is_ok_and(|fd| fd <= MAX_TRACE_FD))
        {
            return None;
        }
        let path = PathBuf::from(trimmed);
        if path.is_absolute() {
            Some(path)
        } else {
            Some(base_dir.join(path))
        }
    }

    /// Run `fut` with a scoped packet-trace tag (e.g. `"clone"`) and relative
    /// `GIT_TRACE_PACKET` / `GIT_TRACE_PACKFILE` paths anchored to `base_dir`
    /// before any `set_current_dir` call.
    pub async fn with_trace_context<F: std::future::Future>(
        tag: &'static str,
        base_dir: &Path,
        fut: F,
    ) -> F::Output {
        let packet_path_override = std::env::var(GIT_TRACE_PACKET_ENV)
            .ok()
            .and_then(|raw| resolve_file_target_against(&raw, base_dir));
        let packfile_path_override = std::env::var(GIT_TRACE_PACKFILE_ENV)
            .ok()
            .and_then(|raw| parse_disabled_or_path(&raw).map(str::to_string))
            .map(|raw| {
                let p = PathBuf::from(&raw);
                if p.is_absolute() { p } else { base_dir.join(p) }
            });
        ACTIVE_TRACE_CONTEXT
            .scope(
                TraceContext {
                    tag,
                    packet_path_override,
                    packfile_path_override,
                },
                fut,
            )
            .await
    }

    enum PacketSink {
        Stderr,
        File(PathBuf),
        #[cfg(unix)]
        Fd(u32),
    }

    fn resolve_packet_sink() -> Option<PacketSink> {
        let raw = std::env::var(GIT_TRACE_PACKET_ENV).ok()?;
        let trimmed = parse_disabled_or_path(&raw)?;
        if trimmed == "1" || trimmed == "2" || trimmed.eq_ignore_ascii_case("true") {
            return Some(PacketSink::Stderr);
        }
        #[cfg(unix)]
        if trimmed.bytes().all(|b| b.is_ascii_digit())
            && let Ok(fd) = trimmed.parse::<u32>()
            && (3..=MAX_TRACE_FD).contains(&fd)
        {
            return Some(PacketSink::Fd(fd));
        }
        let override_path = ACTIVE_TRACE_CONTEXT
            .try_with(|ctx| ctx.packet_path_override.clone())
            .ok()
            .flatten();
        Some(PacketSink::File(
            override_path.unwrap_or_else(|| PathBuf::from(trimmed)),
        ))
    }

    pub fn is_packet_trace_enabled() -> bool {
        resolve_packet_sink().is_some()
    }

    fn current_tag() -> &'static str {
        ACTIVE_TRACE_CONTEXT
            .try_with(|ctx| ctx.tag)
            .unwrap_or("fetch")
    }

    fn sanitize_packet_payload(raw: &str) -> String {
        let redacted = libra_core::utils::redact::redact_url_credentials(raw);
        let mut out = String::with_capacity(redacted.len());
        for ch in redacted.chars() {
            match ch {
                '\0' => out.push(' '),
                '\r' | '\n' => {}
                c => out.push(c),
            }
        }
        out
    }

    fn write_to_packet_sink(sink: &PacketSink, line: &str) {
        match sink {
            PacketSink::Stderr => {
                let mut stderr = io::stderr().lock();
                let _ = stderr.write_all(line.as_bytes());
                let _ = stderr.flush();
            }
            PacketSink::File(path) => {
                if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                    let _ = file.write_all(line.as_bytes());
                    let _ = file.flush();
                }
            }
            #[cfg(unix)]
            PacketSink::Fd(fd) => {
                let mut remaining = line.as_bytes();
                let raw_fd = *fd as libc::c_int;
                while !remaining.is_empty() {
                    let written = unsafe {
                        libc::write(
                            raw_fd,
                            remaining.as_ptr().cast::<libc::c_void>(),
                            remaining.len(),
                        )
                    };
                    if written < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    let n = written as usize;
                    if n == 0 {
                        break;
                    }
                    remaining = &remaining[n..];
                }
            }
        }
    }

    /// Emit one `GIT_TRACE_PACKET` line matching Git's `pkt-line.c` format.
    pub fn emit_packet(direction: char, payload: &str) {
        let Some(sink) = resolve_packet_sink() else {
            return;
        };
        let tag = current_tag();
        let ts = Local::now().format("%H:%M:%S%.6f");
        let clean = sanitize_packet_payload(payload);
        let line = format!("{ts} pkt-line.c:85           packet: {tag:>12}{direction} {clean}\n");
        write_to_packet_sink(&sink, &line);
    }

    /// Parse a pkt-line encoded buffer and trace every frame.
    pub fn trace_pkt_line_bytes(direction: char, raw: &[u8]) {
        let Some(sink) = resolve_packet_sink() else {
            return;
        };
        let tag = current_tag();
        let mut cursor = bytes::Bytes::copy_from_slice(raw);
        let mut count = 0usize;
        while !cursor.is_empty() && count < MAX_TRACED_PACKETS_PER_BUFFER {
            let Ok(frame) = read_pkt_frame(&mut cursor) else {
                break;
            };
            count += 1;
            let ts = Local::now().format("%H:%M:%S%.6f");
            let rendered = match frame {
                PktFrame::Flush => "0000".to_string(),
                PktFrame::Delim => "0001".to_string(),
                PktFrame::ResponseEnd => "0002".to_string(),
                PktFrame::Data(payload) => {
                    let text = String::from_utf8_lossy(&payload);
                    sanitize_packet_payload(&text)
                }
            };
            let line =
                format!("{ts} pkt-line.c:85           packet: {tag:>12}{direction} {rendered}\n");
            write_to_packet_sink(&sink, &line);
        }
    }

    /// Trace discovered references (`< <oid> <ref>`) when `GIT_TRACE_PACKET` is active.
    pub fn trace_discovery_refs(refs: &[DiscRef]) {
        if !is_packet_trace_enabled() {
            return;
        }
        for r in refs.iter().take(MAX_TRACED_PACKETS_PER_BUFFER) {
            emit_packet('<', &format!("{} {}", r._hash, r._ref));
        }
        emit_packet('<', "0000");
    }

    /// Trace local / in-process or short-circuited negotiation (`want`/`have`/`done`)
    /// so `GIT_TRACE_PACKET` records `clone> have <tip>` and omits `clone> want`
    /// when a bundle already satisfies every wanted commit (`CFP-01` AC2).
    pub fn trace_negotiation(
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        filter: Option<&str>,
    ) {
        if !is_packet_trace_enabled() {
            return;
        }
        for w in want {
            emit_packet('>', &format!("want {w}"));
        }
        for s in shallow {
            emit_packet('>', &format!("shallow {s}"));
        }
        if let Some(d) = depth {
            emit_packet('>', &format!("deepen {d}"));
        }
        if let Some(spec) = filter {
            emit_packet('>', &format!("filter {spec}"));
        }
        if !want.is_empty() {
            emit_packet('>', "0000");
        }
        for h in have {
            emit_packet('>', &format!("have {h}"));
        }
        if !want.is_empty() {
            emit_packet('>', "done");
        } else {
            emit_packet('>', "0000");
        }
    }

    /// Resolve the active `GIT_TRACE_PACKFILE` destination path, if enabled.
    pub fn resolve_packfile_trace_path() -> Option<PathBuf> {
        let raw = std::env::var(GIT_TRACE_PACKFILE_ENV).ok()?;
        let trimmed = parse_disabled_or_path(&raw)?;
        let override_path = ACTIVE_TRACE_CONTEXT
            .try_with(|ctx| ctx.packfile_path_override.clone())
            .ok()
            .flatten();
        Some(override_path.unwrap_or_else(|| PathBuf::from(trimmed)))
    }

    /// Copy the received raw packfile from `spool_path` to `GIT_TRACE_PACKFILE`
    /// using bounded chunk streaming and no-follow open (`CFP-01` AC4).
    /// Non-fatal: warns to stderr on failure without failing the clone/fetch.
    pub fn write_packfile_trace_from_spool(spool_path: &Path) {
        let Some(dest_path) = resolve_packfile_trace_path() else {
            return;
        };
        if let Err(err) = copy_packfile_nofollow(spool_path, &dest_path) {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(
                stderr,
                "warning: GIT_TRACE_PACKFILE could not write '{}': {err}",
                dest_path.display()
            );
        }
    }

    fn copy_packfile_nofollow(src: &Path, dest: &Path) -> io::Result<()> {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut reader = fs::File::open(src)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(not(unix))]
        if let Ok(meta) = fs::symlink_metadata(dest)
            && meta.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink for GIT_TRACE_PACKFILE",
            ));
        }
        let mut writer = opts.open(dest)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        writer.flush()?;
        Ok(())
    }
}

pub trait ProtocolClient {
    /// create client from url
    fn from_url(url: &Url) -> Self;
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredReference {
    pub(crate) _hash: String,
    pub(crate) _ref: String,
}

impl DiscoveredReference {
    pub fn hash(&self) -> &str {
        &self._hash
    }

    pub fn name(&self) -> &str {
        &self._ref
    }
}

pub type DiscRef = DiscoveredReference;

pub type FetchStream = futures_util::stream::BoxStream<'static, Result<Bytes, std::io::Error>>;

const MAX_ADVERTISED_SHALLOW_BOUNDARIES: usize = 4096;

/// Upper bound on the v2 capability preview collected only for diagnostics.
const MAX_ADVERTISED_V2_CAPABILITIES: usize = 1024;

/// Diagnosis for a version line this parser does not implement.
///
/// Deliberately free of the remote-controlled version token: the value comes
/// straight off the wire and must not reach the terminal unfiltered.
const UNSUPPORTED_PROTOCOL_VERSION_MESSAGE: &str = "remote advertised a Git protocol version Libra does not implement; only the v0/v1 reference advertisement is supported";

/// Leading text of [`PROTOCOL_V2_UNSUPPORTED_MESSAGE`]. Command error mapping
/// classifies this diagnosis by the prefix instead of matching the full text.
pub const PROTOCOL_V2_UNSUPPORTED_SIGNAL: &str = "remote only speaks protocol v2";

/// Diagnosis for a remote whose discovery advertisement speaks Git wire
/// protocol v2 only.
///
/// A v2 advertisement shares no grammar with the v0/v1 reference
/// advertisement: it opens with a `version 2` pkt-line and continues with a
/// capability list, so parsing it as `<oid> <ref>` reports the misleading
/// `Invalid object id 'version'`. Libra implements the v0/v1 wire protocol, so
/// name the real cause instead of the symptom.
pub const PROTOCOL_V2_UNSUPPORTED_MESSAGE: &str = "remote only speaks protocol v2, which Libra does not support yet; use a remote whose server still answers protocol v0/v1 advertisements, or use Git for this remote";

/// Guidance attached to the v2-only-remote diagnosis by every discovery
/// command, so the fix is the same wherever the user meets it.
pub const PROTOCOL_V2_UNSUPPORTED_HINT: &str = "use a remote whose server also serves protocol v0/v1 advertisements, or use Git for this remote";

/// True when an advertisement failure carries the v2-only-remote diagnosis.
pub fn is_protocol_v2_unsupported(detail: &str) -> bool {
    detail.starts_with(PROTOCOL_V2_UNSUPPORTED_SIGNAL)
}

/// The protocol version announced by a discovery advertisement payload line.
///
/// Git may prepend a `version <n>` pkt-line to the advertisement: protocol v1
/// reuses the v0 reference grammar behind that line, protocol v2 replaces the
/// grammar with a capability list. A reference line can never be mistaken for
/// a version line because it always starts with an object id.
fn advertised_protocol_version(pkt_line: &str) -> Option<&str> {
    let version = pkt_line.strip_prefix("version ")?;
    let version = version.trim_end_matches(['\r', '\n']).trim();
    (!version.is_empty()).then_some(version)
}

/// Read the capability section that follows a `version 2` line, so a v2
/// advertisement is recognised as such instead of being parsed as references.
///
/// The capability text is remote-controlled, so it is only traced for
/// diagnostics and never echoed into the returned error. Framing errors stop
/// the preview: the leading `version 2` line already decides the diagnosis, so
/// a corrupt capability section does not change what the caller must do.
fn collect_v2_capability_lines(response_content: &mut Bytes) -> Vec<String> {
    let mut capabilities = Vec::new();
    while !response_content.is_empty() && capabilities.len() < MAX_ADVERTISED_V2_CAPABILITIES {
        let Ok((bytes_take, payload)) = read_pkt_line(response_content) else {
            break;
        };
        if bytes_take == 0 {
            continue;
        }
        let payload = String::from_utf8_lossy(&payload);
        let payload = payload.trim_end_matches(['\r', '\n']);
        if !payload.is_empty() {
            capabilities.push(payload.to_string());
        }
    }
    capabilities
}

/// Protocol negotiation failed before a request could be sent because the
/// remote cannot accept shallow boundaries or a depth request.
#[derive(Debug)]
#[doc(hidden)]
pub struct MissingShallowCapability;

impl std::fmt::Display for MissingShallowCapability {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "remote did not advertise the Git 'shallow' capability; cannot request --depth or send existing shallow boundaries; use a server with shallow support",
        )
    }
}

impl std::error::Error for MissingShallowCapability {}

/// The source changed its shallow boundary set after reference discovery.
#[derive(Debug)]
#[doc(hidden)]
pub struct ChangedShallowAdvertisement;

impl std::fmt::Display for ChangedShallowAdvertisement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "remote shallow boundaries changed between discovery and fetch; retry the operation",
        )
    }
}

impl std::error::Error for ChangedShallowAdvertisement {}

/// Recognize typed protocol failures even when a transport preserves the
/// original cause behind another I/O or contextual error.
fn has_error_cause<T: std::error::Error + 'static>(error: &IoError) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if current.is::<T>() {
            return true;
        }
        cause = current
            .downcast_ref::<IoError>()
            .and_then(IoError::get_ref)
            .map(|source| source as &(dyn std::error::Error + 'static))
            .or_else(|| current.source());
    }
    false
}

#[doc(hidden)]
pub fn is_missing_shallow_capability(error: &IoError) -> bool {
    has_error_cause::<MissingShallowCapability>(error)
}

#[doc(hidden)]
pub fn is_shallow_advertisement_changed(error: &IoError) -> bool {
    has_error_cause::<ChangedShallowAdvertisement>(error)
}

thread_local! {
    static WIRE_HASH_KIND: RefCell<HashKind> = RefCell::new(HashKind::default());
}

pub fn set_wire_hash_kind(kind: HashKind) {
    WIRE_HASH_KIND.with(|k| {
        *k.borrow_mut() = kind;
    });
}

pub fn get_wire_hash_kind() -> HashKind {
    WIRE_HASH_KIND.with(|k| *k.borrow())
}

/// Wire protocol version a discovery exchange settled on.
///
/// Only the smart-HTTP transport negotiates v2 today; every other transport and
/// every fallback path reports [`ProtocolVersion::V0`] and keeps the legacy
/// advertisement parser and request builders.
/// Git's standard warning when the remote upload-pack server does not
/// advertise the `filter` capability.
pub const FILTER_NOT_RECOGNIZED_WARNING: &str = "filtering not recognized by server, ignoring";

/// Maximum recursion depth for nested `combine:` filter expressions.
const MAX_OBJECT_FILTER_COMBINE_DEPTH: usize = 64;

tokio::task_local! {
    static ACTIVE_NETWORK_FILTER: Option<String>;
}

/// Scope a canonical partial-clone wire filter spec across an async fetch/clone
/// operation so network transports (`https_client`, `ssh_client`, `git_client`)
/// negotiate and transmit `filter <spec>` lines on the wire.
pub async fn with_active_network_filter<F, T>(filter: Option<String>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    ACTIVE_NETWORK_FILTER.scope(filter, fut).await
}

/// Return the task-scoped partial-clone wire filter spec, if active.
pub fn current_active_network_filter() -> Option<String> {
    ACTIVE_NETWORK_FILTER.try_with(Clone::clone).ok().flatten()
}

/// Whether the remote advertised the `filter` capability for the negotiated
/// protocol version (`V0`: `filter` token; `V2`: `filter` feature under `fetch=`).
pub fn server_advertises_filter(capabilities: &[String], version: ProtocolVersion) -> bool {
    match version {
        ProtocolVersion::V0 => capabilities.iter().any(|cap| cap == "filter"),
        ProtocolVersion::V2 => capabilities.iter().any(|cap| {
            cap.strip_prefix("fetch=")
                .is_some_and(|features| features.split(' ').any(|f| f == "filter"))
        }),
    }
}

/// Object filters honored during local pack generation and remote wire
/// negotiation (`CFP-10` / `CFP-11`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectFilter {
    /// Git's `blob:none`: omit all blobs.
    BlobNone,
    /// Git's `blob:limit=<n>`: omit blobs whose size is `>= n` bytes.
    BlobLimit(u64),
    /// Git's `tree:<depth>`: omit trees and blobs at depth `>= depth`
    /// (`0` = commit root tree, `1` = root-level entries, etc.).
    TreeDepth(u32),
    /// Git's `object:type=<commit|tag|tree|blob>`: keep only objects of this type.
    ObjectType(git_internal::internal::object::types::ObjectType),
    /// Git's `sparse:oid=<spec>`: keep commits and trees, plus blobs whose path
    /// matches one of the sparse rules loaded from `spec` (`<rev>:<path>` or OID).
    SparseOid { spec: String, rules: Vec<String> },
    /// Git's `combine:<f1>+<f2>+...`: intersection of all constituent filters.
    Combine(Vec<ObjectFilter>),
}

/// Failure reason when parsing an `--filter=<spec>` string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectFilterParseError {
    pub filter: String,
    pub kind: &'static str,
}

impl ObjectFilter {
    /// Parse a single `--filter=<spec>` string into an [`ObjectFilter`].
    pub fn parse_spec(raw: &str) -> Result<Self, ObjectFilterParseError> {
        parse_object_filter_bounded(raw.trim(), 0)
    }

    /// Normalize one or more `--filter=<spec>` values into a single
    /// [`ObjectFilter`], preserving order and cleanly deduplicating repeated
    /// identical filters (so `--filter=blob:none --filter=blob:none` becomes
    /// `blob:none` and `--filter=blob:none --filter=tree:1` becomes
    /// `combine:blob:none+tree:1`).
    pub fn parse_many(filters: &[String]) -> Result<Option<Self>, ObjectFilterParseError> {
        let mut parts = Vec::new();
        for raw in filters {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = Self::parse_spec(trimmed)?;
            append_flattened_unique(&mut parts, parsed);
        }
        match parts.len() {
            0 => Ok(None),
            1 => Ok(parts.pop()),
            _ => Ok(Some(Self::Combine(parts))),
        }
    }

    /// The canonical `remote.<name>.partialclonefilter` and wire `filter <spec>`
    /// representation, URL-encoding `%` and `+` inside `combine:` sub-filters
    /// per Git's `list-objects-filter-options.c`.
    pub fn config_value(&self) -> String {
        match self {
            Self::BlobNone => "blob:none".to_string(),
            Self::BlobLimit(limit) => format!("blob:limit={limit}"),
            Self::TreeDepth(depth) => format!("tree:{depth}"),
            Self::ObjectType(obj_type) => {
                format!("object:type={}", object_type_filter_name(*obj_type))
            }
            Self::SparseOid { spec, .. } => format!("sparse:oid={spec}"),
            Self::Combine(parts) => {
                let encoded = parts
                    .iter()
                    .map(|part| encode_combine_subfilter(&part.config_value()))
                    .collect::<Vec<_>>()
                    .join("+");
                format!("combine:{encoded}")
            }
        }
    }

    /// Whether a non-exempt commit object passes this filter.
    pub fn allows_commit(&self) -> bool {
        match self {
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Commit
            }
            Self::Combine(parts) => parts.iter().all(Self::allows_commit),
            Self::BlobNone | Self::BlobLimit(_) | Self::TreeDepth(_) | Self::SparseOid { .. } => {
                true
            }
        }
    }

    /// Whether a non-exempt tag object passes this filter.
    pub fn allows_tag(&self) -> bool {
        match self {
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Tag
            }
            Self::Combine(parts) => parts.iter().all(Self::allows_tag),
            Self::BlobNone | Self::BlobLimit(_) | Self::TreeDepth(_) | Self::SparseOid { .. } => {
                true
            }
        }
    }

    /// Tightest `tree:<depth>` limit across all active sub-filters, if any.
    pub fn min_tree_depth_limit(&self) -> Option<u32> {
        match self {
            Self::TreeDepth(limit) => Some(*limit),
            Self::Combine(parts) => parts.iter().filter_map(Self::min_tree_depth_limit).min(),
            Self::BlobNone | Self::BlobLimit(_) | Self::ObjectType(_) | Self::SparseOid { .. } => {
                None
            }
        }
    }

    /// Whether any sub-filter is a `sparse:oid=` filter (requiring path tracking).
    pub fn has_sparse_oid(&self) -> bool {
        match self {
            Self::SparseOid { .. } => true,
            Self::Combine(parts) => parts.iter().any(Self::has_sparse_oid),
            Self::BlobNone | Self::BlobLimit(_) | Self::TreeDepth(_) | Self::ObjectType(_) => false,
        }
    }

    /// Whether any sub-filter inspects blob byte size (`blob:limit=<n>`).
    pub fn needs_blob_size(&self) -> bool {
        match self {
            Self::BlobLimit(_) => true,
            Self::Combine(parts) => parts.iter().any(Self::needs_blob_size),
            Self::BlobNone | Self::TreeDepth(_) | Self::ObjectType(_) | Self::SparseOid { .. } => {
                false
            }
        }
    }

    /// Whether a tree at `depth` (`0` = commit root tree) should be emitted.
    pub fn allows_tree_at_depth(&self, depth: u32) -> bool {
        match self {
            Self::TreeDepth(limit) => depth < *limit,
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Tree
            }
            Self::Combine(parts) => parts.iter().all(|part| part.allows_tree_at_depth(depth)),
            Self::BlobNone | Self::BlobLimit(_) | Self::SparseOid { .. } => true,
        }
    }

    /// Whether any tree at any depth `>= depth` could ever be kept.
    pub fn may_keep_tree_at_or_below(&self, depth: u32) -> bool {
        match self {
            Self::TreeDepth(limit) => depth < *limit,
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Tree
            }
            Self::Combine(parts) => parts
                .iter()
                .all(|part| part.may_keep_tree_at_or_below(depth)),
            Self::BlobNone | Self::BlobLimit(_) | Self::SparseOid { .. } => true,
        }
    }

    /// Whether any blob at any depth `>= depth` could ever be kept.
    pub fn may_keep_blob_at_or_below(&self, depth: u32) -> bool {
        match self {
            Self::BlobNone => false,
            Self::BlobLimit(limit) => *limit > 0,
            Self::TreeDepth(limit) => depth < *limit,
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Blob
            }
            Self::SparseOid { rules, .. } => !rules.is_empty(),
            Self::Combine(parts) => parts
                .iter()
                .all(|part| part.may_keep_blob_at_or_below(depth)),
        }
    }

    /// Whether tree traversal needs to visit entries at `child_depth`.
    pub fn should_descend_to_depth(&self, child_depth: u32) -> bool {
        if self
            .min_tree_depth_limit()
            .is_some_and(|limit| child_depth >= limit)
        {
            return false;
        }
        self.may_keep_tree_at_or_below(child_depth) || self.may_keep_blob_at_or_below(child_depth)
    }

    /// Cheap pre-check before reading blob bytes for `blob:limit=<n>`.
    pub fn may_allow_blob_at(&self, depth: u32, path: &str) -> bool {
        match self {
            Self::BlobNone => false,
            Self::BlobLimit(limit) => *limit > 0,
            Self::TreeDepth(limit) => depth < *limit,
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Blob
            }
            Self::SparseOid { rules, .. } => {
                rules.iter().any(|rule| sparse_rule_matches(rule, path))
            }
            Self::Combine(parts) => parts.iter().all(|part| part.may_allow_blob_at(depth, path)),
        }
    }

    /// Whether a blob at `depth`, with byte length `size` and repo-relative
    /// `path`, passes this filter.
    pub fn allows_blob(&self, depth: u32, size: u64, path: &str) -> bool {
        match self {
            Self::BlobNone => false,
            Self::BlobLimit(limit) => size < *limit,
            Self::TreeDepth(limit) => depth < *limit,
            Self::ObjectType(kind) => {
                *kind == git_internal::internal::object::types::ObjectType::Blob
            }
            Self::SparseOid { rules, .. } => {
                rules.iter().any(|rule| sparse_rule_matches(rule, path))
            }
            Self::Combine(parts) => parts.iter().all(|part| part.allows_blob(depth, size, path)),
        }
    }

    /// Whether an object of `object_type` can survive this filter at all.
    pub fn keeps(&self, object_type: git_internal::internal::object::types::ObjectType) -> bool {
        use git_internal::internal::object::types::ObjectType;
        match object_type {
            ObjectType::Commit => self.allows_commit(),
            ObjectType::Tag => self.allows_tag(),
            ObjectType::Tree => self.may_keep_tree_at_or_below(0),
            ObjectType::Blob => self.may_keep_blob_at_or_below(1),
            _ => true,
        }
    }
}

/// Match one sparse-rule line against a repository-relative path.
///
/// `/x` is anchored at the root (the file itself or everything under `x/`);
/// an unanchored rule matches any path whose trailing components match.
pub(crate) fn sparse_rule_matches(rule: &str, path: &str) -> bool {
    let rule = rule.trim();
    if rule.is_empty() || rule.starts_with('#') || rule.starts_with('!') {
        return false;
    }
    if let Some(anchored) = rule.strip_prefix('/') {
        let anchored = anchored.trim_end_matches('/');
        return path == anchored || path.starts_with(&format!("{anchored}/"));
    }
    let rule = rule.trim_end_matches('/');
    path == rule
        || path.ends_with(&format!("/{rule}"))
        || path.split('/').any(|component| component == rule)
}

fn append_flattened_unique(out: &mut Vec<ObjectFilter>, filter: ObjectFilter) {
    match filter {
        ObjectFilter::Combine(parts) => {
            for part in parts {
                append_flattened_unique(out, part);
            }
        }
        other => {
            if !out.contains(&other) {
                out.push(other);
            }
        }
    }
}

fn object_type_filter_name(
    obj_type: git_internal::internal::object::types::ObjectType,
) -> &'static str {
    use git_internal::internal::object::types::ObjectType;
    match obj_type {
        ObjectType::Commit => "commit",
        ObjectType::Tag => "tag",
        ObjectType::Tree => "tree",
        ObjectType::Blob => "blob",
        _ => "unknown",
    }
}

fn parse_object_filter_bounded(
    raw: &str,
    depth: usize,
) -> Result<ObjectFilter, ObjectFilterParseError> {
    use git_internal::internal::object::types::ObjectType;
    if depth > MAX_OBJECT_FILTER_COMBINE_DEPTH || raw.is_empty() {
        return Err(ObjectFilterParseError {
            filter: raw.to_string(),
            kind: "invalid filter-spec",
        });
    }
    if raw == "blob:none" {
        return Ok(ObjectFilter::BlobNone);
    }
    if let Some(limit_str) = raw.strip_prefix("blob:limit=") {
        let limit = parse_blob_limit_bytes(limit_str).ok_or_else(|| ObjectFilterParseError {
            filter: raw.to_string(),
            kind: "invalid blob:limit value",
        })?;
        return Ok(ObjectFilter::BlobLimit(limit));
    }
    if let Some(depth_str) = raw.strip_prefix("tree:") {
        let tree_depth = parse_tree_depth_u32(depth_str).ok_or_else(|| ObjectFilterParseError {
            filter: raw.to_string(),
            kind: "expected 'tree:<depth>'",
        })?;
        return Ok(ObjectFilter::TreeDepth(tree_depth));
    }
    if let Some(type_str) = raw.strip_prefix("object:type=") {
        let obj_type = match type_str {
            "commit" => ObjectType::Commit,
            "tag" => ObjectType::Tag,
            "tree" => ObjectType::Tree,
            "blob" => ObjectType::Blob,
            _ => {
                return Err(ObjectFilterParseError {
                    filter: raw.to_string(),
                    kind: "invalid object:type value",
                });
            }
        };
        return Ok(ObjectFilter::ObjectType(obj_type));
    }
    if let Some(spec) = raw.strip_prefix("sparse:oid=") {
        if spec.is_empty() {
            return Err(ObjectFilterParseError {
                filter: raw.to_string(),
                kind: "expected oid after sparse:oid=",
            });
        }
        return Ok(ObjectFilter::SparseOid {
            spec: spec.to_string(),
            rules: Vec::new(),
        });
    }
    if raw.starts_with("sparse:path=") {
        return Err(ObjectFilterParseError {
            filter: raw.to_string(),
            kind: "sparse:path filters support has been dropped",
        });
    }
    if let Some(rest) = raw.strip_prefix("combine:") {
        if rest.is_empty() {
            return Err(ObjectFilterParseError {
                filter: raw.to_string(),
                kind: "expected something after combine:",
            });
        }
        let mut parts = Vec::new();
        for encoded_part in rest.split('+') {
            if encoded_part.is_empty() {
                return Err(ObjectFilterParseError {
                    filter: raw.to_string(),
                    kind: "invalid combine filter-spec",
                });
            }
            let decoded =
                decode_combine_subfilter(encoded_part).ok_or_else(|| ObjectFilterParseError {
                    filter: raw.to_string(),
                    kind: "invalid percent-encoding in combine filter-spec",
                })?;
            let sub = parse_object_filter_bounded(&decoded, depth + 1)?;
            append_flattened_unique(&mut parts, sub);
        }
        return match parts.len() {
            0 => Err(ObjectFilterParseError {
                filter: raw.to_string(),
                kind: "expected something after combine:",
            }),
            1 => Ok(parts.remove(0)),
            _ => Ok(ObjectFilter::Combine(parts)),
        };
    }
    Err(ObjectFilterParseError {
        filter: raw.to_string(),
        kind: "unsupported filter",
    })
}

fn parse_blob_limit_bytes(raw: &str) -> Option<u64> {
    if raw.is_empty() {
        return None;
    }
    let (digits, multiplier) = match raw.as_bytes().last().copied()? {
        b'k' | b'K' => (&raw[..raw.len() - 1], 1024u64),
        b'm' | b'M' => (&raw[..raw.len() - 1], 1024u64 * 1024),
        b'g' | b'G' => (&raw[..raw.len() - 1], 1024u64 * 1024 * 1024),
        _ => (raw, 1u64),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(multiplier)
}

fn parse_tree_depth_u32(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok()
}

/// URL-encode characters special to Git's `combine:` filter grammar (`%` and `+`,
/// plus whitespace/control characters) per Git's `list-objects-filter-options.c`.
fn encode_combine_subfilter(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte <= 0x20 || byte >= 0x7f || byte == b'%' || byte == b'+' {
            out.push_str(&format!("%{byte:02x}"));
        } else {
            out.push(byte as char);
        }
    }
    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_combine_subfilter(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProtocolVersion {
    /// Git protocol v0/v1: `<oid> <ref>\0<capabilities>` advertisement.
    #[default]
    V0,
    /// Git protocol v2: capability advertisement plus `ls-refs` / `fetch`.
    V2,
}

impl ProtocolVersion {
    /// Whether the exchange speaks protocol v2.
    pub fn is_v2(self) -> bool {
        matches!(self, Self::V2)
    }
}

/// Result of reference discovery containing refs, capabilities, and hash kind.
#[derive(Debug, Clone)]
pub struct DiscoveryResult {
    pub refs: Vec<DiscRef>,
    pub capabilities: Vec<String>,
    /// Boundary commits advertised by a shallow upload-pack source.
    pub shallow_boundaries: Vec<String>,
    pub hash_kind: HashKind,
    /// Negotiated wire protocol version.
    pub version: ProtocolVersion,
}

/// Resolve wire `HashKind` from discovery capabilities (capability-first).
///
/// Missing `object-format` defaults to SHA-1. Every `object-format=` entry is
/// read; duplicates or conflicting values fail closed.
pub(crate) fn wire_kind_from_capabilities(capabilities: &[String]) -> Result<HashKind, GitError> {
    let mut formats = Vec::new();
    for cap in capabilities {
        let Some(raw) = cap.strip_prefix("object-format=") else {
            continue;
        };
        let kind = object_format::parse_config_value(raw).map_err(|_| {
            GitError::NetworkError("Unsupported object format capability".to_string())
        })?;
        formats.push(kind);
    }
    match formats.as_slice() {
        [] => Ok(HashKind::Sha1),
        [kind] => Ok(*kind),
        [first, rest @ ..] => {
            if rest.iter().all(|kind| kind == first) {
                // Duplicate identical object-format entries still fail closed.
                return Err(GitError::NetworkError(
                    "Conflicting object-format capabilities".to_string(),
                ));
            }
            Err(GitError::NetworkError(
                "Conflicting object-format capabilities".to_string(),
            ))
        }
    }
}

pub(crate) fn validate_discovery_oid(hash_kind: HashKind, hash: &str) -> Result<String, GitError> {
    if hash.contains(':') {
        return Err(GitError::NetworkError(format!(
            "Tagged object id '{hash}' is not allowed on the pkt-line wire"
        )));
    }
    ObjectHash::from_hex_for_kind(hash_kind, hash)
        .map(|oid| oid.to_string())
        .map_err(|_| {
            GitError::NetworkError(format!(
                "Invalid object id '{hash}' for advertised object-format {}",
                object_format::as_str(hash_kind)
            ))
        })
}

/// Parse discovered references from Git protocol advertisement response.
pub fn parse_discovered_references(
    mut response_content: Bytes,
    service: ServiceType,
) -> Result<DiscoveryResult, GitError> {
    if response_content.is_empty() {
        return Err(GitError::NetworkError(format!(
            "{PKT_LINE_PROTOCOL_ERROR_PREFIX}empty discovery response"
        )));
    }
    let mut ref_list = Vec::new(); // refs
    let mut capabilities = Vec::new(); // capabilities
    let mut shallow_boundaries = BTreeSet::new();
    let mut saw_header = false; // header seen or not
    let mut processed_first_ref = false;
    let mut saw_version_line = false;
    let mut hash_kind = HashKind::Sha1;

    loop {
        let (bytes_take, pkt_line) = read_pkt_line(&mut response_content)
            .map_err(|error| GitError::NetworkError(error.to_string()))?;
        if bytes_take == 0 {
            if response_content.is_empty() {
                break;
            } else {
                continue;
            }
        }

        if !saw_header && pkt_line.starts_with(b"# service=") {
            let header = String::from_utf8(pkt_line.to_vec()).map_err(|e| {
                GitError::NetworkError(format!("Invalid UTF-8 in response header: {}", e))
            })?;
            tracing::debug!("discovery header: {header:?}");
            saw_header = true;
            continue;
        }
        saw_header = true;

        let pkt_line = String::from_utf8(pkt_line.to_vec())
            .map_err(|e| GitError::NetworkError(format!("Invalid UTF-8 in response: {}", e)))?;
        // A version line only meaningfully opens the advertisement; once a
        // reference was accepted the v0/v1 grammar owns the rest of the stream.
        if !processed_first_ref && let Some(version) = advertised_protocol_version(&pkt_line) {
            if saw_version_line {
                return Err(GitError::NetworkError(
                    "remote advertised more than one Git protocol version line in its discovery response"
                        .to_string(),
                ));
            }
            saw_version_line = true;
            match version {
                // Protocol v1 is the v0 reference advertisement behind a leading
                // `version 1` line: drop the marker and parse the rest as v0.
                "1" => {
                    tracing::debug!("discovery advertisement speaks protocol v1");
                    continue;
                }
                "2" => {
                    let capabilities = collect_v2_capability_lines(&mut response_content);
                    tracing::debug!(
                        "discovery advertisement speaks protocol v2 (capabilities: {capabilities:?}); v2 is not implemented"
                    );
                    return Err(GitError::NetworkError(
                        PROTOCOL_V2_UNSUPPORTED_MESSAGE.to_string(),
                    ));
                }
                _ => {
                    return Err(GitError::NetworkError(
                        UNSUPPORTED_PROTOCOL_VERSION_MESSAGE.to_string(),
                    ));
                }
            }
        }
        if let Some(oid) = pkt_line.strip_prefix("shallow ") {
            let oid = oid.trim_end_matches('\n');
            if !processed_first_ref {
                return Err(GitError::NetworkError(
                    "Unexpected shallow boundary in reference advertisement".to_string(),
                ));
            }
            let canonical_oid = validate_discovery_oid(hash_kind, oid).map_err(|_| {
                GitError::NetworkError(format!(
                    "Invalid shallow boundary object id '{oid}' in reference advertisement"
                ))
            })?;
            shallow_boundaries.insert(canonical_oid);
            if shallow_boundaries.len() > MAX_ADVERTISED_SHALLOW_BOUNDARIES {
                return Err(GitError::NetworkError(format!(
                    "remote advertised more than {MAX_ADVERTISED_SHALLOW_BOUNDARIES} distinct shallow boundaries; deepen the source repository before retrying"
                )));
            }
            continue;
        }
        let (hash, rest) = pkt_line.split_once(' ').ok_or_else(|| {
            GitError::NetworkError("Invalid reference format, missing object id".to_string())
        })?;
        let rest = rest.trim();

        if !processed_first_ref {
            let (reference, caps) = match rest.split_once('\0') {
                Some((r, c)) => (r, c),
                None => (rest, ""),
            };
            if !caps.is_empty() {
                capabilities = caps
                    .split(' ')
                    .filter(|cap| !cap.is_empty())
                    .map(|cap| cap.to_string())
                    .collect();
            }
            // Capability-first: wire kind comes only from object-format (default sha1).
            hash_kind = wire_kind_from_capabilities(&capabilities)?;
            let canonical_hash = validate_discovery_oid(hash_kind, hash)?;

            if !caps.is_empty() {
                let caps = caps.split(' ').collect::<Vec<&str>>();
                tracing::debug!("capability declarations: {:?}", caps);
            }

            if canonical_hash == ObjectHash::zero_str(hash_kind) {
                tracing::debug!(
                    "discovery for {:?} returned zero hash, treating as empty repository",
                    service
                );
                // Empty refs end semantic discovery, not validation of the response framing.
                while !response_content.is_empty() {
                    read_pkt_line(&mut response_content)
                        .map_err(|error| GitError::NetworkError(error.to_string()))?;
                }
                break;
            }

            if reference != "capabilities^{}" {
                ref_list.push(DiscoveredReference {
                    _hash: canonical_hash,
                    _ref: reference.to_string(),
                });
            }
            processed_first_ref = true;
        } else {
            let canonical_hash = validate_discovery_oid(hash_kind, hash)?;
            ref_list.push(DiscoveredReference {
                _hash: canonical_hash,
                _ref: rest.to_string(),
            });
        }
    }

    Ok(DiscoveryResult {
        refs: ref_list,
        capabilities,
        shallow_boundaries: shallow_boundaries.into_iter().collect(),
        hash_kind,
        version: ProtocolVersion::V0,
    })
}

pub fn generate_upload_pack_content(
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
) -> Bytes {
    generate_upload_pack_content_inner(have, want, shallow, depth, false, None)
}

/// Build a v0/v1 request using the server's advertised shallow capability.
pub fn generate_upload_pack_content_with_capabilities(
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
    advertised_capabilities: &[String],
) -> Result<Bytes, IoError> {
    generate_upload_pack_content_with_capabilities_and_filter(
        have,
        want,
        shallow,
        depth,
        advertised_capabilities,
        None,
    )
}

/// Build a v0/v1 upload-pack request using the server's advertised `shallow`
/// and `filter` capabilities.
///
/// When `filter` is `Some(spec)` and the server advertises `filter`, the
/// request negotiates the `filter` capability on the first `want` line and
/// appends a `filter <spec>\n` pkt-line before the flush. When the server does
/// not advertise `filter`, prints Git's standard fallback warning and omits
/// the filter so the fetch degrades to a full pack.
pub fn generate_upload_pack_content_with_capabilities_and_filter(
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
    advertised_capabilities: &[String],
    filter: Option<&str>,
) -> Result<Bytes, IoError> {
    let supports_shallow = advertised_capabilities.iter().any(|cap| cap == "shallow");
    if !supports_shallow && (depth.is_some() || !shallow.is_empty()) {
        return Err(IoError::other(MissingShallowCapability));
    }
    let effective_filter = match filter.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => {
            if server_advertises_filter(advertised_capabilities, ProtocolVersion::V0) {
                Some(spec)
            } else {
                eprintln!("warning: {FILTER_NOT_RECOGNIZED_WARNING}");
                None
            }
        }
        None => None,
    };
    Ok(generate_upload_pack_content_inner(
        have,
        want,
        shallow,
        depth,
        supports_shallow,
        effective_filter,
    ))
}

pub(crate) fn verify_shallow_advertisement_unchanged(
    expected: &[String],
    actual: &[String],
) -> Result<(), IoError> {
    let expected: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    let actual: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    if expected == actual {
        Ok(())
    } else {
        Err(IoError::other(ChangedShallowAdvertisement))
    }
}

fn generate_upload_pack_content_inner(
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
    supports_shallow: bool,
    filter: Option<&str>,
) -> Bytes {
    let mut buf = BytesMut::new();
    let mut write_first_line = false;

    // `include-tag` asks the server to also send annotated tag objects that
    // point at objects in the returned pack — this powers Git's default tag
    // auto-follow on `fetch`. Servers that don't support it ignore it.
    // `ofs-delta` lets the server delta-compress objects against earlier objects
    // in the SAME pack by offset (smaller transfers). git-internal's pack decoder
    // resolves OffsetDelta objects, so it is safe to advertise. `thin-pack` is
    // deliberately NOT advertised: a thin pack deltas against objects OUTSIDE the
    // pack, which the self-contained decoder cannot complete. `report-status` is a
    // push (receive-pack) capability and has no place on an upload-pack want line.
    let mut requested_caps = vec![
        "side-band-64k",
        "multi_ack_detailed",
        "ofs-delta",
        "include-tag",
    ];
    if supports_shallow {
        requested_caps.push("shallow");
    }
    if filter.is_some() {
        requested_caps.push("filter");
    }
    match get_wire_hash_kind() {
        HashKind::Sha1 => {}
        HashKind::Sha256 => requested_caps.push("object-format=sha256"),
        HashKind::Blake3 => requested_caps.push("object-format=blake3"),
    }
    let requested_caps = requested_caps.join(" ");
    for w in want {
        if !write_first_line {
            add_pkt_line_string(
                &mut buf,
                format!(
                    "want {w} {requested_caps} agent=libra/{}\n",
                    env!("CARGO_PKG_VERSION")
                )
                .to_string(),
            );
            write_first_line = true;
        } else {
            add_pkt_line_string(&mut buf, format!("want {w}\n").to_string());
        }
    }

    for oid in shallow {
        add_pkt_line_string(&mut buf, format!("shallow {oid}\n"));
    }

    // Add deepen line if depth is specified
    if let Some(d) = depth {
        add_pkt_line_string(&mut buf, format!("deepen {d}\n").to_string());
    }

    if let Some(spec) = filter {
        add_pkt_line_string(&mut buf, format!("filter {spec}\n"));
    }

    buf.extend(b"0000");
    for h in have {
        add_pkt_line_string(&mut buf, format!("have {h}\n").to_string());
    }

    add_pkt_line_string(&mut buf, "done\n".to_string());

    buf.freeze()
}

impl From<Branch> for DiscoveredReference {
    fn from(branch: Branch) -> Self {
        let _ref = if branch.name.starts_with("refs/") {
            branch.name.clone()
        } else {
            match branch.remote {
                Some(remote) => format!("refs/remotes/{}/{}", remote, branch.name),
                None => format!("refs/heads/{}", branch.name),
            }
        };
        DiscoveredReference {
            _hash: branch.commit.to_string(),
            _ref,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::git_protocol::PktLineError;

    fn discovery_error(input: &[u8]) -> String {
        match parse_discovered_references(Bytes::copy_from_slice(input), ServiceType::UploadPack) {
            Err(GitError::NetworkError(detail)) => detail,
            other => panic!("expected a network error, received {other:?}"),
        }
    }

    fn advertisement(hash: &str, caps: &str) -> Bytes {
        let mut bytes = BytesMut::new();
        add_pkt_line_string(&mut bytes, "# service=git-upload-pack\n".to_string());
        bytes.extend_from_slice(b"0000");
        add_pkt_line_string(&mut bytes, format!("{hash} refs/heads/main\0{caps}\n"));
        bytes.extend_from_slice(b"0000");
        bytes.freeze()
    }

    /// Advertisement that opens with a `version <n>` line, followed by the
    /// given payload lines (capabilities for v2, references for v1).
    fn versioned_advertisement(version: &str, payload: &[String], header: bool) -> Bytes {
        let mut bytes = BytesMut::new();
        if header {
            add_pkt_line_string(&mut bytes, "# service=git-upload-pack\n".to_string());
            bytes.extend_from_slice(b"0000");
        }
        add_pkt_line_string(&mut bytes, format!("version {version}\n"));
        for line in payload {
            add_pkt_line_string(&mut bytes, line.clone());
        }
        bytes.extend_from_slice(b"0000");
        bytes.freeze()
    }

    fn discovery_error_for(input: &[u8], service: ServiceType) -> String {
        match parse_discovered_references(Bytes::copy_from_slice(input), service) {
            Err(GitError::NetworkError(detail)) => detail,
            other => panic!("expected a network error, received {other:?}"),
        }
    }

    #[test]
    fn pkt_line_discovery_propagates_pkt_line_error() {
        assert_eq!(
            discovery_error(b"0008abc"),
            PktLineError::TruncatedPayload.to_string()
        );
    }

    #[test]
    fn pkt_line_discovery_marker_prefix_contract() {
        let detail = discovery_error(b"0001");
        assert!(detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX));
        assert_eq!(detail.matches(PKT_LINE_PROTOCOL_ERROR_PREFIX).count(), 1);
        assert_eq!(
            detail,
            "pkt-line protocol error: frame length is smaller than the four-byte header"
        );
    }

    #[test]
    fn pkt_line_discovery_marker_detection_semantics_starts_with() {
        let detail = discovery_error(b"0001");
        assert!(detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX));
        for wrapped in [
            format!("network error: {detail}"),
            format!(" {detail}"),
            detail.to_uppercase(),
        ] {
            assert!(!wrapped.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX));
        }
    }

    #[test]
    fn pkt_line_discovery_capability_echo_fixed_phrase() {
        let bytes = advertisement(&"1".repeat(40), "object-format=unsupported");
        assert_eq!(
            discovery_error(&bytes),
            "Unsupported object format capability"
        );
    }

    #[test]
    fn pkt_line_discovery_capability_echo_sentinel() {
        let sentinel = "PRIVATE_CAPABILITY_SENTINEL\x1b[31m";
        let bytes = advertisement(&"1".repeat(40), &format!("object-format={sentinel}"));
        let detail = discovery_error(&bytes);
        assert_eq!(detail, "Unsupported object format capability");
        assert!(!detail.contains(sentinel));
        assert!(!detail.contains('\x1b'));
    }

    #[test]
    fn pkt_line_discovery_rejects_empty_response() {
        assert_eq!(
            discovery_error(b""),
            format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}empty discovery response")
        );
        for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
            let result = parse_discovered_references(Bytes::from_static(b"0000"), service)
                .expect("valid flush");
            assert!(result.refs.is_empty());
        }
    }

    #[test]
    fn pkt_line_discovery_rejects_malformed_no_panic() {
        for malformed in [
            b"0".as_slice(),
            b"00",
            b"000",
            b"\xff000",
            b"zzzz",
            b"+004",
            b"0001",
            b"0002",
            b"0003",
            b"0008abc",
        ] {
            // A panic fails this test directly; also exercise a later discovery frame.
            assert!(discovery_error(malformed).starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX));
            let mut response = BytesMut::new();
            add_pkt_line_string(&mut response, "# service=git-upload-pack\n".to_string());
            response.extend_from_slice(b"0000");
            response.extend_from_slice(malformed);
            assert!(discovery_error(&response).starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX));
        }
    }

    #[test]
    fn pkt_line_discovery_valid_response_regression() {
        for (kind, width, cap) in [
            (HashKind::Sha1, 40, "object-format=sha1"),
            (HashKind::Sha256, 64, "object-format=sha256"),
            (HashKind::Blake3, 64, "object-format=blake3"),
        ] {
            for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
                let hash = "1".repeat(width);
                let result = parse_discovered_references(advertisement(&hash, cap), service)
                    .expect("valid advertisement");
                assert_eq!(result.hash_kind, kind);
                assert_eq!(result.capabilities, vec![cap]);
                assert_eq!(
                    result.refs,
                    vec![DiscoveredReference {
                        _hash: hash,
                        _ref: "refs/heads/main".to_string()
                    }]
                );
                let empty =
                    parse_discovered_references(advertisement(&"0".repeat(width), cap), service)
                        .expect("valid empty repository");
                assert!(empty.refs.is_empty());
                assert_eq!(empty.hash_kind, kind);
            }
        }
    }

    #[test]
    fn discovery_reports_protocol_v2_only_remote() {
        // The v2 capability section as Git 2.x advertises it over smart HTTP
        // and git://: `version 2`, then one capability per pkt-line.
        let payload = [
            "agent=git/2.43.0".to_string(),
            "ls-refs=unborn".to_string(),
            "fetch=shallow wait-for-done".to_string(),
            "object-format=sha1".to_string(),
            "server-option".to_string(),
            "session-id=REMOTE_V2_SESSION_SENTINEL".to_string(),
        ];
        for header in [true, false] {
            for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
                let detail =
                    discovery_error_for(&versioned_advertisement("2", &payload, header), service);
                assert_eq!(
                    detail, PROTOCOL_V2_UNSUPPORTED_MESSAGE,
                    "{service:?}/{header}"
                );
                // The version line and the capability list are not references.
                assert!(!detail.contains("Invalid object id"));
                assert!(!detail.contains("refs/heads"));
                // Remote-controlled capability text must not reach the message.
                assert!(!detail.contains("REMOTE_V2_SESSION_SENTINEL"));
                assert!(!detail.contains("session-id"));
            }
        }
    }

    #[test]
    fn protocol_v2_diagnosis_prefix_drives_command_error_mapping() {
        // Command error mapping classifies the diagnosis by this prefix; keep
        // the message and the signal in sync.
        assert!(PROTOCOL_V2_UNSUPPORTED_MESSAGE.starts_with(PROTOCOL_V2_UNSUPPORTED_SIGNAL));
        assert!(is_protocol_v2_unsupported(PROTOCOL_V2_UNSUPPORTED_MESSAGE));
        assert!(!is_protocol_v2_unsupported(
            "network error: connection reset"
        ));
        assert!(!is_protocol_v2_unsupported(""));
    }

    #[test]
    fn discovery_reports_protocol_v2_without_a_capability_section() {
        // Some servers answer a v2 flush-only advertisement; the version line
        // alone still identifies the protocol.
        let detail = discovery_error(&versioned_advertisement("2", &[], true));
        assert_eq!(detail, PROTOCOL_V2_UNSUPPORTED_MESSAGE);
        assert!(!detail.contains("Invalid object id"));
    }

    #[test]
    fn discovery_accepts_protocol_v1_version_line_with_v0_grammar() {
        // Protocol v1 is the v0 advertisement behind a leading `version 1`
        // line: the parse result must be identical to the v0 fixture.
        let hash = "1".repeat(40);
        let caps = "multi_ack_detailed side-band-64k ofs-delta object-format=sha1";
        let reference = format!("{hash} refs/heads/main\0{caps}\n");
        let v1 = versioned_advertisement("1", &[reference], true);
        let v0 = advertisement(&hash, caps);

        for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
            let v1_result =
                parse_discovered_references(v1.clone(), service).expect("v1 advertisement");
            let v0_result = parse_discovered_references(v0.clone(), service).expect("v0 fixture");
            assert_eq!(v1_result.refs, v0_result.refs, "{service:?}");
            assert_eq!(
                v1_result.capabilities, v0_result.capabilities,
                "{service:?}"
            );
            assert_eq!(v1_result.hash_kind, v0_result.hash_kind, "{service:?}");
            assert_eq!(v1_result.refs.len(), 1, "{service:?}");
        }
    }

    #[test]
    fn discovery_rejects_unknown_protocol_version_without_echoing_it() {
        for version in ["0", "3", "2-SENTINEL\x1b[31m"] {
            let detail = discovery_error(&versioned_advertisement(version, &[], true));
            assert_eq!(
                detail, UNSUPPORTED_PROTOCOL_VERSION_MESSAGE,
                "version={version:?}"
            );
            assert!(!detail.contains("SENTINEL"));
            assert!(!detail.contains('\x1b'));
        }
    }

    #[test]
    fn discovery_rejects_repeated_protocol_version_line() {
        let hash = "1".repeat(40);
        let mut wire = BytesMut::new();
        add_pkt_line_string(&mut wire, "# service=git-upload-pack\n".to_string());
        wire.extend_from_slice(b"0000");
        add_pkt_line_string(&mut wire, "version 1\n".to_string());
        add_pkt_line_string(&mut wire, "version 1\n".to_string());
        add_pkt_line_string(&mut wire, format!("{hash} refs/heads/main\0multi_ack\n"));
        wire.extend_from_slice(b"0000");

        let detail = discovery_error(&wire);
        assert!(
            detail.contains("more than one Git protocol version line"),
            "{detail}"
        );
    }

    #[test]
    fn parse_discovery_does_not_infer_sha256_from_64_hex() {
        // Capability-first: missing object-format ⇒ sha1; a 64-hex OID must not
        // be inferred as sha256 (or blake3) from width alone.
        let hash = "1".repeat(64);
        let err = discovery_error(&advertisement(&hash, "multi_ack"));
        assert!(
            err.contains("Invalid object id") && err.contains("sha1"),
            "expected sha1 width rejection, got {err}"
        );
        // Explicit sha256 capability still accepts 64-hex.
        let ok = parse_discovered_references(
            advertisement(&hash, "object-format=sha256"),
            ServiceType::UploadPack,
        )
        .expect("sha256 capability accepts 64-hex");
        assert_eq!(ok.hash_kind, HashKind::Sha256);
        // Blake3 capability also accepts 64-hex (not inferred from length).
        let blake3 = parse_discovered_references(
            advertisement(&hash, "object-format=blake3"),
            ServiceType::UploadPack,
        )
        .expect("blake3 capability accepts 64-hex");
        assert_eq!(blake3.hash_kind, HashKind::Blake3);
        // No capability + 40-hex remains sha1.
        let sha1 = parse_discovered_references(
            advertisement(&"a".repeat(40), "multi_ack"),
            ServiceType::UploadPack,
        )
        .expect("default sha1");
        assert_eq!(sha1.hash_kind, HashKind::Sha1);
    }

    #[test]
    fn protocol_rejects_tagged_id() {
        for tagged in [
            format!("sha256:{}", "1".repeat(64)),
            format!("blake3:{}", "1".repeat(64)),
            format!("sha1:{}", "1".repeat(40)),
        ] {
            let err = discovery_error(&advertisement(&tagged, "object-format=sha256"));
            assert!(
                err.contains("Tagged object id"),
                "tagged wire id must fail closed: {err}"
            );
        }
    }

    #[test]
    fn protocol_rejects_conflicting_object_format() {
        let hash = "1".repeat(64);
        for caps in [
            "object-format=sha256 object-format=blake3",
            "object-format=blake3 object-format=sha256",
            "object-format=sha256 object-format=sha256",
            "multi_ack object-format=sha1 object-format=sha256",
        ] {
            let err = discovery_error(&advertisement(&hash, caps));
            assert_eq!(
                err, "Conflicting object-format capabilities",
                "caps={caps:?}"
            );
        }
    }

    fn empty_advertisement_with_tail(width: usize, cap: &str, tail: &[u8]) -> Bytes {
        let mut bytes = BytesMut::new();
        add_pkt_line_string(&mut bytes, "# service=git-upload-pack\n".to_string());
        bytes.extend_from_slice(b"0000");
        add_pkt_line_string(
            &mut bytes,
            format!("{} capabilities^{{}}\0{cap}\n", "0".repeat(width)),
        );
        bytes.extend_from_slice(tail);
        bytes.freeze()
    }

    #[test]
    fn pkt_line_empty_discovery_rejects_malformed_tail() {
        use crate::git_protocol::PktFrameError;

        let cases: &[(&[u8], PktLineError)] = &[
            (b"0", PktLineError::TruncatedHeader),
            (b"00", PktLineError::TruncatedHeader),
            (b"000", PktLineError::TruncatedHeader),
            (b"\xff000", PktLineError::InvalidHeaderEncoding),
            (b"zzzz", PktLineError::InvalidHexHeader),
            (b"+004", PktLineError::InvalidHexHeader),
            (b" 004", PktLineError::InvalidHexHeader),
            (
                b"0001",
                PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            ),
            (
                b"0002",
                PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            ),
            (
                b"0003",
                PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            ),
            (b"0008abc", PktLineError::TruncatedPayload),
            (
                b"ffffREMOTE_EMPTY_TAIL_SECRET",
                PktLineError::TruncatedPayload,
            ),
        ];
        for (width, cap) in [(40, "object-format=sha1"), (64, "object-format=sha256")] {
            for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
                for (tail, expected) in cases {
                    // Also reject a corrupt later frame after accepted empty frames.
                    for prefix in [b"".as_slice(), b"0004", b"00000004"] {
                        let suffix = [prefix, tail].concat();
                        let error = parse_discovered_references(
                            empty_advertisement_with_tail(width, cap, &suffix),
                            service,
                        )
                        .expect_err("zero object ID must not hide malformed framing");
                        let GitError::NetworkError(detail) = error else {
                            panic!("expected network error, got {error:?}");
                        };
                        assert_eq!(
                            detail,
                            expected.to_string(),
                            "{width}/{service:?}/{suffix:?}"
                        );
                        assert_eq!(detail.matches(PKT_LINE_PROTOCOL_ERROR_PREFIX).count(), 1);
                        assert!(!detail.contains("REMOTE_EMPTY_TAIL_SECRET"));
                    }
                }
            }
        }
    }

    #[test]
    fn pkt_line_empty_discovery_preserves_valid_tail() {
        let maximum = [b"ffff".as_slice(), &vec![b'x'; 0xffff - 4], b"0000"].concat();
        for (kind, width, cap) in [
            (HashKind::Sha1, 40, "object-format=sha1"),
            (HashKind::Sha256, 64, "object-format=sha256"),
        ] {
            for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
                // Missing flush and semantically unused payloads retain the existing
                // parser behavior; this fix validates framing only, not new grammar.
                for tail in [
                    b"".as_slice(),
                    b"0000",
                    b"0004",
                    b"0004000000040000",
                    maximum.as_slice(),
                ] {
                    let caps = format!("multi_ack {cap}");
                    let result = parse_discovered_references(
                        empty_advertisement_with_tail(width, &caps, tail),
                        service,
                    )
                    .expect("existing valid frame semantics stay compatible");
                    assert!(result.refs.is_empty());
                    assert_eq!(result.hash_kind, kind);
                    assert_eq!(result.capabilities, ["multi_ack", cap]);
                }
            }
        }
    }

    #[test]
    fn upload_pack_want_line_advertises_expected_capabilities() {
        let have: Vec<String> = Vec::new();
        let want = vec!["1".repeat(40)];
        let body = generate_upload_pack_content(&have, &want, &[], None);
        let text = String::from_utf8_lossy(&body);

        // The first `want` line carries the capability list + agent string.
        for cap in [
            "side-band-64k",
            "multi_ack_detailed",
            "ofs-delta",
            "include-tag",
        ] {
            assert!(text.contains(cap), "want line must advertise {cap}: {text}");
        }
        assert!(
            text.contains("agent=libra/"),
            "want line must send an agent string: {text}"
        );
        // Intentionally NOT advertised: a thin pack would delta against objects
        // outside the pack, which the self-contained decoder cannot complete.
        assert!(
            !text.contains("thin-pack"),
            "thin-pack must not be advertised: {text}"
        );
        // sha1 default: do not advertise object-format.
        assert!(
            !text.contains("object-format="),
            "sha1 want line must omit object-format: {text}"
        );

        set_wire_hash_kind(HashKind::Sha256);
        let sha256_body = generate_upload_pack_content(&[], &["1".repeat(64)], &[], None);
        let sha256_text = String::from_utf8_lossy(&sha256_body);
        assert!(
            sha256_text.contains("object-format=sha256"),
            "sha256 want line must advertise object-format=sha256: {sha256_text}"
        );
        assert!(
            !sha256_text.contains("object-format=blake3"),
            "sha256 want must not advertise blake3: {sha256_text}"
        );

        set_wire_hash_kind(HashKind::Blake3);
        let blake3_body = generate_upload_pack_content(&[], &["1".repeat(64)], &[], None);
        let blake3_text = String::from_utf8_lossy(&blake3_body);
        assert!(
            blake3_text.contains("object-format=blake3"),
            "blake3 want line must advertise object-format=blake3: {blake3_text}"
        );
        assert!(
            !blake3_text.contains("object-format=sha256"),
            "blake3 want must not advertise sha256: {blake3_text}"
        );
        set_wire_hash_kind(HashKind::Sha1);
    }

    #[test]
    fn missing_shallow_capability_is_typed_and_keeps_actionable_display() {
        let want = vec!["1".repeat(40)];
        for (boundaries, depth) in [(Vec::new(), Some(1)), (vec!["2".repeat(40)], None)] {
            let error =
                generate_upload_pack_content_with_capabilities(&[], &want, &boundaries, depth, &[])
                    .expect_err("depth and existing boundaries require server shallow support");
            assert!(is_missing_shallow_capability(&error));
            assert_eq!(error.kind(), std::io::ErrorKind::Other);
            assert_eq!(
                error.to_string(),
                "remote did not advertise the Git 'shallow' capability; cannot request --depth or send existing shallow boundaries; use a server with shallow support"
            );

            let contextual = IoError::other(error);
            assert!(is_missing_shallow_capability(&contextual));
        }

        let request = generate_upload_pack_content_with_capabilities(&[], &want, &[], None, &[])
            .expect("full fetch does not require shallow support");
        assert!(!request.is_empty());
        assert!(!is_missing_shallow_capability(&IoError::other(
            "remote did not advertise the Git 'shallow' capability"
        )));
    }

    #[test]
    fn second_upload_pack_shallow_advertisement_must_match_first() {
        let boundary = "1".repeat(40);
        let other = "2".repeat(40);
        assert!(
            verify_shallow_advertisement_unchanged(
                std::slice::from_ref(&boundary),
                std::slice::from_ref(&boundary),
            )
            .is_ok()
        );
        let error = verify_shallow_advertisement_unchanged(&[other], &[])
            .expect_err("changed boundary set must fail before want lines are sent");
        assert!(is_shallow_advertisement_changed(&error));
        assert!(!is_missing_shallow_capability(&error));
        assert!(
            error
                .to_string()
                .contains("changed between discovery and fetch")
        );
        assert!(is_shallow_advertisement_changed(&IoError::other(error)));
        assert!(!is_shallow_advertisement_changed(&IoError::other(
            "remote shallow boundaries changed between discovery and fetch"
        )));
    }

    #[test]
    fn upload_pack_discovery_bounds_distinct_shallow_advertisements() {
        let oid = "1".repeat(40);
        let mut wire = BytesMut::new();
        add_pkt_line_string(&mut wire, format!("{oid} HEAD\0shallow\n"));
        for number in 0..=MAX_ADVERTISED_SHALLOW_BOUNDARIES {
            add_pkt_line_string(&mut wire, format!("shallow {number:040x}\n"));
        }
        wire.extend_from_slice(b"0000");
        let error = parse_discovered_references(wire.freeze(), ServiceType::UploadPack)
            .expect_err("unbounded source shallows must not trigger unbounded storage probes");
        assert!(error.to_string().contains("more than 4096"), "{error}");
    }

    #[test]
    fn upload_pack_discovery_canonicalizes_shallow_oid_case() {
        let reference = "1".repeat(40);
        let upper = "A".repeat(40);
        let lower = "a".repeat(40);
        let mut wire = BytesMut::new();
        add_pkt_line_string(&mut wire, format!("{reference} HEAD\0shallow\n"));
        add_pkt_line_string(&mut wire, format!("shallow {upper}\n"));
        add_pkt_line_string(&mut wire, format!("shallow {lower}\n"));
        wire.extend_from_slice(b"0000");

        let discovery = parse_discovered_references(wire.freeze(), ServiceType::UploadPack)
            .expect("mixed-case forms of one valid boundary must parse once");
        assert_eq!(discovery.shallow_boundaries, vec![lower]);
        verify_shallow_advertisement_unchanged(&discovery.shallow_boundaries, &["a".repeat(40)])
            .expect("canonical boundary must compare equal across advertisements");
    }

    #[test]
    fn upload_pack_v0_filter_negotiation_respects_capability() {
        let want = vec!["1".repeat(40)];
        let caps_with_filter = vec!["shallow".to_string(), "filter".to_string()];
        let body = generate_upload_pack_content_with_capabilities_and_filter(
            &[],
            &want,
            &[],
            None,
            &caps_with_filter,
            Some("combine:blob:none+tree:1"),
        )
        .expect("filtered v0 request");
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(" filter "),
            "first want line must negotiate filter capability: {text}"
        );
        assert!(
            text.contains("filter combine:blob:none+tree:1\n"),
            "must emit filter pkt-line before flush: {text}"
        );
        let filter_pos = text.find("filter combine:blob:none+tree:1\n").unwrap();
        let flush_pos = text.find("0000").unwrap();
        assert!(filter_pos < flush_pos, "filter line must precede flush");

        let fallback = generate_upload_pack_content_with_capabilities_and_filter(
            &[],
            &want,
            &[],
            None,
            &["shallow".to_string()],
            Some("blob:none"),
        )
        .expect("fallback v0 request without filter capability");
        let fallback_text = String::from_utf8_lossy(&fallback);
        assert!(
            !fallback_text.contains("filter blob:none"),
            "must omit filter line when server did not advertise filter: {fallback_text}"
        );
        assert!(
            !fallback_text.contains(" filter "),
            "must not negotiate filter capability when unadvertised: {fallback_text}"
        );
    }

    #[test]
    fn object_filter_parse_dedup_and_url_encoding() {
        let dup = ObjectFilter::parse_many(&["blob:none".to_string(), "blob:none".to_string()])
            .expect("dedup duplicate filters");
        assert_eq!(dup, Some(ObjectFilter::BlobNone));
        assert_eq!(
            dup.as_ref().map(ObjectFilter::config_value).as_deref(),
            Some("blob:none")
        );

        let combined = ObjectFilter::parse_many(&["blob:none".to_string(), "tree:1".to_string()])
            .expect("combine filters");
        assert_eq!(
            combined.as_ref().map(ObjectFilter::config_value).as_deref(),
            Some("combine:blob:none+tree:1")
        );

        let limit = ObjectFilter::parse_spec("blob:limit=1k").expect("blob:limit=1k");
        assert_eq!(limit, ObjectFilter::BlobLimit(1024));
        assert_eq!(limit.config_value(), "blob:limit=1024");

        let plus_sparse = ObjectFilter::parse_many(&[
            "blob:limit=1k".to_string(),
            "sparse:oid=main:sp+1".to_string(),
        ])
        .expect("combine with + in sparse:oid");
        let encoded = plus_sparse.as_ref().unwrap().config_value();
        assert_eq!(encoded, "combine:blob:limit=1024+sparse:oid=main:sp%2b1");
        let roundtrip =
            ObjectFilter::parse_spec(&encoded).expect("roundtrip percent-encoded combine");
        assert_eq!(Some(roundtrip), plus_sparse);

        assert!(ObjectFilter::parse_spec("sparse:path=/tmp/foo").is_err());
        assert!(ObjectFilter::parse_spec("combine:").is_err());
        assert!(ObjectFilter::parse_spec("object:type=bogus").is_err());
        assert!(ObjectFilter::parse_spec("tree:-1").is_err());
    }
}
