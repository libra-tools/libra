//! Sandboxed repository-local hooks (`core.hooksPath`, `.libra/hooks`, and
//! `.git/hooks` fallback).
//!
//! This is deliberately separate from [`crate::internal::ai::hooks`], which
//! ingests lifecycle events emitted by external AI agents. Repository hooks
//! are user-authored executables invoked around VCS mutations. They therefore
//! run with structured argv (never `sh -c`) inside the required workspace-write
//! sandbox with network denied.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use crate::{
    internal::ai::sandbox::{
        CommandSpec, NetworkAccess, SandboxEnforcement, SandboxPermissions, SandboxPolicy,
        SandboxRuntimeConfig, ToolSandboxContext, run_command_spec,
    },
    utils::{output::OutputConfig, path, util},
};

const HOOK_TIMEOUT_MS: u64 = 15 * 60 * 1_000;
const HOOK_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const HOOK_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const LIBRA_NO_HOOKS_ENV: &str = "LIBRA_NO_HOOKS";

/// Task-local execution policy for repository hooks (plan-20261019 MC-23).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HookPolicy {
    /// Default behavior: run configured hooks inside the workspace sandbox.
    #[default]
    Allow,
    /// Refuse to spawn any runnable hook process within this async scope.
    Refuse,
}

/// Outcome of an advisory post-operation hook invocation (plan-20261019 MC-23).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvisoryOutcome {
    /// No runnable hook was present (absent, disabled via `LIBRA_NO_HOOKS`, or shipped no-op).
    NotRun,
    /// The hook ran and exited with status 0 without timing out.
    Ran,
    /// A runnable hook was present but refused by [`HookPolicy::Refuse`]; no process was spawned.
    RefusedByPolicy,
    /// The hook failed to launch, timed out, or exited non-zero (warning already emitted).
    Failed,
}

tokio::task_local! {
    static CURRENT_HOOK_POLICY: HookPolicy;
}

/// Run `fut` under the given repository-hook execution policy.
pub async fn with_hook_policy<F, T>(policy: HookPolicy, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    CURRENT_HOOK_POLICY.scope(policy, fut).await
}

/// Return the active repository-hook policy for the current async task
/// (defaults to [`HookPolicy::Allow`] outside any explicit scope).
pub fn current_hook_policy() -> HookPolicy {
    CURRENT_HOOK_POLICY
        .try_with(|policy| *policy)
        .unwrap_or(HookPolicy::Allow)
}

/// Repository-hook lifecycle names. `as_str()` is also the exact canonical
/// filename under `.libra/hooks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoHook {
    PreCommit,
    PrepareCommitMsg,
    CommitMsg,
    PostCommit,
    PostCheckout,
    PreRebase,
    PreMergeCommit,
    PostMerge,
    PostRewrite,
    ApplypatchMsg,
    PreApplypatch,
    PostApplypatch,
}

impl RepoHook {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreCommit => "pre-commit",
            Self::PrepareCommitMsg => "prepare-commit-msg",
            Self::CommitMsg => "commit-msg",
            Self::PostCommit => "post-commit",
            Self::PostCheckout => "post-checkout",
            Self::PreRebase => "pre-rebase",
            Self::PreMergeCommit => "pre-merge-commit",
            Self::PostMerge => "post-merge",
            Self::PostRewrite => "post-rewrite",
            Self::ApplypatchMsg => "applypatch-msg",
            Self::PreApplypatch => "pre-applypatch",
            Self::PostApplypatch => "post-applypatch",
        }
    }
}

