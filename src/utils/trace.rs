//! Process-level `LIBRA_TRACE` and `GIT_TRACE` compatibility tracing.
//!
//! Design decisions (`docs/development/plan/issues/663.md`, `GIC-06`):
//! - **ADR-TR-01:** `LIBRA_TRACE` takes precedence over `GIT_TRACE`. When both
//!   are set and `LIBRA_TRACE` selects an active sink, a single precedence line
//!   (`trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE`) is emitted
//!   to that sink. When `LIBRA_TRACE` is `0` or `false`, tracing is silently
//!   disabled even if `GIT_TRACE` is set.
//! - **GIC-06 (`DEFER-I663-02/03/05`):** Built-in command trace lines emit the
//!   executed command and Git-compatible shell-quoted arguments
//!   (`trace: built-in: [<ISO8601> ]libra <command> [<quoted-args...>]`), while
//!   redacting sensitive flags, tokens, passwords, vault/credential config
//!   values, bearer/basic headers, secret env pairs, and URL credentials
//!   through [`redact_trace_url`]. Child process launches emit
//!   `trace: run_command: ...` / `trace: exec: ...` lines and inherit
//!   `LIBRA_TRACE` / `GIT_TRACE`.
//! - **ADR-TR-03:** Zero overhead (no allocation, no I/O) when neither env var
//!   is set. File sinks are opened without following symlinks (`O_NOFOLLOW`)
//!   and without blocking on FIFOs (`O_NONBLOCK` + regular-file verification).
//!   Sink open/write failures warn once on stderr and disable tracing without
//!   changing the command exit code.
//! - **ADR-TR-04:** Numeric file descriptors (`0..=1023`) are Unix-only and
//!   written via `libc::write` without duplicating or closing the caller's fd.

use std::{
    ffi::OsStr,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{SecondsFormat, Utc};

/// Placeholder emitted in place of redacted secret/credential values.
pub const REDACTED_PLACEHOLDER: &str = "<REDACTED>";

static STARTUP_TRACE_EMITTED: AtomicBool = AtomicBool::new(false);

/// Environment variable for Libra-native built-in command tracing.
pub const LIBRA_TRACE_ENV: &str = "LIBRA_TRACE";
/// Git-compatible fallback tracing environment variable.
pub const GIT_TRACE_ENV: &str = "GIT_TRACE";

/// Highest Unix file descriptor number accepted by `LIBRA_TRACE` / `GIT_TRACE`.
pub const MAX_TRACE_FD: u32 = 1023;

/// Fixed warning printed when a trace file or fd cannot be opened/written.
pub const WARN_CANNOT_OPEN: &str = "warning: LIBRA_TRACE disabled: cannot open trace target";
/// Fixed warning printed when a numeric fd exceeds [`MAX_TRACE_FD`].
pub const WARN_FD_OUT_OF_RANGE: &str = "warning: LIBRA_TRACE disabled: fd out of range";
/// Fixed warning printed when a numeric fd is requested on a non-Unix platform.
pub const WARN_FD_UNSUPPORTED: &str =
    "warning: LIBRA_TRACE disabled: fd unsupported on this platform";

/// Precedence marker line emitted when `LIBRA_TRACE` overrides `GIT_TRACE`.
pub const PRECEDENCE_LINE: &str = "trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE";

/// Static allowlist of Libra top-level commands and aliases. Only strings from
/// this table (or `"version"` / `"help"` / `"cli"`) may appear as the command
/// field in a trace line, preventing arbitrary argument values from leaking.
const KNOWN_COMMANDS: &[&str] = &[
    "add",
    "agent",
    "alternates",
    "am",
    "apply",
    "archive",
    "auth",
    "automation",
    "bisect",
    "blame",
    "br",
    "branch",
    "bundle",
    "cache",
    "cat-file",
    "cfg",
    "check-attr",
    "check-ignore",
    "check-mailmap",
    "checkout",
    "cherry-pick",
    "ci",
    "clean",
    "clone",
    "cloud",
    "commit",
    "commit-tree",
    "completions",
    "config",
    "count-objects",
    "cp",
    "credential",
    "delete",
    "deps",
    "desc",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-pairs",
    "diff-tree",
    "dirty",
    "fast-export",
    "fast-import",
    "fetch",
    "file",
    "fmt-merge-msg",
    "for-each-ref",
    "format-patch",
    "fsck",
    "gc",
    "grep",
    "hash-object",
    "help",
    "hist",
    "history",
    "hooks",
    "hydrate",
    "index-pack",
    "init",
    "investigate",
    "layer",
    "lfs",
    "log",
    "logfile",
    "login",
    "logout",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "mailinfo",
    "maintenance",
    "media",
    "mega2",
    "memory",
    "merge",
    "merge-base",
    "merge-file",
    "mergetool",
    "metadata",
    "mktree",
    "multi-pack-index",
    "mv",
    "notes",
    "op",
    "open",
    "pack-objects",
    "pack-refs",
    "pull",
    "push",
    "rb",
    "read-tree",
    "rebase",
    "receive-pack",
    "reflog",
    "remote",
    "remove",
    "repack",
    "replace",
    "rerere",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "review",
    "revision",
    "rm",
    "sandbox",
    "service",
    "shortlog",
    "show",
    "show-ref",
    "slog",
    "sparse-view",
    "st",
    "stash",
    "status",
    "submodule",
    "sw",
    "switch",
    "symbolic-ref",
    "tag",
    "ui",
    "unstage",
    "update-index",
    "update-ref",
    "upgrade",
    "upload-pack",
    "var",
    "verify-commit",
    "verify-pack",
    "whoami",
    "worktree",
    "write-tree",
    "wt",
];

/// Static allowlist of safe subcommand names for multi-subcommand top-level
/// commands. Any token outside this allowlist is omitted.
fn known_subcommand(command: &str, candidate: &str) -> Option<&'static str> {
    let allowed: &[&str] = match command {
        "logfile" => &["info"],
        "memory" => &["status", "list", "show", "rebuild", "recall", "search"],
        "stash" => &[
            "push", "pop", "apply", "list", "drop", "clear", "show", "branch",
        ],
        "remote" => &[
            "add", "remove", "rm", "rename", "show", "get-url", "set-url", "prune",
        ],
        "worktree" | "wt" => &[
            "add", "list", "remove", "prune", "lock", "unlock", "move", "repair",
        ],
        "lfs" => &["track", "untrack", "ls-files", "locks", "lock", "unlock"],
        "notes" => &["add", "append", "copy", "edit", "list", "remove", "show"],
        "bisect" => &["start", "good", "bad", "reset", "skip", "log", "run"],
        "reflog" => &["show", "expire", "delete", "exists"],
        _ => return None,
    };
    allowed.iter().copied().find(|&sub| sub == candidate)
}

/// Trace formatting verbosity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceLevel {
    /// Level 1 (`1` / `true` / file / fd): `trace: built-in: <command>[ <sub>] invoke`
    Standard,
    /// Level 2 (`2`): `trace: built-in: <ISO8601> <command>[ <sub>] invoke`
    Timestamped,
}

/// Classification of a raw string as a Unix file descriptor (`ADR-TR-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdClassification {
    /// Valid Unix file descriptor in `0..=1023`.
    Fd(u32),
    /// Pure ASCII digits representing an integer greater than `1023`.
    OutOfRange,
    /// Pure ASCII digits on a non-Unix target (`unix == false`).
    Unsupported,
    /// Not a non-negative ASCII integer descriptor.
    Invalid,
}

/// Classify a raw string as a Unix file descriptor for `LIBRA_TRACE` / `GIT_TRACE`.
///
/// Pure function so non-Unix `Unsupported` handling can be unit-tested on any
/// host (`ADR-TR-04`, `I663-04` AC6/AC7).
pub fn classify_fd(raw: &str, unix: bool) -> FdClassification {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return FdClassification::Invalid;
    }
    if !unix {
        return FdClassification::Unsupported;
    }
    match raw.parse::<u32>() {
        Ok(fd) if fd <= MAX_TRACE_FD => FdClassification::Fd(fd),
        _ => FdClassification::OutOfRange,
    }
}

/// Output target selected by a trace environment value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceTarget {
    /// Emit trace lines to process stderr at the given level.
    Stderr(TraceLevel),
    /// Create or append trace lines to an absolute filesystem path.
    File(PathBuf),
    /// Write trace lines directly to an inherited Unix file descriptor (`3..=1023`).
    Fd(u32),
}

/// Result of resolving `LIBRA_TRACE` and `GIT_TRACE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceResolution {
    /// Neither variable is set, or the winning variable explicitly disables tracing.
    Off,
    /// Active tracing target. `overrides_git_trace` is `true` when both
    /// `LIBRA_TRACE` and a non-empty `GIT_TRACE` were set.
    Enabled {
        target: TraceTarget,
        overrides_git_trace: bool,
    },
    /// Invalid or unsupported target; warn once on stderr and disable tracing.
    DisabledWithWarning(&'static str),
}

