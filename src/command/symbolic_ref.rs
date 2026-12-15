//! Implements `symbolic-ref` for reading, updating, and deleting `HEAD`,
//! `refs/remotes/<remote>/HEAD`, and generic symbolic references
//! (Issue #556: `SY-02`, `SY-08`, `SY-03`, `SY-10`, `SY-11`).

use std::io::Write;

use clap::Parser;
use serde::Serialize;

use crate::{
    command::branch::is_valid_git_branch_name,
    internal::{
        branch::BranchStoreError,
        head::{Head, RemoteHeadSymbolicMutation},
        symbolic_ref::{self, SymbolicRefError, SymbolicRefResolveError},
        worktree_scope::WorktreeScope,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util,
    },
};

const HEAD_REF: &str = "HEAD";
const HEADS_PREFIX: &str = "refs/heads/";
const TAGS_PREFIX: &str = "refs/tags/";
const REMOTES_PREFIX: &str = "refs/remotes/";

/// `--help` examples shown in `libra symbolic-ref --help` output.
///
/// Cross-cutting `--help` EXAMPLES rollout per
/// `docs/development/commands/_general.md` item B.
pub const SYMBOLIC_REF_EXAMPLES: &str = "\
EXAMPLES:
    libra symbolic-ref HEAD                                                Print HEAD's symbolic target (refs/heads/<branch>)
    libra symbolic-ref --short HEAD                                        Print only the short branch name
    libra symbolic-ref HEAD refs/heads/main                                Update HEAD to point at refs/heads/main
    libra symbolic-ref -q HEAD                                             Suppress error output when HEAD is detached
    libra symbolic-ref --json HEAD                                         Structured JSON output for agents
    libra symbolic-ref refs/heads/alias refs/heads/main                    Create or update a generic symbolic ref
    libra symbolic-ref --no-recurse refs/heads/alias                       Print only the immediate symbolic target
    libra symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main   Set a remote default-branch symbolic ref
    libra symbolic-ref -d refs/heads/alias                                 Delete a non-HEAD symbolic ref";

#[derive(Parser, Debug)]
#[command(after_help = SYMBOLIC_REF_EXAMPLES)]
pub struct SymbolicRefArgs {
    /// Suppress error output when the ref is not symbolic.
    #[clap(short = 'q', long)]
    pub quiet: bool,

    /// Print only the shortened symbolic ref target.
    #[clap(long)]
    pub short: bool,

    /// Do not recursively follow symbolic references; print only the immediate target.
    #[clap(long = "no-recurse")]
    pub no_recurse: bool,

    /// Delete the symbolic ref. Deleting `HEAD` is always refused
    /// (`deleting 'HEAD' is not allowed`, exit 128); deleting a direct or
    /// missing ref fails with `Cannot delete <name>, not a symbolic ref` (128).
    #[clap(short = 'd', long = "delete", conflicts_with = "target")]
    pub delete: bool,

    /// Symbolic ref to read, update, or delete (defaults to `HEAD`).
    #[clap(value_name = "NAME")]
    pub name: Option<String>,

    #[cfg_attr(
        doc,
        doc = " New symbolic target (`refs/heads/<branch>` for `HEAD`, `refs/remotes/<remote>/<branch>` for remote `HEAD`, or any valid ref target for generic symbolic refs)."
    )]
    #[cfg_attr(
        not(doc),
        doc = " New symbolic target (refs/heads/<branch> for HEAD, refs/remotes/<remote>/<branch> for remote HEAD, or any valid ref target for generic symbolic refs)."
    )]
    #[clap(value_name = "REF")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SymbolicRefOutput {
    name: String,
    target: String,
    short: Option<String>,
    action: &'static str,
}

