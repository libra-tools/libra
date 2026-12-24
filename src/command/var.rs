//! Implements `var` for printing Libra's identity variables.

use clap::Parser;
use git_internal::internal::object::signature::SignatureType;
use serde::Serialize;

use crate::{
    internal::{
        ai::observed_agents::Redactor,
        config::{LocalIdentityTarget, is_sensitive_key, is_vault_internal_key},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        redact::{redact_url_credentials, redact_url_query_and_fragment_credentials},
        util,
    },
};

/// `--help` examples shown in `libra var --help` output.
pub const VAR_EXAMPLES: &str = "\
EXAMPLES:
    libra var GIT_COMMITTER_IDENT    Print the configured committer identity
    libra var GIT_AUTHOR_IDENT       Print the configured author identity
    libra var -l                     List every supported variable
    libra var --json GIT_AUTHOR_IDENT  Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = VAR_EXAMPLES)]
pub struct VarArgs {
    /// List every supported variable as `NAME=value`.
    #[clap(short = 'l', long = "list")]
    pub list: bool,

    /// Variable name, for example `GIT_COMMITTER_IDENT`.
    #[clap(value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct VarOutput {
    name: String,
    value: String,
}

#[derive(Clone, Copy)]
enum VarKind {
    Committer,
    Author,
    Editor,
    SequenceEditor,
    Pager,
    DefaultBranch,
    ShellPath,
    AttrSystem,
    AttrGlobal,
    ConfigSystem,
    ConfigGlobal,
}

/// Variables this command understands, in Git's `var -l` order.
const SUPPORTED: [(&str, VarKind); 11] = [
    ("GIT_COMMITTER_IDENT", VarKind::Committer),
    ("GIT_AUTHOR_IDENT", VarKind::Author),
    ("GIT_EDITOR", VarKind::Editor),
    ("GIT_SEQUENCE_EDITOR", VarKind::SequenceEditor),
    ("GIT_PAGER", VarKind::Pager),
    ("GIT_DEFAULT_BRANCH", VarKind::DefaultBranch),
    ("GIT_SHELL_PATH", VarKind::ShellPath),
    ("GIT_ATTR_SYSTEM", VarKind::AttrSystem),
    ("GIT_ATTR_GLOBAL", VarKind::AttrGlobal),
    ("GIT_CONFIG_SYSTEM", VarKind::ConfigSystem),
    ("GIT_CONFIG_GLOBAL", VarKind::ConfigGlobal),
];

fn var_usage_error() -> CliError {
    CliError::unprefixed_failure("usage: git var (-l | <variable>)")
        .with_stable_code(StableErrorCode::CliInvalidArguments)
}

pub async fn execute(args: VarArgs) -> Result<(), String> {
    execute_safe(args, &OutputConfig::default())
        .await
        .map_err(|err| err.render())
}

pub async fn execute_safe(args: VarArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    if args.list {
        if args.name.is_some() {
            return Err(var_usage_error());
        }
        let mut variables = Vec::with_capacity(SUPPORTED.len());
        for (name, kind) in SUPPORTED {
            // Git's `var -l` skips variables that are legitimately unset
            // (e.g. missing identity or disabled config paths), while real
            // config read/corruption errors fail closed immediately.
            match variable_value(kind).await {
                Ok(value) => {
                    variables.push(VarOutput {
                        name: name.to_string(),
                        value,
                    });
                }
                Err(err)
                    if matches!(kind, VarKind::Pager)
                        && err.stable_code() == StableErrorCode::IoReadFailed =>
                {
                    return Err(err);
                }
                Err(_) => {}
            }
        }
        variables.extend(list_cascaded_config_entries().await?);
        if output.is_json() {
            return emit_json_data("var", &variables, output);
        }
        let mut text = String::new();
        for variable in &variables {
            text.push_str(&format!("{}={}\n", variable.name, variable.value));
        }
        return write_var_output(&text);
    }

    let Some(name) = args.name else {
        return Err(var_usage_error());
    };
    let Some(kind) = SUPPORTED
        .iter()
        .find(|(supported, _)| *supported == name)
        .map(|(_, kind)| *kind)
    else {
        return Err(var_usage_error());
    };
    let value = variable_value(kind).await?;
    let result = VarOutput { name, value };
    if output.is_json() {
        return emit_json_data("var", &result, output);
    }
    write_var_output(&format!("{}\n", result.value))
}