#[derive(Debug)]
pub struct RepoHookOutput {
    pub path: PathBuf,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RepoHookError {
    #[error("failed to locate the repository root for hook execution: {0}")]
    Repository(#[source] std::io::Error),
    #[error("failed to inspect repository hooks directory '{path}': {source}")]
    HooksDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("repository hooks directory '{path}' must not be a symbolic link")]
    SymlinkedHooksDirectory { path: PathBuf },
    #[error("repository hooks path '{path}' is not a directory")]
    HooksPathNotDirectory { path: PathBuf },
    #[error("failed to inspect repository hook '{path}': {source}")]
    HookMetadata {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("repository hook '{path}' must be a regular file, not a symbolic link")]
    SymlinkedHook { path: PathBuf },
    #[error("repository hook '{path}' is not a regular file")]
    HookNotFile { path: PathBuf },
    #[cfg(unix)]
    #[error("repository hook '{path}' is not executable; run 'chmod +x {path}'")]
    HookNotExecutable { path: PathBuf },
    #[error("repository hook '{path}' is {size} bytes, exceeding the {limit}-byte safety limit")]
    HookTooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    #[error("repository hook path '{path}' is not valid UTF-8")]
    NonUtf8HookPath { path: PathBuf },
    #[error("failed to create a private execution copy for repository hook '{path}': {source}")]
    HookCopy {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "repository hook requested an unexpected writable message file '{actual}' (expected '{expected}')"
    )]
    UnexpectedMessageFile { actual: PathBuf, expected: PathBuf },
    #[error("repository hook message file '{path}' must be a regular file, not a symbolic link")]
    SymlinkedMessageFile { path: PathBuf },
    #[error("repository hook message file '{path}' is not a regular file")]
    MessageFileNotFile { path: PathBuf },
    #[error("failed to inspect repository hook message file '{path}': {source}")]
    MessageFileMetadata {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to stage repository hook message file '{path}': {detail}")]
    MessageFileStage { path: PathBuf, detail: String },
    #[error("failed to read repository hook configuration '{key}': {detail}")]
    ConfigRead { key: &'static str, detail: String },
    #[error("sandboxed repository hook '{path}' could not run: {detail}")]
    Sandbox { path: PathBuf, detail: String },
    #[error("repository hook '{}' refused by active hook policy", hook.as_str())]
    RefusedByPolicy { hook: RepoHook },
}

/// Return the commit-lifecycle hooks (`pre-commit`, `prepare-commit-msg`,
/// `commit-msg`, `post-commit`) that would execute for the current repository.
///
/// Shares the exact same resolution logic as [`run_repo_hook_with_io`] without
/// copying or spawning any hook process.
pub fn runnable_commit_hooks() -> Result<Vec<RepoHook>, RepoHookError> {
    const COMMIT_HOOKS: [RepoHook; 4] = [
        RepoHook::PreCommit,
        RepoHook::PrepareCommitMsg,
        RepoHook::CommitMsg,
        RepoHook::PostCommit,
    ];
    if repo_hooks_disabled() {
        return Ok(Vec::new());
    }
    let hooks_path_config = read_core_hooks_path_sync()?;
    let mut runnable = Vec::new();
    for hook in COMMIT_HOOKS {
        if resolve_runnable_hook_with_config(hook, hooks_path_config.as_deref())?.is_some() {
            runnable.push(hook);
        }
    }
    Ok(runnable)
}

struct ResolvedHookContext {
    repo_root: PathBuf,
    worktree_gitdir: PathBuf,
    hook_path: PathBuf,
}

/// Fall back to reading `core.hooksPath` from the current repository's own
/// local config store only when the local store is demonstrably intact.
///
/// This preserves fail-closed errors when local repository config or backend
/// authority is corrupt/missing, while allowing unreadable outer global/system
/// config files (e.g. `~/.libra/config.db` replaced with a directory in
/// `compat_config_defaults_semantics`) to be skipped during optional hook
/// lookup.
async fn read_local_core_hooks_path_fallback() -> Option<Option<String>> {
    let storage = util::try_get_storage_path(None).ok()?;
    let backend = crate::storage::runtime::detect_repo_backend(&storage).ok()?;
    let local_db = match backend {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = storage.join(util::DATABASE);
            if !db.is_file() {
                return None;
            }
            db
        }
        crate::storage::StorageBackendKind::Redb => {
            // Confirm the local Redb config store itself opens cleanly so a
            // corrupt local store never masks an error by returning `Ok(None)`.
            crate::storage::runtime::open_repo_config_store_read_only(&storage)
                .await
                .ok()?;
            storage.join(util::DATABASE)
        }
    };
    crate::internal::config::read_local_config_value_from_db_path(&local_db, "core.hooksPath")
        .await
        .ok()
}

async fn read_core_hooks_path_async() -> Result<Option<String>, RepoHookError> {
    match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.hooksPath",
    )
    .await
    {
        Ok(value) => Ok(value),
        Err(error) => {
            if let Some(local_val) = read_local_core_hooks_path_fallback().await {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    "skipping unreadable outer config scope while resolving core.hooksPath"
                );
                return Ok(local_val);
            }
            Err(RepoHookError::ConfigRead {
                key: "core.hooksPath",
                detail: format!("{error:#}"),
            })
        }
    }
}

async fn read_core_hooks_path_standalone_async() -> Result<Option<String>, RepoHookError> {
    match crate::internal::config::read_cascaded_config_value_strict_standalone(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.hooksPath",
    )
    .await
    {
        Ok(value) => Ok(value),
        Err(error) => {
            if let Some(local_val) = read_local_core_hooks_path_fallback().await {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    "skipping unreadable outer config scope while resolving core.hooksPath"
                );
                return Ok(local_val);
            }
            Err(RepoHookError::ConfigRead {
                key: "core.hooksPath",
                detail: format!("{error:#}"),
            })
        }
    }
}

fn read_core_hooks_path_sync() -> Result<Option<String>, RepoHookError> {
    if let Some(entry) = crate::internal::config::current_cli_config_override_last("core.hooksPath")
    {
        return Ok(Some(entry.value));
    }
    let override_lease = crate::internal::config::capture_cli_config_override_lease();
    let request_scope = crate::internal::worktree_scope::WorktreeScope::request_scope();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| RepoHookError::ConfigRead {
                key: "core.hooksPath",
                detail: format!("failed to initialize runtime: {err}"),
            })?;
        let read_fut = crate::internal::config::with_cli_config_override_lease(
            override_lease,
            read_core_hooks_path_standalone_async(),
        );
        match request_scope {
            Some(scope) => runtime.block_on(crate::internal::worktree_scope::with_request_scope(
                Some(scope),
                read_fut,
            )),
            None => runtime.block_on(read_fut),
        }
    })
    .join()
    .map_err(|_| RepoHookError::ConfigRead {
        key: "core.hooksPath",
        detail: "config reader thread panicked".to_string(),
    })?
}

fn expand_hooks_path(raw: &str, repo_root: &Path) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(home) = home
            && !home.is_empty()
        {
            let home_path = PathBuf::from(home);
            return if raw == "~" {
                home_path
            } else {
                home_path.join(raw.trim_start_matches("~/"))
            };
        }
    }
    let candidate = PathBuf::from(raw);
    if candidate.is_absolute() {
        candidate
    } else {
        repo_root.join(candidate)
    }
}

fn inspect_hooks_dir_for_hook(
    hooks_dir: &Path,
    hook: RepoHook,
    ignore_shipped_noop: bool,
) -> Result<Option<PathBuf>, RepoHookError> {
    let hooks_metadata = match fs::symlink_metadata(hooks_dir) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RepoHookError::HooksDirectory {
                path: hooks_dir.to_path_buf(),
                source,
            });
        }
    };
    if hooks_metadata.file_type().is_symlink() {
        return Err(RepoHookError::SymlinkedHooksDirectory {
            path: hooks_dir.to_path_buf(),
        });
    }
    if !hooks_metadata.is_dir() {
        return Err(RepoHookError::HooksPathNotDirectory {
            path: hooks_dir.to_path_buf(),
        });
    }

    let Some(hook_path) = resolve_hook_path(hooks_dir, hook)? else {
        return Ok(None);
    };
    if ignore_shipped_noop
        && hook == RepoHook::PreCommit
        && is_shipped_noop_pre_commit_source(&hook_path)?
    {
        return Ok(None);
    }
    Ok(Some(hook_path))
}

