//! Reference storage format parsing and validation (`files` / `reftable` / `sqlite` / `redb`,
//! CFP-13 / #750).
//!
//! Libra persists refs in its repository database (SQLite or Redb), while
//! supporting Git's `--ref-storage-format=<format>` compatibility metadata
//! (`extensions.refStorage` + `core.repositoryformatversion=1`) so Git-compat
//! `init`, `clone`, and `rev-parse --show-ref-storage-format` workflows agree
//! across both storage backends without colliding with Libra's `--ref-format`
//! branch-name validation flag (`strict` / `filesystem`).

use crate::storage::StorageBackendKind;

pub const ENV_DEFAULT_REF_STORAGE_FORMAT: &str = "GIT_DEFAULT_REF_STORAGE_FORMAT";
pub const ENV_REF_STORAGE_FORMAT: &str = "GIT_REF_STORAGE_FORMAT";
pub const CONFIG_KEY_REF_STORAGE: &str = "extensions.refstorage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefStorageFormat {
    Files,
    Reftable,
    Sqlite,
    Redb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefStorageFormatSource {
    CloneCli,
    InitCli,
    EnvDefault,
    EnvReinit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefStorageFormatError {
    pub raw: String,
    pub source: RefStorageFormatSource,
}

impl std::fmt::Display for RefStorageFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.source {
            RefStorageFormatSource::CloneCli => {
                write!(f, "unknown ref storage format '{}'", self.raw)
            }
            RefStorageFormatSource::InitCli => write!(
                f,
                "unknown ref storage format specified via command line: '{}'",
                self.raw
            ),
            RefStorageFormatSource::EnvDefault => write!(
                f,
                "unknown ref storage format specified via environment variable '{}': '{}'",
                ENV_DEFAULT_REF_STORAGE_FORMAT, self.raw
            ),
            RefStorageFormatSource::EnvReinit => write!(
                f,
                "unknown ref storage format specified via environment variable '{}': '{}'",
                ENV_REF_STORAGE_FORMAT, self.raw
            ),
        }
    }
}

impl std::error::Error for RefStorageFormatError {}

impl RefStorageFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Reftable => "reftable",
            Self::Sqlite => "sqlite",
            Self::Redb => "redb",
        }
    }

    pub const fn from_backend(backend: StorageBackendKind) -> Self {
        match backend {
            StorageBackendKind::Sqlite => Self::Sqlite,
            StorageBackendKind::Redb => Self::Redb,
        }
    }

    /// Whether this format is a Git compatibility extension recorded under
    /// `extensions.refstorage` (requiring `core.repositoryformatversion = 1`).
    pub const fn is_git_compat_extension(self) -> bool {
        matches!(self, Self::Files | Self::Reftable)
    }

    pub fn parse(raw: &str, source: RefStorageFormatSource) -> Result<Self, RefStorageFormatError> {
        match raw.trim() {
            "files" => Ok(Self::Files),
            "reftable" => Ok(Self::Reftable),
            "sqlite" => Ok(Self::Sqlite),
            "redb" => Ok(Self::Redb),
            _ => Err(RefStorageFormatError {
                raw: raw.to_string(),
                source,
            }),
        }
    }

    /// Parse a persisted `extensions.refstorage` config value, if recognized.
    pub fn parse_config_value(raw: &str) -> Option<Self> {
        match raw.trim() {
            "files" => Some(Self::Files),
            "reftable" => Some(Self::Reftable),
            "sqlite" => Some(Self::Sqlite),
            "redb" => Some(Self::Redb),
            _ => None,
        }
    }
}

