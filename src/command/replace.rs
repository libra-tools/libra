//! `libra replace` — substitute one object for another whenever an object is
//! read, a focused subset of `git replace`.
//!
//! A replacement is stored as a loose ref under `.libra/refs/replace/<oid>`
//! whose content is the replacement oid (Git's `refs/replace/` namespace). The
//! peel happens in [`crate::command::load_object`] via [`resolve`], so every
//! reader that goes through `load_object` (`log`, `show`, `rev-parse` peeling,
//! …) transparently sees the replacement — not just one call site.
//!
//! `--graft`, `--edit`, and `--convert-graft-file` are supported; integrating
//! the loose refs into `show-ref` / `for-each-ref` remains a follow-up.

use std::{fs, io, path::Path};

use clap::Parser;
use git_internal::hash::ObjectHash;
pub use libra_core::internal::replace::resolve;
#[allow(unused_imports)]
pub(crate) use libra_core::internal::replace::{
    REPLACE_REF_DIR, effective_replace_ref_base, effective_replace_ref_dir,
    effective_replace_signature, has_replace_ref, load_replace_map, replace_dir, signature_of,
    snapshot, with_peel_suppressed, with_pinned_snapshot_sync,
};

use crate::{
    command::editor,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        util,
    },
};

pub const REPLACE_EXAMPLES: &str = "\
EXAMPLES:
    libra replace <object> <replacement>   Replace one object with another on read
    libra replace -f <object> <repl>       Replace even across object types / overwrite
    libra replace -d <object>...           Delete replacement(s)
    libra replace -l [<pattern>]           List replaced object ids (the default)";

/// Create, list, or delete object replacements (`refs/replace/*`).
#[derive(Parser, Debug)]
#[command(after_help = REPLACE_EXAMPLES)]
pub struct ReplaceArgs {
    /// Overwrite an existing replacement and allow a type mismatch.
    #[clap(short = 'f', long)]
    pub force: bool,

    /// Delete the replacement for each given object.
    #[clap(short = 'd', long)]
    pub delete: bool,

    /// List replaced object ids, optionally filtered by a wildmatch PATTERN
    /// matched against the whole object id (`*`, `?` and `[...]` are wildcards).
    #[clap(short = 'l', long)]
    pub list: bool,

    /// List format for `-l`: `short` (the default, replaced oid only),
    /// `medium` (`<replaced> -> <replacement>`), or `long` (both oids with
    /// their object types).
    #[clap(long = "format", value_name = "FORMAT", value_parser = ["short", "medium", "long"])]
    pub format: Option<String>,

    /// Create a replacement commit whose parents are the given ones (Git's
    /// `--graft`): `replace --graft <commit> [<parent>...]`. With no parents
    /// the commit becomes parentless.
    #[clap(long = "graft")]
    pub graft: bool,

    /// Convert `.libra/info/grafts` (the legacy parent-rewriting file) into
    /// replace refs.
    #[clap(long = "convert-graft-file")]
    pub convert_graft_file: bool,

    /// Accepted for Git parity: `--edit` produces the same graft replacement
    /// as `--graft` when parents are supplied and is otherwise a no-op, since
    /// Libra never opens an editor for it.
    #[clap(long = "edit")]
    pub edit: bool,

    /// Objects / replacement (see EXAMPLES).
    #[clap(value_name = "ARG")]
    pub args: Vec<String>,
}

// ----------------------------------------------------------------------------
// CLI
// ----------------------------------------------------------------------------

pub async fn execute(args: ReplaceArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: ReplaceArgs, _output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    // The `replace` command names objects by their literal oid, so the peel must
    // not rewrite its own argument resolution. Scope the suppression to this
    // task so concurrent tasks on the runtime are unaffected.
    with_peel_suppressed(run(args)).await
}

async fn run(args: ReplaceArgs) -> CliResult<()> {
    if args.convert_graft_file {
        return convert_graft_file().await;
    }
    if args.edit {
        if args.args.len() != 1 {
            return Err(usage("--edit needs exactly one object to edit"));
        }
        return edit_replace(&args.args[0], args.force).await;
    }
    if args.graft {
        // `--graft <commit> [<parent>...]`: the first positional is the
        // commit, the rest are its new parents.
        if args.args.is_empty() {
            return Err(usage("--graft needs a commit to replace"));
        }
        let object = args.args[0].clone();
        let parents = args.args[1..].to_vec();
        return create_graft(&object, &parents, args.force).await;
    }
    let effective_list = validate_modes(&args)?;
    if args.delete {
        if args.args.is_empty() {
            return Err(usage("`replace -d` needs at least one object"));
        }
        return delete(&args.args).await;
    }
    if effective_list {
        return list(
            args.args.first().map(String::as_str),
            args.format.as_deref(),
        )
        .await;
    }
    create(&args.args[0], &args.args[1], args.force).await
}

/// Git's `replace` mode validation (`builtin/replace.c`): every misuse is a
/// usage error rejected before any reference is read or written. Returns `true`
/// when listing mode is active (explicit `-l` or bare `libra replace` with no
/// operands).
fn validate_modes(args: &ReplaceArgs) -> CliResult<bool> {
    let implicit_list =
        !args.list && !args.delete && !args.graft && !args.edit && args.args.is_empty();
    let effective_list = args.list || implicit_list;
    let writing = args.graft || args.edit || (!effective_list && !args.delete);
    if args.list && args.delete {
        return Err(usage("-d and -l are incompatible"));
    }
    if args.format.is_some() && !effective_list {
        return Err(usage("--format cannot be used when not listing"));
    }
    if args.force && !writing {
        return Err(usage("-f only makes sense when writing a replacement"));
    }
    if args.list && args.args.len() > 1 {
        return Err(usage("only one pattern can be given with -l"));
    }
    if !effective_list && !args.delete && !args.graft && !args.edit && args.args.len() != 2 {
        return Err(usage("bad number of arguments"));
    }
    Ok(effective_list)
}

fn resolve_replace_dir_checked() -> CliResult<(String, std::path::PathBuf, std::path::PathBuf)> {
    let base = libra_core::internal::replace::effective_replace_ref_dir().map_err(fatal)?;
    let storage = crate::internal::worktree_scope::request_storage_dir()
        .map_err(|_| CliError::repo_not_found())?;
    let lock_path = storage.join("replace-ref.lock");
    Ok((base, storage, lock_path))
}

#[cfg(test)]
fn storage_dir_for_replace_dir(dir: &Path, base: &str) -> std::path::PathBuf {
    let depth = base.split('/').filter(|s| !s.is_empty()).count();
    let mut cur = dir;
    for _ in 0..depth {
        if let Some(parent) = cur.parent() {
            cur = parent;
        }
    }
    cur.to_path_buf()
}

async fn create(object: &str, replacement: &str, force: bool) -> CliResult<()> {
    let obj = resolve_any(object).await?;
    let repl = resolve_any(replacement).await?;
    if obj == repl {
        return Err(fatal(format!("cannot replace object {obj} with itself")));
    }

    // Git refuses a cross-type replacement unless forced.
    let storage = util::objects_storage()?;
    let obj_type = storage
        .get_object_type(&obj)
        .map_err(|error| fatal(format!("cannot read object {obj}: {error}")))?;
    let repl_type = storage
        .get_object_type(&repl)
        .map_err(|error| fatal(format!("cannot read object {repl}: {error}")))?;
    if obj_type != repl_type && !force {
        return Err(fatal(format!(
            "object {obj} is a {obj_type} but {repl} is a {repl_type}; pass -f to force"
        )));
    }

    register_replacement(obj, repl, force).await
}

const MAX_REPLACE_REF_FILE_BYTES: usize = 4096;

fn parse_prior_replace_oid(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    crate::internal::object_format::parse_repo_oid(text)
        .ok()
        .map(|oid| oid.to_string())
}