/// Resolve one supported variable; the identity kinds reuse the commit
/// signature resolvers, the editor kinds reuse the editor resolvers, and
/// `GIT_PAGER` delegates to the shared Git-precedence pager resolver.
async fn variable_value(kind: VarKind) -> CliResult<String> {
    match kind {
        VarKind::Author | VarKind::Committer => ident_value(kind).await,
        VarKind::Editor => editor_value().await,
        VarKind::SequenceEditor => sequence_editor_value().await,
        VarKind::Pager => pager_value().await,
        VarKind::DefaultBranch => default_branch_value().await,
        VarKind::ShellPath => Ok(shell_path_value()),
        VarKind::AttrSystem => Err(CliError::silent_exit(1)),
        VarKind::AttrGlobal => attr_global_value().await,
        VarKind::ConfigSystem => config_system_value(),
        VarKind::ConfigGlobal => config_global_value(),
    }
}

/// `GIT_PAGER`: resolved via the shared pager policy
/// (`LIBRA_PAGER=never` > `GIT_PAGER` > `core.pager` > `PAGER` > `less`,
/// returning `cat` when explicitly empty or disabled).
async fn pager_value() -> CliResult<String> {
    crate::utils::pager::resolve_pager_command().await
}

/// `GIT_SHELL_PATH`: POSIX shell path used to invoke hooks/pagers/tools.
fn shell_path_value() -> String {
    #[cfg(unix)]
    {
        "/bin/sh".to_string()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "sh".to_string())
    }
}

fn config_system_disabled() -> bool {
    std::env::var("GIT_CONFIG_NOSYSTEM")
        .ok()
        .and_then(|raw| crate::internal::config::parse_git_config_bool(&raw))
        .unwrap_or(false)
}

/// `GIT_CONFIG_SYSTEM`: respects `GIT_CONFIG_NOSYSTEM` (exit 1 when truthy),
/// explicit `GIT_CONFIG_SYSTEM`, else Libra's system config database path.
fn config_system_value() -> CliResult<String> {
    if config_system_disabled() {
        return Err(CliError::silent_exit(1));
    }
    if let Ok(explicit) = std::env::var("GIT_CONFIG_SYSTEM") {
        if explicit.is_empty() {
            return Err(CliError::silent_exit(1));
        }
        return Ok(explicit);
    }
    libra_core::internal::scoped_config::ConfigScope::System
        .get_config_path()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.display().to_string())
        .ok_or_else(|| CliError::silent_exit(1))
}

/// `GIT_CONFIG_GLOBAL`: respects explicit `GIT_CONFIG_GLOBAL` (exit 1 when
/// empty, matching Git), else Libra's active global config database path.
fn config_global_value() -> CliResult<String> {
    if let Ok(explicit) = std::env::var("GIT_CONFIG_GLOBAL") {
        if explicit.is_empty() {
            return Err(CliError::silent_exit(1));
        }
        return Ok(explicit);
    }
    crate::internal::config::global_config_resolution()
        .map(|resolution| resolution.path.display().to_string())
        .filter(|path| !path.is_empty())
        .ok_or_else(|| CliError::silent_exit(1))
}