/// Resolve the ref storage format for fresh `init`.
///
/// Precedence:
/// 1. Explicit CLI `--ref-storage-format`:
///    - Empty string (`--ref-storage-format=`) overrides `GIT_DEFAULT_REF_STORAGE_FORMAT`
///      back to Libra's backend default (`Ok(None)`).
///    - Non-empty string is parsed with `InitCli` diagnostics.
/// 2. `GIT_DEFAULT_REF_STORAGE_FORMAT` environment variable (when non-empty).
/// 3. Backend default (`Ok(None)`, meaning no `extensions.refstorage` override).
pub fn resolve_for_init(
    cli_value: Option<&str>,
    env_default: Option<&str>,
) -> Result<Option<RefStorageFormat>, RefStorageFormatError> {
    if let Some(raw) = cli_value {
        if raw.is_empty() {
            return Ok(None);
        }
        return RefStorageFormat::parse(raw, RefStorageFormatSource::InitCli).map(Some);
    }
    if let Some(raw) = env_default
        && !raw.is_empty()
    {
        return RefStorageFormat::parse(raw, RefStorageFormatSource::EnvDefault).map(Some);
    }
    Ok(None)
}

/// Resolve the requested ref storage format on `init` re-initialization.
///
/// Checks CLI `--ref-storage-format` first, then `GIT_REF_STORAGE_FORMAT`.
/// Returns `Ok(None)` when neither requests a specific format.
pub fn resolve_for_reinit(
    cli_value: Option<&str>,
    env_reinit: Option<&str>,
) -> Result<Option<RefStorageFormat>, RefStorageFormatError> {
    if let Some(raw) = cli_value {
        if raw.is_empty() {
            return Ok(None);
        }
        return RefStorageFormat::parse(raw, RefStorageFormatSource::InitCli).map(Some);
    }
    if let Some(raw) = env_reinit
        && !raw.is_empty()
    {
        return RefStorageFormat::parse(raw, RefStorageFormatSource::EnvReinit).map(Some);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_supported_formats() {
        assert_eq!(
            RefStorageFormat::parse("files", RefStorageFormatSource::CloneCli).unwrap(),
            RefStorageFormat::Files
        );
        assert_eq!(
            RefStorageFormat::parse("reftable", RefStorageFormatSource::CloneCli).unwrap(),
            RefStorageFormat::Reftable
        );
        assert_eq!(
            RefStorageFormat::parse("sqlite", RefStorageFormatSource::InitCli).unwrap(),
            RefStorageFormat::Sqlite
        );
        assert_eq!(
            RefStorageFormat::parse("redb", RefStorageFormatSource::InitCli).unwrap(),
            RefStorageFormat::Redb
        );
    }

    #[test]
    fn error_messages_match_git_source_diagnostics() {
        let clone_err =
            RefStorageFormat::parse("garbage", RefStorageFormatSource::CloneCli).unwrap_err();
        assert_eq!(
            clone_err.to_string(),
            "unknown ref storage format 'garbage'"
        );

        let init_err =
            RefStorageFormat::parse("garbage", RefStorageFormatSource::InitCli).unwrap_err();
        assert_eq!(
            init_err.to_string(),
            "unknown ref storage format specified via command line: 'garbage'"
        );

        let env_err =
            RefStorageFormat::parse("garbage", RefStorageFormatSource::EnvDefault).unwrap_err();
        assert!(
            env_err
                .to_string()
                .contains("GIT_DEFAULT_REF_STORAGE_FORMAT")
        );
        assert!(env_err.to_string().contains("'garbage'"));
    }

    #[test]
    fn init_precedence_cli_overrides_env_and_empty_resets_default() {
        assert_eq!(resolve_for_init(None, None).unwrap(), None);
        assert_eq!(
            resolve_for_init(None, Some("files")).unwrap(),
            Some(RefStorageFormat::Files)
        );
        assert_eq!(
            resolve_for_init(Some("reftable"), Some("files")).unwrap(),
            Some(RefStorageFormat::Reftable)
        );
        assert_eq!(resolve_for_init(Some(""), Some("garbage")).unwrap(), None);
        assert!(resolve_for_init(None, Some("garbage")).is_err());
    }
}
