//! `libra open` command implementation for opening repository remotes in a browser.
//!
//! Boundary: this command parses common Git remote URL forms and delegates launching to
//! the host OS; it does not validate network reachability. Command tests cover HTTPS,
//! SSH/SCP-like URLs, missing remotes, and malformed input.

use std::process::Command;

use clap::Parser;
use lazy_static::lazy_static;
use regex::Regex;
use serde::Serialize;

use crate::{
    internal::{config::ConfigKv, head::Head},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        pager::LIBRA_TEST_ENV,
        util::require_repo,
    },
};

const OPEN_EXAMPLES: &str = "\
EXAMPLES:
    libra open                                            Open the auto-detected upstream in the browser
    libra open origin                                     Open a specific remote
    libra open https://github.com/libra-tools/libra    Open a direct URL
    libra open --json                                     Structured JSON output for agents (no browser)";

#[derive(Parser, Debug)]
#[command(after_help = OPEN_EXAMPLES)]
pub struct OpenArgs {
    /// Remote name (e.g. `origin`) or a direct URL. Omit to auto-detect from the current branch's upstream
    #[arg(value_name = "REMOTE_OR_URL")]
    pub remote: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct OpenOutput {
    remote: Option<String>,
    remote_url: String,
    web_url: String,
    launched: bool,
}

#[derive(Debug)]
struct OpenResolution {
    remote: Option<String>,
    remote_url: String,
}

#[derive(Debug, thiserror::Error)]
enum OpenError {
    #[error("not a libra repository (or any of the parent directories): .libra")]
    NotInRepo,
    #[error("failed to read remote configuration: {0}")]
    ConfigRead(String),
    #[error("no remote configured")]
    NoRemoteConfigured,
    #[error("remote '{0}' is configured but has no URL")]
    RemoteMissingUrl(String),
    #[error("calculated URL '{0}' is unsafe or invalid. Only http/https are supported.")]
    UnsafeUrl(String),
    #[error("failed to open browser: {0}")]
    BrowserLaunch(String),
}

lazy_static! {
    static ref SCP_RE: Regex = {
        // INVARIANT: this regex is a static literal validated in tests and code review.
        Regex::new(r"^git@([^:]+):(.+?)(\.git)?$").expect("static SCP regex must compile")
    };
    static ref SSH_RE: Regex = {
        // INVARIANT: this regex is a static literal validated in tests and code review.
        Regex::new(r"^ssh://(?:[^@]+@)?([^:/]+)(?::\d+)?/(.+?)(\.git)?$")
            .expect("static SSH regex must compile")
    };
}

pub async fn execute(args: OpenArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Resolves the remote URL and opens it in the default
/// browser.
pub async fn execute_safe(args: OpenArgs, output: &OutputConfig) -> CliResult<()> {
    let in_repo = require_repo().is_ok();
    let resolution = resolve_open_target(args, in_repo)
        .await
        .map_err(open_cli_error)?;
    let web_url = transform_url(&resolution.remote_url);

    if !is_safe_url(&web_url) {
        return Err(open_cli_error(OpenError::UnsafeUrl(web_url)));
    }

    let launched = if output.is_json() {
        false
    } else {
        open_browser(&web_url)
            .map_err(|e| open_cli_error(OpenError::BrowserLaunch(e.to_string())))?
    };

    let open_output = OpenOutput {
        remote: resolution.remote,
        remote_url: resolution.remote_url,
        web_url: web_url.clone(),
        launched,
    };

    if output.is_json() {
        emit_json_data("open", &open_output, output)?;
    } else if !output.quiet {
        println!("Opening {}", web_url);
    }

    Ok(())
}

async fn resolve_open_target(args: OpenArgs, in_repo: bool) -> Result<OpenResolution, OpenError> {
    if let Some(input) = args.remote {
        if in_repo {
            let remotes = ConfigKv::all_remote_configs()
                .await
                .map_err(|error| OpenError::ConfigRead(error.to_string()))?;
            if remotes.iter().any(|remote| remote.name == input) {
                let remote_url = load_remote_url(&input).await?;
                return Ok(OpenResolution {
                    remote: Some(input),
                    remote_url,
                });
            }
        }

        return Ok(OpenResolution {
            remote: None,
            remote_url: input,
        });
    }

    if !in_repo {
        return Err(OpenError::NotInRepo);
    }

    let current_remote = match Head::current_result().await {
        Ok(Head::Branch(branch_name)) => ConfigKv::get_remote(&branch_name)
            .await
            .map_err(|error| OpenError::ConfigRead(error.to_string()))?,
        Ok(Head::Detached(_)) => None,
        Err(error) => return Err(OpenError::ConfigRead(error.to_string())),
    };

    if let Some(current_remote) = current_remote {
        // If the branch's configured remote has a valid URL, use it.
        // Otherwise fall through to the origin / first-remote fallback so
        // that stale branch.<name>.remote config doesn't block `libra open`.
        match load_remote_url(&current_remote).await {
            Ok(remote_url) => {
                return Ok(OpenResolution {
                    remote: Some(current_remote),
                    remote_url,
                });
            }
            Err(_) => {
                tracing::debug!(
                    "current remote '{}' has no usable URL, falling back",
                    current_remote
                );
            }
        }
    }

    let remotes = ConfigKv::all_remote_configs()
        .await
        .map_err(|error| OpenError::ConfigRead(error.to_string()))?;
    if let Some(origin) = remotes
        .iter()
        .find(|remote| remote.name == "origin" && !remote.url.trim().is_empty())
    {
        return Ok(OpenResolution {
            remote: Some("origin".to_string()),
            remote_url: origin.url.clone(),
        });
    }
    if let Some(first) = remotes.iter().find(|remote| !remote.url.trim().is_empty()) {
        return Ok(OpenResolution {
            remote: Some(first.name.clone()),
            remote_url: first.url.clone(),
        });
    }
    if let Some(first) = remotes.first() {
        return Err(OpenError::RemoteMissingUrl(first.name.clone()));
    }

    Err(OpenError::NoRemoteConfigured)
}

async fn load_remote_url(remote: &str) -> Result<String, OpenError> {
    let configured_remote = ConfigKv::remote_config(remote)
        .await
        .map_err(|error| OpenError::ConfigRead(error.to_string()))?
        .ok_or_else(|| OpenError::RemoteMissingUrl(remote.to_string()))?;
    if configured_remote.url.trim().is_empty() {
        return Err(OpenError::RemoteMissingUrl(remote.to_string()));
    }
    Ok(configured_remote.url)
}

fn open_browser(url: &str) -> std::io::Result<bool> {
    if std::env::var_os(LIBRA_TEST_ENV).is_some() {
        // Keep integration tests side-effect free across all platforms.
        return Ok(false);
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;

        let url_arg = windows_start_url_argument(url)?;
        let mut cmd = Command::new("cmd");
        // `start` treats the first quoted argument as the window title, hence
        // the explicit empty title. Pass the already-escaped URL via raw_arg
        // so std does not wrap the quotes a second time on Windows.
        cmd.arg("/C").arg("start").arg("").raw_arg(url_arg);
        cmd.creation_flags(0x0800_0000);
        cmd.spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn()?;
    }
    Ok(true)
}

#[cfg(any(target_os = "windows", test))]
fn windows_start_url_argument(url: &str) -> std::io::Result<String> {
    // Use the shared cmd.exe escaper so URLs without shell metacharacters are
    // passed verbatim, while query strings such as `?a=1&b=2` are safely
    // wrapped once instead of being double-quoted by std's argument encoder.
    crate::internal::config::escape_windows_cmd_arg(url)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))
}

