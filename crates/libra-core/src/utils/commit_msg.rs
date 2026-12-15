//! Commit message header & signature-splitting helpers shared across core and CLI layers.

use std::sync::LazyLock;

use regex::Regex;

/// Parsed commit extra-header view (`encoding` + `gpgsig` + message body).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitMsgHeaders<'a> {
    /// Trimmed commit message body (without leading `encoding` / `gpgsig` headers).
    pub message: &'a str,
    /// Optional armored PGP/SSH signature body (without the `gpgsig ` / `gpgsig-sha256 ` prefix).
    pub signature: Option<&'a str>,
    /// Optional `encoding <charset>` header value.
    pub encoding: Option<&'a str>,
}

/// Try to consume a leading `encoding <charset>\n` commit header line.
///
/// To avoid mistaking an ordinary commit subject that happens to begin with
/// the word `"encoding "` for a Git header, this only matches when `<charset>`
/// is a single non-empty ASCII non-whitespace token and the header line is
/// followed by EOF, a blank-line separator (`\n`), or another recognised commit
/// header (`gpgsig ` / `gpgsig-sha256 `).
fn strip_leading_encoding_header(input: &str) -> Option<(&str, &str)> {
    let after_prefix = input.strip_prefix("encoding ")?;
    let (line, rest) = match after_prefix.find('\n') {
        Some(idx) => (&after_prefix[..idx], &after_prefix[idx + 1..]),
        None => (after_prefix, ""),
    };
    let charset = line.strip_suffix('\r').unwrap_or(line);
    if charset.is_empty()
        || !charset
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b.is_ascii_whitespace())
    {
        return None;
    }
    let valid_follower = rest.is_empty()
        || rest.starts_with('\n')
        || rest.starts_with("\r\n")
        || rest.starts_with("gpgsig ")
        || rest.starts_with("gpgsig-sha256 ");
    if !valid_follower {
        return None;
    }
    Some((charset, rest))
}

/// Parse leading `encoding` and `gpgsig`/`gpgsig-sha256` headers out of a
/// stored commit message section.
pub fn parse_commit_headers(msg_gpg: &str) -> CommitMsgHeaders<'_> {
    // Accept both the SHA-1 (`gpgsig`) and SHA-256 (`gpgsig-sha256`) header
    // names that Git writes for signed commit objects.
    const SIG_PATTERN: &str = r"^gpgsig(?:-sha256)? (-----BEGIN (?:PGP|SSH) SIGNATURE-----[\s\S]*?-----END (?:PGP|SSH) SIGNATURE-----)";
    static SIG_REGEX: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(SIG_PATTERN).ok());

    let mut rest = msg_gpg;
    let mut encoding = None;
    let mut signature = None;

    if let Some((enc, after_enc)) = strip_leading_encoding_header(rest) {
        encoding = Some(enc);
        rest = after_enc;
    }

    if let Some(regex) = SIG_REGEX.as_ref()
        && let Some(caps) = regex.captures(rest)
        && let (Some(full), Some(sig)) = (caps.get(0), caps.get(1))
    {
        signature = Some(sig.as_str());
        rest = &rest[full.end()..];
        if let Some(after_nl) = rest.strip_prefix('\n') {
            rest = after_nl;
        } else if let Some(after_crlf) = rest.strip_prefix("\r\n") {
            rest = after_crlf;
        }
    }

    // Handle rare commits where `encoding` appears after `gpgsig`.
    if encoding.is_none()
        && let Some((enc, after_enc)) = strip_leading_encoding_header(rest)
    {
        encoding = Some(enc);
        rest = after_enc;
    }

    CommitMsgHeaders {
        message: rest.trim_start(),
        signature,
        encoding,
    }
}

/// Split a stored commit body into `(message, optional_signature)`.
///
/// Functional scope:
/// - Strips any leading `encoding <charset>` header and detects an embedded
///   `gpgsig` / `gpgsig-sha256` header at the start of the input (PGP or SSH).
/// - When a signature is present, returns the trimmed message body and a borrowed
///   slice covering only the signature block (without the leading `gpgsig ` prefix).
/// - When no signature header is found, returns the trimmed message body and
///   `None` for the signature.
///
/// Boundary conditions:
/// - The returned `&str` slices borrow from the original `msg_gpg` buffer; callers
///   must keep that buffer alive.
/// - Both PGP and SSH signature blocks are recognised; any other prefix (or a missing
///   prefix) is treated as a plain message.
/// - Leading whitespace on the message body is trimmed, but inner whitespace is kept
///   verbatim so that commit content survives a round-trip through this function.
pub fn parse_commit_msg(msg_gpg: &str) -> (&str, Option<&str>) {
    let parsed = parse_commit_headers(msg_gpg);
    (parsed.message, parsed.signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_commit_headers_strips_encoding_and_signature() {
        let sig = "-----BEGIN PGP SIGNATURE-----\n abc\n -----END PGP SIGNATURE-----";
        let body = format!("encoding ISO-8859-1\ngpgsig {sig}\n\nsubject line\n\nbody");
        let parsed = parse_commit_headers(&body);
        assert_eq!(parsed.encoding, Some("ISO-8859-1"));
        assert_eq!(parsed.signature, Some(sig));
        assert_eq!(parsed.message, "subject line\n\nbody");
        assert_eq!(parse_commit_msg(&body), ("subject line\n\nbody", Some(sig)));
    }

    #[test]
    fn parse_commit_headers_strips_encoding_only() {
        let body = "encoding ISO-8859-1\n\nsubject line\n";
        let parsed = parse_commit_headers(body);
        assert_eq!(parsed.encoding, Some("ISO-8859-1"));
        assert_eq!(parsed.signature, None);
        assert_eq!(parsed.message, "subject line\n");
    }

    #[test]
    fn parse_commit_headers_does_not_strip_plain_subject_starting_with_encoding() {
        let body = "encoding is fun\n\nsecond paragraph";
        let parsed = parse_commit_headers(body);
        assert_eq!(parsed.encoding, None);
        assert_eq!(parsed.signature, None);
        assert_eq!(parsed.message, body);
    }
}
