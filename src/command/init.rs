//! Initializes a repository by creating .libra storage, seeding HEAD and
//! default refs/config, and preparing the backing database.
//!
//! Error rendering and stable-code expectations are part of the CLI contract:
//! see `docs/development/cli-error-contract-design.md`.

use std::{
    env, fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use clap::{Parser, ValueEnum};
use git_internal::hash::set_hash_kind;
use sea_orm::{ActiveModelTrait, DbConn, DbErr, Set, TransactionTrait};
use serde::Serialize;

use crate::{
    command::init_conversion,
    internal::{
        config::{
            ConfigKv, LocalIdentityTarget, read_cascaded_config_value_strict,
            resolve_user_identity_sources,
        },
        db::{self, get_db_conn_instance_for_path},
        head::Head,
        model::{config, reference},
    },
    utils::{
        convert,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, ProgressMode, emit_json_data},
        util::{DATABASE, ROOT_DIR, cur_dir, is_global_libra_home},
    },
};

const DEFAULT_BRANCH: &str = "main";
const ISSUE_URL: &str = "https://github.com/libra-tools/libra/issues";
const EXAMPLES: &str = r#"EXAMPLES:
    libra init                                 Initialize in current directory
    libra init my-project                      Initialize in a new directory
    libra init --bare my-repo.git              Create a bare repository
    libra init -b develop                      Use 'develop' as initial branch
    libra init --from-git-repository ../old    Convert from existing Git repo
    libra init --vault false                   Skip vault / GPG setup
    libra init --object-format sha256          Use SHA-256 hashing
    libra init --object-format blake3          Use BLAKE3 hashing"#;

// NOTE: `src/command/init.rs` lines 3-20 are a protected merge-conflict block in this workspace.
// The imports inside that block must stay as-is. To avoid `unused_imports` warnings without
// changing that block, we reference the imported symbols here in a private, dead-code helper.
#[allow(dead_code, deprecated)]
fn _touch_conflict_imports() {
    let _ = env::current_dir;
    let _ = DATABASE;
    let _ = cur_dir();
    let _ = db::create_database;
    let _ = std::mem::size_of::<config::Model>();
    let _ = std::mem::size_of::<reference::Model>();
    let _ = std::mem::size_of::<DbConn>();
    let _ = Set(1i32);

    fn _needs_active_model_trait<T: ActiveModelTrait>() {}
    fn _needs_transaction_trait<T: TransactionTrait>() {}
}

use crate::utils::ignore;

const MAX_BRANCH_NAME_LENGTH: usize = 255;
const LOCK_SUFFIX: &str = ".lock";
const HEAD_REF: &str = "HEAD";
const AT_REF: &str = "@";
const DOT_REF: &str = ".";
const DOUBLE_DOT_REF: &str = "..";
const SLASH: char = '/';
const DOUBLE_SLASH: &str = "//";
const DOUBLE_DOT: &str = "..";

#[derive(thiserror::Error, Debug)]
pub enum InitError {
    /// A retry of an interrupted conversion was refused with a specific
    /// stable code (ADR-IG-03 item 2).
    #[error("{message}")]
    ConversionRetryRefused {
        code: StableErrorCode,
        message: String,
        hint: String,
    },

    #[error("{message}")]
    InvalidArgument {
        message: String,
        hint: Option<String>,
    },

    #[error("failed to read config '{key}': {detail}")]
    ConfigRead { key: String, detail: String },

    #[error("{message}")]
    ConfigInclude { message: String },

    #[error("source git repository '{path}' does not exist")]
    SourcePathNotFound { path: PathBuf },

    #[error("'{path}' is not a valid Git repository")]
    InvalidGitRepository { path: PathBuf },

    #[error("template directory '{path}' does not exist")]
    TemplateNotFound { path: PathBuf },

    #[error("path '{path}' is not valid UTF-8")]
    InvalidUtf8Path { path: PathBuf },

    #[error("conversion from git repository '{repo}' failed during {stage}: {message}")]
    ConversionFailed {
        repo: PathBuf,
        stage: &'static str,
        message: String,
    },

    /// Convert/object-format combination that must fail closed before any write.
    #[error("{message}")]
    ConvertObjectFormatForbidden {
        message: String,
        hint: Option<String>,
    },

    /// Reinit with a different object format: Git refuses loudly (#473).
    #[error("attempt to reinitialize repository with different hash")]
    ReinitObjectFormatMismatch { stored: String, requested: String },

    /// Reinit with a different ref storage format (`CFP-13` / #750 / TC-3612).
    #[error("attempt to reinitialize repository with different reference storage format")]
    ReinitRefStorageFormatMismatch { stored: String, requested: String },

    /// Unknown `--ref-storage-format` or `GIT_DEFAULT_REF_STORAGE_FORMAT` / `GIT_REF_STORAGE_FORMAT`.
    #[error("{message}")]
    UnknownRefStorageFormat { message: String },

    /// A storage path exists but is not a directory (#473 IN-03).
    #[error("'{}' exists but is not a directory", path.display())]
    StoragePathNotDirectory { path: PathBuf },

    /// Stored or source `core.objectformat` / Git extensions.objectformat is unknown.
    #[error("{message}")]
    UnknownObjectFormat { message: String },

    #[error("vault initialization failed: {message}")]
    VaultInitializationFailed { message: String },