/// Parse a single trace env value (from `LIBRA_TRACE` or `GIT_TRACE`).
pub fn parse_trace_value(raw: &OsStr, unix: bool) -> TraceResolution {
    if raw.is_empty() {
        return TraceResolution::Off;
    }
    if let Some(s) = raw.to_str() {
        if s == "0" || s.eq_ignore_ascii_case("false") {
            return TraceResolution::Off;
        }
        if s == "1" || s.eq_ignore_ascii_case("true") {
            return TraceResolution::Enabled {
                target: TraceTarget::Stderr(TraceLevel::Standard),
                overrides_git_trace: false,
            };
        }
        if s == "2" {
            return TraceResolution::Enabled {
                target: TraceTarget::Stderr(TraceLevel::Timestamped),
                overrides_git_trace: false,
            };
        }
    }

    let path = Path::new(raw);
    if path.is_absolute() {
        return TraceResolution::Enabled {
            target: TraceTarget::File(path.to_path_buf()),
            overrides_git_trace: false,
        };
    }

    let Some(s) = raw.to_str() else {
        return TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN);
    };

    match classify_fd(s, unix) {
        FdClassification::Fd(2) => TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        },
        // Never write trace lines to stdin (0) or stdout (1).
        FdClassification::Fd(0 | 1) => TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN),
        FdClassification::Fd(fd) => TraceResolution::Enabled {
            target: TraceTarget::Fd(fd),
            overrides_git_trace: false,
        },
        FdClassification::OutOfRange => TraceResolution::DisabledWithWarning(WARN_FD_OUT_OF_RANGE),
        FdClassification::Unsupported => TraceResolution::DisabledWithWarning(WARN_FD_UNSUPPORTED),
        FdClassification::Invalid => TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN),
    }
}

/// Resolve effective trace configuration from `LIBRA_TRACE` and `GIT_TRACE`
/// values (`ADR-TR-01`).
pub fn resolve_trace_env(
    libra_trace: Option<&OsStr>,
    git_trace: Option<&OsStr>,
    unix: bool,
) -> TraceResolution {
    if let Some(libra_val) = libra_trace {
        let git_is_set = git_trace.is_some_and(|v| !v.is_empty());
        return match parse_trace_value(libra_val, unix) {
            TraceResolution::Enabled { target, .. } => TraceResolution::Enabled {
                target,
                overrides_git_trace: git_is_set,
            },
            other => other,
        };
    }
    match git_trace {
        Some(git_val) => parse_trace_value(git_val, unix),
        None => TraceResolution::Off,
    }
}

/// Redact any credentials embedded in a URL before trace formatting (`ADR-TR-02`).
pub fn redact_trace_url(raw: &str) -> String {
    crate::utils::redact::redact_url_credentials(raw)
}

/// Returns `true` when `flag` is a root Libra global option that consumes the
/// immediately following argv token as its value.
fn global_flag_takes_separate_value(flag: &str) -> bool {
    matches!(
        flag,
        "-C" | "-c"
            | "--git-dir"
            | "--work-tree"
            | "--attr-source"
            | "--progress"
            | "--max-connections"
            | "--namespace"
    )
}

/// Locate the allowlisted built-in subcommand and its index in `argv` (with
/// `argv[0]` as the program name).
fn find_command_index<S: AsRef<OsStr>>(argv: &[S]) -> Option<(&'static str, usize)> {
    let mut skip_next = false;
    for (idx, raw) in argv.iter().enumerate().skip(1) {
        let Some(token) = raw.as_ref().to_str() else {
            if skip_next {
                skip_next = false;
            }
            continue;
        };
        if skip_next {
            skip_next = false;
            continue;
        }
        if token == "--" {
            break;
        }
        if token.starts_with('-') {
            if global_flag_takes_separate_value(token) {
                skip_next = true;
            }
            continue;
        }
        if let Some(&cmd) = KNOWN_COMMANDS.iter().find(|&&known| known == token) {
            return Some((cmd, idx));
        }
        // The first non-flag token occupies the subcommand slot; if it is an
        // alias or unknown command, stop scanning rather than misclassifying
        // one of its positional arguments as the built-in command.
        break;
    }
    None
}

/// Extract a static allowlisted `(command, optional subcommand)` pair from raw
/// process `argv` (with `argv[0]` as the program name). Never returns arbitrary
/// argument values.
pub fn extract_command_tokens<S: AsRef<OsStr>>(argv: &[S]) -> (&'static str, Option<&'static str>) {
    let mut saw_version = false;
    let mut saw_help = false;
    let mut skip_next = false;
    let mut found_command: Option<&'static str> = None;

    for raw in argv.iter().skip(1) {
        let Some(token) = raw.as_ref().to_str() else {
            if skip_next {
                skip_next = false;
            }
            continue;
        };

        if let Some(cmd) = found_command {
            if !token.starts_with('-')
                && let Some(sub) = known_subcommand(cmd, token)
            {
                return (cmd, Some(sub));
            }
            // Stop after the first token following the command so positional
            // arguments or flag values are never misread as subcommands.
            return (cmd, None);
        }

        if skip_next {
            skip_next = false;
            continue;
        }

        if token == "--" {
            break;
        }

        if token == "--version" || token == "-V" {
            saw_version = true;
            continue;
        }
        if token == "--help" || token == "-h" {
            saw_help = true;
            continue;
        }

        if token.starts_with('-') {
            if global_flag_takes_separate_value(token) {
                skip_next = true;
            }
            continue;
        }

        if let Some(&cmd) = KNOWN_COMMANDS.iter().find(|&&known| known == token) {
            found_command = Some(cmd);
        }
    }

    if let Some(cmd) = found_command {
        return (cmd, None);
    }
    if saw_version {
        return ("version", None);
    }
    if saw_help {
        return ("help", None);
    }
    ("cli", None)
}

fn is_sensitive_flag_name(flag: &str) -> bool {
    let stripped = flag.trim_start_matches('-').to_ascii_lowercase();
    if stripped.is_empty() {
        return false;
    }
    [
        "token",
        "password",
        "passwd",
        "passphrase",
        "secret",
        "api-key",
        "api_key",
        "apikey",
        "private-key",
        "private_key",
        "privatekey",
        "access-key",
        "access_key",
        "accesskey",
        "master-key",
        "master_key",
        "credential",
        "authorization",
        "cookie",
        "auth-header",
        "auth_header",
    ]
    .iter()
    .any(|needle| stripped.contains(needle))
}

fn is_sensitive_config_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.starts_with("vault.")
        || lower.starts_with("credential.")
        || lower == "credential"
        || lower == "http.extraheader"
        || lower.ends_with(".extraheader")
    {
        return true;
    }
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "api_key",
        "api-key",
        "privatekey",
        "private_key",
        "private-key",
        "accesskey",
        "access_key",
        "access-key",
        "masterkey",
        "master_key",
        "authorization",
        "cookie",
        "askpass",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_sensitive_env_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("GIT_TRACE") || upper.starts_with("LIBRA_TRACE") {
        return false;
    }
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "CREDENTIAL",
        "AUTHORIZATION",
        "COOKIE",
        "VAULT_KEY",
        "MASTER_KEY",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

fn redact_trace_url_and_query(raw: &str) -> String {
    let url_redacted = redact_trace_url(raw);
    if !url_redacted.contains("://") {
        return url_redacted;
    }
    if let Some((base, query)) = url_redacted.split_once('?') {
        let (query_part, frag) = match query.split_once('#') {
            Some((q, f)) => (q, Some(f)),
            None => (query, None),
        };
        let redacted_query: Vec<String> = query_part
            .split('&')
            .map(|pair| {
                if let Some((k, v)) = pair.split_once('=') {
                    if is_sensitive_env_key(k)
                        || is_sensitive_config_key(k)
                        || looks_like_inline_secret(v)
                    {
                        format!("{k}={REDACTED_PLACEHOLDER}")
                    } else {
                        pair.to_string()
                    }
                } else {
                    pair.to_string()
                }
            })
            .collect();
        let mut rebuilt = format!("{base}?{}", redacted_query.join("&"));
        if let Some(f) = frag {
            rebuilt.push('#');
            rebuilt.push_str(f);
        }
        return rebuilt;
    }
    url_redacted
}

fn is_standalone_auth_header_name(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization:" | "proxy-authorization:" | "cookie:" | "x-api-key:" | "x-auth-token:"
    )
}

fn looks_like_inline_secret(value: &str) -> bool {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("bearer ")
        || lower.starts_with("basic ")
        || lower.contains("authorization:")
        || lower.contains("proxy-authorization:")
        || lower.contains("cookie:")
        || lower.contains("x-api-key:")
        || lower.contains("x-auth-token:")
    {
        return true;
    }
    if [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
    ]
    .iter()
    .any(|prefix| trimmed.contains(prefix))
    {
        return true;
    }
    trimmed
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| (part.starts_with("AKIA") || part.starts_with("ASIA")) && part.len() >= 16)
}

