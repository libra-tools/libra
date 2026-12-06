//! Typed readers for Git config defaults that can change commit history.

use serde::{Deserialize, Serialize};

use crate::internal::config::{
    LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
};

const DEFAULT_MERGE_LOG_LIMIT: usize = 20;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static VAULT_SIGNING_CONFIG_ERROR_OVERRIDE: Option<String>;
}

fn vault_signing_config_error_seam() -> Option<String> {
    #[cfg(test)]
    if let Ok(Some(detail)) = VAULT_SIGNING_CONFIG_ERROR_OVERRIDE.try_with(|v| v.clone()) {
        return Some(detail);
    }
    if std::env::var_os(crate::utils::pager::LIBRA_TEST_ENV).is_some()
        && let Ok(detail) = std::env::var("LIBRA_TEST_VAULT_SIGNING_CONFIG_ERROR")
        && !detail.trim().is_empty()
    {
        return Some(detail);
    }
    None
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryConfigError {
    #[error("failed to read config '{key}': {detail}")]
    Read { key: String, detail: String },
    #[error("bad config value '{value}' for '{key}' (expected {expected})")]
    Invalid {
        key: String,
        value: String,
        expected: &'static str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeFastForward {
    Allow,
    CreateMergeCommit,
    Only,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommitSigningPolicy {
    #[default]
    InheritVault,
    Force,
    Disable,
}

pub(crate) async fn merge_fast_forward() -> Result<Option<MergeFastForward>, HistoryConfigError> {
    let Some(value) = read_value("merge.ff").await? else {
        return Ok(None);
    };
    if value.trim().eq_ignore_ascii_case("only") {
        return Ok(Some(MergeFastForward::Only));
    }
    let parsed = match parse_git_config_bool(&value) {
        Some(true) => MergeFastForward::Allow,
        Some(false) => MergeFastForward::CreateMergeCommit,
        None => return Err(invalid("merge.ff", value, "true, false, or only")),
    };
    Ok(Some(parsed))
}

pub(crate) async fn merge_log_limit() -> Result<usize, HistoryConfigError> {
    let Some(value) = read_value("merge.log").await? else {
        return Ok(0);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Ok(DEFAULT_MERGE_LOG_LIMIT),
        "false" | "no" | "off" => Ok(0),
        raw => raw
            .parse::<usize>()
            .map_err(|_| invalid("merge.log", value, "a boolean or non-negative integer")),
    }
}

pub(crate) async fn merge_verify_signatures() -> Result<Option<bool>, HistoryConfigError> {
    read_bool("merge.verifySignatures").await
}

pub(crate) async fn merge_stat() -> Result<Option<bool>, HistoryConfigError> {
    read_bool("merge.stat").await
}

pub(crate) async fn merge_signoff() -> Result<Option<bool>, HistoryConfigError> {
    read_bool("merge.signoff").await
}

pub(crate) async fn advice_diverging() -> Result<bool, HistoryConfigError> {
    Ok(read_bool("advice.diverging").await?.unwrap_or(true))
}

/// Trust level reported by OpenPGP / SSH signature verification, ordered from
/// least trusted to most trusted to match Git's `enum signature_trust_level`
/// (`gpg-interface.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SignatureTrustLevel {
    Undefined,
    Never,
    Marginal,
    Fully,
    Ultimate,
}

/// Read and parse `gpg.minTrustLevel` (case-insensitive per Git
/// `gpg-interface.c:765-775`). Returns `Ok(None)` when unset, `Ok(Some(level))`
/// when valid, `Err(HistoryConfigError::Invalid)` on invalid values, and
/// `Err(HistoryConfigError::Read)` on config read failures.
pub(crate) async fn gpg_min_trust_level() -> Result<Option<SignatureTrustLevel>, HistoryConfigError>
{
    let Some(value) = read_value("gpg.minTrustLevel").await? else {
        return Ok(None);
    };
    let parsed = match value.trim().to_ascii_uppercase().as_str() {
        "UNDEFINED" => SignatureTrustLevel::Undefined,
        "NEVER" => SignatureTrustLevel::Never,
        "MARGINAL" => SignatureTrustLevel::Marginal,
        "FULLY" => SignatureTrustLevel::Fully,
        "ULTIMATE" => SignatureTrustLevel::Ultimate,
        _ => {
            return Err(invalid(
                "gpg.minTrustLevel",
                value,
                "undefined, never, marginal, fully, or ultimate",
            ));
        }
    };
    Ok(Some(parsed))
}

pub(crate) async fn commit_signing_policy(
    no_gpg_sign: bool,
) -> Result<CommitSigningPolicy, HistoryConfigError> {
    if no_gpg_sign {
        return Ok(CommitSigningPolicy::Disable);
    }
    Ok(match read_bool("commit.gpgSign").await? {
        Some(true) => CommitSigningPolicy::Force,
        Some(false) => CommitSigningPolicy::Disable,
        None => CommitSigningPolicy::InheritVault,
    })
}

/// Read `vault.signing` strictly using Git bool-or-int semantics.
/// Returns `Ok(None)` when unset, `Ok(Some(bool))` when valid,
/// `Err(HistoryConfigError::Invalid)` on non-boolean values, and
/// `Err(HistoryConfigError::Read)` on config store read failure (fail-closed).
pub(crate) async fn vault_signing_enabled() -> Result<Option<bool>, HistoryConfigError> {
    if let Some(detail) = vault_signing_config_error_seam() {
        return Err(HistoryConfigError::Read {
            key: "vault.signing".to_string(),
            detail,
        });
    }
    let Some(value) = read_value("vault.signing").await? else {
        return Ok(None);
    };
    match parse_git_config_bool(&value) {
        Some(enabled) => Ok(Some(enabled)),
        None => Err(invalid(
            "vault.signing",
            value,
            "a Git bool-or-int (true/false/yes/no/on/off or integer)",
        )),
    }
}

pub(crate) async fn user_signing_key() -> Result<Option<String>, HistoryConfigError> {
    Ok(read_value("user.signingkey")
        .await?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty()))
}

pub(crate) async fn gpg_ssh_program() -> Result<Option<String>, HistoryConfigError> {
    Ok(read_value("gpg.ssh.program")
        .await?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| crate::command::config::expand_home_tilde(&v)))
}

