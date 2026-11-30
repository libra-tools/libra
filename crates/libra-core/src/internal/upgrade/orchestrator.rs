//! Auto-upgrade orchestration and startup hooks (plan-20260714 §A.7/§A.8/
//! §A.10).
//!
//! This module composes the verified pieces into the two things the CLI
//! calls at startup:
//!
//! - [`startup_recovery_gate`] — runs BEFORE repo preflight/dispatch and,
//!   if a crashed install transaction is present, drives it to a terminal
//!   state (§A.7). A fatal, unclassifiable transaction stops the process
//!   before any user command runs; a clean recovery or the (overwhelmingly
//!   common) no-transaction case returns quietly.
//! - [`run_auto_upgrade_check`] — the `upgrade.mode=auto` check that fetches
//!   the signed manifest, decides, downloads a candidate and probes +
//!   installs it under the §A.5 lock. Every failure is isolated so it can
//!   never break the user's actual command (§A.8).
//!
//! Both short-circuit to a no-op before any network or filesystem work when
//! the compiled trust table is empty. A build carrying the ceremony public
//! key still fails closed until a valid signed manifest is available.

use std::{path::PathBuf, time::Duration};

use super::{
    flow::{DecisionContext, UpgradeDecision, decide_from_envelope},
    http::{download_artifact_to, fetch_manifest, upgrade_http_client},
    lock::InstallDir,
    manifest::{ReleaseVersion, manifest_url_for},
    marker::{TARGET_BINARY_NAME, official_marker_for_target},
    platform::{Platform, PlatformSupport},
    probe,
    settings::{
        UpgradeChannel, UpgradeMode, effective_channel_for_upgrade, effective_mode_for_upgrade,
        write_channel,
    },
    state::{
        UpgradeState, backoff_defers, cooldown_permits_skip, merge_acceptance_floors, read_state,
        record_acceptance_floors, register_failure_backoff, write_state,
    },
    trusted_keys::active_trust_table,
    txn::{self, CANDIDATE_NAME, OldTarget, TxnError, TxnOutcome},
};
use crate::utils::error::{CliError, CliResult};

/// Total Phase-A soft budget: 5 s manifest + 10 s download (§A.7).
pub const UPGRADE_BUDGET: Duration = Duration::from_secs(15);
/// Per-probe hard timeout for the recovery/post-install self-check.
pub const RECOVERY_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Hidden front-of-argv token for the detached auto-upgrade worker: the CLI
/// spawns `libra __upgrade-background` as a null-stdio background child that
/// runs the verified auto-upgrade check + install off the user command's
/// critical path. Recognized before clap, like `__upgrade-probe`.
pub const BACKGROUND_UPGRADE_TOKEN: &str = "__upgrade-background";

/// What the auto-upgrade check did this invocation (for the CLI to surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoUpgradeReport {
    /// Nothing applicable / not the right moment / inert.
    Skipped,
    /// A newer version was installed.
    Installed(ReleaseVersion),
    /// An install was attempted but rolled back to the previous target.
    RolledBack,
}

/// Resolved install context: the validated directory and the running
/// platform. `None` whenever this binary is not an upgrade-manageable
/// official-style install (unresolvable path, failed §A.5 validation, or a
/// platform outside the release matrix) — always a non-fatal skip.
struct InstallContext {
    dir: InstallDir,
    dir_path: PathBuf,
    platform: Platform,
}

fn resolve_install_context() -> Option<InstallContext> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    // The normal installed target is named `libra` (`libra.exe` on Windows,
    // so an official Windows install classifies as its platform's
    // unsupported-upgrade state rather than as "not official"); anything
    // else (a dev binary, a renamed copy) is not upgrade-manageable.
    let name = exe.file_name()?.to_str()?;
    let name_matches =
        name == TARGET_BINARY_NAME || (cfg!(windows) && name.eq_ignore_ascii_case("libra.exe"));
    if !name_matches {
        return None;
    }
    let dir_path = exe.parent()?.to_path_buf();
    let dir = InstallDir::open_validated(&dir_path).ok()?;
    let platform = Platform::current()?;
    Some(InstallContext {
        dir,
        dir_path,
        platform,
    })
}

/// Synchronous, bounded post-install self-check used during recovery (the
/// recovery path is not inside an obvious async context, so it spawns the
/// target with `std::process` and enforces its own timeout + group kill).
fn sync_post_install_probe(
    dir: &InstallDir,
    expected_version: &str,
    timeout: Duration,
) -> Result<bool, TxnError> {
    let target = dir.path().join(TARGET_BINARY_NAME);
    probe::run_sync_probe(&target, "post-install", expected_version, timeout)
        .map(|o| o.is_healthy())
        .map_err(|e| TxnError::Serde(format!("recovery probe failed to spawn: {e}")))
}

/// Startup recovery gate (§A.7/§A.10). Must run before repo preflight and
/// user-command dispatch. Agent hook entries (`libra hooks <provider>
/// <event>`) are exempt (issue #502): the recovery lock lives in the install
/// directory, which may be read-only in hook host sandboxes, and a callback
/// must not warn about or wait on unrelated self-update work.
///
/// - No install context / no transaction ⇒ `Ok(())` (the common case).
/// - A clean recovery (commit / rollback / abort) ⇒ `Ok(())`, with an
///   advisory note on rollback.
/// - A fatal, unclassifiable transaction or corrupt anti-rollback state ⇒
///   `Err`, so the process exits before running the user's command.
pub async fn startup_recovery_gate() -> CliResult<()> {
    // Inert until keys exist: with no trust table there can be no official
    // signed install, hence no upgrade transaction to recover.
    if active_trust_table().is_empty() {
        return Ok(());
    }
    let Some(ctx) = resolve_install_context() else {
        return Ok(());
    };
    let version = env!("CARGO_PKG_VERSION").to_string();
    let outcome = tokio::task::spawn_blocking(move || {
        // Recovery serializes with every state/transaction writer. Keep the
        // lock until the recovery path's final fsync.
        let _lock = ctx.dir.lock_blocking()?;
        // A corrupt state file is fatal for the upgrade subsystem (§A.7):
        // refuse to proceed rather than silently discard rollback history.
        read_state(&ctx.dir).map_err(|e| TxnError::State(e.to_string()))?;
        let probe =
            move |dir: &InstallDir| sync_post_install_probe(dir, &version, RECOVERY_PROBE_TIMEOUT);
        txn::recover(&ctx.dir, &probe)
    })
    .await
    .map_err(|e| CliError::fatal(format!("upgrade recovery task failed: {e}")))?;

    match outcome {
        Ok(TxnOutcome::RolledBack) => {
            let warning = if cfg!(target_os = "linux") {
                "a previous auto-upgrade failed its self-check and was rolled back to the prior version; install libfontconfig1, libxkbcommon0 and libxkbcommon-x11-0, then retry"
            } else {
                "a previous auto-upgrade failed its self-check and was rolled back to the prior version"
            };
            crate::utils::error::emit_advisory_warning(warning);
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(TxnError::FatalRecovery { detail, .. }) => Err(CliError::fatal(format!(
            "auto-upgrade is in an unrecoverable state and must be repaired manually: {detail}"
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::RepoStateInvalid)),
        Err(TxnError::State(detail)) => Err(CliError::fatal(format!(
            "auto-upgrade anti-rollback state is invalid and must be repaired manually: {detail}"
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::RepoStateInvalid)),
        Err(other) => {
            // Non-fatal recovery hiccup: never block the user's command.
            crate::utils::error::emit_advisory_warning(format!(
                "auto-upgrade recovery could not complete this time: {other}"
            ));
            Ok(())
        }
    }
}

/// Pure throttle gate (§A.6 缓存/节流): should this invocation actually go
/// online to check, given the mode, whether keys exist, and the persisted
/// cooldown/backoff. Split out so it is unit-testable.
pub fn should_check_now(
    mode: UpgradeMode,
    trust_is_empty: bool,
    state: &UpgradeState,
    local_now: i64,
) -> bool {
    if mode != UpgradeMode::Auto || trust_is_empty {
        return false;
    }
    if backoff_defers(state, local_now) {
        return false;
    }
    !cooldown_permits_skip(state, local_now)
}

/// Cheap, network-free preflight shared by the foreground spawn decision and
/// the detached worker: is an auto-upgrade check actually due right now?
/// The gates run in the exact §A.8 order — a non-empty trust table,
/// `upgrade.mode=auto`, an official upgrade-manageable install on a supported
/// platform, a readable state file, and a success-cooldown/failure-backoff
/// throttle that permits an online attempt. Touches NO network; every
/// short-circuit returns `None` (→ silent skip).
fn preflight_auto_check(
    trust: &'static [super::trusted_keys::TrustedKey],
    local_now: i64,
) -> Option<(InstallContext, UpgradeState)> {
    if trust.is_empty() {
        return None;
    }
    if effective_mode_for_upgrade() != UpgradeMode::Auto {
        return None;
    }
    let ctx = resolve_install_context()?;
    if ctx.platform.support() != PlatformSupport::Supported {
        return None;
    }
    // An install we did not sign is not eligible for auto-upgrade (§A.2).
    official_marker_for_target(&ctx.dir, ctx.platform.as_str())
        .ok()
        .flatten()?;
    let state = read_state(&ctx.dir).ok()?;
    if !should_check_now(UpgradeMode::Auto, false, &state, local_now) {
        return None;
    }
    Some((ctx, state))
}

/// Whether to spawn the detached auto-upgrade worker on this command: the
/// network-free preflight only. This is the single thing the auto hook does
/// on the command's critical path, so it must never go online; the worker
/// re-runs the identical gate inside [`run_auto_upgrade_check`] before any
/// network I/O.
pub fn auto_upgrade_check_due() -> bool {
    preflight_auto_check(active_trust_table(), unix_now()).is_some()
}

/// Spawn the detached auto-upgrade worker (`libra __upgrade-background`) as a
/// background child with null stdio, off the command's critical path. The
/// worker runs the full verified check + install and is bounded by its own
/// 15 s budget plus the pinned connect/read deadlines; an offline or
/// unreachable host, or access that exceeds the budget, is silently skipped
/// (with a persisted failure backoff), and the installed binary — when any —
/// takes effect on the next command. Best-effort and silent: a spawn failure
/// is ignored, and the worker's stdio is `/dev/null` so it can never
/// interleave with — or corrupt — the user's (possibly `--json`) output.
pub fn spawn_background_upgrade() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command
        .arg(BACKGROUND_UPGRADE_TOKEN)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Detach into a new session so a Ctrl-C / SIGHUP aimed at the parent
        // shell never aborts an in-flight verified upgrade. SAFETY: setsid(2)
        // in the child before exec is async-signal-safe and observes no
        // parent state; an EPERM (already a session leader) is non-fatal.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    // Fire-and-forget: never wait, never reap here — the worker is a detached
    // process with its own bounded lifetime.
    let _ = command.spawn();
}

/// Detached-worker entry point (`libra __upgrade-background`): run the full
/// verified auto-upgrade check + install once and exit. Always silent (the
/// spawner nulls stdio, and [`AUTO_ADVISORY_SUPPRESSED`] additionally silences
/// the auto path's floor-persist advisory), and it never reads repository
/// state, runs preflight, or mutates the caller's output.
pub async fn run_background_upgrade_worker() -> CliResult<()> {
    AUTO_ADVISORY_SUPPRESSED.store(true, std::sync::atomic::Ordering::Relaxed);
    let _report = run_auto_upgrade_check(unix_now()).await;
    Ok(())
}

/// Run the `upgrade.mode=auto` check (§A.8). Never returns an error: every
/// failure degrades to [`AutoUpgradeReport::Skipped`] so the user's command
/// is unaffected.
pub async fn run_auto_upgrade_check(local_now: i64) -> AutoUpgradeReport {
    let trust = active_trust_table();
    // Cheap, network-free preflight — the same gates the detached-worker spawn
    // decision runs. Every short-circuit degrades to Skipped (silent).
    let Some((ctx, state)) = preflight_auto_check(trust, local_now) else {
        return AutoUpgradeReport::Skipped;
    };
    let channel = effective_channel_for_upgrade();

    // Phase A: fetch + decide + download, under the budget. Candidate staging
    // and probing happen under the lock in Phase B so concurrent checks
    // cannot exchange candidates or regress the accepted state. The witness
    // records the accepted new_state the moment verification succeeds, so a
    // later download failure or budget timeout cannot lose the floors the
    // manifest already proved.
    let acceptance_witness = std::sync::Arc::new(std::sync::Mutex::new(None::<UpgradeState>));
    match tokio::time::timeout(
        UPGRADE_BUDGET,
        phase_a(&ctx, &state, trust, channel, local_now, &acceptance_witness),
    )
    .await
    {
        Ok(Ok(Some(plan))) => phase_b(&ctx, plan).await,
        Ok(Ok(None)) => AutoUpgradeReport::Skipped,
        Ok(Err(())) | Err(_) => {
            // Any failure or timeout: compare-and-write a backoff under the
            // upgrade lock. A concurrent accepted manifest must win rather
            // than being overwritten by this stale failure path; an accepted
            // manifest from THIS attempt still advances the floors.
            let accepted = acceptance_witness
                .lock()
                .map(|mut witness| witness.take())
                .unwrap_or(None);
            persist_failure_backoff(&ctx, state, accepted, local_now).await;
            AutoUpgradeReport::Skipped
        }
    }
}

/// The install plan plus a verified in-memory candidate. It is staged only
/// after Phase B obtains the upgrade lock.
struct StagedInstall {
    version: ReleaseVersion,
    marker: super::marker::InstallMarker,
    new_state: UpgradeState,
    expected_state: UpgradeState,
    candidate: Vec<u8>,
    local_now: i64,
}

/// Build the pure decision context for background auto-upgrade (ADR-CH-04):
/// strictly tracks the single configured `channel` with `allow_downgrade = false`
/// and `installed_channel = channel` so background checks require
/// `manifest.version > installed_version` and never silently switch or downgrade.
#[allow(clippy::too_many_arguments)]
fn auto_decision_context<'a>(
    state: &'a UpgradeState,
    https_date: Option<i64>,
    local_now: i64,
    trust: &'a [super::trusted_keys::TrustedKey],
    platform: Platform,
    installed_version: ReleaseVersion,
    installed_at_rfc3339: &'a str,
    channel: UpgradeChannel,
) -> DecisionContext<'a> {
    DecisionContext {
        state,
        https_date,
        local_now,
        trust,
        platform: Some(platform),
        installed_version,
        installed_at_rfc3339,
        expected_channel: channel,
        installed_channel: channel,
        allow_downgrade: false,
    }
}

