//! Auto-upgrade CLI surface (plan-20260714 §A.7/§A.10).
//!
//! The only user-visible aspect here is the HIDDEN, front-of-argv
//! `__upgrade-probe` entry: the auto-upgrade machinery spawns a downloaded
//! candidate (and, after install, the installed target) as
//! `libra __upgrade-probe --kind <version|pre-install|post-install>
//! --expected-version <X.Y.Z>` to self-check it. The probe is recognized at
//! the very front of argv parsing, BEFORE clap, repo preflight, schema
//! migration, transaction recovery, config writes and background tasks
//! (§A.7): it performs ONLY a side-effect-free identity self-check and exits,
//! never forwarding to a real user command.
//!
//! Because it is front-scanned (like `help error-codes`) rather than a clap
//! subcommand, it is invisible to help, the Command-Groups banner, and every
//! `docs`/`COMPATIBILITY` compat guard — no allowlist edits are required.

use crate::utils::error::{CliError, CliResult};

/// The literal front-of-argv token that selects the probe entry.
pub const UPGRADE_PROBE_TOKEN: &str = "__upgrade-probe";

/// Parsed probe request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRequest {
    pub kind: String,
    pub expected_version: String,
}

/// Recognize a `__upgrade-probe …` invocation from raw argv (the first argv element is the
/// program name). Returns `None` for every other command so normal dispatch
/// is untouched.
///
/// The grammar is fixed and closed: exactly
/// `__upgrade-probe --kind <k> --expected-version <v>` (order-independent,
/// each flag once). Anything else returns a rejection so a malformed probe
/// invocation fails closed rather than silently self-checking.
pub fn parse_probe_argv(
    argv: &[std::ffi::OsString],
) -> Option<Result<ProbeRequest, ProbeArgError>> {
    // Positions are taken from the RAW argv, never from a filtered view: the
    // probe token must be argv[1] exactly. Filtering non-UTF-8 tokens out
    // first would shift indices, so `libra <non-utf8> __upgrade-probe …`
    // would be accepted as a probe — a command line that is not one.
    if argv.get(1)?.to_str() != Some(UPGRADE_PROBE_TOKEN) {
        return None;
    }
    // The tail is a fixed set of ASCII flags and values; a non-UTF-8 token in
    // it is a malformed probe, reported as such rather than dropped.
    let mut tail = Vec::with_capacity(argv.len().saturating_sub(2));
    for arg in &argv[2..] {
        match arg.to_str() {
            Some(text) => tail.push(text.to_string()),
            None => {
                return Some(Err(ProbeArgError::Unexpected(
                    arg.to_string_lossy().into_owned(),
                )));
            }
        }
    }
    Some(parse_probe_tail(&tail))
}