/// Enumerate cascaded config entries across system -> global -> local ->
/// worktree -> CLI `-c` overrides for `libra var -l`.
async fn list_cascaded_config_entries() -> CliResult<Vec<VarOutput>> {
    use libra_core::internal::scoped_config::{ConfigScope, ScopedConfig};

    let skip_system = config_system_disabled()
        || std::env::var("GIT_CONFIG_SYSTEM").is_ok_and(|value| value.is_empty());
    let skip_global = std::env::var("GIT_CONFIG_GLOBAL").is_ok_and(|value| value.is_empty());

    let mut out = Vec::new();
    for scope in ConfigScope::SYSTEM_TO_LOCAL_ORDER {
        if scope == ConfigScope::System && skip_system {
            continue;
        }
        if scope == ConfigScope::Global && skip_global {
            continue;
        }
        let entries = match ScopedConfig::list_all(scope).await {
            Ok(entries) => entries,
            Err(error) if is_absent_config_scope_error(scope, &error) => continue,
            Err(error) => return Err(config_scope_read_error(scope, error)),
        };
        for entry in entries {
            if entry.key.to_ascii_lowercase().starts_with("upgrade.") {
                continue;
            }
            let (name, value) = redact_var_config_entry(&entry.key, &entry.value, entry.encrypted);
            out.push(VarOutput { name, value });
        }
    }
    if let Some(cli_overrides) = crate::internal::config::current_cli_config_overrides() {
        for entry in cli_overrides.entries() {
            if entry.raw_key.to_ascii_lowercase().starts_with("upgrade.") {
                continue;
            }
            let (name, value) = redact_var_config_entry(&entry.raw_key, &entry.value, false);
            out.push(VarOutput { name, value });
        }
    }
    Ok(out)
}

fn is_absent_config_scope_error(
    scope: libra_core::internal::scoped_config::ConfigScope,
    error: &str,
) -> bool {
    use libra_core::internal::scoped_config::{ConfigScope, scope_name};

    match scope {
        ConfigScope::System | ConfigScope::Global => {
            error.starts_with("NOT_FOUND:")
                || error
                    == format!(
                        "Could not determine config path for {} scope",
                        scope_name(scope)
                    )
        }
        ConfigScope::Worktree => {
            error.starts_with("NOT_FOUND:")
                || error == "Could not determine config path for worktree scope"
        }
        ConfigScope::Local => {
            error.starts_with("fatal: not a libra repository")
                && util::try_get_storage_path(None).is_err()
        }
    }
}

fn config_scope_read_error(
    scope: libra_core::internal::scoped_config::ConfigScope,
    error: String,
) -> CliError {
    let scope_label = libra_core::internal::scoped_config::scope_name(scope);
    if let Some(rest) = error.strip_prefix("UNREADABLE:") {
        let mut parts = rest.splitn(2, ':');
        let path = parts.next().unwrap_or("");
        let reason = parts.next().unwrap_or("Permission denied");
        return CliError::fatal(format!(
            "unable to read {scope_label} config '{path}': {reason}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed);
    }
    CliError::fatal(format!("failed to read {scope_label} config: {error}"))
        .with_stable_code(StableErrorCode::IoReadFailed)
}

fn is_redacted_config_key(key: &str) -> bool {
    if is_vault_internal_key(key) || is_sensitive_key(key) {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    if lower == "http.extraheader"
        || (lower.starts_with("http.") && lower.ends_with(".extraheader"))
    {
        return true;
    }
    let last_segment = lower.rsplit('.').next().unwrap_or(&lower);
    let normalized: String = last_segment
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect();
    if normalized.ends_with("pubkey") || normalized.ends_with("publickey") {
        return false;
    }
    normalized.contains("passphrase") || normalized.contains("passwd")
}

fn is_proxy_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(lower.as_str(), "http.proxy" | "https.proxy")
        || ((lower.starts_with("http.")
            || lower.starts_with("https.")
            || lower.starts_with("remote."))
            && lower.ends_with(".proxy"))
}

fn is_http_header_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_sensitive_http_header_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    ) || lower_name.contains("token")
        || lower_name.contains("auth")
        || lower_name.contains("secret")
        || lower_name.contains("api-key")
        || lower_name.contains("apikey")
        || lower_name.contains("api_key")
        || lower_name.contains("credential")
        || lower_name.contains("session")
        || lower_name.contains("passphrase")
        || lower_name.contains("password")
        || lower_name.contains("passwd")
        || lower_name.contains("signature")
        || lower_name.ends_with("-key")
        || lower_name.ends_with("_key")
}

/// Standard IANA and common HTTP authentication scheme prefixes accepted
/// without a leading `Authorization:` header name.
const BARE_AUTH_SCHEMES: &[&str] = &[
    "bearer",
    "basic",
    "digest",
    "token",
    "negotiate",
    "ntlm",
    "oauth",
    "hoba",
    "mutual",
    "scram-sha-1",
    "scram-sha-256",
    "vapid",
    "dpop",
    "gnap",
    "privatetoken",
    "concealed",
    "apikey",
    "api-key",
    "aws4-hmac-sha256",
    "mac",
    "hawk",
    "signature",
    "bot",
    "ssws",
    "splunk",
];