/// Phase A: fetch the configured channel's manifest, decide, and
/// download+verify the candidate. `Ok(Some(_))` means "ready to lock, stage
/// and probe". The moment a manifest is ACCEPTED, its new state is recorded in
/// `acceptance_witness` so every later failure path can still persist the
/// advanced floors.
async fn phase_a(
    ctx: &InstallContext,
    state: &UpgradeState,
    trust: &[super::trusted_keys::TrustedKey],
    channel: UpgradeChannel,
    local_now: i64,
    acceptance_witness: &std::sync::Arc<std::sync::Mutex<Option<UpgradeState>>>,
) -> Result<Option<StagedInstall>, ()> {
    let client = upgrade_http_client().map_err(|_| ())?;
    let fetched = fetch_manifest(&client, manifest_url_for(channel))
        .await
        .map_err(|_| ())?;
    let https_date = fetched
        .https_date
        .as_deref()
        .and_then(parse_http_date_to_unix);

    let installed = ReleaseVersion::parse(env!("CARGO_PKG_VERSION")).ok_or(())?;
    let installed_at = now_rfc3339(local_now);
    let ctx_dec = auto_decision_context(
        state,
        https_date,
        local_now,
        trust,
        ctx.platform,
        installed,
        &installed_at,
        channel,
    );
    let decision = decide_from_envelope(&ctx_dec, &fetched.bytes).map_err(|_| ())?;
    let plan = match decision {
        UpgradeDecision::Install(plan) => plan,
        UpgradeDecision::Skip { new_state, .. } => {
            persist_accepted_skip_state(ctx, state.clone(), new_state).await;
            return Ok(None);
        }
    };
    if let Ok(mut witness) = acceptance_witness.lock() {
        *witness = Some(plan.new_state.clone());
    }

    // Download into memory (SizeGate-bounded to ≤256 MiB). Do not touch the
    // shared candidate filename until the Phase-B lock is held.
    let mut buf: Vec<u8> = Vec::new();
    download_artifact_to(
        &client,
        &plan.artifact.url,
        plan.artifact.size,
        &plan.artifact.sha256,
        &mut buf,
    )
    .await
    .map_err(|_| ())?;
    Ok(Some(StagedInstall {
        version: plan.version,
        marker: plan.marker,
        new_state: plan.new_state,
        expected_state: state.clone(),
        candidate: buf,
        local_now,
    }))
}

/// Persist a verified policy update that did not lead to an install (for
/// example, a pause or same-version manifest). The full state is written
/// only if the baseline read before the network request is still current
/// under the install-directory lock; when another process has made progress
/// (or holds the lock), the accepted state's monotone floors are still
/// merged so an accepted high-generation manifest is never forgotten.
async fn persist_accepted_skip_state(
    ctx: &InstallContext,
    expected_state: UpgradeState,
    accepted_state: UpgradeState,
) {
    let dir_path = ctx.dir_path.clone();
    let expected = expected_state.clone();
    let full_state = accepted_state.clone();
    let cas_applied = tokio::task::spawn_blocking(move || {
        let dir = InstallDir::open_validated(&dir_path).map_err(|_| ())?;
        persist_if_state_unchanged(&dir, &expected, &full_state)
    })
    .await;
    if !matches!(cas_applied, Ok(Ok(true))) {
        merge_acceptance_floors_with_retry(ctx.dir_path.clone(), accepted_state).await;
    }
}

/// The state to persist for a failed check attempt: failure backoff on top
/// of the pre-attempt baseline, plus — when this attempt DID accept a
/// manifest before failing (download error, budget timeout) — the accepted
/// snapshot's monotone floors (§A.6/§A.7 anti-rollback).
fn failure_backoff_state(
    expected_state: &UpgradeState,
    accepted: Option<&UpgradeState>,
    local_now: i64,
) -> UpgradeState {
    let base = match accepted {
        Some(accepted) => merge_acceptance_floors(expected_state, accepted),
        None => expected_state.clone(),
    };
    register_failure_backoff(&base, local_now)
}

/// Durably record an accepted manifest's monotone floors via
/// `record_acceptance_floors` — the two-channel protocol: the floors SIDE
/// FILE under its micro-lock first, then (if that lock stays wedged past
/// both bounded waits) a fallback merge into the MAIN state file under a
/// bounded main-lock try. Only when BOTH locks are wedged does persistence
/// fail — and then LOUDLY: the auto path warns (or traces, in machine
/// modes) with the exact retry command, because these floors are the
/// anti-replay state; the next accepted check also re-derives them.
/// When set, the auto path's floor-persist failure warning is suppressed
/// (JSON/machine/quiet modes promise a silent auto hook); the failure is
/// still traced. Set by the CLI hook before running the auto check.
pub static AUTO_ADVISORY_SUPPRESSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

async fn merge_acceptance_floors_with_retry(dir_path: std::path::PathBuf, accepted: UpgradeState) {
    let outcome = tokio::task::spawn_blocking(move || {
        let dir =
            InstallDir::open_validated(&dir_path).map_err(|e| format!("install directory: {e}"))?;
        record_acceptance_floors(&dir, &accepted).map_err(|e| e.to_string())
    })
    .await;
    // The floors are ANTI-REPLAY state: a silent drop would let an older
    // still-valid signed manifest be accepted again. The auto path cannot
    // fail the user's command, but it must not be silent either.
    let failure = match outcome {
        Ok(Ok(())) => None,
        Ok(Err(detail)) => Some(detail),
        Err(join) => Some(join.to_string()),
    };
    if let Some(detail) = failure {
        tracing::warn!("upgrade floor persistence failed: {detail}");
        if !AUTO_ADVISORY_SUPPRESSED.load(std::sync::atomic::Ordering::Relaxed) {
            crate::utils::error::emit_advisory_warning(format!(
                "a verified upgrade control update could not be persisted ({detail}); run \
                 `libra upgrade --check` to retry it"
            ));
        }
    }
}

/// Persist a failure backoff only when the state observed before Phase A is
/// still current. This prevents a late network timeout from clobbering a
/// newer generation/control floor accepted by another process. When the
/// baseline HAS moved, the accepted floors are still merged monotonically —
/// only the backoff itself is dropped as stale.
async fn persist_failure_backoff(
    ctx: &InstallContext,
    expected_state: UpgradeState,
    accepted: Option<UpgradeState>,
    local_now: i64,
) {
    let accepted_state = failure_backoff_state(&expected_state, accepted.as_ref(), local_now);
    let dir_path = ctx.dir_path.clone();
    let expected = expected_state.clone();
    let cas_applied = tokio::task::spawn_blocking(move || {
        let dir = InstallDir::open_validated(&dir_path).map_err(|_| ())?;
        persist_if_state_unchanged(&dir, &expected, &accepted_state)
    })
    .await;
    if let Some(accepted) = accepted
        && !matches!(cas_applied, Ok(Ok(true)))
    {
        merge_acceptance_floors_with_retry(ctx.dir_path.clone(), accepted).await;
    }
}

