//! Independent ingest token resolution and secret redaction for Mega remote
//! Agent Capture (`plan-20260916.md` CAP-02, ADR-CAP-03).
//!
//! Per the 2026-09-29 privacy override (`DEP-ACF-CAP`), this module provides
//! pure in-memory credential resolution and redaction helpers only. It performs
//! no network I/O, persists nothing to config or disk, does not read process
//! environment variables directly, and is completely isolated from git push
//! credentials.

use std::{fmt, fs, path::Path};

use thiserror::Error;

/// Environment variable name whose value callers pass into
/// [`resolve_ingest_token`] as `env` (ADR-CAP-03).
pub const INGEST_TOKEN_ENV_VAR: &str = "LIBRA_AGENT_CAPTURE_TOKEN";

/// Placeholder inserted in place of redacted credentials.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Domain errors returned by [`resolve_ingest_token`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum IngestAuthError {
    /// None of `--token-file`, `LIBRA_AGENT_CAPTURE_TOKEN`, or `--token`
    /// supplied a non-empty token.
    #[error(
        "missing_token: ingest token is required via --token-file, {INGEST_TOKEN_ENV_VAR}, or --token"
    )]
    MissingToken,

    /// An explicit `--token-file` could not be read; callers must not fall back
    /// to environment or flag sources.
    #[error("token file could not be read: {reason}")]
    TokenFileUnreadable { reason: String },

    /// An explicit `--token-file` contained invalid bytes (NUL, non-UTF-8,
    /// control characters, or empty content); must not fall back to other
    /// sources.
    #[error("token file is invalid: {reason}")]
    TokenFileInvalid { reason: String },

    /// A token supplied via environment or CLI flag contained illegal bytes
    /// (NUL or header-breaking control characters).
    #[error("invalid ingest token: {reason}")]
    InvalidToken { reason: String },
}

impl IngestAuthError {
    /// Machine-readable domain error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingToken => "missing_token",
            Self::TokenFileUnreadable { .. } => "token_file_unreadable",
            Self::TokenFileInvalid { .. } => "token_file_invalid",
            Self::InvalidToken { .. } => "invalid_token",
        }
    }
}

/// Validated ingest token whose `Debug` implementation never prints the raw
/// secret (GC-CAP-07).
#[derive(Clone, PartialEq, Eq)]
pub struct IngestToken(String);

impl IngestToken {
    /// Raw token bytes for constructing an `Authorization: Bearer` header.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Format the `Authorization` header value (`Bearer <token>`).
    pub fn authorization_header(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for IngestToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IngestToken([REDACTED])")
    }
}

/// Resolve the single ingest token according to ADR-CAP-03 precedence:
/// `--token-file` -> `LIBRA_AGENT_CAPTURE_TOKEN` (passed as `env`) -> `--token`.
///
/// This function never reads process environment variables itself and never
/// writes the token to any file or config store. If `file` is `Some`, any read
/// or validation failure is returned immediately without falling back to `env`
/// or `flag`.
pub fn resolve_ingest_token(
    file: Option<&Path>,
    env: Option<&str>,
    flag: Option<&str>,
) -> Result<IngestToken, IngestAuthError> {
    if let Some(path) = file {
        return read_token_file(path);
    }

    if let Some(raw_env) = env
        && let Some(token) = validate_inline_token(raw_env)?
    {
        return Ok(token);
    }

    if let Some(raw_flag) = flag
        && let Some(token) = validate_inline_token(raw_flag)?
    {
        return Ok(token);
    }

    Err(IngestAuthError::MissingToken)
}

fn read_token_file(path: &Path) -> Result<IngestToken, IngestAuthError> {
    let bytes = fs::read(path).map_err(|err| IngestAuthError::TokenFileUnreadable {
        reason: err.kind().to_string(),
    })?;

    if bytes.contains(&0) {
        return Err(IngestAuthError::TokenFileInvalid {
            reason: "contains NUL byte".to_string(),
        });
    }

    let text = std::str::from_utf8(&bytes).map_err(|_| IngestAuthError::TokenFileInvalid {
        reason: "not valid UTF-8".to_string(),
    })?;

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(IngestAuthError::TokenFileInvalid {
            reason: "token file is empty".to_string(),
        });
    }

    if trimmed.bytes().any(is_illegal_token_byte) {
        return Err(IngestAuthError::TokenFileInvalid {
            reason: "contains disallowed control or whitespace characters".to_string(),
        });
    }

    Ok(IngestToken(trimmed.to_string()))
}