#[derive(Default)]
struct ArgRedactState {
    redact_next: bool,
    redact_next_if_header: bool,
    redact_next_c_override: bool,
    redact_next_config_value: bool,
    redact_next_if_shell_alias: bool,
    redact_next_auth_scheme: bool,
    after_dashdash: bool,
    config_seen_key: bool,
}

fn sanitize_single_arg(raw: &str, command: Option<&str>, state: &mut ArgRedactState) -> String {
    if state.redact_next {
        state.redact_next = false;
        return REDACTED_PLACEHOLDER.to_string();
    }
    if state.redact_next_auth_scheme {
        state.redact_next_auth_scheme = false;
        if raw.eq_ignore_ascii_case("bearer") || raw.eq_ignore_ascii_case("basic") {
            state.redact_next = true;
        }
        return REDACTED_PLACEHOLDER.to_string();
    }
    if state.redact_next_if_header {
        state.redact_next_if_header = false;
        if is_standalone_auth_header_name(raw) {
            state.redact_next_auth_scheme = true;
            return REDACTED_PLACEHOLDER.to_string();
        }
        if looks_like_inline_secret(raw) {
            return REDACTED_PLACEHOLDER.to_string();
        }
        return redact_trace_url_and_query(raw);
    }
    if state.redact_next_c_override {
        state.redact_next_c_override = false;
        if let Some((key, val)) = raw.split_once('=') {
            if is_sensitive_config_key(key) || looks_like_inline_secret(val) {
                return format!("{key}={REDACTED_PLACEHOLDER}");
            }
            if key.to_ascii_lowercase().starts_with("alias.")
                && let Some(shell_body) = val.strip_prefix('!')
            {
                return format!("{key}=!{}", redact_shell_command_body(shell_body));
            }
            return format!("{key}={}", redact_trace_url_and_query(val));
        }
        return redact_trace_url_and_query(raw);
    }
    if state.redact_next_config_value {
        state.redact_next_config_value = false;
        return REDACTED_PLACEHOLDER.to_string();
    }
    if state.redact_next_if_shell_alias {
        state.redact_next_if_shell_alias = false;
        if let Some(shell_body) = raw.strip_prefix('!') {
            return format!("!{}", redact_shell_command_body(shell_body));
        }
    }

    if !state.after_dashdash {
        if raw == "--" {
            state.after_dashdash = true;
            return "--".to_string();
        }
        if raw == "-c" {
            state.redact_next_c_override = true;
            return "-c".to_string();
        }
        if let Some(rest) = raw.strip_prefix("-c")
            && !rest.is_empty()
            && let Some((key, val)) = rest.split_once('=')
        {
            if is_sensitive_config_key(key) || looks_like_inline_secret(val) {
                return format!("-c{key}={REDACTED_PLACEHOLDER}");
            }
            if key.to_ascii_lowercase().starts_with("alias.")
                && let Some(shell_body) = val.strip_prefix('!')
            {
                return format!("-c{key}=!{}", redact_shell_command_body(shell_body));
            }
            return format!("-c{key}={}", redact_trace_url_and_query(val));
        }
        if raw.starts_with('-') {
            if let Some((flag, val)) = raw.split_once('=') {
                if is_sensitive_flag_name(flag)
                    || (matches!(flag, "-H" | "--header") && looks_like_inline_secret(val))
                    || looks_like_inline_secret(val)
                {
                    return format!("{flag}={REDACTED_PLACEHOLDER}");
                }
                return format!("{flag}={}", redact_trace_url_and_query(val));
            }
            if let Some(header_val) = raw.strip_prefix("-H")
                && !header_val.is_empty()
            {
                if is_standalone_auth_header_name(header_val) {
                    state.redact_next_auth_scheme = true;
                    return format!("-H{REDACTED_PLACEHOLDER}");
                }
                if looks_like_inline_secret(header_val) {
                    return format!("-H{REDACTED_PLACEHOLDER}");
                }
                return format!("-H{}", redact_trace_url_and_query(header_val));
            }
            if is_sensitive_flag_name(raw) {
                state.redact_next = true;
            } else if matches!(raw, "-H" | "--header") {
                state.redact_next_if_header = true;
            } else if looks_like_inline_secret(raw) {
                return REDACTED_PLACEHOLDER.to_string();
            }
            return raw.to_string();
        }
    }

    if matches!(command, Some("config" | "cfg"))
        && !state.config_seen_key
        && raw.contains('.')
        && !raw.contains("://")
    {
        state.config_seen_key = true;
        if is_sensitive_config_key(raw) {
            state.redact_next_config_value = true;
        } else if raw.to_ascii_lowercase().starts_with("alias.") {
            state.redact_next_if_shell_alias = true;
        }
        return redact_trace_url_and_query(raw);
    }

    if let Some((key, val)) = raw.split_once('=')
        && !key.contains("://")
    {
        if is_sensitive_env_key(key)
            || is_sensitive_config_key(key)
            || looks_like_inline_secret(val)
        {
            return format!("{key}={REDACTED_PLACEHOLDER}");
        }
        if key.to_ascii_lowercase().starts_with("alias.")
            && let Some(shell_body) = val.strip_prefix('!')
        {
            return format!("{key}=!{}", redact_shell_command_body(shell_body));
        }
        return format!("{key}={}", redact_trace_url_and_query(val));
    }

    if raw.contains("://") {
        return redact_trace_url_and_query(raw);
    }

    if is_standalone_auth_header_name(raw) {
        state.redact_next_auth_scheme = true;
        return REDACTED_PLACEHOLDER.to_string();
    }

    if looks_like_inline_secret(raw) {
        return REDACTED_PLACEHOLDER.to_string();
    }

    redact_trace_url_and_query(raw)
}

const MAX_SHELL_REDACT_DEPTH: usize = 8;

fn program_basename_lower(program: &str) -> String {
    program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase()
}

fn is_windows_cmd_program(program: &str) -> bool {
    matches!(program_basename_lower(program).as_str(), "cmd" | "cmd.exe")
}

fn is_shell_program(program: &str) -> bool {
    matches!(
        program_basename_lower(program).as_str(),
        "sh" | "dash" | "bash" | "zsh" | "ksh" | "ash" | "cmd" | "cmd.exe"
    )
}

fn is_shell_command_body_flag(arg: &str, is_windows_cmd: bool) -> bool {
    if is_windows_cmd {
        arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k")
    } else {
        arg == "-c"
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.len() > 2
                && arg[1..].bytes().all(|b| b.is_ascii_alphabetic())
                && arg.ends_with('c'))
    }
}

enum ShellPiece<'a> {
    Separator {
        raw: &'a str,
        resets_command: bool,
    },
    Word {
        raw: &'a str,
        rebuilt_raw: Option<String>,
        unquoted: String,
        was_quoted: bool,
    },
}

fn find_matching_command_sub_paren(body: &str, start_after_open: usize) -> Option<usize> {
    let mut i = start_after_open;
    let mut paren_depth = 1usize;
    while i < body.len() {
        let ch = body[i..].chars().next()?;
        let next_i = i + ch.len_utf8();
        match ch {
            '\'' => {
                i = next_i;
                let mut closed = false;
                while i < body.len() {
                    let sc = body[i..].chars().next()?;
                    i += sc.len_utf8();
                    if sc == '\'' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                i = next_i;
                let mut closed = false;
                while i < body.len() {
                    let dc = body[i..].chars().next()?;
                    let dni = i + dc.len_utf8();
                    if dc == '\\' {
                        let ec = body[dni..].chars().next()?;
                        i = dni + ec.len_utf8();
                    } else if dc == '"' {
                        i = dni;
                        closed = true;
                        break;
                    } else {
                        i = dni;
                    }
                }
                if !closed {
                    return None;
                }
            }
            '\\' => {
                let ec = body[next_i..].chars().next()?;
                i = next_i + ec.len_utf8();
            }
            '(' => {
                paren_depth += 1;
                i = next_i;
            }
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    return Some(i);
                }
                i = next_i;
            }
            _ => {
                i = next_i;
            }
        }
    }
    None
}

fn find_matching_backtick(body: &str, start_after_open: usize) -> Option<usize> {
    let mut i = start_after_open;
    while i < body.len() {
        let ch = body[i..].chars().next()?;
        let next_i = i + ch.len_utf8();
        if ch == '\\' {
            let ec = body[next_i..].chars().next()?;
            i = next_i + ec.len_utf8();
        } else if ch == '`' {
            return Some(i);
        } else {
            i = next_i;
        }
    }
    None
}

