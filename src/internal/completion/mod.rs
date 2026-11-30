//! Completion subsystem boundary (plan-20260923 / ADR-CP-03).
//!
//! Keeps static metadata attachment and AOT generation on top of the single
//! compiled `clap::Command` tree without duplicating CLI parsing.

pub mod static_metadata;

use clap_complete::Shell;

/// Validate static completion metadata against `root` and return the prepared
/// command tree for AOT completion generation.
pub fn build_static_completion_command(
    root: clap::Command,
) -> Result<clap::Command, Vec<static_metadata::UnknownRegistrationKey>> {
    static_metadata::apply_static_metadata(root)
}

/// Generate a static shell completion script from the validated `clap::Command`
/// tree for `shell`.
pub fn generate_static_script(shell: Shell, root: clap::Command) -> Result<String, String> {
    let mut cmd = build_static_completion_command(root).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| format!("{}:{:?} ({})", e.command_path, e.arg_id, e.reason))
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let mut buffer: Vec<u8> = Vec::new();
    clap_complete::generate(shell, &mut cmd, "libra", &mut buffer);
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}
