//! Hidden `receive-pack` plumbing command implementing Git wire protocol v0/v1
//! over stdio with `--namespace` / `GIT_NAMESPACE` support (Issue #1048,
//! `I1048-06`).
//!
//! # Wire Protocol & Failure Contract
//! - Resolves the effective namespace via [`namespace::resolve_namespace_from_env`]
//!   before emitting any wire output or touching repository state.
//! - Opens the target repository by path (`<directory>`), never switching the
//!   process working directory.
//! - Advertises refs using unprefixed client refnames (`refs/heads/...`,
//!   `refs/tags/...`) with capabilities `report-status delete-refs
//!   object-format=<kind>` (deliberately omitting `atomic`).
//! - Immediate EOF or empty flush-pkt after advertisement exits cleanly with
//!   zero mutations (supporting separate discovery and push child processes).
//! - Parses and validates ALL command pkt-lines, capabilities, OID formats, and
//!   refnames before receiving/unpacking the pack or mutating any ref.
//! - Bounds command section size, command count, and pack stream size against
//!   unbounded memory exhaustion by spooling incoming pack bytes directly to a
//!   temporary file in `objects/pack/`.
//! - Validates, syncs, indexes, and durably publishes the received pack into
//!   `objects/pack/` under the shared `PackInstallLock` with a `.keep` GC pin
//!   held across target-object probes and ref CAS updates.
//! - Enforces `receive.denyDeletes`, `receive.denyNonFastForwards`, and atomic
//!   `receive.denyCurrentBranch` policy checks alongside single-ref CAS updates.
//! - Emits `report-status` (`unpack ok`, per-ref `ok <ref>` / `ng <ref> <reason>`,
//!   flush-pkt) using the client's unprefixed refname.

use std::{
    collections::{HashSet, VecDeque},
    fmt, fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use bytes::BytesMut;
use clap::Parser;
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::object::types::ObjectType,
    utils::HashAlgorithm,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, QueryFilter,
    QueryOrder, Statement, TransactionError,
};

use crate::{
    command::index_pack,
    git_protocol::add_pkt_line_string,
    internal::{
        config::{ConfigKv, ConfigKvEntry, parse_git_bool},
        db::write_transaction,
        model::reference,
        protocol::namespace::{self, GitNamespace, NamespaceRefCasOutcome},
    },
    storage::{
        StorageBackendKind,
        git_store::{RefKey, RefTarget},
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        pack_install_lock::PackInstallLock,
        util::try_get_storage_path,
    },
};

/// Maximum single pkt-line byte length per the Git wire protocol specification.
const MAX_PKT_LINE_LEN: usize = 65_520;
/// Maximum number of `<old> <new> <ref>` commands accepted in one push batch.
const MAX_COMMAND_COUNT: usize = 10_000;
/// Maximum total bytes accepted in the command pkt-line section (16 MiB).
const MAX_COMMAND_SECTION_BYTES: usize = 16 * 1024 * 1024;
/// Maximum received pack payload bytes (1 GiB, matching `MAX_BUNDLE_BYTES`).
const MAX_RECEIVE_PACK_BYTES: u64 = 1 << 30;
/// Streaming I/O buffer size (64 KiB) used for spooling, hashing, and comparing packs.
const STREAM_BUF_BYTES: usize = 64 * 1024;
/// Maximum commits visited during a fast-forward ancestry walk before failing closed.
const MAX_ANCESTOR_WALK_COMMITS: usize = 1_000_000;
/// Maximum raw commit header bytes scanned per commit during fast-forward ancestry checks (512 KiB).
const MAX_COMMIT_HEADER_SCAN_BYTES: usize = 512 * 1024;
/// Maximum `parent <oid>` headers scanned per commit during fast-forward ancestry checks.
const MAX_COMMIT_PARENTS: usize = 4_096;

/// Receive objects and reference updates pushed over Git wire protocol v0/v1.
#[derive(Parser, Debug)]
pub struct ReceivePackArgs {
    /// Target repository directory.
    #[clap(value_name = "DIRECTORY")]
    pub directory: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpdateCommand {
    old_oid: String,
    new_oid: String,
    refname: String,
    zero_oid: String,
}

impl UpdateCommand {
    fn is_create(&self) -> bool {
        self.old_oid == self.zero_oid
    }

    fn is_delete(&self) -> bool {
        self.new_oid == self.zero_oid
    }

    fn old_opt(&self) -> Option<&str> {
        (!self.is_create()).then_some(self.old_oid.as_str())
    }