fn tokenize_shell_body_preserving_layout(body: &str, depth: usize) -> Option<Vec<ShellPiece<'_>>> {
    let mut pieces = Vec::new();
    let mut i = 0usize;
    let mut backtick_count = 0usize;

    while i < body.len() {
        let ch = body[i..].chars().next()?;
        let next_i = i + ch.len_utf8();

        if ch == '$' && body.get(next_i..next_i + 1) == Some("(") {
            pieces.push(ShellPiece::Separator {
                raw: &body[i..next_i + 1],
                resets_command: true,
            });
            i = next_i + 1;
            continue;
        }

        if matches!(
            ch,
            ';' | '|' | '&' | '(' | ')' | '{' | '}' | '<' | '>' | '\n' | '\r' | '`'
        ) {
            if ch == '`' {
                backtick_count += 1;
            }
            let resets_command = !matches!(ch, '<' | '>');
            pieces.push(ShellPiece::Separator {
                raw: &body[i..next_i],
                resets_command,
            });
            i = next_i;
            continue;
        }

        if ch.is_whitespace() {
            let ws_start = i;
            i = next_i;
            while i < body.len() {
                let wch = body[i..].chars().next()?;
                if !wch.is_whitespace() || matches!(wch, '\n' | '\r') {
                    break;
                }
                i += wch.len_utf8();
            }
            pieces.push(ShellPiece::Separator {
                raw: &body[ws_start..i],
                resets_command: false,
            });
            continue;
        }

        let word_start = i;
        let mut unquoted = String::new();
        let mut rebuilt = String::new();
        let mut any_sub_redacted = false;
        let mut was_quoted = false;

        while i < body.len() {
            let wc = body[i..].chars().next()?;
            let wni = i + wc.len_utf8();
            if wc.is_whitespace()
                || matches!(
                    wc,
                    ';' | '|' | '&' | '(' | ')' | '{' | '}' | '<' | '>' | '`'
                )
                || (wc == '$' && body.get(wni..wni + 1) == Some("("))
            {
                break;
            }

            match wc {
                '\'' => {
                    was_quoted = true;
                    rebuilt.push('\'');
                    i = wni;
                    let mut closed = false;
                    while i < body.len() {
                        let sc = body[i..].chars().next()?;
                        i += sc.len_utf8();
                        rebuilt.push(sc);
                        if sc == '\'' {
                            closed = true;
                            break;
                        }
                        unquoted.push(sc);
                    }
                    if !closed {
                        return None;
                    }
                }
                '"' => {
                    was_quoted = true;
                    rebuilt.push('"');
                    i = wni;
                    let mut closed = false;
                    while i < body.len() {
                        let dc = body[i..].chars().next()?;
                        let dni = i + dc.len_utf8();
                        if dc == '"' {
                            rebuilt.push('"');
                            i = dni;
                            closed = true;
                            break;
                        } else if dc == '\\' {
                            let ec = body[dni..].chars().next()?;
                            rebuilt.push('\\');
                            rebuilt.push(ec);
                            unquoted.push(ec);
                            i = dni + ec.len_utf8();
                        } else if dc == '$' && body.get(dni..dni + 1) == Some("(") {
                            let close_idx = find_matching_command_sub_paren(body, dni + 1)?;
                            let inner = &body[dni + 1..close_idx];
                            let redacted_inner = redact_shell_command_body_inner(inner, depth + 1);
                            if redacted_inner != inner {
                                any_sub_redacted = true;
                            }
                            rebuilt.push_str("$(");
                            rebuilt.push_str(&redacted_inner);
                            rebuilt.push(')');
                            unquoted.push_str("$(");
                            unquoted.push_str(&redacted_inner);
                            unquoted.push(')');
                            i = close_idx + 1;
                        } else if dc == '`' {
                            let close_idx = find_matching_backtick(body, dni)?;
                            let inner = &body[dni..close_idx];
                            let redacted_inner = redact_shell_command_body_inner(inner, depth + 1);
                            if redacted_inner != inner {
                                any_sub_redacted = true;
                            }
                            rebuilt.push('`');
                            rebuilt.push_str(&redacted_inner);
                            rebuilt.push('`');
                            unquoted.push('`');
                            unquoted.push_str(&redacted_inner);
                            unquoted.push('`');
                            i = close_idx + 1;
                        } else {
                            rebuilt.push(dc);
                            unquoted.push(dc);
                            i = dni;
                        }
                    }
                    if !closed {
                        return None;
                    }
                }
                '\\' => {
                    let ec = body[wni..].chars().next()?;
                    rebuilt.push('\\');
                    rebuilt.push(ec);
                    unquoted.push(ec);
                    i = wni + ec.len_utf8();
                }
                other => {
                    rebuilt.push(other);
                    unquoted.push(other);
                    i = wni;
                }
            }
        }

        pieces.push(ShellPiece::Word {
            raw: &body[word_start..i],
            rebuilt_raw: any_sub_redacted.then_some(rebuilt),
            unquoted,
            was_quoted,
        });
    }

    if !backtick_count.is_multiple_of(2) {
        return None;
    }

    Some(pieces)
}

fn redact_shell_command_body_inner(body: &str, depth: usize) -> String {
    if depth > MAX_SHELL_REDACT_DEPTH {
        return REDACTED_PLACEHOLDER.to_string();
    }
    let Some(pieces) = tokenize_shell_body_preserving_layout(body, depth) else {
        // Fail closed on unclosed quotes, unmatched backticks, or malformed escapes.
        return REDACTED_PLACEHOLDER.to_string();
    };

    let mut state = ArgRedactState::default();
    let mut current_cmd: Option<String> = None;
    let mut saw_vcs_wrapper = false;
    let mut expect_nested_shell_body = false;
    let mut out = String::with_capacity(body.len());

    for piece in pieces {
        match piece {
            ShellPiece::Separator {
                raw,
                resets_command,
            } => {
                out.push_str(raw);
                if resets_command {
                    state = ArgRedactState::default();
                    current_cmd = None;
                    saw_vcs_wrapper = false;
                    expect_nested_shell_body = false;
                }
            }
            ShellPiece::Word {
                raw,
                rebuilt_raw,
                unquoted,
                was_quoted,
            } => {
                if expect_nested_shell_body {
                    expect_nested_shell_body = false;
                    let redacted_nested = redact_shell_command_body_inner(&unquoted, depth + 1);
                    if redacted_nested == unquoted {
                        out.push_str(rebuilt_raw.as_deref().unwrap_or(raw));
                    } else {
                        out.push_str(&sq_quote_trace_arg(&redacted_nested));
                    }
                    continue;
                }

                if let Some(ref cmd_name) = current_cmd
                    && is_shell_program(cmd_name)
                    && is_shell_command_body_flag(&unquoted, is_windows_cmd_program(cmd_name))
                {
                    expect_nested_shell_body = true;
                    out.push_str(raw);
                    continue;
                }

                let waiting_for_value = state.redact_next
                    || state.redact_next_if_header
                    || state.redact_next_c_override
                    || state.redact_next_config_value
                    || state.redact_next_if_shell_alias
                    || state.redact_next_auth_scheme;
                if current_cmd.is_none() && !waiting_for_value && !unquoted.starts_with('-') {
                    let is_env_assignment = unquoted
                        .split_once('=')
                        .is_some_and(|(k, _)| !k.is_empty() && !k.contains("://"));
                    if !is_env_assignment {
                        let base = program_basename_lower(&unquoted);
                        if matches!(base.as_str(), "libra" | "git") && !saw_vcs_wrapper {
                            saw_vcs_wrapper = true;
                        } else if !matches!(
                            base.as_str(),
                            "env" | "export" | "set" | "command" | "exec"
                        ) {
                            current_cmd = Some(unquoted.clone());
                        }
                    }
                }

                let sanitized = sanitize_single_arg(&unquoted, current_cmd.as_deref(), &mut state);
                if sanitized != unquoted {
                    if was_quoted && sanitized.chars().any(char::is_whitespace) {
                        out.push_str(&sq_quote_trace_arg(&sanitized));
                    } else {
                        out.push_str(&sanitized);
                    }
                } else {
                    out.push_str(rebuilt_raw.as_deref().unwrap_or(raw));
                }
            }
        }
    }

    out
}

/// Redact credentials, tokens, secret headers, sensitive environment
/// assignments, and URL userinfo/query secrets embedded inside a shell command
/// body (e.g. from a `!<shell>` alias or `sh -c` / `cmd /C` invocation).
///
/// Fails closed to [`REDACTED_PLACEHOLDER`] if quotes or command substitutions
/// are unclosed or unparseable.
pub fn redact_shell_command_body(body: &str) -> String {
    redact_shell_command_body_inner(body, 0)
}

/// Escape ASCII control characters so no argument can forge an additional trace
/// line via embedded `\r`, `\n`, or `\0`.
fn escape_trace_control_chars(raw: &str) -> String {
    if !raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Shell-quote a single trace argument matching Git's `sq_quote_buf_pretty`.
pub fn sq_quote_trace_arg(raw: &str) -> String {
    let escaped = escape_trace_control_chars(raw);
    if escaped.is_empty() {
        return "''".to_string();
    }
    let safe_unquoted = escaped.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'/' | b':' | b'=' | b'+' | b',' | b'@' | b'^' | b'~' | b'%'
            )
    });
    if safe_unquoted {
        return escaped;
    }
    let mut quoted = String::with_capacity(escaped.len() + 2);
    quoted.push('\'');
    for ch in escaped.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn format_redacted_quoted_args<S: AsRef<OsStr>>(args: &[S], command: Option<&str>) -> String {
    let mut state = ArgRedactState::default();
    let mut parts = Vec::with_capacity(args.len());
    for raw in args {
        let text = raw.as_ref().to_string_lossy();
        let sanitized = sanitize_single_arg(&text, command, &mut state);
        parts.push(sq_quote_trace_arg(&sanitized));
    }
    parts.join(" ")
}