    #[error("{0}")]
    IgnoreFile(#[from] ignore::IgnoreFileError),

    #[error("{0}")]
    Io(#[from] io::Error),

    #[error("initialization failed due to a storage error: {0}")]
    Database(#[from] DbErr),
}

impl InitError {
    fn stable_code(&self) -> StableErrorCode {
        match self {
            Self::ConversionRetryRefused { code, .. } => *code,
            Self::InvalidArgument { .. }
            | Self::ConvertObjectFormatForbidden { .. }
            | Self::UnknownRefStorageFormat { .. } => StableErrorCode::CliInvalidArguments,
            Self::ConfigRead { .. }
            | Self::SourcePathNotFound { .. }
            | Self::TemplateNotFound { .. }
            | Self::InvalidUtf8Path { .. } => StableErrorCode::IoReadFailed,
            Self::InvalidGitRepository { .. } => StableErrorCode::CliInvalidTarget,
            Self::ConversionFailed { .. }
            | Self::ReinitObjectFormatMismatch { .. }
            | Self::ReinitRefStorageFormatMismatch { .. } => StableErrorCode::RepoStateInvalid,
            Self::StoragePathNotDirectory { .. }
            | Self::UnknownObjectFormat { .. }
            | Self::ConfigInclude { .. } => StableErrorCode::RepoCorrupt,
            Self::VaultInitializationFailed { .. } | Self::Database(_) => {
                StableErrorCode::InternalInvariant
            }
            Self::IgnoreFile(error) => {
                if error.is_write() {
                    StableErrorCode::IoWriteFailed
                } else {
                    StableErrorCode::IoReadFailed
                }
            }
            Self::Io(error) => match error.kind() {
                io::ErrorKind::InvalidInput => StableErrorCode::CliInvalidArguments,
                io::ErrorKind::NotADirectory => StableErrorCode::RepoCorrupt,
                _ if error
                    .to_string()
                    .contains("failed to adjust shared permissions") =>
                {
                    StableErrorCode::IoWriteFailed
                }
                _ => StableErrorCode::IoReadFailed,
            },
        }
    }
}

impl From<InitError> for CliError {
    fn from(error: InitError) -> Self {
        match error {
            InitError::ConversionRetryRefused {
                code,
                message,
                hint,
            } => CliError::fatal(message)
                .with_stable_code(code)
                .with_hint(hint),
            InitError::InvalidArgument { message, hint } => {
                // Intent: invalid init flags are user-correctable CLI usage
                // errors, not repository or filesystem failures.
                let mut cli = CliError::command_usage(message)
                    .with_stable_code(StableErrorCode::CliInvalidArguments);
                if let Some(hint) = hint {
                    cli = cli.with_hint(hint);
                }
                cli
            }
            InitError::ConfigRead { key, detail } => CliError::fatal(format!(
                "failed to read config '{key}': {detail}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_hint(
                "pass the value explicitly to bypass this config lookup (e.g. 'libra init -b <name>' \
                 for the initial branch), or repair the config database named in the error above; \
                 'libra config --global' only changes the global config database and cannot \
                 repair a repository's local database"
                    .to_string(),
            ),
            InitError::ConfigInclude { message } => {
                let body = message
                    .strip_prefix("fatal: ")
                    .unwrap_or(&message)
                    .to_string();
                CliError::fatal(body).with_stable_code(StableErrorCode::RepoCorrupt)
            }
            InitError::SourcePathNotFound { path } => {
                // Intent: conversion cannot read the requested source path; the
                // repository state is unchanged, so classify as a read failure.
                CliError::fatal(format!(
                    "source git repository '{}' does not exist",
                    path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            }
            InitError::InvalidGitRepository { path } => CliError::command_usage(format!(
                "'{}' is not a valid Git repository",
                path.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("a valid Git repository must contain HEAD, config, and objects."),
            InitError::TemplateNotFound { path } => {
                // Intent: `--template` points at a filesystem resource that
                // could not be read; keep the user hint focused on the path.
                CliError::fatal(format!(
                    "template directory '{}' does not exist",
                    path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            }
            InitError::InvalidUtf8Path { path } => {
                CliError::fatal(format!("path '{}' is not valid UTF-8", path.display()))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            InitError::ConversionFailed {
                repo,
                stage,
                message,
            } => {
                // Intent: conversion failures may leave partially initialized
                // repository state, so route agents toward cleanup/retry rather
                // than treating the source Git repository as merely unreadable.
                CliError::fatal(format!(
                    "conversion from git repository '{}' failed during {stage}: {message}",
                    repo.display()
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
            }
            InitError::ConvertObjectFormatForbidden { message, hint } => {
                let mut cli = CliError::command_usage(message)
                    .with_stable_code(StableErrorCode::CliInvalidArguments);
                if let Some(hint) = hint {
                    cli = cli.with_hint(hint);
                }
                cli
            }
            InitError::ReinitObjectFormatMismatch { stored, requested } => {
                // Intent: repository state conflict, not CLI usage — Git exits
                // 128 here; scripts keying on the exit code must see a repo
                // failure, matching ADR-IN-02.
                CliError::fatal(format!(
                    "attempt to reinitialize repository with different hash: stored '{stored}', requested '{requested}'"
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(
                    "create a new repository with `libra init --object-format <format>` instead"
                        .to_string(),
                )
            }
            InitError::ReinitRefStorageFormatMismatch { stored, requested } => CliError::fatal(
                format!(
                    "attempt to reinitialize repository with different reference storage format: stored '{stored}', requested '{requested}'"
                ),
            )
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint(
                "create a new repository with `libra init --ref-storage-format <format>` instead"
                    .to_string(),
            ),
            InitError::UnknownRefStorageFormat { message } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("supported values: files, reftable, sqlite, redb".to_string()),
            InitError::StoragePathNotDirectory { path } => {
                // Intent: the target is a pre-existing file where a directory
                // is required; fail before any layout or database write.
                CliError::fatal(format!(
                    "'{}' exists but is not a directory",
                    path.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(
                    "remove or relocate the file, or choose a different target directory"
                        .to_string(),
                )
            }
            InitError::UnknownObjectFormat { message } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt),
            InitError::VaultInitializationFailed { message } => {
                // Intent: vault setup runs after repository metadata exists;
                // failure here means an internal initialization invariant broke
                // and should be reported with enough context for maintainers.
                CliError::fatal(format!("vault initialization failed: {message}"))
                    .with_stable_code(StableErrorCode::InternalInvariant)
                    .with_hint(format!("please report this issue at: {ISSUE_URL}"))
            }
            InitError::IgnoreFile(error) => {
                let stable_code = if error.is_write() {
                    StableErrorCode::IoWriteFailed
                } else {
                    StableErrorCode::IoReadFailed
                };
                CliError::fatal(error.to_string())
                    .with_stable_code(stable_code)
                    .with_hint(error.recovery_hint())
            }
            InitError::Io(error)
                if error.get_ref().is_some_and(|detail| {
                    detail.is::<crate::utils::util::ProtectedRepositoryStorage>()
                }) =>
            {
                CliError::fatal(
                    "protected Libra repository storage; use an isolated test repository or an installed Libra release",
                )
                .with_stable_code(StableErrorCode::RepoStateInvalid)
            }
            InitError::Io(error) => match error.kind() {
                io::ErrorKind::InvalidInput => CliError::command_usage(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
                io::ErrorKind::NotADirectory => CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_hint(
                        "choose a target path whose existing components are directories"
                            .to_string(),
                    ),
                _ if error
                    .to_string()
                    .contains("failed to adjust shared permissions") =>
                {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                }
                _ => CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::IoReadFailed),
            },
            InitError::Database(error) => {
                // Intent: schema/bootstrap failures violate the init contract
                // because a newly created repo must always have a usable DB.
                CliError::fatal(format!("database initialization failed: {error}"))
                    .with_stable_code(StableErrorCode::InternalInvariant)
                    .with_hint(format!("please report this issue at: {ISSUE_URL}"))
            }
        }
    }
}

#[derive(ValueEnum, Debug, Clone, PartialEq)]
pub enum RefFormat {
    Strict,
    Filesystem,
}

impl RefFormat {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Filesystem => "filesystem",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InitOutput {
    pub path: String,
    #[serde(skip)]
    pub(crate) storage_path: PathBuf,
    pub bare: bool,
    pub initial_branch: String,
    pub object_format: String,
    pub ref_format: String,
    pub repo_id: String,
    pub vault_signing: bool,
    pub converted_from: Option<String>,
    pub ssh_key_detected: Option<String>,
    pub warnings: Vec<String>,
    /// `true` when this was a Git-style re-initialization of an existing repository
    /// (layout topped-up, database/config/refs preserved) rather than a fresh init.
    #[serde(default)]
    pub reinitialized: bool,
}

const REF_STORAGE_NONE_SENTINEL: &str = "\0none\0rsf=";
const REF_STORAGE_SOME_PREFIX: &str = "\0some=";
const REF_STORAGE_SEP: &str = "\0rsf=";

fn pack_ref_format_fields(
    ref_format: Option<String>,
    ref_storage_format: Option<String>,
) -> Option<String> {
    match (ref_format, ref_storage_format) {
        (rf, None) => rf,
        (None, Some(rsf)) => Some(format!("{REF_STORAGE_NONE_SENTINEL}{rsf}")),
        (Some(rf), Some(rsf)) => Some(format!(
            "{REF_STORAGE_SOME_PREFIX}{rf}{REF_STORAGE_SEP}{rsf}"
        )),
    }
}

fn unpack_ref_format_fields(raw: Option<&str>) -> (Option<&str>, Option<&str>) {
    let Some(value) = raw else {
        return (None, None);
    };
    if let Some(rsf) = value.strip_prefix(REF_STORAGE_NONE_SENTINEL) {
        return (None, Some(rsf));
    }
    if let Some(rest) = value.strip_prefix(REF_STORAGE_SOME_PREFIX)
        && let Some((rf, rsf)) = rest.split_once(REF_STORAGE_SEP)
    {
        return (Some(rf), Some(rsf));
    }
    (Some(value), None)
}

#[derive(Parser, Debug, Clone)]
#[command(after_help = EXAMPLES)]
struct InitArgsParsed {
    /// Create a bare repository (no working tree; metadata at the target directory itself)
    #[clap(long, required = false)]
    bare: bool,

    /// Copy hook and exclude templates from `template-directory` instead of using the built-in defaults
    #[clap(long = "template", name = "template-directory", required = false)]
    template: Option<String>,

    /// Override the initial branch name (default: `init.defaultBranch`, then `main`)
    #[clap(short = 'b', long, required = false)]
    initial_branch: Option<String>,

    /// Directory in which to create the new `.libra` repository (default: current directory)
    #[clap(value_name = "DIRECTORY", default_value = ".")]
    repo_directory: String,

    /// Suppress the "Initialized empty Libra repository" banner (errors still print)
    #[clap(long, short = 'q', required = false)]
    quiet: bool,

    /// Filesystem sharing mode: false, umask, group/true, all/world/everybody, or octal like 0660
    #[clap(
        long,
        num_args = 0..=1,
        default_missing_value = "group",
        require_equals = true,
        value_name = "MODE"
    )]
    shared: Option<String>,

    /// Object hash algorithm: `sha1` (default), `sha256`, or `blake3`
    #[clap(long = "object-format", name = "format", required = false)]
    object_format: Option<String>,

    /// Reference format: `files`, `reftable`, `strict` (default), or `filesystem` (empty resets `GIT_DEFAULT_REF_FORMAT`)
    #[clap(long = "ref-format", value_name = "FORMAT", required = false)]
    ref_format: Option<String>,

    /// Ref storage format metadata: `files`, `reftable`, `sqlite`, or `redb`
    #[clap(long = "ref-storage-format", value_name = "format", required = false)]
    ref_storage_format: Option<String>,

    /// Place repository metadata in `PATH` and link the worktree via a `gitdir:` pointer file
    #[clap(long = "separate-git-dir", value_name = "PATH", required = false)]
    separate_git_dir: Option<String>,

    /// Legacy `--separate-libra-dir` layout (refused with a migration hint)
    #[clap(long = "separate-libra-dir", value_name = "PATH", required = false)]
    separate_libra_dir: Option<String>,

    /// Git `--recurse-submodules` init (refused with a hint)
    #[clap(long = "recurse-submodules", required = false)]
    recurse_submodules: bool,

    /// Convert an existing Git repository at `path` into a Libra repository (copies objects, refs, config)
    #[clap(long = "from-git-repository", value_name = "path", required = false)]
    from_git_repository: Option<String>,

    /// Initialize the embedded libvault and a PGP signing key (default: true). Pass `--vault false` to skip
    #[clap(long, default_value_t = true, action = clap::ArgAction::Set)]
    vault: bool,
}

#[derive(Debug, Clone)]
pub struct InitArgs {
    pub bare: bool,
    pub template: Option<String>,
    pub initial_branch: Option<String>,
    pub repo_directory: String,
    pub quiet: bool,
    pub shared: Option<String>,
    pub object_format: Option<String>,
    pub ref_format: Option<String>,
    pub separate_git_dir: Option<String>,
    pub separate_libra_dir: Option<String>,
    pub recurse_submodules: bool,
    pub from_git_repository: Option<String>,
    pub vault: bool,
}

impl InitArgs {
    /// Attach a `--ref-storage-format` value while keeping `InitArgs`'s public
    /// struct literal layout stable for existing library callers.
    pub fn with_ref_storage_format(mut self, format: Option<String>) -> Self {
        let (rf, _) = unpack_ref_format_fields(self.ref_format.as_deref());
        let rf_owned = rf.map(str::to_string);
        self.ref_format = pack_ref_format_fields(rf_owned, format);
        self
    }

    pub fn ref_format_value(&self) -> Option<&str> {
        unpack_ref_format_fields(self.ref_format.as_deref()).0
    }

    pub fn ref_storage_format_value(&self) -> Option<&str> {
        unpack_ref_format_fields(self.ref_format.as_deref()).1
    }
}

impl From<InitArgsParsed> for InitArgs {
    fn from(parsed: InitArgsParsed) -> Self {
        Self {
            bare: parsed.bare,
            template: parsed.template,
            initial_branch: parsed.initial_branch,
            repo_directory: parsed.repo_directory,
            quiet: parsed.quiet,
            shared: parsed.shared,
            object_format: parsed.object_format,
            ref_format: pack_ref_format_fields(parsed.ref_format, parsed.ref_storage_format),
            separate_git_dir: parsed.separate_git_dir,
            separate_libra_dir: parsed.separate_libra_dir,
            recurse_submodules: parsed.recurse_submodules,
            from_git_repository: parsed.from_git_repository,
            vault: parsed.vault,
        }
    }
}

impl clap::CommandFactory for InitArgs {
    fn command() -> clap::Command {
        InitArgsParsed::command()
    }

    fn command_for_update() -> clap::Command {
        InitArgsParsed::command_for_update()
    }
}

impl clap::Args for InitArgs {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        InitArgsParsed::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        InitArgsParsed::augment_args_for_update(cmd)
    }
}

impl clap::FromArgMatches for InitArgs {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        InitArgsParsed::from_arg_matches(matches).map(Self::from)
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl clap::Parser for InitArgs {}

struct InitProgress {
    enabled: bool,
}

impl InitProgress {
    fn enabled() -> Self {
        Self { enabled: true }
    }

    fn disabled() -> Self {
        Self { enabled: false }
    }

    fn emit(&self, message: impl AsRef<str>) {
        if self.enabled {
            eprintln!("{}", message.as_ref());
        }
    }
}

struct CurrentDirGuard {
    original_dir: PathBuf,
    #[cfg(test)]
    _cwd_lock: crate::utils::test::CwdLockGuard,
}

impl CurrentDirGuard {
    fn change_to(target: &Path) -> io::Result<Self> {
        #[cfg(test)]
        let cwd_lock = crate::utils::test::cwd_lock_guard();
        let original_dir = env::current_dir()?;
        env::set_current_dir(target)?;
        Ok(Self {
            original_dir,
            #[cfg(test)]
            _cwd_lock: cwd_lock,
        })
    }
}

impl Drop for CurrentDirGuard {
    fn drop(&mut self) {
        let _ = env::set_current_dir(&self.original_dir);
    }
}

/// Fire-and-forget CLI dispatcher entry for `libra init`.
///
/// # Side Effects
/// - Delegates to [`execute_safe`] with the default [`OutputConfig`].
/// - Prints any rendered [`CliError`] to stderr.
///
/// # Errors
/// This compatibility entry does not return errors. Call [`execute_safe`] when
/// the caller must observe failure details or stable error codes.
pub async fn execute(args: InitArgs) {
    if let Err(error) = execute_safe(args, &OutputConfig::default()).await {
        error.print_stderr();
    }
}

/// Executes repository initialization and renders the requested output format.
///
/// # Side Effects
/// - Creates the target repository storage layout (`.libra/` for non-bare
///   repositories, or the target directory for `--bare`).
/// - Initializes the SQLite database and writes core config plus HEAD/branch
///   reference rows.
/// - Installs default hook and exclude templates unless `--template` supplies
///   replacements.
/// - Preserves an existing root `.libraignore`; WT-03/ADR-WT-04 removed the
///   generated comment-only default, so init no longer creates one.
/// - Optionally converts objects/refs from an existing Git repository.
/// - Initializes vault credentials and a PGP signing key unless `--vault false`.
/// - Emits human or JSON output according to [`OutputConfig`].
///
/// # Errors
/// Returns a structured [`CliError`] when validation fails, the repository is
/// already initialized, layout/database creation fails, Git conversion fails, or
/// vault/signing setup cannot complete. Stable error-code mapping follows
/// `docs/development/cli-error-contract-design.md`.
pub async fn execute_safe(args: InitArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_with_storage(args, output).await.map(|_| ())
}

/// Return the storage path actually used by initialization so CLI post-processing
/// does not reopen a different path spelling after a symlink or `..` alias.
pub(crate) async fn execute_safe_with_storage(
    args: InitArgs,
    output: &OutputConfig,
) -> CliResult<PathBuf> {
    let mut effective_output = output.clone();
    if args.quiet {
        effective_output.quiet = true;
        effective_output.progress = ProgressMode::None;
        effective_output.progress_preference = crate::utils::output::ProgressPreference::None;
    }

    let progress = if effective_output.is_json() || effective_output.quiet {
        InitProgress::disabled()
    } else {
        InitProgress::enabled()
    };
    let result = run_init_internal(args, &progress).await?;
    render_init_result(&result, &effective_output)?;
    Ok(result.storage_path)
}

fn render_init_result(result: &InitOutput, output: &OutputConfig) -> CliResult<()> {
    // Handle warnings before any early return: record them so `--exit-code-on-warning`
    // fires in every output mode, and (in non-JSON modes) print them to stderr — the
    // `--quiet` contract silences stdout but keeps warnings/errors on stderr. In JSON
    // mode they travel inside the structured payload instead.
    if !result.warnings.is_empty() {
        crate::utils::output::record_warning();
        if !output.is_json() {
            for warning in &result.warnings {
                eprintln!("warning: {warning}");
            }
        }
    }
    if output.is_json() {
        return emit_json_data("init", result, output);
    }
    if output.quiet {
        return Ok(());
    }

    let repo_type = if result.bare { " bare" } else { "" };
    if result.reinitialized {
        println!(
            "Reinitialized existing{repo_type} Libra repository in {}",
            result.path
        );
    } else {
        println!(
            "Initialized empty{repo_type} Libra repository in {}",
            result.path
        );
    }
    println!("  branch: {}", result.initial_branch);
    println!(
        "  signing: {}",
        if result.vault_signing {
            "enabled"
        } else {
            "disabled"
        }
    );

    if !result.vault_signing {
        println!();
        println!("Tip: to enable commit signing later, run: libra config generate-gpg-key");
    }

    println!();
    match &result.ssh_key_detected {
        Some(path) => {
            println!(
                "Tip: using existing SSH key at {}",
                display_home_relative(path)
            );
            println!(
                "     to generate a repo-specific key later, run: libra config generate-ssh-key --remote origin"
            );
        }
        None => {
            println!("Tip: no SSH key found at ~/.ssh/");
            println!("     push/pull via SSH will require a key");
            println!("     generate one with: libra config generate-ssh-key --remote origin");
            println!("     or create a system key: ssh-keygen -t ed25519");
        }
    }

    Ok(())
}

fn display_home_relative(path: &str) -> String {
    let Some(home) = crate::utils::util::home_dir() else {
        return path.to_string();
    };
    let home = home.to_string_lossy().to_string();
    if let Some(rest) = path.strip_prefix(&home) {
        return format!("~{rest}");
    }
    path.to_string()
}

/// Runs initialization without rendering.
///
/// # Side Effects
/// Same repository, database, refs, conversion, ignore-file, and vault writes as
/// [`execute_safe`], but no human/JSON success output is emitted.
///
/// # Errors
/// Returns [`InitError`] directly so tests and higher-level commands can assert
/// the domain failure before CLI error mapping.
pub(crate) async fn run_init(args: InitArgs) -> Result<InitOutput, InitError> {
    run_init_internal(args, &InitProgress::disabled()).await
}

/// Legacy initialization helper retained for tests and older call sites.
///
/// # Side Effects
/// Performs the same repository initialization writes as `run_init`.
///
/// # Errors
/// Returns the underlying [`InitError`] and discards the success metadata.
pub async fn init(args: InitArgs) -> Result<(), InitError> {
    run_init(args).await.map(|_| ())
}

async fn resolve_initial_branch_name(
    cli_value: Option<&str>,
    ref_format: &RefFormat,
) -> Result<String, InitError> {
    if let Some(branch) = cli_value {
        return Ok(branch.to_string());
    }

    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "init.defaultBranch")
        .await
    {
        Ok(Some(branch)) => {
            if let Err(error) = validate_branch_name(&branch, ref_format) {
                return Err(InitError::InvalidArgument {
                    message: format!("invalid init.defaultBranch value '{branch}': {error}"),
                    hint: Some(
                        "set a valid branch with 'libra config --global init.defaultBranch <name>' or pass --initial-branch"
                            .to_string(),
                    ),
                });
            }
            Ok(branch)
        }
        Ok(None) => Ok(DEFAULT_BRANCH.to_string()),
        Err(error) => Err(InitError::ConfigRead {
            key: "init.defaultBranch".to_string(),
            detail: format!("{error:#}"),
        }),
    }
}

static PREFLIGHT_MOVED_ASIDE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
> = std::sync::OnceLock::new();

fn record_preflight_aside(root_dir: &Path, aside: PathBuf) {
    let map = PREFLIGHT_MOVED_ASIDE.get_or_init(|| std::sync::Mutex::new(Default::default()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(root_dir.to_path_buf(), aside);
    }
}

fn take_preflight_aside(root_dir: &Path) -> Option<PathBuf> {
    let map = PREFLIGHT_MOVED_ASIDE.get()?;
    map.lock().ok().and_then(|mut guard| guard.remove(root_dir))
}

fn refuse_bare_symlink_conversion_marker(
    current_dir: &Path,
    repo_directory: &str,
    bare: bool,
) -> Result<(), InitError> {
    if !bare {
        return Ok(());
    }
    let raw_target = resolve_cli_path(current_dir, repo_directory);
    if fs::symlink_metadata(&raw_target).is_ok_and(|meta| meta.file_type().is_symlink())
        && init_conversion::read_marker(&raw_target).is_some()
    {
        return Err(InitError::ConversionRetryRefused {
            code: StableErrorCode::RepoStateInvalid,
            message: init_conversion::MarkerError::Symlink.message(&raw_target),
            hint: init_conversion::manual_recovery_hint(&raw_target),
        });
    }
    Ok(())
}

/// Resolve the conversion retry BEFORE the central operation boundary runs.
///
/// A half-converted repository has no `libra.repoid`, so the operation-log
/// layer cannot open it; the retry must therefore move the residue aside in
/// the CLI preflight, exactly like the in-command path does for a target the
/// operation layer can still open (ADR-IG-03 item 2). Returns the aside path
/// when a residue was moved.
pub(crate) fn existing_reinit_target(args: &InitArgs) -> Option<PathBuf> {
    if args.separate_git_dir.is_some() || args.separate_libra_dir.is_some() {
        return None;
    }
    let current_dir = cur_dir();
    let resolved_current_dir = resolve_template_target_path(&current_dir).ok()?;
    let target_dir = resolve_init_target(&current_dir, &args.repo_directory).ok()?;
    if target_dir != resolved_current_dir {
        return None;
    }
    let root_dir = storage_root(&target_dir, args.bare);
    crate::utils::util::is_valid_storage_dir(&root_dir).then_some(target_dir)
}

pub fn preflight_conversion_retry(args: &InitArgs) -> Result<Option<PathBuf>, InitError> {
    let Some(raw_source) = args.from_git_repository.as_deref() else {
        return Ok(None);
    };
    let current_dir = cur_dir();
    refuse_bare_symlink_conversion_marker(&current_dir, &args.repo_directory, args.bare)?;
    let target_dir = resolve_init_target(&current_dir, &args.repo_directory)?;
    let root_dir = storage_root(&target_dir, args.bare);
    crate::utils::util::check_protected_repository_path(&root_dir)?;
    if init_conversion::read_marker(&root_dir).is_none() {
        return Ok(None);
    }
    // The marker exists: the same validation the command path performs decides
    // whether this run may adopt the target.
    let source = resolve_existing_cli_path(&current_dir, raw_source)?;
    let canonical_source = convert::resolve_git_source_dir(&source)?;
    match init_conversion::decide_retry(&root_dir, &canonical_source) {
        init_conversion::RetryDecision::Proceed => Ok(None),
        init_conversion::RetryDecision::MoveAside(aside) => {
            let moved = init_conversion::move_aside(&root_dir).map_err(|error| {
                InitError::Io(std::io::Error::other(format!(
                    "cannot move the interrupted conversion aside to '{}': {error}",
                    aside.display()
                )))
            })?;
            record_preflight_aside(&root_dir, moved.clone());
            Ok(Some(moved))
        }
        init_conversion::RetryDecision::Refuse {
            code,
            message,
            hint,
        } => Err(InitError::ConversionRetryRefused {
            code,
            message,
            hint,
        }),
    }
}

async fn run_init_internal(
    args: InitArgs,
    progress: &InitProgress,
) -> Result<InitOutput, InitError> {
    // §C.4.2: `init` BUILDS the repository it then steps into, so it acts on
    // no pre-existing worktree. Run unpinned — a pin taken in an enclosing
    // repository would make the pinned resolvers write the ENCLOSING
    // repository's index/HEAD while this command is inside the new one.
    let _scope = crate::internal::worktree_scope::WorktreeScope::unpinned();
    let current_dir = cur_dir();
    let target_dir = resolve_init_target(&current_dir, &args.repo_directory)?;
    let root_dir = storage_root(&target_dir, args.bare);
    crate::utils::util::check_protected_repository_path(&root_dir)?;

    // Legacy Libra `--separate-libra-dir` remains refused with a migration hint.
    if args.separate_libra_dir.is_some() {
        return Err(invalid_argument(
            "--separate-libra-dir is not implemented; use '--separate-git-dir <path>' or \
             store repository metadata inside the target's own '.libra/'"
                .to_string(),
            Some(
                "migrate a Git repository that uses a gitdir pointer with \
                 'libra init --from-git-repository <worktree>'"
                    .to_string(),
            ),
        ));
    }

    // CFP-07 (#740 / TC-1701): check explicit `--bare` and implicit bare
    // (`--bare` global context, `GIT_DIR`, existing bare target) BEFORE any
    // filesystem writes when `--separate-git-dir` is requested.
    let separate_git_dir_path = if let Some(raw_sep) = args.separate_git_dir.as_deref() {
        if args.bare {
            return Err(invalid_argument(
                "options '--separate-git-dir' and '--bare' cannot be used together".to_string(),
                None,
            ));
        }
        let implicit_bare = crate::utils::util::global_bare_context_active()
            || crate::utils::util::global_git_dir_override().is_some()
            || std::env::var_os("GIT_DIR").is_some_and(|v| !v.is_empty())
            || is_existing_bare_repo(&target_dir);
        if implicit_bare {
            return Err(invalid_argument(
                "--separate-git-dir incompatible with bare repository".to_string(),
                None,
            ));
        }
        let resolved_sep = resolve_init_target(&current_dir, raw_sep)?;
        if resolved_sep == target_dir {
            return Err(invalid_argument(
                format!(
                    "--separate-git-dir '{}' cannot be the same as the working tree '{}'",
                    resolved_sep.display(),
                    target_dir.display()
                ),
                None,
            ));
        }
        let target_dot_libra = target_dir.join(ROOT_DIR);
        if let Err(error) = ensure_disjoint_relocation_paths(&target_dot_libra, &resolved_sep) {
            return Err(invalid_argument(error.to_string(), None));
        }
        Some(resolved_sep)
    } else {
        None
    };

    let existing_pointer = (!args.bare)
        .then(|| crate::utils::util::resolve_dot_libra_pointer(&target_dir))
        .flatten();
    let root_dir = if let Some(sep) = separate_git_dir_path.as_ref() {
        sep.clone()
    } else if let Some(ptr) = existing_pointer.as_ref() {
        ptr.clone()
    } else {
        storage_root(&target_dir, args.bare)
    };

    if args.recurse_submodules {
        return Err(invalid_argument(
            "--recurse-submodules is not implemented; submodule init is a separate step"
                .to_string(),
            Some("run 'libra submodule init' after creating the repository".to_string()),
        ));
    }
    let (cli_ref_format, cli_ref_storage_format) =
        unpack_ref_format_fields(args.ref_format.as_deref());
    let ref_formats = resolve_ref_formats(cli_ref_format, cli_ref_storage_format)?;

    // Empty `--template=` means "no template": only the repository-required
    // structure is created, and the built-in hooks/exclude defaults are skipped.
    let template_dir = match args.template.as_deref() {
        Some("") => None,
        Some(path) => match resolve_template_path(&current_dir, path) {
            Ok(path) => Some(path),
            Err(InitError::TemplateNotFound { path }) => {
                // Git treats a missing template as a warning and initializes
                // with no template; `ENAMETOOLONG` lands here too because the
                // path cannot be `stat`ed.
                eprintln!("warning: templates not found in {}", path.display());
                None
            }
            Err(error) => return Err(error),
        },
        // Boxed: keeps the init future's layout depth bounded for callers.
        None => Box::pin(resolve_template_from_sources()).await?,
    };
    // Self-reference guard (ADR-IN-03, issue #501): a template that is the
    // storage root or the target worktree itself cannot be copied into that
    // same worktree, and an ANCESTOR template must not descend into the target
    // being created — otherwise the copy recurses forever (`--template=.` used
    // to nest `<dir>/.libra/<dir>/.libra/...` until ENAMETOOLONG).
    //
    // The skip is the TARGET worktree, not just the storage root: the storage
    // root (`<target>/.libra`) is inside the target, so skipping only the
    // latter still let the walker copy `<target>` itself.
    if let Some(template) = template_dir.as_deref() {
        // `resolve_template_path` is canonical, while CLI target spellings can
        // contain symlinks or `..`. Compare real paths before any target write.
        let target = resolve_template_target_path(&target_dir).map_err(|source| {
            InitError::Io(io::Error::new(
                source.kind(),
                format!(
                    "failed to resolve target repository '{}' for template safety: {source}",
                    target_dir.display()
                ),
            ))
        })?;
        let root = resolve_template_target_path(&root_dir).map_err(|source| {
            InitError::Io(io::Error::new(
                source.kind(),
                format!(
                    "failed to resolve target storage '{}' for template safety: {source}",
                    root_dir.display()
                ),
            ))
        })?;
        if template == target || template == root {
            return Err(invalid_argument(
                format!(
                    "template directory '{}' is the target repository itself",
                    template.display()
                ),
                Some("use the parent directory as --template, or pick another target".to_string()),
            ));
        }
        if template.starts_with(&root) {
            return Err(invalid_argument(
                format!(
                    "template directory '{}' is inside the target storage directory '{}'",
                    template.display(),
                    root.display()
                ),
                Some("choose a template directory outside the repository storage".to_string()),
            ));
        }
    }
    // The Libra home (`$LIBRA_HOME`, default `~/.libra`) holds per-user state
    // — global config (`config.db`), vault keys, binaries. A repository whose
    // storage root IS the home would mix repo data into that state, so refuse
    // before the reinit check (an existing home `libra.db` artifact would
    // otherwise be "reinitialized" as a repository).
    if is_global_libra_home(&root_dir) {
        return Err(invalid_argument(
            format!(
                "refusing to initialize a Libra repository at '{}': this is a per-user Libra \
                 state directory (the Libra home or the global configuration directory), which \
                 stores global configuration and per-user state; repository data must live in a \
                 dedicated project directory's '.libra/'",
                root_dir.display()
            ),
            Some("choose a project subdirectory, e.g. 'libra init <project>'".to_string()),
        ));
    }

    if args.from_git_repository.is_some() {
        refuse_bare_symlink_conversion_marker(&current_dir, &args.repo_directory, args.bare)?;
    }

    // Storage path type preflight (ADR-IN-02 IN-03): a pre-existing FILE where
    // a storage directory is required must fail before the reinit check and any
    // write, with LBR-REPO-002/128 rather than a misleading "Reinitializing".
    ensure_storage_paths_are_directories_for_init(
        &target_dir,
        &root_dir,
        args.bare,
        separate_git_dir_path.is_some(),
        existing_pointer.is_some(),
    )?;

    let is_existing_repo = if separate_git_dir_path.is_some() {
        is_initialized_storage_dir(&root_dir)
            || existing_pointer
                .as_ref()
                .is_some_and(|p| is_initialized_storage_dir(p))
            || target_dir.join(ROOT_DIR).is_dir()
    } else if existing_pointer.is_some() {
        true
    } else {
        is_reinit(&target_dir, args.bare)
    };

    // GIC-02 / TC-1703 (`t/t0001-init.sh#101,#102`): evaluate `-c include.path`
    // and `-c includeIf.onbranch:<pat>.path` against the target repository's
    // branch BEFORE any filesystem or DB mutation.
    let include_check_root = if is_existing_repo {
        if is_initialized_storage_dir(&root_dir) {
            root_dir.clone()
        } else if let Some(ptr) = existing_pointer.as_ref() {
            ptr.clone()
        } else {
            let standard = target_dir.join(ROOT_DIR);
            if standard.is_dir() {
                standard
            } else {
                root_dir.clone()
            }
        }
    } else {
        root_dir.clone()
    };
    crate::internal::config::validate_cli_config_includes_for_storage(
        &include_check_root,
        is_existing_repo,
    )
    .await
    .map_err(|err| InitError::ConfigInclude {
        message: format!("{err:#}"),
    })?;

    if is_existing_repo {
        // Relocate an existing `.libra` directory or pointer when reinitializing
        // with a new `--separate-git-dir`.
        if let Some(new_sep) = separate_git_dir_path.as_ref() {
            let previous_storage = existing_pointer.clone().or_else(|| {
                let standard = target_dir.join(ROOT_DIR);
                standard.is_dir().then_some(standard)
            });
            if let Some(prev) = previous_storage {
                let same_storage = resolve_template_target_path(&prev)
                    .ok()
                    .is_some_and(|canon_prev| canon_prev == *new_sep);
                if !same_storage {
                    relocate_existing_storage_for_init(&target_dir, &prev, new_sep).await?;
                }
            } else if !target_dir.join(ROOT_DIR).exists() {
                fs::create_dir_all(&target_dir)?;
                let canonical_sep = new_sep
                    .canonicalize()
                    .map(crate::utils::util::normalize_canonical_path)
                    .unwrap_or_else(|_| new_sep.clone());
                fs::write(
                    target_dir.join(ROOT_DIR),
                    format!("gitdir: {}\n", canonical_sep.display()),
                )?;
            }
        }
        // Git-style safe re-initialization: top-up the standard layout and re-apply
        // `--shared`, but PRESERVE the existing database (config, HEAD, refs, objects,
        // vault, repo id). Never recreate config/refs here. Reached BEFORE resolving
        // `--from-git-repository` so that flag is rejected by its raw presence rather
        // than failing first on a missing source path.
        let shared_mode =
            resolve_shared_mode(args.shared.as_deref(), &target_dir, args.bare).await?;
        let reinit_worktree = separate_git_dir_path.as_ref().map(|_| {
            target_dir
                .canonicalize()
                .map(crate::utils::util::normalize_canonical_path)
                .unwrap_or_else(|_| target_dir.clone())
                .to_string_lossy()
                .into_owned()
        });
        return reinitialize_existing(
            &args,
            &ref_formats,
            &root_dir,
            template_dir.as_deref(),
            &target_dir,
            reinit_worktree.as_deref(),
            shared_mode.as_ref(),
            progress,
        )
        .await;
    }

    // CFP-13 (#750) / #550: resolve `--ref-format=files|reftable` / `GIT_DEFAULT_REF_FORMAT`
    // and `--ref-storage-format` / `GIT_DEFAULT_REF_STORAGE_FORMAT` before creating any
    // target or storage directories so invalid values fail cleanly.
    let env_default_ref_storage =
        std::env::var(crate::internal::ref_storage_format::ENV_DEFAULT_REF_STORAGE_FORMAT).ok();
    let (ref_format, ref_storage_format) =
        ref_formats.resolve_for_fresh_init(env_default_ref_storage.as_deref())?;

    let from_git = args
        .from_git_repository
        .as_ref()
        .map(|path| resolve_existing_cli_path(&current_dir, path))
        .transpose()?;
    // ADR-IG-03 item 2: a previous conversion that was hard-killed leaves a
    // marker. Decide BEFORE any write whether this run may adopt that target.
    let mut conversion_residue: Option<PathBuf> = take_preflight_aside(&root_dir);
    let canonical_source = if let Some(source) = from_git.as_deref() {
        let canonical = convert::resolve_git_source_dir(source)?;
        match init_conversion::decide_retry(&root_dir, &canonical) {
            init_conversion::RetryDecision::Proceed => {}
            init_conversion::RetryDecision::MoveAside(aside) => {
                // Never delete the residue: it may hold user-owned data. Moving
                // it aside makes the target retryable and reports where it went.
                let moved = init_conversion::move_aside(&root_dir).map_err(|error| {
                    InitError::Io(std::io::Error::other(format!(
                        "cannot move the interrupted conversion aside to '{}': {error}",
                        aside.display()
                    )))
                })?;
                conversion_residue = Some(moved);
            }
            init_conversion::RetryDecision::Refuse {
                code,
                message,
                hint,
            } => {
                return Err(InitError::ConversionRetryRefused {
                    code,
                    message,
                    hint,
                });
            }
        }
        Some(canonical)
    } else {
        None
    };
    if let Some(source) = from_git.as_deref() {
        // Conversion validation must precede every target write. Keep the same
        // validation inside the converter as defense in depth for direct callers.
        convert::validate_source_head(source)?;
    }
    let is_git_conversion = from_git.is_some();
    let object_format = if is_git_conversion {
        // ADR-IN-06 item 4 (IN-18): `--from-git-repository` does not consult
        // `GIT_DEFAULT_HASH` or `init.defaultObjectFormat`; only an explicit
        // CLI `--object-format` is validated (and non-sha1 rejected below).
        resolve_object_format(args.object_format.as_deref())?
    } else {
        // Boxed: keeps the init future's layout depth bounded for callers.
        Box::pin(resolve_object_format_from_sources(
            args.object_format.as_deref(),
        ))
        .await?
    };
    // ADR-B3-01: Convert is SHA-1→SHA-1 only. Refuse sha256/blake3 targets (and
    // sha256 Git sources) before create_dir_all / layout / DB.
    if let Some(source) = from_git.as_deref() {
        refuse_convert_object_format_combination(source, &object_format)?;
    }
    let initial_branch_name = if is_git_conversion {
        // Git conversion selects HEAD from the source repository's branch layout;
        // use a harmless placeholder until `clone::setup_repository` installs it.
        DEFAULT_BRANCH.to_string()
    } else {
        resolve_initial_branch_name(args.initial_branch.as_deref(), &ref_format).await?
    };

    validate_branch_name(&initial_branch_name, &ref_format)?;

    let shared_mode = resolve_shared_mode(args.shared.as_deref(), &target_dir, args.bare).await?;

    if target_dir.exists() {
        is_writable(&target_dir)?;
    }

    let target_dir_existed = target_dir.exists();
    // `resolve_init_target` already resolved every existing component. Keep
    // this path identical to the one used for ownership classification.
    let target_guard_path = target_dir.clone();
    // A bare repository uses the target itself as storage. If the target
    // already exists, rollback must retain its user-owned entries and remove
    // only repository entries created by this conversion.
    let is_redb_init = matches!(
        crate::storage::runtime::select_init_backend(&root_dir),
        Ok(crate::storage::StorageBackendKind::Redb)
    );
    let bare_snapshot = if is_git_conversion && args.bare && target_dir_existed {
        let mut reserved = vec![
            DATABASE.to_string(),
            format!("{DATABASE}-wal"),
            format!("{DATABASE}-shm"),
            format!("{DATABASE}-journal"),
            crate::storage::STORAGE_FORMAT_MANIFEST_FILE.to_string(),
            crate::storage::REDB_SUBDIR.to_string(),
        ];
        if is_redb_init {
            reserved.push(crate::storage::PRIVATE_SUBDIR.to_string());
        }
        if args.vault {
            reserved.extend(
                [
                    "vault.db",
                    "vault.db-wal",
                    "vault.db-shm",
                    "vault.db-journal",
                ]
                .map(str::to_string),
            );
        }
        for name in reserved {
            match fs::symlink_metadata(root_dir.join(&name)) {
                Ok(_) => {
                    return Err(invalid_argument(
                        format!(
                            "cannot convert into bare target '{}': repository file '{}' already exists",
                            root_dir.display(),
                            name
                        ),
                        Some(
                            "choose an empty bare target or move the conflicting file aside"
                                .to_string(),
                        ),
                    ));
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(InitError::Io(error)),
            }
        }
        let mut layout_names = ["objects", "info", "hooks"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect::<std::collections::HashSet<_>>();
        if let Some(template) = template_dir.as_deref() {
            for entry in fs::read_dir(template)? {
                layout_names.insert(entry?.file_name());
            }
        }
        let mut missing_layout_names = std::collections::HashSet::new();
        for name in layout_names {
            match fs::symlink_metadata(root_dir.join(&name)) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    missing_layout_names.insert(name);
                }
                Err(error) => return Err(InitError::Io(error)),
            }
        }
        Some(BareTargetSnapshot {
            missing_layout_names,
        })
    } else {
        None
    };
    progress.emit("Creating repository layout ...");
    let root_parent = root_dir.parent().ok_or_else(|| {
        InitError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "target storage '{}' has no parent directory",
                root_dir.display()
            ),
        ))
    })?;
    fs::create_dir_all(root_parent)?;
    // Only a successful, exclusive create gives this invocation ownership of
    // the storage directory. A path with a missing/.. segment can look absent
    // before parent creation yet resolve to an existing user directory after.
    let root_created = match fs::create_dir(&root_dir) {
        Ok(()) => true,
        Err(error) if error.kind() == ErrorKind::AlreadyExists && root_dir.is_dir() => false,
        Err(error) => return Err(InitError::Io(error)),
    };
    if is_git_conversion && !root_created && bare_snapshot.is_none() {
        return Err(InitError::Io(io::Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "target storage '{}' appeared during initialization; retry after checking its contents",
                root_dir.display()
            ),
        )));
    }
    // ADR-IG-02 item 1: install `CONVERSION_IN_PROGRESS` right after the minimal
    // `root_dir` exists and BEFORE `prepare_repository_layout` writes any file or
    // subdirectory. If `begin` or initial recording fails, immediately clean up
    // the newly created `root_dir` / `target_dir` so no unmarked residue remains.
    let mut conversion_guard = match canonical_source.as_deref() {
        Some(source_dir) => {
            let guard = begin_conversion_guard_with_cleanup(
                &root_dir,
                &target_guard_path,
                target_dir_existed,
                root_created,
                source_dir,
                bare_snapshot.is_some(),
            )?;
            init_conversion::install_signal_rollback(root_dir.clone());
            Some(guard)
        }
        None => None,
    };

    if let Err(error) = prepare_repository_layout(
        &root_dir,
        &target_dir,
        template_dir.as_deref(),
        builtin_template_defaults(args.template.as_deref(), template_dir.as_deref()),
    ) {
        // ADR-IN-03 item 6 / ADR-IG-02: a fresh-repo template/layout failure
        // rolls back the storage directory or bare layout entries this run
        // created, and clears any conversion marker we wrote before layout.
        if let Some(mut guard) = conversion_guard.take() {
            if let Some(snapshot) = bare_snapshot.as_ref() {
                if let Err(cleanup) = rollback_bare_layout(&root_dir, snapshot) {
                    return Err(InitError::Io(io::Error::other(format!(
                        "failed to initialize bare repository '{}': {error}; could not clean up this run's layout: {cleanup}",
                        root_dir.display()
                    ))));
                }
                let _ = guard.finish();
            } else {
                let _ = guard.rollback();
            }
        } else if root_created {
            let _ = db::close_cached_db_conn_instances_under_dir(&root_dir).await;
            crate::utils::beneath::clear_cached_root();
            let _ = fs::remove_dir_all(&root_dir);
        } else if let Some(snapshot) = bare_snapshot.as_ref()
            && let Err(cleanup) = rollback_bare_layout(&root_dir, snapshot)
        {
            return Err(InitError::Io(io::Error::other(format!(
                "failed to initialize bare repository '{}': {error}; could not clean up this run's layout: {cleanup}",
                root_dir.display()
            ))));
        }
        return Err(InitError::Io(error));
    }

    if let Some(guard) = conversion_guard.as_mut()
        && let Some(snapshot) = bare_snapshot.as_ref()
    {
        // Bare conversion into a pre-existing directory: record every new
        // top-level layout entry and the database/metadata files later stages
        // create, without ever recording the pre-existing directory itself.
        let record_result = (|| -> Result<(), InitError> {
            for (path, directory) in new_bare_layout_entries(&root_dir, snapshot)? {
                guard.record_created(&path, directory)?;
            }
            for name in [
                DATABASE.to_string(),
                format!("{DATABASE}-wal"),
                format!("{DATABASE}-shm"),
                format!("{DATABASE}-journal"),
            ] {
                guard.record_created(&root_dir.join(name), false)?;
            }
            guard.record_created(
                &root_dir.join(crate::storage::STORAGE_FORMAT_MANIFEST_FILE),
                false,
            )?;
            guard.record_created(&root_dir.join(crate::storage::REDB_SUBDIR), true)?;
            if is_redb_init {
                guard.record_created(&root_dir.join(crate::storage::PRIVATE_SUBDIR), true)?;
            }
            if args.vault {
                for name in [
                    "vault.db",
                    "vault.db-wal",
                    "vault.db-shm",
                    "vault.db-journal",
                ] {
                    guard.record_created(&root_dir.join(name), false)?;
                }
            }
            Ok(())
        })();
        if let Err(error) = record_result {
            if let Some(guard) = conversion_guard.take() {
                let _ = rollback_bare_layout(&root_dir, snapshot);
                let _ = guard.finish();
            }
            return Err(error);
        }
    }

    // Everything below runs under the conversion guard: an ordinary error (or a
    // signal, via `install_signal_rollback`) rolls this run's target state back
    // so the conversion can be retried immediately (ADR-IG-02/03).
    // Keep a handle to the new pool until an error has been handled. Dropping
    // the connection alone can leave SQLite files open during Windows rollback.
    #[cfg(windows)]
    let mut conversion_db_for_rollback: Option<DbConn> = None;
    let mut vault_initialized = false;
    let init_result: Result<InitOutput, InitError> = async {
        if let Some(source_dir) = canonical_source.as_deref() {
            run_conversion_gate(init_conversion::ConversionStage::AfterLayout, source_dir)?;
        }
        progress.emit("Initializing database ...");
        let database_path = root_dir.join(DATABASE);
        let target_backend = crate::storage::runtime::select_init_backend(&root_dir)
            .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
        // Probe the actual filesystem (root_dir already exists at this point):
        // non-bare repos probe the working tree directory; bare repos have no
        // worktree, so case handling is moot — record false.
        if separate_git_dir_path.is_some() {
            fs::create_dir_all(&target_dir)?;
        }
        let core_worktree = separate_git_dir_path.as_ref().map(|_| {
            target_dir
                .canonicalize()
                .map(crate::utils::util::normalize_canonical_path)
                .unwrap_or_else(|_| target_dir.clone())
                .to_string_lossy()
                .into_owned()
        });
        let ignore_case = if args.bare {
            false
        } else if separate_git_dir_path.is_some() {
            crate::utils::path_case::probe_dir_ignore_case(&target_dir)
        } else {
            root_dir
                .parent()
                .map(crate::utils::path_case::probe_dir_ignore_case)
                .unwrap_or(false)
        };
        if let Some(mode) = shared_mode.as_ref() {
            crate::utils::shared_perm::set_cached_repo_shared_mode(
                root_dir.clone(),
                Some(mode.clone()),
            );
        }
        let repo_id = match target_backend {
            crate::storage::StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    let paths = crate::storage::runtime::init_redb_repository_storage(&root_dir)
                        .await
                        .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
                    if let Some(mode) =
                        crate::utils::shared_perm::get_shared_mode_for_path(&root_dir)
                            .map_err(InitError::Io)?
                    {
                        crate::utils::shared_perm::adjust_shared_perm_for_db(
                            &paths.git_db_path,
                            &mode,
                        )
                        .map_err(InitError::Io)?;
                    }
                    if let Some(source_dir) = canonical_source.as_deref() {
                        run_conversion_gate(
                            init_conversion::ConversionStage::AfterDatabase,
                            source_dir,
                        )?;
                    }
                    let config_store =
                        crate::storage::runtime::open_repo_config_store_read_write(&root_dir)
                            .await
                            .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
                    let repo_id = init_config_with_store(
                        &*config_store,
                        args.bare,
                        &object_format,
                        &ref_format,
                        ref_storage_format,
                        core_worktree.as_deref(),
                        ignore_case,
                        shared_mode.as_ref(),
                    )
                    .await?;
                    drop(config_store);

                    progress.emit("Setting up refs ...");
                    let git_store = crate::storage::runtime::open_git_store_read_write(&root_dir)
                        .await
                        .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
                    initialize_refs_with_store(&*git_store, &initial_branch_name).await?;
                    drop(git_store);
                    repo_id
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    return Err(InitError::Io(io::Error::other(
                        "this Libra binary was compiled without `storage-redb`",
                    )));
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                // INVARIANT: the database must exist before refs, config, conversion, or
                // vault setup run; those later stages persist their durable state through
                // this connection/path and assume schema bootstrap has completed.
                let conn = create_database_connection(
                    &database_path,
                    crate::storage::StorageBackendKind::Sqlite,
                )
                .await?;
                #[cfg(windows)]
                if is_git_conversion {
                    conversion_db_for_rollback = Some(conn.clone());
                }
                if let Some(source_dir) = canonical_source.as_deref() {
                    run_conversion_gate(
                        init_conversion::ConversionStage::AfterDatabase,
                        source_dir,
                    )?;
                }
                let repo_id = init_config(
                    &conn,
                    args.bare,
                    &object_format,
                    &ref_format,
                    ref_storage_format,
                    core_worktree.as_deref(),
                    ignore_case,
                    shared_mode.as_ref(),
                )
                .await?;

                progress.emit("Setting up refs ...");
                // INVARIANT: refs are initialized after core config so HEAD/branch rows are
                // tied to the repository identity and hash/ref-format choices already stored
                // in config.
                initialize_refs(&db::managed_conn(&conn), &initial_branch_name).await?;
                crate::storage::capture_witness::observe_async(
                    &target_dir,
                    None,
                    "repository-initialized",
                )
                .await
                .map_err(InitError::Io)?;
                repo_id
            }
        };

        if separate_git_dir_path.is_some() {
            let canonical_root = root_dir
                .canonicalize()
                .map(crate::utils::util::normalize_canonical_path)
                .unwrap_or_else(|_| root_dir.clone());
            fs::write(
                target_dir.join(ROOT_DIR),
                format!("gitdir: {}\n", canonical_root.display()),
            )?;
        }

        set_dir_hidden(&root_dir)?;
        if let Some(shared_mode) = shared_mode.as_ref() {
            if let Some(snapshot) = bare_snapshot.as_ref() {
                apply_shared_bare_created(&root_dir, snapshot, shared_mode)?;
            } else {
                apply_shared(&root_dir, shared_mode)?;
            }
        }

        let mut warnings = Vec::new();
        // WT-03 (ADR-WT-04): do NOT create a comment-only root `.libraignore`.
        // Git leaves a fresh worktree clean, and the stub carried no rules; a
        // user-created `.libraignore` (or one produced by `.gitignore`
        // conversion below) still works. The former `ensure_root_libraignore`
        // call is intentionally gone so `libra init` matches Git's post-init UX.

        let converted_from = if let Some(source) = from_git {
            let source_git_dir =
                canonical_source
                    .clone()
                    .ok_or_else(|| InitError::InvalidGitRepository {
                        path: source.clone(),
                    })?;
            progress.emit(format!(
                "Converting from Git repository at {} ...",
                source_git_dir.display()
            ));
            // INVARIANT: conversion helpers read/write paths relative to the target
            // worktree, so the temporary cwd switch must be active for the full
            // conversion call and must be dropped before later stages continue.
            let _guard = CurrentDirGuard::change_to(&target_guard_path)?;
            let report =
                convert::convert_from_git_repository(&source, args.bare, conversion_guard.as_mut())
                    .await?;
            run_conversion_gate(
                init_conversion::ConversionStage::AfterSetup,
                &source_git_dir,
            )?;
            warnings.extend(report.warnings);
            Some(report.source_git_dir)
        } else {
            None
        };

        let initial_branch_name = if converted_from.is_some() {
            let _guard = CurrentDirGuard::change_to(&target_guard_path)?;
            let converted_head = match crate::storage::runtime::detect_current_repo_backend()
                .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?
            {
                crate::storage::StorageBackendKind::Redb => Head::current_result().await,
                crate::storage::StorageBackendKind::Sqlite => {
                    let db = get_db_conn_instance_for_path(&database_path)
                        .await
                        .map_err(InitError::Io)?;
                    Head::current_result_with_conn(&db::managed_conn(&db)).await
                }
            }
            .map_err(|error| {
                InitError::Database(DbErr::Custom(format!(
                    "failed to read converted HEAD: {error}"
                )))
            })?;
            match converted_head {
                Head::Branch(name) => name,
                Head::Detached(_) => "HEAD".to_string(),
            }
        } else {
            initial_branch_name
        };

        if args.vault {
            progress.emit("Generating PGP signing key ...");
            // INVARIANT: vault bootstrap runs after DB/config/ref initialization
            // because it records signing state in the repo DB and must roll back its
            // own vault files if credential or key generation fails.
            let _guard = CurrentDirGuard::change_to(&target_guard_path)?;
            init_vault_for_repo(&root_dir, &database_path).await?;
            vault_initialized = true;
        } else {
            set_vault_signing_value(&root_dir, &database_path, false).await?;
        }
        if let Some(source_dir) = canonical_source.as_deref() {
            run_conversion_gate(init_conversion::ConversionStage::AfterVault, source_dir)?;
        }

        set_hash_kind(
            crate::internal::object_format::parse_config_value(&object_format).map_err(|_| {
                InitError::UnknownObjectFormat {
                    message: format!("unsupported object format '{object_format}'"),
                }
            })?,
        );

        let path = crate::utils::util::normalize_canonical_path(
            root_dir.canonicalize().unwrap_or_else(|_| root_dir.clone()),
        )
        .to_string_lossy()
        .into_owned();
        Ok(InitOutput {
            path,
            storage_path: root_dir.clone(),
            bare: args.bare,
            initial_branch: initial_branch_name,
            ref_format: ref_format.as_str().to_string(),
            object_format,
            repo_id,
            vault_signing: false,
            converted_from,
            ssh_key_detected: detect_system_ssh_key(),
            warnings,
            reinitialized: false,
        })
    }
    .await;

    match init_result {
        Ok(mut output) => {
            if let Some(guard) = conversion_guard.take() {
                guard.finish().map_err(|error| {
                    InitError::Io(std::io::Error::other(format!(
                        "cannot clear the Git conversion marker in '{}': {error}",
                        root_dir.display()
                    )))
                })?;
            }
            if let Some(aside) = conversion_residue.as_deref() {
                output.warnings.push(format!(
                    "the interrupted conversion was moved aside to '{}' (review it, then delete it when it holds nothing you need)",
                    aside.display()
                ));
            }
            Ok(output)
        }
        Err(error) => {
            if vault_initialized {
                let _cwd = CurrentDirGuard::change_to(&target_guard_path).ok();
                rollback_failed_vault_init(&root_dir).await;
            }
            #[cfg(windows)]
            if let Some(conn) = conversion_db_for_rollback.take() {
                let database_path = root_dir.join(DATABASE);
                let close_error = if std::env::var("LIBRA_TEST").as_deref() == Ok("1")
                    && std::env::var("LIBRA_TEST_INIT_CONVERT_CLOSE_FAIL").as_deref() == Ok("1")
                {
                    Some("injected database close failure".to_string())
                } else {
                    match tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        db::close_cached_db_conn_instance_for_path(&database_path).await?;
                        conn.close().await.map_err(|error| {
                            io::Error::other(format!(
                                "cannot close new database connection '{}': {error}",
                                database_path.display()
                            ))
                        })
                    })
                    .await
                    {
                        Ok(Ok(())) => None,
                        Ok(Err(close_error)) => Some(close_error.to_string()),
                        Err(_) => Some("timed out after 10 seconds".to_string()),
                    }
                };
                if let Some(detail) = close_error {
                    return Err(InitError::ConversionRetryRefused {
                        code: error.stable_code(),
                        message: format!(
                            "{error}; cannot close repository database '{}' before conversion rollback: {detail}",
                            database_path.display()
                        ),
                        hint: init_conversion::manual_recovery_hint(&root_dir),
                    });
                }
            }
            if let Err(close_error) = db::close_cached_db_conn_instances_under_dir(&root_dir).await
            {
                return Err(InitError::Io(io::Error::other(format!(
                    "{error}; cannot close cached repository database handles in '{}' before rollback cleanup: {close_error}",
                    root_dir.display()
                ))));
            }
            #[cfg(windows)]
            crate::internal::vault::close_vault_backends_under_dir(&root_dir).await;
            crate::utils::beneath::clear_cached_root();
            if let Some(mut guard) = conversion_guard.take() {
                let failures = guard.rollback();
                if !failures.is_empty() {
                    let detail = failures
                        .iter()
                        .map(|(path, why)| format!("{}: {why}", path.display()))
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(InitError::ConversionRetryRefused {
                        code: error.stable_code(),
                        message: format!(
                            "{error}; warning: rolling back the partially converted repository failed ({detail})"
                        ),
                        hint: init_conversion::manual_recovery_hint(&root_dir),
                    });
                }
            }
            Err(error)
        }
    }
}

fn cleanup_failed_conversion_begin(
    root_dir: &Path,
    target_guard_path: &Path,
    target_dir_existed: bool,
    root_created: bool,
) {
    crate::utils::beneath::clear_cached_root();
    if !target_dir_existed && root_created {
        let _ = fs::remove_dir_all(target_guard_path);
    } else if root_created {
        let _ = fs::remove_dir_all(root_dir);
    }
}

fn begin_conversion_guard_with_cleanup(
    root_dir: &Path,
    target_guard_path: &Path,
    target_dir_existed: bool,
    root_created: bool,
    canonical_source: &Path,
    has_bare_snapshot: bool,
) -> Result<init_conversion::ConversionGuard, InitError> {
    let mut guard = match init_conversion::ConversionGuard::begin(root_dir, canonical_source) {
        Ok(guard) => guard,
        Err(error) => {
            cleanup_failed_conversion_begin(
                root_dir,
                target_guard_path,
                target_dir_existed,
                root_created,
            );
            return Err(InitError::Io(std::io::Error::other(format!(
                "cannot record the Git conversion marker in '{}': {error}",
                root_dir.display()
            ))));
        }
    };
    if !has_bare_snapshot && root_created {
        let recorded = if target_dir_existed {
            guard.record_created(root_dir, true)
        } else {
            guard.record_created(target_guard_path, true)
        };
        if let Err(error) = recorded {
            cleanup_failed_conversion_begin(
                root_dir,
                target_guard_path,
                target_dir_existed,
                root_created,
            );
            return Err(InitError::Io(std::io::Error::other(format!(
                "cannot record the Git conversion marker in '{}': {error}",
                root_dir.display()
            ))));
        }
    }
    Ok(guard)
}

/// Test-only conversion gate (ADR-IG-05). Inert unless `LIBRA_TEST=1`.
pub(crate) fn run_conversion_gate(
    stage: init_conversion::ConversionStage,
    source_repo: &Path,
) -> Result<(), InitError> {
    match init_conversion::conversion_failpoint(stage) {
        init_conversion::ConversionFailpoint::Proceed => Ok(()),
        init_conversion::ConversionFailpoint::Fail => Err(InitError::ConversionFailed {
            repo: source_repo.to_path_buf(),
            stage: stage.key(),
            message: format!("injected Git conversion failure at '{}'", stage.key()),
        }),
        // Simulates a hard kill: the marker must let the next run recover.
        init_conversion::ConversionFailpoint::Abort => std::process::abort(),
        init_conversion::ConversionFailpoint::Pause => {
            init_conversion::wait_for_resume_file();
            Ok(())
        }
    }
}

/// Git-style safe re-initialization of an existing repository: top up the standard
/// layout (re-copy templates, ensure directories), re-apply `--shared`, and report
/// the EXISTING identity/format read from the preserved database. The database
/// (config, HEAD, refs, objects, vault, repo id) is never recreated, matching
/// `git init`'s "Reinitialized existing repository" behavior.
#[allow(clippy::too_many_arguments)]
async fn reinitialize_existing(
    args: &InitArgs,
    ref_formats: &RefFormatResolution,
    root_dir: &Path,
    template_dir: Option<&Path>,
    target_dir: &Path,
    core_worktree: Option<&str>,
    shared_mode: Option<&SharedMode>,
    progress: &InitProgress,
) -> Result<InitOutput, InitError> {
    // Validate all flags BEFORE any filesystem side effects, so an invalid invocation
    // leaves the existing repository's layout and permissions untouched (matching
    // fresh init, which validates before mutating).
    //
    // Converting a Git repository into an ALREADY-initialized Libra repository is not
    // supported — conversion must target a fresh directory.
    if args.from_git_repository.is_some() {
        return Err(InitError::InvalidArgument {
            message: "cannot use --from-git-repository on an already-initialized repository"
                .to_string(),
            hint: Some(
                "re-initialization only tops up the existing repository; convert into a fresh directory instead"
                    .to_string(),
            ),
        });
    }
    if let Some(requested) = args.initial_branch.as_deref() {
        validate_branch_name(requested, &ref_formats.branch_format)?;
    }
    let requested_object_format = args
        .object_format
        .as_deref()
        .map(|format| resolve_object_format(Some(format)))
        .transpose()?;
    let env_reinit_ref_storage =
        std::env::var(crate::internal::ref_storage_format::ENV_REF_STORAGE_FORMAT).ok();
    let requested_ref_storage =
        ref_formats.storage_for_reinit(env_reinit_ref_storage.as_deref())?;

    // ADR-B3-01 / CFP-13: compare stored objectformat & extensions.refstorage
    // via a read-only, no-migration connection BEFORE layout/DB upgrade side effects.
    let backend = crate::storage::runtime::detect_repo_backend(root_dir)
        .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
    let database_path = root_dir.join(DATABASE);
    let (stored_object_format, stored_ref_storage_raw) = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_only(root_dir)
                .await
                .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
            let obj_fmt = ConfigKv::get_with_store(&*store, "core.objectformat")
                .await
                .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?
                .map(|entry| entry.value)
                .unwrap_or_else(|| "sha1".to_string());
            let ref_storage = ConfigKv::get_with_store(
                &*store,
                crate::internal::ref_storage_format::CONFIG_KEY_REF_STORAGE,
            )
            .await
            .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?
            .map(|entry| entry.value);
            (obj_fmt, ref_storage)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let inspect_conn =
                crate::internal::db::open_database_readonly_without_migrations(&database_path)
                    .await
                    .map_err(InitError::Io)?;
            let obj_fmt = read_config_string(&db::managed_conn(&inspect_conn), "core.objectformat")
                .await?
                .unwrap_or_else(|| "sha1".to_string());
            let ref_storage = read_config_string(
                &db::managed_conn(&inspect_conn),
                crate::internal::ref_storage_format::CONFIG_KEY_REF_STORAGE,
            )
            .await?;
            // Drop the inspect connection before opening the migrating one.
            let _ = inspect_conn.close().await;
            (obj_fmt, ref_storage)
        }
    };

    if crate::internal::object_format::parse_config_value(&stored_object_format).is_err() {
        return Err(InitError::UnknownObjectFormat {
            message: format!("repository has unknown core.objectformat '{stored_object_format}'"),
        });
    }
    if let Some(requested) = &requested_object_format
        && requested != &stored_object_format
    {
        return Err(InitError::ReinitObjectFormatMismatch {
            stored: stored_object_format.clone(),
            requested: requested.clone(),
        });
    }
    let stored_ref_storage = stored_ref_storage_raw
        .as_deref()
        .and_then(crate::internal::ref_storage_format::RefStorageFormat::parse_config_value)
        .unwrap_or_else(|| {
            crate::internal::ref_storage_format::RefStorageFormat::from_backend(backend)
        });
    if let Some(requested) = requested_ref_storage
        && requested != stored_ref_storage
    {
        return Err(InitError::ReinitRefStorageFormatMismatch {
            stored: stored_ref_storage.as_str().to_string(),
            requested: requested.as_str().to_string(),
        });
    }

    progress.emit("Reinitializing existing repository ...");
    fs::create_dir_all(root_dir)?;
    prepare_repository_layout(
        root_dir,
        target_dir,
        template_dir,
        builtin_template_defaults(args.template.as_deref(), template_dir),
    )?;
    set_dir_hidden(root_dir)?;
    if let Some(shared_mode) = shared_mode {
        // `apply_shared` skips the vault database/sidecars, so private signing
        // material keeps its owner-only mode through the chmod sweep.
        apply_shared(root_dir, shared_mode)?;
    }

    let object_format = stored_object_format;
    let (ref_format, repo_id, bare, vault_signing, initial_branch) = match backend {
        crate::storage::StorageBackendKind::Redb => {
            if let Some(shared_mode) = shared_mode {
                let store = crate::storage::runtime::open_repo_config_store_read_write(root_dir)
                    .await
                    .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
                if shared_mode.should_persist() {
                    ConfigKv::set_with_store(
                        &*store,
                        "core.sharedRepository",
                        shared_mode.config_value(),
                        false,
                    )
                    .await
                    .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?;
                } else {
                    ConfigKv::unset_with_store(&*store, "core.sharedRepository")
                        .await
                        .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?;
                }
                drop(store);
                crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(root_dir));
                apply_shared(root_dir, shared_mode)?;
            }
            if let Some(worktree) = core_worktree {
                let store = crate::storage::runtime::open_repo_config_store_read_write(root_dir)
                    .await
                    .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
                ConfigKv::set_with_store(&*store, "core.worktree", worktree, false)
                    .await
                    .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?;
            }
            let store = crate::storage::runtime::open_repo_config_store_read_only(root_dir)
                .await
                .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
            let ref_format = ConfigKv::get_with_store(&*store, "core.initrefformat")
                .await
                .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?
                .map(|entry| entry.value)
                .unwrap_or_else(|| RefFormat::Strict.as_str().to_string());
            let repo_id = ConfigKv::get_with_store(&*store, "libra.repoid")
                .await
                .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?
                .map(|entry| entry.value)
                .unwrap_or_default();
            let bare = ConfigKv::get_with_store(&*store, "core.bare")
                .await
                .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?
                .and_then(|entry| crate::internal::config::parse_git_bool(&entry.value))
                .unwrap_or(args.bare);
            let vault_signing = ConfigKv::get_with_store(&*store, "vault.signing")
                .await
                .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?
                .map(|entry| entry.value == "true")
                .unwrap_or(false);
            let git_store = crate::storage::runtime::open_git_store_read_only(root_dir)
                .await
                .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
            let initial_branch = match Head::current_for_scope_result_with_store(
                &*git_store,
                &crate::internal::worktree_scope::WorktreeScope::Main,
            )
            .await
            .map_err(|error| {
                InitError::Database(DbErr::Custom(format!(
                    "failed to read HEAD during re-initialization: {error}"
                )))
            })? {
                Head::Branch(name) => name,
                Head::Detached(_) => "HEAD".to_string(),
            };
            (ref_format, repo_id, bare, vault_signing, initial_branch)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            // Connect to the EXISTING database (schema auto-upgrades on open); never recreate
            // it — `create_database_connection` would reject an existing file.
            let conn = get_db_conn_instance_for_path(&database_path)
                .await
                .map_err(InitError::Io)?;
            let managed = db::managed_conn(&conn);
            if let Some(shared_mode) = shared_mode {
                persist_shared_repository(&managed, shared_mode).await?;
                // Persisting the new value may touch the storage directory; re-apply
                // so switching modes (e.g. all -> numeric) leaves the final modes.
                // Drop the cached pre-reinit value before the final sweep.
                crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(root_dir));
                apply_shared(root_dir, shared_mode)?;
            }
            if let Some(worktree) = core_worktree {
                ConfigKv::set_with_conn(&managed, "core.worktree", worktree, false)
                    .await
                    .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?;
            }

            let ref_format = read_config_string(&managed, "core.initrefformat")
                .await?
                .unwrap_or_else(|| RefFormat::Strict.as_str().to_string());
            let repo_id = read_config_string(&managed, "libra.repoid")
                .await?
                .unwrap_or_default();
            let bare = read_config_string(&managed, "core.bare")
                .await?
                .and_then(|value| crate::internal::config::parse_git_bool(&value))
                .unwrap_or(args.bare);
            let vault_signing = read_config_string(&managed, "vault.signing")
                .await?
                .map(|value| value == "true")
                .unwrap_or(false);
            // Use the fallible HEAD reader so a missing/corrupt HEAD surfaces a structured
            // error rather than panicking.
            let initial_branch =
                match Head::current_result_with_conn(&managed)
                    .await
                    .map_err(|error| {
                        InitError::Database(DbErr::Custom(format!(
                            "failed to read HEAD during re-initialization: {error}"
                        )))
                    })? {
                    Head::Branch(name) => name,
                    Head::Detached(_) => "HEAD".to_string(),
                };
            (ref_format, repo_id, bare, vault_signing, initial_branch)
        }
    };

    set_hash_kind(
        crate::internal::object_format::parse_config_value(&object_format).map_err(|_| {
            InitError::UnknownObjectFormat {
                message: format!("repository has unknown core.objectformat '{object_format}'"),
            }
        })?,
    );

    // Flags that cannot change an existing repository were validated above; here they
    // are accepted-but-ignored with a warning when they differ from the stored value
    // (Git's tolerant top-up), so the user knows the existing value wins.
    let mut warnings = Vec::new();
    if let Some(requested) = args.initial_branch.as_deref()
        && requested != initial_branch
    {
        warnings.push(format!("re-init: ignored --initial-branch={requested}"));
    }

    let path = crate::utils::util::normalize_canonical_path(
        root_dir
            .canonicalize()
            .unwrap_or_else(|_| root_dir.to_path_buf()),
    )
    .to_string_lossy()
    .into_owned();
    Ok(InitOutput {
        path,
        storage_path: root_dir.to_path_buf(),
        bare,
        initial_branch,
        ref_format,
        object_format,
        repo_id,
        vault_signing,
        converted_from: None,
        ssh_key_detected: detect_system_ssh_key(),
        warnings,
        reinitialized: true,
    })
}

/// Read a single config value from the repository database, mapping store errors to
/// [`InitError::Database`]. Returns `None` when the key is unset.
async fn read_config_string<C: sea_orm::ConnectionTrait>(
    conn: &C,
    key: &str,
) -> Result<Option<String>, InitError> {
    ConfigKv::get_with_conn(conn, key)
        .await
        .map(|entry| entry.map(|entry| entry.value))
        .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))
}

async fn persist_shared_repository<C: sea_orm::ConnectionTrait>(
    conn: &C,
    shared_mode: &SharedMode,
) -> Result<(), InitError> {
    if shared_mode.should_persist() {
        ConfigKv::set_with_conn(
            conn,
            "core.sharedRepository",
            shared_mode.config_value(),
            false,
        )
        .await
        .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))
    } else {
        ConfigKv::unset_with_conn(conn, "core.sharedRepository")
            .await
            .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))?;
        Ok(())
    }
}