/// Lock-protected compare-and-write for accepted non-install decisions.
/// `false` means another process advanced the state or holds the lock; both
/// are safe skips. Errors are deliberately non-fatal to the caller's command.
fn persist_if_state_unchanged(
    dir: &InstallDir,
    expected_state: &UpgradeState,
    accepted_state: &UpgradeState,
) -> Result<bool, ()> {
    let Some(_lock) = dir.try_lock().map_err(|_| ())? else {
        return Ok(false);
    };
    let current = read_state(dir).map_err(|_| ())?;
    if &current != expected_state {
        return Ok(false);
    }
    write_state(dir, accepted_state).map_err(|_| ())?;
    Ok(true)
}

/// Phase B: compare the state baseline, stage+pre-probe the candidate, then
/// install it under the single §A.5 lock via the transaction.
async fn phase_b(ctx: &InstallContext, staged: StagedInstall) -> AutoUpgradeReport {
    let version = staged.version;
    let accepted_floors = staged.new_state.clone();
    match run_locked_install(ctx, staged).await {
        Ok(Ok(Some(TxnOutcome::Installed))) => AutoUpgradeReport::Installed(version),
        Ok(Ok(Some(TxnOutcome::RolledBack))) => AutoUpgradeReport::RolledBack,
        Ok(Ok(Some(_))) => AutoUpgradeReport::Skipped,
        // Lock busy AND every transaction error path: the install is
        // skipped, but the manifest WAS accepted — its anti-replay floors
        // must still be merged (loudly on failure). An early write_state or
        // journal error inside the locked task otherwise silently dropped
        // exactly the state that rejects a replayed older manifest.
        Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
            merge_acceptance_floors_with_retry(ctx.dir_path.clone(), accepted_floors).await;
            AutoUpgradeReport::Skipped
        }
    }
}

/// Whether `current` supersedes an in-flight install plan for `target_channel`
/// (ADR-CH-03 / CH-05b): a higher global `generation_floor` always vetoes,
/// while `max_control_revision` is scoped strictly to `target_channel` so
/// concurrent advances on the other channel never falsely veto this install.
fn is_superseded_by_floors(
    current: &UpgradeState,
    target_channel: UpgradeChannel,
    fence_generation_floor: u32,
    fence_control_revision: u64,
) -> bool {
    current.generation_floor > fence_generation_floor
        || current.channel_state(target_channel).max_control_revision > fence_control_revision
}

/// The locked stage→probe→transact core shared by the auto and manual paths:
/// re-opens a dedicated InstallDir on a blocking task, takes the §A.5 lock
/// (`Ok(None)` = busy), CASes the state baseline, durably advances the
/// floors, stages the candidate, probes it and runs the install transaction
/// (whose commit fence holds the floors micro-lock only across the policy
/// read + PostProbePassed journal write — see txn::CommitFence). The auto
/// wrapper merges floors and degrades every error to a skip; the manual
/// path surfaces them to the user.
async fn run_locked_install(
    ctx: &InstallContext,
    staged: StagedInstall,
) -> Result<Result<Option<TxnOutcome>, TxnError>, tokio::task::JoinError> {
    let version = staged.version;
    let dir_path = ctx.dir_path.clone();
    let platform = ctx.platform;
    tokio::task::spawn_blocking(move || {
        let dir = InstallDir::open_validated(&dir_path).map_err(TxnError::Dir)?;
        let Some(_lock) = dir.try_lock()? else {
            // Another process holds the lock — skip this round.
            return Ok(None);
        };
        // Fetch/download occurred outside the lock. Do not apply that plan
        // over state another process accepted while Phase A was in flight —
        // but DO merge the monotone floors this attempt proved.
        let current_state = read_state(&dir).map_err(|e| TxnError::State(e.to_string()))?;
        if current_state != staged.expected_state {
            let merged = merge_acceptance_floors(&current_state, &staged.new_state);
            if merged != current_state {
                write_state(&dir, &merged).map_err(|e| TxnError::State(e.to_string()))?;
            }
            return Ok(Some(TxnOutcome::NoOp));
        }
        // Durably advance the acceptance floors BEFORE staging or probing:
        // a crash anywhere in the window before the transaction journal
        // exists must not lose them (recovery would see no txn and NoOp).
        let floors = merge_acceptance_floors(&current_state, &staged.new_state);
        write_state(&dir, &floors).map_err(|e| TxnError::State(e.to_string()))?;
        dir.write_file_atomic(CANDIDATE_NAME, &staged.candidate, 0o755)?;
        let candidate_path = dir.path().join(CANDIDATE_NAME);
        let pre_probe_healthy = probe::run_sync_probe(
            &candidate_path,
            "pre-install",
            &version.to_string(),
            RECOVERY_PROBE_TIMEOUT,
        )
        .map(|outcome| outcome.is_healthy())
        .unwrap_or(false);
        if !pre_probe_healthy {
            dir.remove_file(CANDIDATE_NAME)?;
            dir.fsync_dir()?;
            // The manifest WAS accepted — its floors must survive the failed
            // install (a later lower-generation manifest must stay rejected).
            let backed_off = register_failure_backoff(
                &merge_acceptance_floors(&current_state, &staged.new_state),
                staged.local_now,
            );
            write_state(&dir, &backed_off).map_err(|e| TxnError::State(e.to_string()))?;
            return Ok(Some(TxnOutcome::NoOp));
        }
        // Early policy re-check (cheap, unlocked): a control decision that
        // already landed aborts before the expensive probe work. The
        // AUTHORITATIVE check is the commit fence (txn.rs) — it re-reads
        // under the floors micro-lock after the post-install probe and
        // holds that lock through the durable PostProbePassed journal write
        // ONLY; the commit tail then runs under that journaled state's
        // recovery contract. The fence window is one read + one journal
        // fsync, which the floors writers' bounded waits cover easily.
        let target_channel = staged.marker.effective_channel();
        let fence_generation_floor = staged.new_state.generation_floor;
        let fence_control_revision = staged
            .new_state
            .channel_state(target_channel)
            .max_control_revision;
        let latest = read_state(&dir).map_err(|e| TxnError::State(e.to_string()))?;
        if is_superseded_by_floors(
            &latest,
            target_channel,
            fence_generation_floor,
            fence_control_revision,
        ) {
            dir.remove_file(CANDIDATE_NAME)?;
            dir.fsync_dir()?;
            return Ok(Some(TxnOutcome::NoOp));
        }
        let old_target = current_old_target(&dir, platform)?;
        let new_hash = staged.marker.sha256.clone();
        let expected = version.to_string();
        let probe =
            move |d: &InstallDir| sync_post_install_probe(d, &expected, RECOVERY_PROBE_TIMEOUT);
        let fence = move |d: &InstallDir| -> Result<Option<super::lock::UpgradeLock>, TxnError> {
            // BOUNDED acquisition: 50 × 100 ms. A floors-lock holder stuck in
            // I/O must not hang the user's terminal — after the budget the
            // fence VETOES (rollback, previous binary restored) instead of
            // waiting forever; the user simply retries.
            let mut guard = None;
            for _ in 0..50 {
                match d.try_lock_floors() {
                    Ok(Some(g)) => {
                        guard = Some(g);
                        break;
                    }
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
                    Err(e) => return Err(TxnError::State(format!("floors lock: {e}"))),
                }
            }
            let Some(guard) = guard else {
                return Ok(None);
            };
            let current = read_state(d).map_err(|e| TxnError::State(e.to_string()))?;
            if is_superseded_by_floors(
                &current,
                target_channel,
                fence_generation_floor,
                fence_control_revision,
            ) {
                // Superseded at the last moment: veto (drops the guard) and
                // the transaction rolls back like a failed probe.
                return Ok(None);
            }
            Ok(Some(guard))
        };
        txn::run_install(
            &dir,
            old_target,
            &version.to_string(),
            &new_hash,
            staged.marker,
            staged.new_state,
            &probe,
            Some(&fence),
        )
        .map(Some)
    })
    .await
}

/// Snapshot the current target as the transaction's `old_target`.
fn current_old_target(dir: &InstallDir, platform: Platform) -> Result<OldTarget, TxnError> {
    use super::lock::EntryKind;
    match dir.stat_entry(TARGET_BINARY_NAME)? {
        Some(EntryKind::Regular { .. }) => {
            let bytes = dir.read_file(TARGET_BINARY_NAME)?.unwrap_or_default();
            use sha2::Digest as _;
            let hash = hex::encode(sha2::Sha256::digest(&bytes));
            let marker_snapshot = official_marker_for_target(dir, platform.as_str())
                .ok()
                .flatten();
            Ok(OldTarget::Present {
                hash,
                marker_snapshot,
            })
        }
        _ => Ok(OldTarget::Absent),
    }
}