/// Shorten a symbolic reference target matching Git's `shorten_unambiguous_ref`
/// rules (`SY-10`, TC-3158..TC-3161):
///
/// 1. `refs/remotes/<remote>/HEAD` -> `<remote>`
/// 2. `refs/remotes/<rest>` -> `<rest>`
/// 3. `refs/heads/<rest>` -> `<rest>`
/// 4. `refs/tags/<rest>` -> `<rest>`
/// 5. `refs/<rest>` -> `<rest>`
/// 6. Otherwise -> verbatim
pub(crate) fn shorten_ref_name(target: &str) -> String {
    if let Some(rest) = target.strip_prefix(REMOTES_PREFIX) {
        if let Some(remote) = rest.strip_suffix("/HEAD")
            && !remote.is_empty()
            && !remote.contains('/')
        {
            return remote.to_string();
        }
        return rest.to_string();
    }
    if let Some(rest) = target.strip_prefix(HEADS_PREFIX) {
        return rest.to_string();
    }
    if let Some(rest) = target.strip_prefix(TAGS_PREFIX) {
        return rest.to_string();
    }
    if let Some(rest) = target.strip_prefix("refs/") {
        return rest.to_string();
    }
    target.to_string()
}

pub async fn execute(args: SymbolicRefArgs) -> Result<(), String> {
    execute_safe(args, &OutputConfig::default())
        .await
        .map_err(|err| err.render())
}

pub async fn execute_safe(args: SymbolicRefArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let result = run_symbolic_ref(&args, !output.is_json()).await?;

    if output.is_json() {
        emit_json_data("symbolic-ref", &result, output)
    } else if output.quiet || result.action == "set" || result.action == "delete" {
        Ok(())
    } else {
        let value = if args.short {
            result.short.as_deref().unwrap_or(result.target.as_str())
        } else {
            result.target.as_str()
        };
        write_symbolic_ref_output(value)
    }
}

async fn run_symbolic_ref(
    args: &SymbolicRefArgs,
    quiet_not_symbolic_is_silent: bool,
) -> CliResult<SymbolicRefOutput> {
    let name = args.name.as_deref().unwrap_or(HEAD_REF);
    let scope = WorktreeScope::for_request();

    if name == HEAD_REF {
        return run_local_head(args, &scope, quiet_not_symbolic_is_silent).await;
    }

    if let Some(remote) = remote_head_remote(name) {
        return run_remote_head(args, name, remote, &scope, quiet_not_symbolic_is_silent).await;
    }

    run_generic_symref(args, name, &scope, quiet_not_symbolic_is_silent).await
}