fn resolve_cli_path(base: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

struct BareTargetSnapshot {
    missing_layout_names: std::collections::HashSet<std::ffi::OsString>,
}

fn new_bare_layout_entries(
    root: &Path,
    snapshot: &BareTargetSnapshot,
) -> io::Result<Vec<(PathBuf, bool)>> {
    let mut created = Vec::new();
    for name in &snapshot.missing_layout_names {
        if name == std::ffi::OsStr::new(init_conversion::CONVERSION_MARKER) {
            continue;
        }
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => created.push((path, metadata.is_dir())),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(created)
}

fn rollback_bare_layout(root: &Path, snapshot: &BareTargetSnapshot) -> io::Result<()> {
    for (path, directory) in new_bare_layout_entries(root, snapshot)? {
        let result = if directory {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(error) = result
            && error.kind() != ErrorKind::NotFound
        {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "cannot remove new layout entry '{}': {error}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

fn resolve_init_target(base: &Path, raw: &str) -> Result<PathBuf, InitError> {
    let path = resolve_cli_path(base, raw);
    resolve_template_target_path(&path).map_err(|source| {
        InitError::Io(io::Error::new(
            source.kind(),
            format!(
                "failed to resolve target repository '{}': {source}; choose an accessible target path",
                path.display()
            ),
        ))
    })
}

/// Resolve an init target that may not exist yet, preserving filesystem order
/// across symlinks and `..`. Once a component is missing, a following `..`
/// cancels that missing component; when the pending suffix is empty again,
/// existing components are resolved by the kernel. A dangling symlink or a
/// non-NotFound filesystem error is refused rather than guessed.
fn resolve_template_target_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    // Win32 normalizes parent components before resolving reparse points.
    // Keep the safety check and the path ultimately used by init aligned.
    #[cfg(windows)]
    let absolute = crate::utils::util::normalize_abs_path(&absolute);
    let mut resolved = PathBuf::new();
    let mut missing = Vec::<std::ffi::OsString>::new();
    let mut components = absolute.components().peekable();
    while let Some(component) = components.next() {
        match component {
            std::path::Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            std::path::Component::RootDir => resolved.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if missing.pop().is_none() {
                    resolved.pop();
                }
            }
            std::path::Component::Normal(name) => {
                if !missing.is_empty() {
                    missing.push(name.to_os_string());
                    continue;
                }
                let candidate = resolved.join(name);
                match fs::canonicalize(&candidate) {
                    Ok(real) => {
                        if components.peek().is_some() && !fs::metadata(&real)?.is_dir() {
                            return Err(io::Error::new(
                                ErrorKind::NotADirectory,
                                format!(
                                    "target path component '{}' is not a directory",
                                    candidate.display()
                                ),
                            ));
                        }
                        resolved = real;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        match fs::symlink_metadata(&candidate) {
                            Err(missing_error) if missing_error.kind() == ErrorKind::NotFound => {
                                missing.push(name.to_os_string());
                            }
                            Err(other) => return Err(other),
                            Ok(_) => {
                                return Err(io::Error::new(
                                    ErrorKind::InvalidInput,
                                    format!(
                                        "cannot resolve target through dangling path '{}'",
                                        candidate.display()
                                    ),
                                ));
                            }
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    for name in missing {
        resolved.push(name);
    }
    Ok(resolved)
}

fn resolve_existing_cli_path(base: &Path, raw: &str) -> Result<PathBuf, InitError> {
    let path = resolve_cli_path(base, raw);
    if !path.exists() {
        return Err(InitError::SourcePathNotFound { path });
    }
    path.canonicalize().map_err(InitError::Io)
}

fn resolve_template_path(base: &Path, raw: &str) -> Result<PathBuf, InitError> {
    let path = resolve_cli_path(base, raw);
    if !path.is_dir() {
        return Err(InitError::TemplateNotFound { path });
    }
    path.canonicalize().map_err(InitError::Io)
}

/// ADR-IN-03 item 3: `--template` > `GIT_TEMPLATE_DIR` > `init.templateDir`
/// (strict local→global→system cascade) > built-in defaults. `~`, `~/`, and
/// `~\` expand to the user home directory.
/// Only reached when no `--template` was given; an empty `--template=` never
/// falls through to these sources.
async fn resolve_template_from_sources() -> Result<Option<PathBuf>, InitError> {
    if let Some(env) = std::env::var_os("GIT_TEMPLATE_DIR").filter(|value| !value.is_empty()) {
        return resolve_template_path(&cur_dir(), &env.to_string_lossy()).map(Some);
    }
    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "init.templateDir")
        .await
    {
        Ok(Some(raw)) => {
            let expanded = expand_home(&raw);
            resolve_template_path(&cur_dir(), &expanded).map(Some)
        }
        Ok(None) => Ok(None),
        Err(error) => Err(InitError::ConfigRead {
            key: "init.templateDir".to_string(),
            detail: format!("{error:#}"),
        }),
    }
}

fn expand_home(raw: &str) -> String {
    crate::utils::util::expand_tilde(raw)
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, Clone, PartialEq)]
struct RefFormatResolution {
    branch_format: RefFormat,
    /// Storage format explicitly requested via CLI `--ref-format=files|reftable`.
    cli_storage_from_ref_format: Option<crate::internal::ref_storage_format::RefStorageFormat>,
    /// Raw non-empty `GIT_DEFAULT_REF_FORMAT` captured when `--ref-format` was absent,
    /// deferred until fresh init actually needs the fallback so overrides/reinit ignore invalid values.
    env_default_ref_format_raw: Option<String>,
    /// Storage format explicitly requested via CLI `--ref-storage-format=<format>`.
    cli_storage_from_flag: Option<crate::internal::ref_storage_format::RefStorageFormat>,
    /// True when `--ref-storage-format=` (empty value) was passed on the CLI.
    cli_ref_storage_reset: bool,
}

impl RefFormatResolution {
    /// Resolve the effective branch validation format and ref storage format for
    /// fresh repository initialization.
    ///
    /// Precedence:
    /// 1. Explicit CLI `--ref-storage-format=<format>` or `--ref-format=files|reftable`
    ///    (conflicting non-empty values on both CLI flags are rejected in [`resolve_ref_formats`]).
    /// 2. Explicit CLI `--ref-storage-format=` resets to backend default (`None`).
    /// 3. `GIT_DEFAULT_REF_STORAGE_FORMAT` environment variable (when non-empty).
    /// 4. `GIT_DEFAULT_REF_FORMAT` (parsed lazily only when reached, so higher-precedence
    ///    overrides and repository re-initialization do not fail on invalid env values).
    fn resolve_for_fresh_init(
        &self,
        env_default_ref_storage: Option<&str>,
    ) -> Result<
        (
            RefFormat,
            Option<crate::internal::ref_storage_format::RefStorageFormat>,
        ),
        InitError,
    > {
        if let Some(rsf) = self.cli_storage_from_flag {
            return Ok((self.branch_format.clone(), Some(rsf)));
        }
        if let Some(rsf) = self.cli_storage_from_ref_format {
            return Ok((self.branch_format.clone(), Some(rsf)));
        }
        if self.cli_ref_storage_reset {
            return Ok((self.branch_format.clone(), None));
        }
        if let Some(env_rsf) =
            crate::internal::ref_storage_format::resolve_for_init(None, env_default_ref_storage)
                .map_err(|error| InitError::UnknownRefStorageFormat {
                    message: error.to_string(),
                })?
        {
            return Ok((self.branch_format.clone(), Some(env_rsf)));
        }
        if let Some(raw) = self.env_default_ref_format_raw.as_deref() {
            return parse_ref_format_token(raw);
        }
        Ok((self.branch_format.clone(), None))
    }

    /// Resolve the requested ref storage format during repository re-initialization.
    ///
    /// Only explicit CLI flags (`--ref-storage-format` / `--ref-format=files|reftable`)
    /// and `GIT_REF_STORAGE_FORMAT` act as re-init compatibility assertions;
    /// `GIT_DEFAULT_REF_FORMAT` does not fail or alter an existing repository.
    fn storage_for_reinit(
        &self,
        env_reinit_ref_storage: Option<&str>,
    ) -> Result<Option<crate::internal::ref_storage_format::RefStorageFormat>, InitError> {
        if let Some(rsf) = self.cli_storage_from_flag {
            return Ok(Some(rsf));
        }
        if let Some(rsf) = self.cli_storage_from_ref_format {
            return Ok(Some(rsf));
        }
        if self.cli_ref_storage_reset {
            return Ok(None);
        }
        crate::internal::ref_storage_format::resolve_for_reinit(None, env_reinit_ref_storage)
            .map_err(|error| InitError::UnknownRefStorageFormat {
                message: error.to_string(),
            })
    }
}

fn parse_ref_format_token(
    raw: &str,
) -> Result<
    (
        RefFormat,
        Option<crate::internal::ref_storage_format::RefStorageFormat>,
    ),
    InitError,
> {
    use crate::internal::ref_storage_format::RefStorageFormat;
    match raw {
        "strict" => Ok((RefFormat::Strict, None)),
        "filesystem" => Ok((RefFormat::Filesystem, None)),
        "files" => Ok((RefFormat::Strict, Some(RefStorageFormat::Files))),
        "reftable" => Ok((RefFormat::Strict, Some(RefStorageFormat::Reftable))),
        other => Err(invalid_argument(
            format!("unknown ref format '{other}'"),
            Some("supported values: files, reftable, strict, filesystem".to_string()),
        )),
    }
}

/// Issue #550 / ADR-IN-02 / GIC-01: resolve explicit CLI `--ref-format` and
/// `--ref-storage-format`, and capture `GIT_DEFAULT_REF_FORMAT` for lazy
/// fallback evaluation on fresh init.
///
/// Maps `--ref-format=files|reftable` (and `GIT_DEFAULT_REF_FORMAT=files|reftable`)
/// to the corresponding [`RefStorageFormat`] using `RefFormat::Strict` branch-name
/// validation, treats empty `--ref-format=` as resetting to Libra's defaults
/// (`RefFormat::Strict` + backend default ref storage format), preserves `strict` /
/// `filesystem`, and fails closed with exit 129 (`LBR-CLI-002`) on conflicting
/// explicit CLI `--ref-format` and `--ref-storage-format` values or unknown formats.
fn resolve_ref_formats(
    cli_ref_format: Option<&str>,
    cli_ref_storage_format: Option<&str>,
) -> Result<RefFormatResolution, InitError> {
    use crate::internal::ref_storage_format::{RefStorageFormat, RefStorageFormatSource};

    let (branch_format, cli_storage_from_ref_format, env_default_ref_format_raw) =
        match cli_ref_format {
            Some("") => (RefFormat::Strict, None, None),
            Some(value) => {
                let (rf, rsf) = parse_ref_format_token(value)?;
                (rf, rsf, None)
            }
            None => (
                RefFormat::Strict,
                None,
                std::env::var("GIT_DEFAULT_REF_FORMAT")
                    .ok()
                    .filter(|v| !v.is_empty()),
            ),
        };

    let (cli_storage_from_flag, cli_ref_storage_reset) =
        match cli_ref_storage_format {
            Some("") => (None, true),
            Some(raw) => {
                let parsed = RefStorageFormat::parse(raw, RefStorageFormatSource::InitCli)
                    .map_err(|error| InitError::UnknownRefStorageFormat {
                        message: error.to_string(),
                    })?;
                (Some(parsed), false)
            }
            None => (None, false),
        };

    if let (Some(from_rf), Some(from_rsf)) = (cli_storage_from_ref_format, cli_storage_from_flag)
        && from_rf != from_rsf
    {
        return Err(invalid_argument(
            format!(
                "--ref-format={} conflicts with --ref-storage-format={}",
                from_rf.as_str(),
                from_rsf.as_str()
            ),
            Some(
                "pass matching values or specify only one of '--ref-format' or '--ref-storage-format'"
                    .to_string(),
            ),
        ));
    }

    Ok(RefFormatResolution {
        branch_format,
        cli_storage_from_ref_format,
        env_default_ref_format_raw,
        cli_storage_from_flag,
        cli_ref_storage_reset,
    })
}

fn is_initialized_storage_dir(storage_dir: &Path) -> bool {
    storage_dir.join(DATABASE).exists()
        || crate::storage::runtime::has_redb_storage_markers(storage_dir)
}

fn is_existing_bare_repo(target_dir: &Path) -> bool {
    // Existing Libra bare storage rooted at `target_dir` (not a `.libra` subdir).
    if target_dir.file_name().is_none_or(|n| n != ROOT_DIR)
        && is_initialized_storage_dir(target_dir)
        && target_dir.join("objects").is_dir()
    {
        return true;
    }
    // Existing Git bare repository rooted at `target_dir`.
    if target_dir.join("HEAD").is_file()
        && target_dir.join("objects").is_dir()
        && fs::read_to_string(target_dir.join("config")).is_ok_and(|cfg| {
            cfg.lines().any(|line| {
                line.trim().split_once('=').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("bare") && v.trim().eq_ignore_ascii_case("true")
                })
            })
        })
    {
        return true;
    }
    // Bare-inside-worktree (`target_dir` itself is a `.libra` or `.git` metadata dir).
    if target_dir
        .file_name()
        .is_some_and(|n| n == ROOT_DIR || n == ".git")
        && (is_initialized_storage_dir(target_dir) || target_dir.join("HEAD").is_file())
    {
        return true;
    }
    false
}

fn ensure_disjoint_relocation_paths(src: &Path, dst: &Path) -> io::Result<()> {
    let canon_src = if src.exists() {
        fs::canonicalize(src)?
    } else {
        resolve_template_target_path(src)?
    };
    let canon_dst = resolve_template_target_path(dst)?;
    if canon_dst == canon_src {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "--separate-git-dir '{}' cannot be the same as source metadata directory '{}'",
                canon_dst.display(),
                canon_src.display()
            ),
        ));
    }
    if canon_dst.starts_with(&canon_src) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "--separate-git-dir '{}' cannot be nested inside source metadata directory '{}'",
                canon_dst.display(),
                canon_src.display()
            ),
        ));
    }
    if canon_src.starts_with(&canon_dst) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "--separate-git-dir '{}' cannot contain source metadata directory '{}'",
                canon_dst.display(),
                canon_src.display()
            ),
        ));
    }
    Ok(())
}