/// Parse an HTTP `Date` header to unix seconds (RFC 1123 / RFC 850 / asctime,
/// via `chrono`). `None` on any parse failure — the caller then rejects the
/// round (§A.6 requires a usable HTTPS Date).
fn parse_http_date_to_unix(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(raw.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

/// RFC3339 timestamp for a unix-seconds instant (marker `installed_at`).
fn now_rfc3339(local_now: i64) -> String {
    chrono::DateTime::from_timestamp(local_now, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

// ─── manual `libra upgrade` (§A.8's explicit half) ──────────────────────────
//
// The manual command is the consumer of `upgrade.mode=manual`: it runs the
// SAME verified pipeline as the auto check (signed manifest → anti-rollback
// state → decision → bounded download → locked transaction with probe and
// rollback), but on explicit user request — so it ignores the auto cadence
// gates (`should_check_now`, backoff) and reports real diagnostics instead
// of degrading every failure to a silent skip.
//
// Two invariants the manual path adds on top of the auto flow:
// 1. The moment a manifest is ACCEPTED (whether it offers an install or a
//    skip), its monotone floors are persisted durably and FALLIBLY — the
//    command fails rather than silently forgetting a control decision.
// 2. The confirmation window is unbounded (a human is thinking), so
//    `install()` re-fetches and re-decides before touching anything: a
//    pause/revocation/rotation published while the prompt was open wins.

/// Total wall-clock budget for a manual manifest fetch + decision.
pub const MANUAL_CHECK_BUDGET: Duration = Duration::from_secs(30);
/// Total wall-clock budget for the manual artifact download (≤256 MiB).
pub const MANUAL_DOWNLOAD_BUDGET: Duration = Duration::from_secs(300);

/// A manual check/install failure with a user-facing description.
#[derive(Debug, thiserror::Error)]
pub enum ManualUpgradeError {
    /// The manifest or artifact could not be fetched (network/TLS/size).
    #[error("{0}")]
    Fetch(#[from] super::http::UpgradeHttpError),
    /// The manifest failed verification or was rejected by the persisted
    /// anti-rollback/time state.
    #[error("{0}")]
    Verify(#[from] super::flow::FlowError),
    /// A cross-channel switch offered a version older than what is currently
    /// installed, and `--allow-downgrade` was not enabled (ADR-CH-04).
    #[error(
        "refusing cross-channel downgrade from {installed_channel} v{installed} to \
         {target_channel} v{manifest}; pass --allow-downgrade to allow installing an \
         older version when switching channels"
    )]
    CrossChannelDowngradeBlocked {
        installed: ReleaseVersion,
        manifest: ReleaseVersion,
        installed_channel: UpgradeChannel,
        target_channel: UpgradeChannel,
    },
    /// The upgrade state next to the installed binary could not be read.
    #[error("cannot read the upgrade state next to the installed binary: {0}")]
    State(String),
    /// The accepted manifest's floors could not be persisted durably; the
    /// command fails closed rather than proceed on volatile control state.
    #[error("cannot persist the accepted anti-rollback floors: {0}")]
    FloorPersist(String),
    /// The binary swap succeeded, but persisting the target release channel in
    /// `{LIBRA_HOME}/upgrade/settings.json` failed.
    #[error(
        "installed target binary for channel '{channel}', but failed to persist \
         upgrade.channel in settings.json: {detail}"
    )]
    SettingsPersist {
        channel: UpgradeChannel,
        detail: String,
    },
    /// A network operation exceeded its total wall-clock budget.
    #[error("{0} timed out")]
    Timeout(&'static str),
    /// The install transaction itself failed after the download; the next
    /// libra command runs startup recovery for any journaled remainder.
    #[error("the install transaction failed: {0}")]
    Txn(String),
}

/// Outcome of the manual availability check.
pub enum ManualCheckOutcome {
    /// This binary is not an official upgrade-manageable install: a dev
    /// build (`cargo run`), a renamed copy, an install directory that fails
    /// §A.5 validation, or a target without the official install marker.
    NotOfficialInstall,
    /// The running platform is outside the supported upgrade matrix.
    UnsupportedPlatform,
    /// Already on the latest signed release.
    UpToDate {
        installed: ReleaseVersion,
        latest: ReleaseVersion,
    },
    /// The publisher has paused releases (emergency stop, §A.6).
    Paused { installed: ReleaseVersion },
    /// The latest published version revokes itself; nothing to install.
    RevokedLatest {
        installed: ReleaseVersion,
        revoked: ReleaseVersion,
    },
    /// A newer signed version (or an eligible cross-channel switch) is ready
    /// to install. Its monotone floors are ALREADY persisted by the time this
    /// is returned.
    Available(Box<ManualUpgrade>),
}

/// What a confirmed manual install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualInstallReport {
    /// The new version is on disk; it takes effect on the next command.
    Installed(ReleaseVersion),
    /// The candidate failed its post-install self-check and the previous
    /// binary was restored.
    RolledBack,
    /// Nothing was changed: another process holds the upgrade lock, made
    /// concurrent progress, or the candidate failed its pre-install probe.
    NotApplied,
    /// The publisher's control decision changed between the confirmation
    /// prompt and the install (pause/revocation/a different version):
    /// nothing was installed; `detail` says what changed.
    ControlChanged { detail: String },
}

/// A decided, verified manual upgrade whose floors are already durable.
/// `install()` re-verifies the live manifest before downloading anything.
pub struct ManualUpgrade {
    ctx: InstallContext,
    installed: ReleaseVersion,
    installed_channel: UpgradeChannel,
    target_channel: UpgradeChannel,
    persist_channel: bool,
    allow_downgrade: bool,
    latest: ReleaseVersion,
    artifact_size: u64,
}

impl ManualUpgrade {
    /// The running binary's version.
    pub fn installed(&self) -> ReleaseVersion {
        self.installed
    }

    /// The running binary's installed release channel.
    pub fn installed_channel(&self) -> UpgradeChannel {
        self.installed_channel
    }

    /// The target release channel being installed.
    pub fn target_channel(&self) -> UpgradeChannel {
        self.target_channel
    }

    /// Whether this upgrade switches between release channels.
    pub fn is_channel_switch(&self) -> bool {
        self.installed_channel != self.target_channel
    }

    /// Whether this cross-channel upgrade installs an older version than
    /// currently installed.
    pub fn is_downgrade(&self) -> bool {
        self.latest < self.installed
    }

    /// The verified version the target channel's manifest offered at check time.
    pub fn latest(&self) -> ReleaseVersion {
        self.latest
    }

    /// Signed artifact size in bytes (download + install budget).
    pub fn artifact_size(&self) -> u64 {
        self.artifact_size
    }

    /// Re-verify the live manifest, download the artifact (sha256/size
    /// enforced, ≤256 MiB, bounded wall clock) and run the locked install
    /// transaction with pre/post probes and auto-rollback.
    pub async fn install(self) -> Result<ManualInstallReport, ManualUpgradeError> {
        let client = upgrade_http_client()?;
        let manifest_url = manifest_url_for(self.target_channel);
        let fetched =
            tokio::time::timeout(MANUAL_CHECK_BUDGET, fetch_manifest(&client, manifest_url))
                .await
                .map_err(|_| ManualUpgradeError::Timeout("manifest re-fetch"))??;
        let local_now = unix_now();
        let https_date_unix = fetched
            .https_date
            .as_deref()
            .and_then(parse_http_date_to_unix);
        self.install_from_envelope(
            &fetched.bytes,
            https_date_unix,
            local_now,
            active_trust_table(),
            CandidateSource::Download(&client),
        )
        .await
    }

    /// The re-verify + candidate + transact core, parameterized on where the
    /// candidate bytes come from so the production path and the test hooks
    /// run the IDENTICAL revalidation/floors/staging code. Production always
    /// passes [`CandidateSource::Download`]; only `test-upgrade` hooks (or
    /// unit tests) may inject bytes (the sha256/size gate of the download
    /// itself is enforced by `download_artifact_to` and covered by its own
    /// tests).
    async fn install_from_envelope(
        self,
        envelope_bytes: &[u8],
        https_date_unix: Option<i64>,
        local_now: i64,
        trust: &[super::trusted_keys::TrustedKey],
        source: CandidateSource<'_>,
    ) -> Result<ManualInstallReport, ManualUpgradeError> {
        // Fresh baseline: the confirmation window is unbounded, so both the
        // decision AND phase-b's CAS must run against the CURRENT state.
        let state =
            read_state(&self.ctx.dir).map_err(|e| ManualUpgradeError::State(e.to_string()))?;
        let decision = decide_for_state(
            &self.ctx,
            &state,
            envelope_bytes,
            https_date_unix,
            local_now,
            self.installed,
            self.target_channel,
            self.installed_channel,
            self.allow_downgrade,
            trust,
        )?;
        let plan = match decision {
            UpgradeDecision::Install(plan)
                if plan.version == self.latest && plan.channel == self.target_channel =>
            {
                plan
            }
            UpgradeDecision::Install(plan) => {
                persist_floors_strict(self.ctx.dir_path.clone(), plan.new_state.clone()).await?;
                return Ok(ManualInstallReport::ControlChanged {
                    detail: format!(
                        "the signed {} channel now offers v{} instead of the confirmed v{}",
                        plan.channel, plan.version, self.latest
                    ),
                });
            }
            UpgradeDecision::Skip {
                reason:
                    super::flow::SkipReason::CrossChannelDowngradeBlocked {
                        manifest,
                        installed,
                        target_channel,
                        installed_channel,
                    },
                new_state,
            } => {
                persist_floors_strict(self.ctx.dir_path.clone(), new_state).await?;
                return Err(ManualUpgradeError::CrossChannelDowngradeBlocked {
                    installed,
                    manifest,
                    installed_channel,
                    target_channel,
                });
            }
            UpgradeDecision::Skip { reason, new_state } => {
                persist_floors_strict(self.ctx.dir_path.clone(), new_state).await?;
                return Ok(ManualInstallReport::ControlChanged {
                    detail: skip_reason_human(&reason),
                });
            }
        };
        // Durable floors before any download/staging (crash windows included).
        persist_floors_strict(self.ctx.dir_path.clone(), plan.new_state.clone()).await?;
        // Re-read AFTER the floor write: the effective state now folds the
        // floors we just persisted (and possibly a trusted-time advance from
        // this very round), so phase-b's CAS must baseline on it — otherwise
        // our own write would fail the CAS and report a phantom race.
        let expected_state =
            read_state(&self.ctx.dir).map_err(|e| ManualUpgradeError::State(e.to_string()))?;

        let candidate: Vec<u8> = match source {
            CandidateSource::Download(client) => {
                let mut buf = Vec::new();
                tokio::time::timeout(
                    MANUAL_DOWNLOAD_BUDGET,
                    download_artifact_to(
                        client,
                        &plan.artifact.url,
                        plan.artifact.size,
                        &plan.artifact.sha256,
                        &mut buf,
                    ),
                )
                .await
                .map_err(|_| ManualUpgradeError::Timeout("artifact download"))??;
                buf
            }
            #[cfg(any(test, feature = "test-upgrade"))]
            CandidateSource::Injected(bytes) => bytes,
        };
        finish_manual_install(
            &self.ctx,
            plan,
            expected_state,
            candidate,
            local_now,
            self.persist_channel,
        )
        .await
    }
}

/// Where a manual install's candidate bytes come from.
enum CandidateSource<'a> {
    /// The signed artifact URL, streamed through the sha256/size gate.
    Download(&'a reqwest::Client),
    /// Test-injected bytes (`test-upgrade` hooks or unit tests only).
    #[cfg(any(test, feature = "test-upgrade"))]
    Injected(Vec<u8>),
}

/// The shared post-download tail of a manual install: stage the candidate
/// against the post-floor baseline, run the locked transaction (including
/// pre/post probes and atomic commit), and — ONLY after commit succeeds —
/// atomically persist the target channel in `settings.json` when requested
/// (ADR-CH-04 / CH-06).
async fn finish_manual_install(
    ctx: &InstallContext,
    plan: Box<super::flow::InstallPlan>,
    expected_state: UpgradeState,
    candidate: Vec<u8>,
    local_now: i64,
    persist_channel: bool,
) -> Result<ManualInstallReport, ManualUpgradeError> {
    let target_channel = plan.channel;
    let staged = StagedInstall {
        version: plan.version,
        marker: plan.marker,
        new_state: plan.new_state,
        expected_state,
        candidate,
        local_now,
    };
    match run_locked_install(ctx, staged).await {
        Ok(Ok(Some(TxnOutcome::Installed))) => {
            // Only after atomic binary swap AND post-install probe succeed,
            // update `{LIBRA_HOME}/upgrade/settings.json` channel (preserving
            // `mode`). Any earlier failure/rollback leaves settings untouched.
            if persist_channel {
                write_channel(target_channel).map_err(|e| ManualUpgradeError::SettingsPersist {
                    channel: target_channel,
                    detail: e.to_string(),
                })?;
            }
            Ok(ManualInstallReport::Installed(plan.version))
        }
        Ok(Ok(Some(TxnOutcome::RolledBack))) => Ok(ManualInstallReport::RolledBack),
        Ok(Ok(Some(_))) | Ok(Ok(None)) => Ok(ManualInstallReport::NotApplied),
        Ok(Err(error)) => Err(ManualUpgradeError::Txn(error.to_string())),
        Err(join) => Err(ManualUpgradeError::Txn(join.to_string())),
    }
}

/// Unix seconds now (0 on a pre-epoch clock, matching the auto hook).
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Human sentence for a skip reason surfaced through `ControlChanged`.
fn skip_reason_human(reason: &super::flow::SkipReason) -> String {
    use super::flow::SkipReason;
    match reason {
        SkipReason::NotNewer { installed, .. } => {
            format!("the installed v{installed} is already the latest signed release")
        }
        SkipReason::CrossChannelDowngradeBlocked {
            manifest,
            installed,
            target_channel,
            installed_channel,
        } => format!(
            "the {target_channel} channel offers v{manifest}, which is older than the installed \
             {installed_channel} v{installed} (pass --allow-downgrade to allow switching)"
        ),
        SkipReason::Paused => "the publisher has PAUSED releases (emergency stop)".to_string(),
        SkipReason::RevokedTarget(v) => {
            format!("the offered v{v} has been REVOKED by the publisher")
        }
        SkipReason::UnsupportedPlatform(_) | SkipReason::PlatformNotInMatrix => {
            "this platform left the supported upgrade matrix".to_string()
        }
    }
}

/// Durably persist accepted monotone floors, PROPAGATING failure — the
/// manual path must fail closed rather than proceed on volatile control
/// state (the auto path's best-effort variant stays separate).
async fn persist_floors_strict(
    dir_path: PathBuf,
    accepted: UpgradeState,
) -> Result<(), ManualUpgradeError> {
    tokio::task::spawn_blocking(move || {
        let dir =
            InstallDir::open_validated(&dir_path).map_err(|e| format!("install directory: {e}"))?;
        record_acceptance_floors(&dir, &accepted).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| ManualUpgradeError::FloorPersist(e.to_string()))?
    .map_err(ManualUpgradeError::FloorPersist)
}

/// Pure decision step shared by the check and the pre-install re-check.
#[allow(clippy::too_many_arguments)]
fn decide_for_state(
    ctx: &InstallContext,
    state: &UpgradeState,
    envelope_bytes: &[u8],
    https_date: Option<i64>,
    local_now: i64,
    installed: ReleaseVersion,
    expected_channel: UpgradeChannel,
    installed_channel: UpgradeChannel,
    allow_downgrade: bool,
    trust: &[super::trusted_keys::TrustedKey],
) -> Result<UpgradeDecision, ManualUpgradeError> {
    let installed_at = now_rfc3339(local_now);
    let ctx_dec = DecisionContext {
        state,
        https_date,
        local_now,
        trust,
        platform: Some(ctx.platform),
        installed_version: installed,
        installed_at_rfc3339: &installed_at,
        expected_channel,
        installed_channel,
        allow_downgrade,
    };
    Ok(decide_from_envelope(&ctx_dec, envelope_bytes)?)
}

/// Best-effort read of the running official binary's installed release channel
/// from its validated install marker. Returns `None` for dev builds,
/// unsupported platforms, or non-official installs.
pub fn installed_channel_for_current_binary() -> Option<UpgradeChannel> {
    let ctx = resolve_install_context()?;
    official_marker_for_target(&ctx.dir, ctx.platform.as_str())
        .ok()
        .flatten()
        .map(|marker| marker.effective_channel())
}

/// Manual availability check for the configured release channel (without
/// cross-channel downgrade enabled). Delegates to
/// [`manual_upgrade_check_with_options`].
pub async fn manual_upgrade_check(
    local_now: i64,
) -> Result<ManualCheckOutcome, ManualUpgradeError> {
    manual_upgrade_check_with_options(local_now, None, false).await
}

/// Manual availability check with explicit target channel and cross-channel
/// downgrade control (ADR-CH-04 / CH-06): verify the live signed manifest for
/// `target_channel` (defaulting to [`effective_channel_for_upgrade`]) and
/// decide. Unlike the auto check this reports every failure to the caller and
/// does not consult the auto cadence/backoff gates; like the auto check, every
/// verified control decision (install offer or skip) durably advances the
/// floors — and here a floor-persist failure is an ERROR, not a shrug.
pub async fn manual_upgrade_check_with_options(
    local_now: i64,
    target_channel: Option<UpgradeChannel>,
    allow_downgrade: bool,
) -> Result<ManualCheckOutcome, ManualUpgradeError> {
    let trust = active_trust_table();
    if trust.is_empty() {
        // A build with no trust table cannot verify anything — treat it like
        // a non-official install (dev builds hit the same guidance).
        return Ok(ManualCheckOutcome::NotOfficialInstall);
    }
    // Platforms outside the upgrade matrix (Windows R0, unlisted targets)
    // must report as such even though InstallDir validation — and therefore
    // resolve_install_context — cannot succeed for them.
    if let Some(platform) = Platform::current()
        && platform.support() != PlatformSupport::Supported
    {
        return Ok(ManualCheckOutcome::UnsupportedPlatform);
    }
    let Some(ctx) = resolve_install_context() else {
        return Ok(ManualCheckOutcome::NotOfficialInstall);
    };
    // Fast-path duplicates of the authoritative gates inside
    // manual_check_with_envelope: an unmanageable install must get its
    // actionable outcome WITHOUT a network round-trip (and without a
    // network error masking it). The shared core re-checks the same gates,
    // so the test hooks still exercise them.
    if ctx.platform.support() != PlatformSupport::Supported {
        return Ok(ManualCheckOutcome::UnsupportedPlatform);
    }
    if official_marker_for_target(&ctx.dir, ctx.platform.as_str())
        .ok()
        .flatten()
        .is_none()
    {
        return Ok(ManualCheckOutcome::NotOfficialInstall);
    }
    let explicit_channel = target_channel.is_some();
    let resolved_channel = target_channel.unwrap_or_else(effective_channel_for_upgrade);
    let client = upgrade_http_client()?;
    let manifest_url = manifest_url_for(resolved_channel);
    let fetched = tokio::time::timeout(MANUAL_CHECK_BUDGET, fetch_manifest(&client, manifest_url))
        .await
        .map_err(|_| ManualUpgradeError::Timeout("manifest fetch"))??;
    let https_date_unix = fetched
        .https_date
        .as_deref()
        .and_then(parse_http_date_to_unix);
    manual_check_with_envelope(
        ctx,
        &fetched.bytes,
        https_date_unix,
        local_now,
        trust,
        resolved_channel,
        explicit_channel,
        allow_downgrade,
    )
    .await
}

/// The decision half of the manual check, parameterized on the envelope so
/// the test build and unit tests can drive it without a network.
#[allow(clippy::too_many_arguments)]
async fn manual_check_with_envelope(
    ctx: InstallContext,
    envelope_bytes: &[u8],
    https_date_unix: Option<i64>,
    local_now: i64,
    trust: &[super::trusted_keys::TrustedKey],
    target_channel: UpgradeChannel,
    explicit_channel: bool,
    allow_downgrade: bool,
) -> Result<ManualCheckOutcome, ManualUpgradeError> {
    // §A.2 gates, shared with the test hooks: only a supported platform
    // with a validating official-install marker is upgrade-manageable.
    if ctx.platform.support() != PlatformSupport::Supported {
        return Ok(ManualCheckOutcome::UnsupportedPlatform);
    }
    let Some(marker) = official_marker_for_target(&ctx.dir, ctx.platform.as_str())
        .ok()
        .flatten()
    else {
        return Ok(ManualCheckOutcome::NotOfficialInstall);
    };
    let installed_channel = marker.effective_channel();
    let persist_channel = explicit_channel || target_channel != installed_channel;
    let state = read_state(&ctx.dir).map_err(|e| ManualUpgradeError::State(e.to_string()))?;
    let installed = ReleaseVersion::parse(env!("CARGO_PKG_VERSION")).ok_or_else(|| {
        ManualUpgradeError::State("the running binary's version is not canonical X.Y.Z".to_string())
    })?;
    let decision = decide_for_state(
        &ctx,
        &state,
        envelope_bytes,
        https_date_unix,
        local_now,
        installed,
        target_channel,
        installed_channel,
        allow_downgrade,
        trust,
    )?;
    match decision {
        UpgradeDecision::Install(plan) => {
            // Floors become durable the moment the manifest is accepted —
            // BEFORE the unbounded confirmation window opens (a concurrent
            // process must see the new generation/control floor at once).
            persist_floors_strict(ctx.dir_path.clone(), plan.new_state.clone()).await?;
            Ok(ManualCheckOutcome::Available(Box::new(ManualUpgrade {
                ctx,
                installed,
                installed_channel,
                target_channel,
                persist_channel,
                allow_downgrade,
                latest: plan.version,
                artifact_size: plan.artifact.size,
            })))
        }
        UpgradeDecision::Skip { reason, new_state } => {
            // Same acceptance semantics for a skip: floors first (fallibly),
            // then the auto path's best-effort full-state persist for the
            // shared cooldown bookkeeping — baselined on a POST-floor
            // re-read, or the floor write we just made would fail its CAS
            // and silently drop the success cooldown.
            persist_floors_strict(ctx.dir_path.clone(), new_state.clone()).await?;
            let rebased =
                read_state(&ctx.dir).map_err(|e| ManualUpgradeError::State(e.to_string()))?;
            persist_accepted_skip_state(&ctx, rebased, new_state).await;
            use super::flow::SkipReason;
            match reason {
                SkipReason::NotNewer {
                    manifest,
                    installed,
                } => Ok(ManualCheckOutcome::UpToDate {
                    installed,
                    latest: manifest,
                }),
                SkipReason::CrossChannelDowngradeBlocked {
                    manifest,
                    installed,
                    target_channel,
                    installed_channel,
                } => Err(ManualUpgradeError::CrossChannelDowngradeBlocked {
                    installed,
                    manifest,
                    installed_channel,
                    target_channel,
                }),
                SkipReason::Paused => Ok(ManualCheckOutcome::Paused { installed }),
                SkipReason::RevokedTarget(revoked) => {
                    Ok(ManualCheckOutcome::RevokedLatest { installed, revoked })
                }
                SkipReason::UnsupportedPlatform(_) | SkipReason::PlatformNotInMatrix => {
                    Ok(ManualCheckOutcome::UnsupportedPlatform)
                }
            }
        }
    }
}

/// Test-only manual-flow harness (§A.11): drive the check and install cores
/// against an arbitrary validated install directory and in-memory envelopes,
/// skipping only the exe-name/marker resolution (which needs a real official
/// install). Compiled solely with `--features test-upgrade`.
#[cfg(feature = "test-upgrade")]
pub mod manual_test_hooks {
    use super::*;

    /// Run the manual check decision core against `dir_path` + envelope on the
    /// default `stable` channel.
    pub async fn manual_check_from_parts(
        dir_path: &std::path::Path,
        platform: Platform,
        envelope_bytes: &[u8],
        https_date_unix: Option<i64>,
        local_now: i64,
        trust: &[super::super::trusted_keys::TrustedKey],
    ) -> Result<ManualCheckOutcome, ManualUpgradeError> {
        manual_check_from_parts_for_channel(
            dir_path,
            platform,
            envelope_bytes,
            https_date_unix,
            local_now,
            trust,
            UpgradeChannel::Stable,
            false,
            false,
        )
        .await
    }

    /// Run the manual check decision core against `dir_path` + envelope for an
    /// explicit `target_channel` and `allow_downgrade` setting.
    #[allow(clippy::too_many_arguments)]
    pub async fn manual_check_from_parts_for_channel(
        dir_path: &std::path::Path,
        platform: Platform,
        envelope_bytes: &[u8],
        https_date_unix: Option<i64>,
        local_now: i64,
        trust: &[super::super::trusted_keys::TrustedKey],
        target_channel: UpgradeChannel,
        explicit_channel: bool,
        allow_downgrade: bool,
    ) -> Result<ManualCheckOutcome, ManualUpgradeError> {
        let dir = InstallDir::open_validated(dir_path)
            .map_err(|e| ManualUpgradeError::State(e.to_string()))?;
        let ctx = InstallContext {
            dir,
            dir_path: dir_path.to_path_buf(),
            platform,
        };
        manual_check_with_envelope(
            ctx,
            envelope_bytes,
            https_date_unix,
            local_now,
            trust,
            target_channel,
            explicit_channel,
            allow_downgrade,
        )
        .await
    }

    /// Run the REAL install core with injected candidate bytes (only the
    /// network download is swapped out; revalidation, floors, staging and
    /// the transaction are the production code path).
    pub async fn install_with_envelope_and_candidate(
        upgrade: ManualUpgrade,
        envelope_bytes: &[u8],
        https_date_unix: Option<i64>,
        local_now: i64,
        candidate: Vec<u8>,
        trust: &[super::super::trusted_keys::TrustedKey],
    ) -> Result<ManualInstallReport, ManualUpgradeError> {
        upgrade
            .install_from_envelope(
                envelope_bytes,
                https_date_unix,
                local_now,
                trust,
                CandidateSource::Injected(candidate),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `phase_b` must merge the accepted floors on the TRANSACTION-ERROR
    /// arm too (not only lock-busy): an early staging failure inside the
    /// locked task otherwise silently drops the anti-replay state.
    #[cfg(unix)]
    #[tokio::test]
    async fn phase_b_merges_floors_when_the_locked_task_errors() {
        use std::os::unix::fs::PermissionsExt;

        use super::super::marker::InstallMarker;

        let guard = tempfile::tempdir().expect("tempdir");
        let root = guard.path().canonicalize().expect("canonicalize");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let dir = InstallDir::open_validated(&root).expect("validated");
        // Make candidate staging fail deterministically: the candidate name
        // is occupied by a DIRECTORY, so write_file_atomic's rename errors.
        std::fs::create_dir(root.join(CANDIDATE_NAME)).expect("occupy candidate name");
        let ctx = InstallContext {
            dir,
            dir_path: root.clone(),
            platform: Platform::DarwinArm64,
        };
        let mut accepted = UpgradeState::default();
        accepted
            .channel_state_mut(UpgradeChannel::Stable)
            .max_control_revision = 11;
        let staged = StagedInstall {
            version: ReleaseVersion::parse("9.9.9").expect("version"),
            marker: InstallMarker {
                schema_version: 1,
                installed_at: "2026-09-02T00:00:00Z".into(),
                install_source: super::super::marker::OFFICIAL_INSTALL_SOURCE.into(),
                platform: "darwin-arm64".into(),
                version: "9.9.9".into(),
                sha256: "a".repeat(64),
                size: 3,
                manifest_key_id: "test-key-1".into(),
                channel: Some(UpgradeChannel::Stable),
            },
            new_state: accepted.clone(),
            expected_state: UpgradeState::default(),
            candidate: b"NEW".to_vec(),
            local_now: 1_000,
        };
        let report = phase_b(&ctx, staged).await;
        assert_eq!(report, AutoUpgradeReport::Skipped);
        let dir = InstallDir::open_validated(&root).expect("re-open");
        let state = read_state(&dir).expect("read state");
        assert_eq!(
            state
                .channel_state(UpgradeChannel::Stable)
                .max_control_revision,
            11,
            "floors must survive a transaction error"
        );
    }

    #[test]
    fn should_check_gates_on_mode_and_trust() {
        let state = UpgradeState::default();
        // Off mode never checks.
        assert!(!should_check_now(UpgradeMode::Off, false, &state, 1_000));
        assert!(!should_check_now(UpgradeMode::Manual, false, &state, 1_000));
        // Auto with empty trust never checks (inert in production).
        assert!(!should_check_now(UpgradeMode::Auto, true, &state, 1_000));
        // Auto with keys and no throttle ⇒ check.
        assert!(should_check_now(UpgradeMode::Auto, false, &state, 1_000));
    }

    #[test]
    fn should_check_respects_backoff_and_cooldown() {
        let state = register_failure_backoff(&UpgradeState::default(), 1_000);
        // Backoff defers.
        assert!(!should_check_now(UpgradeMode::Auto, false, &state, 1_000));
        // After the backoff window, it checks again.
        assert!(should_check_now(
            UpgradeMode::Auto,
            false,
            &state,
            1_000 + state.backoff_seconds + 1
        ));

        // A live cooldown skips checking.
        let cooled = UpgradeState {
            trusted_time_floor: 10_000,
            next_success_check_not_before: Some(10_600),
            ..Default::default()
        };
        assert!(!should_check_now(UpgradeMode::Auto, false, &cooled, 10_100));
        // Past the cooldown, it checks.
        assert!(should_check_now(UpgradeMode::Auto, false, &cooled, 10_601));
    }

    #[test]
    fn http_date_parsing_rejects_garbage() {
        assert!(parse_http_date_to_unix("not a date").is_none());
        let ts = parse_http_date_to_unix("Wed, 01 Jul 2026 00:00:00 GMT")
            .expect("test fixture operation should succeed");
        assert!(ts > 1_700_000_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_check_skips_when_the_test_binary_has_no_install_context() {
        // The test binary is not an installed `libra` target, so this reaches
        // the no-install-context gate without making a network request.
        assert_eq!(
            run_auto_upgrade_check(1_000).await,
            AutoUpgradeReport::Skipped
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_gate_skips_when_the_test_binary_has_no_install_context() {
        assert!(startup_recovery_gate().await.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn accepted_skip_state_is_atomically_persisted_only_from_matching_baseline() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("test directory must be created");
        let path = temp
            .path()
            .canonicalize()
            .expect("test directory must canonicalize");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("test directory permissions must be set");
        let dir = InstallDir::open_validated(&path).expect("test directory must validate");
        let baseline = UpgradeState::default();
        let accepted = UpgradeState {
            generation_floor: 2,
            ..UpgradeState::default()
        };

        assert!(
            persist_if_state_unchanged(&dir, &baseline, &accepted)
                .expect("matching baseline must persist")
        );
        assert_eq!(
            read_state(&dir)
                .expect("persisted state must be readable")
                .generation_floor,
            2
        );

        let concurrent = UpgradeState {
            generation_floor: 3,
            ..UpgradeState::default()
        };
        write_state(&dir, &concurrent).expect("concurrent state fixture must persist");
        let stale_update = UpgradeState {
            generation_floor: 4,
            ..UpgradeState::default()
        };
        assert!(
            !persist_if_state_unchanged(&dir, &accepted, &stale_update)
                .expect("stale baseline must safely skip")
        );
        assert_eq!(
            read_state(&dir)
                .expect("concurrent state must remain readable")
                .generation_floor,
            3
        );
    }

    #[cfg(unix)]
    #[test]
    fn stale_failure_backoff_cannot_clobber_an_advanced_generation_floor() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("test directory must be created");
        let path = temp
            .path()
            .canonicalize()
            .expect("test directory must canonicalize");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("test directory permissions must be set");
        let dir = InstallDir::open_validated(&path).expect("test directory must validate");
        let baseline = UpgradeState::default();
        let advanced = UpgradeState {
            generation_floor: 3,
            ..UpgradeState::default()
        };
        write_state(&dir, &advanced).expect("advanced state fixture must persist");

        let stale_backoff = register_failure_backoff(&baseline, 1_000);
        assert!(
            !persist_if_state_unchanged(&dir, &baseline, &stale_backoff)
                .expect("stale failure backoff must safely skip")
        );
        let current = read_state(&dir).expect("advanced state must remain readable");
        assert_eq!(current.generation_floor, 3);
        assert_eq!(current.backoff_not_before, None);
    }

    #[cfg(unix)]
    #[test]
    fn floors_side_file_merges_over_any_baseline_and_never_regresses() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("test directory must be created");
        let path = temp
            .path()
            .canonicalize()
            .expect("test directory must canonicalize");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("test directory permissions must be set");
        let dir = InstallDir::open_validated(&path).expect("test directory must validate");
        // The on-disk state has moved past this attempt's baseline: another
        // process registered a backoff AND advanced the floor to 2.
        let moved = UpgradeState {
            generation_floor: 2,
            backoff_not_before: Some(9_999),
            backoff_seconds: 120,
            ..UpgradeState::default()
        };
        write_state(&dir, &moved).expect("moved state fixture must persist");

        // Recording an accepted floor-3 snapshot needs no baseline match and
        // leaves the concurrent backoff untouched (side file, not the CAS'd
        // main state).
        let accepted = UpgradeState {
            generation_floor: 3,
            ..UpgradeState::default()
        };
        record_acceptance_floors(&dir, &accepted).expect("floor recording must not error");
        let current = read_state(&dir).expect("merged state must be readable");
        assert_eq!(current.generation_floor, 3);
        assert_eq!(current.backoff_not_before, Some(9_999));
        assert_eq!(current.backoff_seconds, 120);

        // A stale lower floor is a no-op.
        let lower = UpgradeState {
            generation_floor: 1,
            ..UpgradeState::default()
        };
        record_acceptance_floors(&dir, &lower).expect("floor recording must not error");
        assert_eq!(
            read_state(&dir)
                .expect("state must stay readable")
                .generation_floor,
            3
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn floors_persist_even_while_the_main_upgrade_lock_is_held() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("test directory must be created");
        let path = temp
            .path()
            .canonicalize()
            .expect("test directory must canonicalize");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("test directory permissions must be set");
        let dir = InstallDir::open_validated(&path).expect("test directory must validate");
        write_state(&dir, &UpgradeState::default()).expect("baseline state must persist");

        // Another process holds (or wedges) the MAIN upgrade lock for the
        // whole duration: floors must still become durable before the call
        // returns, because they go through the independent side-file lock.
        let _main_lock = dir
            .try_lock()
            .expect("lock probe must not error")
            .expect("test must own the main lock first");
        let accepted = UpgradeState {
            generation_floor: 5,
            ..UpgradeState::default()
        };
        merge_acceptance_floors_with_retry(path.clone(), accepted).await;
        assert_eq!(
            read_state(&dir)
                .expect("state must stay readable")
                .generation_floor,
            5,
            "floors must be durable before the call returns, main lock or not"
        );
    }

    #[test]
    fn failure_backoff_carries_accepted_floors_from_the_failed_attempt() {
        // A download failure or budget timeout AFTER manifest acceptance must
        // still advance the floors the manifest proved.
        let expected = UpgradeState {
            generation_floor: 1,
            ..UpgradeState::default()
        };
        let mut accepted = UpgradeState {
            generation_floor: 2,
            ..UpgradeState::default()
        };
        let stable_acc = accepted.channel_state_mut(UpgradeChannel::Stable);
        stable_acc.max_control_revision = 8;
        stable_acc.control_envelope_digest = Some("digest-8".into());
        let with_acceptance = failure_backoff_state(&expected, Some(&accepted), 1_000);
        assert_eq!(with_acceptance.generation_floor, 2);
        let stable_res = with_acceptance.channel_state(UpgradeChannel::Stable);
        assert_eq!(stable_res.max_control_revision, 8);
        assert_eq!(
            stable_res.control_envelope_digest.as_deref(),
            Some("digest-8")
        );
        assert!(with_acceptance.backoff_not_before.is_some());

        // Failures BEFORE acceptance keep the plain baseline behavior.
        let without = failure_backoff_state(&expected, None, 1_000);
        assert_eq!(without.generation_floor, 1);
        assert!(without.backoff_not_before.is_some());
    }

    // ── CH-05b / CH-06 unit tests ────────────────────────────────────────────

    #[test]
    fn orchestrator_commit_fence_isolates_channels_and_enforces_global_generation() {
        let mut current = UpgradeState {
            generation_floor: 2,
            ..UpgradeState::default()
        };
        current
            .channel_state_mut(UpgradeChannel::Stable)
            .max_control_revision = 20;
        current
            .channel_state_mut(UpgradeChannel::Beta)
            .max_control_revision = 5;

        // Higher control_revision on the SAME channel vetoes.
        assert!(is_superseded_by_floors(
            &current,
            UpgradeChannel::Stable,
            2,
            19
        ));
        assert!(is_superseded_by_floors(
            &current,
            UpgradeChannel::Beta,
            2,
            4
        ));
        // Equal control_revision & generation on the SAME channel does NOT veto.
        assert!(!is_superseded_by_floors(
            &current,
            UpgradeChannel::Beta,
            2,
            5
        ));
        // Higher control_revision on Stable (20) does NOT veto Beta (5).
        assert!(!is_superseded_by_floors(
            &current,
            UpgradeChannel::Beta,
            2,
            5
        ));
        // Higher global generation_floor STILL vetoes even when channel rev matches.
        assert!(is_superseded_by_floors(
            &current,
            UpgradeChannel::Beta,
            1,
            5
        ));
    }

    #[test]
    fn auto_upgrade_tracks_configured_channel_only_and_never_allows_downgrade() {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;

        const GOOD_DATE: i64 = 1_782_864_100;
        let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).expect("kp");
        let pk: [u8; 32] = kp.public_key().as_ref().try_into().expect("pk");
        let trust = vec![super::super::trusted_keys::TrustedKey {
            key_id: "test-key-1",
            ed25519_pubkey: pk,
            not_before: 0,
            not_after: 4_102_444_800,
            generation: 1,
        }];

        let sign_env = |channel: UpgradeChannel, version: &str| -> Vec<u8> {
            let artifacts: Vec<_> = Platform::RELEASE_MATRIX
                .iter()
                .map(|p| {
                    let url = match channel {
                        UpgradeChannel::Stable => format!(
                            "https://download.libra.tools/libra/releases/v{version}/libra-{p}"
                        ),
                        UpgradeChannel::Beta => format!(
                            "https://download.libra.tools/libra/releases/beta/v{version}/libra-{p}"
                        ),
                    };
                    serde_json::json!({
                        "platform": p.as_str(),
                        "url": url,
                        "sha256": "a".repeat(64),
                        "size": 1024,
                    })
                })
                .collect();
            let payload = serde_json::json!({
                "channel": channel.as_str(),
                "version": version,
                "control_revision": 5,
                "published_at": "2026-07-01T00:00:00Z",
                "expires_at": "2026-09-29T00:00:00Z",
                "min_key_generation": 1,
                "paused": false,
                "revoked_versions": [],
                "artifacts": artifacts,
            });
            let bytes = serde_json::to_vec(&payload).expect("payload");
            let mut msg = super::super::manifest::SIGNATURE_DOMAIN_PREFIX.to_vec();
            msg.extend_from_slice(&bytes);
            let sig = kp.sign(&msg);
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "payload": base64::engine::general_purpose::STANDARD.encode(&bytes),
                "signatures": [{
                    "key_id": "test-key-1",
                    "signature": base64::engine::general_purpose::STANDARD.encode(sig.as_ref()),
                }],
            }))
            .expect("envelope")
        };

        assert_eq!(
            manifest_url_for(UpgradeChannel::Stable),
            "https://download.libra.tools/libra/releases/stable/manifest-v1.json"
        );
        assert_eq!(
            manifest_url_for(UpgradeChannel::Beta),
            "https://download.libra.tools/libra/releases/beta/manifest-v1.json"
        );

        let state = UpgradeState::default();
        for ch in [UpgradeChannel::Stable, UpgradeChannel::Beta] {
            let dec_ctx = auto_decision_context(
                &state,
                Some(GOOD_DATE),
                GOOD_DATE,
                &trust,
                Platform::LinuxAmd64,
                ReleaseVersion(2, 0, 0),
                "2026-07-17T00:00:00Z",
                ch,
            );
            assert_eq!(dec_ctx.expected_channel, ch);
            assert_eq!(dec_ctx.installed_channel, ch);
            assert!(!dec_ctx.allow_downgrade);

            // Equal and older versions on the tracked channel must skip (never downgrade).
            for ver in ["2.0.0", "1.9.0"] {
                let env = sign_env(ch, ver);
                assert!(matches!(
                    decide_from_envelope(&dec_ctx, &env).expect("valid"),
                    UpgradeDecision::Skip {
                        reason: super::super::flow::SkipReason::NotNewer { .. },
                        ..
                    }
                ));
            }
            // Cross-channel envelope fails closed.
            let other = match ch {
                UpgradeChannel::Stable => UpgradeChannel::Beta,
                UpgradeChannel::Beta => UpgradeChannel::Stable,
            };
            let wrong_env = sign_env(other, "2.1.0");
            assert!(decide_from_envelope(&dec_ctx, &wrong_env).is_err());

            // Strictly newer on the tracked channel installs with matching marker channel.
            let newer_env = sign_env(ch, "2.1.0");
            let UpgradeDecision::Install(plan) =
                decide_from_envelope(&dec_ctx, &newer_env).expect("newer installs")
            else {
                panic!("expected Install for newer {ch}");
            };
            assert_eq!(plan.channel, ch);
            assert_eq!(plan.marker.channel, Some(ch));
        }
    }

    #[cfg(unix)]
    fn make_signed_envelope(
        channel: UpgradeChannel,
        version: &str,
        control_revision: u64,
        candidate_bytes: &[u8],
    ) -> (Vec<u8>, Vec<super::super::trusted_keys::TrustedKey>) {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;
        use sha2::Digest as _;

        let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).expect("kp");
        let pk: [u8; 32] = kp.public_key().as_ref().try_into().expect("pk");
        let trust = vec![super::super::trusted_keys::TrustedKey {
            key_id: "test-key-1",
            ed25519_pubkey: pk,
            not_before: 0,
            not_after: 4_102_444_800,
            generation: 1,
        }];
        let sha = hex::encode(sha2::Sha256::digest(candidate_bytes));
        let size = candidate_bytes.len() as u64;
        let artifacts: Vec<_> = Platform::RELEASE_MATRIX
            .iter()
            .map(|p| {
                let url = match channel {
                    UpgradeChannel::Stable => {
                        format!("https://download.libra.tools/libra/releases/v{version}/libra-{p}")
                    }
                    UpgradeChannel::Beta => format!(
                        "https://download.libra.tools/libra/releases/beta/v{version}/libra-{p}"
                    ),
                };
                serde_json::json!({
                    "platform": p.as_str(),
                    "url": url,
                    "sha256": sha,
                    "size": size,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "channel": channel.as_str(),
            "version": version,
            "control_revision": control_revision,
            "published_at": "2026-07-01T00:00:00Z",
            "expires_at": "2026-09-29T00:00:00Z",
            "min_key_generation": 1,
            "paused": false,
            "revoked_versions": [],
            "artifacts": artifacts,
        });
        let payload_bytes = serde_json::to_vec(&payload).expect("payload");
        let mut msg = super::super::manifest::SIGNATURE_DOMAIN_PREFIX.to_vec();
        msg.extend_from_slice(&payload_bytes);
        let sig = kp.sign(&msg);
        let env = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "payload": base64::engine::general_purpose::STANDARD.encode(&payload_bytes),
            "signatures": [{
                "key_id": "test-key-1",
                "signature": base64::engine::general_purpose::STANDARD.encode(sig.as_ref()),
            }],
        }))
        .expect("envelope");
        (env, trust)
    }

    #[cfg(unix)]
    fn seed_official_dir(
        platform: Platform,
        channel: Option<UpgradeChannel>,
        target_bytes: &[u8],
    ) -> (tempfile::TempDir, InstallContext) {
        use std::os::unix::fs::PermissionsExt;

        use sha2::Digest as _;

        let guard = tempfile::tempdir().expect("tempdir");
        let root = guard.path().canonicalize().expect("canonicalize");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let dir = InstallDir::open_validated(&root).expect("validated");
        dir.write_file_atomic(TARGET_BINARY_NAME, target_bytes, 0o755)
            .expect("write target");
        let marker = super::super::marker::InstallMarker {
            schema_version: 1,
            installed_at: "2026-07-17T00:00:00Z".into(),
            install_source: super::super::marker::OFFICIAL_INSTALL_SOURCE.into(),
            platform: platform.as_str().into(),
            version: env!("CARGO_PKG_VERSION").into(),
            sha256: hex::encode(sha2::Sha256::digest(target_bytes)),
            size: target_bytes.len() as u64,
            manifest_key_id: "test-key-1".into(),
            channel,
        };
        super::super::marker::write_marker(&dir, &marker).expect("write marker");
        (
            guard,
            InstallContext {
                dir,
                dir_path: root,
                platform,
            },
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn manual_channel_switch_persists_settings_only_after_probe_and_commit_succeed() {
        const GOOD_DATE: i64 = 1_782_864_100;
        let home = tempfile::tempdir().expect("home tempdir");
        let _env =
            crate::utils::test::ScopedEnvVar::set(super::super::home::LIBRA_HOME_ENV, home.path());
        // Start with upgrade.mode=manual and upgrade.channel=stable.
        super::super::settings::write_mode(UpgradeMode::Manual).expect("write mode");
        super::super::settings::write_channel(UpgradeChannel::Stable).expect("write channel");

        let old_bin = b"#!/bin/sh\nexit 0\n";
        let new_bin = b"#!/bin/sh\n# beta binary\nexit 0\n";
        let (_guard, ctx) =
            seed_official_dir(Platform::LinuxAmd64, Some(UpgradeChannel::Stable), old_bin);
        let root = ctx.dir_path.clone();
        // Same-tag cross-channel switch: target version == running version.
        let same_ver = env!("CARGO_PKG_VERSION");
        let (beta_env, trust) = make_signed_envelope(UpgradeChannel::Beta, same_ver, 3, new_bin);

        let outcome = manual_check_with_envelope(
            ctx,
            &beta_env,
            Some(GOOD_DATE),
            GOOD_DATE,
            &trust,
            UpgradeChannel::Beta,
            true,
            false,
        )
        .await
        .expect("cross-channel same-version switch must be offered");
        let ManualCheckOutcome::Available(upgrade) = outcome else {
            panic!("expected Available");
        };
        assert_eq!(upgrade.installed_channel(), UpgradeChannel::Stable);
        assert_eq!(upgrade.target_channel(), UpgradeChannel::Beta);
        assert!(upgrade.is_channel_switch());
        assert!(!upgrade.is_downgrade());

        // BEFORE install completes, settings.json must STILL be stable!
        assert_eq!(
            super::super::settings::read_channel().expect("read channel"),
            Some(UpgradeChannel::Stable)
        );

        let report = upgrade
            .install_from_envelope(
                &beta_env,
                Some(GOOD_DATE),
                GOOD_DATE,
                &trust,
                CandidateSource::Injected(new_bin.to_vec()),
            )
            .await
            .expect("install succeeds");
        assert_eq!(
            report,
            ManualInstallReport::Installed(ReleaseVersion::parse(same_ver).unwrap())
        );

        // AFTER atomic swap + post-probe commit succeed, settings.json is beta
        // (preserving mode=manual) and InstallMarker.channel is Some(Beta).
        assert_eq!(
            super::super::settings::read_mode().expect("read mode"),
            Some(UpgradeMode::Manual)
        );
        assert_eq!(
            super::super::settings::read_channel().expect("read channel"),
            Some(UpgradeChannel::Beta)
        );
        let dir = InstallDir::open_validated(&root).expect("reopen dir");
        let marker = official_marker_for_target(&dir, Platform::LinuxAmd64.as_str())
            .expect("marker valid")
            .expect("official");
        assert_eq!(marker.channel, Some(UpgradeChannel::Beta));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn manual_channel_switch_preserves_settings_on_verify_pre_probe_and_post_probe_failure() {
        const GOOD_DATE: i64 = 1_782_864_100;
        let home = tempfile::tempdir().expect("home tempdir");
        let _env =
            crate::utils::test::ScopedEnvVar::set(super::super::home::LIBRA_HOME_ENV, home.path());
        super::super::settings::write_mode(UpgradeMode::Auto).expect("write mode");
        super::super::settings::write_channel(UpgradeChannel::Stable).expect("write channel");

        let old_bin = b"#!/bin/sh\nexit 0\n";
        let same_ver = env!("CARGO_PKG_VERSION");

        // (a) Verification failure during install_from_envelope (cross-channel replay):
        //     settings.json stays stable.
        {
            let (_guard, ctx) =
                seed_official_dir(Platform::LinuxAmd64, Some(UpgradeChannel::Stable), old_bin);
            let (beta_env, trust) =
                make_signed_envelope(UpgradeChannel::Beta, same_ver, 3, old_bin);
            let (stable_env, _) =
                make_signed_envelope(UpgradeChannel::Stable, same_ver, 4, old_bin);
            let ManualCheckOutcome::Available(upgrade) = manual_check_with_envelope(
                ctx,
                &beta_env,
                Some(GOOD_DATE),
                GOOD_DATE,
                &trust,
                UpgradeChannel::Beta,
                true,
                false,
            )
            .await
            .expect("check ok") else {
                panic!("expected Available");
            };
            // Re-fetch returns a stable envelope when beta was expected -> verify error.
            assert!(
                upgrade
                    .install_from_envelope(
                        &stable_env,
                        Some(GOOD_DATE),
                        GOOD_DATE,
                        &trust,
                        CandidateSource::Injected(old_bin.to_vec()),
                    )
                    .await
                    .is_err()
            );
            assert_eq!(
                super::super::settings::read_channel().expect("read"),
                Some(UpgradeChannel::Stable)
            );
        }

        // (b) Pre-install probe failure -> NotApplied, settings.json stays stable.
        {
            let failing_pre = b"#!/bin/sh\nexit 1\n";
            let (_guard, ctx) =
                seed_official_dir(Platform::LinuxAmd64, Some(UpgradeChannel::Stable), old_bin);
            let (beta_env, trust) =
                make_signed_envelope(UpgradeChannel::Beta, same_ver, 3, failing_pre);
            let ManualCheckOutcome::Available(upgrade) = manual_check_with_envelope(
                ctx,
                &beta_env,
                Some(GOOD_DATE),
                GOOD_DATE,
                &trust,
                UpgradeChannel::Beta,
                true,
                false,
            )
            .await
            .expect("check ok") else {
                panic!("expected Available");
            };
            let report = upgrade
                .install_from_envelope(
                    &beta_env,
                    Some(GOOD_DATE),
                    GOOD_DATE,
                    &trust,
                    CandidateSource::Injected(failing_pre.to_vec()),
                )
                .await
                .expect("pre-probe failure maps to NotApplied");
            assert_eq!(report, ManualInstallReport::NotApplied);
            assert_eq!(
                super::super::settings::read_channel().expect("read"),
                Some(UpgradeChannel::Stable)
            );
        }

        // (c) Post-install probe failure -> RolledBack (binary & marker restored),
        //     settings.json stays stable!
        {
            // Passes pre-install probe ($3 = "pre-install"), fails post-install ($3 = "post-install").
            let failing_post =
                b"#!/bin/sh\nif [ \"$3\" = \"post-install\" ]; then exit 1; fi\nexit 0\n";
            let (_guard, ctx) =
                seed_official_dir(Platform::LinuxAmd64, Some(UpgradeChannel::Stable), old_bin);
            let root = ctx.dir_path.clone();
            let (beta_env, trust) =
                make_signed_envelope(UpgradeChannel::Beta, same_ver, 3, failing_post);
            let ManualCheckOutcome::Available(upgrade) = manual_check_with_envelope(
                ctx,
                &beta_env,
                Some(GOOD_DATE),
                GOOD_DATE,
                &trust,
                UpgradeChannel::Beta,
                true,
                false,
            )
            .await
            .expect("check ok") else {
                panic!("expected Available");
            };
            let report = upgrade
                .install_from_envelope(
                    &beta_env,
                    Some(GOOD_DATE),
                    GOOD_DATE,
                    &trust,
                    CandidateSource::Injected(failing_post.to_vec()),
                )
                .await
                .expect("post-probe failure maps to RolledBack");
            assert_eq!(report, ManualInstallReport::RolledBack);
            assert_eq!(
                super::super::settings::read_channel().expect("read"),
                Some(UpgradeChannel::Stable),
                "settings.json channel must remain unchanged on rollback"
            );
            assert_eq!(
                super::super::settings::read_mode().expect("read mode"),
                Some(UpgradeMode::Auto)
            );
            let dir = InstallDir::open_validated(&root).expect("reopen");
            assert_eq!(
                dir.read_file(TARGET_BINARY_NAME).expect("read").as_deref(),
                Some(&old_bin[..])
            );
            let restored_marker = official_marker_for_target(&dir, Platform::LinuxAmd64.as_str())
                .expect("marker valid")
                .expect("official");
            assert_eq!(restored_marker.channel, Some(UpgradeChannel::Stable));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manual_check_rejects_cross_channel_downgrade_unless_allowed_and_persists_floors() {
        const GOOD_DATE: i64 = 1_782_864_100;
        let old_bin = b"#!/bin/sh\nexit 0\n";
        let (_guard, ctx) =
            seed_official_dir(Platform::LinuxAmd64, Some(UpgradeChannel::Stable), old_bin);
        let root = ctx.dir_path.clone();
        // Version 0.0.1 is strictly older than CARGO_PKG_VERSION.
        let (beta_older_env, trust) =
            make_signed_envelope(UpgradeChannel::Beta, "0.0.1", 6, old_bin);

        // allow_downgrade = false -> fail-closed error, AND verified beta control floor persisted.
        let err = manual_check_with_envelope(
            ctx,
            &beta_older_env,
            Some(GOOD_DATE),
            GOOD_DATE,
            &trust,
            UpgradeChannel::Beta,
            true,
            false,
        )
        .await
        .err()
        .expect("cross-channel downgrade without allow_downgrade must error");
        assert!(matches!(
            err,
            ManualUpgradeError::CrossChannelDowngradeBlocked {
                installed_channel: UpgradeChannel::Stable,
                target_channel: UpgradeChannel::Beta,
                manifest: ReleaseVersion(0, 0, 1),
                ..
            }
        ));
        let dir = InstallDir::open_validated(&root).expect("reopen");
        let state = read_state(&dir).expect("read state");
        assert_eq!(
            state
                .channel_state(UpgradeChannel::Beta)
                .max_control_revision,
            6,
            "verified control-plane floors must still be persisted on downgrade rejection"
        );

        // allow_downgrade = true -> succeeds and flags `is_downgrade() == true`.
        let ctx2 = InstallContext {
            dir,
            dir_path: root,
            platform: Platform::LinuxAmd64,
        };
        let ManualCheckOutcome::Available(upgrade) = manual_check_with_envelope(
            ctx2,
            &beta_older_env,
            Some(GOOD_DATE),
            GOOD_DATE,
            &trust,
            UpgradeChannel::Beta,
            true,
            true,
        )
        .await
        .expect("allow_downgrade=true must permit cross-channel downgrade") else {
            panic!("expected Available");
        };
        assert!(upgrade.is_channel_switch());
        assert!(upgrade.is_downgrade());
        assert_eq!(upgrade.latest(), ReleaseVersion(0, 0, 1));
        assert_eq!(upgrade.target_channel(), UpgradeChannel::Beta);
    }
}