fn looks_like_auth_header_value(value: &str) -> bool {
    value.lines().any(|line| {
        let trimmed = line.trim();
        if let Some((raw_header, _raw_val)) = trimmed.split_once(':') {
            let header_name = raw_header.trim();
            if is_http_header_token(header_name)
                && is_sensitive_http_header_name(&header_name.to_ascii_lowercase())
            {
                return true;
            }
        }
        if let Some((raw_scheme, rest)) = trimmed.split_once(|c: char| c.is_ascii_whitespace())
            && !rest.trim().is_empty()
            && BARE_AUTH_SCHEMES.contains(&raw_scheme.to_ascii_lowercase().as_str())
        {
            return true;
        }
        false
    })
}

fn redact_single_url(raw: &str) -> String {
    redact_url_credentials(raw)
}

fn redact_urls_in_value(value: &str) -> String {
    redact_url_credentials(value)
}

fn redact_config_key(key: &str) -> String {
    if !key.contains("://") {
        return key.to_string();
    }
    if let Some((section, rest)) = key.split_once('.')
        && let Some((subsection, variable)) = rest.rsplit_once('.')
        && subsection.contains("://")
    {
        return format!("{section}.{}.{variable}", redact_single_url(subsection));
    }
    redact_urls_in_value(key)
}

fn redact_var_config_entry(key: &str, value: &str, encrypted: bool) -> (String, String) {
    let redacted_key = redact_config_key(key);
    if encrypted || is_redacted_config_key(key) || looks_like_auth_header_value(value) {
        return (redacted_key, "<REDACTED>".to_string());
    }

    let mut candidate = if is_proxy_config_key(key) && !value.contains("://") {
        let trimmed = value.trim();
        let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
        let without_userinfo = if let Some(at_idx) = authority.rfind('@') {
            if at_idx + 1 < authority.len() {
                trimmed[at_idx + 1..].to_string()
            } else {
                "<REDACTED>".to_string()
            }
        } else {
            value.to_string()
        };
        if without_userinfo == "<REDACTED>" {
            without_userinfo
        } else {
            redact_url_query_and_fragment_credentials(&without_userinfo)
        }
    } else {
        redact_urls_in_value(value)
    };

    let (redacted_bytes, report) = Redactor::new_default().redact(candidate.as_bytes());
    if report.match_count() > 0 {
        candidate = String::from_utf8(redacted_bytes.into_inner())
            .unwrap_or_else(|_| "<REDACTED>".to_string());
    }

    (redacted_key, candidate)
}

/// `GIT_DEFAULT_BRANCH`: what `libra init` would use.
async fn default_branch_value() -> CliResult<String> {
    let configured = crate::internal::config::read_cascaded_config_value(
        LocalIdentityTarget::CurrentRepo,
        "init.defaultBranch",
    )
    .await
    .map_err(|error| CliError::failure(format!("failed to read init.defaultBranch: {error:#}")))?;
    Ok(configured
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "main".to_string()))
}

/// `GIT_ATTR_GLOBAL`: `core.attributesFile` (expanded), else the XDG/HOME
/// default; with neither configured nor discoverable, Git exits 1 with no
/// output and so do we.
async fn attr_global_value() -> CliResult<String> {
    let workdir = std::env::current_dir().map_err(|error| {
        CliError::io(format!("failed to resolve the current directory: {error}"))
    })?;
    if let Some(configured) =
        crate::utils::util::optional_cascaded_config_path("core.attributesFile", &workdir)
    {
        return Ok(configured.display().to_string());
    }
    default_global_attributes_path()
        .map(|path| path.display().to_string())
        .ok_or_else(|| CliError::silent_exit(1))
}

fn default_global_attributes_path() -> Option<std::path::PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = std::path::PathBuf::from(xdg);
        if path.is_absolute() && !path.as_os_str().is_empty() {
            return Some(path.join("git").join("attributes"));
        }
    }
    crate::utils::util::home_dir().map(|home| home.join(".config").join("git").join("attributes"))
}