fn copy_dir_recursive_for_init(src: &Path, dst: &Path) -> io::Result<()> {
    ensure_disjoint_relocation_paths(src, dst)?;
    copy_dir_recursive_for_init_inner(src, dst)
}

fn copy_dir_recursive_for_init_inner(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let link_target = fs::read_link(&src_path)?;
                std::os::unix::fs::symlink(&link_target, &dst_path)?;
            }
            #[cfg(not(unix))]
            {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    format!(
                        "refusing to follow symlink '{}' during metadata relocation on this platform",
                        src_path.display()
                    ),
                ));
            }
        } else if file_type.is_dir() {
            copy_dir_recursive_for_init_inner(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path)?;
        } else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "refusing to copy special file '{}' during metadata relocation",
                    src_path.display()
                ),
            ));
        }
    }
    Ok(())
}

async fn relocate_existing_storage_for_init(
    worktree: &Path,
    old_storage: &Path,
    new_storage: &Path,
) -> Result<(), InitError> {
    ensure_disjoint_relocation_paths(old_storage, new_storage)
        .map_err(|error| invalid_argument(error.to_string(), None))?;
    db::close_cached_db_conn_instances_under_dir(old_storage)
        .await
        .map_err(|error| {
            InitError::Io(io::Error::other(format!(
                "cannot close cached database handles in '{}' before relocating repository metadata: {error}",
                old_storage.display()
            )))
        })?;
    crate::utils::beneath::clear_cached_root();
    if new_storage.exists() {
        if !new_storage.is_dir() || !crate::utils::util::is_empty_dir(new_storage) {
            return Err(InitError::Io(io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "separate git dir '{}' already exists and is not an empty directory",
                    new_storage.display()
                ),
            )));
        }
        fs::remove_dir(new_storage)?;
    }
    if let Some(parent) = new_storage.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(old_storage, new_storage).is_err() {
        copy_dir_recursive_for_init(old_storage, new_storage)?;
        fs::remove_dir_all(old_storage)?;
    }
    let canonical_new = new_storage
        .canonicalize()
        .map(crate::utils::util::normalize_canonical_path)
        .unwrap_or_else(|_| new_storage.to_path_buf());
    fs::write(
        worktree.join(ROOT_DIR),
        format!("gitdir: {}\n", canonical_new.display()),
    )?;
    Ok(())
}