async fn resolve_runnable_hook(
    hook: RepoHook,
) -> Result<Option<ResolvedHookContext>, RepoHookError> {
    if repo_hooks_disabled() {
        return Ok(None);
    }
    let hooks_path_config = read_core_hooks_path_async().await?;
    resolve_runnable_hook_with_config(hook, hooks_path_config.as_deref())
}

fn resolve_runnable_hook_with_config(
    hook: RepoHook,
    hooks_path_config: Option<&str>,
) -> Result<Option<ResolvedHookContext>, RepoHookError> {
    if repo_hooks_disabled() {
        return Ok(None);
    }
    let repo_root = util::try_working_dir().map_err(RepoHookError::Repository)?;
    let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(RepoHookError::Repository)?;

    if let Some(raw_hooks_path) = hooks_path_config {
        // Explicit `core.hooksPath` overrides default hook directories without
        // falling back; an empty value disables hooks (matching Git).
        if raw_hooks_path.is_empty() {
            return Ok(None);
        }
        let configured_dir = expand_hooks_path(raw_hooks_path, &repo_root);
        let Some(hook_path) = inspect_hooks_dir_for_hook(&configured_dir, hook, true)? else {
            return Ok(None);
        };
        return Ok(Some(ResolvedHookContext {
            repo_root,
            worktree_gitdir,
            hook_path,
        }));
    }

    // Default precedence: `.libra/hooks` first, then `.git/hooks` compatibility
    // fallback when the requested hook is absent (or shipped no-op) in `.libra/hooks`.
    let libra_hooks_dir = path::hooks();
    if let Some(hook_path) = inspect_hooks_dir_for_hook(&libra_hooks_dir, hook, true)? {
        return Ok(Some(ResolvedHookContext {
            repo_root,
            worktree_gitdir,
            hook_path,
        }));
    }

    let dot_git = repo_root.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(RepoHookError::SymlinkedHooksDirectory { path: dot_git });
        }
        Ok(meta) if meta.is_dir() => {
            let git_hooks_dir = dot_git.join("hooks");
            if let Some(hook_path) = inspect_hooks_dir_for_hook(&git_hooks_dir, hook, false)? {
                return Ok(Some(ResolvedHookContext {
                    repo_root,
                    worktree_gitdir,
                    hook_path,
                }));
            }
        }
        Ok(_) => {}
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(RepoHookError::HooksDirectory {
                path: dot_git,
                source,
            });
        }
    }

    Ok(None)
}

/// Run one repository hook if its canonical file exists.
///
/// Resolution is deterministic: the extensionless Git-shaped name wins, then
/// platform compatibility suffixes (`.sh` on Unix; `.ps1`, `.exe`, `.cmd`, and
/// `.bat` on Windows, in that order). Only one file runs. A present but unsafe
/// higher-precedence candidate is an error; it never silently falls through to
/// a different script.
pub async fn run_repo_hook(
    hook: RepoHook,
    args: &[String],
) -> Result<Option<RepoHookOutput>, RepoHookError> {
    run_repo_hook_with_io(hook, args, None, None).await
}

/// Run one repository hook with optional stdin and a single writable commit or
/// merge message file (`COMMIT_EDITMSG` or `MERGE_MSG`). The message file is
/// staged into a private per-invocation temp directory outside `.libra/` so
/// hooks may rewrite it in-place or via atomic rename (`mv "$1.tmp" "$1"`)
/// without making `.libra/` metadata writable inside the hook sandbox.
pub async fn run_repo_hook_with_io(
    hook: RepoHook,
    args: &[String],
    stdin: Option<&[u8]>,
    writable_message_file: Option<&Path>,
) -> Result<Option<RepoHookOutput>, RepoHookError> {
    run_repo_hook_with_io_and_env(hook, args, stdin, writable_message_file, &[]).await
}