fn format_timestamp_prefix(level: TraceLevel, timestamp_utc: Option<&str>) -> Option<String> {
    match level {
        TraceLevel::Standard => None,
        TraceLevel::Timestamped => Some(match timestamp_utc {
            Some(ts) => ts.to_string(),
            None => Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        }),
    }
}

/// Format a single built-in trace line without trailing newline (`GIC-06`).
///
/// - When a built-in subcommand is present:
///   - `TraceLevel::Standard`: `trace: built-in: libra <command>[ <quoted-args...>]`
///   - `TraceLevel::Timestamped`: `trace: built-in: <ISO8601-UTC> libra <command>[ <quoted-args...>]`
/// - When invoked without a built-in subcommand (e.g. `libra --version`):
///   - `TraceLevel::Standard`: `trace: built-in: <version|help|cli> invoke`
///   - `TraceLevel::Timestamped`: `trace: built-in: <ISO8601-UTC> <version|help|cli> invoke`
pub fn format_trace_line<S: AsRef<OsStr>>(
    argv: &[S],
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    let ts = format_timestamp_prefix(level, timestamp_utc);
    if let Some((command, cmd_idx)) = find_command_index(argv) {
        let quoted_args = format_redacted_quoted_args(&argv[cmd_idx + 1..], Some(command));
        let body = if quoted_args.is_empty() {
            format!("libra {command}")
        } else {
            format!("libra {command} {quoted_args}")
        };
        return match ts {
            Some(ts) => format!("trace: built-in: {ts} {body}"),
            None => format!("trace: built-in: {body}"),
        };
    }

    let (command, subcommand) = extract_command_tokens(argv);
    match ts {
        None => match subcommand {
            Some(sub) => format!("trace: built-in: {command} {sub} invoke"),
            None => format!("trace: built-in: {command} invoke"),
        },
        Some(ts) => match subcommand {
            Some(sub) => format!("trace: built-in: {ts} {command} {sub} invoke"),
            None => format!("trace: built-in: {ts} {command} invoke"),
        },
    }
}

/// Format a `trace: run_command:` line without trailing newline (`GIC-06`).
pub fn format_run_command_trace_line<P: AsRef<OsStr>, S: AsRef<OsStr>>(
    program: P,
    args: &[S],
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    format_child_trace_line("run_command", program, args, level, timestamp_utc)
}

/// Format a `trace: exec:` line without trailing newline (`GIC-06`).
pub fn format_exec_trace_line<P: AsRef<OsStr>, S: AsRef<OsStr>>(
    program: P,
    args: &[S],
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    format_child_trace_line("exec", program, args, level, timestamp_utc)
}

fn format_shell_runner_args<S: AsRef<OsStr>>(args: &[S], is_windows_cmd: bool) -> String {
    let mut parts = Vec::with_capacity(args.len());
    let mut idx = 0usize;
    while idx < args.len() {
        let text = args[idx].as_ref().to_string_lossy();
        if is_shell_command_body_flag(&text, is_windows_cmd) {
            parts.push(sq_quote_trace_arg(&text));
            if idx + 1 < args.len() {
                let raw_body = args[idx + 1].as_ref().to_string_lossy();
                let redacted_body = redact_shell_command_body(&raw_body);
                parts.push(sq_quote_trace_arg(&redacted_body));
                idx += 2;
                if idx < args.len() {
                    let rest = format_redacted_quoted_args(&args[idx..], None);
                    if !rest.is_empty() {
                        parts.push(rest);
                    }
                }
                break;
            }
            break;
        }
        let is_shell_flag = if is_windows_cmd {
            text.starts_with('/')
        } else {
            text.starts_with('-')
        };
        if is_shell_flag {
            let sanitized = if looks_like_inline_secret(&text) {
                REDACTED_PLACEHOLDER.to_string()
            } else {
                redact_trace_url_and_query(&text)
            };
            parts.push(sq_quote_trace_arg(&sanitized));
            idx += 1;
        } else {
            let rest = format_redacted_quoted_args(&args[idx..], None);
            if !rest.is_empty() {
                parts.push(rest);
            }
            break;
        }
    }
    parts.join(" ")
}

/// Format a `trace: run_command:` line for a Git-compatible `!<shell>` alias,
/// redacting both the shell command body (via [`redact_shell_command_body`])
/// and all forwarded extra arguments (via [`format_redacted_quoted_args`]).
pub fn format_shell_alias_trace_line<P: AsRef<OsStr>, S: AsRef<OsStr>>(
    program: P,
    shell_body: &str,
    extra_args: &[S],
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    let prog_raw = program.as_ref().to_string_lossy();
    let prog_quoted = sq_quote_trace_arg(&redact_trace_url(&prog_raw));
    let is_windows_cmd = is_windows_cmd_program(&prog_raw);
    let redacted_body = redact_shell_command_body(shell_body);
    let mut parts = Vec::with_capacity(extra_args.len() + 4);
    if is_windows_cmd {
        parts.push("/V:OFF".to_string());
        parts.push("/S".to_string());
        parts.push("/C".to_string());
        parts.push(sq_quote_trace_arg(&redacted_body));
        if !extra_args.is_empty() {
            parts.push(format_redacted_quoted_args(extra_args, None));
        }
    } else {
        parts.push("-c".to_string());
        if extra_args.is_empty() {
            parts.push(sq_quote_trace_arg(&redacted_body));
        } else {
            parts.push(sq_quote_trace_arg(&format!("{redacted_body} \"$@\"")));
            parts.push("_".to_string());
            parts.push(format_redacted_quoted_args(extra_args, None));
        }
    }
    let body = format!("{prog_quoted} {}", parts.join(" "));
    match format_timestamp_prefix(level, timestamp_utc) {
        Some(ts) => format!("trace: run_command: {ts} {body}"),
        None => format!("trace: run_command: {body}"),
    }
}

fn format_child_trace_line<P: AsRef<OsStr>, S: AsRef<OsStr>>(
    kind: &str,
    program: P,
    args: &[S],
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    let prog_raw = program.as_ref().to_string_lossy();
    let prog_quoted = sq_quote_trace_arg(&redact_trace_url(&prog_raw));
    let quoted_args = if is_shell_program(&prog_raw) {
        format_shell_runner_args(args, is_windows_cmd_program(&prog_raw))
    } else {
        let subcmd_hint = args
            .first()
            .and_then(|arg| arg.as_ref().to_str())
            .filter(|tok| KNOWN_COMMANDS.contains(tok));
        format_redacted_quoted_args(args, subcmd_hint)
    };
    let body = if quoted_args.is_empty() {
        prog_quoted
    } else {
        format!("{prog_quoted} {quoted_args}")
    };
    match format_timestamp_prefix(level, timestamp_utc) {
        Some(ts) => format!("trace: {kind}: {ts} {body}"),
        None => format!("trace: {kind}: {body}"),
    }
}

/// Build the payload (one or two newline-terminated lines) for an enabled trace
/// resolution.
fn build_trace_payload<S: AsRef<OsStr>>(
    argv: &[S],
    level: TraceLevel,
    overrides_git_trace: bool,
) -> String {
    let invoke = format_trace_line(argv, level, None);
    if overrides_git_trace {
        format!("{PRECEDENCE_LINE}\n{invoke}\n")
    } else {
        format!("{invoke}\n")
    }
}

fn write_warning(warning: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{warning}");
}

#[cfg(unix)]
fn write_all_to_unix_fd(fd: u32, mut bytes: &[u8]) -> Result<(), &'static str> {
    if !(3..=MAX_TRACE_FD).contains(&fd) {
        return Err(WARN_CANNOT_OPEN);
    }
    let raw_fd = fd as libc::c_int;
    while !bytes.is_empty() {
        // SAFETY: `libc::write` on an arbitrary non-negative integer fd has
        // well-defined POSIX behavior (returning `-1` with `EBADF` if closed)
        // and does not duplicate, take ownership of, or close `raw_fd`.
        let written =
            unsafe { libc::write(raw_fd, bytes.as_ptr().cast::<libc::c_void>(), bytes.len()) };
        if written < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(WARN_CANNOT_OPEN);
        }
        let n = written as usize;
        if n == 0 {
            return Err(WARN_CANNOT_OPEN);
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_all_to_unix_fd(_fd: u32, _bytes: &[u8]) -> Result<(), &'static str> {
    Err(WARN_FD_UNSUPPORTED)
}