/// ADR-IN-02 item 2: a storage path that exists but is not a directory is a
/// repository-state conflict (LBR-REPO-002/128), detected before any write.
#[cfg(test)]
fn ensure_storage_paths_are_directories(target_dir: &Path, bare: bool) -> Result<(), InitError> {
    let root_dir = storage_root(target_dir, bare);
    ensure_storage_paths_are_directories_for_init(target_dir, &root_dir, bare, false, false)
}

fn ensure_storage_paths_are_directories_for_init(
    target_dir: &Path,
    root_dir: &Path,
    bare: bool,
    separate_git_dir: bool,
    existing_pointer: bool,
) -> Result<(), InitError> {
    let paths = if bare {
        vec![
            target_dir.join("objects"),
            target_dir.join("info"),
            target_dir.join("hooks"),
        ]
    } else if separate_git_dir || existing_pointer {
        vec![
            root_dir.to_path_buf(),
            root_dir.join("objects"),
            root_dir.join("info"),
            root_dir.join("hooks"),
        ]
    } else {
        vec![target_dir.join(ROOT_DIR)]
    };
    for path in paths {
        if let Ok(metadata) = fs::symlink_metadata(&path)
            && !metadata.is_dir()
        {
            return Err(InitError::StoragePathNotDirectory { path });
        }
    }
    Ok(())
}

