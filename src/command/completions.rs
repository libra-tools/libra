//! `libra completions <shell>` — generate a shell completion script for the
//! Libra CLI, matching the ergonomics of Lore's `completions` command and the
//! `git completion` contrib scripts.
//!
//! The script is produced by `clap_complete` from the live clap command tree,
//! so it always tracks the actual subcommand/flag surface without a hand-kept
//! table. It touches no repository state and works outside a repository.

use std::io::Write;

use clap::Parser;
use clap_complete::Shell;
use serde::Serialize;

use crate::{
    internal::completion::{DEFAULT_BIN_NAME, validate_bin_name},
    utils::output::{OutputConfig, emit_json_data},
};

pub const COMPLETIONS_EXAMPLES: &str = "\
EXAMPLES:
    libra completions bash > /etc/bash_completion.d/libra   Install static bash completion
    libra completions bash --bin-name lba                    Generate bash completion for `lba`
    eval \"$(libra completions bash --dynamic)\"               Enable opt-in dynamic bash completion
    libra completions zsh > ~/.zsh/completions/_libra        Install zsh completion
    libra completions fish > ~/.config/fish/completions/libra.fish
    eval \"$(libra completions bash)\"                         Load into the current shell
    libra --json completions bash                            Structured { shell, script }";

/// Generate a shell completion script for `libra` (or a binary alias such as `lba`).
#[derive(Parser, Debug)]
#[command(after_help = COMPLETIONS_EXAMPLES)]
pub struct CompletionsArgs {
    /// Shell to generate a completion script for.
    #[arg(value_enum, value_name = "SHELL")]
    pub shell: Shell,

    /// Binary name to register in the generated completion script (e.g. `lba`).
    #[arg(
        long = "bin-name",
        value_name = "NAME",
        default_value = DEFAULT_BIN_NAME,
        value_parser = validate_bin_name
    )]
    pub bin_name: String,

    /// Generate an opt-in dynamic completion registration script that queries `libra` at tab-completion time.
    #[arg(long = "dynamic")]
    pub dynamic: bool,
}

#[derive(Debug, Serialize)]
struct CompletionsOutput {
    shell: String,
    script: String,
}

/// Generate the completion script for `args.shell`.
///
/// # Arguments
/// * `args` - the requested shell and target binary name (defaults to `libra`).
/// * `cmd` - the fully-built root clap command (`Cli::command()`), passed in
///   so this module stays decoupled from the private CLI struct.
/// * `output` - global output config; `--json`/`--machine` wrap the script in a
///   `{ shell, script }` envelope, otherwise the raw script is written to stdout.
pub fn execute_safe(
    args: CompletionsArgs,
    cmd: clap::Command,
    output: &OutputConfig,
) -> crate::utils::error::CliResult<()> {
    let script = if args.dynamic {
        crate::internal::completion::generate_dynamic_registration_script_for_bin(
            args.shell,
            cmd,
            &args.bin_name,
        )
        .map_err(|detail| {
            crate::utils::error::CliError::fatal(format!(
                "dynamic completion metadata validation failed: {detail}"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
        })?
    } else {
        crate::internal::completion::generate_static_script_for_bin(args.shell, cmd, &args.bin_name)
            .map_err(|detail| {
                crate::utils::error::CliError::fatal(format!(
                    "static completion metadata validation failed: {detail}"
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
            })?
    };

    if output.is_json() {
        emit_json_data(
            "completions",
            &CompletionsOutput {
                shell: args.shell.to_string(),
                script,
            },
            output,
        )
    } else {
        // Write the script verbatim so it can be piped directly to a file or
        // `eval`'d; do not add or strip a trailing newline.
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        handle.write_all(script.as_bytes()).map_err(|e| {
            crate::utils::error::CliError::io(format!("failed to write completion script: {e}"))
        })?;
        // Propagate flush failures too: a script left in the buffer would be a
        // silently truncated completion file despite a success exit code.
        handle.flush().map_err(|e| {
            crate::utils::error::CliError::io(format!("failed to flush completion script: {e}"))
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    // A tiny stand-in root command so the unit test does not depend on the
    // private `Cli` struct in `cli.rs`; the real dispatch passes `Cli::command()`.
    #[derive(Parser)]
    #[command(name = "libra")]
    struct FakeRoot {
        #[arg(long)]
        verbose: bool,
    }

    fn render(shell: Shell) -> String {
        let mut buffer = Vec::new();
        let mut cmd = FakeRoot::command();
        clap_complete::generate(shell, &mut cmd, "libra", &mut buffer);
        String::from_utf8(buffer).expect("completion script is UTF-8")
    }

    #[test]
    fn bash_script_mentions_binary() {
        let script = render(Shell::Bash);
        assert!(script.contains("libra"), "bash script should mention libra");
    }

    #[test]
    fn every_shell_generates_nonempty_script() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Elvish,
        ] {
            assert!(
                !render(shell).is_empty(),
                "{shell} completion script should be non-empty"
            );
        }
    }
}
