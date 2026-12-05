//! Completion subsystem boundary (plan-20260923 / ADR-CP-03 & ADR-CP-04).
//!
//! Keeps static metadata attachment, AOT script generation, opt-in dynamic
//! registration, and bounded read-only `COMPLETE=<shell>` callback handling on top
//! of the single compiled `clap::Command` tree without duplicating CLI parsing.

pub mod context;
pub mod providers;
pub mod registry;
pub mod static_metadata;

use std::{
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::Instant,
};

use clap_complete::{
    CompleteEnv, Shell,
    env::{Bash, Elvish, EnvCompleter, Fish, Powershell, Shells, Zsh},
};

use crate::internal::completion::context::{CompletionContext, configured_deadlines};

/// Default executable name registered in generated completion scripts.
pub const DEFAULT_BIN_NAME: &str = "libra";

/// Maximum allowed length for `--bin-name` (bounded shell-safe identifier).
pub const MAX_BIN_NAME_LEN: usize = 64;

/// Environment variable activating `clap_complete` dynamic completion callbacks.
pub const COMPLETE_ENV_VAR: &str = "COMPLETE";

/// Validate a binary alias name for completion script generation (CP-04 / CP-07).
///
/// Accepts only a bounded shell-safe ASCII identifier:
/// - length in `1..=64`
/// - characters limited to ASCII letters, ASCII digits, `_`, and `-`
/// - must not start with `-` (which shells interpret as an option to `complete`/`compdef`)
pub fn validate_bin_name(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_BIN_NAME_LEN {
        return Err(format!(
            "binary name length must be between 1 and {MAX_BIN_NAME_LEN} ASCII characters"
        ));
    }
    if raw.starts_with('-') {
        return Err("binary name must not start with '-'".to_string());
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("binary name may contain only ASCII letters, digits, '_', and '-'".to_string());
    }
    Ok(raw.to_string())
}

/// Validate static completion metadata against `root` and return the prepared
/// command tree for AOT completion generation.
pub fn build_static_completion_command(
    root: clap::Command,
) -> Result<clap::Command, Vec<static_metadata::UnknownRegistrationKey>> {
    static_metadata::apply_static_metadata(root)
}

/// Build the full completion command tree (static metadata, dynamic `ArgValueCompleter`s,
/// and hidden completion-only `--git-dir`/`--work-tree` root location options) without
/// mutating `Cli::command()`.
pub fn build_dynamic_completion_command(
    root: clap::Command,
    ctx: Arc<CompletionContext>,
) -> Result<clap::Command, Vec<static_metadata::UnknownRegistrationKey>> {
    let cmd = static_metadata::apply_static_metadata(root)?;
    let cmd = registry::apply_dynamic_completers(cmd, ctx)?;
    // `src/cli.rs` extracts leading `--git-dir` / `--work-tree` before clap parses `Cli`.
    // Attaching hidden completion-only definitions on the dynamic completion tree lets
    // `clap_complete::engine::complete` skip their values and complete the subcommand normally.
    Ok(cmd
        .arg(
            clap::Arg::new("__completion_git_dir")
                .long("git-dir")
                .num_args(1)
                .value_hint(clap::ValueHint::DirPath)
                .hide(true),
        )
        .arg(
            clap::Arg::new("__completion_work_tree")
                .long("work-tree")
                .num_args(1)
                .value_hint(clap::ValueHint::DirPath)
                .hide(true),
        ))
}

/// Generate a static shell completion script from the validated `clap::Command`
/// tree for `shell`, registering the default `libra` binary name.
pub fn generate_static_script(shell: Shell, root: clap::Command) -> Result<String, String> {
    generate_static_script_for_bin(shell, root, DEFAULT_BIN_NAME)
}

