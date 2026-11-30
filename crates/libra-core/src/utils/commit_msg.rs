//! Commit message signature-splitting helper shared across core and CLI layers.

use std::sync::LazyLock;

use regex::Regex;

/// Split a stored commit body into `(message, optional_signature)`.
///
/// Functional scope:
/// - Detects an embedded `gpgsig` header at the start of the input (PGP or SSH).
/// - When a signature is present, returns the trimmed message body and a borrowed
///   slice covering only the signature block (without the leading `gpgsig ` prefix).
/// - When no signature header is found, returns the trimmed input as the message and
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
    // Accept both the SHA-1 (`gpgsig`) and SHA-256 (`gpgsig-sha256`) header
    // names that Git writes for signed commit objects.
    const SIG_PATTERN: &str = r"^gpgsig(?:-sha256)? (-----BEGIN (?:PGP|SSH) SIGNATURE-----[\s\S]*?-----END (?:PGP|SSH) SIGNATURE-----)";
    static SIG_REGEX: LazyLock<Regex> = LazyLock::new(|| {
        // INVARIANT: SIG_PATTERN is a validated regex literal checked in tests.
        Regex::new(SIG_PATTERN).expect("SIG_PATTERN must compile")
    });

    if let Some(caps) = SIG_REGEX.captures(msg_gpg) {
        // INVARIANT: SIG_PATTERN defines capture group 1 for the full signature body.
        let signature = caps
            .get(1)
            .expect("SIG_PATTERN must capture the signature body")
            .as_str();

        // Slice from the end of the whole match (`gpgsig[-sha256] <signature>`),
        // which is robust to the variable-length header prefix.
        let header_end = caps
            .get(0)
            .expect("SIG_PATTERN match must include group 0")
            .end();
        let message = msg_gpg[header_end..].trim_start();
        (message, Some(signature))
    } else {
        (msg_gpg.trim_start(), None)
    }
}