/// `GIT_EDITOR`: `GIT_EDITOR` > `core.editor` > `VISUAL` > `EDITOR`, then the
/// platform default editor. Unix keeps Git's `TERM` gate (`vi` unless `TERM`
/// is usable, otherwise exit 1 with no output); Windows probes `vi`/`vim` and
/// falls back to `notepad.exe` without requiring `$TERM`.
async fn editor_value() -> CliResult<String> {
    if let Some(editor) = crate::command::editor::resolve_editor().await {
        return Ok(editor);
    }
    fallback_editor()
}

/// `GIT_SEQUENCE_EDITOR`: the `rebase -i` chain (`GIT_SEQUENCE_EDITOR` >
/// `sequence.editor` > the editor resolution), then Git's terminal fallback.
async fn sequence_editor_value() -> CliResult<String> {
    if let Some(editor) = crate::command::editor::resolve_sequence_editor().await {
        return Ok(editor);
    }
    fallback_editor()
}

fn fallback_editor() -> CliResult<String> {
    fallback_editor_for_platform(
        cfg!(windows),
        std::env::var("TERM").ok().as_deref(),
        &crate::command::editor::default_interactive_editor(),
    )
}

fn fallback_editor_for_platform(
    is_windows: bool,
    term: Option<&str>,
    default_editor: &str,
) -> CliResult<String> {
    if is_windows {
        return Ok(default_editor.to_string());
    }
    match term {
        Some(term) if term != "dumb" => Ok(default_editor.to_string()),
        _ => Err(CliError::silent_exit(1)),
    }
}

/// Build `Name <email> <unix-ts> <±hhmm>` from the same signature resolvers
/// `libra commit` uses, so `var` reports exactly what a commit would write.
async fn ident_value(kind: VarKind) -> CliResult<String> {
    let signature_kind = match kind {
        VarKind::Author => SignatureType::Author,
        _ => SignatureType::Committer,
    };
    let (signature, _) = if matches!(signature_kind, SignatureType::Author) {
        crate::command::commit::create_author_signature().await
    } else {
        crate::command::commit::create_committer_signature().await
    }
    .map_err(CliError::from)?;
    Ok(format!(
        "{} <{}> {} {}",
        signature.name, signature.email, signature.timestamp, signature.timezone
    ))
}

fn write_var_output(text: &str) -> CliResult<()> {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .map_err(|error| CliError::io(format!("failed to write 'var' output: {error}")))?;
    stdout
        .flush()
        .map_err(|error| CliError::io(format!("failed to flush 'var' output: {error}")))
}

#[cfg(test)]
mod tests {
    use libra_core::internal::scoped_config::ConfigScope;

    use super::{
        fallback_editor_for_platform, is_absent_config_scope_error, redact_var_config_entry,
    };

    #[test]
    fn windows_var_editor_fallback_ignores_missing_term() {
        assert_eq!(
            fallback_editor_for_platform(true, None, "notepad.exe")
                .expect("Windows does not require TERM"),
            "notepad.exe"
        );
        assert!(
            fallback_editor_for_platform(false, None, "vi").is_err(),
            "Unix keeps Git's TERM dumb-terminal gate"
        );
    }

