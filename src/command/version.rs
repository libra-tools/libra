//! `libra version` — print Libra's identity and stable build defaults.
//!
//! This command deliberately reads no repository state so compatibility tools
//! can probe the binary before creating or opening a repository.

use std::io::Write;

use clap::Parser;

use crate::utils::error::{CliError, CliResult};

#[derive(Parser, Debug)]
pub struct VersionArgs {
    /// Print default build options consumed by compatibility tooling.
    #[arg(long)]
    pub build_options: bool,
}

pub fn execute_safe(args: VersionArgs) -> CliResult<()> {
    let mut text = format!("libra {}\n", env!("CARGO_PKG_VERSION"));
    if args.build_options {
        text.push_str("default-hash: sha1\n");
        text.push_str("default-ref-storage-format: files\n");
    }

    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(text.as_bytes())
        .map_err(|error| CliError::io(format!("failed to write version output: {error}")))?;
    handle
        .flush()
        .map_err(|error| CliError::io(format!("failed to flush version output: {error}")))?;
    Ok(())
}