/// Like [`run_repo_hook_with_io`], plus explicit caller-selected environment
/// variables (such as `GIT_EDITOR` for `prepare-commit-msg`).
pub async fn run_repo_hook_with_io_and_env(
    hook: RepoHook,
    args: &[String],
    stdin: Option<&[u8]>,
    writable_message_file: Option<&Path>,
    extra_env: &[(&str, &str)],
) -> Result<Option<RepoHookOutput>, RepoHookError> {
    let Some(resolved) = resolve_runnable_hook(hook).await? else {
        return Ok(None);
    };
    if current_hook_policy() == HookPolicy::Refuse {
        return Err(RepoHookError::RefusedByPolicy { hook });
    }
    let ResolvedHookContext {
        repo_root,
        worktree_gitdir,
        hook_path,
    } = resolved;
    let execution_dir = tempfile::Builder::new()
        .prefix("hook-run-")
        .tempdir_in(&worktree_gitdir)
        .map_err(|source| RepoHookError::HookCopy {
            path: hook_path.clone(),
            source,
        })?;
    let execution_path = copy_hook_for_execution(&hook_path, execution_dir.path())?;
    if hook == RepoHook::PreCommit && is_shipped_noop_pre_commit(&execution_path)? {
        // `libra init` has historically installed an inert pre-commit example.
        // Treat the exact shipped bytes as an absent hook: this avoids paying
        // sandbox startup cost for a no-op on every platform. Any customization
        // changes the bytes and therefore remains subject to required,
        // fail-closed sandbox enforcement.
        return Ok(None);
    }
    let hook_program = execution_path
        .to_str()
        .ok_or_else(|| RepoHookError::NonUtf8HookPath {
            path: execution_path.clone(),
        })?;

    let mut writable_roots = vec![repo_root.clone()];
    let mut staged_args = args.to_vec();
    let mut staged_message: Option<(PathBuf, PathBuf, tempfile::TempDir)> = None;
    if let Some(message_file) = writable_message_file {
        let expected_commit = worktree_gitdir.join("COMMIT_EDITMSG");
        let expected_merge = worktree_gitdir.join("MERGE_MSG");
        let expected_canonical = |p: &Path| fs::canonicalize(p).ok();
        let matches_allowed = message_file == expected_commit
            || message_file == expected_merge
            || expected_canonical(message_file).is_some_and(|canon| {
                expected_canonical(&expected_commit).as_ref() == Some(&canon)
                    || expected_canonical(&expected_merge).as_ref() == Some(&canon)
            });
        if !matches_allowed {
            return Err(RepoHookError::UnexpectedMessageFile {
                actual: message_file.to_path_buf(),
                expected: expected_commit,
            });
        }
        let metadata = fs::symlink_metadata(message_file).map_err(|source| {
            RepoHookError::MessageFileMetadata {
                path: message_file.to_path_buf(),
                source,
            }
        })?;
        if metadata.file_type().is_symlink() {
            return Err(RepoHookError::SymlinkedMessageFile {
                path: message_file.to_path_buf(),
            });
        }
        if !metadata.is_file() {
            return Err(RepoHookError::MessageFileNotFile {
                path: message_file.to_path_buf(),
            });
        }
        if metadata.len() > HOOK_MAX_FILE_BYTES {
            return Err(RepoHookError::MessageFileStage {
                path: message_file.to_path_buf(),
                detail: format!(
                    "message file is {} bytes, exceeding the {HOOK_MAX_FILE_BYTES}-byte safety limit",
                    metadata.len()
                ),
            });
        }

        let staging_dir = tempfile::Builder::new()
            .prefix("libra-hook-msg-")
            .tempdir()
            .map_err(|source| RepoHookError::MessageFileStage {
                path: message_file.to_path_buf(),
                detail: source.to_string(),
            })?;
        let canonical_staging_dir = fs::canonicalize(staging_dir.path())
            .unwrap_or_else(|_| staging_dir.path().to_path_buf());
        let file_name =
            message_file
                .file_name()
                .ok_or_else(|| RepoHookError::MessageFileStage {
                    path: message_file.to_path_buf(),
                    detail: "message file path has no filename".to_string(),
                })?;
        let staged_path = canonical_staging_dir.join(file_name);
        let staged_path_str = staged_path
            .to_str()
            .ok_or_else(|| RepoHookError::MessageFileStage {
                path: staged_path.clone(),
                detail: "staged message path is not valid UTF-8".to_string(),
            })?
            .to_string();

        let original_bytes = read_bounded_regular_file(message_file)?;
        fs::write(&staged_path, &original_bytes).map_err(|source| {
            RepoHookError::MessageFileStage {
                path: staged_path.clone(),
                detail: source.to_string(),
            }
        })?;

        if let Some(orig_str) = message_file.to_str() {
            for arg in &mut staged_args {
                if arg == orig_str {
                    *arg = staged_path_str.clone();
                }
            }
        }
        writable_roots.push(canonical_staging_dir);
        staged_message = Some((message_file.to_path_buf(), staged_path, staging_dir));
    }

    let mut env = inherited_hook_environment();
    env.insert("LIBRA_HOOK_NAME".to_string(), hook.as_str().to_string());
    env.insert(
        "LIBRA_DIR".to_string(),
        worktree_gitdir.to_string_lossy().into_owned(),
    );
    env.insert(
        "GIT_DIR".to_string(),
        worktree_gitdir.to_string_lossy().into_owned(),
    );
    env.insert(
        "LIBRA_COMMON_DIR".to_string(),
        util::storage_path().to_string_lossy().into_owned(),
    );
    env.insert(
        "LIBRA_HOOK_SOURCE".to_string(),
        hook_path.to_string_lossy().into_owned(),
    );
    env.insert(
        "LIBRA_WORK_TREE".to_string(),
        repo_root.to_string_lossy().into_owned(),
    );
    env.insert(
        "GIT_WORK_TREE".to_string(),
        repo_root.to_string_lossy().into_owned(),
    );
    for (key, value) in extra_env {
        env.insert((*key).to_string(), (*value).to_string());
    }

    #[cfg(target_os = "windows")]
    let (program, command_args) = {
        let command =
            windows_hook_command(Path::new(hook_program), &staged_args).map_err(|detail| {
                RepoHookError::Sandbox {
                    path: hook_path.clone(),
                    detail,
                }
            })?;
        (command.program, command.args)
    };
    #[cfg(not(target_os = "windows"))]
    let (program, command_args) = (hook_program.to_string(), staged_args);

    let spec = CommandSpec {
        program,
        args: command_args,
        cwd: repo_root.clone(),
        env,
        clear_env: true,
        stdin: stdin.map(ToOwned::to_owned),
        timeout_ms: Some(HOOK_TIMEOUT_MS),
        sandbox_permissions: SandboxPermissions::UseDefault,
        justification: None,
    };
    let sandbox = ToolSandboxContext {
        policy: SandboxPolicy::WorkspaceWrite {
            writable_roots,
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            // Hooks are repo-content-controlled code: metadata stays read-only.
            allow_metadata_writes: false,
        },
        permissions: SandboxPermissions::UseDefault,
    };
    let runtime = SandboxRuntimeConfig {
        enforcement: SandboxEnforcement::Required,
        use_linux_sandbox_bwrap: true,
        ..Default::default()
    };
    let output = run_command_spec(
        spec,
        HOOK_MAX_OUTPUT_BYTES,
        Some(sandbox),
        Some(&runtime),
        None,
        None,
    )
    .await
    .map_err(|detail| RepoHookError::Sandbox {
        path: hook_path.clone(),
        detail,
    })?;

    if let Some((orig_path, staged_path, _staging_dir)) = staged_message
        && !output.timed_out
        && output.exit_code == 0
    {
        let updated_bytes = read_bounded_regular_file(&staged_path)?;
        crate::utils::atomic_write::write_atomic(&orig_path, &updated_bytes, false).map_err(
            |error| RepoHookError::MessageFileStage {
                path: orig_path.clone(),
                detail: error.to_string(),
            },
        )?;
        crate::utils::shared_perm::reset_metadata_file_perm(&orig_path).map_err(|error| {
            RepoHookError::MessageFileStage {
                path: orig_path.clone(),
                detail: error.to_string(),
            }
        })?;
    }

    Ok(Some(RepoHookOutput {
        path: hook_path,
        exit_code: output.exit_code,
        stdout: output.stdout,
        stderr: output.stderr,
        timed_out: output.timed_out,
    }))
}

