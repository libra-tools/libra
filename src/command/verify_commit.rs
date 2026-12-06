//! Implements `verify-commit` for verifying GPG and SSH commit signatures.

use std::io::Write;

use clap::Parser;
use git_internal::internal::object::commit::Commit;
use serde::Serialize;

use crate::{
    command::{
        commit::{
            CommitSignatureStatus, extract_unsigned_commit_payload,
            verify_commit_signature_detailed,
        },
        load_object,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util,
    },
};

pub const VERIFY_COMMIT_EXAMPLES: &str = "\
EXAMPLES:
    libra verify-commit HEAD                        Verify the signature on HEAD
    libra verify-commit --raw HEAD                  Print raw GPG status lines to stderr
    libra verify-commit -v HEAD                     Print unsigned commit contents and verify
    libra verify-commit HEAD HEAD~1                 Verify multiple commits in sequence
    libra --json verify-commit HEAD                 Emit structured JSON verification results";

/// Check the GPG or SSH signature of commits.
#[derive(Parser, Debug, Clone)]
pub struct VerifyCommitArgs {
    /// Print the raw status output from the signature verifier to stderr instead of human-readable diagnostics.
    #[clap(long = "raw", overrides_with_all = ["raw", "no_raw"])]
    pub raw: bool,

    /// Print human-readable signature diagnostics instead of raw status output.
    #[clap(long = "no-raw", overrides_with_all = ["raw", "no_raw"])]
    pub no_raw: bool,

    /// Print the contents of each signed commit object to stdout before validating it.
    #[clap(short = 'v', long = "verbose", overrides_with_all = ["verbose", "no_verbose"])]
    pub verbose: bool,

    /// Do not print commit object contents to stdout before validating.
    #[clap(long = "no-verbose", overrides_with_all = ["verbose", "no_verbose"])]
    pub no_verbose: bool,

    /// Commit revisions to verify.
    #[clap(value_name = "COMMIT")]
    pub commits: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyCommitEntry {
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub verified: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    pub output: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub raw_status: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyCommitOutput {
    pub verified: bool,
    pub results: Vec<VerifyCommitEntry>,
}

pub async fn execute_safe(args: VerifyCommitArgs, output: &OutputConfig) -> CliResult<()> {
    if args.commits.is_empty() {
        return Err(
            CliError::command_usage("verify-commit requires at least one commit")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let mut results = Vec::with_capacity(args.commits.len());
    let mut any_failed = false;

    for rev in &args.commits {
        let commit_id = match util::get_commit_base_typed(rev).await {
            Ok(id) => id,
            Err(_) => {
                if !output.is_json() && !output.quiet {
                    eprintln!("error: commit '{rev}' not found.");
                }
                results.push(VerifyCommitEntry {
                    input: rev.clone(),
                    commit: None,
                    verified: false,
                    status: "not_found".to_string(),
                    signer: None,
                    output: format!("error: commit '{rev}' not found.\n"),
                    raw_status: String::new(),
                    warnings: Vec::new(),
                });
                any_failed = true;
                continue;
            }
        };

        let commit = load_object::<Commit>(&commit_id).map_err(|err| {
            CliError::fatal(format!("failed to load commit {commit_id}: {err}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;

        if args.verbose
            && !output.is_json()
            && !output.quiet
            && let Some(payload) = extract_unsigned_commit_payload(&commit)
                .map_err(|err| CliError::fatal(err.to_string()))?
        {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&payload).map_err(|err| {
                CliError::fatal(format!("failed to write commit payload: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            stdout.flush().map_err(|err| {
                CliError::fatal(format!("failed to flush stdout: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }

        let verification = verify_commit_signature_detailed(&commit)
            .await
            .map_err(|err| CliError::fatal(err.to_string()))?;

        let (verified, status_str) = match verification.status {
            CommitSignatureStatus::Good { .. } => (true, "good"),
            CommitSignatureStatus::Bad => (false, "bad"),
            CommitSignatureStatus::Unsigned => (false, "unsigned"),
        };

        if !output.is_json() && !output.quiet {
            let mut stderr = std::io::stderr().lock();
            let rendered = if args.raw {
                &verification.raw_status
            } else {
                &verification.gpg_output
            };
            if !rendered.is_empty() {
                let _ = stderr.write_all(rendered.as_bytes());
                if !rendered.ends_with('\n') {
                    let _ = stderr.write_all(b"\n");
                }
            }
            if !args.raw {
                for warning in &verification.warnings {
                    let _ = writeln!(stderr, "warning: {warning}");
                }
            }
        }

        if !verified {
            any_failed = true;
        }

        results.push(VerifyCommitEntry {
            input: rev.clone(),
            commit: Some(commit_id.to_string()),
            verified,
            status: status_str.to_string(),
            signer: verification.signer,
            output: verification.gpg_output,
            raw_status: verification.raw_status,
            warnings: verification.warnings,
        });
    }

    if output.is_json() {
        emit_json_data(
            "verify-commit",
            &VerifyCommitOutput {
                verified: !any_failed,
                results,
            },
            output,
        )?;
    }

    if any_failed {
        return Err(CliError::silent_exit(1));
    }

    Ok(())
}
