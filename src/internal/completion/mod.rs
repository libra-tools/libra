//! Completion subsystem boundary (plan-20260923 / ADR-CP-03).
//!
//! Keeps static metadata attachment and AOT generation on top of the single
//! compiled `clap::Command` tree without duplicating CLI parsing.

pub mod static_metadata;

use clap_complete::Shell;

/// Default executable name registered in generated AOT completion scripts.
pub const DEFAULT_BIN_NAME: &str = "libra";

/// Maximum allowed length for `--bin-name` (bounded shell-safe identifier).
pub const MAX_BIN_NAME_LEN: usize = 64;

/// Validate a binary alias name for AOT completion generation (CP-04).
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
    let mut cmd = build_static_completion_command(root).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| format!("{}:{:?} ({})", e.command_path, e.arg_id, e.reason))
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let mut buffer: Vec<u8> = Vec::new();
    clap_complete::generate(shell, &mut cmd, valid_bin_name, &mut buffer);
    Ok(String::from_utf8_lossy(&buffer).into_owned())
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
}