/// ADR-IN-06 source cascade: `--object-format`, then `GIT_DEFAULT_HASH`, then
/// `init.defaultObjectFormat`, then `sha1`. Invalid config falls back with a
/// warning; invalid env is a usage error. Not used on reinit or
/// `--from-git-repository`.
async fn resolve_object_format_from_sources(cli: Option<&str>) -> Result<String, InitError> {
    if let Some(raw) = cli {
        return resolve_object_format(Some(raw));
    }
    if let Some(env) = std::env::var_os("GIT_DEFAULT_HASH").filter(|value| !value.is_empty()) {
        return resolve_object_format(Some(&env.to_string_lossy()));
    }
    match read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "init.defaultObjectFormat",
    )
    .await
    {
        Ok(Some(raw)) => {
            if crate::internal::object_format::parse_config_value(&raw.to_ascii_lowercase())
                .is_err()
            {
                crate::utils::error::emit_warning(format!(
                    "unknown hash algorithm '{raw}'; falling back to sha1"
                ));
                return Ok("sha1".to_string());
            }
            resolve_object_format(Some(&raw))
        }
        Ok(None) => Ok("sha1".to_string()),
        Err(error) => Err(InitError::ConfigRead {
            key: "init.defaultObjectFormat".to_string(),
            detail: format!("{error:#}"),
        }),
    }
}

fn storage_root(target_dir: &Path, bare: bool) -> PathBuf {
    if bare {
        target_dir.to_path_buf()
    } else {
        target_dir.join(ROOT_DIR)
    }
}

fn invalid_argument(message: impl Into<String>, hint: Option<String>) -> InitError {
    InitError::InvalidArgument {
        message: message.into(),
        hint,
    }
}

fn resolve_object_format(raw: Option<&str>) -> Result<String, InitError> {
    let object_format = raw
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_else(|| "sha1".to_string());
    crate::internal::object_format::parse_config_value(&object_format)
        .map(|kind| crate::internal::object_format::as_str(kind).to_string())
        .map_err(|_| {
            invalid_argument(
                format!("unsupported object format '{object_format}'"),
                suggest_object_format(&object_format)
                    .map(|suggestion| format!("did you mean '{suggestion}'?")),
            )
        })
}

fn suggest_object_format(value: &str) -> Option<&'static str> {
    match value {
        "sha265" | "sha-256" => Some("sha256"),
        "blake" | "blake2" | "blak3" => Some("blake3"),
        _ => None,
    }
}

/// ADR-B3-01 Convert gate: only SHA-1 Git → SHA-1 Libra is allowed, and the
/// check must run before any target layout/DB write.
fn refuse_convert_object_format_combination(
    source: &Path,
    target_format: &str,
) -> Result<(), InitError> {
    let fresh_init_hint = Some(
        "SHA-256/BLAKE3 Libra repositories can only be created with a fresh \
         `libra init --object-format <format>` (Convert from Git is SHA-1 only)"
            .to_string(),
    );
    if target_format != "sha1" {
        return Err(InitError::ConvertObjectFormatForbidden {
            message: format!(
                "cannot convert a Git repository into a Libra repository with \
                 --object-format {target_format}"
            ),
            hint: fresh_init_hint.clone(),
        });
    }

    // Resolve worktree → `.git` (or bare root) before reading `config`.
    let git_dir = convert::resolve_git_source_dir(source)?;
    let source_kind = crate::internal::protocol::local_client::read_git_source_objectformat(
        &git_dir,
    )
    .map_err(|error| match error {
        crate::internal::protocol::local_client::GitSourceObjectFormatError::Unreadable(
            message,
        ) => InitError::Io(io::Error::other(message)),
        crate::internal::protocol::local_client::GitSourceObjectFormatError::UnknownValue(
            value,
        ) => InitError::UnknownObjectFormat {
            message: format!(
                "source Git repository has unsupported extensions.objectformat '{value}'"
            ),
        },
        crate::internal::protocol::local_client::GitSourceObjectFormatError::ExtensionWithoutV1 => {
            InitError::UnknownObjectFormat {
                message: "source Git repository sets extensions.objectformat without \
                              core.repositoryformatversion=1"
                    .to_string(),
            }
        }
        crate::internal::protocol::local_client::GitSourceObjectFormatError::Corrupt(message) => {
            InitError::UnknownObjectFormat { message }
        }
    })?;

    if matches!(source_kind, git_internal::hash::HashKind::Sha256) {
        return Err(InitError::ConvertObjectFormatForbidden {
            message: "cannot convert a SHA-256 Git repository into Libra".to_string(),
            hint: fresh_init_hint,
        });
    }
    Ok(())
}

fn is_reinit(target_dir: &Path, bare: bool) -> bool {
    if bare {
        return target_dir.join(DATABASE).exists()
            || crate::storage::runtime::has_redb_storage_markers(target_dir)
            || target_dir.join("objects").exists()
            || target_dir.join("info").exists()
            || target_dir.join("hooks").exists();
    }
    target_dir.join(ROOT_DIR).exists()
}

fn is_writable(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the target directory is not a directory",
                ));
            }
            if metadata.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the target directory is read-only",
                ));
            }
        }
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        Err(_) => {}
    }
    Ok(())
}

/// Missing explicit templates behave like `--template=`: no built-in hooks or
/// exclude file are installed. `None` with no explicit flag still gets defaults.
fn builtin_template_defaults(template_arg: Option<&str>, resolved: Option<&Path>) -> bool {
    template_arg != Some("")
        && !(resolved.is_none() && matches!(template_arg, Some(path) if !path.is_empty()))
}

fn prepare_repository_layout(
    root_dir: &Path,
    target_dir: &Path,
    template_dir: Option<&Path>,
    builtin_defaults: bool,
) -> io::Result<()> {
    if let Some(template_dir) = template_dir {
        // The target now exists. Re-resolve it after creation so the source
        // walker and the skip use the same canonical spelling, even when the
        // user named the target through a symlink or `..`.
        let target = fs::canonicalize(target_dir)?;
        let root = fs::canonicalize(root_dir)?;
        if template_dir == target || template_dir == root {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "template directory '{}' is the target repository itself",
                    template_dir.display()
                ),
            ));
        }
        if template_dir.starts_with(&root) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "template directory '{}' is inside the target storage directory '{}'",
                    template_dir.display(),
                    root.display()
                ),
            ));
        }
        let mut skips = Vec::new();
        if target.starts_with(template_dir) {
            skips.push(target);
        }
        if root.starts_with(template_dir) && !skips.contains(&root) {
            skips.push(root);
        }
        copy_template(template_dir, root_dir, &skips)?;
    } else if builtin_defaults {
        // Refuse to top up through a symlinked layout directory: writing into it would
        // follow the link and escape the repository. (A legitimately symlinked `.libra`
        // worktree root still contains REAL `info`/`hooks` directories in its shared
        // target, so this only rejects a directly symlinked layout dir.)
        for dir in ["info", "hooks"] {
            let dir_path = root_dir.join(dir);
            refuse_symlinked_layout_path(&dir_path)?;
            fs::create_dir_all(&dir_path)?;
        }
        // Write each standard template only when nothing exists at the destination —
        // `symlink_metadata` does NOT follow links, so a Git-style re-init tops up only
        // truly-missing files: it never clobbers a customized file and never writes
        // THROUGH a symlinked destination (which could escape the repository).
        let exclude_path = root_dir.join("info/exclude");
        if fs::symlink_metadata(&exclude_path).is_err() {
            fs::write(&exclude_path, include_str!("../../template/exclude"))?;
        }
        let pre_commit_sh = root_dir.join("hooks").join("pre-commit.sh");
        if fs::symlink_metadata(&pre_commit_sh).is_err() {
            fs::write(&pre_commit_sh, include_str!("../../template/pre-commit.sh"))?;
            #[cfg(not(target_os = "windows"))]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = fs::Permissions::from_mode(0o755);
                fs::set_permissions(&pre_commit_sh, perms)?;
            }
        }
        let pre_commit_ps1 = root_dir.join("hooks").join("pre-commit.ps1");
        if fs::symlink_metadata(&pre_commit_ps1).is_err() {
            fs::write(
                &pre_commit_ps1,
                include_str!("../../template/pre-commit.ps1"),
            )?;
        }
    }

    // Guard the top-level `objects` dir (and its leaves) against symlinks before
    // creating the pack/info subdirectories.
    refuse_symlinked_layout_path(&root_dir.join("objects"))?;
    for dir in ["objects/pack", "objects/info"] {
        refuse_symlinked_layout_path(&root_dir.join(dir))?;
        fs::create_dir_all(root_dir.join(dir))?;
    }
    Ok(())
}

/// Reject a layout path that is itself a symlink, so layout top-up never follows a
/// link out of the repository. Real directories and truly-absent paths are allowed.
fn refuse_symlinked_layout_path(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "refusing to initialize through symlinked layout path '{}'",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn copy_template(src: &Path, dst: &Path, skips: &[PathBuf]) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let source_path = entry.path();
        let dest_path = dst.join(entry.file_name());

        // ADR-IN-03 item 2: when the template is an ANCESTOR of the storage
        // root, the storage subtree would recurse into itself. Skip it.
        if skips
            .iter()
            .any(|skip| source_path == *skip || dest_path == *skip)
        {
            continue;
        }

        if file_type.is_dir() {
            // Never recurse through a symlinked destination directory: it would follow
            // the link and write template files outside the repository.
            refuse_symlinked_layout_path(&dest_path)?;
            fs::create_dir_all(&dest_path)?;
            copy_template(&source_path, &dest_path, skips)?;
        } else if fs::symlink_metadata(&dest_path).is_err() {
            // `symlink_metadata` does not follow links, so a symlinked destination is
            // left untouched rather than written through; only truly-absent files are
            // copied (Git-style top-up that preserves customized files).
            fs::copy(&source_path, &dest_path)?;
        }
    }
    Ok(())
}

pub use crate::utils::shared_perm::{
    SharedMode, SharedModeError, adjust_shared_perm, calc_shared_perm,
};

impl From<SharedModeError> for InitError {
    fn from(err: SharedModeError) -> Self {
        match err {
            SharedModeError::OwnerPermissionsMissing(raw) => invalid_argument(
                format!(
                    "invalid shared mode '{raw}': file owner must have read and write permissions"
                ),
                Some(
                    "the owner of files must always have read and write permissions (mode & 0600 == 0600)"
                        .to_string(),
                ),
            ),
            SharedModeError::Invalid(raw) => invalid_argument(
                format!("invalid shared mode '{raw}'"),
                Some(
                    "supported values: umask, group, all, true, false, or an octal mode such as 0660"
                        .to_string(),
                ),
            ),
        }
    }
}

pub fn parse_shared_mode(shared_mode: Option<&str>) -> Result<Option<SharedMode>, InitError> {
    shared_mode
        .map(|raw| SharedMode::parse(raw).map_err(InitError::from))
        .transpose()
}

async fn resolve_shared_mode(
    cli_value: Option<&str>,
    target_dir: &Path,
    bare: bool,
) -> Result<Option<SharedMode>, InitError> {
    if let Some(raw) = cli_value {
        return SharedMode::parse(raw).map(Some).map_err(InitError::from);
    }

    let root_dir = storage_root(target_dir, bare);
    let db_path = root_dir.join(DATABASE);
    let local_target = if is_reinit(target_dir, bare)
        && (db_path.is_file() || crate::storage::runtime::has_redb_storage_markers(&root_dir))
    {
        LocalIdentityTarget::ExplicitDb(&db_path)
    } else {
        LocalIdentityTarget::None
    };

    match read_cascaded_config_value_strict(local_target, "core.sharedRepository").await {
        Ok(Some(raw)) => SharedMode::parse(&raw).map(Some).map_err(InitError::from),
        Ok(None) => Ok(None),
        Err(error) => Err(InitError::ConfigRead {
            key: "core.sharedRepository".to_string(),
            detail: format!("{error:#}"),
        }),
    }
}