    #[test]
    fn redact_var_config_entry_scrubs_credentials_and_preserves_plain_values() {
        assert_eq!(
            redact_var_config_entry("user.name", "C O Mitter", false),
            ("user.name".to_string(), "C O Mitter".to_string())
        );
        assert_eq!(
            redact_var_config_entry("remote.origin.url", "https://example.com/repo.git", false),
            (
                "remote.origin.url".to_string(),
                "https://example.com/repo.git".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry(
                "remote.origin.url",
                "https://user:secret-tok@example.com/org/repo.git",
                false
            ),
            (
                "remote.origin.url".to_string(),
                "https://example.com/org/repo.git".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry(
                "remote.origin.url",
                "https://example.com/org/repo.git?access_token=topsecret&ref=main",
                false
            ),
            (
                "remote.origin.url".to_string(),
                "https://example.com/org/repo.git?access_token=<REDACTED>&ref=main".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry("http.extraHeader", "Authorization: Bearer my-secret", false),
            ("http.extraHeader".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry(
                "http.https://example.com.extraHeader",
                "Authorization: Basic dXNlcjpwYXNz",
                false
            ),
            (
                "http.https://example.com.extraHeader".to_string(),
                "<REDACTED>".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry(
                "http.https://alice:pw@example.com.extraHeader",
                "Authorization: Basic dXNlcjpwYXNz",
                false
            ),
            (
                "http.https://example.com/.extraHeader".to_string(),
                "<REDACTED>".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry("custom.api_token", "plaintext-secret", false),
            ("custom.api_token".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry("http.proxy", "alice:secret@proxy.corp:8080", false),
            ("http.proxy".to_string(), "proxy.corp:8080".to_string())
        );
        assert_eq!(
            redact_var_config_entry(
                "remote.origin.url",
                "https://example.com/org/repo.git?refresh_token=refresh-secret-123&id_token=id-tok-456&ref=main",
                false
            ),
            (
                "remote.origin.url".to_string(),
                "https://example.com/org/repo.git?refresh_token=<REDACTED>&id_token=<REDACTED>&ref=main"
                    .to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry(
                "custom.multiurl",
                "mirror https://alice:pw1@host.example/a?refresh_token=r1 and https://host.example/b?session_token=s2",
                false
            ),
            (
                "custom.multiurl".to_string(),
                "mirror https://host.example/a?refresh_token=<REDACTED> and https://host.example/b?session_token=<REDACTED>"
                    .to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry("custom.header", "Authorization: Bearer abc123", false),
            ("custom.header".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry("custom.header", "X-Auth-Token: opaque-secret", false),
            ("custom.header".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry("custom.header", "X-Access-Token: opaque-access", false),
            ("custom.header".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry("custom.header", "X-Session-Token: sess-secret", false),
            ("custom.header".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry(
                "custom.callback",
                "https://idp.example/callback#access_token=opaque-frag-tok&state=ok",
                false
            ),
            (
                "custom.callback".to_string(),
                "https://idp.example/callback#access_token=<REDACTED>&state=ok".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry(
                "custom.spacb",
                "https://idp.example/#/cb?refresh_token=spa-frag-ref&page=1",
                false
            ),
            (
                "custom.spacb".to_string(),
                "https://idp.example/#/cb?refresh_token=<REDACTED>&page=1".to_string()
            )
        );
        assert_eq!(
            redact_var_config_entry("custom.auth1", "Negotiate opaque-ticket", false),
            ("custom.auth1".to_string(), "<REDACTED>".to_string())
        );
        assert_eq!(
            redact_var_config_entry("custom.auth2", "OAuth oauth_signature=opaque-value", false),
            ("custom.auth2".to_string(), "<REDACTED>".to_string())
        );
        let (_, redacted_gh) = redact_var_config_entry(
            "custom.note",
            "ghp_123456789012345678901234567890123456",
            false,
        );
        assert!(!redacted_gh.contains("ghp_1234567890"));
        assert!(redacted_gh.contains("<REDACTED"));
    }

    #[test]
    fn absent_scope_error_distinguishes_missing_from_corruption() {
        assert!(is_absent_config_scope_error(
            ConfigScope::Global,
            "NOT_FOUND:/tmp/config.db"
        ));
        assert!(is_absent_config_scope_error(
            ConfigScope::System,
            "NOT_FOUND:/etc/libra/config.db"
        ));
        assert!(is_absent_config_scope_error(
            ConfigScope::Worktree,
            "NOT_FOUND:/tmp/worktree/config.db"
        ));
        assert!(!is_absent_config_scope_error(
            ConfigScope::Global,
            "UNREADABLE:/tmp/config.db:Permission denied"
        ));
        assert!(!is_absent_config_scope_error(
            ConfigScope::Global,
            "Failed to connect to global config database: file is not a database"
        ));
        assert!(!is_absent_config_scope_error(
            ConfigScope::System,
            "Failed to connect to system config database: file is not a database"
        ));
        assert!(!is_absent_config_scope_error(
            ConfigScope::Worktree,
            "storage corruption detected"
        ));
    }
}