fn validate_inline_token(raw: &str) -> Result<Option<IngestToken>, IngestAuthError> {
    if raw.contains('\0') {
        return Err(IngestAuthError::InvalidToken {
            reason: "contains NUL byte".to_string(),
        });
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if trimmed.bytes().any(is_illegal_token_byte) {
        return Err(IngestAuthError::InvalidToken {
            reason: "contains disallowed control or whitespace characters".to_string(),
        });
    }

    Ok(Some(IngestToken(trimmed.to_string())))
}

fn is_illegal_token_byte(byte: u8) -> bool {
    byte.is_ascii_control() || byte.is_ascii_whitespace()
}

/// Remove every occurrence of `token` and any `Bearer <credential>` suffix from
/// `text`, replacing them with `[REDACTED]` (ADR-CAP-03, GC-CAP-07).
pub fn redact_secrets(text: &str, token: &str) -> String {
    let after_bearer = redact_bearer_suffixes(text);
    if token.is_empty() {
        return after_bearer;
    }

    let mut out = after_bearer.replace(token, REDACTED_PLACEHOLDER);
    let trimmed = token.trim();
    if !trimmed.is_empty() && trimmed != token {
        out = out.replace(trimmed, REDACTED_PLACEHOLDER);
    }
    out
}

fn redact_bearer_suffixes(text: &str) -> String {
    const PREFIX: &[u8] = b"bearer";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        if bytes.len() - cursor >= PREFIX.len()
            && bytes[cursor..cursor + PREFIX.len()].eq_ignore_ascii_case(PREFIX)
        {
            let before_ok = cursor == 0 || !bytes[cursor - 1].is_ascii_alphanumeric();
            let mut ws_end = cursor + PREFIX.len();
            while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
                ws_end += 1;
            }
            if before_ok && ws_end > cursor + PREFIX.len() && ws_end < bytes.len() {
                let mut cred_end = ws_end;
                while cred_end < bytes.len() && !is_bearer_delimiter(bytes[cred_end]) {
                    cred_end += 1;
                }
                if cred_end > ws_end {
                    out.push_str(&text[cursor..ws_end]);
                    out.push_str(REDACTED_PLACEHOLDER);
                    cursor = cred_end;
                    continue;
                }
            }
        }

        let Some(ch) = text[cursor..].chars().next() else {
            break;
        };
        out.push(ch);
        cursor += ch.len_utf8();
    }

    out
}

fn is_bearer_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(byte, b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'>')
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn file_beats_env() {
        let dir = tempdir().expect("tempdir");
        let token_path = dir.path().join("ingest.token");
        fs::write(&token_path, "tok-from-file\n").expect("write token file");

        let resolved = resolve_ingest_token(
            Some(&token_path),
            Some("tok-from-env"),
            Some("tok-from-flag"),
        )
        .expect("token file should take precedence");

        assert_eq!(resolved.as_str(), "tok-from-file");
        assert_eq!(resolved.authorization_header(), "Bearer tok-from-file");
        assert!(!format!("{resolved:?}").contains("tok-from-file"));
    }

    #[test]
    fn env_beats_flag() {
        let resolved = resolve_ingest_token(None, Some("tok-from-env"), Some("tok-from-flag"))
            .expect("env should beat flag when token file is absent");

        assert_eq!(resolved.as_str(), "tok-from-env");
    }

    #[test]
    fn empty_is_error() {
        let err = resolve_ingest_token(None, None, None).expect_err("all None must fail");
        assert_eq!(err, IngestAuthError::MissingToken);
        assert_eq!(err.code(), "missing_token");

        let err_blank =
            resolve_ingest_token(None, Some("   "), Some("\t\n")).expect_err("all blank must fail");
        assert_eq!(err_blank, IngestAuthError::MissingToken);
        assert_eq!(err_blank.code(), "missing_token");
    }

    #[test]
    fn unreadable_or_invalid_token_file_does_not_fallback_to_env() {
        let dir = tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist.token");
        let err_missing =
            resolve_ingest_token(Some(&missing), Some("tok-from-env"), Some("tok-from-flag"))
                .expect_err("unreadable token file must not fall back");
        assert!(matches!(
            err_missing,
            IngestAuthError::TokenFileUnreadable { .. }
        ));

        let nul_file = dir.path().join("nul.token");
        fs::write(&nul_file, b"tok\0bad").expect("write nul file");
        let err_nul =
            resolve_ingest_token(Some(&nul_file), Some("tok-from-env"), Some("tok-from-flag"))
                .expect_err("NUL in token file must not fall back");
        assert!(matches!(err_nul, IngestAuthError::TokenFileInvalid { .. }));

        let bad_utf8 = dir.path().join("bad-utf8.token");
        fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).expect("write bad utf8");
        let err_utf8 =
            resolve_ingest_token(Some(&bad_utf8), Some("tok-from-env"), Some("tok-from-flag"))
                .expect_err("non-UTF-8 token file must not fall back");
        assert!(matches!(err_utf8, IngestAuthError::TokenFileInvalid { .. }));
    }

    #[test]
    fn flag_used_when_file_and_env_absent() {
        let resolved =
            resolve_ingest_token(None, None, Some("tok-from-flag")).expect("flag fallback");
        assert_eq!(resolved.as_str(), "tok-from-flag");
    }

    #[test]
    fn redacts_bearer() {
        let raw_token = "cap_live_secret_987654";
        let input = format!(
            "request failed: Authorization: Bearer {raw_token}, fallback Bearer other_tok_xyz, raw={raw_token}"
        );
        let redacted = redact_secrets(&input, raw_token);

        assert!(
            !redacted.contains(raw_token),
            "raw token leaked: {redacted}"
        );
        assert!(
            !redacted.contains("other_tok_xyz"),
            "Bearer suffix leaked: {redacted}"
        );
        assert!(
            redacted.contains("Bearer [REDACTED]"),
            "expected Bearer placeholder: {redacted}"
        );
    }
}