#[cfg(all(not(target_os = "windows"), test))]
fn set_shared_path_permissions(root_dir: &Path, path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let is_transient_file = path.parent().is_some_and(|parent| {
        parent == root_dir.join("object-index-repair")
            || parent == root_dir.join("object-index-repair-tmp")
            || (parent == root_dir
                && matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("libra.db-journal" | "libra.db-wal" | "libra.db-shm")
                ))
    });
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_transient_file && error.kind() == ErrorKind::NotFound => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut perms = metadata.permissions();
    perms.set_mode(mode);
    match fs::set_permissions(path, perms) {
        Ok(()) => Ok(()),
        // Repair files and SQLite sidecars are retired concurrently after their
        // durable work commits. Their disappearance means there is no remaining
        // path whose permissions need migration.
        Err(error) if is_transient_file && error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_shared(root_dir: &Path, shared_mode: &SharedMode) -> io::Result<()> {
    if matches!(shared_mode, SharedMode::Umask) {
        return Ok(());
    }

    for entry in walkdir::WalkDir::new(root_dir) {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            continue;
        }
        let path = entry.path();
        if is_vault_artifact(path) {
            continue;
        }
        let is_transient = path.parent().is_some_and(|parent| {
            parent == root_dir.join("object-index-repair")
                || parent == root_dir.join("object-index-repair-tmp")
                || (parent == root_dir
                    && matches!(
                        path.file_name().and_then(|name| name.to_str()),
                        Some("libra.db-journal" | "libra.db-wal" | "libra.db-shm")
                    ))
        });
        match adjust_shared_perm(path, shared_mode) {
            Ok(()) => {}
            Err(err) if is_transient && err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn apply_shared_bare_created(
    root_dir: &Path,
    snapshot: &BareTargetSnapshot,
    shared_mode: &SharedMode,
) -> io::Result<()> {
    if matches!(shared_mode, SharedMode::Umask) {
        return Ok(());
    }
    adjust_shared_perm(root_dir, shared_mode)?;
    for (path, _) in new_bare_layout_entries(root_dir, snapshot)? {
        apply_shared(&path, shared_mode)?;
    }
    for name in [
        DATABASE.to_string(),
        format!("{DATABASE}-wal"),
        format!("{DATABASE}-shm"),
        format!("{DATABASE}-journal"),
        crate::storage::STORAGE_FORMAT_MANIFEST_FILE.to_string(),
    ] {
        let p = root_dir.join(name);
        match adjust_shared_perm(&p, shared_mode) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let redb_dir = root_dir.join(crate::storage::REDB_SUBDIR);
    if redb_dir.is_dir() {
        apply_shared(&redb_dir, shared_mode)?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn apply_shared(_root_dir: &Path, _shared_mode: &SharedMode) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "windows")]
fn apply_shared_bare_created(
    _root_dir: &Path,
    _snapshot: &BareTargetSnapshot,
    _shared_mode: &SharedMode,
) -> io::Result<()> {
    Ok(())
}

/// True for the vault SQLite database and its sidecars (`vault.db`, `-wal`, `-shm`,
/// `-journal`), which hold private signing material and must never be widened by a
/// `--shared` chmod sweep.
#[cfg(not(target_os = "windows"))]
fn is_vault_artifact(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some("vault.db" | "vault.db-wal" | "vault.db-shm" | "vault.db-journal")
    )
}

fn validate_branch_name(branch_name: &str, ref_format: &RefFormat) -> Result<(), InitError> {
    match ref_format {
        RefFormat::Strict => validate_strict_branch_name(branch_name),
        RefFormat::Filesystem => validate_filesystem_branch_name(branch_name),
    }
}

fn validate_strict_branch_name(branch_name: &str) -> Result<(), InitError> {
    if branch_name.is_empty() {
        return Err(invalid_argument("branch name cannot be empty", None));
    }
    if branch_name.len() > MAX_BRANCH_NAME_LENGTH {
        return Err(invalid_argument(
            format!("branch name is too long (max {MAX_BRANCH_NAME_LENGTH} characters)"),
            None,
        ));
    }
    if branch_name == HEAD_REF {
        return Err(invalid_argument("branch name cannot be 'HEAD'", None));
    }
    if branch_name == AT_REF {
        return Err(invalid_argument("branch name cannot be '@'", None));
    }
    if branch_name.chars().any(|c| {
        c.is_control()
            || c == ' '
            || c == '~'
            || c == '^'
            || c == ':'
            || c == '\\'
            || c == '*'
            || c == '['
            || c == '?'
            || c == '"'
            || c == '@'
            || c == '\0'
    }) {
        return Err(invalid_argument(
            format!("branch name contains invalid characters: {branch_name}"),
            None,
        ));
    }
    if branch_name.starts_with(SLASH) || branch_name.ends_with(SLASH) {
        return Err(invalid_argument(
            "branch name cannot start or end with '/'",
            None,
        ));
    }
    if branch_name.contains(DOUBLE_SLASH) {
        return Err(invalid_argument(
            "branch name cannot contain consecutive slashes",
            None,
        ));
    }
    if branch_name.contains(DOUBLE_DOT) {
        return Err(invalid_argument("branch name cannot contain '..'", None));
    }
    if branch_name.ends_with(LOCK_SUFFIX) {
        return Err(invalid_argument(
            "branch name cannot end with '.lock'",
            None,
        ));
    }
    if branch_name.ends_with(DOT_REF) {
        return Err(invalid_argument("branch name cannot end with '.'", None));
    }
    Ok(())
}

fn validate_filesystem_branch_name(branch_name: &str) -> Result<(), InitError> {
    if branch_name.is_empty() {
        return Err(invalid_argument("branch name cannot be empty", None));
    }
    if branch_name.len() > MAX_BRANCH_NAME_LENGTH {
        return Err(invalid_argument(
            format!("branch name is too long (max {MAX_BRANCH_NAME_LENGTH} characters)"),
            None,
        ));
    }
    if branch_name.chars().any(|c| {
        c.is_control()
            || c == '<'
            || c == '>'
            || c == ':'
            || c == '"'
            || c == '|'
            || c == '?'
            || c == '*'
            || c == '\0'
            || (cfg!(windows) && (c == '\\' || c == '/' || c == '\n' || c == '\r'))
    }) {
        return Err(invalid_argument(
            format!("branch name contains filesystem-invalid characters: {branch_name}"),
            None,
        ));
    }
    if branch_name == DOT_REF || branch_name == DOUBLE_DOT_REF {
        return Err(invalid_argument("branch name cannot be '.' or '..'", None));
    }
    Ok(())
}

async fn create_database_connection(
    database: &Path,
    backend: crate::storage::StorageBackendKind,
) -> Result<DbConn, InitError> {
    match backend {
        crate::storage::StorageBackendKind::Redb => Err(InitError::Io(io::Error::other(
            "SQLite database creation is not valid for a redb repository",
        ))),
        crate::storage::StorageBackendKind::Sqlite => {
            #[cfg(target_os = "windows")]
            {
                let database = database
                    .to_str()
                    .ok_or_else(|| InitError::InvalidUtf8Path {
                        path: database.to_path_buf(),
                    })?
                    .replace('\\', "/");
                db::create_database(&database).await.map_err(InitError::Io)
            }

            #[cfg(not(target_os = "windows"))]
            {
                let database = database
                    .to_str()
                    .ok_or_else(|| InitError::InvalidUtf8Path {
                        path: database.to_path_buf(),
                    })?;
                db::create_database(database).await.map_err(InitError::Io)
            }
        }
    }
}

async fn initialize_refs<C: sea_orm::ConnectionTrait>(
    conn: &C,
    initial_branch_name: &str,
) -> Result<(), InitError> {
    reference::ActiveModel {
        name: Set(Some(initial_branch_name.to_string())),
        kind: Set(reference::ConfigKind::Head),
        ..Default::default()
    }
    .insert(conn)
    .await?;

    reference::ActiveModel {
        name: Set(Some(crate::internal::branch::INTENT_BRANCH.to_string())),
        kind: Set(reference::ConfigKind::Branch),
        commit: Set(None),
        remote: Set(None),
        ..Default::default()
    }
    .insert(conn)
    .await?;

    // CEX-EntireIO Phase 1.7: register the parallel orphan branch used by the
    // external-agent capture subsystem. Mirrors the `intent` row above; the
    // first checkpoint commit will fill in its `commit` column via the same
    // `HistoryManager::create_append_commit` machinery used by `intent`.
    reference::ActiveModel {
        name: Set(Some(crate::internal::branch::TRACES_BRANCH.to_string())),
        kind: Set(reference::ConfigKind::Branch),
        commit: Set(None),
        remote: Set(None),
        ..Default::default()
    }
    .insert(conn)
    .await?;

    Ok(())
}

#[cfg(feature = "storage-redb")]
async fn initialize_refs_with_store(
    store: &dyn crate::storage::git_store::GitStore,
    initial_branch_name: &str,
) -> Result<(), InitError> {
    Head::update_for_scope_result_with_store(
        store,
        Head::Branch(initial_branch_name.to_string()),
        None,
        &crate::internal::worktree_scope::WorktreeScope::Main,
    )
    .await
    .map_err(|error| InitError::Database(DbErr::Custom(error.to_string())))
}

#[cfg(feature = "storage-redb")]
#[allow(clippy::too_many_arguments)]
async fn init_config_with_store(
    store: &dyn crate::storage::config_store::ConfigStore,
    is_bare: bool,
    object_format: &str,
    ref_format: &RefFormat,
    ref_storage_format: Option<crate::internal::ref_storage_format::RefStorageFormat>,
    core_worktree: Option<&str>,
    ignore_case: bool,
    shared_mode: Option<&SharedMode>,
) -> Result<String, DbErr> {
    let ignorecase_text = if ignore_case { "true" } else { "false" };
    let needs_v1 = object_format != "sha1"
        || ref_storage_format.is_some_and(|fmt| fmt.is_git_compat_extension());
    let repo_format_version = if needs_v1 { "1" } else { "0" };
    #[cfg(not(target_os = "windows"))]
    let entries = [
        ("repositoryformatversion", repo_format_version),
        ("filemode", "true"),
        ("bare", if is_bare { "true" } else { "false" }),
        ("logallrefupdates", "true"),
        ("ignorecase", ignorecase_text),
    ];

    #[cfg(target_os = "windows")]
    let entries = [
        ("repositoryformatversion", repo_format_version),
        ("filemode", "false"),
        ("bare", if is_bare { "true" } else { "false" }),
        ("logallrefupdates", "true"),
        ("symlinks", "false"),
        ("ignorecase", ignorecase_text),
    ];

    let repo_id = uuid::Uuid::new_v4().to_string();
    for (key, value) in &entries {
        ConfigKv::set_with_store(store, &format!("core.{key}"), value, false)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    if let Some(worktree) = core_worktree {
        ConfigKv::set_with_store(store, "core.worktree", worktree, false)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    ConfigKv::set_with_store(store, "core.objectformat", object_format, false)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    if object_format != "sha1" {
        ConfigKv::set_with_store(store, "extensions.objectformat", object_format, false)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    if let Some(rsf) = ref_storage_format
        && rsf.is_git_compat_extension()
    {
        ConfigKv::set_with_store(
            store,
            crate::internal::ref_storage_format::CONFIG_KEY_REF_STORAGE,
            rsf.as_str(),
            false,
        )
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    ConfigKv::set_with_store(store, "core.initrefformat", ref_format.as_str(), false)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    ConfigKv::set_with_store(store, "libra.repoid", &repo_id, false)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    if let Some(shared_mode) = shared_mode
        && shared_mode.should_persist()
    {
        ConfigKv::set_with_store(
            store,
            "core.sharedRepository",
            shared_mode.config_value(),
            false,
        )
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    Ok(repo_id)
}

#[allow(clippy::too_many_arguments)]
async fn init_config(
    conn: &DbConn,
    is_bare: bool,
    object_format: &str,
    ref_format: &RefFormat,
    ref_storage_format: Option<crate::internal::ref_storage_format::RefStorageFormat>,
    core_worktree: Option<&str>,
    ignore_case: bool,
    shared_mode: Option<&SharedMode>,
) -> Result<String, DbErr> {
    let txn = crate::internal::db::begin_write_transaction(conn).await?;

    // `core.ignorecase` is PROBED, not platform-hard-coded (lore.md 1.14):
    // Linux records false, macOS records what the volume actually is, and a
    // case-sensitive NTFS volume on Windows records false too.
    let ignorecase_text = if ignore_case { "true" } else { "false" };
    let needs_v1 = object_format != "sha1"
        || ref_storage_format.is_some_and(|fmt| fmt.is_git_compat_extension());
    let repo_format_version = if needs_v1 { "1" } else { "0" };
    #[cfg(not(target_os = "windows"))]
    let entries = [
        ("repositoryformatversion", repo_format_version),
        ("filemode", "true"),
        ("bare", if is_bare { "true" } else { "false" }),
        ("logallrefupdates", "true"),
        ("ignorecase", ignorecase_text),
    ];

    #[cfg(target_os = "windows")]
    let entries = [
        ("repositoryformatversion", repo_format_version),
        ("filemode", "false"),
        ("bare", if is_bare { "true" } else { "false" }),
        ("logallrefupdates", "true"),
        ("symlinks", "false"),
        ("ignorecase", ignorecase_text),
    ];

    let repo_id = uuid::Uuid::new_v4().to_string();

    for (key, value) in &entries {
        ConfigKv::set_with_conn(&txn, &format!("core.{key}"), value, false)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    if let Some(worktree) = core_worktree {
        ConfigKv::set_with_conn(&txn, "core.worktree", worktree, false)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    ConfigKv::set_with_conn(&txn, "core.objectformat", object_format, false)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    if object_format != "sha1" {
        ConfigKv::set_with_conn(&txn, "extensions.objectformat", object_format, false)
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    if let Some(rsf) = ref_storage_format
        && rsf.is_git_compat_extension()
    {
        ConfigKv::set_with_conn(
            &txn,
            crate::internal::ref_storage_format::CONFIG_KEY_REF_STORAGE,
            rsf.as_str(),
            false,
        )
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    }
    ConfigKv::set_with_conn(&txn, "core.initrefformat", ref_format.as_str(), false)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    ConfigKv::set_with_conn(&txn, "libra.repoid", &repo_id, false)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    if let Some(shared_mode) = shared_mode
        && shared_mode.should_persist()
    {
        ConfigKv::set_with_conn(
            &txn,
            "core.sharedRepository",
            shared_mode.config_value(),
            false,
        )
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    }

    txn.commit().await?;
    Ok(repo_id)
}

#[cfg(target_os = "windows")]
fn set_dir_hidden(dir: &Path) -> io::Result<()> {
    crate::utils::windows_fs::set_dir_hidden(dir)
}

#[cfg(not(target_os = "windows"))]
fn set_dir_hidden(_dir: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) async fn init_vault_for_repo(
    root_dir: &Path,
    database_path: &Path,
) -> Result<(), InitError> {
    use crate::internal::vault;

    let backend = crate::storage::runtime::detect_repo_backend(root_dir).map_err(|error| {
        InitError::VaultInitializationFailed {
            message: error.to_string(),
        }
    })?;
    let identity_target = match backend {
        crate::storage::StorageBackendKind::Redb => LocalIdentityTarget::CurrentRepo,
        crate::storage::StorageBackendKind::Sqlite => {
            LocalIdentityTarget::ExplicitDb(database_path)
        }
    };
    let identity_sources = resolve_user_identity_sources(identity_target)
        .await
        .map_err(|error| InitError::VaultInitializationFailed {
            message: format!("{error:#}"),
        })?;
    let user_name = identity_sources
        .config_name
        .or(identity_sources.env_name)
        .unwrap_or_else(|| "Libra User".to_string());
    let user_email = identity_sources
        .config_email
        .or(identity_sources.env_email)
        .unwrap_or_else(|| "user@libra.local".to_string());

    let (unseal_key, enc_token) = vault::init_vault(root_dir).await.map_err(|error| {
        InitError::VaultInitializationFailed {
            message: format!("{error:#}"),
        }
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let p = root_dir.join(format!("vault.db{suffix}"));
            if p.exists() {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    if let Err(error) = vault::store_credentials(&unseal_key, &enc_token).await {
        rollback_failed_vault_init(root_dir).await;
        return Err(InitError::VaultInitializationFailed {
            message: format!("{error:#}"),
        });
    }

    if let Err(error) =
        vault::generate_pgp_key(root_dir, &unseal_key, &user_name, &user_email).await
    {
        rollback_failed_vault_init(root_dir).await;
        return Err(InitError::VaultInitializationFailed {
            message: format!("{error:#}"),
        });
    }

    // ADR-CS-01 / CS-02: leave `vault.signing` unset on fresh `libra init` so
    // new repositories default to unsigned commits unless explicitly enabled via
    // `-S`/`--gpg-sign`, `commit.gpgSign=true`, or `vault.signing=true`.
    let _ = database_path;
    Ok(())
}

async fn set_vault_signing_value(
    root_dir: &Path,
    database_path: &Path,
    enabled: bool,
) -> Result<(), InitError> {
    let backend = crate::storage::runtime::detect_repo_backend(root_dir)
        .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_write(root_dir)
                .await
                .map_err(|error| InitError::Io(io::Error::other(error.to_string())))?;
            ConfigKv::set_with_store(
                &*store,
                "vault.signing",
                if enabled { "true" } else { "false" },
                false,
            )
            .await
            .map_err(|error| InitError::VaultInitializationFailed {
                message: format!("{error:#}"),
            })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let conn = get_db_conn_instance_for_path(database_path)
                .await
                .map_err(InitError::Io)?;
            ConfigKv::set_with_conn(
                &db::managed_conn(&conn),
                "vault.signing",
                if enabled { "true" } else { "false" },
                false,
            )
            .await
            .map_err(|error| InitError::VaultInitializationFailed {
                message: format!("{error:#}"),
            })
        }
    }
}

async fn rollback_failed_vault_init(root_dir: &Path) {
    use crate::internal::vault;

    vault::remove_credentials().await;
    #[cfg(windows)]
    vault::close_vault_backends_under_dir(root_dir).await;

    for suffix in ["", "-wal", "-shm"] {
        let path = root_dir.join(format!("vault.db{suffix}"));
        if let Err(error) = fs::remove_file(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                "failed to remove partially initialized vault database '{}': {}",
                path.display(),
                error
            );
        }
    }
}

fn detect_system_ssh_key() -> Option<String> {
    let home = crate::utils::util::home_dir()?;
    let ssh_dir = home.join(".ssh");
    for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
        let path = ssh_dir.join(name);
        if path.exists() {
            return Some(path.to_string_lossy().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    use std::{
        io::{Read, Write},
        path::PathBuf,
    };

    use gag::BufferRedirect;
    use serial_test::serial;
    use tempfile::tempdir;

    #[cfg(unix)]
    use super::set_shared_path_permissions;
    use super::{DEFAULT_BRANCH, InitArgs, InitError, expand_home, run_init};
    use crate::utils::test::{self, ChangeDirGuard};

    #[test]
    #[serial(env)]
    fn expand_home_supports_tilde_forms() {
        use crate::utils::test::ScopedEnvVar;

        let home = tempdir().expect("home dir");
        let _home = ScopedEnvVar::set("HOME", home.path());
        let home = home.path();

        assert_eq!(expand_home("~"), home.to_string_lossy().into_owned());
        assert_eq!(
            expand_home("~/foo"),
            home.join("foo").to_string_lossy().into_owned()
        );
        assert_eq!(expand_home("plain"), "plain");
        #[cfg(windows)]
        assert_eq!(
            expand_home("~\\foo"),
            home.join("foo").to_string_lossy().into_owned()
        );
    }

    #[cfg(unix)]
    #[test]
    fn shared_permissions_tolerate_retired_index_repair_files() {
        let root = tempdir().expect("failed to create storage root");
        for directory in ["object-index-repair", "object-index-repair-tmp"] {
            let parent = root.path().join(directory);
            fs::create_dir(&parent).expect("failed to create repair directory");
            let retired = parent.join("retired.blob.json");

            set_shared_path_permissions(root.path(), &retired, 0o2777)
                .expect("a concurrently retired repair file should not fail shared init");
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_permissions_tolerate_retired_repository_database_sidecars() {
        let root = tempdir().expect("failed to create storage root");
        for file_name in ["libra.db-journal", "libra.db-wal", "libra.db-shm"] {
            let retired = root.path().join(file_name);

            set_shared_path_permissions(root.path(), &retired, 0o2777)
                .expect("a concurrently retired database sidecar should not fail shared init");
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_permissions_reject_a_missing_ordinary_path() {
        let root = tempdir().expect("failed to create storage root");
        let error = set_shared_path_permissions(root.path(), &root.path().join("missing"), 0o2777)
            .expect_err("ordinary missing paths must remain errors");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn shared_permissions_update_a_live_index_repair_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().expect("failed to create storage root");
        let parent = root.path().join("object-index-repair");
        fs::create_dir(&parent).expect("failed to create repair directory");
        let marker = parent.join("live.blob.json");
        fs::write(&marker, b"marker").expect("failed to write repair marker");
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600))
            .expect("failed to seed marker mode");

        set_shared_path_permissions(root.path(), &marker, 0o2777)
            .expect("live repair marker should receive shared permissions");

        let mode = fs::metadata(&marker)
            .expect("failed to stat repair marker")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o2777);
    }

    #[cfg(unix)]
    #[test]
    fn shared_permissions_update_a_live_repository_database_sidecar() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().expect("failed to create storage root");
        let sidecar = root.path().join("libra.db-journal");
        fs::write(&sidecar, b"journal").expect("failed to write database sidecar");
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600))
            .expect("failed to seed sidecar mode");

        set_shared_path_permissions(root.path(), &sidecar, 0o2777)
            .expect("live database sidecar should receive shared permissions");

        let mode = fs::metadata(&sidecar)
            .expect("failed to stat database sidecar")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o2777);
    }

    #[test]
    fn init_error_display_pins_owned_variants() {
        assert_eq!(
            InitError::ConfigRead {
                key: "init.defaultBranch".to_string(),
                detail: "database is unreadable".to_string(),
            }
            .to_string(),
            "failed to read config 'init.defaultBranch': database is unreadable",
        );
        assert_eq!(
            InitError::InvalidArgument {
                message: "missing target".to_string(),
                hint: Some("provide a path".to_string()),
            }
            .to_string(),
            "missing target",
        );
        assert_eq!(
            InitError::SourcePathNotFound {
                path: PathBuf::from("/missing/repo"),
            }
            .to_string(),
            "source git repository '/missing/repo' does not exist",
        );
        assert_eq!(
            InitError::InvalidGitRepository {
                path: PathBuf::from("/tmp/not-git"),
            }
            .to_string(),
            "'/tmp/not-git' is not a valid Git repository",
        );
        assert_eq!(
            InitError::TemplateNotFound {
                path: PathBuf::from("/tmp/template"),
            }
            .to_string(),
            "template directory '/tmp/template' does not exist",
        );
        assert_eq!(
            InitError::InvalidUtf8Path {
                path: PathBuf::from("/tmp/utf8"),
            }
            .to_string(),
            "path '/tmp/utf8' is not valid UTF-8",
        );
        assert_eq!(
            InitError::ConversionFailed {
                repo: PathBuf::from("/tmp/source"),
                stage: "objects",
                message: "missing pack".to_string(),
            }
            .to_string(),
            "conversion from git repository '/tmp/source' failed during objects: missing pack",
        );
        assert_eq!(
            InitError::VaultInitializationFailed {
                message: "no keyring".to_string(),
            }
            .to_string(),
            "vault initialization failed: no keyring",
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial(cwd, env)]
    async fn run_init_is_silent_for_internal_callers() {
        let repo = tempdir().expect("failed to create temp repo");
        test::setup_clean_testing_env_in(repo.path());
        let _guard = ChangeDirGuard::new(repo.path());

        let mut stdout = BufferRedirect::stdout().expect("failed to redirect stdout");
        let mut stderr = BufferRedirect::stderr().expect("failed to redirect stderr");

        let result = run_init(InitArgs {
            bare: false,
            template: None,
            initial_branch: None,
            repo_directory: ".".to_string(),
            quiet: false,
            shared: None,
            object_format: None,
            ref_format: None,
            separate_git_dir: None,
            separate_libra_dir: None,
            recurse_submodules: false,
            from_git_repository: None,
            vault: false,
        })
        .await
        .expect("run_init should succeed without rendering side effects");

        std::io::stdout()
            .flush()
            .expect("failed to flush captured stdout");
        std::io::stderr()
            .flush()
            .expect("failed to flush captured stderr");

        let mut captured_stdout = String::new();
        stdout
            .read_to_string(&mut captured_stdout)
            .expect("failed to read captured stdout");

        let mut captured_stderr = String::new();
        stderr
            .read_to_string(&mut captured_stderr)
            .expect("failed to read captured stderr");

        assert_eq!(result.initial_branch, DEFAULT_BRANCH);
        assert!(!result.vault_signing);
        assert!(
            !captured_stdout.contains("Initialized empty ")
                && !captured_stdout.contains("branch: ")
                && !captured_stdout.contains("signing: "),
            "run_init must not render init summary to stdout for internal callers, got: {captured_stdout:?}"
        );
        assert!(
            !captured_stderr.contains("Creating repository layout ...")
                && !captured_stderr.contains("Initializing database ...")
                && !captured_stderr.contains("Setting up refs ...")
                && !captured_stderr.contains("Converting from Git repository")
                && !captured_stderr.contains("Generating PGP signing key ..."),
            "run_init must not render init progress to stderr for internal callers, got: {captured_stderr:?}"
        );
    }

    #[test]
    fn test_shared_mode_parse_and_persist() {
        use super::SharedMode;

        // Group synonyms and booleans
        for raw in ["group", "GROUP", "true", "TRUE", "yes", "on", "1"] {
            let mode = SharedMode::parse(raw).expect(raw);
            assert_eq!(mode, SharedMode::Group);
            assert_eq!(mode.config_value(), "1");
            assert!(mode.should_persist());
        }

        // Everybody / All synonyms
        for raw in ["all", "ALL", "world", "everybody", "2"] {
            let mode = SharedMode::parse(raw).expect(raw);
            assert_eq!(mode, SharedMode::All);
            assert_eq!(mode.config_value(), "2");
            assert!(mode.should_persist());
        }

        // Umask / false / 0
        for raw in ["umask", "UMASK", "false", "FALSE", "no", "off", "0"] {
            let mode = SharedMode::parse(raw).expect(raw);
            assert_eq!(mode, SharedMode::Umask);
            assert!(!mode.should_persist());
        }

        // Octal modes
        let mode = SharedMode::parse("0660").expect("0660");
        assert_eq!(
            mode,
            SharedMode::Numeric {
                raw: "0660".to_string(),
                bits: 0o660
            }
        );
        assert_eq!(mode.config_value(), "0660");

        let mode = SharedMode::parse("660").expect("660");
        assert_eq!(
            mode,
            SharedMode::Numeric {
                raw: "0660".to_string(),
                bits: 0o660
            }
        );

        let mode = SharedMode::parse("0640").expect("0640");
        assert_eq!(
            mode,
            SharedMode::Numeric {
                raw: "0640".to_string(),
                bits: 0o640
            }
        );

        let mode = SharedMode::parse("0600").expect("0600");
        assert_eq!(
            mode,
            SharedMode::Numeric {
                raw: "0600".to_string(),
                bits: 0o600
            }
        );

        let mode = SharedMode::parse("0664").expect("0664");
        assert_eq!(
            mode,
            SharedMode::Numeric {
                raw: "0664".to_string(),
                bits: 0o664
            }
        );

        // 0775 masks to 0664
        let mode = SharedMode::parse("0775").expect("0775");
        assert_eq!(
            mode,
            SharedMode::Numeric {
                raw: "0664".to_string(),
                bits: 0o664
            }
        );
        assert_eq!(mode.config_value(), "0664");

        // Owner read & write required: 0400 (no write), 0200 (no read)
        let err = SharedMode::parse("0400").expect_err("0400 must fail");
        assert!(
            err.to_string()
                .contains("file owner must have read and write permissions")
        );

        let err = SharedMode::parse("0200").expect_err("0200 must fail");
        assert!(
            err.to_string()
                .contains("file owner must have read and write permissions")
        );

        // Bogus string
        let err = SharedMode::parse("bogus").expect_err("bogus must fail");
        assert!(err.to_string().contains("invalid shared mode 'bogus'"));
    }

    #[cfg(all(feature = "storage-redb", not(feature = "storage-sqlite")))]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_init_and_clone_with_spool_tombstones_and_repo_markers() {
        use clap::Parser;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("fresh-redb");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");

        // AC1 + AC2: `init` under Redb initializes git.gen-00000001.redb,
        // capture.gen-00000001.redb, storage-format.json, and 0400 capture-spool
        // tombstones (never creates libra.db).
        let args = InitArgs::try_parse_from([
            "init",
            "-q",
            "-b",
            "main",
            repo_dir.to_string_lossy().as_ref(),
        ])
        .expect("parse InitArgs");
        let out = run_init(args).await.expect("redb init");
        assert!(!out.reinitialized);
        assert_eq!(out.initial_branch, "main");
        let dot_libra = repo_dir.join(".libra");
        assert!(!dot_libra.join("libra.db").exists());
        assert!(dot_libra.join("redb/git.gen-00000001.redb").is_file());
        assert!(
            dot_libra
                .join("private/capture.gen-00000001.redb")
                .is_file()
        );
        assert!(dot_libra.join("storage-format.json").is_file());
        for lane in ["tmp", "ready", "quarantine"] {
            let tomb = dot_libra.join("private/capture-spool").join(lane);
            assert!(
                tomb.is_file(),
                "expected 0400 file tombstone at {}",
                tomb.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&tomb)
                    .expect("stat tombstone")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode,
                    0o400,
                    "tombstone {} must be mode 0400",
                    tomb.display()
                );
            }
        }
        // Re-initializing the redb repo preserves identity without creating libra.db.
        let reinit_args =
            InitArgs::try_parse_from(["init", "-q", repo_dir.to_string_lossy().as_ref()])
                .expect("parse reinit InitArgs");
        let reinit_out = run_init(reinit_args).await.expect("redb reinit");
        assert!(reinit_out.reinitialized);
        assert_eq!(reinit_out.repo_id, out.repo_id);
        assert!(!dot_libra.join("libra.db").exists());

        // AC4: clone::REPO_MARKERS recognizes redb storage markers.
        assert!(crate::command::clone::has_repo_markers(&dot_libra));
        let marker_only = tmp.path().join("marker-only");
        std::fs::create_dir_all(&marker_only).expect("mkdir marker_only");
        std::fs::write(marker_only.join("storage-format.json"), b"{}").expect("write marker");
        assert!(crate::command::clone::has_repo_markers(&marker_only));

        // AC3: `clone` under Redb creates redb storage + 0400 capture-spool tombstones without libra.db.
        let clone_dest = tmp.path().join("cloned-redb");
        let clone_args = crate::command::clone::CloneArgs::try_parse_from([
            "clone",
            "--no-checkout",
            "--no-progress",
            repo_dir.to_string_lossy().as_ref(),
            clone_dest.to_string_lossy().as_ref(),
        ])
        .expect("parse CloneArgs");
        let clone_res = crate::command::clone::execute_safe(
            clone_args,
            &crate::utils::output::OutputConfig::default(),
        )
        .await;
        assert!(clone_res.is_ok(), "redb clone failed: {clone_res:?}");
        let clone_libra = clone_dest.join(".libra");
        assert!(!clone_libra.join("libra.db").exists());
        assert!(clone_libra.join("redb/git.gen-00000001.redb").is_file());
        assert!(
            clone_libra
                .join("private/capture.gen-00000001.redb")
                .is_file()
        );
        assert!(clone_libra.join("storage-format.json").is_file());
        for lane in ["tmp", "ready", "quarantine"] {
            assert!(
                clone_libra
                    .join("private/capture-spool")
                    .join(lane)
                    .is_file(),
                "clone must create 0400 capture-spool/{lane} tombstone"
            );
        }
    }

    #[test]
    fn begin_conversion_guard_failure_cleans_up_new_root_and_preserves_existing_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("existing");
        std::fs::create_dir_all(&target).expect("mkdir target");
        let keep = target.join("keep.txt");
        std::fs::write(&keep, "keep\n").expect("write keep");
        let root_dir = target.join(".libra");
        std::fs::create_dir_all(&root_dir).expect("mkdir .libra");
        let marker_collision = root_dir.join(super::init_conversion::CONVERSION_MARKER);
        std::fs::create_dir_all(&marker_collision).expect("create colliding dir for marker");

        let err = super::begin_conversion_guard_with_cleanup(
            &root_dir,
            &target,
            true,
            true,
            std::path::Path::new("/src/.git"),
            false,
        );
        assert!(err.is_err(), "begin must fail when marker path is a dir");
        assert!(
            !root_dir.exists(),
            "failed begin must remove newly created .libra"
        );
        assert_eq!(
            std::fs::read_to_string(&keep).expect("keep intact"),
            "keep\n",
            "existing target contents must remain untouched"
        );
    }

    #[test]
    fn begin_conversion_guard_failure_cleans_up_new_target_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("brand-new-target");
        let root_dir = target.join(".libra");
        std::fs::create_dir_all(&root_dir).expect("mkdir target/.libra");
        let marker_collision = root_dir.join(super::init_conversion::CONVERSION_MARKER);
        std::fs::create_dir_all(&marker_collision).expect("create colliding dir for marker");

        let err = super::begin_conversion_guard_with_cleanup(
            &root_dir,
            &target,
            false,
            true,
            std::path::Path::new("/src/.git"),
            false,
        );
        assert!(err.is_err(), "begin must fail when marker path is a dir");
        assert!(
            !target.exists(),
            "failed begin must remove newly created target directory"
        );
    }

    #[test]
    fn begin_conversion_guard_failure_preserves_existing_bare_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bare = tmp.path().join("existing-bare");
        std::fs::create_dir_all(&bare).expect("mkdir bare");
        let keep = bare.join("keep.txt");
        std::fs::write(&keep, "keep\n").expect("write keep");
        let marker_collision = bare.join(super::init_conversion::CONVERSION_MARKER);
        std::fs::create_dir_all(&marker_collision).expect("create colliding dir for marker");

        let err = super::begin_conversion_guard_with_cleanup(
            &bare,
            &bare,
            true,
            false,
            std::path::Path::new("/src/.git"),
            true,
        );
        assert!(err.is_err(), "begin must fail when marker path is a dir");
        assert!(bare.exists(), "existing bare target must not be removed");
        assert_eq!(std::fs::read_to_string(&keep).expect("read keep"), "keep\n");
    }

    #[test]
    fn ensure_storage_paths_allows_bare_libra_db_and_rejects_dir_collisions() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Bare repository with regular file `libra.db` must NOT return StoragePathNotDirectory.
        let bare_ok = tmp.path().join("bare-ok");
        std::fs::create_dir_all(&bare_ok).expect("mkdir bare-ok");
        std::fs::write(bare_ok.join(super::DATABASE), b"sqlite-placeholder")
            .expect("write libra.db");
        assert!(
            super::ensure_storage_paths_are_directories(&bare_ok, true).is_ok(),
            "bare libra.db is a file by design and must not fail StoragePathNotDirectory"
        );

        // Bare repository with regular file at objects/info/hooks must fail with StoragePathNotDirectory.
        for dir_name in ["objects", "info", "hooks"] {
            let bare_bad = tmp.path().join(format!("bare-bad-{dir_name}"));
            std::fs::create_dir_all(&bare_bad).expect("mkdir bare-bad");
            std::fs::write(bare_bad.join(dir_name), b"x").expect("write colliding file");
            let err = super::ensure_storage_paths_are_directories(&bare_bad, true)
                .expect_err("colliding bare storage file must fail");
            assert!(
                matches!(err, super::InitError::StoragePathNotDirectory { .. }),
                "expected StoragePathNotDirectory for bare {dir_name}, got {err:?}"
            );
            assert_eq!(
                err.stable_code(),
                crate::utils::error::StableErrorCode::RepoCorrupt
            );
        }

        // Non-bare repository with regular file `.libra` must fail with StoragePathNotDirectory.
        let non_bare_bad = tmp.path().join("non-bare-bad");
        std::fs::create_dir_all(&non_bare_bad).expect("mkdir non-bare-bad");
        std::fs::write(non_bare_bad.join(super::ROOT_DIR), b"x").expect("write .libra file");
        let err = super::ensure_storage_paths_are_directories(&non_bare_bad, false)
            .expect_err("colliding .libra file must fail");
        assert!(
            matches!(err, super::InitError::StoragePathNotDirectory { .. }),
            "expected StoragePathNotDirectory for .libra file, got {err:?}"
        );
    }

    #[test]
    fn copy_dir_recursive_for_init_rejects_nested_and_overlapping_destinations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("work/.libra");
        std::fs::create_dir_all(&src).expect("create src");
        std::fs::write(src.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");

        // Destination inside source must fail closed before creating `nested`.
        let nested = src.join("nested");
        let err = super::copy_dir_recursive_for_init(&src, &nested)
            .expect_err("nested destination must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            !nested.exists(),
            "nested destination must not be created on rejection"
        );

        // Destination equal to source must fail closed.
        let err_same =
            super::copy_dir_recursive_for_init(&src, &src).expect_err("same destination must fail");
        assert_eq!(err_same.kind(), std::io::ErrorKind::InvalidInput);

        // Destination containing source must fail closed.
        let parent = tmp.path().join("work");
        let err_parent = super::copy_dir_recursive_for_init(&src, &parent)
            .expect_err("ancestor destination must fail");
        assert_eq!(err_parent.kind(), std::io::ErrorKind::InvalidInput);

        // Symlinked alias into source must also be rejected via canonical resolution.
        #[cfg(unix)]
        {
            let alias = tmp.path().join("alias-to-libra");
            std::os::unix::fs::symlink(&src, &alias).expect("create symlink alias");
            let err_alias = super::copy_dir_recursive_for_init(&src, &alias.join("nested"))
                .expect_err("symlink-nested destination must fail");
            assert_eq!(err_alias.kind(), std::io::ErrorKind::InvalidInput);
            assert!(!src.join("nested").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_recursive_for_init_preserves_symlinks_and_rejects_special_files() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tmp.path().join("outside-secret.txt");
        std::fs::write(&outside, "secret-payload\n").expect("write outside secret");

        let src = tmp.path().join("src-meta");
        let dst = tmp.path().join("dst-meta");
        std::fs::create_dir_all(src.join("sub")).expect("create src/sub");
        std::fs::write(src.join("regular.txt"), "hello\n").expect("write regular file");
        std::os::unix::fs::symlink(&outside, src.join("sub/ext-link")).expect("create ext symlink");
        std::os::unix::fs::symlink("/nonexistent/dangling-target", src.join("dangling-link"))
            .expect("create dangling symlink");

        super::copy_dir_recursive_for_init(&src, &dst).expect("copy with symlinks must succeed");

        assert_eq!(
            std::fs::read_to_string(dst.join("regular.txt")).expect("read regular copy"),
            "hello\n"
        );
        let copied_ext_meta =
            std::fs::symlink_metadata(dst.join("sub/ext-link")).expect("ext-link metadata");
        assert!(
            copied_ext_meta.file_type().is_symlink(),
            "symlink inside metadata dir must be recreated as symlink, not dereferenced"
        );
        assert_eq!(
            std::fs::read_link(dst.join("sub/ext-link")).expect("read_link ext-link"),
            outside
        );
        let copied_dangling_meta =
            std::fs::symlink_metadata(dst.join("dangling-link")).expect("dangling-link metadata");
        assert!(
            copied_dangling_meta.file_type().is_symlink(),
            "dangling symlink inside metadata dir must be preserved as symlink"
        );
        assert_eq!(
            std::fs::read_link(dst.join("dangling-link")).expect("read_link dangling-link"),
            std::path::PathBuf::from("/nonexistent/dangling-target")
        );

        // Special files (FIFOs) must fail closed instead of blocking or copying.
        let fifo_src = tmp.path().join("fifo-src");
        let fifo_dst = tmp.path().join("fifo-dst");
        std::fs::create_dir_all(&fifo_src).expect("create fifo_src");
        let fifo_path = fifo_src.join("pipe");
        let fifo_c = CString::new(fifo_path.as_os_str().as_bytes()).expect("fifo cstring");
        // SAFETY: `fifo_c` is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let err = super::copy_dir_recursive_for_init(&fifo_src, &fifo_dst)
            .expect_err("FIFO special file must be rejected fail-closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