#[cfg(unix)]
fn open_trace_file(path: &Path) -> Result<std::fs::File, &'static str> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    };

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| WARN_CANNOT_OPEN)?;
    let meta = file.metadata().map_err(|_| WARN_CANNOT_OPEN)?;
    if !meta.is_file() {
        return Err(WARN_CANNOT_OPEN);
    }
    // Enforce owner-only permissions even when appending to a pre-existing file
    // (`.mode(0o600)` only applies on creation). Uses `File::set_permissions`
    // (`fchmod` on the opened descriptor) so there is no pathname TOCTOU race.
    if (meta.permissions().mode() & 0o077) != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| WARN_CANNOT_OPEN)?;
    }
    let fd = file.as_raw_fd();
    // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a live owned descriptor has
    // well-defined POSIX semantics and clears `O_NONBLOCK` after confirming
    // the descriptor refers to a regular file (never a FIFO or symlink).
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(WARN_CANNOT_OPEN);
    }
    if (flags & libc::O_NONBLOCK) != 0
        && unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0
    {
        return Err(WARN_CANNOT_OPEN);
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_trace_file(path: &Path) -> Result<std::fs::File, &'static str> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(WARN_CANNOT_OPEN);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|_| WARN_CANNOT_OPEN)?;
    if !file.metadata().map_err(|_| WARN_CANNOT_OPEN)?.is_file() {
        return Err(WARN_CANNOT_OPEN);
    }
    Ok(file)
}

fn emit_to_target(target: &TraceTarget, payload: &str) -> Result<(), &'static str> {
    match target {
        TraceTarget::Stderr(_) => {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(payload.as_bytes());
            let _ = stderr.flush();
            Ok(())
        }
        TraceTarget::File(path) => {
            let mut file = open_trace_file(path)?;
            file.write_all(payload.as_bytes())
                .map_err(|_| WARN_CANNOT_OPEN)?;
            file.flush().map_err(|_| WARN_CANNOT_OPEN)?;
            Ok(())
        }
        TraceTarget::Fd(fd) => write_all_to_unix_fd(*fd, payload.as_bytes()),
    }
}

fn emit_secondary_line<F>(build_line: F)
where
    F: FnOnce(TraceLevel) -> String,
{
    let libra_val = std::env::var_os(LIBRA_TRACE_ENV);
    let git_val = std::env::var_os(GIT_TRACE_ENV);
    if libra_val.is_none() && git_val.is_none() {
        return;
    }
    if let TraceResolution::Enabled { target, .. } =
        resolve_trace_env(libra_val.as_deref(), git_val.as_deref(), cfg!(unix))
    {
        let level = match &target {
            TraceTarget::Stderr(level) => *level,
            TraceTarget::File(_) | TraceTarget::Fd(_) => TraceLevel::Standard,
        };
        let mut payload = build_line(level);
        payload.push('\n');
        let _ = emit_to_target(&target, &payload);
    }
}

/// Format a Git-compatible `run_command: git pack-objects ... --filter=<spec>`
/// trace line without a trailing newline (`CFP-10` / `TC-0623` / `t5616#24`).
pub fn format_pack_objects_filter_trace_line(
    filter_spec: &str,
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    let sanitized: String = redact_trace_url(filter_spec)
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '\0'))
        .collect();
    match level {
        TraceLevel::Standard => {
            format!(
                "trace: run_command: git pack-objects --revs --thin --stdout --filter={sanitized}"
            )
        }
        TraceLevel::Timestamped => {
            let owned_ts;
            let ts = match timestamp_utc {
                Some(ts) => ts,
                None => {
                    owned_ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
                    owned_ts.as_str()
                }
            };
            format!(
                "{ts} trace: run_command: git pack-objects --revs --thin --stdout --filter={sanitized}"
            )
        }
    }
}

/// Emit a `trace: run_command: git pack-objects ... --filter=<spec>` line to
/// the active `LIBRA_TRACE` / `GIT_TRACE` sink when tracing is enabled.
///
/// Fast path (`ADR-TR-03`): returns immediately with zero allocation and zero
/// I/O when neither environment variable is set.
pub fn emit_pack_objects_filter_trace(filter_spec: &str) {
    emit_secondary_line(|level| format_pack_objects_filter_trace_line(filter_spec, level, None));
}

/// Emit a `trace: run_command: [<ts> ]<program> <quoted-args...>` line to the
/// active `LIBRA_TRACE` / `GIT_TRACE` sink (`GIC-06` / `DEFER-I663-02`).
pub fn emit_run_command_trace<P: AsRef<OsStr>, S: AsRef<OsStr>>(program: P, args: &[S]) {
    emit_secondary_line(|level| format_run_command_trace_line(&program, args, level, None));
}

/// Emit a `trace: run_command:` line for a `!<shell>` alias to the active
/// `LIBRA_TRACE` / `GIT_TRACE` sink, redacting both the shell body and any
/// forwarded positional arguments.
pub fn emit_shell_alias_trace<P: AsRef<OsStr>, S: AsRef<OsStr>>(
    program: P,
    shell_body: &str,
    extra_args: &[S],
) {
    emit_secondary_line(|level| {
        format_shell_alias_trace_line(&program, shell_body, extra_args, level, None)
    });
}

/// Emit a `trace: exec: [<ts> ]<program> <quoted-args...>` line to the active
/// `LIBRA_TRACE` / `GIT_TRACE` sink (`GIC-06` / `DEFER-I663-02`).
pub fn emit_exec_trace<P: AsRef<OsStr>, S: AsRef<OsStr>>(program: P, args: &[S]) {
    emit_secondary_line(|level| format_exec_trace_line(&program, args, level, None));
}

/// Emit a free-form diagnostic message (such as `preparing to run up to N tasks`)
/// to the active `LIBRA_TRACE` / `GIT_TRACE` sink, honoring `LIBRA_TRACE` >
/// `GIT_TRACE` precedence and `LIBRA_TRACE=0` suppression (`GIC-06`).
pub fn emit_trace_message(message: &str) {
    emit_secondary_line(|level| {
        let sanitized = escape_trace_control_chars(&redact_trace_url(message));
        match format_timestamp_prefix(level, None) {
            Some(ts) => format!("trace: {ts} {sanitized}"),
            None => format!("trace: {sanitized}"),
        }
    });
}

/// Ensure `LIBRA_TRACE` and `GIT_TRACE` inherit cleanly across a spawned child
/// process (`GIC-06` / `DEFER-I663-05`).
pub fn propagate_trace_env(cmd: &mut Command) {
    if let Some(val) = std::env::var_os(LIBRA_TRACE_ENV) {
        cmd.env(LIBRA_TRACE_ENV, val);
    }
    if let Some(val) = std::env::var_os(GIT_TRACE_ENV) {
        cmd.env(GIT_TRACE_ENV, val);
    }
}

/// Emit a built-in trace line after alias expansion (`GIC-06`) without
/// duplicating the startup precedence line.
pub fn emit_expanded_builtin_trace<S: AsRef<OsStr>>(argv: &[S]) {
    emit_secondary_line(|level| format_trace_line(argv, level, None));
}

/// Emit the built-in startup trace line if it has not already been emitted for
/// this process (used by in-process `cli::parse_async` entry points).
pub fn emit_builtin_trace_if_not_emitted<S: AsRef<OsStr>>(argv: &[S]) {
    if !STARTUP_TRACE_EMITTED.swap(true, Ordering::Relaxed) {
        emit_startup_trace_inner(argv);
    }
}

/// Emit the startup built-in trace line if `LIBRA_TRACE` or `GIT_TRACE` is set.
///
/// Fast path (`ADR-TR-03`): returns immediately with zero allocation and zero
/// I/O when neither environment variable is set. Any sink failure writes a
/// single fixed warning to stderr and leaves the process exit code untouched.
pub fn emit_startup_trace<S: AsRef<OsStr>>(argv: &[S]) {
    STARTUP_TRACE_EMITTED.store(true, Ordering::Relaxed);
    emit_startup_trace_inner(argv);
}

