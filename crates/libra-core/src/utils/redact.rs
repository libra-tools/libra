//! Credential redaction helpers shared across command output and network
//! clients (fetch/remote/push, the D1 client, and the git-over-HTTPS client).
//!
//! The canonical entry point is `redact_url_credentials`, which strips
//! embedded userinfo (`user:token@`) from a URL before it is printed to a
//! terminal, written to a log, or embedded in an error message. Historically
//! this lived in `command::fetch`; it was hoisted here so `utils`-level network
//! clients can reuse it without depending on a command module (which would
//! invert the dependency direction).

use url::Url;

/// Exact query/fragment parameter names that carry bearer tokens, API keys,
/// signatures, or credentials in URLs.
const CREDENTIAL_QUERY_PARAMS: &[&str] = &[
    "token",
    "access_token",
    "access-token",
    "refresh_token",
    "refresh-token",
    "id_token",
    "id-token",
    "session_token",
    "session-token",
    "auth_token",
    "auth-token",
    "api_key",
    "api-key",
    "apikey",
    "key",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "pass",
    "auth",
    "sig",
    "signature",
    "awsaccesskeyid",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "private_token",
    "private-token",
    "oauth_token",
    "oauth-token",
    "client_secret",
    "client-secret",
    "credential",
    "credentials",
    "jwt",
    "session",
    "session_id",
    "sessionid",
    "sas",
];

/// Strip embedded credentials (userinfo and credential-bearing query or
/// fragment parameters) from a URL before printing it to the terminal,
/// persisting it in `FETCH_HEAD`, emitting JSON, or writing a log. Falls back
/// to the original string if the input has no URL scheme (e.g. SCP-style
/// `git@host:path` or local filesystem paths).
///
/// For SSH URLs, a bare username without a password (e.g. `git@`) is the
/// standard convention and is NOT redacted. Only URLs that carry a password
/// component, an HTTP(S) username (which is typically a token), or sensitive
/// query/fragment parameters are scrubbed.
///
/// # Arguments
/// * `raw` - the URL (or URL-like string) to redact.
///
/// # Returns
/// A URL string with any sensitive userinfo, query, and fragment credentials removed.
pub fn redact_url_credentials(raw: &str) -> String {
    if !raw.contains("://") {
        return raw.to_string();
    }
    if looks_like_standalone_url(raw) {
        return redact_single_url_credentials(raw);
    }
    redact_urls_in_text(raw)
}

fn is_url_scheme_continuation(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')
}

fn is_url_span_terminator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\'' | '"' | '`' | '<' | '>')
}

fn looks_like_standalone_url(raw: &str) -> bool {
    let Some(sep) = raw.find("://") else {
        return false;
    };
    let scheme = raw.as_bytes();
    if sep == 0
        || !scheme[0].is_ascii_alphabetic()
        || !scheme[1..sep]
            .iter()
            .all(|&b| is_url_scheme_continuation(b))
    {
        return false;
    }
    !raw.chars().any(is_url_span_terminator)
}

fn trim_unmatched_closing_delimiters(span: &str) -> &str {
    let mut trimmed = span;
    loop {
        if let Some(without) = trimmed.strip_suffix(')')
            && trimmed.matches(')').count() > trimmed.matches('(').count()
        {
            trimmed = without;
            continue;
        }
        if let Some(without) = trimmed.strip_suffix(']')
            && trimmed.matches(']').count() > trimmed.matches('[').count()
        {
            trimmed = without;
            continue;
        }
        break;
    }
    trimmed
}

fn redact_urls_in_text(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0usize;
    let mut search = 0usize;

    while let Some(rel) = value[search..].find("://") {
        let sep = search + rel;
        let mut scheme_start = sep;
        while scheme_start > cursor && is_url_scheme_continuation(bytes[scheme_start - 1]) {
            scheme_start -= 1;
        }
        if scheme_start == sep || !bytes[scheme_start].is_ascii_alphabetic() {
            search = sep + 3;
            continue;
        }

        let after_sep = sep + 3;
        let mut url_end = value.len();
        for (offset, ch) in value[after_sep..].char_indices() {
            if is_url_span_terminator(ch) {
                url_end = after_sep + offset;
                break;
            }
        }
        let span = trim_unmatched_closing_delimiters(&value[scheme_start..url_end]);
        let trimmed_end = scheme_start + span.len();
        if trimmed_end <= after_sep {
            search = after_sep;
            continue;
        }

        out.push_str(&value[cursor..scheme_start]);
        out.push_str(&redact_single_url_credentials(span));
        cursor = trimmed_end;
        search = trimmed_end;
    }

    out.push_str(&value[cursor..]);
    out
}