fn read_bounded_regular_file(path: &Path) -> Result<Vec<u8>, RepoHookError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|source| RepoHookError::MessageFileMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    if metadata.file_type().is_symlink() {
        return Err(RepoHookError::SymlinkedMessageFile {
            path: path.to_path_buf(),
        });
    }
    if !metadata.is_file() {
        return Err(RepoHookError::MessageFileNotFile {
            path: path.to_path_buf(),
        });
    }
    if metadata.len() > HOOK_MAX_FILE_BYTES {
        return Err(RepoHookError::MessageFileStage {
            path: path.to_path_buf(),
            detail: format!(
                "message file is {} bytes, exceeding the {HOOK_MAX_FILE_BYTES}-byte safety limit",
                metadata.len()
            ),
        });
    }
    let file = open_hook_without_following_symlinks(path).map_err(|source| {
        RepoHookError::MessageFileMetadata {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let mut bytes = Vec::new();
    Read::take(file, HOOK_MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| RepoHookError::MessageFileMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > HOOK_MAX_FILE_BYTES {
        return Err(RepoHookError::MessageFileStage {
            path: path.to_path_buf(),
            detail: format!(
                "message file exceeded the {HOOK_MAX_FILE_BYTES}-byte safety limit while reading"
            ),
        });
    }
    Ok(bytes)
}

/// Repository content controls hook code, so never pass through arbitrary
/// caller variables such as API tokens or cloud credentials. Keep only the
/// small process/locale surface needed to locate system tools, initialize
/// Windows WinSock/TLS and PowerShell/cmd, and render text; command-private
/// temp variables are then overlaid by the sandbox runner.
fn inherited_hook_environment() -> HashMap<String, String> {
    const ALLOWED: &[&str] = &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TERM",
        "TZ",
    ];
    #[cfg(target_os = "windows")]
    const WINDOWS_ALLOWED: &[&str] = &[
        "SYSTEMROOT",
        "WINDIR",
        "SYSTEMDRIVE",
        "COMSPEC",
        "PATHEXT",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "NUMBER_OF_PROCESSORS",
    ];
    #[cfg(not(target_os = "windows"))]
    const WINDOWS_ALLOWED: &[&str] = &[];

    ALLOWED
        .iter()
        .chain(WINDOWS_ALLOWED.iter())
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| ((*key).to_string(), value))
        })
        .collect()
}

fn repo_hooks_disabled() -> bool {
    std::env::var(LIBRA_NO_HOOKS_ENV)
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
}

/// Replay captured hook output only on the human surface. JSON and machine
/// output remain single-envelope streams.
pub fn replay_repo_hook_output(
    hook_output: &RepoHookOutput,
    output: &OutputConfig,
) -> Result<(), String> {
    if output.is_json() || output.quiet {
        return Ok(());
    }
    if let Err(error) = std::io::stdout().write_all(hook_output.stdout.as_bytes())
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(format!(
            "failed to write output from hook '{}': {error}",
            hook_output.path.display()
        ));
    }
    if let Err(error) = std::io::stderr().write_all(hook_output.stderr.as_bytes())
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(format!(
            "failed to write diagnostics from hook '{}': {error}",
            hook_output.path.display()
        ));
    }
    Ok(())
}

/// Run a post-operation hook. Post hooks observe an already-completed state
/// transition, so launch errors, timeouts, and non-zero exits are warnings and
/// never claim the mutation was rolled back.
pub async fn run_advisory_repo_hook(
    hook: RepoHook,
    args: &[String],
    stdin: Option<&[u8]>,
    output: &OutputConfig,
) -> AdvisoryOutcome {
    match run_repo_hook_with_io(hook, args, stdin, None).await {
        Ok(Some(hook_output)) => {
            if let Err(detail) = replay_repo_hook_output(&hook_output, output) {
                warn_advisory_hook(output, hook, &detail);
            }
            if hook_output.timed_out {
                warn_advisory_hook(
                    output,
                    hook,
                    &format!(
                        "hook '{}' exceeded the 15 minute timeout",
                        hook_output.path.display()
                    ),
                );
                AdvisoryOutcome::Failed
            } else if hook_output.exit_code != 0 {
                warn_advisory_hook(
                    output,
                    hook,
                    &format!(
                        "hook '{}' exited with code {}",
                        hook_output.path.display(),
                        hook_output.exit_code
                    ),
                );
                AdvisoryOutcome::Failed
            } else {
                AdvisoryOutcome::Ran
            }
        }
        Ok(None) => AdvisoryOutcome::NotRun,
        Err(RepoHookError::RefusedByPolicy { hook: refused }) => {
            tracing::warn!(
                hook = refused.as_str(),
                "advisory repository hook skipped by active hook policy"
            );
            AdvisoryOutcome::RefusedByPolicy
        }
        Err(error) => {
            warn_advisory_hook(output, hook, &error.to_string());
            AdvisoryOutcome::Failed
        }
    }
}

fn warn_advisory_hook(output: &OutputConfig, hook: RepoHook, detail: &str) {
    crate::utils::output::record_warning();
    tracing::warn!(hook = hook.as_str(), "repository hook warning: {detail}");
    if !output.is_json() && !output.quiet {
        eprintln!("warning: {} hook: {detail}", hook.as_str());
    }
}