pub(crate) async fn gpg_ssh_allowed_signers_file() -> Result<Option<String>, HistoryConfigError> {
    Ok(read_value("gpg.ssh.allowedSignersFile")
        .await?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| crate::command::config::expand_home_tilde(&v)))
}

pub(crate) async fn gpg_ssh_revocation_file() -> Result<Option<String>, HistoryConfigError> {
    Ok(read_value("gpg.ssh.revocationFile")
        .await?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| crate::command::config::expand_home_tilde(&v)))
}

/// Split a `branch.<name>.mergeOptions` string into CLI option tokens using
/// Git/shell-style quoting rules (single/double quotes and backslash escapes).
/// Returns `HistoryConfigError::Invalid` on unterminated quotes or trailing
/// unescaped backslash.
pub(crate) fn split_merge_options_tokens(
    key: &str,
    raw: &str,
) -> Result<Vec<String>, HistoryConfigError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    match chars.peek().copied() {
                        Some(next @ ('"' | '\\')) => {
                            chars.next();
                            current.push(next);
                        }
                        Some(_) => current.push('\\'),
                        None => {
                            return Err(invalid(
                                key,
                                raw.to_string(),
                                "a space-separated option list",
                            ));
                        }
                    }
                } else {
                    current.push(ch);
                }
            }
            Some(_) => {}
            None => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' | '"' => {
                    in_token = true;
                    quote = Some(ch);
                }
                '\\' => match chars.next() {
                    Some(escaped) => {
                        in_token = true;
                        current.push(escaped);
                    }
                    None => {
                        return Err(invalid(
                            key,
                            raw.to_string(),
                            "a space-separated option list",
                        ));
                    }
                },
                other => {
                    in_token = true;
                    current.push(other);
                }
            },
        }
    }

    if quote.is_some() {
        return Err(invalid(
            key,
            raw.to_string(),
            "a space-separated option list",
        ));
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Tokenize and validate a raw `branch.<name>.mergeOptions` value against
/// `MergeArgs` so unknown flags, unbalanced quotes, positional arguments, and
/// sequencer control actions fail closed with the config key and offending token.
pub(crate) fn parse_branch_merge_options_value(
    key: &str,
    raw: &str,
) -> Result<Vec<String>, HistoryConfigError> {
    use clap::Parser;

    let tokens = split_merge_options_tokens(key, raw)?;
    if tokens.is_empty() {
        return Ok(tokens);
    }

    let argv = std::iter::once("merge").chain(tokens.iter().map(String::as_str));
    let parsed = match crate::command::merge::MergeArgs::try_parse_from(argv) {
        Ok(parsed) => parsed,
        Err(err) => {
            let offending = err
                .get(clap::error::ContextKind::InvalidArg)
                .map(ToString::to_string)
                .or_else(|| {
                    err.to_string().lines().next().and_then(|first_line| {
                        tokens
                            .iter()
                            .find(|tok| first_line.contains(tok.as_str()))
                            .cloned()
                    })
                })
                .unwrap_or_else(|| raw.to_string());
            return Err(invalid(key, offending, "a space-separated option list"));
        }
    };

    if let Some(stray) = parsed.branch.first() {
        return Err(invalid(key, stray.clone(), "a space-separated option list"));
    }
    if parsed.continue_merge {
        return Err(invalid(
            key,
            "--continue".to_string(),
            "a space-separated option list",
        ));
    }
    if parsed.abort {
        return Err(invalid(
            key,
            "--abort".to_string(),
            "a space-separated option list",
        ));
    }
    if parsed.quit {
        return Err(invalid(
            key,
            "--quit".to_string(),
            "a space-separated option list",
        ));
    }
    if parsed.restart {
        return Err(invalid(
            key,
            "--restart".to_string(),
            "a space-separated option list",
        ));
    }

    Ok(tokens)
}

/// Read and validate `branch.<branch>.mergeOptions`. Returns an empty `Vec`
/// when unset, `Err(HistoryConfigError::Read)` on config store failure, or
/// `Err(HistoryConfigError::Invalid)` on invalid quoting or unknown options.
pub(crate) async fn branch_merge_options(branch: &str) -> Result<Vec<String>, HistoryConfigError> {
    let key = format!("branch.{branch}.mergeOptions");
    let Some(raw) = read_value(&key).await? else {
        return Ok(Vec::new());
    };
    parse_branch_merge_options_value(&key, &raw)
}

async fn read_bool(key: &str) -> Result<Option<bool>, HistoryConfigError> {
    let Some(value) = read_value(key).await? else {
        return Ok(None);
    };
    match parse_git_config_bool(&value) {
        Some(enabled) => Ok(Some(enabled)),
        None => Err(invalid(key, value, "a Git boolean")),
    }
}

async fn read_value(key: &str) -> Result<Option<String>, HistoryConfigError> {
    read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key)
        .await
        .map_err(|error| HistoryConfigError::Read {
            key: key.to_string(),
            detail: format!("{error:#}"),
        })
}