async fn run_local_head(
    args: &SymbolicRefArgs,
    scope: &WorktreeScope,
    quiet_detached_head_is_silent: bool,
) -> CliResult<SymbolicRefOutput> {
    if args.delete {
        // ADR-PL-08 / SR-01: deleting HEAD is permanently refused (exit 128).
        return Err(CliError::fatal("deleting 'HEAD' is not allowed")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    if let Some(target) = args.target.as_deref() {
        set_head_target(target).await?;
        return Ok(SymbolicRefOutput {
            name: HEAD_REF.to_string(),
            target: target.to_string(),
            short: Some(shorten_ref_name(target)),
            action: "set",
        });
    }

    let branch_name = match Head::current_result().await.map_err(map_head_error)? {
        Head::Branch(branch_name) => branch_name,
        Head::Detached(_) if args.quiet && quiet_detached_head_is_silent => {
            return Err(CliError::silent_exit(1));
        }
        Head::Detached(_) => {
            let error = CliError::failure("HEAD is not a symbolic ref")
                .with_stable_code(StableErrorCode::CliInvalidTarget);
            let error = if args.quiet {
                error.with_exit_code(1)
            } else {
                error.with_hint("switch to a branch before reading HEAD as a symbolic ref.")
            };
            return Err(error);
        }
    };

    let full_head_target = canonical_head_target(&branch_name);
    if args.no_recurse {
        return Ok(SymbolicRefOutput {
            name: HEAD_REF.to_string(),
            short: Some(shorten_ref_name(&full_head_target)),
            target: full_head_target,
            action: "read",
        });
    }

    match symbolic_ref::resolve_symbolic_ref(HEAD_REF, scope, true).await {
        Ok(resolved) => {
            let short = shorten_ref_name(&resolved.final_target);
            Ok(SymbolicRefOutput {
                name: HEAD_REF.to_string(),
                target: resolved.final_target,
                short: Some(short),
                action: "read",
            })
        }
        Err(SymbolicRefResolveError::NotSymbolic { .. }) => Ok(SymbolicRefOutput {
            name: HEAD_REF.to_string(),
            short: Some(shorten_ref_name(&full_head_target)),
            target: full_head_target,
            action: "read",
        }),
        Err(err) => Err(map_resolve_error(
            HEAD_REF,
            err,
            args.quiet,
            quiet_detached_head_is_silent,
        )),
    }
}

/// The remote name when `name` is `refs/remotes/<remote>/HEAD`.
fn remote_head_remote(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(REMOTES_PREFIX)?;
    let remote = rest.strip_suffix("/HEAD")?;
    (!remote.is_empty() && !remote.contains('/')).then_some(remote)
}

/// Read, write, or delete `refs/remotes/<remote>/HEAD` (`SY-03`).
async fn run_remote_head(
    args: &SymbolicRefArgs,
    name: &str,
    remote: &str,
    scope: &WorktreeScope,
    quiet_not_symbolic_is_silent: bool,
) -> CliResult<SymbolicRefOutput> {
    if args.delete {
        return match Head::delete_symbolic_remote_head(remote)
            .await
            .map_err(map_head_write_error)?
        {
            RemoteHeadSymbolicMutation::Applied => Ok(SymbolicRefOutput {
                name: name.to_string(),
                target: String::new(),
                short: None,
                action: "delete",
            }),
            RemoteHeadSymbolicMutation::NotFound | RemoteHeadSymbolicMutation::BlockedByDirect => {
                Err(cannot_delete_not_symbolic(name))
            }
        };
    }

    if let Some(target) = args.target.as_deref() {
        // Libra stores only the same remote's branch name in a remote HEAD row.
        let Some(branch) = target
            .strip_prefix(REMOTES_PREFIX)
            .and_then(|rest| rest.strip_prefix(remote))
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|branch| !branch.is_empty())
        else {
            return Err(CliError::failure(format!(
                "unsupported target '{target}' for {name}: a remote HEAD can only point at refs/remotes/{remote}/<branch>"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        };
        if !is_valid_git_branch_name(branch) {
            return Err(
                CliError::failure(format!("invalid branch name '{branch}' for {name}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget),
            );
        }
        symbolic_ref::upsert_remote_head_symbolic_replacing_direct(remote, target)
            .await
            .map_err(|err| map_symbolic_ref_error("update", name, err))?;
        return Ok(SymbolicRefOutput {
            name: name.to_string(),
            target: target.to_string(),
            short: Some(shorten_ref_name(target)),
            action: "set",
        });
    }

    let resolved = symbolic_ref::resolve_symbolic_ref(name, scope, !args.no_recurse)
        .await
        .map_err(|err| map_resolve_error(name, err, args.quiet, quiet_not_symbolic_is_silent))?;
    let short = shorten_ref_name(&resolved.final_target);
    Ok(SymbolicRefOutput {
        name: name.to_string(),
        target: resolved.final_target,
        short: Some(short),
        action: "read",
    })
}

/// Read, write, or delete a generic symbolic reference stored in
/// `symbolic_reference` (`SY-02`, `SY-08`, `SY-10`, `SY-11`).
async fn run_generic_symref(
    args: &SymbolicRefArgs,
    name: &str,
    scope: &WorktreeScope,
    quiet_not_symbolic_is_silent: bool,
) -> CliResult<SymbolicRefOutput> {
    if args.delete {
        if symbolic_ref::validate_symbolic_ref_name(name).is_err() {
            return Err(cannot_delete_not_symbolic(name));
        }
        let deleted = symbolic_ref::delete_symbolic_ref(name, scope)
            .await
            .map_err(|err| map_symbolic_ref_error("delete", name, err))?;
        if !deleted {
            return Err(cannot_delete_not_symbolic(name));
        }
        return Ok(SymbolicRefOutput {
            name: name.to_string(),
            target: String::new(),
            short: None,
            action: "delete",
        });
    }

    if let Some(target) = args.target.as_deref() {
        symbolic_ref::upsert_symbolic_ref_replacing_direct(name, target, scope)
            .await
            .map_err(|err| map_symbolic_ref_error("update", name, err))?;
        return Ok(SymbolicRefOutput {
            name: name.to_string(),
            target: target.to_string(),
            short: Some(shorten_ref_name(target)),
            action: "set",
        });
    }

    let resolved = symbolic_ref::resolve_symbolic_ref(name, scope, !args.no_recurse)
        .await
        .map_err(|err| map_resolve_error(name, err, args.quiet, quiet_not_symbolic_is_silent))?;
    let short = shorten_ref_name(&resolved.final_target);
    Ok(SymbolicRefOutput {
        name: name.to_string(),
        target: resolved.final_target,
        short: Some(short),
        action: "read",
    })
}

fn cannot_delete_not_symbolic(name: &str) -> CliError {
    CliError::fatal(format!("Cannot delete {name}, not a symbolic ref"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

fn non_head_not_symbolic_error(message: String, quiet: bool, quiet_is_silent: bool) -> CliError {
    if quiet && quiet_is_silent {
        return CliError::silent_exit(1);
    }
    if quiet {
        return CliError::failure(message)
            .with_exit_code(1)
            .with_stable_code(StableErrorCode::CliInvalidTarget);
    }
    CliError::fatal(message)
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

fn map_resolve_error(
    name: &str,
    error: SymbolicRefResolveError,
    quiet: bool,
    quiet_is_silent: bool,
) -> CliError {
    match error {
        SymbolicRefResolveError::NotSymbolic { .. } => non_head_not_symbolic_error(
            format!("ref {name} is not a symbolic ref"),
            quiet,
            quiet_is_silent,
        ),
        SymbolicRefResolveError::DetachedHeadTarget { target, .. } => non_head_not_symbolic_error(
            format!("ref {name} is not a symbolic ref (resolves to detached {target})"),
            quiet,
            quiet_is_silent,
        ),
        SymbolicRefResolveError::Cycle { .. }
        | SymbolicRefResolveError::MaxDepthExceeded { .. } => CliError::fatal(error.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget),
        SymbolicRefResolveError::Corrupt(detail) => CliError::fatal(format!(
            "corrupt reference while reading '{name}': {detail}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt),
        SymbolicRefResolveError::Database(detail) => {
            CliError::fatal(format!("failed to read symbolic ref '{name}': {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
    }
}

fn map_symbolic_ref_error(action: &str, name: &str, error: SymbolicRefError) -> CliError {
    match error {
        SymbolicRefError::InvalidName { .. }
        | SymbolicRefError::ReservedName { .. }
        | SymbolicRefError::InvalidTarget { .. }
        | SymbolicRefError::InvalidScope { .. }
        | SymbolicRefError::AlreadyExists { .. }
        | SymbolicRefError::NotFound { .. }
        | SymbolicRefError::Conflict { .. } => CliError::failure(error.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget),
        SymbolicRefError::Database(detail) => CliError::fatal(format!(
            "failed to {action} symbolic ref '{name}': {detail}"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed),
    }
}

fn canonical_head_target(stored: &str) -> String {
    if stored.starts_with("refs/") {
        stored.to_string()
    } else {
        format!("{HEADS_PREFIX}{stored}")
    }
}

async fn set_head_target(target: &str) -> CliResult<()> {
    if !target.starts_with("refs/") {
        return Err(CliError::fatal("Refusing to point HEAD outside of refs/")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("use a full reference starting with 'refs/' such as 'refs/heads/main'."));
    }

    let stored_target = if let Some(branch_name) = target.strip_prefix(HEADS_PREFIX) {
        validate_branch_name(branch_name)?;
        // Part C W0 (§C.11): pointing this worktree's HEAD at a branch already
        // checked out in ANOTHER worktree would create a forbidden duplicate
        // checkout. `branch_checked_out_elsewhere` excludes the current worktree, so
        // re-pointing at this worktree's own current branch is still allowed.
        let checked_out = Head::branch_checked_out_elsewhere_result(branch_name)
            .await
            .map_err(|error| {
                CliError::fatal(format!(
                    "cannot determine whether branch '{branch_name}' is checked out in another \
                     worktree: {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
        if let Some(other) = checked_out {
            return Err(CliError::fatal(format!(
                "cannot point HEAD at '{branch_name}': it is already checked out at worktree '{other}'"
            ))
            // §C.13: branch checked out in another worktree → LBR-CONFLICT-002.
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint("check out a different branch, or run the command in that worktree"));
        }
        branch_name.to_string()
    } else {
        // RBT-04 / DEFER-SY-05 (TC-0347): allow any valid `refs/*` target for HEAD
        // outside `refs/heads/` (e.g. `refs/foo`, `refs/remotes/origin/branch1`),
        // storing the canonical `refs/...` string directly in the HEAD row.
        if !util::is_valid_refname(target) {
            return Err(CliError::fatal(format!(
                "Refusing to set 'HEAD' to invalid ref '{target}'"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        target.to_string()
    };

    Head::update_result(Head::Branch(stored_target), None)
        .await
        .map_err(map_head_write_error)?;
    Ok(())
}

fn validate_branch_name(branch_name: &str) -> CliResult<()> {
    if is_valid_git_branch_name(branch_name) {
        Ok(())
    } else {
        Err(invalid_branch_target(branch_name))
    }
}

fn invalid_branch_target(branch_name: &str) -> CliError {
    CliError::failure(format!(
        "invalid branch name in symbolic ref target: '{branch_name}'"
    ))
    .with_stable_code(StableErrorCode::CliInvalidTarget)
    .with_hint("use a valid local branch name under refs/heads/.")
}

fn write_symbolic_ref_output(value: &str) -> CliResult<()> {
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    match writeln!(writer, "{value}") {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(
            CliError::fatal(format!("failed to write symbolic-ref output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

fn map_head_error(error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to read HEAD symbolic ref: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        other => CliError::fatal(format!("failed to read HEAD symbolic ref: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

fn map_head_write_error(error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to update HEAD symbolic ref: {detail}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        }
        other => CliError::fatal(format!("failed to update HEAD symbolic ref: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{SYMBOLIC_REF_EXAMPLES, SymbolicRefArgs, shorten_ref_name};

    #[test]
    fn parses_read_head_defaults() {
        let args = SymbolicRefArgs::try_parse_from(["symbolic-ref"]).unwrap();
        assert!(!args.quiet);
        assert!(!args.short);
        assert!(!args.no_recurse);
        assert!(args.name.is_none());
        assert!(args.target.is_none());
    }

    #[test]
    fn parses_short_head() {
        let args = SymbolicRefArgs::try_parse_from(["symbolic-ref", "--short", "HEAD"]).unwrap();
        assert!(args.short);
        assert_eq!(args.name.as_deref(), Some("HEAD"));
    }

    #[test]
    fn parses_set_head_target() {
        let args = SymbolicRefArgs::try_parse_from(["symbolic-ref", "HEAD", "refs/heads/feature"])
            .unwrap();
        assert_eq!(args.name.as_deref(), Some("HEAD"));
        assert_eq!(args.target.as_deref(), Some("refs/heads/feature"));
    }

    #[test]
    fn sy02_no_recurse_argument_is_registered() {
        let args = SymbolicRefArgs::try_parse_from([
            "symbolic-ref",
            "--no-recurse",
            "refs/heads/self-reference",
        ])
        .expect("--no-recurse must parse cleanly");
        assert!(args.no_recurse);
        assert_eq!(args.name.as_deref(), Some("refs/heads/self-reference"));
        assert!(args.target.is_none());
    }

    #[test]
    fn sy02_examples_include_non_head_name() {
        assert!(
            SYMBOLIC_REF_EXAMPLES.contains("refs/heads/alias"),
            "EXAMPLES must include a non-HEAD symbolic ref example:\n{SYMBOLIC_REF_EXAMPLES}"
        );
        assert!(
            SYMBOLIC_REF_EXAMPLES.contains("refs/remotes/origin/HEAD"),
            "EXAMPLES must include a remote HEAD example:\n{SYMBOLIC_REF_EXAMPLES}"
        );
        assert!(
            SYMBOLIC_REF_EXAMPLES.contains("--no-recurse"),
            "EXAMPLES must include --no-recurse:\n{SYMBOLIC_REF_EXAMPLES}"
        );
    }

    #[test]
    fn sy10_shorten_ref_name_matches_git_rules() {
        assert_eq!(shorten_ref_name("refs/heads/main"), "main");
        assert_eq!(shorten_ref_name("refs/heads/äöü"), "äöü");
        assert_eq!(shorten_ref_name("refs/heads/%foo"), "%foo");
        assert_eq!(shorten_ref_name("refs/headsXfoo"), "headsXfoo");
        assert_eq!(shorten_ref_name("refs/remotes/origin/HEAD"), "origin");
        assert_eq!(shorten_ref_name("refs/remotes/origin/main"), "origin/main");
        assert_eq!(shorten_ref_name("refs/tags/v1.0"), "v1.0");
        assert_eq!(shorten_ref_name("nowhere"), "nowhere");
    }
}