fn redact_single_url_credentials(raw: &str) -> String {
    let after_userinfo = match Url::parse(raw) {
        Ok(mut url) => {
            let raw_userinfo = url_userinfo(raw);
            let has_password = url.password().is_some()
                || raw_userinfo.is_some_and(|userinfo| userinfo.contains(':'));
            let is_http = matches!(url.scheme(), "http" | "https");
            let has_http_username =
                is_http && (!url.username().is_empty() || raw_userinfo.is_some());
            // Redact when there is a password (always sensitive) or when the
            // scheme is HTTP(S) and a username is present (likely a token).
            // For SSH, a bare username like "git" is conventional and harmless.
            if has_password || has_http_username {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                strip_url_userinfo(url.as_str()).unwrap_or_else(|| url.to_string())
            } else {
                raw.to_string()
            }
        }
        Err(_) => {
            let raw_userinfo = url_userinfo(raw);
            let is_http = url_scheme(raw).is_some_and(|scheme| {
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
            });
            if raw_userinfo.is_some_and(|userinfo| userinfo.contains(':'))
                || (is_http && raw_userinfo.is_some())
            {
                strip_url_userinfo(raw).unwrap_or_else(|| raw.to_string())
            } else {
                raw.to_string()
            }
        }
    };
    if after_userinfo.contains("://")
        && (after_userinfo.contains('?') || after_userinfo.contains('#'))
    {
        redact_url_query_and_fragment_credentials(&after_userinfo)
    } else {
        after_userinfo
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query_param_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            decoded.push(b' ');
        } else {
            decoded.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn is_credential_query_param_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if CREDENTIAL_QUERY_PARAMS.contains(&lower.as_str()) {
        return true;
    }
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("passphrase")
        || lower.contains("auth")
        || lower.contains("signature")
        || lower.contains("credential")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("cookie")
        || lower.contains("jwt")
        || lower.contains("session_id")
        || lower.contains("sessionid")
        || lower.contains("accesskeyid")
        || lower.ends_with("_key")
        || lower.ends_with("-key")
}

fn redact_param_list(segment: &str) -> (String, bool) {
    let mut changed = false;
    let mut rebuilt = String::with_capacity(segment.len());
    let mut pos = 0usize;
    while pos < segment.len() {
        let next_sep = segment[pos..].find(['&', ';']).map(|i| pos + i);
        let end = next_sep.unwrap_or(segment.len());
        let pair = &segment[pos..end];
        if let Some((raw_key, _raw_val)) = pair.split_once('=') {
            let decoded_key = percent_decode_query_param_name(raw_key);
            if is_credential_query_param_name(raw_key)
                || is_credential_query_param_name(&decoded_key)
            {
                rebuilt.push_str(raw_key);
                rebuilt.push_str("=<REDACTED>");
                changed = true;
            } else {
                rebuilt.push_str(pair);
            }
        } else {
            rebuilt.push_str(pair);
        }
        if let Some(sep_idx) = next_sep {
            rebuilt.push_str(&segment[sep_idx..sep_idx + 1]);
            pos = sep_idx + 1;
        } else {
            break;
        }
    }
    (rebuilt, changed)
}

fn redact_url_fragment(fragment: &str) -> (String, bool) {
    if let Some((frag_prefix, frag_query)) = fragment.split_once('?') {
        let (redacted_query, changed) = redact_param_list(frag_query);
        if changed {
            return (format!("{frag_prefix}?{redacted_query}"), true);
        }
        return (fragment.to_string(), false);
    }
    redact_param_list(fragment)
}

/// Redact credential-bearing query and fragment parameters from a URL or
/// scheme-less proxy address (e.g. `proxy.example:8080?access_token=...`).
pub fn redact_url_query_and_fragment_credentials(url: &str) -> String {
    let (before_frag, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let (prefix, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };

    let mut changed = false;
    let mut rebuilt = String::with_capacity(url.len());
    rebuilt.push_str(prefix);

    if let Some(q) = query {
        let (redacted_q, q_changed) = redact_param_list(q);
        rebuilt.push('?');
        rebuilt.push_str(&redacted_q);
        changed |= q_changed;
    }
    if let Some(frag) = fragment {
        let (redacted_frag, f_changed) = redact_url_fragment(frag);
        rebuilt.push('#');
        rebuilt.push_str(&redacted_frag);
        changed |= f_changed;
    }

    if changed { rebuilt } else { url.to_string() }
}

fn url_scheme(url: &str) -> Option<&str> {
    url.find("://").map(|scheme_end| &url[..scheme_end])
}

fn url_userinfo(url: &str) -> Option<&str> {
    let authority_start = url.find("://")? + 3;
    let authority_len = url[authority_start..]
        .find(['/', '?', '#'])
        .unwrap_or(url.len() - authority_start);
    let authority_end = authority_start + authority_len;
    let userinfo_end = url[authority_start..authority_end].rfind('@')?;

    Some(&url[authority_start..authority_start + userinfo_end])
}

fn strip_url_userinfo(url: &str) -> Option<String> {
    let authority_start = url.find("://")? + 3;
    let authority_len = url[authority_start..]
        .find(['/', '?', '#'])
        .unwrap_or(url.len() - authority_start);
    let authority_end = authority_start + authority_len;
    let userinfo_end = url[authority_start..authority_end].rfind('@')?;
    let host_start = authority_start + userinfo_end + 1;
    if host_start == authority_end {
        return None;
    }

    let mut redacted = String::with_capacity(url.len());
    redacted.push_str(&url[..authority_start]);
    redacted.push_str(&url[host_start..]);
    Some(redacted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_http_token_userinfo() {
        assert_eq!(
            redact_url_credentials("https://x-access-token:ghp_secret@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
    }

    #[test]
    fn strips_password_only() {
        assert_eq!(
            redact_url_credentials("https://user:pw@example.com/repo.git"),
            "https://example.com/repo.git"
        );
    }

    #[test]
    fn keeps_bare_ssh_username() {
        // A bare SSH username with no password is conventional and safe.
        assert_eq!(
            redact_url_credentials("ssh://git@example.com/repo.git"),
            "ssh://git@example.com/repo.git"
        );
    }

    #[test]
    fn redacts_ssh_password() {
        assert_eq!(
            redact_url_credentials("ssh://git:secret@example.com/repo.git"),
            "ssh://example.com/repo.git"
        );
    }

    #[test]
    fn unparseable_scp_style_passes_through() {
        // SCP-style has no scheme; without `://` there is nothing to strip.
        assert_eq!(
            redact_url_credentials("git@example.com:org/repo.git"),
            "git@example.com:org/repo.git"
        );
    }

    #[test]
    fn no_userinfo_is_unchanged() {
        assert_eq!(
            redact_url_credentials("https://example.com/repo.git"),
            "https://example.com/repo.git"
        );
    }

    #[test]
    fn redacts_query_and_fragment_credentials_preserving_benign_params() {
        assert_eq!(
            redact_url_credentials(
                "https://alice:pw@example.com/repo.git?access_token=t1&refresh_token=t2&ref=main#id_token=t3&state=ok"
            ),
            "https://example.com/repo.git?access_token=<REDACTED>&refresh_token=<REDACTED>&ref=main#id_token=<REDACTED>&state=ok"
        );
        assert_eq!(
            redact_url_credentials("https://idp.example/#/cb?session_token=s1&page=2"),
            "https://idp.example/#/cb?session_token=<REDACTED>&page=2"
        );
        // Bare local paths containing `?` or `#` (no `://`) stay untouched.
        assert_eq!(
            redact_url_credentials("/tmp/repo#access_token=not-a-url"),
            "/tmp/repo#access_token=not-a-url"
        );
    }

    #[test]
    fn redacts_embedded_urls_in_error_messages_and_schemeless_proxies() {
        assert_eq!(
            redact_url_credentials(
                "error sending request for url (http://ghp_onlytoken@127.0.0.1:9/repo.git/info/refs?access_token=sec&service=git-upload-pack)"
            ),
            "error sending request for url (http://127.0.0.1:9/repo.git/info/refs?access_token=<REDACTED>&service=git-upload-pack)"
        );
        assert_eq!(
            redact_url_credentials(
                "see https://en.wikipedia.org/wiki/Foo_(bar)?token=s1 and https://alice:pw@host/r#id_token=s2"
            ),
            "see https://en.wikipedia.org/wiki/Foo_(bar)?token=<REDACTED> and https://host/r#id_token=<REDACTED>"
        );
        assert_eq!(
            redact_url_query_and_fragment_credentials(
                "proxy.example:8080?access_token=short-secret&env=prod#id_token=frag-sec"
            ),
            "proxy.example:8080?access_token=<REDACTED>&env=prod#id_token=<REDACTED>"
        );
    }

    #[test]
    fn redacts_aws_presigned_query_credentials() {
        assert_eq!(
            redact_url_credentials(
                "https://bucket.s3.example/object?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAEXAMPLE%2F20261216%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Signature=deadbeef&X-Amz-Security-Token=tok&X-Amz-Expires=3600"
            ),
            "https://bucket.s3.example/object?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=<REDACTED>&X-Amz-Signature=<REDACTED>&X-Amz-Security-Token=<REDACTED>&X-Amz-Expires=3600"
        );
        assert_eq!(
            redact_url_credentials(
                "https://bucket.s3.example/object?AWSAccessKeyId=AKIAEXAMPLE&Expires=1700000000&Signature=abcdef"
            ),
            "https://bucket.s3.example/object?AWSAccessKeyId=<REDACTED>&Expires=1700000000&Signature=<REDACTED>"
        );
    }
}