fn emit_startup_trace_inner<S: AsRef<OsStr>>(argv: &[S]) {
    let libra_val = std::env::var_os(LIBRA_TRACE_ENV);
    let git_val = std::env::var_os(GIT_TRACE_ENV);
    if libra_val.is_none() && git_val.is_none() {
        return;
    }

    match resolve_trace_env(libra_val.as_deref(), git_val.as_deref(), cfg!(unix)) {
        TraceResolution::Off => {}
        TraceResolution::DisabledWithWarning(warning) => write_warning(warning),
        TraceResolution::Enabled {
            target,
            overrides_git_trace,
        } => {
            let level = match &target {
                TraceTarget::Stderr(level) => *level,
                TraceTarget::File(_) | TraceTarget::Fd(_) => TraceLevel::Standard,
            };
            let payload = build_trace_payload(argv, level, overrides_git_trace);
            if let Err(warning) = emit_to_target(&target, &payload) {
                write_warning(warning);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn stderr_card() {
    // Unset -> Off
    assert_eq!(resolve_trace_env(None, None, true), TraceResolution::Off);

    // Level 1 (`1` and `true`)
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("1")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("true")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("TRUE")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );

    // Level 2 (`2`)
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("2")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Timestamped),
            overrides_git_trace: false,
        }
    );

    let line_l1 = format_trace_line(&["libra", "--version"], TraceLevel::Standard, None);
    assert_eq!(line_l1, "trace: built-in: version invoke");
    assert!(
        line_l1
            .strip_prefix("trace: built-in: ")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
    );

    let line_l2 = format_trace_line(&["libra", "--version"], TraceLevel::Timestamped, None);
    let ts_re =
        regex::Regex::new(r"^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T").expect("valid regex");
    assert!(
        ts_re.is_match(&line_l2),
        "unexpected level-2 line: {line_l2}"
    );

    // AC5: argv containing `--token` and `SECRET` must never leak `SECRET`
    let secret_after = format_trace_line(
        &["libra", "status", "--token", "SECRET"],
        TraceLevel::Standard,
        None,
    );
    assert!(
        !secret_after.contains("SECRET"),
        "leaked secret: {secret_after}"
    );
    assert_eq!(
        secret_after,
        "trace: built-in: libra status --token '<REDACTED>'"
    );

    let secret_before = format_trace_line(
        &["libra", "--token", "SECRET", "--version"],
        TraceLevel::Standard,
        None,
    );
    assert!(
        !secret_before.contains("SECRET"),
        "leaked secret: {secret_before}"
    );
    assert_eq!(secret_before, "trace: built-in: version invoke");

    let secret_only =
        format_trace_line(&["libra", "--token", "SECRET"], TraceLevel::Standard, None);
    assert!(
        !secret_only.contains("SECRET"),
        "leaked secret: {secret_only}"
    );
    assert_eq!(secret_only, "trace: built-in: cli invoke");

    // URL credential redaction helper (ADR-TR-02)
    let redacted = redact_trace_url("https://alice:SECRET@example.com/repo.git");
    assert!(
        !redacted.contains("SECRET"),
        "URL secret leaked: {redacted}"
    );
    assert!(!line_l1.contains("not-changed"));
}

#[cfg(test)]
#[test]
fn off_card() {
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("0")), None, true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("false")), None, true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("FALSE")), None, true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("")), None, true),
        TraceResolution::Off
    );
}

#[cfg(test)]
#[test]
fn file_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("trace.out");
    let resolved = resolve_trace_env(Some(trace_path.as_os_str()), None, true);
    assert_eq!(
        resolved,
        TraceResolution::Enabled {
            target: TraceTarget::File(trace_path.clone()),
            overrides_git_trace: false,
        }
    );

    let target = TraceTarget::File(trace_path.clone());
    let payload = build_trace_payload(&["libra", "--version"], TraceLevel::Standard, false);
    assert_eq!(emit_to_target(&target, &payload), Ok(()));
    assert_eq!(emit_to_target(&target, &payload), Ok(()));

    let content = std::fs::read_to_string(&trace_path).expect("read trace file");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 appended trace lines: {content}");
    assert!(lines.iter().all(|l| l.starts_with("trace: built-in: ")));

    // Directory target fails with fixed warning
    let dir_target = TraceTarget::File(dir.path().to_path_buf());
    assert_eq!(emit_to_target(&dir_target, &payload), Err(WARN_CANNOT_OPEN));

    // Relative path is rejected with fixed warning
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("relative/trace.out")), None, true),
        TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN)
    );
}

#[cfg(test)]
#[test]
fn fd_card() {
    // I663-04 AC6 & AC7
    assert_eq!(classify_fd("3", false), FdClassification::Unsupported);
    assert_eq!(classify_fd("3", true), FdClassification::Fd(3));

    // Boundary values
    assert_eq!(classify_fd("0", true), FdClassification::Fd(0));
    assert_eq!(classify_fd("1023", true), FdClassification::Fd(1023));
    assert_eq!(classify_fd("1024", true), FdClassification::OutOfRange);
    assert_eq!(
        classify_fd("99999999999999999999", true),
        FdClassification::OutOfRange
    );
    assert_eq!(classify_fd("not-a-fd", true), FdClassification::Invalid);
    assert_eq!(classify_fd("-1", true), FdClassification::Invalid);

    // Env resolution warnings
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("1024")), None, true),
        TraceResolution::DisabledWithWarning(WARN_FD_OUT_OF_RANGE)
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("3")), None, false),
        TraceResolution::DisabledWithWarning(WARN_FD_UNSUPPORTED)
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("3")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Fd(3),
            overrides_git_trace: false,
        }
    );
}

#[cfg(test)]
#[test]
fn git_trace_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("git-trace.out");
    assert_eq!(
        resolve_trace_env(None, Some(trace_path.as_os_str()), true),
        TraceResolution::Enabled {
            target: TraceTarget::File(trace_path),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("1")), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("2")), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Timestamped),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("0")), true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("false")), true),
        TraceResolution::Off
    );
}

#[cfg(test)]
#[test]
fn precedence_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let git_path = dir.path().join("unused-git-trace.out");

    // LIBRA_TRACE=1 overrides GIT_TRACE=<path>
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("1")), Some(git_path.as_os_str()), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: true,
        }
    );
    let payload = build_trace_payload(&["libra", "--version"], TraceLevel::Standard, true);
    assert!(payload.contains(PRECEDENCE_LINE));
    assert!(payload.contains("trace: built-in: version invoke"));

    // LIBRA_TRACE=0 overrides GIT_TRACE=1 and GIT_TRACE=<path>
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("0")), Some(OsStr::new("1")), true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("0")), Some(git_path.as_os_str()), true),
        TraceResolution::Off
    );
    assert!(!git_path.exists());

    // LIBRA_TRACE=2 overrides GIT_TRACE=1
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("2")), Some(OsStr::new("1")), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Timestamped),
            overrides_git_trace: true,
        }
    );
    let payload_l2 = build_trace_payload(&["libra", "--version"], TraceLevel::Timestamped, true);
    let ts_re = regex::Regex::new(r"(?m)^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T")
        .expect("valid regex");
    assert!(ts_re.is_match(&payload_l2), "payload: {payload_l2}");
    assert!(payload_l2.contains(PRECEDENCE_LINE));
}

#[cfg(test)]
#[test]
fn pack_objects_filter_trace_line_matches_git_pattern() {
    let line = format_pack_objects_filter_trace_line(
        "combine:blob:none+tree:1",
        TraceLevel::Standard,
        None,
    );
    assert_eq!(
        line,
        "trace: run_command: git pack-objects --revs --thin --stdout --filter=combine:blob:none+tree:1"
    );
    let git_re =
        regex::Regex::new(r"trace:.* git pack-objects .*--filter=combine:blob:none\+tree:1")
            .expect("valid regex");
    assert!(git_re.is_match(&line), "line={line}");

    let ts_line = format_pack_objects_filter_trace_line(
        "combine:blob:none+tree:1",
        TraceLevel::Timestamped,
        Some("2026-12-07T00:00:00.000Z"),
    );
    assert!(ts_line.starts_with("2026-12-07T00:00:00.000Z trace: run_command: git pack-objects "));
    assert!(git_re.is_match(&ts_line), "ts_line={ts_line}");

    let sanitized =
        format_pack_objects_filter_trace_line("blob:none\ninjected", TraceLevel::Standard, None);
    assert!(
        !sanitized.contains('\n'),
        "must strip newlines: {sanitized:?}"
    );
}