/// Malformed probe argv (still consumed by the front entry — never forwarded).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeArgError {
    #[error("unexpected argument '{0}' for __upgrade-probe")]
    Unexpected(String),
    #[error("--{0} was supplied more than once")]
    Duplicate(&'static str),
    #[error("--{0} requires a value")]
    MissingValue(&'static str),
    #[error("--kind must be one of version, pre-install, post-install")]
    BadKind,
    #[error("--kind and --expected-version are both required")]
    MissingRequired,
}

fn parse_probe_tail(tail: &[String]) -> Result<ProbeRequest, ProbeArgError> {
    let mut kind: Option<String> = None;
    let mut expected: Option<String> = None;
    let mut i = 0;
    while i < tail.len() {
        match tail[i].as_str() {
            "--kind" => {
                if kind.is_some() {
                    return Err(ProbeArgError::Duplicate("kind"));
                }
                let value = tail.get(i + 1).ok_or(ProbeArgError::MissingValue("kind"))?;
                if !matches!(value.as_str(), "version" | "pre-install" | "post-install") {
                    return Err(ProbeArgError::BadKind);
                }
                kind = Some(value.clone());
                i += 2;
            }
            "--expected-version" => {
                if expected.is_some() {
                    return Err(ProbeArgError::Duplicate("expected-version"));
                }
                let value = tail
                    .get(i + 1)
                    .ok_or(ProbeArgError::MissingValue("expected-version"))?;
                expected = Some(value.clone());
                i += 2;
            }
            other => return Err(ProbeArgError::Unexpected(other.to_string())),
        }
    }
    match (kind, expected) {
        (Some(kind), Some(expected_version)) => Ok(ProbeRequest {
            kind,
            expected_version,
        }),
        _ => Err(ProbeArgError::MissingRequired),
    }
}

/// The running binary's compiled version — the identity a probe checks.
fn running_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Execute a probe request and return the process result. Success (exit 0)
/// means the running binary IS the expected version; any mismatch or
/// malformed request is a silent nonzero exit so the caller fails closed.
///
/// The check is intentionally minimal and side-effect free: it reads only the
/// compile-time version, touches no repository, config, network or filesystem
/// state, and prints nothing (the probe is spawned with null stdio anyway).
pub fn run_probe(request: Result<ProbeRequest, ProbeArgError>) -> CliResult<()> {
    let healthy = match request {
        Ok(req) => req.expected_version == running_version(),
        Err(_) => false,
    };
    if healthy {
        Ok(())
    } else {
        // Silent nonzero exit — the orchestrator interprets any failure as an
        // unhealthy candidate and rolls back / discards it.
        Err(CliError::silent_exit(1))
    }
}

/// Whether `argv` selects the probe entry (used by the CLI front scan to
/// decide before doing anything else).
pub fn is_probe_invocation(argv: &[std::ffi::OsString]) -> bool {
    argv.get(1).and_then(|arg| arg.to_str()) == Some(UPGRADE_PROBE_TOKEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<std::ffi::OsString> {
        parts.iter().map(std::ffi::OsString::from).collect()
    }

    /// A non-UTF-8 token BEFORE the probe token must not be filtered away:
    /// the probe is recognised by position, so dropping it would turn a
    /// command line that is not a probe into one.
    #[cfg(unix)]
    #[test]
    fn a_token_before_the_probe_token_is_not_skipped() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let argv = vec![
            OsString::from("libra"),
            OsString::from_vec(vec![0xff]),
            OsString::from(UPGRADE_PROBE_TOKEN),
            OsString::from("--kind"),
            OsString::from("version"),
        ];
        assert!(
            parse_probe_argv(&argv).is_none(),
            "the probe token must be argv[1] exactly"
        );
    }

    /// A non-UTF-8 token INSIDE the probe tail is a malformed probe, not a
    /// silently dropped argument.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_probe_tail_token_is_rejected() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let argv = vec![
            OsString::from("libra"),
            OsString::from(UPGRADE_PROBE_TOKEN),
            OsString::from_vec(vec![0xff]),
        ];
        assert!(matches!(
            parse_probe_argv(&argv),
            Some(Err(ProbeArgError::Unexpected(_)))
        ));
    }

    #[test]
    fn non_probe_argv_is_ignored() {
        assert!(parse_probe_argv(&argv(&["libra", "status"])).is_none());
        assert!(parse_probe_argv(&argv(&["libra"])).is_none());
        assert!(!is_probe_invocation(&argv(&["libra", "commit"])));
    }

    #[test]
    fn well_formed_probe_parses_all_kinds() {
        for kind in ["version", "pre-install", "post-install"] {
            let parsed = parse_probe_argv(&argv(&[
                "libra",
                "__upgrade-probe",
                "--kind",
                kind,
                "--expected-version",
                "1.2.3",
            ]))
            .unwrap()
            .unwrap();
            assert_eq!(parsed.kind, kind);
            assert_eq!(parsed.expected_version, "1.2.3");
        }
        // Order-independent.
        let parsed = parse_probe_argv(&argv(&[
            "libra",
            "__upgrade-probe",
            "--expected-version",
            "9.9.9",
            "--kind",
            "version",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.expected_version, "9.9.9");
    }

    #[test]
    fn malformed_probe_argv_is_rejected_not_forwarded() {
        // Still recognized as a probe invocation (Some), but an Err tail.
        for bad in [
            vec!["libra", "__upgrade-probe"],
            vec!["libra", "__upgrade-probe", "--kind", "version"],
            vec![
                "libra",
                "__upgrade-probe",
                "--kind",
                "bogus",
                "--expected-version",
                "1.0.0",
            ],
            vec![
                "libra",
                "__upgrade-probe",
                "--kind",
                "version",
                "--kind",
                "version",
                "--expected-version",
                "1.0.0",
            ],
            vec!["libra", "__upgrade-probe", "--kind"],
            vec!["libra", "__upgrade-probe", "status"],
            vec!["libra", "__upgrade-probe", "--expected-version", "1.0.0"],
        ] {
            let parsed = parse_probe_argv(&argv(&bad)).expect("recognized as probe");
            assert!(parsed.is_err(), "{bad:?} should be a malformed probe");
            // And run_probe fails closed on it.
            assert!(run_probe(parsed).is_err());
        }
    }

    #[test]
    fn probe_passes_only_for_the_running_version() {
        let ok = ProbeRequest {
            kind: "version".into(),
            expected_version: running_version().to_string(),
        };
        assert!(run_probe(Ok(ok)).is_ok());
        let mismatch = ProbeRequest {
            kind: "post-install".into(),
            expected_version: "0.0.0-not-this".into(),
        };
        let err = run_probe(Ok(mismatch)).unwrap_err();
        assert_eq!(err.exit_code(), 1);
    }
}

// ─── the visible `libra upgrade` command (manual signed-channel upgrade) ─────

use std::{
    future::Future,
    io::{IsTerminal, Write},
    pin::Pin,
};

use clap::Parser;

use crate::{
    internal::upgrade::{
        flow::FlowError,
        manifest::ReleaseVersion,
        orchestrator::{
            ManualCheckOutcome, ManualInstallReport, ManualUpgrade, ManualUpgradeError,
            installed_channel_for_current_binary, manual_upgrade_check_with_options,
        },
        settings::{UpgradeChannel, effective_channel_for_upgrade},
    },
    utils::{error::StableErrorCode, output::OutputConfig},
};

/// SQR-317 read-only guidance surfaced whenever this binary cannot upgrade
/// itself because no official signed install can be confirmed (missing trust
/// root, absent marker, or a marker that fails validation).
///
/// This phase publishes NO executable reinstall step: no download pipe, no
/// source rebuild command, no reinstall from a self-reported version, and no
/// PATH lookup of a same-named tool. The signed reinstall procedure is owned
/// by SQR-235 and is not enabled here.
///
/// Exactly two hints: [`CliError::with_hint`] silently drops a third, so the
/// source-handling statement and the read-only checklist are folded together.
const NOT_OFFICIAL_INSTALL_GUIDANCE: &[&str; 2] = &[
    "libra cannot confirm an official signed install marker for this binary, so it will not \
     download, replace, or migrate anything; a source checkout must be changed manually through \
     the same source that produced this binary (a Cargo command without an explicit target can \
     overwrite an existing program and is not offered here), and a same-named `libra` found on \
     PATH is not a delivered migration capability",
    "read-only next steps: keep this binary, its install directory, and every existing state file \
     exactly as they are; confirm the original install source of this binary before changing \
     anything; then ask a trusted Libra support channel for a separately approved version change \
     or recovery",
];

/// SQR-317 read-only guidance surfaced when this platform is outside the
/// signed release matrix. The statement names only the support paths that
/// actually exist for such a platform: there is no published signed release
/// for it, so there is nothing to check and nothing to install.
///
/// Exactly two hints, for the same `with_hint` budget reason as above.
const UNSUPPORTED_PLATFORM_GUIDANCE: &[&str; 2] = &[
    "signed releases are published only for: linux-amd64, linux-arm64, darwin-arm64, \
     windows-amd64; this platform has no published signed release, so libra cannot check or \
     install one here, and no self-upgrade, download, or rebuild step is published for it",
    "read-only next steps: keep this binary, its install directory, and every existing state file \
     exactly as they are; confirm the original install source of this binary before changing \
     anything; then ask a trusted Libra support channel for a separately approved version change \
     or recovery; a same-named tool found on PATH is not a delivered migration capability",
];

/// The rendered unsupported-platform guidance, exactly as it is published to
/// the operator (both hints, in order).
///
/// This is the single access point the publish-contract guards use to read the
/// advertised platform list, so they inspect the *rendered* guidance instead
/// of grepping this file's source representation. The text is unchanged.
pub fn unsupported_platform_guidance() -> &'static [&'static str; 2] {
    UNSUPPORTED_PLATFORM_GUIDANCE
}