/// Generate a static shell completion script from the validated `clap::Command`
/// tree for `shell`, registering `bin_name` (validated via [`validate_bin_name`]).
pub fn generate_static_script_for_bin(
    shell: Shell,
    root: clap::Command,
    bin_name: &str,
) -> Result<String, String> {
    let valid_bin_name = validate_bin_name(bin_name)?;
    let mut cmd = build_static_completion_command(root).map_err(format_registration_errors)?;
    let mut buffer: Vec<u8> = Vec::new();
    clap_complete::generate(shell, &mut cmd, valid_bin_name, &mut buffer);
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// Generate an opt-in dynamic completion registration script for `shell` registering
/// `bin_name` (CP-07 / ADR-CP-02).
///
/// Validates both static metadata and the dynamic provider registry against `root` before
/// emitting the shell registration stub that calls back into `COMPLETE=<shell> <bin_name> -- ...`.
pub fn generate_dynamic_registration_script_for_bin(
    shell: Shell,
    root: clap::Command,
    bin_name: &str,
) -> Result<String, String> {
    let valid_bin_name = validate_bin_name(bin_name)?;
    let _cmd = build_dynamic_completion_command(root, Arc::new(CompletionContext::empty()))
        .map_err(format_registration_errors)?;

    let completer = env_completer_for_shell(shell);
    let mut buffer: Vec<u8> = Vec::new();
    completer
        .write_registration(
            COMPLETE_ENV_VAR,
            &valid_bin_name,
            &valid_bin_name,
            &valid_bin_name,
            &mut buffer,
        )
        .map_err(|err| format!("failed to render dynamic registration script: {err}"))?;
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn env_completer_for_shell(shell: Shell) -> &'static dyn EnvCompleter {
    match shell {
        Shell::Bash => &Bash,
        Shell::Zsh => &Zsh,
        Shell::Fish => &Fish,
        Shell::PowerShell => &Powershell,
        Shell::Elvish => &Elvish,
        _ => &Bash,
    }
}

fn format_registration_errors(errors: Vec<static_metadata::UnknownRegistrationKey>) -> String {
    errors
        .into_iter()
        .map(|e| format!("{}:{:?} ({})", e.command_path, e.arg_id, e.reason))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Intercept recognized `COMPLETE=<shell>` dynamic completion requests before any
/// side-effectful CLI startup (tracing, auto-upgrade, recovery, migrations, DB bootstrap,
/// hooks, or command preflight) (CP-07 / ADR-CP-04).
///
/// Returns `None` for normal invocations (when `COMPLETE` is unset, empty, `"0"`, or not a
/// recognized shell name) so ordinary CLI behavior is preserved 100% unchanged.
///
/// Returns `Some(0)` once a recognized completion request has been handled (or timed out
/// cleanly within the process-level 250 ms deadline with empty stdout and empty stderr).
pub fn maybe_run_dynamic_completion() -> Option<i32> {
    let raw_shell = std::env::var_os(COMPLETE_ENV_VAR)?;
    if raw_shell.is_empty() || raw_shell == "0" {
        return None;
    }

    let shell_path = Path::new(&raw_shell);
    let stem = shell_path
        .file_stem()
        .unwrap_or(shell_path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let shells = Shells::builtins();
    let shell_completer = shells.completer(&stem)?;
    let shell_name = shell_completer.name();

    let process_start = Instant::now();
    let (process_budget, provider_budget) = configured_deadlines();
    let process_deadline = process_start + process_budget;

    let args: Vec<OsString> = std::env::args_os().collect();
    let current_dir = std::env::current_dir().ok();

    // Distinguish registration mode (no `--` separator) from callback mode (`--` followed by words).
    let escape_pos = args.iter().skip(1).position(|a| a == "--").map(|i| i + 1);
    let Some(sep_idx) = escape_pos else {
        // Registration mode (`COMPLETE=<shell> libra` or `COMPLETE=<shell> lba`):
        // delegate directly to `clap_complete::CompleteEnv::with_factory`.
        let bin_override = args
            .first()
            .and_then(|arg0| Path::new(arg0).file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| validate_bin_name(s).is_ok())
            .map(str::to_string);
        let mut env = CompleteEnv::with_factory(|| {
            build_dynamic_completion_command(
                crate::cli::build_cli_command(),
                Arc::new(CompletionContext::empty()),
            )
            .unwrap_or_else(|_| crate::cli::build_cli_command())
        });
        if let Some(bin) = bin_override {
            env = env.bin(bin);
        }
        let _ = env.try_complete(args, current_dir.as_deref());
        return Some(0);
    };

    // Prevent any recursive completion activation.
    // SAFETY: invoked at single-threaded process startup before tracing/Tokio/CLI threads spawn.
    unsafe {
        std::env::remove_var(COMPLETE_ENV_VAR);
    }

    let words = args[sep_idx + 1..].to_vec();
    if words.is_empty() {
        return Some(0);
    }

    let target_index = resolve_shell_target_index(shell_name, &words);
    let remaining = process_deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Some(0);
    }

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1);
    let shell_name_owned = shell_name.to_string();
    let worker_cwd = current_dir.clone();
    let _worker = std::thread::Builder::new()
        .name("libra-complete".to_string())
        .spawn(move || {
            let output = compute_callback_bytes(
                &shell_name_owned,
                words,
                target_index,
                worker_cwd,
                process_deadline,
                provider_budget,
            );
            let _ = tx.send(output);
        });

    let remaining = process_deadline.saturating_duration_since(Instant::now());
    if let Ok(bytes) = rx.recv_timeout(remaining)
        && !bytes.is_empty()
    {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&bytes);
        let _ = stdout.flush();
    }

    // Always exit 0 with clean stderr, including on deadline expiry or unavailable data.
    Some(0)
}