/// Delete one replace ref consistently across the ref DB and loose file:
/// holds [`crate::command::update_ref::ReplaceRefStoreLock`] across both
/// stores, replays any pending durable `replace-ref-intent.json` recovery
/// journal first, pins `<storage_dir>/<base>` via `O_DIRECTORY | O_NOFOLLOW`
/// directory-FD traversal so symlinked parent directories fail closed, reads
/// the loose leaf bounded + no-follow, writes a durable intent journal before
/// mutating the ref DB, deletes from the ref DB before unlinking the leaf via
/// `unlinkat`, and checks any DB compensation result (preserving the intent
/// journal for automatic recovery if compensation itself fails).
#[allow(clippy::too_many_arguments)]
async fn delete_replace_ref_with_sync_and_unlinker<F, Fut, R, RFut, U>(
    base: &str,
    storage_dir: &Path,
    lock_path: &Path,
    obj: ObjectHash,
    mut sync_ref: F,
    read_db_ref: R,
    mut unlink_loose: U,
) -> CliResult<bool>
where
    F: FnMut(String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = CliResult<()>>,
    R: FnMut(String) -> RFut,
    RFut: std::future::Future<Output = CliResult<Option<String>>>,
    U: FnMut(&crate::command::update_ref::PinnedReplaceDir, &str) -> io::Result<bool>,
{
    let _lock =
        crate::command::update_ref::ReplaceRefStoreLock::acquire(lock_path.to_path_buf()).await?;
    let intent_path = crate::command::update_ref::replace_ref_intent_path(lock_path);
    crate::command::update_ref::reconcile_replace_ref_intent_with_reader(
        storage_dir,
        &intent_path,
        read_db_ref,
    )
    .await?;

    let Some(pinned) = crate::command::update_ref::PinnedReplaceDir::open(storage_dir, base, false)
        .map_err(read_err)?
    else {
        return Ok(false);
    };
    let oid_hex = obj.to_string();
    let Some(prior_bytes) = pinned
        .read_leaf_bounded(&oid_hex, MAX_REPLACE_REF_FILE_BYTES)
        .map_err(read_err)?
    else {
        return Ok(false);
    };
    let prior_oid = parse_prior_replace_oid(&prior_bytes);
    let full_ref = format!("{base}/{oid_hex}");

    let intent_entry = crate::command::update_ref::ReplaceRefIntentEntry {
        base: base.to_string(),
        oid_hex: oid_hex.clone(),
        stage_file_name: None,
    };
    crate::command::update_ref::write_replace_ref_intent(&intent_path, &[intent_entry])?;

    if let Err(db_err) = sync_ref(full_ref.clone(), None).await {
        if let Err(clear_err) = crate::command::update_ref::clear_replace_ref_intent(&intent_path) {
            return Err(CliError::io(format!("{db_err}; {clear_err}")));
        }
        return Err(db_err);
    }

    match unlink_loose(&pinned, &oid_hex) {
        Ok(removed) => {
            crate::command::update_ref::clear_replace_ref_intent(&intent_path)?;
            Ok(removed)
        }
        Err(error) => match pinned.read_leaf_bounded(&oid_hex, MAX_REPLACE_REF_FILE_BYTES) {
            Ok(None) => {
                // The leaf is no longer visible, but `unlink_leaf` returned an
                // error (e.g. post-unlink directory fsync failed). Preserve the
                // durable intent journal so crash recovery ensures durable convergence.
                Err(write_err(error))
            }
            Ok(Some(bytes)) => {
                let restore_oid = parse_prior_replace_oid(&bytes).or(prior_oid);
                match restore_oid {
                    Some(old_oid) => match sync_ref(full_ref, Some(old_oid)).await {
                        Ok(()) => {
                            if let Err(clear_err) =
                                crate::command::update_ref::clear_replace_ref_intent(&intent_path)
                            {
                                return Err(CliError::io(format!(
                                    "{}; {clear_err}",
                                    write_err(error)
                                )));
                            }
                            Err(write_err(error))
                        }
                        Err(rb_err) => Err(CliError::io(format!(
                            "{}; failed to restore ref DB (recovery intent preserved): {rb_err}",
                            write_err(error)
                        ))),
                    },
                    None => Err(CliError::io(format!(
                        "{}; loose replace ref remains unreadable/unparseable (recovery intent preserved)",
                        write_err(error)
                    ))),
                }
            }
            Err(inspect_err) => Err(CliError::io(format!(
                "{}; failed to inspect loose replace ref (recovery intent preserved): {inspect_err}",
                write_err(error)
            ))),
        },
    }
}

async fn delete_replace_ref_with_sync_locked<F, Fut, R, RFut>(
    base: &str,
    storage_dir: &Path,
    lock_path: &Path,
    obj: ObjectHash,
    sync_ref: F,
    read_db_ref: R,
) -> CliResult<bool>
where
    F: FnMut(String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = CliResult<()>>,
    R: FnMut(String) -> RFut,
    RFut: std::future::Future<Output = CliResult<Option<String>>>,
{
    delete_replace_ref_with_sync_and_unlinker(
        base,
        storage_dir,
        lock_path,
        obj,
        sync_ref,
        read_db_ref,
        |pinned, leaf| pinned.unlink_leaf(leaf),
    )
    .await
}

#[cfg(test)]
async fn delete_replace_ref_with_sync<F, Fut>(
    base: &str,
    dir: &Path,
    obj: ObjectHash,
    sync_ref: F,
) -> CliResult<bool>
where
    F: FnMut(String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = CliResult<()>>,
{
    let storage_dir = storage_dir_for_replace_dir(dir, base);
    let lock_path = storage_dir.join("replace-ref.lock");
    delete_replace_ref_with_sync_locked(
        base,
        &storage_dir,
        &lock_path,
        obj,
        sync_ref,
        |_full_ref| async { Ok(None) },
    )
    .await
}

async fn delete(objects: &[String]) -> CliResult<()> {
    let (base, storage, lock_path) = resolve_replace_dir_checked()?;
    // Git's `for_each_replace_name`: every item is processed, failures are
    // collected and reported together (Git exits 1; Libra reports the stable
    // `LBR-CLI-003` with `fatal()`'s 128). No cache invalidation is needed:
    // `replace_map` re-reads the replace dir on every call, so removals from a
    // partially-failed batch are visible to the next resolve.
    let mut failures: Vec<String> = Vec::new();
    for spec in objects {
        let obj = match resolve_delete_oid(spec).await {
            Ok(obj) => obj,
            Err(message) => {
                failures.push(message);
                continue;
            }
        };
        if delete_replace_ref_with_sync_locked(
            &base,
            &storage,
            &lock_path,
            obj,
            |full_ref, new_oid| async move {
                crate::command::update_ref::sync_replace_ref_in_store(&full_ref, new_oid.as_deref())
                    .await
            },
            |full_ref| async move {
                crate::command::update_ref::read_replace_ref_in_store(&full_ref).await
            },
        )
        .await?
        {
            println!("Deleted replace ref '{obj}'");
        } else {
            failures.push(format!("replace ref '{obj}' not found"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(CliError::fatal(failures.join("\n"))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(128))
    }
}

/// Resolve one `replace -d` operand without peeling: a full-length object id is
/// accepted even when the object is absent (its replacement ref may still
/// exist), any other spelling goes through the shared non-peeling object-spec
/// resolver so short ids of any object type work.
async fn resolve_delete_oid(spec: &str) -> Result<ObjectHash, String> {
    let full_length_hex =
        matches!(spec.len(), 40 | 64) && spec.bytes().all(|b| b.is_ascii_hexdigit());
    if full_length_hex {
        return crate::internal::object_format::parse_repo_oid(spec)
            .map_err(|error| format!("failed to resolve '{spec}': {error}"));
    }
    crate::utils::util::resolve_object_spec_typed(spec)
        .await
        .map_err(|error| format!("failed to resolve '{spec}': {error}"))
}

/// `replace --graft <commit> [<parent>...]`: build a replacement commit with
/// the given parents (none = parentless) and register it, like Git.
async fn create_graft(object: &str, parents: &[String], force: bool) -> CliResult<()> {
    use git_internal::internal::object::{commit::Commit, types::ObjectType};

    let obj = resolve_commit_spec(object).await?;
    let storage = util::objects_storage()?;
    if storage
        .get_object_type(&obj)
        .map_err(|error| fatal(format!("cannot read object {obj}: {error}")))?
        != ObjectType::Commit
    {
        return Err(fatal(format!(
            "cannot graft {obj}: only commits can be grafted"
        )));
    }
    let original = crate::command::load_object::<Commit>(&obj)
        .map_err(|error| fatal(format!("cannot read commit {obj}: {error}")))?;
    let mut new_parents = Vec::with_capacity(parents.len());
    for parent in parents {
        let resolved = resolve_commit_spec(parent).await?;
        if storage
            .get_object_type(&resolved)
            .map_err(|error| fatal(format!("cannot read object {resolved}: {error}")))?
            != ObjectType::Commit
        {
            return Err(fatal(format!("{parent} is not a commit")));
        }
        new_parents.push(resolved);
    }
    // A graft keeps every other field intact; only the parent list changes.
    let grafted = Commit::new(
        original.author.clone(),
        original.committer.clone(),
        original.tree_id,
        new_parents,
        &original.message,
    );
    crate::command::save_object(&grafted, &grafted.id)
        .map_err(|error| fatal(format!("cannot write the grafted commit: {error}")))?;
    let new_id = grafted.id;

    register_replacement(obj, new_id, force).await
}

/// Persist `<replace-base>/<obj> -> new_id` (ref store + loose file)
/// consistently, refusing an existing replacement unless `force` is set.
///
/// Holds [`crate::command::update_ref::ReplaceRefStoreLock`] across both stores
/// so concurrent `replace` / `update-ref` operations cannot interleave. Replays
/// any pending durable `replace-ref-intent.json` journal first, pins
/// `<storage_dir>/<base>` via `O_DIRECTORY | O_NOFOLLOW` traversal so symlinked
/// parent directories fail closed, reads any existing loose leaf bounded +
/// no-follow, writes a durable WAL intent journal BEFORE mutating the ref DB,
/// updates the ref DB before writing the loose leaf via directory-relative
/// atomic `openat` + `renameat`, and on ANY loose-file write error restores the
/// prior loose-file state and checks the DB rollback/reconciliation `Result`
/// (preserving the durable intent journal for automatic recovery if
/// compensation itself fails).
#[allow(clippy::too_many_arguments)]
async fn register_replacement_with_sync_and_writer<F, Fut, R, RFut, W>(
    base: &str,
    storage_dir: &Path,
    lock_path: &Path,
    obj: ObjectHash,
    new_id: ObjectHash,
    force: bool,
    mut sync_ref: F,
    read_db_ref: R,
    mut write_loose: W,
) -> CliResult<()>
where
    F: FnMut(String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = CliResult<()>>,
    R: FnMut(String) -> RFut,
    RFut: std::future::Future<Output = CliResult<Option<String>>>,
    W: FnMut(&crate::command::update_ref::PinnedReplaceDir, &str, &[u8]) -> io::Result<()>,
{
    let _lock =
        crate::command::update_ref::ReplaceRefStoreLock::acquire(lock_path.to_path_buf()).await?;
    let intent_path = crate::command::update_ref::replace_ref_intent_path(lock_path);
    crate::command::update_ref::reconcile_replace_ref_intent_with_reader(
        storage_dir,
        &intent_path,
        read_db_ref,
    )
    .await?;

    let oid_hex = obj.to_string();
    let existing_dir = crate::command::update_ref::PinnedReplaceDir::open(storage_dir, base, false)
        .map_err(read_err)?;
    let prior_bytes = match &existing_dir {
        Some(pinned) => pinned
            .read_leaf_bounded(&oid_hex, MAX_REPLACE_REF_FILE_BYTES)
            .map_err(read_err)?,
        None => None,
    };
    if prior_bytes.is_some() && !force {
        return Err(fatal(format!(
            "replacement for {obj} already exists; pass -f to overwrite"
        )));
    }
    let prior_oid = prior_bytes.as_deref().and_then(parse_prior_replace_oid);
    let full_ref = format!("{base}/{oid_hex}");
    let new_oid_str = new_id.to_string();

    let intent_entry = crate::command::update_ref::ReplaceRefIntentEntry {
        base: base.to_string(),
        oid_hex: oid_hex.clone(),
        stage_file_name: None,
    };
    crate::command::update_ref::write_replace_ref_intent(&intent_path, &[intent_entry])?;

    if let Err(db_err) = sync_ref(full_ref.clone(), Some(new_oid_str.clone())).await {
        if let Err(clear_err) = crate::command::update_ref::clear_replace_ref_intent(&intent_path) {
            return Err(CliError::io(format!("{db_err}; {clear_err}")));
        }
        return Err(db_err);
    }

    let pinned = match existing_dir {
        Some(dir) => dir,
        None => match crate::command::update_ref::PinnedReplaceDir::open(storage_dir, base, true) {
            Ok(Some(dir)) => dir,
            Ok(None) => {
                let err = io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("failed to create replace ref directory '{base}'"),
                );
                match sync_ref(full_ref, prior_oid).await {
                    Ok(()) => {
                        let _ = crate::command::update_ref::clear_replace_ref_intent(&intent_path);
                        return Err(write_err(err));
                    }
                    Err(rb_err) => {
                        return Err(CliError::io(format!(
                            "{}; failed to roll back ref DB (recovery intent preserved): {rb_err}",
                            write_err(err)
                        )));
                    }
                }
            }
            Err(error) => match sync_ref(full_ref, prior_oid).await {
                Ok(()) => {
                    if let Err(clear_err) =
                        crate::command::update_ref::clear_replace_ref_intent(&intent_path)
                    {
                        return Err(CliError::io(format!("{}; {clear_err}", write_err(error))));
                    }
                    return Err(write_err(error));
                }
                Err(rb_err) => {
                    return Err(CliError::io(format!(
                        "{}; failed to roll back ref DB (recovery intent preserved): {rb_err}",
                        write_err(error)
                    )));
                }
            },
        },
    };

    let payload = format!("{new_oid_str}\n");
    if let Err(error) = write_loose(&pinned, &oid_hex, payload.as_bytes()) {
        let on_disk_after_err = pinned.read_leaf_bounded(&oid_hex, MAX_REPLACE_REF_FILE_BYTES);
        let unchanged = matches!(&on_disk_after_err, Ok(current) if *current == prior_bytes);
        if unchanged {
            match sync_ref(full_ref, prior_oid).await {
                Ok(()) => {
                    if let Err(clear_err) =
                        crate::command::update_ref::clear_replace_ref_intent(&intent_path)
                    {
                        return Err(CliError::io(format!("{}; {clear_err}", write_err(error))));
                    }
                    return Err(write_err(error));
                }
                Err(rb_err) => {
                    return Err(CliError::io(format!(
                        "{}; failed to roll back ref DB (recovery intent preserved): {rb_err}",
                        write_err(error)
                    )));
                }
            }
        }
        // Post-replacement error (e.g. fsync or permission error after rename):
        // restore the prior loose file through the pinned directory FD first so
        // DB and loose ref return together to the prior state.
        let restore_res = match &prior_bytes {
            Some(old_bytes) => pinned.write_leaf_atomic(&oid_hex, old_bytes),
            None => pinned.unlink_leaf(&oid_hex).map(|_| ()),
        };
        match restore_res {
            Ok(()) => match sync_ref(full_ref, prior_oid).await {
                Ok(()) => {
                    if let Err(clear_err) =
                        crate::command::update_ref::clear_replace_ref_intent(&intent_path)
                    {
                        return Err(CliError::io(format!("{}; {clear_err}", write_err(error))));
                    }
                    return Err(write_err(error));
                }
                Err(rb_err) => {
                    return Err(CliError::io(format!(
                        "{}; failed to roll back ref DB after restoring loose ref (recovery intent preserved): {rb_err}",
                        write_err(error)
                    )));
                }
            },
            Err(restore_err) => {
                match pinned.read_leaf_bounded(&oid_hex, MAX_REPLACE_REF_FILE_BYTES) {
                    Ok(actual_bytes) => {
                        // Loose-file restoration failed: reconcile the DB to
                        // whichever OID actually remains on disk so both stores
                        // stay consistent.
                        let actual_oid = actual_bytes.as_deref().and_then(parse_prior_replace_oid);
                        let db_reconcile = if actual_oid.as_deref() == Some(new_oid_str.as_str()) {
                            Ok(())
                        } else {
                            sync_ref(full_ref, actual_oid).await
                        };
                        match db_reconcile {
                            Ok(()) => {
                                // Preserve the durable intent journal because
                                // loose-file restoration failed and the
                                // observed on-disk leaf may reflect an
                                // un-fsynced/undurable state.
                                return Err(write_err(error));
                            }
                            Err(reconcile_err) => {
                                return Err(CliError::io(format!(
                                    "{}; failed to restore loose ref ({restore_err}) and failed to reconcile ref DB (recovery intent preserved): {reconcile_err}",
                                    write_err(error)
                                )));
                            }
                        }
                    }
                    Err(inspect_err) => {
                        return Err(CliError::io(format!(
                            "{}; failed to restore loose ref ({restore_err}) and failed to inspect loose ref (recovery intent preserved): {inspect_err}",
                            write_err(error)
                        )));
                    }
                }
            }
        }
    }
    crate::command::update_ref::clear_replace_ref_intent(&intent_path)?;
    Ok(())
}

#[cfg(test)]
async fn register_replacement_with_sync<F, Fut>(
    base: &str,
    dir: &Path,
    obj: ObjectHash,
    new_id: ObjectHash,
    force: bool,
    sync_ref: F,
) -> CliResult<()>
where
    F: FnMut(String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = CliResult<()>>,
{
    let storage_dir = storage_dir_for_replace_dir(dir, base);
    let lock_path = storage_dir.join("replace-ref.lock");
    register_replacement_with_sync_and_writer(
        base,
        &storage_dir,
        &lock_path,
        obj,
        new_id,
        force,
        sync_ref,
        |_full_ref| async { Ok(None) },
        |pinned, leaf, bytes| pinned.write_leaf_atomic(leaf, bytes),
    )
    .await
}

/// Persist `<replace-base>/<obj> -> new_id` (loose file + SQLite/Redb ref store),
/// refusing an existing replacement unless `force` is set.
async fn register_replacement(obj: ObjectHash, new_id: ObjectHash, force: bool) -> CliResult<()> {
    let (base, storage, lock_path) = resolve_replace_dir_checked()?;
    register_replacement_with_sync_and_writer(
        &base,
        &storage,
        &lock_path,
        obj,
        new_id,
        force,
        |full_ref, target_oid| async move {
            crate::command::update_ref::sync_replace_ref_in_store(&full_ref, target_oid.as_deref())
                .await
        },
        |full_ref| async move {
            crate::command::update_ref::read_replace_ref_in_store(&full_ref).await
        },
        |pinned, leaf, bytes| pinned.write_leaf_atomic(leaf, bytes),
    )
    .await
}

/// `replace --edit <object>`: open the object's raw text in the configured
/// editor and register the edited object as the replacement.
async fn edit_replace(object: &str, force: bool) -> CliResult<()> {
    use git_internal::internal::object::{
        ObjectTrait, commit::Commit, tag::Tag, types::ObjectType,
    };

    let obj = resolve_any(object).await?;
    let storage = util::objects_storage()?;
    let obj_type = storage
        .get_object_type(&obj)
        .map_err(|error| fatal(format!("cannot read object {obj}: {error}")))?;
    let bytes = storage
        .get(&obj)
        .map_err(|error| fatal(format!("cannot read object {obj}: {error}")))?;
    let original = String::from_utf8(bytes)
        .map_err(|_| fatal(format!("object {obj} is not valid UTF-8 text")))?;
    let editor_cmd = editor::resolve_editor().await.ok_or_else(|| {
        CliError::failure("no editor configured")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("set GIT_EDITOR or core.editor")
    })?;
    let path = util::request_worktree_gitdir()
        .map_err(|error| fatal(format!("cannot locate the repository gitdir: {error}")))?
        .join("REPLACE_EDITMSG");
    let edited = editor::edit_message(&path, &original, &editor_cmd, true)
        .await
        .map_err(|error| {
            CliError::failure(format!("editing object file failed: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        });
    let _ = fs::remove_file(&path);
    let edited = edited?;
    let new_id = ObjectHash::from_type_and_data(obj_type, edited.as_bytes());
    if new_id == obj {
        return Err(fatal(format!(
            "new object is the same as the old one: '{obj}'"
        )));
    }
    match obj_type {
        ObjectType::Commit => {
            let commit = Commit::from_bytes(edited.as_bytes(), new_id)
                .map_err(|error| fatal(format!("edited object is not a valid commit: {error}")))?;
            crate::command::save_object(&commit, &commit.id)
                .map_err(|error| fatal(format!("cannot write the edited commit: {error}")))?;
        }
        ObjectType::Tag => {
            let tag = Tag::from_bytes(edited.as_bytes(), new_id)
                .map_err(|error| fatal(format!("edited object is not a valid tag: {error}")))?;
            crate::command::save_object(&tag, &tag.id)
                .map_err(|error| fatal(format!("cannot write the edited tag: {error}")))?;
        }
        ObjectType::Blob => {
            storage
                .put(&new_id, edited.as_bytes(), ObjectType::Blob)
                .map_err(|error| fatal(format!("cannot write the edited blob: {error}")))?;
        }
        other => {
            return Err(fatal(format!(
                "editing {other} objects is not supported by 'replace --edit'"
            )));
        }
    }
    register_replacement(obj, new_id, force).await
}

/// `replace --convert-graft-file`: turn each `.libra/info/grafts` line
/// (`<commit> [<parent>...]`) into a graft replacement, then remove the file
/// (Git's behavior).
async fn convert_graft_file() -> CliResult<()> {
    let libra_grafts = util::try_get_storage_path(None)
        .map_err(|_| CliError::repo_not_found())?
        .join("info")
        .join("grafts");
    let git_grafts = util::try_working_dir()
        .map_err(|_| CliError::repo_not_found())?
        .join(".git")
        .join("info")
        .join("grafts");
    let (grafts, contents) = match (libra_grafts.exists(), git_grafts.exists()) {
        (true, true) => {
            return Err(fatal(format!(
                "both {} and {} exist; remove one before converting grafts",
                libra_grafts.display(),
                git_grafts.display()
            )));
        }
        (true, false) => match fs::read_to_string(&libra_grafts) {
            Ok(contents) => (libra_grafts, contents),
            Err(error) => return Err(read_err(error)),
        },
        (false, true) => match fs::read_to_string(&git_grafts) {
            Ok(contents) => (git_grafts, contents),
            Err(error) => return Err(read_err(error)),
        },
        (false, false) => {
            return Err(fatal(format!(
                "no graft file at {} or {}",
                libra_grafts.display(),
                git_grafts.display()
            )));
        }
    };
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(commit) = fields.next() else {
            continue;
        };
        let parents: Vec<String> = fields.map(str::to_string).collect();
        create_graft(commit, &parents, true).await?;
    }
    fs::remove_file(&grafts).map_err(write_err)?;
    Ok(())
}

async fn snapshot_replace_list_locked<R, RFut>(
    base: &str,
    storage_dir: &Path,
    lock_path: &Path,
    read_db_ref: R,
) -> CliResult<Vec<(String, ObjectHash)>>
where
    R: FnMut(String) -> RFut,
    RFut: std::future::Future<Output = CliResult<Option<String>>>,
{
    let _lock =
        crate::command::update_ref::ReplaceRefStoreLock::acquire(lock_path.to_path_buf()).await?;
    let intent_path = crate::command::update_ref::replace_ref_intent_path(lock_path);
    crate::command::update_ref::reconcile_replace_ref_intent_with_reader(
        storage_dir,
        &intent_path,
        read_db_ref,
    )
    .await?;
    let Some(pinned) = crate::command::update_ref::PinnedReplaceDir::open(storage_dir, base, false)
        .map_err(read_err)?
    else {
        return Ok(Vec::new());
    };
    pinned.list_oid_entries_bounded().map_err(read_err)
}

async fn list(pattern: Option<&str>, format: Option<&str>) -> CliResult<()> {
    let (base, storage_dir, lock_path) = resolve_replace_dir_checked()?;
    // Hold ReplaceRefStoreLock across intent recovery + pinned directory
    // snapshot so concurrent replace writes are never observed mid-publication.
    let entries =
        snapshot_replace_list_locked(&base, &storage_dir, &lock_path, |full_ref| async move {
            crate::command::update_ref::read_replace_ref_in_store(&full_ref).await
        })
        .await?;
    let storage = util::objects_storage()?;
    for (name, replacement) in entries {
        if let Some(p) = pattern
            && !crate::command::log::decorate_filter::wildmatch(p, &name)
        {
            continue;
        }
        let Ok(replaced) = crate::internal::object_format::parse_repo_oid(&name) else {
            continue;
        };
        match format.unwrap_or("short") {
            "medium" => println!("{replaced} -> {replacement}"),
            "long" => {
                let kind = |hash: &ObjectHash| {
                    storage
                        .get_object_type(hash)
                        .map(|t| t.to_string())
                        .unwrap_or_else(|_| "unknown".to_string())
                };
                println!(
                    "{replaced} ({}) -> {replacement} ({})",
                    kind(&replaced),
                    kind(&replacement)
                );
            }
            _ => println!("{replaced}"),
        }
    }
    Ok(())
}

/// Resolve an argument to an existing object id of any type (commits, trees,
/// blobs, tags, short OIDs, or `<rev>:<path>`).
async fn resolve_any(spec: &str) -> CliResult<ObjectHash> {
    let storage = util::objects_storage()?;
    if let Ok(hash) = crate::internal::object_format::parse_repo_oid(spec)
        && storage.exist_checked(&hash).unwrap_or(false)
    {
        return Ok(hash);
    }
    let resolved = util::resolve_object_spec_typed(spec)
        .await
        .map_err(|error| fatal(format!("not a valid object '{spec}': {error}")))?;
    if !storage
        .exist_checked(&resolved)
        .map_err(|error| fatal(format!("cannot read object {resolved}: {error}")))?
    {
        return Err(fatal(format!("not a valid object '{spec}'")));
    }
    Ok(resolved)
}

/// Resolve a graft target/parent, peeling annotated tags to their commit.
async fn resolve_commit_spec(spec: &str) -> CliResult<ObjectHash> {
    util::get_commit_base(spec)
        .await
        .map_err(|error| fatal(format!("not a valid commit '{spec}': {error}")))
}

fn usage(message: &str) -> CliError {
    CliError::command_usage(message.to_string())
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
}

fn fatal(message: String) -> CliError {
    CliError::fatal(message)
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

fn read_err(error: std::io::Error) -> CliError {
    CliError::fatal(format!("failed to read refs/replace: {error}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
}

fn write_err(error: std::io::Error) -> CliError {
    CliError::fatal(format!("failed to write refs/replace: {error}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal::worktree_scope::WorktreeScope;

    fn oid(byte: u8) -> ObjectHash {
        crate::internal::object_format::parse_repo_oid(&format!("{byte:02x}").repeat(20))
            .expect("valid test oid")
    }

    fn repo_fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tempdir");
        let gitdir = root.path().join(".libra");
        fs::create_dir_all(&gitdir).expect("gitdir");
        fs::write(gitdir.join("libra.db"), b"").expect("db marker");
        root
    }

    fn write_replace_ref(root: &Path, from: &ObjectHash, to: &ObjectHash) {
        let dir = root.join(".libra").join(REPLACE_REF_DIR);
        fs::create_dir_all(&dir).expect("refs/replace");
        fs::write(dir.join(from.to_string()), format!("{to}\n")).expect("replace ref");
    }

    /// W0 §C.4.1.1 process-cache rules: each repository resolves through ITS
    /// OWN replace map. Under the retired process-global `OnceLock`, repo B
    /// inherited whichever map the process loaded first.
    #[test]
    #[serial_test::serial]
    fn replace_map_is_keyed_per_repository() {
        let repo_a = repo_fixture();
        let repo_b = repo_fixture();
        let from = oid(0xaa);
        let to = oid(0xbb);
        write_replace_ref(repo_a.path(), &from, &to);

        {
            let _pin = WorktreeScope::pin_request_scope(repo_a.path().to_path_buf());
            assert_eq!(resolve(from), to, "repo A resolves its own replacement");
        }
        {
            let _pin = WorktreeScope::pin_request_scope(repo_b.path().to_path_buf());
            assert_eq!(
                resolve(from),
                from,
                "repo B must NOT resolve through repo A's map"
            );
        }
    }

    /// §C.4.1.1 freshness: a replace mutation performed by ANOTHER PROCESS
    /// (simulated by direct on-disk writes) is visible to this process's
    /// next resolve — the map is fingerprint-keyed, not frozen per process.
    #[test]
    #[serial_test::serial]
    fn external_replace_mutations_are_visible() {
        let repo = repo_fixture();
        let from = oid(0xcc);
        let to = oid(0xdd);

        let _pin = WorktreeScope::pin_request_scope(repo.path().to_path_buf());
        assert_eq!(resolve(from), from, "no replacements yet");

        // "Another process" creates a replacement: the next resolve here
        // must see it without any in-process invalidation.
        write_replace_ref(repo.path(), &from, &to);
        assert_eq!(
            resolve(from),
            to,
            "an external create must be visible to a long-lived process"
        );

        // "Another process" RETARGETS the same ref file in place — same
        // name, same content length (fixed-size oid), no membership change.
        // This is the staleness class a metadata fingerprint cannot see.
        let retarget = oid(0xde);
        write_replace_ref(repo.path(), &from, &retarget);
        assert_eq!(
            resolve(from),
            retarget,
            "an external same-name retarget must be visible immediately"
        );

        // "Another process" deletes it again.
        fs::remove_file(
            repo.path()
                .join(".libra")
                .join(REPLACE_REF_DIR)
                .join(from.to_string()),
        )
        .expect("remove ref out of band");
        assert_eq!(
            resolve(from),
            from,
            "an external delete must be visible to a long-lived process"
        );
    }

    /// The ordinal builder's invariant (§C.4.1.1): under a pinned snapshot,
    /// a concurrent retarget is invisible to BOTH `resolve` and the
    /// signature — they answer from the same immutable map, so the stamp
    /// can never describe a different map than the walk used; after the pin
    /// exits, the mutation is immediately visible.
    #[test]
    #[serial_test::serial]
    fn pinned_snapshot_keeps_signature_and_resolution_coherent() {
        let repo = repo_fixture();
        let from = oid(0xa1);
        let to = oid(0xa2);
        let retarget = oid(0xa3);
        write_replace_ref(repo.path(), &from, &to);

        let _pin = WorktreeScope::pin_request_scope(repo.path().to_path_buf());
        let snap = snapshot();
        let sig = signature_of(&snap);
        with_pinned_snapshot_sync(snap.clone(), || {
            // A "concurrent" mutation lands mid-build.
            write_replace_ref(repo.path(), &from, &retarget);
            assert_eq!(
                resolve(from),
                to,
                "the pinned walk answers from the snapshot"
            );
            assert_eq!(
                effective_replace_signature(),
                sig,
                "the stamped signature describes the SAME map the walk used"
            );
        });
        assert_eq!(
            resolve(from),
            retarget,
            "after the pin exits the mutation is visible"
        );
        assert_ne!(
            effective_replace_signature(),
            sig,
            "the ambient signature now describes the mutated map"
        );
    }

    /// The REAL `replace -d` path: its removal is visible to the very next
    /// resolve in the same process (no snapshot can outlive the mutation).
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn delete_mutation_path_invalidates_the_cache() {
        // A real, migrated repository: with the 0-byte `repo_fixture` marker,
        // the first object write ran the whole schema migration in the
        // background and could hold the database past the 200 ms storage
        // config read, so object storage failed closed before `replace -d`
        // resolved the raw oid (FIX-LTR-07). The guards come first so the
        // fixture write also resolves storage config against this repository.
        let repo = tempfile::tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _cd = crate::utils::test::ChangeDirGuard::new(repo.path());
        let _pin = WorktreeScope::pin_request_scope(repo.path().to_path_buf());
        let objects = repo.path().join(".libra").join("objects");
        let from = oid(0xee);
        let to = oid(0xef);
        // `resolve_any` accepts a raw oid only when the object exists in
        // THIS repo's store.
        crate::utils::client_storage::ClientStorage::try_init(objects)
            .expect("storage")
            .put(
                &from,
                b"payload",
                git_internal::internal::object::types::ObjectType::Blob,
            )
            .expect("store fixture object");
        write_replace_ref(repo.path(), &from, &to);

        assert_eq!(resolve(from), to, "the mapping caches first");

        delete(&[from.to_string()]).await.expect("replace -d");
        assert_eq!(
            resolve(from),
            from,
            "the next resolve in the same process sees the delete's removal"
        );
    }

    #[tokio::test]
    async fn delete_preserves_loose_file_when_db_sync_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        let from = oid(0x11);
        let to = oid(0x22);
        let loose_path = replace_dir.join(from.to_string());
        let original_payload = format!("{to}\n");
        fs::write(&loose_path, &original_payload).expect("seed loose replace ref");

        let mut seen_calls: Vec<(String, Option<String>)> = Vec::new();
        let err = delete_replace_ref_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            from,
            |full_ref, new_oid| {
                seen_calls.push((full_ref, new_oid));
                async {
                    Err(CliError::fatal("injected ref-store delete failure")
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoWriteFailed))
                }
            },
        )
        .await
        .expect_err("injected DB sync failure must fail closed");

        assert!(
            err.to_string()
                .contains("injected ref-store delete failure")
        );
        assert_eq!(
            seen_calls,
            vec![(format!("{REPLACE_REF_DIR}/{from}"), None)],
            "DB delete should be attempted once"
        );
        assert_eq!(
            fs::read_to_string(&loose_path).expect("loose file must remain intact"),
            original_payload,
            "loose replace ref must remain untouched when DB sync fails"
        );
    }

    #[tokio::test]
    async fn create_and_overwrite_preserve_loose_state_when_db_sync_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        let from = oid(0x31);
        let old_to = oid(0x32);
        let new_to = oid(0x33);
        let loose_path = replace_dir.join(from.to_string());

        // 1. Create (no prior loose file) + injected DB sync failure -> loose file must NOT exist.
        let err = register_replacement_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            from,
            new_to,
            false,
            |_full_ref, _target| async {
                Err(CliError::fatal("injected ref-store create failure")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed))
            },
        )
        .await
        .expect_err("injected DB sync failure on create must fail closed");
        assert!(
            err.to_string()
                .contains("injected ref-store create failure")
        );
        assert!(
            !loose_path.exists(),
            "failed create must not leave a loose replace ref on disk"
        );

        // 2. Overwrite (-f with existing loose file) + injected DB sync failure ->
        //    existing loose file bytes must remain completely intact.
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
        let original_payload = format!("{old_to}\n");
        fs::write(&loose_path, &original_payload).expect("seed existing loose replace ref");

        let err = register_replacement_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            from,
            new_to,
            true,
            |_full_ref, _target| async {
                Err(CliError::fatal("injected ref-store overwrite failure")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed))
            },
        )
        .await
        .expect_err("injected DB sync failure on overwrite must fail closed");
        assert!(
            err.to_string()
                .contains("injected ref-store overwrite failure")
        );
        assert_eq!(
            fs::read_to_string(&loose_path).expect("existing loose file must remain intact"),
            original_payload,
            "failed overwrite must preserve original loose replace ref bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn filesystem_failure_rolls_back_db_sync_for_delete_create_and_overwrite() {
        use std::os::unix::fs::PermissionsExt;

        // Permission-denied filesystem fault injection requires non-root euid.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        let obj_existing = oid(0x41);
        let old_target = oid(0x42);
        let new_target = oid(0x43);
        let obj_new = oid(0x44);

        let existing_path = replace_dir.join(obj_existing.to_string());
        let original_payload = format!("{old_target}\n");
        fs::write(&existing_path, &original_payload).expect("seed existing loose ref");

        // Lock directory read-only (0o555): reads succeed, unlink & temp-file creation fail with EACCES.
        fs::set_permissions(&replace_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0555");

        // 1. Delete unlink fails -> DB must be rolled back from None to Some(old_target).
        let mut delete_ops: Vec<(String, Option<String>)> = Vec::new();
        let del_err = delete_replace_ref_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            obj_existing,
            |full_ref, target| {
                delete_ops.push((full_ref, target));
                async { Ok(()) }
            },
        )
        .await
        .expect_err("unlink in read-only dir must fail");
        assert_eq!(del_err.stable_code(), StableErrorCode::IoWriteFailed);
        assert_eq!(
            delete_ops,
            vec![
                (format!("{REPLACE_REF_DIR}/{obj_existing}"), None),
                (
                    format!("{REPLACE_REF_DIR}/{obj_existing}"),
                    Some(old_target.to_string())
                ),
            ],
            "DB must restore old OID when loose unlink fails"
        );
        assert_eq!(
            fs::read_to_string(&existing_path).expect("loose file still present"),
            original_payload
        );

        // 2. Overwrite atomic write fails -> DB must be rolled back to Some(old_target).
        let mut overwrite_ops: Vec<(String, Option<String>)> = Vec::new();
        let ow_err = register_replacement_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            obj_existing,
            new_target,
            true,
            |full_ref, target| {
                overwrite_ops.push((full_ref, target));
                async { Ok(()) }
            },
        )
        .await
        .expect_err("write_atomic in read-only dir must fail");
        assert_eq!(ow_err.stable_code(), StableErrorCode::IoWriteFailed);
        assert_eq!(
            overwrite_ops,
            vec![
                (
                    format!("{REPLACE_REF_DIR}/{obj_existing}"),
                    Some(new_target.to_string())
                ),
                (
                    format!("{REPLACE_REF_DIR}/{obj_existing}"),
                    Some(old_target.to_string())
                ),
            ],
            "DB must restore old OID when loose overwrite fails"
        );

        // 3. Create atomic write fails -> DB must be rolled back to None.
        let mut create_ops: Vec<(String, Option<String>)> = Vec::new();
        let cr_err = register_replacement_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            obj_new,
            new_target,
            false,
            |full_ref, target| {
                create_ops.push((full_ref, target));
                async { Ok(()) }
            },
        )
        .await
        .expect_err("create in read-only dir must fail");
        assert_eq!(cr_err.stable_code(), StableErrorCode::IoWriteFailed);
        assert_eq!(
            create_ops,
            vec![
                (
                    format!("{REPLACE_REF_DIR}/{obj_new}"),
                    Some(new_target.to_string())
                ),
                (format!("{REPLACE_REF_DIR}/{obj_new}"), None),
            ],
            "DB must delete newly created ref when loose write fails"
        );

        // Restore permissions so tempdir cleanup succeeds cleanly.
        fs::set_permissions(&replace_dir, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_and_write_reject_symlink_and_oversized_loose_replace_refs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        let victim = dir.path().join("outside-victim");
        let target_oid = oid(0x52);
        fs::write(&victim, format!("{target_oid}\n")).expect("write victim");

        let sym_obj = oid(0x51);
        let sym_path = replace_dir.join(sym_obj.to_string());
        std::os::unix::fs::symlink(&victim, &sym_path).expect("create symlink");

        let mut db_called = false;
        let del_err = delete_replace_ref_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            sym_obj,
            |_full_ref, _target| {
                db_called = true;
                async { Ok(()) }
            },
        )
        .await
        .expect_err("delete must refuse symlink via O_NOFOLLOW");
        assert_eq!(del_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(!db_called, "DB sync must not run when symlink is rejected");
        assert!(sym_path.symlink_metadata().is_ok(), "symlink untouched");

        let write_err = register_replacement_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            sym_obj,
            oid(0x53),
            true,
            |_full_ref, _target| {
                db_called = true;
                async { Ok(()) }
            },
        )
        .await
        .expect_err("overwrite must refuse symlink via O_NOFOLLOW");
        assert_eq!(write_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(!db_called, "DB sync must not run when symlink is rejected");

        // Oversized loose replace ref (> 4096 bytes) must also fail closed before DB sync.
        let big_obj = oid(0x54);
        fs::write(
            replace_dir.join(big_obj.to_string()),
            vec![b'a'; MAX_REPLACE_REF_FILE_BYTES + 1],
        )
        .expect("write oversized loose ref");
        let big_err = delete_replace_ref_with_sync(
            REPLACE_REF_DIR,
            &replace_dir,
            big_obj,
            |_full_ref, _target| {
                db_called = true;
                async { Ok(()) }
            },
        )
        .await
        .expect_err("oversized loose replace ref must fail closed");
        assert_eq!(big_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(!db_called);
    }

    #[tokio::test]
    async fn post_replacement_write_error_restores_loose_ref_and_rolls_back_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        let lock_path = dir.path().join("replace-ref.lock");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        // 1. Brand-new create fails AFTER replacing loose file on disk ->
        //    loose file must be removed and DB rolled back to None.
        let obj_new = oid(0x61);
        let target_a = oid(0x62);
        let new_path = replace_dir.join(obj_new.to_string());
        let mut create_db_ops: Vec<(String, Option<String>)> = Vec::new();
        let err = register_replacement_with_sync_and_writer(
            REPLACE_REF_DIR,
            dir.path(),
            &lock_path,
            obj_new,
            target_a,
            false,
            |full_ref, target| {
                create_db_ops.push((full_ref, target));
                async { Ok(()) }
            },
            |_full_ref| async { Ok(None) },
            |pinned, leaf, bytes| {
                pinned.write_leaf_atomic(leaf, bytes)?;
                Err(io::Error::other("simulated post-replace fsync failure"))
            },
        )
        .await
        .expect_err("post-replace write failure must propagate");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(
            !new_path.exists(),
            "post-replace failure on create must unlink newly replaced loose file"
        );
        assert_eq!(
            create_db_ops,
            vec![
                (
                    format!("{REPLACE_REF_DIR}/{obj_new}"),
                    Some(target_a.to_string())
                ),
                (format!("{REPLACE_REF_DIR}/{obj_new}"), None),
            ],
            "DB must roll back to None after loose file is unlinked"
        );

        // 2. Overwrite (-f) fails AFTER replacing loose file on disk ->
        //    loose file must be restored to prior OID and DB rolled back to prior OID.
        let obj_existing = oid(0x63);
        let old_target = oid(0x64);
        let new_target = oid(0x65);
        let existing_path = replace_dir.join(obj_existing.to_string());
        let old_payload = format!("{old_target}\n");
        fs::write(&existing_path, &old_payload).expect("seed prior loose replace ref");

        let mut overwrite_db_ops: Vec<(String, Option<String>)> = Vec::new();
        let err = register_replacement_with_sync_and_writer(
            REPLACE_REF_DIR,
            dir.path(),
            &lock_path,
            obj_existing,
            new_target,
            true,
            |full_ref, target| {
                overwrite_db_ops.push((full_ref, target));
                async { Ok(()) }
            },
            |_full_ref| async { Ok(None) },
            |pinned, leaf, bytes| {
                pinned.write_leaf_atomic(leaf, bytes)?;
                Err(io::Error::other("simulated post-replace chmod failure"))
            },
        )
        .await
        .expect_err("post-replace overwrite failure must propagate");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
        assert_eq!(
            fs::read_to_string(&existing_path).expect("prior loose file restored"),
            old_payload,
            "post-replace failure on overwrite must restore prior loose file bytes"
        );
        assert_eq!(
            overwrite_db_ops,
            vec![
                (
                    format!("{REPLACE_REF_DIR}/{obj_existing}"),
                    Some(new_target.to_string())
                ),
                (
                    format!("{REPLACE_REF_DIR}/{obj_existing}"),
                    Some(old_target.to_string())
                ),
            ],
            "DB must roll back to old_target after prior loose file is restored"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn post_replacement_write_error_when_restore_fails_keeps_db_reconciled_to_disk() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        let lock_path = dir.path().join("replace-ref.lock");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        let obj = oid(0x71);
        let old_target = oid(0x72);
        let new_target = oid(0x73);
        let path = replace_dir.join(obj.to_string());
        fs::write(&path, format!("{old_target}\n")).expect("seed prior loose ref");

        let mut db_state: Option<String> = Some(old_target.to_string());
        let replace_dir_clone = replace_dir.clone();
        let err = register_replacement_with_sync_and_writer(
            REPLACE_REF_DIR,
            dir.path(),
            &lock_path,
            obj,
            new_target,
            true,
            |_full_ref, target| {
                db_state = target;
                async { Ok(()) }
            },
            |_full_ref| async { Ok(None) },
            move |pinned, leaf, bytes| {
                pinned.write_leaf_atomic(leaf, bytes)?;
                // Lock dir read-only so restore cannot revert the loose file.
                fs::set_permissions(&replace_dir_clone, fs::Permissions::from_mode(0o555))?;
                Err(io::Error::other(
                    "simulated post-replace error with stuck disk state",
                ))
            },
        )
        .await
        .expect_err("post-replace write failure must propagate");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);

        let on_disk = fs::read_to_string(&path).expect("read loose file");
        assert_eq!(on_disk.trim(), new_target.to_string());
        assert_eq!(
            db_state.as_deref(),
            Some(on_disk.trim()),
            "when loose-file restore fails, DB must stay reconciled with actual on-disk OID"
        );
        assert!(
            crate::command::update_ref::replace_ref_intent_path(&lock_path).exists(),
            "durable recovery intent must stay preserved when loose-file restore fails"
        );

        fs::set_permissions(&replace_dir, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    }

    #[tokio::test]
    async fn concurrent_replace_operations_serialize_and_never_diverge_db_from_loose_file() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        let lock_path = dir.path().join("replace-ref.lock");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        let obj = oid(0x81);
        let target_1 = oid(0x82);
        let target_2 = oid(0x83);
        let db_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let s1 = dir.path().to_path_buf();
        let l1 = lock_path.clone();
        let db1 = db_slot.clone();
        let t1 = tokio::spawn(async move {
            register_replacement_with_sync_and_writer(
                REPLACE_REF_DIR,
                &s1,
                &l1,
                obj,
                target_1,
                true,
                move |_full_ref, target| {
                    let db = db1.clone();
                    async move {
                        *db.lock().expect("lock db1") = target;
                        // Deliberate yield between DB update and loose file write
                        // would interleave and diverge without ReplaceRefStoreLock.
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        Ok(())
                    }
                },
                |_full_ref| async { Ok(None) },
                |pinned, leaf, bytes| pinned.write_leaf_atomic(leaf, bytes),
            )
            .await
        });

        let s2 = dir.path().to_path_buf();
        let l2 = lock_path.clone();
        let db2 = db_slot.clone();
        let t2 = tokio::spawn(async move {
            register_replacement_with_sync_and_writer(
                REPLACE_REF_DIR,
                &s2,
                &l2,
                obj,
                target_2,
                true,
                move |_full_ref, target| {
                    let db = db2.clone();
                    async move {
                        *db.lock().expect("lock db2") = target;
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        Ok(())
                    }
                },
                |_full_ref| async { Ok(None) },
                |pinned, leaf, bytes| pinned.write_leaf_atomic(leaf, bytes),
            )
            .await
        });

        t1.await.expect("join t1").expect("t1 succeeds");
        t2.await.expect("join t2").expect("t2 succeeds");

        let loose_oid = fs::read_to_string(replace_dir.join(obj.to_string()))
            .expect("read loose file")
            .trim()
            .to_string();
        let db_oid = db_slot
            .lock()
            .expect("lock db")
            .clone()
            .expect("db populated");
        assert_eq!(
            db_oid, loose_oid,
            "serialized replace operations must leave DB and loose file identical"
        );
    }

    #[tokio::test]
    async fn failed_db_rollback_preserves_intent_and_subsequent_operation_reconciles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let replace_dir = dir.path().join("refs").join("replace");
        let lock_path = dir.path().join("replace-ref.lock");
        let intent_path = crate::command::update_ref::replace_ref_intent_path(&lock_path);
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");

        let obj = oid(0x91);
        let new_target = oid(0x92);
        let obj2 = oid(0x93);
        let target2 = oid(0x94);
        let mut sync_calls = 0usize;

        // 1. DB commit succeeds, loose write fails, AND DB rollback fails ->
        //    combined error must surface rollback failure AND preserve intent journal!
        let err = register_replacement_with_sync_and_writer(
            REPLACE_REF_DIR,
            dir.path(),
            &lock_path,
            obj,
            new_target,
            false,
            |_full_ref, _target| {
                sync_calls += 1;
                let call = sync_calls;
                async move {
                    if call == 1 {
                        Ok(())
                    } else {
                        Err(CliError::io("simulated rollback DB failure"))
                    }
                }
            },
            |_full_ref| async { Ok(None) },
            |_pinned, _leaf, _bytes| Err(io::Error::other("simulated loose write failure")),
        )
        .await
        .expect_err("failed write + failed rollback must error");
        assert!(
            err.to_string().contains("simulated rollback DB failure"),
            "rollback failure must not be discarded: {err}"
        );
        assert!(
            intent_path.exists(),
            "recovery intent journal must stay on disk when DB rollback fails"
        );
        assert!(
            !replace_dir.join(obj.to_string()).exists(),
            "loose file was not yet published"
        );

        // 2. Subsequent replace operation replays `replace-ref-intent.json`
        //    against the authoritative DB (`obj -> new_target`), converging
        //    the missing loose file BEFORE proceeding!
        let expected_ref = format!("{REPLACE_REF_DIR}/{obj}");
        register_replacement_with_sync_and_writer(
            REPLACE_REF_DIR,
            dir.path(),
            &lock_path,
            obj2,
            target2,
            false,
            |_full_ref, _target| async { Ok(()) },
            move |full_ref| {
                let expected = expected_ref.clone();
                async move {
                    if full_ref == expected {
                        Ok(Some(new_target.to_string()))
                    } else {
                        Ok(None)
                    }
                }
            },
            |pinned, leaf, bytes| pinned.write_leaf_atomic(leaf, bytes),
        )
        .await
        .expect("subsequent operation recovers prior intent and succeeds");

        assert_eq!(
            fs::read_to_string(replace_dir.join(obj.to_string()))
                .expect("recovered loose ref")
                .trim(),
            new_target.to_string(),
            "intent replay must converge crashed/failed-rollback loose ref to DB"
        );
        assert_eq!(
            fs::read_to_string(replace_dir.join(obj2.to_string()))
                .expect("new loose ref")
                .trim(),
            target2.to_string()
        );
        assert!(
            !intent_path.exists(),
            "intent journal must be cleared once converged"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_replace_parent_dir_rejected_across_create_delete_and_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside dir");
        let storage_dir = dir.path().join(".libra");
        fs::create_dir_all(storage_dir.join("refs")).expect("mkdir refs");
        let lock_path = storage_dir.join("replace-ref.lock");

        let obj = oid(0xa1);
        let repl = oid(0xa2);
        let victim_file = outside.path().join(obj.to_string());
        fs::write(&victim_file, format!("{repl}\n")).expect("seed outside victim");

        // Replace `.libra/refs/replace` with a symlink pointing outside storage.
        std::os::unix::fs::symlink(outside.path(), storage_dir.join("refs").join("replace"))
            .expect("symlink refs/replace");

        let mut db_called = false;
        let create_err = register_replacement_with_sync_and_writer(
            REPLACE_REF_DIR,
            &storage_dir,
            &lock_path,
            obj,
            oid(0xa3),
            true,
            |_r, _o| {
                db_called = true;
                async { Ok(()) }
            },
            |_r| async { Ok(None) },
            |pinned, leaf, bytes| pinned.write_leaf_atomic(leaf, bytes),
        )
        .await
        .expect_err("create/overwrite must reject symlinked refs/replace dir");
        assert_eq!(create_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            !db_called,
            "DB sync must not execute on symlinked replace dir"
        );
        assert_eq!(
            fs::read_to_string(&victim_file)
                .expect("victim untouched")
                .trim(),
            repl.to_string()
        );

        let delete_err = delete_replace_ref_with_sync_locked(
            REPLACE_REF_DIR,
            &storage_dir,
            &lock_path,
            obj,
            |_r, _o| {
                db_called = true;
                async { Ok(()) }
            },
            |_r| async { Ok(None) },
        )
        .await
        .expect_err("delete must reject symlinked refs/replace dir");
        assert_eq!(delete_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(!db_called);
        assert!(
            victim_file.exists(),
            "outside victim must never be unlinked"
        );

        let list_err =
            snapshot_replace_list_locked(REPLACE_REF_DIR, &storage_dir, &lock_path, |_r| async {
                Ok(None)
            })
            .await
            .expect_err("list must reject symlinked refs/replace dir");
        assert_eq!(list_err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[tokio::test]
    async fn delete_post_unlink_error_preserves_recovery_intent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().join(".libra");
        let replace_dir = storage_dir.join("refs").join("replace");
        fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
        let lock_path = storage_dir.join("replace-ref.lock");
        let intent_path = crate::command::update_ref::replace_ref_intent_path(&lock_path);

        let obj = oid(0xb1);
        let repl = oid(0xb2);
        let leaf_path = replace_dir.join(obj.to_string());
        fs::write(&leaf_path, format!("{repl}\n")).expect("seed loose ref");

        let mut db_ops: Vec<(String, Option<String>)> = Vec::new();
        let err = delete_replace_ref_with_sync_and_unlinker(
            REPLACE_REF_DIR,
            &storage_dir,
            &lock_path,
            obj,
            |full_ref, target| {
                db_ops.push((full_ref, target));
                async { Ok(()) }
            },
            |_full_ref| async { Ok(None) },
            |pinned, leaf| {
                assert!(pinned.unlink_leaf(leaf)?);
                Err(io::Error::other("simulated post-unlink dir fsync failure"))
            },
        )
        .await
        .expect_err("post-unlink fsync failure must propagate");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(!leaf_path.exists(), "leaf was unlinked before fsync error");
        assert_eq!(
            db_ops,
            vec![(format!("{REPLACE_REF_DIR}/{obj}"), None)],
            "DB stays deleted matching absent leaf"
        );
        assert!(
            intent_path.exists(),
            "durable recovery intent must remain preserved when unlink returns error after removing leaf"
        );
    }
}