/// The published read-only checklist rendered as one sentence (shared with the
/// configuration-schema diagnostic so both surfaces cannot drift apart).
fn read_only_next_steps() -> String {
    crate::utils::client_storage::read_only_next_steps()
}

/// Explicit migration guidance surfaced whenever switching from the `beta`
/// (Redb) channel back to the `stable` (SQLite-only) channel (ADR-CH-04).
pub const BETA_TO_STABLE_MIGRATION_WARNING: &str = "switching from beta (Redb) to stable \
    (SQLite): existing Redb repositories cannot be opened by the SQLite-only stable binary — \
    migrate them via `libra-migrate --to sqlite`";

pub const UPGRADE_EXAMPLES: &str = "\
EXAMPLES:
  libra upgrade                                    Check the configured release channel; ask before installing
                                                   (normal upgrades default to Yes — a bare Enter accepts)
  libra upgrade --check                            Only report whether an update or channel switch is available
  libra upgrade --yes                              Install without the confirmation prompt
  libra upgrade --channel beta                     Switch to the signed beta (Redb) release channel
  libra upgrade --channel stable                   Switch back to the signed stable (SQLite) release channel
  libra upgrade --channel stable --allow-downgrade Explicitly allow a version downgrade when switching channels
  libra --json upgrade --check                     Machine-readable status for scripts (includes channel fields)

When --channel is omitted, libra uses upgrade.channel from settings.json (default: stable).
Both stable and beta run the fully verified pipeline: Ed25519-signed channel-bound manifest,
anti-rollback floors, sha256/size-enforced download, and a locked install transaction with a
self-check probe and automatic rollback. Switching the binary does NOT convert repositories: a
target version may be unable to read repositories written by this one, so check the target's
actual capability before switching. If anything is unresolved or unknown, stop writing
immediately, keep the original binary, its state and any backup unchanged, isolate any older
migration tool, and contact a verified reachable Libra support channel; do not force a re-run
and do not invoke a migration tool that has not been delivered. Machine modes (--json/--machine)
never prompt: combine them with --check or --yes.

When this binary cannot upgrade itself, libra refuses without contacting the network and prints
read-only next steps: keep this binary, its install directory, and every existing state file
exactly as they are; confirm the original install source of this binary before changing
anything; then ask a trusted Libra support channel for a separately approved version change or
recovery.
";

#[derive(Parser, Debug)]
pub struct UpgradeArgs {
    /// Only check whether a newer signed version (or channel switch) exists; never install
    #[clap(long, conflicts_with = "yes")]
    pub check: bool,
    /// Install a newer version (or channel switch) without asking for confirmation
    #[clap(short = 'y', long)]
    pub yes: bool,
    /// Target release channel (`stable` or `beta`); defaults to configured `upgrade.channel` (default: `stable`)
    #[clap(long, value_name = "CHANNEL", value_parser = parse_channel_arg)]
    pub channel: Option<UpgradeChannel>,
    /// Allow installing an older version when explicitly switching channels with `--channel`
    #[clap(long)]
    pub allow_downgrade: bool,
}

fn parse_channel_arg(raw: &str) -> Result<UpgradeChannel, String> {
    UpgradeChannel::parse(raw)
        .ok_or_else(|| format!("invalid release channel '{raw}': expected 'stable' or 'beta'"))
}

fn other_channel(channel: UpgradeChannel) -> UpgradeChannel {
    match channel {
        UpgradeChannel::Stable => UpgradeChannel::Beta,
        UpgradeChannel::Beta => UpgradeChannel::Stable,
    }
}

fn is_beta_to_stable(current: UpgradeChannel, target: UpgradeChannel) -> bool {
    current == UpgradeChannel::Beta && target == UpgradeChannel::Stable
}

/// Format a human-readable channel indicator (`channel: stable` or
/// `channel: stable -> beta`).
pub fn format_channel_label(current: UpgradeChannel, target: UpgradeChannel) -> String {
    if current == target {
        format!("channel: {target}")
    } else {
        format!("channel: {current} -> {target}")
    }
}

/// Fail closed (`LBR-CLI-002`, exit 129) whenever `--allow-downgrade` is used
/// without an explicit cross-channel `--channel <other>`.
pub fn validate_allow_downgrade(
    explicit_channel: Option<UpgradeChannel>,
    allow_downgrade: bool,
    installed_channel: UpgradeChannel,
) -> CliResult<()> {
    if !allow_downgrade {
        return Ok(());
    }
    let Some(target_channel) = explicit_channel else {
        return Err(CliError::command_usage(
            "--allow-downgrade requires an explicit cross-channel --channel <stable|beta>",
        )
        .with_hint(format!(
            "example: `libra upgrade --channel {} --allow-downgrade`",
            other_channel(installed_channel)
        )));
    };
    if target_channel == installed_channel {
        return Err(CliError::command_usage(format!(
            "--allow-downgrade is only permitted when switching to a different channel \
             (already on '{installed_channel}')"
        ))
        .with_hint(format!(
            "pass `--channel {} --allow-downgrade` to switch channels with downgrade enabled",
            other_channel(installed_channel)
        )));
    }
    Ok(())
}