fn resolve_shell_target_index(shell_name: &str, words: &[OsString]) -> usize {
    match shell_name {
        "fish" | "powershell" => words.len().saturating_sub(1),
        _ => std::env::var("_CLAP_COMPLETE_INDEX")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| words.len().saturating_sub(1)),
    }
}

fn compute_callback_bytes(
    shell_name: &str,
    words: Vec<OsString>,
    target_index: usize,
    current_dir: Option<PathBuf>,
    process_deadline: Instant,
    provider_budget: std::time::Duration,
) -> Vec<u8> {
    let shells = Shells::builtins();
    let Some(shell) = shells.completer(shell_name) else {
        return Vec::new();
    };
    let root_cmd = crate::cli::build_cli_command();
    let ctx = Arc::new(CompletionContext::from_env_words_with_deadlines(
        &root_cmd,
        &words,
        target_index,
        current_dir.clone(),
        process_deadline,
        provider_budget,
    ));
    let effective_dir = ctx.effective_cwd().map(Path::to_path_buf).or(current_dir);

    let Ok(mut cmd) = build_dynamic_completion_command(root_cmd, ctx) else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    if shell
        .write_complete(&mut cmd, words, effective_dir.as_deref(), &mut buf)
        .is_err()
    {
        return Vec::new();
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_bin_name_accepts_shell_safe_bounded_names() {
        assert_eq!(validate_bin_name("libra").as_deref(), Ok("libra"));
        assert_eq!(validate_bin_name("lba").as_deref(), Ok("lba"));
        assert_eq!(validate_bin_name("a").as_deref(), Ok("a"));
        assert_eq!(
            validate_bin_name("libra_dev-2").as_deref(),
            Ok("libra_dev-2")
        );
        let max_len = "a".repeat(MAX_BIN_NAME_LEN);
        assert_eq!(validate_bin_name(&max_len).as_deref(), Ok(max_len.as_str()));
    }

    #[test]
    fn validate_bin_name_rejects_empty_overlong_leading_hyphen_and_unsafe_chars() {
        let too_long = "a".repeat(MAX_BIN_NAME_LEN + 1);
        for bad in [
            "",
            too_long.as_str(),
            "-lba",
            "lba;id",
            "lba$(id)",
            "lba foo",
            "../lba",
            "lba.exe",
            "lba'test",
            "lba\"test",
            "lba\nfoo",
            "lba/sub",
            "lbaé",
        ] {
            assert!(
                validate_bin_name(bad).is_err(),
                "expected validate_bin_name({bad:?}) to fail"
            );
        }
    }

    #[test]
    fn dynamic_registration_script_emits_for_all_five_shells() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Elvish,
        ] {
            let script = generate_dynamic_registration_script_for_bin(
                shell,
                crate::cli::build_cli_command(),
                "libra",
            )
            .expect("dynamic registration script must succeed");
            assert!(
                script.contains("COMPLETE") && script.contains("libra"),
                "dynamic registration script for {shell} missing COMPLETE/libra:\n{script}"
            );
        }
    }
}