fn copy_hook_for_execution(
    hook_path: &Path,
    destination_dir: &Path,
) -> Result<PathBuf, RepoHookError> {
    let source = open_hook_without_following_symlinks(hook_path).map_err(|source| {
        RepoHookError::HookCopy {
            path: hook_path.to_path_buf(),
            source,
        }
    })?;
    let metadata = source
        .metadata()
        .map_err(|source| RepoHookError::HookCopy {
            path: hook_path.to_path_buf(),
            source,
        })?;
    if !metadata.is_file() {
        return Err(RepoHookError::HookNotFile {
            path: hook_path.to_path_buf(),
        });
    }
    if metadata.len() > HOOK_MAX_FILE_BYTES {
        return Err(RepoHookError::HookTooLarge {
            path: hook_path.to_path_buf(),
            size: metadata.len(),
            limit: HOOK_MAX_FILE_BYTES,
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(RepoHookError::HookNotExecutable {
                path: hook_path.to_path_buf(),
            });
        }
    }

    let file_name = hook_path
        .file_name()
        .ok_or_else(|| RepoHookError::NonUtf8HookPath {
            path: hook_path.to_path_buf(),
        })?;
    let destination = destination_dir.join(file_name);
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)
        .map_err(|source| RepoHookError::HookCopy {
            path: hook_path.to_path_buf(),
            source,
        })?;
    let mut limited_source = Read::take(source, HOOK_MAX_FILE_BYTES + 1);
    let copied =
        io::copy(&mut limited_source, &mut output).map_err(|source| RepoHookError::HookCopy {
            path: hook_path.to_path_buf(),
            source,
        })?;
    if copied > HOOK_MAX_FILE_BYTES {
        return Err(RepoHookError::HookTooLarge {
            path: hook_path.to_path_buf(),
            size: copied,
            limit: HOOK_MAX_FILE_BYTES,
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o500)).map_err(|source| {
            RepoHookError::HookCopy {
                path: hook_path.to_path_buf(),
                source,
            }
        })?;
    }
    Ok(destination)
}