/// Structured interactive confirmation prompt rendered for an available
/// upgrade or channel switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationPrompt {
    pub lines: Vec<String>,
    pub question: String,
    pub default_yes: bool,
}

/// Build the interactive confirmation banner, question, and default answer.
///
/// Cross-channel downgrades prominently warn about the version drop and default
/// to **No** (`[y/N]`), requiring explicit confirmation. Switching from `beta`
/// to `stable` additionally surfaces the `libra-migrate --to sqlite` warning.
pub fn build_confirmation_prompt(
    installed: ReleaseVersion,
    latest: ReleaseVersion,
    current_channel: UpgradeChannel,
    target_channel: UpgradeChannel,
    artifact_size: u64,
) -> ConfirmationPrompt {
    let size_mb = artifact_size as f64 / 1_048_576.0;
    let is_switch = current_channel != target_channel;
    let is_downgrade = latest < installed;
    let channel_label = format_channel_label(current_channel, target_channel);

    let mut lines = vec![
        format!("  installed  v{installed}  (channel: {current_channel})"),
        if is_switch {
            format!(
                "  target     v{latest}  (channel: {target_channel}, {size_mb:.1} MB, signed {target_channel} channel)"
            )
        } else {
            format!(
                "  latest     v{latest}  (channel: {target_channel}, {size_mb:.1} MB, signed {target_channel} channel)"
            )
        },
        format!("  {channel_label}"),
    ];

    if is_downgrade {
        lines.push(String::new());
        lines.push(format!(
            "  WARNING: VERSION DOWNGRADE (v{installed} -> v{latest}) while switching {channel_label}."
        ));
        lines.push(format!(
            "  Installing an older version may be incompatible with repositories opened by v{installed}."
        ));
    }

    if is_beta_to_stable(current_channel, target_channel) {
        lines.push(String::new());
        lines.push(format!("  WARNING: {BETA_TO_STABLE_MIGRATION_WARNING}"));
    }

    let (question, default_yes) = if is_downgrade {
        (
            format!(
                "Confirm version downgrade v{installed} -> v{latest} ({current_channel} -> {target_channel})?"
            ),
            false,
        )
    } else if is_switch {
        (
            format!("Switch from {current_channel} to {target_channel} (v{latest}) now?"),
            true,
        )
    } else {
        (
            format!("Upgrade to v{latest} ({target_channel}) now?"),
            true,
        )
    };

    ConfirmationPrompt {
        lines,
        question,
        default_yes,
    }
}