fn is_safe_url(url: &str) -> bool {
    // Validates that the URL uses http or https scheme.
    // This blocks local file access, javascript:, or other potential injection vectors
    match url::Url::parse(url) {
        Ok(parsed) => parsed.scheme() == "http" || parsed.scheme() == "https",
        Err(_) => false,
    }
}

fn transform_url(remote: &str) -> String {
    if remote.starts_with("http://") || remote.starts_with("https://") {
        return remote.trim_end_matches(".git").to_string();
    }

    // Handle SCP-like syntax: git@github.com:user/repo.git
    if let Some(caps) = SCP_RE.captures(remote) {
        let host = &caps[1];
        let path = &caps[2];
        return format!("https://{}/{}", host, path);
    }

    // Handle ssh:// syntax
    // ssh://[user@]host.xz[:port]/path/to/repo.git/
    if let Some(caps) = SSH_RE.captures(remote) {
        let host = &caps[1];
        let path = &caps[2];
        return format!("https://{}/{}", host, path);
    }

    // Fallback: return as is, maybe it is already workable or user has weird config
    tracing::debug!(
        "transform_url: no pattern matched for '{}', returning as-is",
        remote
    );
    remote.to_string()
}

fn open_cli_error(error: OpenError) -> CliError {
    match error {
        OpenError::NotInRepo => CliError::repo_not_found(),
        OpenError::ConfigRead(message) => {
            CliError::fatal(format!("failed to read remote configuration: {message}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        OpenError::NoRemoteConfigured => CliError::fatal("no remote configured")
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("add a remote first, for example: 'libra remote add origin <url>'."),
        OpenError::RemoteMissingUrl(name) => {
            CliError::fatal(format!("remote '{name}' is configured but has no URL"))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(format!(
                    "configure the URL: 'libra config set remote.{name}.url <url>'."
                ))
        }
        OpenError::UnsafeUrl(url) => CliError::fatal(format!(
            "calculated URL '{url}' is unsafe or invalid. Only http/https are supported."
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_hint("pass an explicit https:// URL or configure a supported remote URL."),
        OpenError::BrowserLaunch(message) => {
            CliError::fatal(format!("failed to open browser: {message}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        }
    }
}

// Unit test
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transform_url() {
        assert_eq!(
            transform_url("git@github.com:libra-tools/libra.git"),
            "https://github.com/libra-tools/libra"
        );
        assert_eq!(
            transform_url("git@gitlab.com:group/project.git"),
            "https://gitlab.com/group/project"
        );
        assert_eq!(
            transform_url("https://github.com/libra-tools/libra.git"),
            "https://github.com/libra-tools/libra"
        );
        assert_eq!(
            transform_url("ssh://git@github.com/libra-tools/libra.git"),
            "https://github.com/libra-tools/libra"
        );
        assert_eq!(
            transform_url("ssh://user@host.com:2222/repo.git"),
            "https://host.com/repo"
        );
    }

    #[test]
    fn test_is_safe_url() {
        assert!(is_safe_url("https://github.com/rust-lang/rust"));
        assert!(is_safe_url("http://github.com/rust-lang/rust"));
        assert!(!is_safe_url("file:///etc/passwd"));
        assert!(!is_safe_url("javascript:alert(1)"));
        assert!(!is_safe_url("ftp://github.com/rust-lang/rust"));
    }

    #[test]
    fn windows_start_url_argument_does_not_double_quote_urls() {
        assert_eq!(
            windows_start_url_argument("https://github.com/libra-tools/libra").expect("simple URL"),
            "https://github.com/libra-tools/libra"
        );
        assert_eq!(
            windows_start_url_argument("https://evil.example/repo&calc.exe")
                .expect("cmd metacharacters are escaped once"),
            "\"https://evil.example/repo&calc.exe\""
        );
    }

    #[test]
    fn open_error_display_pins_each_variant() {
        assert_eq!(
            OpenError::NotInRepo.to_string(),
            "not a libra repository (or any of the parent directories): .libra",
        );
        assert_eq!(
            OpenError::ConfigRead("database is locked".to_string()).to_string(),
            "failed to read remote configuration: database is locked",
        );
        assert_eq!(
            OpenError::NoRemoteConfigured.to_string(),
            "no remote configured",
        );
        assert_eq!(
            OpenError::RemoteMissingUrl("origin".to_string()).to_string(),
            "remote 'origin' is configured but has no URL",
        );
        assert_eq!(
            OpenError::UnsafeUrl("file:///etc/passwd".to_string()).to_string(),
            "calculated URL 'file:///etc/passwd' is unsafe or invalid. Only http/https are supported.",
        );
        assert_eq!(
            OpenError::BrowserLaunch("xdg-open not found".to_string()).to_string(),
            "failed to open browser: xdg-open not found",
        );
    }
}
