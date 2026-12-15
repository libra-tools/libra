//! `libra pack-objects` — hidden plumbing: read a list of object ids from stdin
//! and encode them into a single pack via the shared
//! [`crate::internal::pack_writer`].
//!
//! This command is intentionally hidden from the public command surface (it is
//! for internal / integration use, not part of Libra's Git-compatibility
//! promise). It reads one object id per line from stdin and either writes the
//! pack into `objects/pack` (printing its checksum name) or streams the raw pack
//! bytes to stdout with `--stdout` (for piping into `libra index-pack`).

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::hash::ObjectHash;

use crate::{
    command::maintenance::parse_object_hash,
    internal::pack_writer::{self, PackIndexVersion},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        path, util,
    },
};

pub const PACK_OBJECTS_EXAMPLES: &str = "\
EXAMPLES:
    libra rev-list --objects HEAD | libra pack-objects                         Pack into objects/pack
    libra rev-list --objects HEAD | libra pack-objects --index-version=2 base  Write base-<hash>.{pack,idx}
    libra pack-objects --stdout < ids.txt > out.pack                           Stream the pack to stdout";

/// Build a pack from object ids read on stdin (hidden plumbing command).
#[derive(Parser, Debug)]
#[command(after_help = PACK_OBJECTS_EXAMPLES)]
pub struct PackObjectsArgs {
    /// Write the raw pack bytes to stdout instead of into `objects/pack`.
    #[arg(long)]
    pub stdout: bool,
    /// Pack index format version (`1`, `2`, or `2,<offset-limit>`).
    #[arg(long = "index-version", value_name = "VERSION[,OFFSET]")]
    pub index_version: Option<String>,
    /// Output path prefix (`<base>-<checksum>.{pack,idx}`). Omit to write under
    /// `objects/pack/pack-<checksum>`.
    #[arg(value_name = "BASE")]
    pub base_name: Option<String>,
}

fn parse_index_version(raw: &str) -> CliResult<PackIndexVersion> {
    let mut parts = raw.split(',');
    let version = parts.next().unwrap_or_default();
    let offset_part = parts.next();
    if parts.next().is_some() {
        return Err(
            CliError::command_usage(format!("invalid --index-version value '{raw}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129),
        );
    }
    match (version, offset_part) {
        ("1", None) => Ok(PackIndexVersion::V1),
        ("2", None) => Ok(PackIndexVersion::V2 { off32_limit: None }),
        ("2", Some(limit_str)) => {
            let parsed = if let Some(hex_str) = limit_str
                .strip_prefix("0x")
                .or_else(|| limit_str.strip_prefix("0X"))
            {
                u64::from_str_radix(hex_str, 16)
            } else {
                limit_str.parse::<u64>()
            }
            .map_err(|_| {
                CliError::command_usage(format!(
                    "invalid --index-version offset limit '{limit_str}' in '{raw}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129)
            })?;
            Ok(PackIndexVersion::V2 {
                off32_limit: Some(parsed),
            })
        }
        _ => Err(CliError::command_usage(format!(
            "invalid --index-version value '{raw}': expected '1', '2', or '2,<offset>'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129)),
    }
}

fn resolve_base_target(base: &str) -> CliResult<(PathBuf, String)> {
    if base.is_empty() {
        return Err(CliError::command_usage("pack base prefix cannot be empty")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129));
    }
    if base.ends_with('/') || (cfg!(windows) && base.ends_with('\\')) {
        return Ok((PathBuf::from(base), "pack".to_string()));
    }
    let p = Path::new(base);
    let prefix = p
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CliError::command_usage(format!("invalid pack base prefix '{base}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129)
        })?
        .to_string();
    let dir = match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((dir, prefix))
}

pub async fn execute(args: PackObjectsArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: PackObjectsArgs, output: &OutputConfig) -> CliResult<()> {
    if args.stdout && args.base_name.is_some() {
        return Err(
            CliError::command_usage("cannot specify both --stdout and a base filename")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129),
        );
    }
    let index_version = args
        .index_version
        .as_deref()
        .map(parse_index_version)
        .transpose()?;

    // Confirm we are inside a repository before touching storage.
    util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let storage = ClientStorage::try_init(path::objects())?;
    let hash_kind = git_internal::hash::get_hash_kind();

    // Read object ids (one per line, whitespace-tolerant) from stdin.
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| CliError::fatal(format!("failed to read object ids from stdin: {e}")))?;

    let mut hashes: Vec<ObjectHash> = Vec::new();
    for token in input.split_whitespace() {
        // `rev-list --objects` prints `<id> <path>`; take the leading id and
        // ignore anything that does not parse as an object id.
        if let Some(hash) = parse_object_hash(token) {
            hashes.push(hash);
        }
    }

    if hashes.is_empty() {
        return Err(CliError::command_usage("no object ids provided on stdin")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if args.stdout {
        let pack_bytes = pack_writer::encode_hashes_to_pack(&storage, &hashes, hash_kind)
            .await
            .map_err(|e| CliError::fatal(format!("failed to encode pack: {e}")))?
            .ok_or_else(|| CliError::fatal("no objects to pack"))?;
        std::io::stdout()
            .write_all(&pack_bytes)
            .map_err(|e| CliError::fatal(format!("failed to write pack to stdout: {e}")))?;
        return Ok(());
    }

    let (pack_dir, prefix, print_bare_checksum) = match args.base_name.as_deref() {
        Some(base) => {
            let (dir, prefix) = resolve_base_target(base)?;
            (dir, prefix, true)
        }
        None => (path::objects().join("pack"), "pack".to_string(), false),
    };

    let publication = pack_writer::write_pack_with_options(
        &storage,
        &hashes,
        &pack_dir,
        &prefix,
        hash_kind,
        index_version,
    )
    .await
    .map_err(|e| CliError::fatal(format!("failed to write pack: {e}")))?
    .ok_or_else(|| CliError::fatal("no objects to pack"))?;

    if let Some(stem) = publication.path.file_stem().and_then(|s| s.to_str())
        && !output.quiet
    {
        if print_bare_checksum {
            let checksum = stem.strip_prefix(&format!("{prefix}-")).unwrap_or(stem);
            println!("{checksum}");
        } else {
            println!("{stem}");
        }
    }
    Ok(())
}