fn invalid(key: &str, value: String, expected: &'static str) -> HistoryConfigError {
    HistoryConfigError::Invalid {
        key: key.to_string(),
        value,
        expected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_config_error_display_is_actionable() {
        assert_eq!(
            invalid("merge.ff", "sometimes".to_string(), "true, false, or only").to_string(),
            "bad config value 'sometimes' for 'merge.ff' (expected true, false, or only)"
        );
    }

    async fn init_temp_repo_for_config() -> (tempfile::TempDir, crate::utils::test::ChangeDirGuard)
    {
        use clap::Parser;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        crate::command::init::execute_safe(
            crate::command::init::InitArgs::try_parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &crate::utils::output::OutputConfig::default(),
        )
        .await
        .expect("init repo");
        let guard = crate::utils::test::ChangeDirGuard::new(&repo_dir);
        (tmp, guard)
    }

    #[tokio::test]
    async fn branch_merge_options_absent_is_empty() {
        let (_tmp, _cwd) = init_temp_repo_for_config().await;
        let opts = branch_merge_options("main")
            .await
            .expect("absent mergeOptions succeeds");
        assert!(opts.is_empty());
    }

    #[tokio::test]
    async fn branch_merge_options_single_token() {
        let (_tmp, _cwd) = init_temp_repo_for_config().await;
        crate::internal::config::ConfigKv::set("branch.main.mergeOptions", "--no-ff", false)
            .await
            .expect("set mergeOptions");
        let opts = branch_merge_options("main")
            .await
            .expect("single token succeeds");
        assert_eq!(opts, vec!["--no-ff".to_string()]);
    }

    #[test]
    fn branch_merge_options_quoted_token() {
        let opts = parse_branch_merge_options_value(
            "branch.main.mergeOptions",
            r#"--no-ff -m "merge from feature branch""#,
        )
        .expect("quoted token parses");
        assert_eq!(
            opts,
            vec![
                "--no-ff".to_string(),
                "-m".to_string(),
                "merge from feature branch".to_string(),
            ]
        );
    }

    #[test]
    fn branch_merge_options_unbalanced_quote_is_invalid() {
        let err = parse_branch_merge_options_value(
            "branch.main.mergeOptions",
            r#"--no-ff -m "unclosed message"#,
        )
        .expect_err("unbalanced quote must fail");
        let msg = err.to_string();
        assert!(
            matches!(err, HistoryConfigError::Invalid { .. }),
            "expected Invalid, got: {msg}"
        );
        assert!(
            msg.contains("branch.main.mergeOptions"),
            "error must name key: {msg}"
        );
    }

    #[test]
    fn branch_merge_options_unknown_token_is_invalid() {
        let err =
            parse_branch_merge_options_value("branch.main.mergeOptions", "--no-ff --bogus-flag")
                .expect_err("unknown token must fail");
        let msg = err.to_string();
        assert!(
            matches!(err, HistoryConfigError::Invalid { .. }),
            "expected Invalid, got: {msg}"
        );
        assert!(
            msg.contains("branch.main.mergeOptions"),
            "error must name key: {msg}"
        );
        assert!(
            msg.contains("--bogus-flag"),
            "error must name offending token: {msg}"
        );
    }
}