/// `libra upgrade` — check the signed release channel (`stable` or `beta`) and
/// (after confirmation) replace the running binary with the latest release or
/// switch release channels.
pub async fn execute_safe(args: UpgradeArgs, output: &OutputConfig) -> CliResult<()> {
    let configured_channel = effective_channel_for_upgrade();
    let current_channel = installed_channel_for_current_binary().unwrap_or(configured_channel);
    let target_channel = args.channel.unwrap_or(configured_channel);

    // Fail closed BEFORE any network check or confirmation prompt whenever
    // `--allow-downgrade` is used without an explicit cross-channel `--channel`.
    validate_allow_downgrade(args.channel, args.allow_downgrade, current_channel)?;

    let local_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let outcome = manual_upgrade_check_with_options(local_now, args.channel, args.allow_downgrade)
        .await
        .map_err(|e| manual_error_to_cli("upgrade check failed", e))?;

    let mut stdout = std::io::stdout();
    handle_check_outcome(
        args,
        output,
        current_channel,
        target_channel,
        outcome,
        &mut stdout,
        |w, prompt| {
            for line in &prompt.lines {
                writeln!(w, "{line}").map_err(|error| {
                    CliError::failure(format!("failed to write confirmation prompt: {error}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            }
            writeln!(w).map_err(|error| {
                CliError::failure(format!("failed to write confirmation prompt: {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            confirm(&prompt.question, prompt.default_yes).map_err(|error| {
                CliError::failure(format!("could not read the confirmation answer: {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })
        },
        std::io::stdin().is_terminal(),
        |upgrade| Box::pin(upgrade.install()),
    )
    .await
}

type InstallFuture =
    Pin<Box<dyn Future<Output = Result<ManualInstallReport, ManualUpgradeError>> + Send>>;

#[allow(clippy::too_many_arguments)]
async fn handle_check_outcome<W, C, I>(
    args: UpgradeArgs,
    output: &OutputConfig,
    current_channel: UpgradeChannel,
    target_channel: UpgradeChannel,
    outcome: ManualCheckOutcome,
    writer: &mut W,
    mut confirm_fn: C,
    stdin_is_terminal: bool,
    installer: I,
) -> CliResult<()>
where
    W: Write,
    C: FnMut(&mut W, &ConfirmationPrompt) -> CliResult<bool>,
    I: FnOnce(ManualUpgrade) -> InstallFuture,
{
    let channel_label = format_channel_label(current_channel, target_channel);
    match outcome {
        ManualCheckOutcome::NotOfficialInstall => {
            if args.check {
                report_status_to(
                    writer,
                    output,
                    "not_official_install",
                    None,
                    None,
                    current_channel,
                    target_channel,
                    &format!(
                        "this libra binary is not an official signed install ({channel_label}), \
                         so it cannot report or install signed releases for itself; nothing was \
                         requested and nothing was changed — {}",
                        read_only_next_steps()
                    ),
                )?;
                return Ok(());
            }
            let mut error = CliError::failure(
                "this libra binary is not an official signed install, so it cannot upgrade itself",
            )
            .with_stable_code(StableErrorCode::Unsupported);
            for hint in NOT_OFFICIAL_INSTALL_GUIDANCE {
                error = error.with_hint(*hint);
            }
            Err(error)
        }
        ManualCheckOutcome::UnsupportedPlatform => {
            if args.check {
                report_status_to(
                    writer,
                    output,
                    "unsupported_platform",
                    None,
                    None,
                    current_channel,
                    target_channel,
                    &format!(
                        "this platform is outside the signed release matrix ({channel_label}); \
                         no signed release is published for it, so libra offers no upgrade path \
                         here; nothing was requested and nothing was changed — {}",
                        read_only_next_steps()
                    ),
                )?;
                return Ok(());
            }
            let mut error = CliError::failure(
                "this platform is outside the signed release matrix, so there is nothing to \
                 install",
            )
            .with_stable_code(StableErrorCode::Unsupported);
            for hint in UNSUPPORTED_PLATFORM_GUIDANCE {
                error = error.with_hint(*hint);
            }
            Err(error)
        }
        ManualCheckOutcome::UpToDate { installed, latest } => {
            report_status_to(
                writer,
                output,
                "up_to_date",
                Some(installed.to_string()),
                Some(latest.to_string()),
                current_channel,
                target_channel,
                &format!(
                    "libra v{installed} is up to date ({channel_label}, latest signed release: v{latest})"
                ),
            )?;
            Ok(())
        }
        ManualCheckOutcome::Paused { installed } => {
            report_status_to(
                writer,
                output,
                "paused",
                Some(installed.to_string()),
                None,
                current_channel,
                target_channel,
                &format!(
                    "the publisher has PAUSED releases ({channel_label}, emergency stop) — no \
                     upgrade is offered right now; staying on the current version"
                ),
            )?;
            Ok(())
        }
        ManualCheckOutcome::RevokedLatest { installed, revoked } => {
            report_status_to(
                writer,
                output,
                "latest_revoked",
                Some(installed.to_string()),
                Some(revoked.to_string()),
                current_channel,
                target_channel,
                &format!(
                    "the latest published version v{revoked} ({channel_label}) is REVOKED by the \
                     publisher — staying on v{installed} until a fixed release ships"
                ),
            )?;
            Ok(())
        }
        ManualCheckOutcome::Available(upgrade) => {
            run_available(
                args,
                output,
                *upgrade,
                writer,
                &mut confirm_fn,
                stdin_is_terminal,
                installer,
            )
            .await
        }
    }
}

async fn run_available<W, C, I>(
    args: UpgradeArgs,
    output: &OutputConfig,
    upgrade: ManualUpgrade,
    writer: &mut W,
    confirm_fn: &mut C,
    stdin_is_terminal: bool,
    installer: I,
) -> CliResult<()>
where
    W: Write,
    C: FnMut(&mut W, &ConfirmationPrompt) -> CliResult<bool>,
    I: FnOnce(ManualUpgrade) -> InstallFuture,
{
    let installed = upgrade.installed();
    let latest = upgrade.latest();
    let current_channel = upgrade.installed_channel();
    let target_channel = upgrade.target_channel();
    let is_switch = upgrade.is_channel_switch();
    let is_downgrade = upgrade.is_downgrade();
    let size_mb = upgrade.artifact_size() as f64 / 1_048_576.0;
    let channel_label = format_channel_label(current_channel, target_channel);

    // Defense in depth: re-validate `--allow-downgrade` against the
    // authoritative marker channel before confirming or installing.
    validate_allow_downgrade(args.channel, args.allow_downgrade, current_channel)?;

    if args.check {
        // The accepted manifest's floors are already durable (the check
        // persisted them before returning Available).
        let human = if is_switch && is_downgrade {
            format!(
                "a channel switch with version downgrade is available: v{installed} -> v{latest} \
                 ({channel_label}, {size_mb:.1} MB, signed) — run \
                 `libra upgrade --channel {target_channel} --allow-downgrade` to install"
            )
        } else if is_switch {
            format!(
                "a channel switch is available: v{installed} -> v{latest} ({channel_label}, \
                 {size_mb:.1} MB, signed) — run `libra upgrade --channel {target_channel}` to install"
            )
        } else if args.channel.is_some() {
            format!(
                "a newer version is available: v{installed} -> v{latest} ({channel_label}, \
                 {size_mb:.1} MB, signed) — run `libra upgrade --channel {target_channel}` to install"
            )
        } else {
            format!(
                "a newer version is available: v{installed} -> v{latest} ({channel_label}, \
                 {size_mb:.1} MB, signed) — run `libra upgrade` to install"
            )
        };
        report_status_to(
            writer,
            output,
            "available",
            Some(installed.to_string()),
            Some(latest.to_string()),
            current_channel,
            target_channel,
            &human,
        )?;
        return Ok(());
    }

    let proceed = if args.yes {
        true
    } else if output.is_json() || output.quiet {
        // Machine/quiet modes never prompt: stdout must stay a clean
        // machine document and quiet must stay quiet.
        return Err(CliError::failure(format!(
            "target version v{latest} ({channel_label}) is available, but machine/quiet output \
             modes never prompt for confirmation"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint("re-run with --yes to install non-interactively")
        .with_hint("or use --check to only report availability"));
    } else if stdin_is_terminal {
        let prompt = build_confirmation_prompt(
            installed,
            latest,
            current_channel,
            target_channel,
            upgrade.artifact_size(),
        );
        confirm_fn(writer, &prompt)?
    } else {
        return Err(CliError::failure(format!(
            "target version v{latest} ({channel_label}) is available, but stdin is not a terminal \
             so libra cannot ask for confirmation"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint("re-run with --yes to install non-interactively")
        .with_hint("or use --check to only report availability"));
    };

    if !proceed {
        report_status_to(
            writer,
            output,
            "declined",
            Some(installed.to_string()),
            Some(latest.to_string()),
            current_channel,
            target_channel,
            &format!(
                "upgrade cancelled ({channel_label}) — staying on v{installed} ({current_channel})"
            ),
        )?;
        return Ok(());
    }

    if !output.is_json() && !output.quiet {
        let _ = writeln!(
            writer,
            "  downloading v{latest} ({channel_label}, {size_mb:.1} MB, sha256-verified) ..."
        );
    }
    let report = installer(upgrade)
        .await
        .map_err(|e| manual_error_to_cli("upgrade failed", e))?;
    match report {
        ManualInstallReport::Installed(version) => {
            let human = if is_switch && is_downgrade {
                format!(
                    "downgraded and switched to v{version} ({channel_label}) — the new version \
                     takes effect on your next command"
                )
            } else if is_switch {
                format!(
                    "switched to v{version} ({channel_label}) — the new version takes effect on \
                     your next command"
                )
            } else {
                format!(
                    "upgraded to v{version} ({channel_label}) — the new version takes effect on \
                     your next command"
                )
            };
            report_status_to(
                writer,
                output,
                "installed",
                Some(installed.to_string()),
                Some(version.to_string()),
                current_channel,
                target_channel,
                &human,
            )?;
            Ok(())
        }
        ManualInstallReport::ControlChanged { detail } => {
            // The publisher's decision changed while the prompt was open;
            // refusing the stale plan is CORRECT — but an install was
            // REQUESTED and did not happen, so the exit is non-zero (a CI
            // `upgrade --yes` must not sail on as if it upgraded).
            Err(CliError::failure(format!(
                "nothing was installed — the publisher's control decision changed while \
                 confirming: {detail}"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint("run `libra upgrade` again to see the current state"))
        }
        ManualInstallReport::RolledBack => Err(CliError::failure(
            "the previous binary was RESTORED — the downloaded version failed its \
                 post-install self-check, a newer publisher control decision superseded it at \
                 the last moment, or the policy fence could not obtain its lock in time; \
                 nothing changed",
        )
        .with_stable_code(StableErrorCode::RepoStateInvalid)
        .with_hint(
            "try again later; if this repeats, report it at github.com/libra-tools/libra/issues",
        )),
        ManualInstallReport::NotApplied => Err(CliError::failure(
            "the upgrade was not applied: another libra process is upgrading concurrently, \
                 or the candidate failed its pre-install check",
        )
        .with_stable_code(StableErrorCode::RepoStateInvalid)
        .with_hint("re-run `libra upgrade` in a moment")),
    }
}

fn status_json_value(
    status: &str,
    installed: Option<String>,
    latest: Option<String>,
    current_channel: UpgradeChannel,
    target_channel: UpgradeChannel,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("status".to_string(), serde_json::json!(status));
    obj.insert("installed".to_string(), serde_json::json!(installed));
    obj.insert("latest".to_string(), serde_json::json!(latest));
    obj.insert(
        "channel".to_string(),
        serde_json::json!(target_channel.as_str()),
    );
    obj.insert(
        "current_channel".to_string(),
        serde_json::json!(current_channel.as_str()),
    );
    obj.insert(
        "target_channel".to_string(),
        serde_json::json!(target_channel.as_str()),
    );
    if is_beta_to_stable(current_channel, target_channel)
        && matches!(status, "available" | "installed")
    {
        obj.insert(
            "migration_warning".to_string(),
            serde_json::json!(BETA_TO_STABLE_MIGRATION_WARNING),
        );
    }
    serde_json::Value::Object(obj)
}

/// Emit one status line (human) or one JSON document (machine mode) to `writer`.
#[allow(clippy::too_many_arguments)]
fn report_status_to<W: Write>(
    writer: &mut W,
    output: &OutputConfig,
    status: &str,
    installed: Option<String>,
    latest: Option<String>,
    current_channel: UpgradeChannel,
    target_channel: UpgradeChannel,
    human: &str,
) -> CliResult<()> {
    if output.is_json() {
        let payload = status_json_value(status, installed, latest, current_channel, target_channel);
        let bytes = crate::utils::output::json_command_envelope_bytes("upgrade", &payload, output)?;
        writer.write_all(&bytes).map_err(|error| {
            CliError::failure(format!("failed to write JSON output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        return Ok(());
    }
    if !output.quiet {
        let res = match status {
            "up_to_date" | "installed" => writeln!(writer, "✓ {human}"),
            "paused" | "latest_revoked" | "control_changed" => writeln!(writer, "! {human}"),
            _ => writeln!(writer, "{human}"),
        };
        res.map_err(|error| {
            CliError::failure(format!("failed to write upgrade output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        if is_beta_to_stable(current_channel, target_channel)
            && matches!(status, "available" | "installed")
        {
            writeln!(writer, "! {BETA_TO_STABLE_MIGRATION_WARNING}").map_err(|error| {
                CliError::failure(format!("failed to write migration warning: {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
    }
    Ok(())
}

/// `y`/`yes` (any case) accepts, `n`/`no` (any case) declines; an empty
/// answer (a bare Enter) takes `default`, and anything else declines so a
/// typo never installs an upgrade.
fn parse_confirmation(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => true,
        "n" | "no" => false,
        "" => default,
        _ => false,
    }
}

/// The prompt goes to STDERR so a piped stdout never receives it.
/// Normal upgrades default to YES (`[Y/n]`); cross-channel downgrades default
/// to NO (`[y/N]`) so a bare Enter or EOF declines safely.
fn confirm(question: &str, default: bool) -> std::io::Result<bool> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    eprint!("{question} {hint} ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line)?;
    if read == 0 {
        eprintln!();
        return Ok(default);
    }
    Ok(parse_confirmation(&line, default))
}

/// Map a manual-flow error onto the closest stable code: network transport
/// issues are NET-001, protocol/verification violations NET-002, persisted
/// anti-rollback rejections and upgrade-state problems REPO-003 (the
/// upgrade subsystem's established state code), floor-write failures the IO
/// write code.
pub fn manual_error_to_cli(prefix: &str, error: ManualUpgradeError) -> CliError {
    use crate::internal::upgrade::http::UpgradeHttpError;
    let code = match &error {
        // Transport-level trouble (unreachable, TLS, HTTP status, stall).
        ManualUpgradeError::Fetch(
            UpgradeHttpError::Request { .. }
            | UpgradeHttpError::ClientBuild(_)
            | UpgradeHttpError::Status { .. }
            | UpgradeHttpError::Sink(_),
        )
        | ManualUpgradeError::Timeout(_) => StableErrorCode::NetworkUnavailable,
        // The peer violated the channel's contract (redirects, wrong URL,
        // size bounds, digest mismatch, non-https) — protocol, not weather.
        ManualUpgradeError::Fetch(_) => StableErrorCode::NetworkProtocol,
        // A missing/out-of-lifetime HTTPS Date is the PEER violating the
        // channel contract, not local state damage.
        ManualUpgradeError::Verify(FlowError::State(
            crate::internal::upgrade::state::StateRejection::MissingHttpsDate
            | crate::internal::upgrade::state::StateRejection::HttpsDateOutsideLifetime { .. },
        )) => StableErrorCode::NetworkProtocol,
        ManualUpgradeError::Verify(FlowError::State(_)) => StableErrorCode::RepoStateInvalid,
        ManualUpgradeError::Verify(_) => StableErrorCode::NetworkProtocol,
        ManualUpgradeError::CrossChannelDowngradeBlocked { .. } => {
            StableErrorCode::ConflictOperationBlocked
        }
        ManualUpgradeError::State(_) | ManualUpgradeError::Txn(_) => {
            StableErrorCode::RepoStateInvalid
        }
        ManualUpgradeError::FloorPersist(_) | ManualUpgradeError::SettingsPersist { .. } => {
            StableErrorCode::IoWriteFailed
        }
    };
    let mut cli = CliError::failure(format!("{prefix}: {error}")).with_stable_code(code);
    cli = match &error {
        ManualUpgradeError::Fetch(_) | ManualUpgradeError::Timeout(_) => {
            cli.with_hint("check the network connection and retry")
        }
        ManualUpgradeError::CrossChannelDowngradeBlocked { target_channel, .. } => {
            cli.with_hint(format!(
                "re-run with `libra upgrade --channel {target_channel} --allow-downgrade` to \
                 explicitly allow a version downgrade while switching channels"
            ))
        }
        ManualUpgradeError::Txn(_) => cli.with_hint(
            "the next libra command runs automatic recovery for any interrupted transaction",
        ),
        ManualUpgradeError::FloorPersist(_) => cli.with_hint(
            "the install directory next to the libra binary must be writable by this user",
        ),
        ManualUpgradeError::SettingsPersist { channel, .. } => cli.with_hint(format!(
            "the channel '{channel}' was not recorded; this message changes nothing: keep the \
             installed binary and the current upgrade settings file exactly as they are, confirm \
             the original install and settings source, then ask a trusted Libra support channel \
             for a separately approved recovery"
        )),
        _ => cli,
    };
    cli
}

/// Test-only CLI flow harness (`--features test-upgrade`): drives the exact
/// `command::upgrade` outcome/prompt/output handler with an injectable
/// confirmation callback and installer, capturing stdout bytes.
#[cfg(feature = "test-upgrade")]
pub mod cli_test_hooks {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    pub async fn run_upgrade_outcome<C, I>(
        args: UpgradeArgs,
        output: &OutputConfig,
        current_channel: UpgradeChannel,
        target_channel: UpgradeChannel,
        outcome: ManualCheckOutcome,
        stdin_is_terminal: bool,
        mut confirm_fn: C,
        installer: I,
    ) -> CliResult<String>
    where
        C: FnMut(&ConfirmationPrompt) -> CliResult<bool>,
        I: FnOnce(ManualUpgrade) -> InstallFuture,
    {
        validate_allow_downgrade(args.channel, args.allow_downgrade, current_channel)?;
        let mut buf = Vec::new();
        handle_check_outcome(
            args,
            output,
            current_channel,
            target_channel,
            outcome,
            &mut buf,
            |w, prompt| {
                for line in &prompt.lines {
                    let _ = writeln!(w, "{line}");
                }
                let _ = writeln!(w);
                confirm_fn(prompt)
            },
            stdin_is_terminal,
            installer,
        )
        .await?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

#[cfg(test)]
mod upgrade_cli_tests {
    use super::*;

    #[test]
    fn confirmation_accepts_yes_forms_and_a_bare_enter_takes_the_default() {
        for yes in ["y", "Y", "yes", "YES", " y \n"] {
            assert!(parse_confirmation(yes, true), "{yes:?} must accept");
            assert!(parse_confirmation(yes, false), "{yes:?} must accept");
        }
        // A bare Enter follows the prompt's default: Yes for normal upgrades,
        // No for cross-channel downgrades.
        for empty in ["", " \n", "\t\n"] {
            assert!(
                parse_confirmation(empty, true),
                "{empty:?} must take the default"
            );
            assert!(
                !parse_confirmation(empty, false),
                "{empty:?} must take the default"
            );
        }
        for no in [
            "n", "N", "no", "NO", " n \n", "nope", "yy", "es", "yes!", "yess",
        ] {
            assert!(!parse_confirmation(no, true), "{no:?} must decline");
            assert!(!parse_confirmation(no, false), "{no:?} must decline");
        }
    }

    #[test]
    fn check_and_yes_are_mutually_exclusive() {
        use clap::Parser as _;
        assert!(UpgradeArgs::try_parse_from(["upgrade", "--check", "--yes"]).is_err());
        assert!(UpgradeArgs::try_parse_from(["upgrade", "--check"]).is_ok());
        assert!(UpgradeArgs::try_parse_from(["upgrade", "-y"]).is_ok());
    }

    #[test]
    fn channel_flag_parses_case_insensitively_and_rejects_unknown_or_padded() {
        use clap::Parser as _;
        let default = UpgradeArgs::try_parse_from(["upgrade"]).unwrap();
        assert_eq!(default.channel, None);
        assert!(!default.allow_downgrade);

        for (raw, expected) in [
            ("stable", UpgradeChannel::Stable),
            ("STABLE", UpgradeChannel::Stable),
            ("Stable", UpgradeChannel::Stable),
            ("beta", UpgradeChannel::Beta),
            ("BETA", UpgradeChannel::Beta),
            ("Beta", UpgradeChannel::Beta),
        ] {
            let parsed = UpgradeArgs::try_parse_from(["upgrade", "--channel", raw]).unwrap();
            assert_eq!(parsed.channel, Some(expected));
        }

        for bad in ["", " stable", "beta ", "nightly", "canary", "alpha"] {
            assert!(
                UpgradeArgs::try_parse_from(["upgrade", "--channel", bad]).is_err(),
                "{bad:?} must be rejected"
            );
        }

        let with_downgrade =
            UpgradeArgs::try_parse_from(["upgrade", "--channel", "beta", "--allow-downgrade"])
                .unwrap();
        assert_eq!(with_downgrade.channel, Some(UpgradeChannel::Beta));
        assert!(with_downgrade.allow_downgrade);
    }

    #[test]
    fn allow_downgrade_requires_explicit_cross_channel() {
        // Without --channel -> LBR-CLI-002 / exit 129.
        let missing = validate_allow_downgrade(None, true, UpgradeChannel::Stable).unwrap_err();
        assert_eq!(missing.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(missing.exit_code(), 129);

        // Same channel -> LBR-CLI-002 / exit 129.
        let same_stable =
            validate_allow_downgrade(Some(UpgradeChannel::Stable), true, UpgradeChannel::Stable)
                .unwrap_err();
        assert_eq!(
            same_stable.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
        assert_eq!(same_stable.exit_code(), 129);

        let same_beta =
            validate_allow_downgrade(Some(UpgradeChannel::Beta), true, UpgradeChannel::Beta)
                .unwrap_err();
        assert_eq!(
            same_beta.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
        assert_eq!(same_beta.exit_code(), 129);

        // Cross-channel -> allowed.
        assert!(
            validate_allow_downgrade(Some(UpgradeChannel::Beta), true, UpgradeChannel::Stable)
                .is_ok()
        );
        assert!(
            validate_allow_downgrade(Some(UpgradeChannel::Stable), true, UpgradeChannel::Beta)
                .is_ok()
        );
        // Without --allow-downgrade -> always allowed.
        assert!(validate_allow_downgrade(None, false, UpgradeChannel::Stable).is_ok());
        assert!(
            validate_allow_downgrade(Some(UpgradeChannel::Stable), false, UpgradeChannel::Stable)
                .is_ok()
        );
    }

    #[test]
    fn confirmation_prompt_warns_on_downgrade_and_beta_to_stable() {
        let downgrade = build_confirmation_prompt(
            ReleaseVersion(2, 0, 0),
            ReleaseVersion(1, 9, 0),
            UpgradeChannel::Stable,
            UpgradeChannel::Beta,
            10_485_760,
        );
        assert!(
            !downgrade.default_yes,
            "downgrade confirmation must default to No"
        );
        let body = downgrade.lines.join("\n");
        assert!(body.contains("VERSION DOWNGRADE"), "{body}");
        assert!(body.contains("v2.0.0 -> v1.9.0"), "{body}");
        assert!(body.contains("channel: stable -> beta"), "{body}");
        assert!(!body.contains("libra-migrate --to sqlite"), "{body}");

        let beta_to_stable = build_confirmation_prompt(
            ReleaseVersion(2, 0, 0),
            ReleaseVersion(2, 0, 0),
            UpgradeChannel::Beta,
            UpgradeChannel::Stable,
            10_485_760,
        );
        assert!(beta_to_stable.default_yes);
        let b2s_body = beta_to_stable.lines.join("\n");
        assert!(b2s_body.contains("channel: beta -> stable"), "{b2s_body}");
        assert!(b2s_body.contains("libra-migrate --to sqlite"), "{b2s_body}");
    }

    #[test]
    fn error_mapping_distinguishes_state_rejections_from_protocol() {
        // Anti-rollback/state rejections are LBR-REPO-003, not a network code.
        let state_rejection = ManualUpgradeError::State("corrupt".into());
        assert_eq!(
            manual_error_to_cli("x", state_rejection).stable_code(),
            StableErrorCode::RepoStateInvalid
        );
        let floors = ManualUpgradeError::FloorPersist("read-only".into());
        assert_eq!(
            manual_error_to_cli("x", floors).stable_code(),
            StableErrorCode::IoWriteFailed
        );
        let timeout = ManualUpgradeError::Timeout("manifest fetch");
        assert_eq!(
            manual_error_to_cli("x", timeout).stable_code(),
            StableErrorCode::NetworkUnavailable
        );
        let downgrade_blocked = ManualUpgradeError::CrossChannelDowngradeBlocked {
            installed: ReleaseVersion(2, 0, 0),
            manifest: ReleaseVersion(1, 9, 0),
            installed_channel: UpgradeChannel::Stable,
            target_channel: UpgradeChannel::Beta,
        };
        assert_eq!(
            manual_error_to_cli("x", downgrade_blocked).stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        // Digest mismatches are the peer violating the contract (NET-002),
        // not transport weather (NET-001).
        let digest = ManualUpgradeError::Fetch(
            crate::internal::upgrade::http::UpgradeHttpError::DigestMismatch {
                expected: "a".repeat(64),
                actual: "b".repeat(64),
            },
        );
        assert_eq!(
            manual_error_to_cli("x", digest).stable_code(),
            StableErrorCode::NetworkProtocol
        );
    }
}