fn is_shipped_noop_pre_commit_source(path: &Path) -> Result<bool, RepoHookError> {
    let mut file = open_hook_without_following_symlinks(path).map_err(|source| {
        RepoHookError::HookMetadata {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let metadata = file
        .metadata()
        .map_err(|source| RepoHookError::HookMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    if !metadata.is_file() {
        return Err(RepoHookError::HookNotFile {
            path: path.to_path_buf(),
        });
    }
    let sh_template = include_bytes!("../../template/pre-commit.sh");
    let ps1_template = include_bytes!("../../template/pre-commit.ps1");
    let max_len = sh_template.len().max(ps1_template.len()) as u64;
    if metadata.len() != sh_template.len() as u64 && metadata.len() != ps1_template.len() as u64 {
        return Ok(false);
    }
    let mut contents = Vec::new();
    Read::take(&mut file, max_len + 1)
        .read_to_end(&mut contents)
        .map_err(|source| RepoHookError::HookMetadata {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(contents == sh_template || contents == ps1_template)
}

fn is_shipped_noop_pre_commit(path: &Path) -> Result<bool, RepoHookError> {
    let size = fs::metadata(path)
        .map_err(|source| RepoHookError::HookCopy {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if size != include_bytes!("../../template/pre-commit.sh").len() as u64
        && size != include_bytes!("../../template/pre-commit.ps1").len() as u64
    {
        return Ok(false);
    }
    let contents = fs::read(path).map_err(|source| RepoHookError::HookCopy {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(contents == include_bytes!("../../template/pre-commit.sh")
        || contents == include_bytes!("../../template/pre-commit.ps1"))
}

#[cfg(unix)]
fn open_hook_without_following_symlinks(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_hook_without_following_symlinks(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

fn resolve_hook_path(
    hooks_dir: &std::path::Path,
    hook: RepoHook,
) -> Result<Option<PathBuf>, RepoHookError> {
    let mut candidates = vec![hooks_dir.join(hook.as_str())];
    #[cfg(unix)]
    candidates.push(hooks_dir.join(format!("{}.sh", hook.as_str())));
    #[cfg(target_os = "windows")]
    for suffix in ["ps1", "exe", "cmd", "bat"] {
        candidates.push(hooks_dir.join(format!("{}.{suffix}", hook.as_str())));
    }

    for candidate in candidates {
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(RepoHookError::HookMetadata {
                    path: candidate,
                    source,
                });
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(RepoHookError::SymlinkedHook { path: candidate });
        }
        if !metadata.is_file() {
            return Err(RepoHookError::HookNotFile { path: candidate });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err(RepoHookError::HookNotExecutable { path: candidate });
            }
        }
        return Ok(Some(candidate));
    }
    Ok(None)
}

/// Windows hook invocation plan. `args` may end with a `cmd.exe /C` payload
/// that callers must append raw rather than via MSVCRT argument quoting.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsHookCommand {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

#[cfg(target_os = "windows")]
impl WindowsHookCommand {
    /// Apply this plan to a `std::process::Command`, using `raw_arg` for a
    /// `cmd.exe /C` payload so inner quotes survive cmd's own parser.
    pub(crate) fn configure_std_command(&self, command: &mut std::process::Command) {
        use std::os::windows::process::CommandExt as _;

        if let Some(index) = windows_cmd_payload_arg_index(&self.program, &self.args) {
            command.args(&self.args[..index]);
            command.raw_arg(format!("\"{}\"", self.args[index]));
        } else {
            command.args(&self.args);
        }
    }
}

/// Build the Windows command used to execute a repository hook copy.
///
/// Supported forms are PowerShell scripts (`.ps1`), batch files (`.cmd` /
/// `.bat`), native binaries (`.exe`), and scripts with a `#!` shebang. Verbatim
/// `\\?\` path prefixes are removed before paths are handed to Windows shells.
#[cfg(target_os = "windows")]
pub(crate) fn windows_hook_command(
    hook_path: &Path,
    extra_args: &[String],
) -> Result<WindowsHookCommand, String> {
    windows_hook_command_with_resolver(hook_path, extra_args, resolve_windows_interpreter)
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_hook_command_with_resolver<R>(
    hook_path: &Path,
    extra_args: &[String],
    resolve_interpreter: R,
) -> Result<WindowsHookCommand, String>
where
    R: Fn(&str) -> Option<PathBuf>,
{
    let normalized_hook = strip_windows_verbatim_prefix_path(hook_path);
    let hook_program = normalized_hook
        .to_str()
        .ok_or_else(|| {
            format!(
                "hook path '{}' is not valid UTF-8",
                normalized_hook.display()
            )
        })?
        .to_string();
    let normalized_args: Vec<String> = extra_args
        .iter()
        .map(|arg| normalize_windows_dispatch_arg(arg))
        .collect();
    let extension = normalized_hook
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());

    match extension.as_deref() {
        Some("ps1") => {
            // Repository hooks are user-authorized local code. Bypass keeps
            // Windows' default Restricted policy from blocking Libra's own
            // installed pre-commit.ps1 hook.
            let mut args = vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                hook_program,
            ];
            args.extend(normalized_args);
            Ok(WindowsHookCommand {
                program: windows_powershell_program(),
                args,
            })
        }
        Some("cmd" | "bat") => {
            let batch_command = build_windows_cmd_batch_command(&hook_program, &normalized_args)?;
            Ok(WindowsHookCommand {
                program: windows_cmd_program(),
                args: vec![
                    "/V:OFF".to_string(),
                    "/S".to_string(),
                    "/C".to_string(),
                    batch_command,
                ],
            })
        }
        Some("exe") => Ok(WindowsHookCommand {
            program: hook_program,
            args: normalized_args,
        }),
        _ => {
            if let Some(shebang) = read_windows_shebang(&normalized_hook) {
                let interpreter = resolve_interpreter(&shebang.interpreter).ok_or_else(|| {
                    format!(
                        "Windows hook '{}' requires shebang interpreter '{}', which was not found on PATH or in Git for Windows",
                        normalized_hook.display(),
                        shebang.interpreter
                    )
                })?;
                let mut args = shebang.args;
                let hook_program = if is_posix_shell_interpreter(&shebang.interpreter) {
                    hook_program.replace('\\', "/")
                } else {
                    hook_program
                };
                args.push(hook_program);
                args.extend(normalized_args);
                return Ok(WindowsHookCommand {
                    program: interpreter.to_string_lossy().into_owned(),
                    args,
                });
            }
            Ok(WindowsHookCommand {
                program: hook_program,
                args: normalized_args,
            })
        }
    }
}

#[cfg(target_os = "windows")]
fn is_posix_shell_interpreter(interpreter: &str) -> bool {
    let lower = interpreter.to_ascii_lowercase();
    matches!(
        lower.strip_suffix(".exe").unwrap_or(lower.as_str()),
        "sh" | "bash" | "dash" | "zsh" | "ash" | "ksh"
    )
}

#[cfg(target_os = "windows")]
fn strip_windows_verbatim_prefix_path(path: &Path) -> PathBuf {
    let rendered = path.to_string_lossy();
    if let Some(rest) = rendered.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = rendered.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(target_os = "windows")]
fn normalize_windows_dispatch_arg(arg: &str) -> String {
    if let Some(rest) = arg.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = arg.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        arg.to_string()
    }
}

#[cfg(target_os = "windows")]
fn windows_system_root() -> Option<PathBuf> {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "windows")]
fn windows_powershell_program() -> String {
    if let Some(root) = windows_system_root() {
        let candidate = root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "powershell.exe".to_string()
}

#[cfg(target_os = "windows")]
fn windows_cmd_program() -> String {
    if let Some(comspec) = std::env::var_os("COMSPEC").filter(|value| !value.is_empty()) {
        return PathBuf::from(comspec).to_string_lossy().into_owned();
    }
    if let Some(root) = windows_system_root() {
        let candidate = root.join("System32").join("cmd.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "cmd.exe".to_string()
}

#[cfg(target_os = "windows")]
fn build_windows_cmd_batch_command(
    hook_program: &str,
    extra_args: &[String],
) -> Result<String, String> {
    let mut parts = Vec::with_capacity(1 + extra_args.len());
    parts.push(quote_windows_cmd_token(hook_program)?);
    for arg in extra_args {
        parts.push(quote_windows_cmd_token(arg)?);
    }
    Ok(parts.join(" "))
}

#[cfg(target_os = "windows")]
fn quote_windows_cmd_token(value: &str) -> Result<String, String> {
    crate::internal::config::escape_windows_cmd_arg(value)
        .map_err(|error| format!("failed to quote Windows hook argument: {error}"))
}

#[cfg(target_os = "windows")]
fn windows_cmd_payload_arg_index(program: &str, args: &[String]) -> Option<usize> {
    let is_cmd = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
        });
    if !is_cmd {
        return None;
    }
    args.iter()
        .enumerate()
        .find_map(|(index, arg)| {
            (arg.eq_ignore_ascii_case("/C") || arg.eq_ignore_ascii_case("/K")).then_some(index + 1)
        })
        .filter(|index| *index < args.len())
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsShebang {
    pub(crate) interpreter: String,
    pub(crate) args: Vec<String>,
}

#[cfg(target_os = "windows")]
fn read_windows_shebang(path: &Path) -> Option<WindowsShebang> {
    let mut file = File::open(path).ok()?;
    let mut buffer = [0u8; 512];
    let read = file.read(&mut buffer).ok()?;
    parse_windows_shebang(&buffer[..read])
}

/// Parse the first line of a script into its interpreter basename and optional
/// interpreter arguments. Supports direct shebangs (`#!/bin/sh`) and
/// `/usr/bin/env` forms, including `env -S` and leading `NAME=VALUE` entries.
#[cfg(target_os = "windows")]
pub(crate) fn parse_windows_shebang(bytes: &[u8]) -> Option<WindowsShebang> {
    let first_line = bytes.split(|byte| *byte == b'\n').next()?;
    let first_line = first_line.strip_suffix(b"\r").unwrap_or(first_line);
    let interpreter_line = first_line.strip_prefix(b"#!")?;
    let text = String::from_utf8_lossy(interpreter_line);
    let mut tokens = text.split_whitespace();
    let interpreter_path = tokens.next()?;
    let mut args: Vec<String> = tokens.map(str::to_string).collect();
    let mut interpreter = Path::new(interpreter_path)
        .file_name()?
        .to_string_lossy()
        .into_owned();

    if interpreter.eq_ignore_ascii_case("env") {
        let mut env_tokens = args.into_iter();
        let mut target = None;
        let mut target_args = Vec::new();
        while let Some(token) = env_tokens.next() {
            if token == "-S" || token == "--" || token.starts_with('-') || token.contains('=') {
                continue;
            }
            target = Some(token);
            break;
        }
        let target = target?;
        target_args.extend(env_tokens);
        interpreter = Path::new(&target)
            .file_name()?
            .to_string_lossy()
            .into_owned();
        args = target_args;
    }

    Some(WindowsShebang { interpreter, args })
}

#[cfg(target_os = "windows")]
fn resolve_windows_interpreter(name: &str) -> Option<PathBuf> {
    let lower = name.to_ascii_lowercase();
    let aliases: &[&str] = match lower.as_str() {
        "sh" | "sh.exe" => &["sh.exe", "sh"],
        "bash" | "bash.exe" => &["bash.exe", "bash"],
        "python3" | "python3.exe" => &["python.exe", "python3.exe", "python", "python3"],
        "python" | "python.exe" => &["python.exe", "python3.exe", "python", "python3"],
        _ => &[],
    };

    if matches!(lower.as_str(), "sh" | "sh.exe")
        && let Some(git_sh) = find_git_for_windows_script_host("sh.exe")
    {
        return Some(git_sh);
    }
    if matches!(lower.as_str(), "bash" | "bash.exe")
        && let Some(git_bash) = find_git_for_windows_script_host("bash.exe")
    {
        return Some(git_bash);
    }

    if !aliases.is_empty() {
        for alias in aliases {
            if let Some(found) = find_windows_program_on_path(alias) {
                return Some(found);
            }
        }
        return None;
    }

    find_windows_program_on_path(name)
}

#[cfg(target_os = "windows")]
fn find_windows_program_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let path_ext = std::env::var_os("PATHEXT")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let extensions: Vec<String> = path_ext
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_string)
        .collect();

    for directory in std::env::split_paths(&path_var) {
        let direct = directory.join(program);
        if direct.is_file() {
            return Some(direct);
        }
        if Path::new(program).extension().is_none() {
            for extension in &extensions {
                let candidate = directory.join(format!("{program}{extension}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn find_git_for_windows_script_host(executable_name: &str) -> Option<PathBuf> {
    let mut roots = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(root) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
            roots.push(PathBuf::from(root).join("Git"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(local).join("Programs").join("Git"));
    }
    if let Some(git) =
        find_windows_program_on_path("git.exe").or_else(|| find_windows_program_on_path("git"))
    {
        if let Some(cmd_dir) = git.parent()
            && cmd_dir
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("cmd"))
            && let Some(root) = cmd_dir.parent()
        {
            roots.push(root.to_path_buf());
        }
    }
    roots.push(PathBuf::from(r"C:\Program Files\Git"));
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Git"));

    for root in roots {
        for relative in ["bin", "usr/bin"] {
            let candidate = root.join(relative).join(executable_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_names_are_git_shaped_and_stable() {
        assert_eq!(RepoHook::PreCommit.as_str(), "pre-commit");
        assert_eq!(RepoHook::PrepareCommitMsg.as_str(), "prepare-commit-msg");
        assert_eq!(RepoHook::CommitMsg.as_str(), "commit-msg");
        assert_eq!(RepoHook::PostCommit.as_str(), "post-commit");
        assert_eq!(RepoHook::PostCheckout.as_str(), "post-checkout");
        assert_eq!(RepoHook::PreRebase.as_str(), "pre-rebase");
        assert_eq!(RepoHook::PreMergeCommit.as_str(), "pre-merge-commit");
        assert_eq!(RepoHook::PostMerge.as_str(), "post-merge");
        assert_eq!(RepoHook::PostRewrite.as_str(), "post-rewrite");
    }

    #[test]
    fn shipped_noop_pre_commit_templates_are_recognized_exactly() {
        let directory = tempfile::tempdir().expect("create hook fixture directory");
        let hook = directory.path().join("pre-commit");

        fs::write(&hook, include_bytes!("../../template/pre-commit.sh"))
            .expect("write shipped shell template");
        assert!(is_shipped_noop_pre_commit(&hook).expect("inspect shipped shell template"));

        fs::write(&hook, b"#!/bin/sh\nexit 0\n# customized\n").expect("write customized hook");
        assert!(
            !is_shipped_noop_pre_commit(&hook).expect("inspect customized hook"),
            "only the exact inert template may bypass sandbox execution"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oversized_hook_is_rejected_before_copying() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("create oversized hook fixture directory");
        let hook = directory.path().join("pre-commit");
        let file = File::create(&hook).expect("create sparse oversized hook");
        file.set_len(HOOK_MAX_FILE_BYTES + 1)
            .expect("size sparse oversized hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))
            .expect("make oversized hook executable");
        let destination = directory.path().join("execution");
        fs::create_dir(&destination).expect("create execution directory");

        let error = copy_hook_for_execution(&hook, &destination)
            .expect_err("oversized hooks must fail before copying");
        assert!(matches!(error, RepoHookError::HookTooLarge { .. }));
        assert!(
            fs::read_dir(&destination)
                .expect("inspect execution directory")
                .next()
                .is_none(),
            "rejected hook must not leave a partial private copy"
        );
    }
}