    fn new_opt(&self) -> Option<&str> {
        (!self.is_delete()).then_some(self.new_oid.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RefUpdateStatus {
    Ok(String),
    Ng { refname: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DenyCurrentBranch {
    Refuse,
    Warn,
    Ignore,
}

#[derive(Debug, Clone, Copy)]
struct ReceivePolicy {
    is_bare: bool,
    deny_current_branch: DenyCurrentBranch,
    deny_deletes: bool,
    deny_non_fast_forwards: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DefaultNamespaceRef {
    Branch(String),
    Tag(String),
}

fn parse_default_namespace_ref(refname: &str) -> Option<DefaultNamespaceRef> {
    if let Some(branch) = refname.strip_prefix("refs/heads/")
        && !branch.is_empty()
    {
        Some(DefaultNamespaceRef::Branch(branch.to_string()))
    } else if let Some(tag) = refname.strip_prefix("refs/tags/")
        && !tag.is_empty()
    {
        Some(DefaultNamespaceRef::Tag(tag.to_string()))
    } else {
        None
    }
}

fn parse_deny_current_branch(entry: Option<ConfigKvEntry>) -> DenyCurrentBranch {
    match entry
        .as_ref()
        .map(|e| e.value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("warn") => DenyCurrentBranch::Warn,
        Some("ignore") | Some("false") => DenyCurrentBranch::Ignore,
        _ => DenyCurrentBranch::Refuse,
    }
}

fn parse_receive_bool_config(key: &str, entry: Option<ConfigKvEntry>) -> CliResult<bool> {
    let Some(entry) = entry else {
        return Ok(false);
    };
    parse_git_bool(&entry.value).ok_or_else(|| {
        CliError::fatal(format!(
            "invalid boolean value '{}' for config key '{key}'",
            entry.value
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

fn db_err(context: &str, err: impl fmt::Display) -> CliError {
    CliError::fatal(format!("receive-pack failed to {context}: {err}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
}

fn protocol_err(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::NetworkProtocol)
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn sync_file_handle(file: &fs::File, path: &Path, label: &str) -> CliResult<()> {
    file.sync_all().map_err(|err| {
        CliError::fatal(format!(
            "failed to sync {label} '{}': {err}",
            path.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

fn open_regular_file_nofollow(path: &Path) -> io::Result<Option<fs::File>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => {
                if file.metadata()?.file_type().is_file() {
                    Ok(Some(file))
                } else {
                    Ok(None)
                }
            }
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Ok(None),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Ok(None);
        }
        let file = fs::File::open(path)?;
        if file.metadata()?.file_type().is_file() {
            Ok(Some(file))
        } else {
            Ok(None)
        }
    }
}

/// RAII guard for a `pack-<checksum>.keep` GC pin created by this `receive-pack`
/// invocation. Removes ONLY a `.keep` file created by this invocation on drop;
/// pre-existing `.keep` files are never deleted.
struct PackKeepGuard {
    keep_path: Option<PathBuf>,
}

impl PackKeepGuard {
    fn acquire_pin(pack_dir: &Path, keep_path: &Path) -> CliResult<Self> {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(keep_path)
        {
            Ok(mut file) => {
                let write_res = file
                    .write_all(b"receive-pack in-progress\n")
                    .and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = write_res {
                    let _ = fs::remove_file(keep_path);
                    return Err(CliError::fatal(format!(
                        "failed to write pack keep pin '{}': {err}",
                        keep_path.display()
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                if let Err(err) = fsync_dir(pack_dir) {
                    let _ = fs::remove_file(keep_path);
                    return Err(CliError::fatal(format!(
                        "failed to sync pack directory '{}' after creating keep pin: {err}",
                        pack_dir.display()
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                Ok(Self {
                    keep_path: Some(keep_path.to_path_buf()),
                })
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(Self { keep_path: None }),
            Err(err) => Err(CliError::fatal(format!(
                "failed to create pack keep pin '{}': {err}",
                keep_path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        }
    }
}

impl Drop for PackKeepGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.keep_path {
            let _ = fs::remove_file(path);
        }
    }
}

/// Safe entry point for hidden `libra [--namespace=<ns>] receive-pack <dir>`.
pub async fn execute_safe(
    args: ReceivePackArgs,
    namespace_flag: Option<&str>,
    _output: &OutputConfig,
) -> CliResult<()> {
    let namespace = namespace::resolve_namespace_from_env(namespace_flag).map_err(|err| {
        CliError::fatal(err.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;

    let storage_dir = try_get_storage_path(Some(args.directory.clone())).map_err(|err| {
        CliError::fatal(format!(
            "failed to open target repository '{}': {err}",
            args.directory.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::RepoNotFound)
    })?;

    let backend = crate::storage::runtime::detect_repo_backend(&storage_dir).map_err(|err| {
        CliError::fatal(format!(
            "failed to detect target repository backend '{}': {err}",
            storage_dir.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let (hash_kind, advertised_refs) =
        load_advertisement_state(&storage_dir, backend, namespace.as_ref()).await?;
    git_internal::hash::set_hash_kind(hash_kind);

    let hook_config = load_receive_hook_config(&storage_dir, backend).await?;
    let advertised_nonce = hook_config.nonce_seed.as_deref().map(|seed| {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        crate::internal::protocol::local_push::generate_cert_nonce(seed, &args.directory, now_secs)
    });

    // Phase 1: emit v0/v1 reference advertisement and flush stdout.
    {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        write_advertisement(
            &mut out,
            hash_kind,
            &advertised_refs,
            advertised_nonce.as_deref(),
        )?;
    }

    // Phase 2: read bounded command pkt-lines (or signed `push-cert` block) from stdin.
    let mut stdin = io::stdin().lock();
    let Some(parsed) = read_command_section(
        &mut stdin,
        hash_kind,
        namespace.as_ref(),
        advertised_nonce.as_deref(),
    )?
    else {
        // Immediate EOF or empty flush after advertisement: read-only exit.
        return Ok(());
    };

    // Phase 3: if any update is non-delete, stream, validate, sync, and durably
    // publish the pack BEFORE mutating any reference, holding a `.keep` GC pin
    // across all target-object probes and ref CAS updates.
    let needs_pack = parsed.commands.iter().any(|cmd| !cmd.is_delete());
    let pack_keep_guard = if needs_pack {
        match receive_and_install_pack(&mut stdin, &storage_dir, hash_kind).await {
            Ok(guard) => guard,
            Err(err) => {
                if parsed.want_report_status {
                    let stdout = io::stdout();
                    let mut out = stdout.lock();
                    let _ =
                        write_unpack_failure_status(&mut out, &err.to_string(), &parsed.commands);
                }
                return Err(err);
            }
        }
    } else {
        None
    };

    // Phase 4: verify every non-delete target object exists in the target store
    // before mutating any reference.
    let objects_dir = storage_dir.join("objects");
    let storage = ClientStorage::try_init_local(objects_dir).map_err(|err| {
        CliError::fatal(format!("failed to open target object store: {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for cmd in &parsed.commands {
        if cmd.is_delete() {
            continue;
        }
        let target_hash =
            crate::internal::object_format::parse_hex_for_kind(hash_kind, &cmd.new_oid).map_err(
                |err| {
                    protocol_err(format!(
                        "invalid target object id '{}' for '{}': {err}",
                        cmd.new_oid, cmd.refname
                    ))
                },
            )?;
        if !storage.exist_checked(&target_hash).map_err(|err| {
            CliError::fatal(format!(
                "failed to inspect target object {target_hash}: {err}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })? {
            let reason = format!("missing target object {}", cmd.new_oid);
            if parsed.want_report_status {
                let stdout = io::stdout();
                let mut out = stdout.lock();
                let _ = write_unpack_failure_status(&mut out, &reason, &parsed.commands);
            }
            return Err(protocol_err(reason));
        }
    }

    // Phase 4.5: if a push certificate was supplied, persist it as a blob and
    // verify its nonce + OpenPGP signature, then run target `pre-receive` and
    // per-ref `update` hooks with `GIT_PUSH_CERT*` env vars.
    let cert_env = if let Some(ref cert) = parsed.push_cert {
        Some(
            crate::internal::protocol::local_push::verify_and_store_push_cert(
                &storage,
                hash_kind,
                &args.directory,
                cert,
                hook_config.nonce_seed.as_deref(),
                hook_config.nonce_slop,
                hook_config.gpg_program.as_deref(),
            )
            .map_err(protocol_err)?,
        )
    } else {
        None
    };

    let hooks_dir = crate::internal::protocol::local_push::resolve_target_hooks_dir(
        &storage_dir,
        hook_config.hooks_path.as_deref(),
    );
    let hook_lines: Vec<(String, String, String)> = parsed
        .commands
        .iter()
        .map(|cmd| {
            (
                cmd.old_oid.clone(),
                cmd.new_oid.clone(),
                cmd.refname.clone(),
            )
        })
        .collect();

    if let Err(reason) = crate::internal::protocol::local_push::run_pre_receive_hook(
        &storage_dir,
        &hooks_dir,
        &hook_lines,
        cert_env.as_ref(),
    ) {
        let statuses: Vec<RefUpdateStatus> = parsed
            .commands
            .iter()
            .map(|cmd| RefUpdateStatus::Ng {
                refname: cmd.refname.clone(),
                reason: reason.clone(),
            })
            .collect();
        drop(pack_keep_guard);
        if parsed.want_report_status {
            let stdout = io::stdout();
            let mut out = stdout.lock();
            write_report_status(&mut out, &statuses)?;
        }
        return Ok(());
    }

    let mut update_allowed_commands = Vec::with_capacity(parsed.commands.len());
    let mut pre_rejected_statuses: Vec<(usize, RefUpdateStatus)> = Vec::new();
    let mut allowed_indices: Vec<usize> = Vec::with_capacity(parsed.commands.len());
    for (idx, cmd) in parsed.commands.iter().enumerate() {
        match crate::internal::protocol::local_push::run_update_hook(
            &storage_dir,
            &hooks_dir,
            &cmd.refname,
            &cmd.old_oid,
            &cmd.new_oid,
            cert_env.as_ref(),
        ) {
            Ok(()) => {
                allowed_indices.push(idx);
                update_allowed_commands.push(cmd.clone());
            }
            Err(reason) => {
                pre_rejected_statuses.push((
                    idx,
                    RefUpdateStatus::Ng {
                        refname: cmd.refname.clone(),
                        reason,
                    },
                ));
            }
        }
    }

    // Phase 5: re-read live ref state and apply single-ref CAS updates with
    // policy enforcement (while `pack_keep_guard` still pins the pack).
    let applied_statuses = if update_allowed_commands.is_empty() {
        Vec::new()
    } else {
        apply_ref_updates(
            &storage_dir,
            backend,
            namespace.as_ref(),
            hash_kind,
            &storage,
            &update_allowed_commands,
        )
        .await?
    };

    let mut ordered_statuses: Vec<Option<RefUpdateStatus>> = vec![None; parsed.commands.len()];
    for (idx, status) in pre_rejected_statuses {
        if let Some(slot) = ordered_statuses.get_mut(idx) {
            *slot = Some(status);
        }
    }
    for (idx, status) in allowed_indices.into_iter().zip(applied_statuses) {
        if let Some(slot) = ordered_statuses.get_mut(idx) {
            *slot = Some(status);
        }
    }
    let statuses: Vec<RefUpdateStatus> = ordered_statuses.into_iter().flatten().collect();

    // Release our `.keep` pin now that all ref updates have completed.
    drop(pack_keep_guard);

    // Run `post-receive` hook for refs that succeeded.
    let succeeded_lines: Vec<(String, String, String)> = parsed
        .commands
        .iter()
        .zip(statuses.iter())
        .filter_map(|(cmd, status)| match status {
            RefUpdateStatus::Ok(_) => Some((
                cmd.old_oid.clone(),
                cmd.new_oid.clone(),
                cmd.refname.clone(),
            )),
            RefUpdateStatus::Ng { .. } => None,
        })
        .collect();
    if !succeeded_lines.is_empty() {
        crate::internal::protocol::local_push::run_post_receive_hook(
            &storage_dir,
            &hooks_dir,
            &succeeded_lines,
            cert_env.as_ref(),
        );
    }

    // Phase 6: emit `report-status` using the client's unprefixed refnames.
    if parsed.want_report_status {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        write_report_status(&mut out, &statuses)?;
    }

    Ok(())
}

struct ReceiveHookConfig {
    nonce_seed: Option<String>,
    nonce_slop: Option<u64>,
    gpg_program: Option<String>,
    hooks_path: Option<String>,
}

async fn load_receive_hook_config(
    storage_dir: &Path,
    backend: StorageBackendKind,
) -> CliResult<ReceiveHookConfig> {
    match backend {
        StorageBackendKind::Redb => {
            let cs = crate::storage::runtime::open_repo_config_store_read_only(storage_dir)
                .await
                .map_err(|err| db_err("open target config store", err))?;
            let nonce_seed = ConfigKv::get_with_store(&*cs, "receive.certNonceSeed")
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            let nonce_slop = ConfigKv::get_with_store(&*cs, "receive.certNonceSlop")
                .await
                .ok()
                .flatten()
                .and_then(|e| e.value.trim().parse::<u64>().ok());
            let gpg_program = ConfigKv::get_with_store(&*cs, "gpg.program")
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            let hooks_path = ConfigKv::get_with_store(&*cs, "core.hooksPath")
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            Ok(ReceiveHookConfig {
                nonce_seed,
                nonce_slop,
                gpg_program,
                hooks_path,
            })
        }
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let db = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| db_err("open target database", err))?;
            let nonce_seed = ConfigKv::get_with_conn(&db, "receive.certNonceSeed")
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            let nonce_slop = ConfigKv::get_with_conn(&db, "receive.certNonceSlop")
                .await
                .ok()
                .flatten()
                .and_then(|e| e.value.trim().parse::<u64>().ok());
            let gpg_program = ConfigKv::get_with_conn(&db, "gpg.program")
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            let hooks_path = ConfigKv::get_with_conn(&db, "core.hooksPath")
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            Ok(ReceiveHookConfig {
                nonce_seed,
                nonce_slop,
                gpg_program,
                hooks_path,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Wire framing helpers
// ---------------------------------------------------------------------------

fn advertised_capabilities(hash_kind: HashKind, push_cert_nonce: Option<&str>) -> String {
    let mut caps = format!(
        "report-status delete-refs object-format={}",
        hash_kind.as_str()
    );
    if let Some(nonce) = push_cert_nonce {
        caps.push_str(&format!(" push-cert={nonce}"));
    }
    caps
}

fn write_advertisement(
    out: &mut impl Write,
    hash_kind: HashKind,
    refs: &[(String, String)],
    push_cert_nonce: Option<&str>,
) -> CliResult<()> {
    let mut buf = BytesMut::new();
    let caps = advertised_capabilities(hash_kind, push_cert_nonce);
    if refs.is_empty() {
        let zero = ObjectHash::zero_str(hash_kind);
        add_pkt_line_string(&mut buf, format!("{zero} capabilities^{{}}\0{caps}\n"));
    } else {
        for (idx, (oid, refname)) in refs.iter().enumerate() {
            if idx == 0 {
                add_pkt_line_string(&mut buf, format!("{oid} {refname}\0{caps}\n"));
            } else {
                add_pkt_line_string(&mut buf, format!("{oid} {refname}\n"));
            }
        }
    }
    buf.extend_from_slice(b"0000");
    out.write_all(&buf)
        .and_then(|()| out.flush())
        .map_err(|err| {
            CliError::fatal(format!("failed to write receive-pack advertisement: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })
}

fn write_report_status(out: &mut impl Write, statuses: &[RefUpdateStatus]) -> CliResult<()> {
    let mut buf = BytesMut::new();
    add_pkt_line_string(&mut buf, "unpack ok\n".to_string());
    for status in statuses {
        match status {
            RefUpdateStatus::Ok(refname) => {
                add_pkt_line_string(&mut buf, format!("ok {refname}\n"));
            }
            RefUpdateStatus::Ng { refname, reason } => {
                add_pkt_line_string(&mut buf, format!("ng {refname} {reason}\n"));
            }
        }
    }
    buf.extend_from_slice(b"0000");
    out.write_all(&buf)
        .and_then(|()| out.flush())
        .map_err(|err| {
            CliError::fatal(format!("failed to write receive-pack report-status: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })
}

fn write_unpack_failure_status(
    out: &mut impl Write,
    reason: &str,
    commands: &[UpdateCommand],
) -> io::Result<()> {
    let clean_reason = reason.replace(['\r', '\n', '\0'], " ");
    let mut buf = BytesMut::new();
    add_pkt_line_string(&mut buf, format!("unpack {clean_reason}\n"));
    for cmd in commands {
        add_pkt_line_string(&mut buf, format!("ng {} unpack failed\n", cmd.refname));
    }
    buf.extend_from_slice(b"0000");
    out.write_all(&buf)?;
    out.flush()
}

struct ParsedCommandSection {
    commands: Vec<UpdateCommand>,
    want_report_status: bool,
    push_cert: Option<crate::internal::protocol::local_push::LocalPushCert>,
}

enum PktReadOutcome {
    Eof,
    Flush,
    Data(Vec<u8>),
}

fn read_one_pkt_line(input: &mut impl Read) -> CliResult<PktReadOutcome> {
    let mut header = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match input.read(&mut header[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(PktReadOutcome::Eof);
                }
                return Err(protocol_err("truncated pkt-line length header"));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to read receive-pack pkt-line header: {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    let header_str = std::str::from_utf8(&header)
        .map_err(|_| protocol_err("non-UTF-8 pkt-line length header"))?;
    let total_len = usize::from_str_radix(header_str, 16)
        .map_err(|_| protocol_err(format!("invalid pkt-line length header '{header_str}'")))?;
    if total_len == 0 {
        return Ok(PktReadOutcome::Flush);
    }
    if !(4..=MAX_PKT_LINE_LEN).contains(&total_len) {
        return Err(protocol_err(format!(
            "invalid pkt-line length {total_len} (must be 0 or 4..={MAX_PKT_LINE_LEN})"
        )));
    }
    let payload_len = total_len - 4;
    let mut payload = vec![0u8; payload_len];
    input.read_exact(&mut payload).map_err(|err| {
        protocol_err(format!(
            "truncated receive-pack pkt-line payload (expected {payload_len} bytes): {err}"
        ))
    })?;
    Ok(PktReadOutcome::Data(payload))
}

fn is_valid_wire_oid(oid: &str, hash_kind: HashKind, zero_oid: &str) -> bool {
    if oid == zero_oid {
        return true;
    }
    oid.len() == hash_kind.hex_len()
        && oid.bytes().all(|b| b.is_ascii_hexdigit())
        && crate::internal::object_format::parse_hex_for_kind(hash_kind, oid).is_ok()
}

fn parse_one_update_command(
    cmd_line: &str,
    hash_kind: HashKind,
    zero_oid: &str,
    namespace: Option<&GitNamespace>,
    seen_refs: &mut HashSet<String>,
) -> CliResult<UpdateCommand> {
    let parts: Vec<&str> = cmd_line.split(' ').collect();
    if parts.len() != 3 {
        return Err(protocol_err(format!(
            "malformed receive-pack command '{cmd_line}': expected '<old-oid> <new-oid> <refname>'"
        )));
    }
    let (old_oid, new_oid, refname) = (parts[0], parts[1], parts[2]);
    if !is_valid_wire_oid(old_oid, hash_kind, zero_oid)
        || !is_valid_wire_oid(new_oid, hash_kind, zero_oid)
    {
        return Err(protocol_err(format!(
            "malformed object id in receive-pack command '{cmd_line}'"
        )));
    }
    if old_oid == zero_oid && new_oid == zero_oid {
        return Err(protocol_err(format!(
            "malformed receive-pack command '{cmd_line}': both old and new OIDs are zero"
        )));
    }
    if namespace.is_none() && !refname.starts_with("refs/") {
        return Err(protocol_err(format!(
            "invalid receive-pack refname '{refname}': refname must start with 'refs/'"
        )));
    }
    namespace::validate_namespaced_refname(refname).map_err(|err| protocol_err(err.to_string()))?;
    if !seen_refs.insert(refname.to_string()) {
        return Err(protocol_err(format!(
            "duplicate ref '{refname}' in receive-pack command list"
        )));
    }
    Ok(UpdateCommand {
        old_oid: old_oid.to_string(),
        new_oid: new_oid.to_string(),
        refname: refname.to_string(),
        zero_oid: zero_oid.to_string(),
    })
}

fn read_command_section(
    input: &mut impl Read,
    hash_kind: HashKind,
    namespace: Option<&GitNamespace>,
    advertised_nonce: Option<&str>,
) -> CliResult<Option<ParsedCommandSection>> {
    let zero_oid = ObjectHash::zero_str(hash_kind);
    let expected_obj_fmt_cap = format!("object-format={}", hash_kind.as_str());
    let mut commands = Vec::new();
    let mut seen_refs = HashSet::new();
    let mut total_bytes = 0usize;
    let mut want_report_status = false;

    loop {
        match read_one_pkt_line(input)? {
            PktReadOutcome::Eof => {
                if commands.is_empty() {
                    return Ok(None);
                }
                return Err(protocol_err(
                    "unexpected EOF in receive-pack command list before flush-pkt",
                ));
            }
            PktReadOutcome::Flush => {
                if commands.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(ParsedCommandSection {
                    commands,
                    want_report_status,
                    push_cert: None,
                }));
            }
            PktReadOutcome::Data(payload) => {
                total_bytes = total_bytes.saturating_add(payload.len());
                if total_bytes > MAX_COMMAND_SECTION_BYTES {
                    return Err(protocol_err(format!(
                        "receive-pack command section exceeds {MAX_COMMAND_SECTION_BYTES}-byte limit"
                    )));
                }
                if commands.len() >= MAX_COMMAND_COUNT {
                    return Err(protocol_err(format!(
                        "receive-pack command count exceeds {MAX_COMMAND_COUNT} limit"
                    )));
                }

                let is_first = commands.is_empty();
                let (cmd_bytes, cap_bytes) =
                    if let Some(nul_pos) = payload.iter().position(|&b| b == 0) {
                        if !is_first {
                            return Err(protocol_err(
                                "capabilities may only appear on the first receive-pack command",
                            ));
                        }
                        (&payload[..nul_pos], Some(&payload[nul_pos + 1..]))
                    } else {
                        (payload.as_slice(), None)
                    };

                if let Some(raw_caps) = cap_bytes {
                    let cap_str = std::str::from_utf8(raw_caps)
                        .map_err(|_| protocol_err("non-UTF-8 capability list in receive-pack"))?;
                    for token in cap_str.trim_end_matches(['\r', '\n']).split_whitespace() {
                        if token == "report-status" {
                            want_report_status = true;
                        } else if token == "delete-refs"
                            || token == expected_obj_fmt_cap
                            || token == "quiet"
                            || token.starts_with("agent=")
                            || (advertised_nonce.is_some()
                                && (token == "push-cert" || token.starts_with("push-cert=")))
                        {
                            // Advertised capability accepted.
                        } else {
                            return Err(protocol_err(format!(
                                "client requested unadvertised capability '{token}'"
                            )));
                        }
                    }
                }

                let cmd_str = std::str::from_utf8(cmd_bytes)
                    .map_err(|_| protocol_err("non-UTF-8 command line in receive-pack"))?;
                let cmd_line = cmd_str.trim_end_matches('\n');

                // Signed push certificate block (`push-cert\0<caps>` ... `push-cert-end\n` `0000`).
                if is_first && cmd_line == "push-cert" {
                    if advertised_nonce.is_none() {
                        return Err(protocol_err(
                            "client sent push-cert when server did not advertise it",
                        ));
                    }
                    let mut in_header = true;
                    let mut in_signature = false;
                    let mut cert_body = String::new();
                    let mut signature = String::new();
                    let mut got_nonce: Option<String> = None;

                    loop {
                        match read_one_pkt_line(input)? {
                            PktReadOutcome::Eof => {
                                return Err(protocol_err(
                                    "unexpected EOF inside receive-pack push-cert",
                                ));
                            }
                            PktReadOutcome::Flush => {
                                return Err(protocol_err(
                                    "unexpected flush-pkt before push-cert-end",
                                ));
                            }
                            PktReadOutcome::Data(cert_pkt) => {
                                total_bytes = total_bytes.saturating_add(cert_pkt.len());
                                if total_bytes > MAX_COMMAND_SECTION_BYTES {
                                    return Err(protocol_err(format!(
                                        "receive-pack command section exceeds {MAX_COMMAND_SECTION_BYTES}-byte limit"
                                    )));
                                }
                                let line_str = std::str::from_utf8(&cert_pkt)
                                    .map_err(|_| protocol_err("non-UTF-8 line inside push-cert"))?;
                                if line_str.trim_end_matches('\n') == "push-cert-end" {
                                    break;
                                }
                                if !in_signature
                                    && line_str.starts_with("-----BEGIN PGP SIGNATURE-----")
                                {
                                    in_signature = true;
                                }
                                if in_signature {
                                    signature.push_str(line_str);
                                } else {
                                    cert_body.push_str(line_str);
                                    let trimmed = line_str.trim_end_matches('\n');
                                    if in_header {
                                        if trimmed.is_empty() {
                                            in_header = false;
                                        } else if let Some(nonce_val) =
                                            trimmed.strip_prefix("nonce ")
                                        {
                                            got_nonce = Some(nonce_val.to_string());
                                        }
                                    } else if !trimmed.is_empty() {
                                        if commands.len() >= MAX_COMMAND_COUNT {
                                            return Err(protocol_err(format!(
                                                "receive-pack command count exceeds {MAX_COMMAND_COUNT} limit"
                                            )));
                                        }
                                        commands.push(parse_one_update_command(
                                            trimmed,
                                            hash_kind,
                                            &zero_oid,
                                            namespace,
                                            &mut seen_refs,
                                        )?);
                                    }
                                }
                            }
                        }
                    }
                    // Consume trailing flush-pkt terminating the command section.
                    match read_one_pkt_line(input)? {
                        PktReadOutcome::Flush => {}
                        PktReadOutcome::Eof if commands.is_empty() => return Ok(None),
                        _ => {
                            return Err(protocol_err("expected flush-pkt after push-cert-end"));
                        }
                    }
                    if commands.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(ParsedCommandSection {
                        commands,
                        want_report_status,
                        push_cert: Some(crate::internal::protocol::local_push::LocalPushCert {
                            cert_body,
                            signature,
                            nonce: got_nonce,
                            advertised_nonce: advertised_nonce.map(str::to_string),
                        }),
                    }));
                }

                commands.push(parse_one_update_command(
                    cmd_line,
                    hash_kind,
                    &zero_oid,
                    namespace,
                    &mut seen_refs,
                )?);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming pack spooling, validation, indexing & durable installation
// ---------------------------------------------------------------------------

fn spool_pack_to_file(input: &mut impl Read, dest: &mut fs::File) -> CliResult<u64> {
    let mut buf = [0u8; STREAM_BUF_BYTES];
    let mut total: u64 = 0;

    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to read receive-pack pack stream: {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        let next_total = total.saturating_add(n as u64);
        if next_total > MAX_RECEIVE_PACK_BYTES {
            return Err(protocol_err(format!(
                "received pack exceeds the {MAX_RECEIVE_PACK_BYTES}-byte safety limit"
            )));
        }
        dest.write_all(&buf[..n]).map_err(|err| {
            CliError::fatal(format!("failed to spool received pack: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        total = next_total;
    }

    dest.flush().map_err(|err| {
        CliError::fatal(format!("failed to flush spooled pack: {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    Ok(total)
}

fn validate_spooled_pack_header_and_trailer(
    file: &mut fs::File,
    total_bytes: u64,
    hash_kind: HashKind,
) -> CliResult<(u32, ObjectHash)> {
    let hash_len = hash_kind.size();
    let min_len = 12u64 + hash_len as u64;
    if total_bytes < min_len {
        return Err(protocol_err(
            "invalid receive-pack stream: pack is truncated",
        ));
    }

    file.seek(SeekFrom::Start(0)).map_err(|err| {
        CliError::fatal(format!("failed to rewind spooled pack: {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(|err| {
        CliError::fatal(format!("failed to read spooled pack header: {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if &header[0..4] != b"PACK" {
        return Err(protocol_err(
            "invalid receive-pack stream: missing PACK signature",
        ));
    }
    let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if version != 2 && version != 3 {
        return Err(protocol_err(format!(
            "unsupported pack version {version} in receive-pack stream"
        )));
    }
    let obj_count = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);

    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&header);

    let mut remaining_body = total_bytes - min_len;
    let mut buf = [0u8; STREAM_BUF_BYTES];
    while remaining_body > 0 {
        let to_read = (remaining_body as usize).min(buf.len());
        let n = match file.read(&mut buf[..to_read]) {
            Ok(0) => {
                return Err(protocol_err(
                    "invalid receive-pack stream: unexpected EOF while verifying pack checksum",
                ));
            }
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(
                    CliError::fatal(format!("failed to read spooled pack body: {err}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed),
                );
            }
        };
        hasher.update(&buf[..n]);
        remaining_body -= n as u64;
    }

    let mut trailer = vec![0u8; hash_len];
    file.read_exact(&mut trailer).map_err(|err| {
        CliError::fatal(format!("failed to read spooled pack trailer: {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let computed = hasher.finalize_object_hash();
    if computed.as_ref() != trailer.as_slice() {
        return Err(protocol_err(
            "invalid receive-pack stream: pack trailer checksum mismatch",
        ));
    }
    Ok((obj_count, computed))
}

fn read_full_chunk(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn files_equal_handles(file_a: &mut fs::File, file_b: &mut fs::File) -> io::Result<bool> {
    if file_a.metadata()?.len() != file_b.metadata()?.len() {
        return Ok(false);
    }

    file_a.seek(SeekFrom::Start(0))?;
    file_b.seek(SeekFrom::Start(0))?;
    let mut buf_a = [0u8; STREAM_BUF_BYTES];
    let mut buf_b = [0u8; STREAM_BUF_BYTES];

    loop {
        let n_a = read_full_chunk(file_a, &mut buf_a)?;
        let n_b = read_full_chunk(file_b, &mut buf_b)?;
        if n_a != n_b || buf_a[..n_a] != buf_b[..n_b] {
            return Ok(false);
        }
        if n_a == 0 {
            return Ok(true);
        }
    }
}

fn build_pack_index_to_file(
    pack_file: &fs::File,
    index_file: &mut fs::File,
    pack_dir: &Path,
    hash_kind: HashKind,
) -> CliResult<()> {
    index_pack::build_index_to_file(pack_file, index_file, pack_dir, hash_kind)
        .map_err(|err| protocol_err(format!("failed to decode/index received pack: {err}")))
}

async fn receive_and_install_pack(
    input: &mut impl Read,
    storage_dir: &Path,
    hash_kind: HashKind,
) -> CliResult<Option<PackKeepGuard>> {
    let pack_dir = storage_dir.join("objects").join("pack");
    fs::create_dir_all(&pack_dir).map_err(|err| {
        CliError::fatal(format!(
            "failed to create pack directory '{}': {err}",
            pack_dir.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Spool the incoming pack directly to an exclusive (`O_CREAT | O_EXCL`)
    // temporary file in `objects/pack/` so large packs never buffer in RAM and
    // symlinks can never be followed or truncated.
    let mut staged_pack = tempfile::Builder::new()
        .prefix(".receive-pack-incoming-")
        .suffix(".pack.tmp")
        .tempfile_in(&pack_dir)
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to create staged received pack in '{}': {err}",
                pack_dir.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    let total_bytes = spool_pack_to_file(input, staged_pack.as_file_mut())?;
    let (obj_count, checksum) = validate_spooled_pack_header_and_trailer(
        staged_pack.as_file_mut(),
        total_bytes,
        hash_kind,
    )?;

    if obj_count == 0 {
        // Valid empty pack (e.g., creating a ref pointing to an object already
        // present in the target store); `staged_pack` removes the temp file on drop.
        return Ok(None);
    }

    let lock_path = pack_dir.join(format!("pack-{checksum}.install.lock"));
    let _lock = PackInstallLock::acquire(&lock_path, Duration::from_secs(30))
        .await
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to acquire pack installation lock '{}': {err}",
                lock_path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    let final_pack = pack_dir.join(format!("pack-{checksum}.pack"));
    let final_index = pack_dir.join(format!("pack-{checksum}.idx"));
    let keep_path = pack_dir.join(format!("pack-{checksum}.keep"));
    let mut staged_index = tempfile::Builder::new()
        .prefix(&format!(".receive-pack-{checksum}-"))
        .suffix(".idx.tmp")
        .tempfile_in(&pack_dir)
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to create staged pack index in '{}': {err}",
                pack_dir.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    // Existing pack path: verify payload bytes by streaming comparison on open
    // handles AND rebuild/validate the existing `.idx` before accepting.
    if fs::symlink_metadata(&final_pack).is_ok() {
        let Some(mut final_pack_file) = open_regular_file_nofollow(&final_pack)
            .map_err(|err| db_err("open existing pack", err))?
        else {
            return Err(CliError::fatal(format!(
                "existing pack destination '{}' is not a regular file",
                final_pack.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        };
        let pack_matches = files_equal_handles(&mut final_pack_file, staged_pack.as_file_mut())
            .map_err(|err| db_err("compare existing pack", err))?;
        if !pack_matches {
            return Err(CliError::fatal(format!(
                "existing pack {checksum} does not match received pack payload"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }

        build_pack_index_to_file(
            staged_pack.as_file(),
            staged_index.as_file_mut(),
            &pack_dir,
            hash_kind,
        )?;
        sync_file_handle(
            staged_index.as_file(),
            staged_index.path(),
            "rebuilt pack index",
        )?;

        // Pin the existing pack before ref updates so concurrent GC cannot
        // prune its still-unreferenced objects while our ref CAS updates run.
        let keep_guard = PackKeepGuard::acquire_pin(&pack_dir, &keep_path)?;

        let idx_matches = if fs::symlink_metadata(&final_index).is_ok() {
            match open_regular_file_nofollow(&final_index)
                .map_err(|err| db_err("open existing pack index", err))?
            {
                Some(mut final_index_file) => {
                    files_equal_handles(&mut final_index_file, staged_index.as_file_mut())
                        .map_err(|err| db_err("compare existing pack index", err))?
                }
                None => false,
            }
        } else {
            false
        };

        if !idx_matches {
            if let Some(shared) = crate::utils::shared_perm::get_shared_mode_for_path(&pack_dir)
                .map_err(|err| db_err("inspect shared repository mode", err))?
            {
                crate::utils::shared_perm::adjust_shared_perm_for_staged_pack(
                    &pack_dir,
                    &final_pack,
                    staged_pack.as_file(),
                    staged_index.as_file(),
                    &shared,
                )
                .map_err(|err| {
                    CliError::fatal(format!("failed to adjust pack index permissions: {err}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            }
            staged_index.persist(&final_index).map_err(|err| {
                CliError::fatal(format!(
                    "failed to repair pack index '{}': {}",
                    final_index.display(),
                    err.error
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            fsync_dir(&pack_dir).map_err(|err| {
                CliError::fatal(format!(
                    "failed to sync pack directory '{}' after repairing pack index: {err}",
                    pack_dir.display()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }

        return Ok(Some(keep_guard));
    }

    // Fresh pack installation: build index directly via pinned handles, sync
    // BOTH staged `.pack` and `.idx` handles, adjust shared permissions on
    // handles, create `.keep` pin, persist both files, and fsync `pack_dir`
    // before allowing any ref updates.
    build_pack_index_to_file(
        staged_pack.as_file(),
        staged_index.as_file_mut(),
        &pack_dir,
        hash_kind,
    )?;
    sync_file_handle(staged_pack.as_file(), staged_pack.path(), "staged pack")?;
    sync_file_handle(
        staged_index.as_file(),
        staged_index.path(),
        "staged pack index",
    )?;

    if let Some(shared) = crate::utils::shared_perm::get_shared_mode_for_path(&pack_dir)
        .map_err(|err| db_err("inspect shared repository mode", err))?
    {
        crate::utils::shared_perm::adjust_shared_perm_for_staged_pack(
            &pack_dir,
            &final_pack,
            staged_pack.as_file(),
            staged_index.as_file(),
            &shared,
        )
        .map_err(|err| {
            CliError::fatal(format!("failed to adjust pack permissions: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    // Pin the pack with `.keep` BEFORE publishing `.pack`/`.idx` so concurrent
    // GC can never prune the newly published pack before ref updates complete.
    let keep_guard = PackKeepGuard::acquire_pin(&pack_dir, &keep_path)?;

    staged_pack.persist(&final_pack).map_err(|err| {
        CliError::fatal(format!(
            "failed to publish received pack '{}': {}",
            final_pack.display(),
            err.error
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if let Err(err) = staged_index.persist(&final_index) {
        let _ = fs::remove_file(&final_pack);
        return Err(CliError::fatal(format!(
            "failed to publish received pack index '{}': {}",
            final_index.display(),
            err.error
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }

    fsync_dir(&pack_dir).map_err(|err| {
        CliError::fatal(format!(
            "failed to sync pack directory '{}' after publishing pack: {err}",
            pack_dir.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    Ok(Some(keep_guard))
}

// ---------------------------------------------------------------------------
// Commit ancestry helper for `receive.denyNonFastForwards`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentScanControl {
    Continue,
    FoundAncestor,
    BudgetExceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentScanOutcome {
    Finished,
    FoundAncestor,
    BudgetExceeded,
    Malformed,
}

/// Zero-allocation bounded scan of a raw Git commit's leading `tree` and
/// `parent` header lines. Stops immediately at the first non-`parent ` line
/// (matching Git's commit graph parser), never allocates a parent `Vec`, and
/// caps both raw header bytes scanned and parent count per commit.
fn scan_commit_parents_bounded(
    data: &[u8],
    hash_kind: HashKind,
    max_header_bytes: usize,
    max_parents: usize,
    mut on_parent: impl FnMut(ObjectHash) -> ParentScanControl,
) -> ParentScanOutcome {
    let scan_limit = data.len().min(max_header_bytes);
    let scan_slice = &data[..scan_limit];

    let Some(tree_nl) = scan_slice.iter().position(|&b| b == b'\n') else {
        return ParentScanOutcome::Malformed;
    };
    let Some(tree_raw) = scan_slice[..tree_nl].strip_prefix(b"tree ") else {
        return ParentScanOutcome::Malformed;
    };
    let Ok(tree_hex) = std::str::from_utf8(tree_raw) else {
        return ParentScanOutcome::Malformed;
    };
    if crate::internal::object_format::parse_hex_for_kind(hash_kind, tree_hex).is_err() {
        return ParentScanOutcome::Malformed;
    }

    let mut cursor = tree_nl + 1;
    if cursor >= data.len() {
        return ParentScanOutcome::Malformed;
    }

    let mut parent_count = 0usize;
    while data[cursor..].starts_with(b"parent ") {
        if parent_count >= max_parents {
            return ParentScanOutcome::BudgetExceeded;
        }
        if cursor >= scan_limit {
            return ParentScanOutcome::BudgetExceeded;
        }
        let Some(rel_nl) = scan_slice[cursor..].iter().position(|&b| b == b'\n') else {
            return if scan_limit < data.len() {
                ParentScanOutcome::BudgetExceeded
            } else {
                ParentScanOutcome::Malformed
            };
        };
        let line = &scan_slice[cursor..cursor + rel_nl];
        cursor += rel_nl + 1;
        if cursor >= data.len() {
            return ParentScanOutcome::Malformed;
        }
        let Some(parent_raw) = line.strip_prefix(b"parent ") else {
            return ParentScanOutcome::Malformed;
        };
        let Ok(parent_hex) = std::str::from_utf8(parent_raw) else {
            return ParentScanOutcome::Malformed;
        };
        let Ok(parent_oid) =
            crate::internal::object_format::parse_hex_for_kind(hash_kind, parent_hex)
        else {
            return ParentScanOutcome::Malformed;
        };
        parent_count += 1;

        match on_parent(parent_oid) {
            ParentScanControl::Continue => {}
            ParentScanControl::FoundAncestor => return ParentScanOutcome::FoundAncestor,
            ParentScanControl::BudgetExceeded => return ParentScanOutcome::BudgetExceeded,
        }
    }

    ParentScanOutcome::Finished
}

fn is_commit_ancestor(
    storage: &ClientStorage,
    hash_kind: HashKind,
    old_oid: &str,
    new_oid: &str,
) -> CliResult<bool> {
    is_commit_ancestor_with_limits(
        storage,
        hash_kind,
        old_oid,
        new_oid,
        MAX_ANCESTOR_WALK_COMMITS,
        MAX_COMMIT_PARENTS,
        MAX_COMMIT_HEADER_SCAN_BYTES,
    )
}

fn is_commit_ancestor_with_limits(
    storage: &ClientStorage,
    hash_kind: HashKind,
    old_oid: &str,
    new_oid: &str,
    max_visited: usize,
    max_parents: usize,
    max_header_bytes: usize,
) -> CliResult<bool> {
    let ancestor = crate::internal::object_format::parse_hex_for_kind(hash_kind, old_oid)
        .map_err(|err| protocol_err(format!("invalid old object id '{old_oid}': {err}")))?;
    let descendant = crate::internal::object_format::parse_hex_for_kind(hash_kind, new_oid)
        .map_err(|err| protocol_err(format!("invalid new object id '{new_oid}': {err}")))?;
    if ancestor == descendant {
        return Ok(true);
    }
    if max_visited == 0 {
        return Ok(false);
    }

    if !storage.exist_checked(&ancestor).map_err(|err| {
        CliError::fatal(format!(
            "failed to inspect old object {ancestor} during fast-forward check: {err}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        return Ok(false);
    }

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(descendant);
    queue.push_back(descendant);

    while let Some(current) = queue.pop_front() {
        let (data, obj_type) = match storage.get_typed(&current) {
            Ok(pair) => pair,
            Err(git_internal::errors::GitError::ObjectNotFound(_)) => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to load commit {current} during fast-forward check: {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        if obj_type != ObjectType::Commit {
            return Ok(false);
        }

        match scan_commit_parents_bounded(
            &data,
            hash_kind,
            max_header_bytes,
            max_parents,
            |parent| {
                if parent == ancestor {
                    return ParentScanControl::FoundAncestor;
                }
                if !visited.contains(&parent) {
                    if visited.len() >= max_visited {
                        return ParentScanControl::BudgetExceeded;
                    }
                    visited.insert(parent);
                    queue.push_back(parent);
                }
                ParentScanControl::Continue
            },
        ) {
            ParentScanOutcome::FoundAncestor => return Ok(true),
            ParentScanOutcome::Finished => {}
            ParentScanOutcome::BudgetExceeded | ParentScanOutcome::Malformed => return Ok(false),
        }
    }

    Ok(false)
}

fn check_branch_fast_forward(
    policy: &ReceivePolicy,
    storage: &ClientStorage,
    hash_kind: HashKind,
    cmd: &UpdateCommand,
) -> CliResult<Option<RefUpdateStatus>> {
    if !policy.deny_non_fast_forwards
        || !cmd.refname.starts_with("refs/heads/")
        || cmd.is_create()
        || cmd.is_delete()
        || cmd.old_oid == cmd.new_oid
    {
        return Ok(None);
    }
    if !is_commit_ancestor(storage, hash_kind, &cmd.old_oid, &cmd.new_oid)? {
        return Ok(Some(RefUpdateStatus::Ng {
            refname: cmd.refname.clone(),
            reason: "non-fast-forward".to_string(),
        }));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Storage dispatch (paired Sqlite / Redb arms for RB-29b AST guard)
// ---------------------------------------------------------------------------

async fn load_advertisement_state(
    storage_dir: &Path,
    backend: StorageBackendKind,
    namespace: Option<&GitNamespace>,
) -> CliResult<(HashKind, Vec<(String, String)>)> {
    match backend {
        StorageBackendKind::Redb => {
            if namespace.is_some() {
                return Err(CliError::failure(
                    "namespaced receive-pack is currently supported on SQLite repositories only",
                )
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::Unsupported));
            }
            let config_store =
                crate::storage::runtime::open_repo_config_store_read_only(storage_dir)
                    .await
                    .map_err(|err| db_err("open target config store", err))?;
            let git_store = crate::storage::runtime::open_git_store_read_only(storage_dir)
                .await
                .map_err(|err| db_err("open target git store", err))?;
            let hash_kind = read_hash_kind_with_store(&*config_store).await?;
            let refs = list_default_refs_with_store(&*git_store).await?;
            Ok((hash_kind, refs))
        }
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| db_err("open target database", err))?;
            read_repo_state_with_conn(&conn, namespace).await
        }
    }
}

async fn apply_ref_updates(
    storage_dir: &Path,
    backend: StorageBackendKind,
    namespace: Option<&GitNamespace>,
    hash_kind: HashKind,
    storage: &ClientStorage,
    commands: &[UpdateCommand],
) -> CliResult<Vec<RefUpdateStatus>> {
    match backend {
        StorageBackendKind::Redb => {
            if namespace.is_some() {
                return Err(CliError::failure(
                    "namespaced receive-pack is currently supported on SQLite repositories only",
                )
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::Unsupported));
            }
            #[cfg(feature = "storage-redb")]
            {
                let config_store =
                    crate::storage::runtime::open_repo_config_store_read_only(storage_dir)
                        .await
                        .map_err(|err| db_err("open target config store", err))?;
                let git_redb_path =
                    crate::storage::runtime::resolve_repo_git_redb_path(storage_dir)
                        .map_err(|err| db_err("resolve target git.redb path", err))?;
                let redb_store = crate::storage::RedbGitStore::open_read_write(&git_redb_path)
                    .map_err(|err| db_err("open target redb git store", err))?;
                apply_default_updates_with_redb(
                    &*config_store,
                    &redb_store,
                    hash_kind,
                    storage,
                    commands,
                )
                .await
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (hash_kind, storage, commands);
                Err(CliError::fatal(
                    "target repository uses redb storage, but this Libra binary was compiled without `storage-redb`",
                )
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::Unsupported))
            }
        }
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| db_err("open target database", err))?;
            apply_updates_with_conn(&conn, namespace, hash_kind, storage, commands).await
        }
    }
}

// ---------------------------------------------------------------------------
// Redb default-namespace helpers
// ---------------------------------------------------------------------------

async fn read_hash_kind_with_store(
    config_store: &dyn crate::storage::config_store::ConfigStore,
) -> CliResult<HashKind> {
    let entry =
        ConfigKv::get_var_case_insensitive_with_store(config_store, "core.", "objectformat")
            .await
            .map_err(|err| db_err("read core.objectformat", err))?;
    let raw = entry.as_ref().map(|e| e.value.as_str()).unwrap_or("sha1");
    crate::internal::object_format::parse_config_value(raw).map_err(|err| {
        CliError::fatal(format!("unsupported core.objectformat '{raw}': {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

async fn list_default_refs_with_store(
    git_store: &dyn crate::storage::git_store::GitStore,
) -> CliResult<Vec<(String, String)>> {
    let records = git_store
        .list_refs(None)
        .await
        .map_err(|err| db_err("list target refs", err))?;
    let mut refs = Vec::new();
    for record in records {
        let RefTarget::Direct(oid) = record.target else {
            continue;
        };
        match record.key {
            RefKey::LocalBranch { name } => {
                let full = if name.starts_with("refs/") {
                    name
                } else {
                    format!("refs/heads/{name}")
                };
                refs.push((oid, full));
            }
            RefKey::Tag { name } => {
                refs.push((oid, format!("refs/tags/{name}")));
            }
            _ => {}
        }
    }
    refs.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(refs)
}

#[cfg(feature = "storage-redb")]
async fn load_receive_policy_with_store(
    config_store: &dyn crate::storage::config_store::ConfigStore,
) -> CliResult<ReceivePolicy> {
    let bare_entry = ConfigKv::get_var_case_insensitive_with_store(config_store, "core.", "bare")
        .await
        .map_err(|err| db_err("read core.bare", err))?;
    let is_bare = parse_receive_bool_config("core.bare", bare_entry)?;

    let deny_current_entry = ConfigKv::get_var_case_insensitive_with_store(
        config_store,
        "receive.",
        "denyCurrentBranch",
    )
    .await
    .map_err(|err| db_err("read receive.denyCurrentBranch", err))?;
    let deny_current_branch = parse_deny_current_branch(deny_current_entry);

    let deny_deletes_entry =
        ConfigKv::get_var_case_insensitive_with_store(config_store, "receive.", "denyDeletes")
            .await
            .map_err(|err| db_err("read receive.denyDeletes", err))?;
    let deny_deletes = parse_receive_bool_config("receive.denyDeletes", deny_deletes_entry)?;

    let deny_nff_entry = ConfigKv::get_var_case_insensitive_with_store(
        config_store,
        "receive.",
        "denyNonFastForwards",
    )
    .await
    .map_err(|err| db_err("read receive.denyNonFastForwards", err))?;
    let deny_non_fast_forwards =
        parse_receive_bool_config("receive.denyNonFastForwards", deny_nff_entry)?;

    Ok(ReceivePolicy {
        is_bare,
        deny_current_branch,
        deny_deletes,
        deny_non_fast_forwards,
    })
}

#[cfg(feature = "storage-redb")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RedbRefTargetStored {
    target: RefTarget,
}

#[cfg(feature = "storage-redb")]
async fn apply_default_updates_with_redb(
    config_store: &dyn crate::storage::config_store::ConfigStore,
    redb_store: &crate::storage::RedbGitStore,
    hash_kind: HashKind,
    storage: &ClientStorage,
    commands: &[UpdateCommand],
) -> CliResult<Vec<RefUpdateStatus>> {
    let policy = load_receive_policy_with_store(config_store).await?;
    let mut statuses = Vec::with_capacity(commands.len());

    for cmd in commands {
        let Some(default_ref) = parse_default_namespace_ref(&cmd.refname) else {
            statuses.push(RefUpdateStatus::Ng {
                refname: cmd.refname.clone(),
                reason: "unsupported ref namespace".to_string(),
            });
            continue;
        };

        if cmd.is_delete() && policy.deny_deletes {
            statuses.push(RefUpdateStatus::Ng {
                refname: cmd.refname.clone(),
                reason: "deletion prohibited".to_string(),
            });
            continue;
        }

        if let Some(ng) = check_branch_fast_forward(&policy, storage, hash_kind, cmd)? {
            statuses.push(ng);
            continue;
        }

        let (status, warn_branch) =
            apply_one_default_ref_cas_with_redb(redb_store, policy, default_ref, cmd).await?;
        if let Some(branch_name) = warn_branch {
            eprintln!("warning: updating the current branch '{branch_name}'");
        }
        statuses.push(status);
    }

    Ok(statuses)
}

#[cfg(feature = "storage-redb")]
async fn apply_one_default_ref_cas_with_redb(
    redb_store: &crate::storage::RedbGitStore,
    policy: ReceivePolicy,
    default_ref: DefaultNamespaceRef,
    cmd: &UpdateCommand,
) -> CliResult<(RefUpdateStatus, Option<String>)> {
    use redb::ReadableTable;

    use crate::storage::{
        codec::{decode_versioned, encode_versioned},
        git_store::redb::{GIT_REF_CODEC_VERSION, REFERENCE_TABLE},
    };

    const REF_TAG_LOCAL_HEAD_MAIN: u8 = 0;
    const REF_TAG_REMOTE_HEAD: u8 = 2;
    const REF_TAG_LOCAL_BRANCH: u8 = 3;
    const REF_TAG_REMOTE_BRANCH: u8 = 4;
    const REF_TAG_TAG: u8 = 5;

    let store = redb_store.clone();
    let cmd = cmd.clone();

    tokio::task::spawn_blocking(move || -> CliResult<(RefUpdateStatus, Option<String>)> {
        // Hold a single exclusive redb WriteTransaction across the HEAD check,
        // CAS comparison, D/F exclusivity check, and reference mutation so no
        // concurrent checkout can race between HEAD inspection and the ref write.
        let wtx = store
            .begin_checked_write_tx()
            .map_err(|err| db_err("begin redb reference CAS transaction", err))?;

        let mut ref_table = wtx
            .open_table(REFERENCE_TABLE)
            .map_err(|err| db_err("open redb reference table", err))?;

        let mut warn_branch: Option<String> = None;
        if !policy.is_bare
            && let DefaultNamespaceRef::Branch(ref branch_name) = default_ref
        {
            let mut is_checked_out = false;
            let range = ref_table
                .range((REF_TAG_LOCAL_HEAD_MAIN, "", "")..(REF_TAG_REMOTE_HEAD, "", ""))
                .map_err(|err| db_err("scan redb local HEAD rows", err))?;
            for entry in range {
                let (_, value) = entry.map_err(|err| db_err("read redb local HEAD row", err))?;
                let stored: RedbRefTargetStored =
                    decode_versioned(value.value(), GIT_REF_CODEC_VERSION)
                        .map_err(|err| db_err("decode redb local HEAD target", err))?;
                if matches!(stored.target, RefTarget::Symbolic(ref b) if b == branch_name) {
                    is_checked_out = true;
                    break;
                }
            }
            if is_checked_out {
                match policy.deny_current_branch {
                    DenyCurrentBranch::Refuse => {
                        drop(ref_table);
                        drop(wtx);
                        return Ok((
                            RefUpdateStatus::Ng {
                                refname: cmd.refname.clone(),
                                reason: "branch is currently checked out".to_string(),
                            },
                            None,
                        ));
                    }
                    DenyCurrentBranch::Warn => {
                        warn_branch = Some(branch_name.clone());
                    }
                    DenyCurrentBranch::Ignore => {}
                }
            }
        }

        let encoded_key: (u8, &str, &str) = match &default_ref {
            DefaultNamespaceRef::Branch(name) => (REF_TAG_LOCAL_BRANCH, "", name.as_str()),
            DefaultNamespaceRef::Tag(name) => (REF_TAG_TAG, "", name.as_str()),
        };

        let actual = match ref_table
            .get(encoded_key)
            .map_err(|err| db_err("read redb reference for CAS", err))?
        {
            Some(guard) => {
                let stored: RedbRefTargetStored =
                    decode_versioned(guard.value(), GIT_REF_CODEC_VERSION)
                        .map_err(|err| db_err("decode redb reference target", err))?;
                Some(stored.target)
            }
            None => None,
        };

        let expected = cmd.old_opt().map(|oid| RefTarget::Direct(oid.to_string()));
        let new_target = cmd.new_opt().map(|oid| RefTarget::Direct(oid.to_string()));

        if actual.as_ref() != expected.as_ref() {
            drop(ref_table);
            drop(wtx);
            return Ok((
                RefUpdateStatus::Ng {
                    refname: cmd.refname.clone(),
                    reason: "stale old oid".to_string(),
                },
                None,
            ));
        }

        // Enforce D/F namespace exclusivity for local branches inside the same
        // WriteTransaction.
        if let (DefaultNamespaceRef::Branch(branch_name), Some(_)) = (&default_ref, &new_target) {
            let mut existing_names = Vec::new();
            let range = ref_table
                .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
                .map_err(|err| db_err("scan redb local branches for D/F conflict check", err))?;
            for entry in range {
                let (k, _) = entry.map_err(|err| db_err("read redb local branch key", err))?;
                existing_names.push(k.value().2.to_string());
            }
            if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                branch_name,
                existing_names.iter().map(String::as_str),
                Some(branch_name.as_str()),
            ) {
                drop(ref_table);
                drop(wtx);
                return Ok((
                    RefUpdateStatus::Ng {
                        refname: cmd.refname.clone(),
                        reason: format!("ref namespace conflict with '{conflicting}'"),
                    },
                    None,
                ));
            }
        }

        let ref_changed = actual.as_ref() != new_target.as_ref();
        if ref_changed {
            match new_target {
                Some(target) => {
                    let encoded_val =
                        encode_versioned(GIT_REF_CODEC_VERSION, &RedbRefTargetStored { target })
                            .map_err(|err| db_err("encode redb reference target", err))?;
                    ref_table
                        .insert(encoded_key, encoded_val.as_slice())
                        .map_err(|err| db_err("write redb reference entry", err))?;
                }
                None => {
                    let _ = ref_table
                        .remove(encoded_key)
                        .map_err(|err| db_err("delete redb reference entry", err))?;
                }
            }
        }
        drop(ref_table);

        if ref_changed {
            let ref_key = match &default_ref {
                DefaultNamespaceRef::Branch(name) => {
                    crate::storage::git_store::RefKey::LocalBranch { name: name.clone() }
                }
                DefaultNamespaceRef::Tag(name) => {
                    crate::storage::git_store::RefKey::Tag { name: name.clone() }
                }
            };
            crate::storage::git_store::redb::RedbGitStore::bump_ref_gen_in_wtx(&wtx, &ref_key)
                .map_err(|err| db_err("bump redb reference generation", err))?;
        }

        wtx.commit()
            .map_err(|err| db_err("commit redb reference CAS transaction", err))?;

        Ok((RefUpdateStatus::Ok(cmd.refname), warn_branch))
    })
    .await
    .map_err(|err| db_err("join redb reference CAS worker", err))?
}

// ---------------------------------------------------------------------------
// SQLite helpers (all `*_with_conn` per RB-29b AST guard)
// ---------------------------------------------------------------------------

async fn read_hash_kind_with_conn(conn: &DatabaseConnection) -> CliResult<HashKind> {
    let entry = ConfigKv::get_var_case_insensitive_with_conn(conn, "core.", "objectformat")
        .await
        .map_err(|err| db_err("read core.objectformat", err))?;
    let raw = entry.as_ref().map(|e| e.value.as_str()).unwrap_or("sha1");
    crate::internal::object_format::parse_config_value(raw).map_err(|err| {
        CliError::fatal(format!("unsupported core.objectformat '{raw}': {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

async fn load_receive_policy_with_conn(conn: &DatabaseConnection) -> CliResult<ReceivePolicy> {
    let bare_entry = ConfigKv::get_var_case_insensitive_with_conn(conn, "core.", "bare")
        .await
        .map_err(|err| db_err("read core.bare", err))?;
    let is_bare = parse_receive_bool_config("core.bare", bare_entry)?;

    let deny_current_entry =
        ConfigKv::get_var_case_insensitive_with_conn(conn, "receive.", "denyCurrentBranch")
            .await
            .map_err(|err| db_err("read receive.denyCurrentBranch", err))?;
    let deny_current_branch = parse_deny_current_branch(deny_current_entry);

    let deny_deletes_entry =
        ConfigKv::get_var_case_insensitive_with_conn(conn, "receive.", "denyDeletes")
            .await
            .map_err(|err| db_err("read receive.denyDeletes", err))?;
    let deny_deletes = parse_receive_bool_config("receive.denyDeletes", deny_deletes_entry)?;

    let deny_nff_entry =
        ConfigKv::get_var_case_insensitive_with_conn(conn, "receive.", "denyNonFastForwards")
            .await
            .map_err(|err| db_err("read receive.denyNonFastForwards", err))?;
    let deny_non_fast_forwards =
        parse_receive_bool_config("receive.denyNonFastForwards", deny_nff_entry)?;

    Ok(ReceivePolicy {
        is_bare,
        deny_current_branch,
        deny_deletes,
        deny_non_fast_forwards,
    })
}

async fn read_repo_state_with_conn(
    conn: &DatabaseConnection,
    namespace: Option<&GitNamespace>,
) -> CliResult<(HashKind, Vec<(String, String)>)> {
    let hash_kind = read_hash_kind_with_conn(conn).await?;
    let refs = match namespace {
        Some(ns) => {
            let entries = namespace::list_namespace_refs_for_with_conn(conn, ns)
                .await
                .map_err(|err| db_err("list namespace references", err))?;
            entries
                .into_iter()
                .map(|entry| (entry.target_oid, entry.refname))
                .collect()
        }
        None => list_default_refs_with_conn(conn).await?,
    };
    Ok((hash_kind, refs))
}

async fn list_default_refs_with_conn(
    conn: &DatabaseConnection,
) -> CliResult<Vec<(String, String)>> {
    let rows = reference::Entity::find()
        .filter(reference::Column::Remote.is_null())
        .order_by_asc(reference::Column::Name)
        .all(conn)
        .await
        .map_err(|err| db_err("list target references", err))?;
    let mut refs = Vec::new();
    for row in rows {
        let (Some(name), Some(commit)) = (row.name, row.commit) else {
            continue;
        };
        match row.kind {
            reference::ConfigKind::Branch => {
                let full = if name.starts_with("refs/") {
                    name
                } else {
                    format!("refs/heads/{name}")
                };
                refs.push((commit, full));
            }
            reference::ConfigKind::Tag => {
                refs.push((commit, format!("refs/tags/{name}")));
            }
            reference::ConfigKind::Head => {}
        }
    }
    refs.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(refs)
}

#[derive(Debug)]
enum RefCasTxAbort {
    Ng(String),
    Fatal(CliError),
}

impl fmt::Display for RefCasTxAbort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ng(reason) => write!(f, "{reason}"),
            Self::Fatal(err) => write!(f, "{err}"),
        }
    }
}

async fn apply_updates_with_conn(
    conn: &DatabaseConnection,
    namespace: Option<&GitNamespace>,
    hash_kind: HashKind,
    storage: &ClientStorage,
    commands: &[UpdateCommand],
) -> CliResult<Vec<RefUpdateStatus>> {
    let policy = load_receive_policy_with_conn(conn).await?;

    if let Some(ns) = namespace {
        let mut statuses = Vec::with_capacity(commands.len());
        for cmd in commands {
            if cmd.is_delete() && policy.deny_deletes {
                statuses.push(RefUpdateStatus::Ng {
                    refname: cmd.refname.clone(),
                    reason: "deletion prohibited".to_string(),
                });
                continue;
            }
            if let Some(ng) = check_branch_fast_forward(&policy, storage, hash_kind, cmd)? {
                statuses.push(ng);
                continue;
            }
            let outcome = namespace::cas_update_namespace_ref_with_conn(
                conn,
                ns,
                &cmd.refname,
                cmd.old_opt(),
                cmd.new_opt(),
            )
            .await
            .map_err(|err| db_err("update namespace reference", err))?;
            match outcome {
                NamespaceRefCasOutcome::Applied => {
                    statuses.push(RefUpdateStatus::Ok(cmd.refname.clone()));
                }
                NamespaceRefCasOutcome::Conflict { .. } => {
                    statuses.push(RefUpdateStatus::Ng {
                        refname: cmd.refname.clone(),
                        reason: "stale old oid".to_string(),
                    });
                }
            }
        }
        return Ok(statuses);
    }

    let mut statuses = Vec::with_capacity(commands.len());
    for cmd in commands {
        let Some(default_ref) = parse_default_namespace_ref(&cmd.refname) else {
            statuses.push(RefUpdateStatus::Ng {
                refname: cmd.refname.clone(),
                reason: "unsupported ref namespace".to_string(),
            });
            continue;
        };

        if cmd.is_delete() && policy.deny_deletes {
            statuses.push(RefUpdateStatus::Ng {
                refname: cmd.refname.clone(),
                reason: "deletion prohibited".to_string(),
            });
            continue;
        }

        if let Some(ng) = check_branch_fast_forward(&policy, storage, hash_kind, cmd)? {
            statuses.push(ng);
            continue;
        }

        let (status, warn_branch) =
            apply_one_default_ref_cas_with_conn(conn, policy, default_ref, cmd).await?;
        if let Some(branch_name) = warn_branch {
            eprintln!("warning: updating the current branch '{branch_name}'");
        }
        statuses.push(status);
    }
    Ok(statuses)
}

async fn apply_one_default_ref_cas_with_conn(
    conn: &DatabaseConnection,
    policy: ReceivePolicy,
    default_ref: DefaultNamespaceRef,
    cmd: &UpdateCommand,
) -> CliResult<(RefUpdateStatus, Option<String>)> {
    let (kind_str, kind_enum, stored_name, branch_for_head_check) = match default_ref {
        DefaultNamespaceRef::Branch(branch) => (
            "Branch",
            reference::ConfigKind::Branch,
            branch.clone(),
            Some(branch),
        ),
        DefaultNamespaceRef::Tag(tag) => ("Tag", reference::ConfigKind::Tag, tag, None),
    };

    let expected_owned = cmd.old_opt().map(ToOwned::to_owned);
    let target_owned = cmd.new_opt().map(ToOwned::to_owned);

    let tx_res = write_transaction::<_, _, Option<String>, RefCasTxAbort>(conn, move |txn| {
        Box::pin(async move {
            // Re-read HEAD inside the same BEGIN IMMEDIATE write transaction so
            // `receive.denyCurrentBranch` cannot suffer a TOCTOU race with a
            // concurrent checkout/switch.
            let mut warn_branch: Option<String> = None;
            if !policy.is_bare
                && let Some(ref branch_name) = branch_for_head_check
            {
                let head_rows = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                    .filter(reference::Column::Remote.is_null())
                    .all(txn)
                    .await
                    .map_err(|err| RefCasTxAbort::Fatal(db_err("read target HEAD", err)))?;
                let is_checked_out = head_rows
                    .iter()
                    .any(|row| row.name.as_deref() == Some(branch_name.as_str()));
                if is_checked_out {
                    match policy.deny_current_branch {
                        DenyCurrentBranch::Refuse => {
                            return Err(RefCasTxAbort::Ng(
                                "branch is currently checked out".to_string(),
                            ));
                        }
                        DenyCurrentBranch::Warn => {
                            warn_branch = Some(branch_name.clone());
                        }
                        DenyCurrentBranch::Ignore => {}
                    }
                }
            }

            let existing = reference::Entity::find()
                .filter(reference::Column::Kind.eq(kind_enum))
                .filter(reference::Column::Remote.is_null())
                .filter(reference::Column::Name.eq(&stored_name))
                .one(txn)
                .await
                .map_err(|err| RefCasTxAbort::Fatal(db_err("read target reference", err)))?;

            let current_oid = existing.and_then(|row| row.commit);
            let expected = expected_owned.as_deref();
            let target = target_owned.as_deref();

            if current_oid.as_deref() != expected {
                return Err(RefCasTxAbort::Ng("stale old oid".to_string()));
            }

            // Enforce D/F namespace exclusivity for local branches inside the
            // same BEGIN IMMEDIATE write transaction (matching Redb parity).
            if let Some(ref branch_name) = branch_for_head_check
                && target.is_some()
            {
                let conflicting = crate::internal::branch::Branch::find_df_conflict_with_conn(
                    txn,
                    branch_name,
                    None,
                    Some(branch_name.as_str()),
                )
                .await
                .map_err(|err| {
                    RefCasTxAbort::Fatal(db_err(
                        "check sqlite local branches for D/F conflict",
                        err,
                    ))
                })?;
                if let Some(conflicting) = conflicting {
                    return Err(RefCasTxAbort::Ng(format!(
                        "ref namespace conflict with '{conflicting}'"
                    )));
                }
            }

            let applied = match (current_oid.as_deref(), expected, target) {
                (Some(cur), Some(exp), Some(new_val)) if cur == exp => {
                    let res = txn
                        .execute_raw(Statement::from_sql_and_values(
                            DbBackend::Sqlite,
                            "UPDATE reference SET \"commit\" = ? WHERE kind = ? AND remote IS NULL AND name = ? AND \"commit\" = ?",
                            [
                                new_val.into(),
                                kind_str.into(),
                                stored_name.into(),
                                exp.into(),
                            ],
                        ))
                        .await
                        .map_err(|err| RefCasTxAbort::Fatal(db_err("update reference row", err)))?;
                    res.rows_affected() == 1
                }
                (Some(cur), Some(exp), None) if cur == exp => {
                    let res = txn
                        .execute_raw(Statement::from_sql_and_values(
                            DbBackend::Sqlite,
                            "DELETE FROM reference WHERE kind = ? AND remote IS NULL AND name = ? AND \"commit\" = ?",
                            [kind_str.into(), stored_name.into(), exp.into()],
                        ))
                        .await
                        .map_err(|err| RefCasTxAbort::Fatal(db_err("delete reference row", err)))?;
                    res.rows_affected() == 1
                }
                (None, None, Some(new_val)) => {
                    let res = txn
                        .execute_raw(Statement::from_sql_and_values(
                            DbBackend::Sqlite,
                            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (?, ?, ?, NULL)",
                            [stored_name.into(), kind_str.into(), new_val.into()],
                        ))
                        .await;
                    match res {
                        Ok(_) => true,
                        Err(err) if err.to_string().contains("UNIQUE constraint failed") => false,
                        Err(err) => {
                            return Err(RefCasTxAbort::Fatal(db_err("insert reference row", err)));
                        }
                    }
                }
                (None, None, None) => true,
                _ => false,
            };

            if applied {
                Ok(warn_branch)
            } else {
                Err(RefCasTxAbort::Ng("stale old oid".to_string()))
            }
        })
    })
    .await;

    match tx_res {
        Ok(warn_branch) => Ok((RefUpdateStatus::Ok(cmd.refname.clone()), warn_branch)),
        Err(TransactionError::Transaction(RefCasTxAbort::Ng(reason))) => Ok((
            RefUpdateStatus::Ng {
                refname: cmd.refname.clone(),
                reason,
            },
            None,
        )),
        Err(TransactionError::Transaction(RefCasTxAbort::Fatal(err))) => Err(err),
        Err(TransactionError::Connection(err)) => {
            Err(db_err("commit reference CAS transaction", err))
        }
    }
}

#[cfg(test)]
mod tests {
    use git_internal::hash::set_hash_kind_for_test;
    use serial_test::serial;

    use super::*;

    fn write_raw_commit(
        storage: &ClientStorage,
        kind: HashKind,
        tree: ObjectHash,
        parents: &[ObjectHash],
        message: &str,
    ) -> ObjectHash {
        let mut body = format!("tree {tree}\n");
        for parent in parents {
            body.push_str(&format!("parent {parent}\n"));
        }
        body.push_str(
            "author Test <test@example.com> 1700000000 +0000\n\
             committer Test <test@example.com> 1700000000 +0000\n\n",
        );
        body.push_str(message);
        let bytes = body.into_bytes();
        let oid = ObjectHash::from_type_and_data_for_kind(kind, ObjectType::Commit, &bytes)
            .expect("compute synthetic commit hash");
        storage
            .put(&oid, &bytes, ObjectType::Commit)
            .expect("store synthetic commit");
        oid
    }

    #[test]
    fn scan_commit_parents_bounded_enforces_parent_and_header_limits() {
        let kind = HashKind::Sha1;
        let tree = ObjectHash::new_for_kind(kind, b"tree");
        let parents: Vec<ObjectHash> = (0..10u8)
            .map(|i| ObjectHash::new_for_kind(kind, &[i]))
            .collect();
        let mut body = format!("tree {tree}\n");
        for parent in &parents {
            body.push_str(&format!("parent {parent}\n"));
        }
        body.push_str("author A <a@b> 0 +0000\n\nmsg\n");

        let mut seen = Vec::new();
        let outcome = scan_commit_parents_bounded(body.as_bytes(), kind, 4096, 10, |p| {
            seen.push(p);
            ParentScanControl::Continue
        });
        assert_eq!(outcome, ParentScanOutcome::Finished);
        assert_eq!(seen, parents);

        // Enforce per-commit parent limit before scanning remaining parents.
        let mut seen_capped = Vec::new();
        let outcome = scan_commit_parents_bounded(body.as_bytes(), kind, 4096, 3, |p| {
            seen_capped.push(p);
            ParentScanControl::Continue
        });
        assert_eq!(outcome, ParentScanOutcome::BudgetExceeded);
        assert_eq!(seen_capped.len(), 3);

        // Enforce raw header scan byte limit.
        let mut seen_bytes_capped = Vec::new();
        let outcome = scan_commit_parents_bounded(body.as_bytes(), kind, 100, 100, |p| {
            seen_bytes_capped.push(p);
            ParentScanControl::Continue
        });
        assert_eq!(outcome, ParentScanOutcome::BudgetExceeded);
        assert!(seen_bytes_capped.len() < 3);
    }

    #[test]
    #[serial(hash_kind)]
    fn ancestry_check_bounds_octopus_parent_fanout_before_enqueueing() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let dir = tempfile::tempdir().expect("create tempdir");
        let objects_dir = dir.path().join("objects");
        fs::create_dir_all(&objects_dir).expect("create objects dir");
        let storage = ClientStorage::try_init_local(objects_dir).expect("init storage");

        let tree = ObjectHash::new_for_kind(HashKind::Sha1, b"empty-tree");
        let target_ancestor = write_raw_commit(&storage, HashKind::Sha1, tree, &[], "root");
        let mut intermediate_parents = Vec::new();
        let ancestor_slice = [target_ancestor];
        for i in 0..8u8 {
            let parent = write_raw_commit(
                &storage,
                HashKind::Sha1,
                tree,
                if i == 7 { &ancestor_slice } else { &[] },
                &format!("branch-{i}"),
            );
            intermediate_parents.push(parent);
        }
        let octopus = write_raw_commit(
            &storage,
            HashKind::Sha1,
            tree,
            &intermediate_parents,
            "octopus merge",
        );

        // Sufficient budget finds target_ancestor through parent #7.
        assert!(
            is_commit_ancestor_with_limits(
                &storage,
                HashKind::Sha1,
                &target_ancestor.to_string(),
                &octopus.to_string(),
                32,
                32,
                64 * 1024,
            )
            .expect("ancestry with sufficient budget")
        );

        // Tight visited budget (3 commits total: octopus + 2 parents) fails closed
        // BEFORE enqueueing all 8 parents of the octopus commit.
        assert!(
            !is_commit_ancestor_with_limits(
                &storage,
                HashKind::Sha1,
                &target_ancestor.to_string(),
                &octopus.to_string(),
                3,
                32,
                64 * 1024,
            )
            .expect("ancestry with tight visited budget")
        );

        // Tight per-commit parent cap (4) fails closed before reaching parent #7.
        assert!(
            !is_commit_ancestor_with_limits(
                &storage,
                HashKind::Sha1,
                &target_ancestor.to_string(),
                &octopus.to_string(),
                32,
                4,
                64 * 1024,
            )
            .expect("ancestry with tight parent cap")
        );
    }
}