#[cfg(test)]
#[test]
fn builtin_args_quoting_and_redaction_card() {
    assert_eq!(
        format_trace_line(&["libra", "add", "-p", "."], TraceLevel::Standard, None),
        "trace: built-in: libra add -p ."
    );
    assert_eq!(
        format_trace_line(
            &["libra", "-C", "subdir", "add", "-p", ".."],
            TraceLevel::Standard,
            None,
        ),
        "trace: built-in: libra add -p .."
    );
    assert_eq!(
        format_trace_line(
            &["libra", "add", "--", "a b.txt", "a'b.txt", ""],
            TraceLevel::Standard,
            None,
        ),
        "trace: built-in: libra add -- 'a b.txt' 'a'\\''b.txt' ''"
    );
    assert_eq!(
        format_trace_line(
            &["libra", "add", "-p", "."],
            TraceLevel::Timestamped,
            Some("2026-12-08T10:30:00.000Z"),
        ),
        "trace: built-in: 2026-12-08T10:30:00.000Z libra add -p ."
    );

    // Redaction across flags, config keys, URLs, headers, env pairs, and tokens
    let secret_cases: &[(&[&str], &str)] = &[
        (
            &["libra", "push", "--password=TOPSECRET", "origin"],
            "TOPSECRET",
        ),
        (
            &["libra", "push", "--api-key", "KEY999", "origin"],
            "KEY999",
        ),
        (
            &[
                "libra",
                "clone",
                "https://alice:URLPASS@example.com/repo.git?token=QTOK",
            ],
            "URLPASS",
        ),
        (
            &[
                "libra",
                "clone",
                "https://alice:URLPASS@example.com/repo.git?token=QTOK",
            ],
            "QTOK",
        ),
        (
            &["libra", "config", "vault.token", "VAULTSECRET"],
            "VAULTSECRET",
        ),
        (
            &[
                "libra",
                "config",
                "set",
                "http.extraHeader",
                "Authorization: Bearer BEARER123",
            ],
            "BEARER123",
        ),
        (
            &["libra", "fetch", "-H", "Authorization: Basic QkFTSUM="],
            "QkFTSUM=",
        ),
        (
            &["libra", "fetch", "ghp_secretTokenValue123456"],
            "ghp_secretTokenValue123456",
        ),
        (
            &["libra", "status", "AWS_SECRET_ACCESS_KEY=AWSS3CR3T"],
            "AWSS3CR3T",
        ),
        (
            &["libra", "-c", "vault.unsealKey=UNSEAL99", "status"],
            "UNSEAL99",
        ),
    ];
    for (argv, forbidden) in secret_cases {
        let line = format_trace_line(argv, TraceLevel::Standard, None);
        assert!(
            !line.contains(forbidden),
            "trace line leaked {forbidden:?} for {argv:?}: {line}"
        );
    }

    // Control-character injection cannot forge a second line
    let injected = format_trace_line(
        &["libra", "add", "foo\ntrace: built-in: forged"],
        TraceLevel::Standard,
        None,
    );
    assert!(
        !injected.contains('\n') && !injected.contains('\r'),
        "newline injection in trace line: {injected:?}"
    );
}

#[cfg(test)]
#[test]
fn run_command_and_exec_trace_formatting() {
    assert_eq!(
        format_run_command_trace_line(
            "git",
            &["maintenance", "run", "--auto", "--no-detach"],
            TraceLevel::Standard,
            None,
        ),
        "trace: run_command: git maintenance run --auto --no-detach"
    );
    assert_eq!(
        format_run_command_trace_line(
            "/bin/sh",
            &["-c", "echo hi \"$@\"", "_", "a b"],
            TraceLevel::Timestamped,
            Some("2026-12-08T10:30:00.000Z"),
        ),
        "trace: run_command: 2026-12-08T10:30:00.000Z /bin/sh -c 'echo hi \"$@\"' _ 'a b'"
    );
    assert_eq!(
        format_exec_trace_line(
            "libra",
            &["status", "--token", "EXECSECRET"],
            TraceLevel::Standard,
            None,
        ),
        "trace: exec: libra status --token '<REDACTED>'"
    );
}

#[cfg(all(test, unix))]
#[test]
fn file_sink_refuses_symlink_and_fifo() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, "untouched\n").expect("write victim");
    let link = dir.path().join("trace-link.out");
    symlink(&victim, &link).expect("create symlink");

    let target = TraceTarget::File(link);
    let payload = build_trace_payload(&["libra", "status"], TraceLevel::Standard, false);
    assert_eq!(emit_to_target(&target, &payload), Err(WARN_CANNOT_OPEN));
    assert_eq!(
        std::fs::read_to_string(&victim).expect("read victim"),
        "untouched\n",
        "symlink trace sink must never clobber target file"
    );

    let fifo = dir.path().join("trace.fifo");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("cstring fifo");
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let fifo_target = TraceTarget::File(fifo);
    assert_eq!(
        emit_to_target(&fifo_target, &payload),
        Err(WARN_CANNOT_OPEN)
    );
}

#[cfg(test)]
#[test]
fn shell_command_body_redaction_blocks_secrets_headers_env_urls_and_unclosed_quotes() {
    let secret_body = "curl -H 'Authorization: Bearer SECRET_BEARER' --token SECRET_TOK \
         API_KEY=SECRET_ENV https://u:URL_PASS@example.com/r.git?token=Q_TOK";

    // 1. Direct `redact_shell_command_body`
    let redacted = redact_shell_command_body(secret_body);
    for forbidden in [
        "SECRET_BEARER",
        "SECRET_TOK",
        "SECRET_ENV",
        "URL_PASS",
        "Q_TOK",
    ] {
        assert!(
            !redacted.contains(forbidden),
            "redact_shell_command_body leaked {forbidden:?}: {redacted}"
        );
    }
    assert!(redacted.contains("curl -H <REDACTED> --token <REDACTED> API_KEY=<REDACTED>"));
    assert!(redacted.contains("https://example.com/r.git?token=<REDACTED>"));

    // 2. Shell runners recognized by `format_run_command_trace_line` (Unix & Windows)
    for (prog, args) in [
        (
            "/bin/sh",
            vec![
                "-c",
                secret_body,
                "_",
                "--password",
                "EXTRA_PASS",
                "ghp_extraToken123456",
            ],
        ),
        ("bash", vec!["-ec", secret_body]),
        ("dash", vec!["-c", secret_body]),
        ("zsh", vec!["-c", secret_body]),
        ("cmd", vec!["/C", secret_body]),
        ("cmd.exe", vec!["/V:OFF", "/S", "/C", secret_body]),
    ] {
        let line = format_run_command_trace_line(prog, &args, TraceLevel::Standard, None);
        for forbidden in [
            "SECRET_BEARER",
            "SECRET_TOK",
            "SECRET_ENV",
            "URL_PASS",
            "Q_TOK",
            "EXTRA_PASS",
            "ghp_extraToken123456",
        ] {
            assert!(
                !line.contains(forbidden),
                "run_command trace for {prog} leaked {forbidden:?}: {line}"
            );
        }
        assert!(
            line.starts_with(&format!("trace: run_command: {prog} ")),
            "unexpected trace line prefix for {prog}: {line}"
        );
    }

    // 3. Dedicated `format_shell_alias_trace_line` (Unix & Windows)
    for prog in ["/bin/sh", "cmd"] {
        let line = format_shell_alias_trace_line(
            prog,
            secret_body,
            &["--token", "FORWARDED_TOK", "safe"],
            TraceLevel::Standard,
            None,
        );
        for forbidden in [
            "SECRET_BEARER",
            "SECRET_TOK",
            "SECRET_ENV",
            "URL_PASS",
            "Q_TOK",
            "FORWARDED_TOK",
        ] {
            assert!(
                !line.contains(forbidden),
                "shell alias trace for {prog} leaked {forbidden:?}: {line}"
            );
        }
        assert!(line.contains("safe"), "benign arg missing: {line}");
    }

    // 4. Nested command substitutions, attached `-H`, nested `sh -c`, and `libra config`
    let nested = redact_shell_command_body(
        "echo \"$(curl -H'Authorization: Bearer SUB_BEARER' --api-key SUB_KEY)\" && \
         sh -c 'export TOKEN=NESTED_TOK; libra config vault.token CFG_TOK'",
    );
    for forbidden in ["SUB_BEARER", "SUB_KEY", "NESTED_TOK", "CFG_TOK"] {
        assert!(
            !nested.contains(forbidden),
            "nested shell body leaked {forbidden:?}: {nested}"
        );
    }

    // 5. Unclosed quotes / malformed shell body fail closed to `<REDACTED>`
    assert_eq!(
        redact_shell_command_body("curl --token 'UNCLOSED_SECRET"),
        REDACTED_PLACEHOLDER
    );
    assert_eq!(
        redact_shell_command_body("echo \"UNCLOSED_DOUBLE_SECRET"),
        REDACTED_PLACEHOLDER
    );
    assert_eq!(
        redact_shell_command_body("echo `UNCLOSED_BACKTICK_SECRET"),
        REDACTED_PLACEHOLDER
    );
    assert_eq!(
        redact_shell_command_body("echo \"$(unclosed_sub SECRET\""),
        REDACTED_PLACEHOLDER
    );
}

#[cfg(all(test, unix))]
#[test]
fn file_sink_tightens_existing_permissive_file_to_0600() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    for initial_mode in [0o644u32, 0o666u32, 0o600u32] {
        let path = dir.path().join(format!("existing-{initial_mode:o}.trace"));
        std::fs::write(&path, "preexisting\n").expect("create existing trace file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(initial_mode))
            .expect("set initial mode");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("meta before")
                .permissions()
                .mode()
                & 0o777,
            initial_mode
        );

        let target = TraceTarget::File(path.clone());
        let payload = build_trace_payload(&["libra", "status"], TraceLevel::Standard, false);
        assert_eq!(emit_to_target(&target, &payload), Ok(()));

        let final_mode = std::fs::metadata(&path)
            .expect("meta after")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            final_mode, 0o600,
            "trace sink must tighten existing mode {initial_mode:o} to 0600, got {final_mode:o}"
        );
        let content = std::fs::read_to_string(&path).expect("read tightened trace file");
        assert!(content.contains("preexisting\n"));
        assert!(content.contains("trace: built-in: libra status"));
    }
}
