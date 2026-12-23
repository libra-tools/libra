//! Anti-rollback / control state and time policy (plan-20260714 §A.6 时间/
//! 缓存/节流, §A.7 first bullet).
//!
//! The state file records everything that must survive across upgrade
//! cycles so a replayed or rolled-back manifest can never install:
//!
//! - `max_seen`: highest accepted release version — lower versions are
//!   rejected, the SAME version must carry identical artifact identities;
//! - `max_control_revision` + the envelope digest accepted at that
//!   revision — a lower revision is always rejected, an equal revision is
//!   accepted only byte-identical (digest match), so a pre-revocation
//!   envelope cannot be replayed after a revocation was seen;
//! - `generation_floor`: highest accepted manifest `min_key_generation` — a
//!   later manifest can neither lower that policy floor nor use a signer
//!   generation below it;
//! - `trusted_time_floor`: monotone time floor advanced ONLY in the same
//!   atomic write as a fully validated acceptance (§A.6: invalid envelopes
//!   or bogus future `Date` headers must never poison time state);
//! - success cooldown and failure backoff for online-check throttling.
//!
//! All decision logic here is PURE (explicit clock inputs); the durable
//! read/write is a small serialization layer using the validated install
//! directory's fd-relative atomic-write + `0600` operations (§A.5).

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    lock::{InstallDir, InstallDirError},
    manifest::{ReleaseVersion, VerifiedManifest},
    settings::UpgradeChannel,
};

/// State file schema version written by this binary (v2: per-channel control
/// slots under `channels` + top-level global floors and throttle fields; v1
/// single-slot files migrate seamlessly into `channels["stable"]`).
pub const STATE_SCHEMA_VERSION: u32 = 2;

/// State file name inside the install directory (regular file, `0600`,
/// no-follow discipline enforced by the locked accessors of §A.5).
pub const STATE_FILE_NAME: &str = ".libra-upgrade-state.json";

/// Monotone acceptance-floors side file. Written under its own micro-lock
/// (never the main upgrade lock) so an accepted manifest's floors can be
/// made durable even while an install holds the main lock; `read_state`
/// folds it into every read.
pub const FLOORS_FILE_NAME: &str = ".libra-upgrade-floors.json";

/// Grace applied around the HTTPS `Date` and the local clock (§A.6: 300 s).
pub const TIME_SLACK_SECONDS: i64 = 300;

/// Success cooldown base (§A.6: 15 min) and its jitter bound (0..120 s).
pub const SUCCESS_COOLDOWN_SECONDS: i64 = 15 * 60;
pub const SUCCESS_COOLDOWN_JITTER_SECONDS: i64 = 120;

/// Ceiling of the valid cooldown window relative to the floor (§A.6: 17 min
/// worst-case propagation delay for pause/revocation).
pub const MAX_COOLDOWN_AHEAD_SECONDS: i64 = 17 * 60;

/// How far the local clock may run ahead of the floor before the cooldown is
/// distrusted (§A.6: 24 h).
pub const MAX_LOCAL_AHEAD_SECONDS: i64 = 24 * 60 * 60;

/// Failure backoff cap (§A.6: 1 h).
pub const MAX_BACKOFF_SECONDS: i64 = 60 * 60;

/// Identity of an accepted artifact for one platform (§A.7: same version ⇒
/// identical identity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactIdentity {
    /// Lowercase 64-hex sha256.
    pub sha256: String,
    pub size: u64,
}

/// Per-channel anti-rollback and control-plane state (ADR-CH-03).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelControlState {
    /// Highest accepted release version in this channel, as its canonical `X.Y.Z` string.
    #[serde(default)]
    pub max_seen: Option<String>,
    /// Artifact identity per platform id, recorded at `max_seen` for this channel.
    #[serde(default)]
    pub artifact_identity: BTreeMap<String, ArtifactIdentity>,
    /// Highest accepted control revision in this channel.
    #[serde(default)]
    pub max_control_revision: u64,
    /// Hex sha256 of the payload accepted at `max_control_revision` in this channel.
    #[serde(default)]
    pub control_envelope_digest: Option<String>,
}

impl ChannelControlState {
    fn is_empty(&self) -> bool {
        self.max_seen.is_none()
            && self.artifact_identity.is_empty()
            && self.max_control_revision == 0
            && self.control_envelope_digest.is_none()
    }
}

static EMPTY_CHANNEL_STATE: ChannelControlState = ChannelControlState {
    max_seen: None,
    artifact_identity: BTreeMap::new(),
    max_control_revision: 0,
    control_envelope_digest: None,
};

/// Durable anti-rollback / control / throttle state (v2 schema, ADR-CH-03).
///
/// Global security floors (`generation_floor`, `trusted_time_floor`) and
/// check-throttling fields (`next_success_check_not_before`,
/// `backoff_not_before`, `backoff_seconds`) live at top level and apply across
/// all channels. Channel-specific anti-rollback state (`max_seen`,
/// `artifact_identity`, `max_control_revision`, `control_envelope_digest`) is
/// isolated per channel under `channels["stable"]` / `channels["beta"]`.
///
/// Legacy v1 single-slot JSON files deserialize seamlessly through
/// `UpgradeStateWire` and migrate their flat control fields into
/// `channels["stable"]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "UpgradeStateWire")]
pub struct UpgradeState {
    pub schema_version: u32,
    /// Per-channel anti-rollback / control-plane slots keyed by canonical
    /// channel name (`"stable"`, `"beta"`).
    pub channels: BTreeMap<String, ChannelControlState>,
    /// Highest accepted manifest `min_key_generation`. Globally monotone across
    /// all channels; defaults to zero when reading a state file written before
    /// this field existed, preserving the prior fail-closed key-policy baseline.
    pub generation_floor: u32,
    /// Monotone trusted time floor (unix seconds), shared across all channels.
    pub trusted_time_floor: i64,
    /// Cross-process success cooldown (unix seconds).
    pub next_success_check_not_before: Option<i64>,
    /// Failure backoff: do not retry before this instant (unix seconds).
    pub backoff_not_before: Option<i64>,
    /// Last applied backoff duration in seconds (doubles up to the cap).
    pub backoff_seconds: i64,
}

impl Default for UpgradeState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            channels: BTreeMap::new(),
            generation_floor: 0,
            trusted_time_floor: 0,
            next_success_check_not_before: None,
            backoff_not_before: None,
            backoff_seconds: 0,
        }
    }
}

impl UpgradeState {
    /// Return the control-plane slot for `channel`, or an empty default slot
    /// when no manifest has been accepted for that channel yet.
    pub fn channel_state(&self, channel: UpgradeChannel) -> &ChannelControlState {
        self.channels
            .get(channel.as_str())
            .unwrap_or(&EMPTY_CHANNEL_STATE)
    }

    /// Return a mutable reference to the control-plane slot for `channel`,
    /// inserting an empty slot if absent.
    pub fn channel_state_mut(&mut self, channel: UpgradeChannel) -> &mut ChannelControlState {
        self.channels
            .entry(channel.as_str().to_string())
            .or_default()
    }
}

/// Wire deserialization helper accepting both v1 (flat single-slot) and v2
/// (per-channel `channels` map) state/floors JSON documents.
#[derive(Deserialize)]
struct UpgradeStateWire {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    channels: BTreeMap<String, ChannelControlState>,
    // Legacy v1 flat fields (migrated into `channels["stable"]` on load).
    #[serde(default)]
    max_seen: Option<String>,
    #[serde(default)]
    artifact_identity: BTreeMap<String, ArtifactIdentity>,
    #[serde(default)]
    max_control_revision: u64,
    #[serde(default)]
    control_envelope_digest: Option<String>,
    // Global floors and throttle fields (preserved verbatim across v1→v2).
    #[serde(default)]
    generation_floor: u32,
    #[serde(default)]
    trusted_time_floor: i64,
    #[serde(default)]
    next_success_check_not_before: Option<i64>,
    #[serde(default)]
    backoff_not_before: Option<i64>,
    #[serde(default)]
    backoff_seconds: i64,
}

impl From<UpgradeStateWire> for UpgradeState {
    fn from(wire: UpgradeStateWire) -> Self {
        let mut channels = wire.channels;
        let legacy_stable = ChannelControlState {
            max_seen: wire.max_seen,
            artifact_identity: wire.artifact_identity,
            max_control_revision: wire.max_control_revision,
            control_envelope_digest: wire.control_envelope_digest,
        };
        if !legacy_stable.is_empty() {
            let key = UpgradeChannel::Stable.as_str().to_string();
            let merged = match channels.get(&key) {
                Some(existing) => merge_channel_control_state(existing, &legacy_stable),
                None => legacy_stable,
            };
            channels.insert(key, merged);
        }
        Self {
            schema_version: wire.schema_version.max(STATE_SCHEMA_VERSION),
            channels,
            generation_floor: wire.generation_floor,
            trusted_time_floor: wire.trusted_time_floor,
            next_success_check_not_before: wire.next_success_check_not_before,
            backoff_not_before: wire.backoff_not_before,
            backoff_seconds: wire.backoff_seconds,
        }
    }
}

/// Why a manifest was rejected against the persisted state. None of these
/// may mutate the state file (§A.6/§A.7).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StateRejection {
    #[error("manifest control_revision {offered} is below the accepted {accepted}")]
    ControlRevisionRollback { offered: u64, accepted: u64 },
    #[error(
        "manifest control_revision {revision} was already accepted with a \
         different payload (digest mismatch)"
    )]
    ControlRevisionForked { revision: u64 },
    #[error(
        "manifest min_key_generation {offered} is below the persisted generation floor {floor}"
    )]
    GenerationFloorRollback { offered: u32, floor: u32 },
    #[error(
        "manifest signer key '{key_id}' generation {offered} is below the persisted generation floor {floor}"
    )]
    SignerGenerationBelowFloor {
        key_id: String,
        offered: u32,
        floor: u32,
    },
    #[error("manifest version {offered} is below the accepted {accepted}")]
    VersionRollback {
        offered: ReleaseVersion,
        accepted: ReleaseVersion,
    },
    #[error(
        "artifact identity for platform '{platform}' changed for already-seen version {version}"
    )]
    ArtifactIdentityChanged {
        platform: String,
        version: ReleaseVersion,
    },
    #[error("manifest response carried no usable HTTPS Date header")]
    MissingHttpsDate,
    #[error(
        "HTTPS Date {https_date} is outside the manifest lifetime \
         [published_at-{TIME_SLACK_SECONDS}s, expires_at) = [{lower}, {upper})"
    )]
    HttpsDateOutsideLifetime {
        https_date: i64,
        lower: i64,
        upper: i64,
    },
    #[error("manifest is expired (effective_now {effective_now} >= expires_at {expires_at})")]
    Expired { effective_now: i64, expires_at: i64 },
}

/// Outcome of a successful evaluation: the state to persist atomically in
/// the SAME write as the acceptance (§A.6 时间: floor advances only here).
#[derive(Debug)]
pub struct AcceptedManifest {
    pub new_state: UpgradeState,
    /// `max(local_wall_clock, trusted_time_floor, https_date)` at acceptance.
    pub effective_now: i64,
}

/// Evaluate a verified manifest against the persisted state (pure; §A.6/§A.7
/// order — every check happens before any state write).
///
/// # Arguments
/// * `state` - current durable state (default for a fresh install dir).
/// * `manifest` - output of `verify_envelope_bytes` (crypto + semantics done).
/// * `https_date` - parsed HTTPS `Date` of the round that fetched it.
/// * `local_now` - local wall clock (unix seconds).
pub fn evaluate_manifest(
    state: &UpgradeState,
    manifest: &VerifiedManifest,
    https_date: Option<i64>,
    local_now: i64,
) -> Result<AcceptedManifest, StateRejection> {
    let channel_state = state.channel_state(manifest.channel);

    // Control-plane anti-rollback first (§A.7, isolated per channel per
    // ADR-CH-03): `<` always rejected, `==` only byte-identical, `>` accepts
    // renewals/emergency control.
    let digest_hex = hex::encode(manifest.payload_digest);
    if manifest.control_revision < channel_state.max_control_revision {
        return Err(StateRejection::ControlRevisionRollback {
            offered: manifest.control_revision,
            accepted: channel_state.max_control_revision,
        });
    }
    if manifest.control_revision == channel_state.max_control_revision
        && channel_state.control_envelope_digest.is_some()
        && channel_state.control_envelope_digest.as_deref() != Some(digest_hex.as_str())
    {
        return Err(StateRejection::ControlRevisionForked {
            revision: manifest.control_revision,
        });
    }

    // A signed manifest can raise the key-generation policy, but can never
    // lower the policy that a previous accepted manifest established on ANY
    // channel (globally monotone). The flow filters candidate signing keys
    // against this same persisted floor before calling this function.
    if manifest.min_key_generation < state.generation_floor {
        return Err(StateRejection::GenerationFloorRollback {
            offered: manifest.min_key_generation,
            floor: state.generation_floor,
        });
    }

    // Version anti-rollback (§A.7, isolated per channel per ADR-CH-03): `<`
    // rejected; `==` requires identical artifact identity per platform within
    // the same channel.
    if let Some(max_seen) = channel_state
        .max_seen
        .as_deref()
        .and_then(ReleaseVersion::parse)
    {
        if manifest.version < max_seen {
            return Err(StateRejection::VersionRollback {
                offered: manifest.version,
                accepted: max_seen,
            });
        }
        if manifest.version == max_seen {
            for artifact in &manifest.artifacts {
                if let Some(recorded) = channel_state
                    .artifact_identity
                    .get(artifact.platform.as_str())
                    && (recorded.sha256 != artifact.sha256 || recorded.size != artifact.size)
                {
                    return Err(StateRejection::ArtifactIdentityChanged {
                        platform: artifact.platform.to_string(),
                        version: manifest.version,
                    });
                }
            }
        }
    }

    // Time policy (§A.6 时间): the HTTPS Date is required and must fall
    // inside the manifest lifetime; expiry uses the trusted effective clock
    // (globally monotone across all channels).
    let https_date = https_date.ok_or(StateRejection::MissingHttpsDate)?;
    let lower = manifest.published_at - TIME_SLACK_SECONDS;
    if https_date < lower || https_date >= manifest.expires_at {
        return Err(StateRejection::HttpsDateOutsideLifetime {
            https_date,
            lower,
            upper: manifest.expires_at,
        });
    }
    let effective_now = local_now.max(state.trusted_time_floor).max(https_date);
    if effective_now >= manifest.expires_at {
        return Err(StateRejection::Expired {
            effective_now,
            expires_at: manifest.expires_at,
        });
    }

    // Acceptance: global floors, channel anti-rollback slot and the success
    // cooldown all advance in ONE durable write (performed by the caller under
    // the lock).
    let mut new_state = state.clone();
    new_state.schema_version = STATE_SCHEMA_VERSION;
    new_state.generation_floor = state.generation_floor.max(manifest.min_key_generation);
    new_state.trusted_time_floor = state
        .trusted_time_floor
        .max(manifest.published_at)
        .max(https_date);
    let previous_max = channel_state
        .max_seen
        .as_deref()
        .and_then(ReleaseVersion::parse);
    let slot = new_state.channel_state_mut(manifest.channel);
    slot.max_control_revision = manifest.control_revision;
    slot.control_envelope_digest = Some(digest_hex);
    if previous_max.is_none_or(|m| manifest.version >= m) {
        if previous_max.is_some_and(|m| manifest.version > m) {
            slot.artifact_identity.clear();
        }
        slot.max_seen = Some(manifest.version.to_string());
        for artifact in &manifest.artifacts {
            slot.artifact_identity.insert(
                artifact.platform.as_str().to_string(),
                ArtifactIdentity {
                    sha256: artifact.sha256.clone(),
                    size: artifact.size,
                },
            );
        }
    }
    new_state.next_success_check_not_before = Some(
        https_date + SUCCESS_COOLDOWN_SECONDS + deterministic_jitter(&manifest.payload_digest),
    );
    new_state.backoff_not_before = None;
    new_state.backoff_seconds = 0;
    Ok(AcceptedManifest {
        new_state,
        effective_now,
    })
}

/// Deterministic jitter in `[0, 120)` seconds derived from the payload
/// digest (§A.6: `deterministic_jitter(0..120s)` — no wall-clock or RNG
/// input, so retries and concurrent processes agree).
fn deterministic_jitter(payload_digest: &[u8; 32]) -> i64 {
    let mut acc = [0u8; 8];
    acc.copy_from_slice(&payload_digest[..8]);
    (u64::from_be_bytes(acc) % SUCCESS_COOLDOWN_JITTER_SECONDS as u64) as i64
}

/// Whether the cached success cooldown allows SKIPPING the online check
/// (§A.6 缓存/节流). The cooldown can only ever skip a CHECK — installs and
/// candidate reuse must revalidate online in-process regardless.
pub fn cooldown_permits_skip(state: &UpgradeState, local_now: i64) -> bool {
    let Some(not_before) = state.next_success_check_not_before else {
        return false;
    };
    let floor = state.trusted_time_floor;
    // Local clock outside the trusted window → distrust the cooldown.
    if local_now < floor - TIME_SLACK_SECONDS || local_now > floor + MAX_LOCAL_AHEAD_SECONDS {
        return false;
    }
    // Cooldown outside its legal window relative to the floor → distrust.
    if not_before < floor || not_before > floor + MAX_COOLDOWN_AHEAD_SECONDS {
        return false;
    }
    local_now < not_before
}

/// Whether cached/candidate artifacts may be INSTALLED without an online
/// refresh: never when the local clock sits more than the slack below the
/// floor (§A.6: 本地低于 floor 超 300s 时禁止 cache 安装并强制在线刷新).
pub fn local_clock_permits_cached_install(state: &UpgradeState, local_now: i64) -> bool {
    local_now >= state.trusted_time_floor - TIME_SLACK_SECONDS
}

fn max_opt_i64(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Monotone upper-bound merge of one channel's control-plane slot.
fn merge_channel_control_state(
    current: &ChannelControlState,
    accepted: &ChannelControlState,
) -> ChannelControlState {
    let mut slot = current.clone();
    if accepted.max_control_revision > slot.max_control_revision {
        slot.max_control_revision = accepted.max_control_revision;
        slot.control_envelope_digest = accepted.control_envelope_digest.clone();
    } else if accepted.max_control_revision == slot.max_control_revision
        && slot.control_envelope_digest.is_none()
        && accepted.control_envelope_digest.is_some()
    {
        // Revision-equal (notably revision 0, which is also the default):
        // a recorded digest must survive the merge, otherwise a different
        // same-revision payload would bypass the fork check.
        slot.control_envelope_digest = accepted.control_envelope_digest.clone();
    }
    let current_max = slot.max_seen.as_deref().and_then(ReleaseVersion::parse);
    let accepted_max = accepted.max_seen.as_deref().and_then(ReleaseVersion::parse);
    match (current_max, accepted_max) {
        (None, Some(_)) => {
            slot.max_seen = accepted.max_seen.clone();
            slot.artifact_identity = accepted.artifact_identity.clone();
        }
        (Some(current_version), Some(accepted_version)) => {
            if accepted_version > current_version {
                slot.max_seen = accepted.max_seen.clone();
                slot.artifact_identity = accepted.artifact_identity.clone();
            } else if accepted_version == current_version {
                // Same version: fill identities the current state is missing,
                // but never replace ones it already pinned.
                for (platform, identity) in &accepted.artifact_identity {
                    slot.artifact_identity
                        .entry(platform.clone())
                        .or_insert_with(|| identity.clone());
                }
            }
        }
        (_, None) => {}
    }
    slot
}

/// Merge every monotone advance from an `accepted` snapshot onto `current`:
/// global floors (`generation_floor`, `trusted_time_floor`), throttle upper
/// bounds (`next_success_check_not_before`, `backoff_not_before`,
/// `backoff_seconds`), and every per-channel control slot independently.
///
/// Used when the install of a cryptographically ACCEPTED manifest fails
/// (pre-probe failure, post-probe rollback, aborted fresh install) and when
/// folding `.libra-upgrade-floors.json` into `.libra-upgrade-state.json`.
pub fn merge_acceptance_floors(current: &UpgradeState, accepted: &UpgradeState) -> UpgradeState {
    let mut state = current.clone();
    state.schema_version = STATE_SCHEMA_VERSION;
    state.generation_floor = state.generation_floor.max(accepted.generation_floor);
    state.trusted_time_floor = state.trusted_time_floor.max(accepted.trusted_time_floor);
    state.next_success_check_not_before = max_opt_i64(
        state.next_success_check_not_before,
        accepted.next_success_check_not_before,
    );
    state.backoff_not_before = max_opt_i64(state.backoff_not_before, accepted.backoff_not_before);
    state.backoff_seconds = state.backoff_seconds.max(accepted.backoff_seconds);

    for (channel_name, accepted_slot) in &accepted.channels {
        if accepted_slot.is_empty() {
            continue;
        }
        let merged = match state.channels.get(channel_name) {
            Some(existing) => merge_channel_control_state(existing, accepted_slot),
            None => accepted_slot.clone(),
        };
        state.channels.insert(channel_name.clone(), merged);
    }
    state
}

/// Next failure backoff (§A.6: doubling, capped at 1 h, using the same
/// trusted upper bound for sanity). Returns the state to persist.
pub fn register_failure_backoff(state: &UpgradeState, local_now: i64) -> UpgradeState {
    let mut new_state = state.clone();
    new_state.schema_version = STATE_SCHEMA_VERSION;
    let next = if state.backoff_seconds <= 0 {
        60
    } else {
        (state.backoff_seconds * 2).min(MAX_BACKOFF_SECONDS)
    };
    new_state.backoff_seconds = next;
    new_state.backoff_not_before = Some(local_now + next);
    new_state
}

/// Whether the failure backoff currently defers an online attempt.
pub fn backoff_defers(state: &UpgradeState, local_now: i64) -> bool {
    match state.backoff_not_before {
        // The same trusted bound as the cooldown: a backoff absurdly far in
        // the future (clock damage) is ignored rather than wedging checks.
        Some(not_before) => not_before - local_now <= MAX_BACKOFF_SECONDS && local_now < not_before,
        None => false,
    }
}

/// Failures of the durable state layer.
#[derive(Debug, thiserror::Error)]
pub enum StateStoreError {
    #[error("cannot read upgrade state at {path}: {source}")]
    Unreadable {
        path: PathBuf,
        #[source]
        source: InstallDirError,
    },
    /// Corrupt anti-rollback state is FATAL for the upgrade cycle: silently
    /// resetting it would erase the rollback/replay protections, so the
    /// caller must skip upgrading and surface a warning instead (§A.7).
    #[error(
        "upgrade state file {path} is corrupt: {detail}; refusing to upgrade \
         (delete the file only if you understand this discards anti-rollback history)"
    )]
    Corrupt { path: PathBuf, detail: String },
    #[error("cannot write upgrade state at {path}: {source}")]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: InstallDirError,
    },
}

/// Read the state file inside `install_dir` and fold in the monotone floors
/// side file. Missing files → default state. A corrupt main OR side file →
/// error (fail closed; see [`StateStoreError::Corrupt`]).
pub fn read_state(install_dir: &InstallDir) -> Result<UpgradeState, StateStoreError> {
    let path = install_dir.path().join(STATE_FILE_NAME);
    let Some(bytes) =
        install_dir
            .read_file(STATE_FILE_NAME)
            .map_err(|source| StateStoreError::Unreadable {
                path: path.clone(),
                source,
            })?
    else {
        let base = UpgradeState::default();
        return Ok(match read_floors_file(install_dir)? {
            Some(floors) => merge_acceptance_floors(&base, &floors),
            None => base,
        });
    };
    let base: UpgradeState =
        serde_json::from_slice(&bytes).map_err(|err| StateStoreError::Corrupt {
            path,
            detail: err.to_string(),
        })?;
    Ok(match read_floors_file(install_dir)? {
        Some(floors) => merge_acceptance_floors(&base, &floors),
        None => base,
    })
}

/// Raw side-file read; `Ok(None)` when it does not exist.
fn read_floors_file(install_dir: &InstallDir) -> Result<Option<UpgradeState>, StateStoreError> {
    let path = install_dir.path().join(FLOORS_FILE_NAME);
    let Some(bytes) =
        install_dir
            .read_file(FLOORS_FILE_NAME)
            .map_err(|source| StateStoreError::Unreadable {
                path: path.clone(),
                source,
            })?
    else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|err| StateStoreError::Corrupt {
            path,
            detail: err.to_string(),
        })
}

/// Per-leg bounded wait for the floors micro-lock (two legs total). Sized
/// against the fence's read+journal window; test builds shrink it so the
/// main-lock fallback is exercisable without a 30-second test.
#[cfg(not(test))]
const FLOORS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
#[cfg(test)]
const FLOORS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(150);

/// Durably record an ACCEPTED manifest's monotone floors (§A.6/§A.7
/// anti-rollback) through TWO independent channels:
///
/// 1. The floors side file, under its own micro-lock (holders: one atomic
///    read-merge-write, or the txn commit fence's read + journal write).
/// 2. If the micro-lock stays held past both bounded waits, a fallback
///    merge into the MAIN state file under a bounded MAIN-lock try — a
///    stalled micro-lock holder that is not an installer does not hold the
///    main lock, so the floors land anyway.
///
/// Only when BOTH locks are wedged (a stall on this very filesystem, where
/// any durable-write protocol would hit the same fsync wall) does this
/// return an error — and callers must be LOUD about it: these floors are
/// exactly the state that rejects a replayed older-but-valid signed
/// manifest. The detached worker still lands the side-file merge if the
/// holder resumes. `read_state` folds the side file into every view.
pub fn record_acceptance_floors(
    install_dir: &InstallDir,
    accepted: &UpgradeState,
) -> Result<(), StateStoreError> {
    // Fast path: a few non-blocking probes. Holders only ever perform one
    // atomic read-merge-write, so this wins almost always.
    const FAST_ATTEMPTS: u32 = 4;
    let path = install_dir.path().join(FLOORS_FILE_NAME);
    for attempt in 0..FAST_ATTEMPTS {
        let lock = install_dir
            .try_lock_floors()
            .map_err(|source| StateStoreError::Unreadable {
                path: path.clone(),
                source,
            })?;
        if let Some(_lock) = lock {
            return merge_floors_locked_rmw(install_dir, accepted);
        }
        if attempt + 1 < FAST_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    // Contended: take the KERNEL-QUEUED blocking lock on a worker thread —
    // unlike repeated probes it cannot be starved by a stream of short-lived
    // holders — and wait a bounded moment for it, so an externally-stalled
    // holder (SIGSTOP mid-write) can never wedge a user command. Every write
    // stays lock-serialized (never unlocked), so the persisted floors can
    // never regress. On timeout this returns an error (the caller treats it
    // as non-fatal and the next check re-derives the floors); if the stalled
    // holder later resumes, the detached worker still lands the merge under
    // the lock — a safe, monotone bonus, not the guarantee.
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Result<(), StateStoreError>>(1);
    let dir_path = install_dir.path().to_path_buf();
    let accepted_snapshot = accepted.clone();
    let spawned = std::thread::Builder::new()
        .name("libra-upgrade-floors".into())
        .spawn(move || {
            let merge = || -> Result<(), StateStoreError> {
                let dir = InstallDir::open_validated(&dir_path).map_err(|source| {
                    StateStoreError::Unreadable {
                        path: dir_path.join(FLOORS_FILE_NAME),
                        source,
                    }
                })?;
                let _lock =
                    dir.lock_floors_blocking()
                        .map_err(|source| StateStoreError::Unreadable {
                            path: dir.path().join(FLOORS_FILE_NAME),
                            source,
                        })?;
                merge_floors_locked_rmw(&dir, &accepted_snapshot)
            };
            let _ = sender.send(merge());
        });
    if spawned.is_err() {
        // Thread creation failed (resource exhaustion): fail soft, never
        // panic in the user's command path.
        return Err(StateStoreError::WriteFailed {
            path,
            source: InstallDirError::Io {
                name: FLOORS_FILE_NAME.to_string(),
                detail: "could not spawn the floors-merge worker".into(),
                raw_os_error: None,
            },
        });
    }
    // 15 s + one 15 s second chance: sized against the commit fence
    // (txn.rs), which holds the floors lock only across ONE state read plus
    // ONE journal write + fsync (the commit tail runs unfenced under the
    // PostProbePassed recovery contract).
    let outcome = match receiver.recv_timeout(FLOORS_LOCK_WAIT) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => receiver.recv_timeout(FLOORS_LOCK_WAIT),
        other => other,
    };
    match outcome {
        Ok(result) => result,
        Err(_) => {
            // INDEPENDENT fallback channel: merge into the MAIN state file
            // under the MAIN upgrade lock instead. A stalled floors-lock
            // holder that is not an installer does not hold the main lock,
            // so this lands the floors anyway. If BOTH locks are wedged the
            // stall is on this very filesystem — where no durable-write
            // protocol can promise persistence either (any spill/pending
            // file needs the same fsync) — and the caller must FAIL LOUDLY
            // rather than pretend: the floors are anti-replay state, and a
            // silently dropped floor would let an older still-valid signed
            // manifest be accepted again.
            match install_dir.try_lock() {
                Ok(Some(_main_guard)) => {
                    let current = read_state(install_dir)?;
                    let merged = merge_acceptance_floors(&current, accepted);
                    if merged != current {
                        write_state(install_dir, &merged)?;
                    }
                    Ok(())
                }
                _ => Err(StateStoreError::WriteFailed {
                    path,
                    source: InstallDirError::Io {
                        name: FLOORS_FILE_NAME.to_string(),
                        detail: "floors micro-lock stayed held past the bounded wait and the \
                                 main-lock fallback was unavailable; this attempt's floors were \
                                 not persisted"
                            .into(),
                        raw_os_error: None,
                    },
                }),
            }
        }
    }
}

/// One locked read-merge-write of the floors side file. The caller (or the
/// worker thread) already holds the floors micro-lock.
fn merge_floors_locked_rmw(
    install_dir: &InstallDir,
    accepted: &UpgradeState,
) -> Result<(), StateStoreError> {
    let current = read_floors_file(install_dir)?.unwrap_or_default();
    let merged = merge_acceptance_floors(&current, accepted);
    if merged == current {
        return Ok(());
    }
    write_floors_file(install_dir, &merged)
}

fn write_floors_file(
    install_dir: &InstallDir,
    floors: &UpgradeState,
) -> Result<(), StateStoreError> {
    let path = install_dir.path().join(FLOORS_FILE_NAME);
    let mut normalized = floors.clone();
    normalized.schema_version = normalized.schema_version.max(STATE_SCHEMA_VERSION);
    let mut bytes =
        serde_json::to_vec_pretty(&normalized).map_err(|err| StateStoreError::Corrupt {
            path: path.clone(),
            detail: format!("cannot serialize floors: {err}"),
        })?;
    bytes.push(b'\n');
    install_dir
        .write_file_atomic(FLOORS_FILE_NAME, &bytes, 0o600)
        .map_err(|source| StateStoreError::WriteFailed { path, source })
}

/// Atomically persist `state` inside `install_dir` (`0600` on Unix). The
/// §A.5 lock and directory-fd discipline wrap this call.
pub fn write_state(install_dir: &InstallDir, state: &UpgradeState) -> Result<(), StateStoreError> {
    let path = install_dir.path().join(STATE_FILE_NAME);
    let write_failed = |source: InstallDirError| StateStoreError::WriteFailed {
        path: path.clone(),
        source,
    };
    let mut normalized = state.clone();
    normalized.schema_version = normalized.schema_version.max(STATE_SCHEMA_VERSION);
    let mut bytes =
        serde_json::to_vec_pretty(&normalized).map_err(|err| StateStoreError::Corrupt {
            path: path.clone(),
            detail: format!("cannot serialize state: {err}"),
        })?;
    bytes.push(b'\n');
    install_dir
        .write_file_atomic(STATE_FILE_NAME, &bytes, 0o600)
        .map_err(write_failed)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::internal::upgrade::{manifest::VerifiedArtifact, platform::Platform};

    fn state_with_channel(channel: UpgradeChannel, slot: ChannelControlState) -> UpgradeState {
        let mut state = UpgradeState::default();
        *state.channel_state_mut(channel) = slot;
        state
    }

    /// With the floors micro-lock wedged past both bounded waits, the
    /// accepted floors land through the INDEPENDENT main-lock fallback —
    /// the anti-replay state survives a stalled side-file holder.
    #[cfg(unix)]
    #[test]
    fn floors_fallback_lands_in_main_state_when_the_micro_lock_is_wedged() {
        let temp = tempfile::tempdir().expect("test fixture operation should succeed");
        let dir = validated_dir(&temp);
        let _wedge = dir
            .try_lock_floors()
            .expect("test fixture operation should succeed")
            .expect("floors lock free in a fresh dir");
        let mut accepted = UpgradeState {
            generation_floor: 3,
            ..UpgradeState::default()
        };
        accepted
            .channel_state_mut(UpgradeChannel::Stable)
            .max_control_revision = 42;
        record_acceptance_floors(&dir, &accepted)
            .expect("fallback via the main lock must persist the floors");
        let state = read_state(&dir).expect("test fixture operation should succeed");
        assert_eq!(
            state
                .channel_state(UpgradeChannel::Stable)
                .max_control_revision,
            42
        );
        assert_eq!(state.generation_floor, 3);
    }

    /// Only when BOTH locks are wedged does persistence fail — and it fails
    /// with an error, never silently.
    #[cfg(unix)]
    #[test]
    fn floors_persistence_errors_when_both_locks_are_wedged() {
        let temp = tempfile::tempdir().expect("test fixture operation should succeed");
        let dir = validated_dir(&temp);
        let _floors = dir
            .try_lock_floors()
            .expect("test fixture operation should succeed")
            .expect("floors lock free");
        let _main = dir
            .try_lock()
            .expect("test fixture operation should succeed")
            .expect("main lock free");
        let accepted = state_with_channel(
            UpgradeChannel::Stable,
            ChannelControlState {
                max_control_revision: 7,
                ..ChannelControlState::default()
            },
        );
        assert!(record_acceptance_floors(&dir, &accepted).is_err());
    }

    #[cfg(unix)]
    fn validated_dir(temp: &tempfile::TempDir) -> InstallDir {
        let path = temp
            .path()
            .canonicalize()
            .expect("test fixture operation should succeed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("test fixture operation should succeed");
        InstallDir::open_validated(&path).expect("test fixture operation should succeed")
    }

    fn manifest_for(
        channel: UpgradeChannel,
        version: &str,
        control: u64,
        digest_byte: u8,
        sha_char: &str,
    ) -> VerifiedManifest {
        let published_at = 1_000_000;
        VerifiedManifest {
            payload_digest: [digest_byte; 32],
            signer_key_id: "test-key-1".into(),
            channel,
            version: ReleaseVersion::parse(version).expect("test fixture operation should succeed"),
            version_raw: version.to_string(),
            control_revision: control,
            published_at,
            expires_at: published_at + 90 * 24 * 3600,
            min_key_generation: 1,
            paused: false,
            revoked_versions: vec![],
            artifacts: Platform::RELEASE_MATRIX
                .iter()
                .map(|p| VerifiedArtifact {
                    platform: *p,
                    url: match channel {
                        UpgradeChannel::Stable => format!(
                            "https://download.libra.tools/libra/releases/v{version}/libra-{p}"
                        ),
                        UpgradeChannel::Beta => format!(
                            "https://download.libra.tools/libra/releases/beta/v{version}/libra-{p}"
                        ),
                    },
                    sha256: sha_char.repeat(64),
                    size: 1024,
                })
                .collect(),
        }
    }

    fn manifest(version: &str, control: u64, digest_byte: u8) -> VerifiedManifest {
        manifest_for(UpgradeChannel::Stable, version, control, digest_byte, "a")
    }

    const GOOD_DATE: i64 = 1_000_100;

    #[test]
    fn fresh_state_accepts_and_advances_everything_in_one_step() {
        let state = UpgradeState::default();
        let m = manifest("1.2.3", 5, 7);
        let accepted = evaluate_manifest(&state, &m, Some(GOOD_DATE), GOOD_DATE + 1)
            .expect("test fixture operation should succeed");
        let s = &accepted.new_state;
        assert_eq!(s.schema_version, STATE_SCHEMA_VERSION);
        let stable = s.channel_state(UpgradeChannel::Stable);
        assert_eq!(stable.max_seen.as_deref(), Some("1.2.3"));
        assert_eq!(stable.max_control_revision, 5);
        assert_eq!(
            stable.control_envelope_digest.as_deref(),
            Some(hex::encode([7u8; 32]).as_str())
        );
        assert_eq!(stable.artifact_identity.len(), 4);
        assert_eq!(s.generation_floor, 1);
        assert_eq!(s.trusted_time_floor, GOOD_DATE.max(m.published_at));
        let cd = s
            .next_success_check_not_before
            .expect("test fixture operation should succeed");
        assert!(
            (GOOD_DATE + SUCCESS_COOLDOWN_SECONDS..GOOD_DATE + SUCCESS_COOLDOWN_SECONDS + 120)
                .contains(&cd)
        );
    }

    #[test]
    fn control_revision_rollback_and_fork_rejected() {
        let state = evaluate_manifest(
            &UpgradeState::default(),
            &manifest("1.2.3", 5, 7),
            Some(GOOD_DATE),
            GOOD_DATE,
        )
        .expect("test fixture operation should succeed")
        .new_state;
        // Replaying an older, still-unexpired control revision (e.g. the
        // pre-revocation envelope) is rejected (§A.7 test mandate).
        assert_eq!(
            evaluate_manifest(&state, &manifest("1.2.3", 4, 9), Some(GOOD_DATE), GOOD_DATE)
                .unwrap_err(),
            StateRejection::ControlRevisionRollback {
                offered: 4,
                accepted: 5
            }
        );
        // Same revision, different payload → forked control plane.
        assert_eq!(
            evaluate_manifest(&state, &manifest("1.2.3", 5, 9), Some(GOOD_DATE), GOOD_DATE)
                .unwrap_err(),
            StateRejection::ControlRevisionForked { revision: 5 }
        );
        // Same revision, identical payload → idempotent acceptance.
        assert!(
            evaluate_manifest(&state, &manifest("1.2.3", 5, 7), Some(GOOD_DATE), GOOD_DATE).is_ok()
        );
    }

    #[test]
    fn revision_zero_with_an_accepted_digest_still_rejects_a_fork() {
        let state = state_with_channel(
            UpgradeChannel::Stable,
            ChannelControlState {
                control_envelope_digest: Some(hex::encode([7u8; 32])),
                ..ChannelControlState::default()
            },
        );
        assert_eq!(
            evaluate_manifest(&state, &manifest("1.2.3", 0, 9), Some(GOOD_DATE), GOOD_DATE)
                .unwrap_err(),
            StateRejection::ControlRevisionForked { revision: 0 }
        );
    }

    #[test]
    fn merge_acceptance_floors_advances_monotone_fields_only() {
        let mut current = UpgradeState {
            generation_floor: 1,
            trusted_time_floor: 500,
            backoff_not_before: Some(10_000),
            backoff_seconds: 120,
            next_success_check_not_before: Some(20_000),
            ..UpgradeState::default()
        };
        let stable_cur = current.channel_state_mut(UpgradeChannel::Stable);
        stable_cur.max_control_revision = 4;
        stable_cur.control_envelope_digest = Some("old-digest".into());
        stable_cur.max_seen = Some("1.5.0".into());
        stable_cur.artifact_identity.insert(
            "linux-amd64".into(),
            ArtifactIdentity {
                sha256: "b".repeat(64),
                size: 1,
            },
        );
        let mut accepted = UpgradeState {
            generation_floor: 3,
            trusted_time_floor: 900,
            ..UpgradeState::default()
        };
        let stable_acc = accepted.channel_state_mut(UpgradeChannel::Stable);
        stable_acc.max_control_revision = 6;
        stable_acc.control_envelope_digest = Some("new-digest".into());
        stable_acc.max_seen = Some("2.0.0".into());
        stable_acc.artifact_identity.insert(
            "linux-amd64".into(),
            ArtifactIdentity {
                sha256: "c".repeat(64),
                size: 2,
            },
        );

        let merged = merge_acceptance_floors(&current, &accepted);
        assert_eq!(merged.schema_version, STATE_SCHEMA_VERSION);
        assert_eq!(merged.generation_floor, 3);
        assert_eq!(merged.trusted_time_floor, 900);
        let merged_stable = merged.channel_state(UpgradeChannel::Stable);
        assert_eq!(merged_stable.max_control_revision, 6);
        assert_eq!(
            merged_stable.control_envelope_digest.as_deref(),
            Some("new-digest")
        );
        assert_eq!(merged_stable.max_seen.as_deref(), Some("2.0.0"));
        assert_eq!(merged_stable.artifact_identity["linux-amd64"].size, 2);
        // Higher cooldown/backoff from `current` are preserved monotonically.
        assert_eq!(merged.backoff_not_before, Some(10_000));
        assert_eq!(merged.backoff_seconds, 120);
        assert_eq!(merged.next_success_check_not_before, Some(20_000));

        // The reverse direction must not regress anything.
        let regressed = merge_acceptance_floors(&accepted, &current);
        assert_eq!(regressed.generation_floor, 3);
        assert_eq!(regressed.trusted_time_floor, 900);
        let regressed_stable = regressed.channel_state(UpgradeChannel::Stable);
        assert_eq!(regressed_stable.max_control_revision, 6);
        assert_eq!(
            regressed_stable.control_envelope_digest.as_deref(),
            Some("new-digest")
        );
        assert_eq!(regressed_stable.max_seen.as_deref(), Some("2.0.0"));
        assert_eq!(regressed_stable.artifact_identity["linux-amd64"].size, 2);
        assert_eq!(regressed.backoff_not_before, Some(10_000));
        assert_eq!(regressed.backoff_seconds, 120);
        assert_eq!(regressed.next_success_check_not_before, Some(20_000));
    }

    #[test]
    fn merge_acceptance_floors_keeps_equal_revision_digest_and_unions_identities() {
        // Revision 0 (the default) with a recorded digest must survive a merge
        // onto a digest-less state, or a different revision-0 payload would
        // bypass the fork check.
        let accepted = state_with_channel(
            UpgradeChannel::Stable,
            ChannelControlState {
                control_envelope_digest: Some("rev0-digest".into()),
                ..ChannelControlState::default()
            },
        );
        let merged = merge_acceptance_floors(&UpgradeState::default(), &accepted);
        assert_eq!(
            merged
                .channel_state(UpgradeChannel::Stable)
                .max_control_revision,
            0
        );
        assert_eq!(
            merged
                .channel_state(UpgradeChannel::Stable)
                .control_envelope_digest
                .as_deref(),
            Some("rev0-digest")
        );

        // An existing digest at the same revision is never replaced.
        let current = state_with_channel(
            UpgradeChannel::Stable,
            ChannelControlState {
                control_envelope_digest: Some("kept".into()),
                ..ChannelControlState::default()
            },
        );
        assert_eq!(
            merge_acceptance_floors(&current, &accepted)
                .channel_state(UpgradeChannel::Stable)
                .control_envelope_digest
                .as_deref(),
            Some("kept")
        );

        // Same max_seen version: missing identities are filled, pinned ones
        // are preserved.
        let mut current = state_with_channel(
            UpgradeChannel::Stable,
            ChannelControlState {
                max_seen: Some("2.0.0".into()),
                ..ChannelControlState::default()
            },
        );
        current
            .channel_state_mut(UpgradeChannel::Stable)
            .artifact_identity
            .insert(
                "linux-amd64".into(),
                ArtifactIdentity {
                    sha256: "b".repeat(64),
                    size: 1,
                },
            );
        let mut accepted = state_with_channel(
            UpgradeChannel::Stable,
            ChannelControlState {
                max_seen: Some("2.0.0".into()),
                ..ChannelControlState::default()
            },
        );
        accepted
            .channel_state_mut(UpgradeChannel::Stable)
            .artifact_identity
            .insert(
                "linux-amd64".into(),
                ArtifactIdentity {
                    sha256: "c".repeat(64),
                    size: 9,
                },
            );
        accepted
            .channel_state_mut(UpgradeChannel::Stable)
            .artifact_identity
            .insert(
                "darwin-arm64".into(),
                ArtifactIdentity {
                    sha256: "d".repeat(64),
                    size: 7,
                },
            );
        let merged = merge_acceptance_floors(&current, &accepted);
        let stable = merged.channel_state(UpgradeChannel::Stable);
        assert_eq!(stable.artifact_identity["linux-amd64"].size, 1);
        assert_eq!(stable.artifact_identity["darwin-arm64"].size, 7);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_floor_recorders_serialize_and_never_regress() {
        let temp = tempfile::tempdir().expect("test directory must be created");
        let path = temp
            .path()
            .canonicalize()
            .expect("test directory must canonicalize");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("test directory permissions must be set");

        // Many writers racing with mixed floors: every write is a
        // lock-serialized read-merge-write, so the final persisted floor is
        // exactly the maximum ever accepted — no lost update, no regression.
        let mut handles = Vec::new();
        for floor in [5u32, 7, 3, 6, 2, 7, 4, 1] {
            let dir_path = path.clone();
            handles.push(std::thread::spawn(move || {
                let dir = InstallDir::open_validated(&dir_path).expect("thread dir must validate");
                let accepted = UpgradeState {
                    generation_floor: floor,
                    ..UpgradeState::default()
                };
                record_acceptance_floors(&dir, &accepted)
            }));
        }
        for handle in handles {
            handle
                .join()
                .expect("recorder thread must not panic")
                .expect("uncontended-scale recording must succeed");
        }
        let dir = InstallDir::open_validated(&path).expect("dir must validate");
        assert_eq!(
            read_state(&dir)
                .expect("state must be readable")
                .generation_floor,
            7
        );
    }

    #[test]
    fn generation_floor_is_monotone_and_legacy_state_defaults_to_zero() {
        let legacy: UpgradeState = serde_json::from_str(r#"{"schema_version":1}"#)
            .expect("legacy state fixture must deserialize");
        assert_eq!(legacy.generation_floor, 0);

        let mut raised = manifest("1.2.3", 5, 7);
        raised.min_key_generation = 2;
        let state = evaluate_manifest(&legacy, &raised, Some(GOOD_DATE), GOOD_DATE)
            .expect("raised generation fixture must be accepted")
            .new_state;
        assert_eq!(state.generation_floor, 2);

        let lower = manifest("1.2.4", 6, 8);
        assert_eq!(
            evaluate_manifest(&state, &lower, Some(GOOD_DATE), GOOD_DATE).unwrap_err(),
            StateRejection::GenerationFloorRollback {
                offered: 1,
                floor: 2,
            }
        );
    }

    #[test]
    fn version_rollback_and_identity_mutation_rejected() {
        let state = evaluate_manifest(
            &UpgradeState::default(),
            &manifest("1.2.3", 5, 7),
            Some(GOOD_DATE),
            GOOD_DATE,
        )
        .expect("test fixture operation should succeed")
        .new_state;
        assert!(matches!(
            evaluate_manifest(&state, &manifest("1.2.2", 6, 8), Some(GOOD_DATE), GOOD_DATE),
            Err(StateRejection::VersionRollback { .. })
        ));
        // Same version with a different artifact identity is immutable
        // (§A.11 upgrade_same_version_artifact_identity_immutable).
        let mut same_version = manifest("1.2.3", 6, 8);
        same_version.artifacts[0].sha256 = "b".repeat(64);
        assert!(matches!(
            evaluate_manifest(&state, &same_version, Some(GOOD_DATE), GOOD_DATE),
            Err(StateRejection::ArtifactIdentityChanged { .. })
        ));
    }

    #[test]
    fn missing_or_out_of_lifetime_https_date_rejected_without_poisoning() {
        let state = UpgradeState::default();
        let m = manifest("1.2.3", 5, 7);
        assert_eq!(
            evaluate_manifest(&state, &m, None, GOOD_DATE).unwrap_err(),
            StateRejection::MissingHttpsDate
        );
        // A Date far past expiry — rejected, and (crucially) evaluate never
        // returns a new state, so nothing can be written (§A.11
        // upgrade_invalid_envelope_future_date_does_not_poison_time).
        assert!(matches!(
            evaluate_manifest(&state, &m, Some(m.expires_at + 1), GOOD_DATE),
            Err(StateRejection::HttpsDateOutsideLifetime { .. })
        ));
        // A Date before published_at-300s likewise.
        assert!(matches!(
            evaluate_manifest(&state, &m, Some(m.published_at - 301), GOOD_DATE),
            Err(StateRejection::HttpsDateOutsideLifetime { .. })
        ));
    }

    #[test]
    fn expiry_uses_effective_now_so_clock_rollback_cannot_extend_life() {
        // Floor already far past expiry: even a rolled-back local clock and
        // a (stale-but-in-lifetime) Date cannot resurrect the manifest
        // (§A.11 upgrade_clock_rollback_after_restart_blocks_install).
        let m = manifest("1.2.3", 5, 7);
        let state = UpgradeState {
            trusted_time_floor: m.expires_at + 10,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_manifest(&state, &m, Some(GOOD_DATE), m.published_at),
            Err(StateRejection::Expired { .. })
        ));
    }

    #[test]
    fn future_local_clock_rejects_round_but_recovers_after_correction() {
        // A local clock absurdly in the future only rejects the CURRENT
        // round via expiry; it never writes the floor, so a corrected clock
        // succeeds later (§A.11 upgrade_future_local_clock_cache_then_
        // corrected_refreshes).
        let state = UpgradeState::default();
        let m = manifest("1.2.3", 5, 7);
        assert!(matches!(
            evaluate_manifest(&state, &m, Some(GOOD_DATE), m.expires_at + 500),
            Err(StateRejection::Expired { .. })
        ));
        assert_eq!(state.trusted_time_floor, 0, "rejection wrote nothing");
        assert!(evaluate_manifest(&state, &m, Some(GOOD_DATE), GOOD_DATE).is_ok());
    }

    #[test]
    fn cooldown_window_rules() {
        let m = manifest("1.2.3", 5, 7);
        let state = evaluate_manifest(&UpgradeState::default(), &m, Some(GOOD_DATE), GOOD_DATE)
            .expect("test fixture operation should succeed")
            .new_state;
        let floor = state.trusted_time_floor;
        let not_before = state
            .next_success_check_not_before
            .expect("test fixture operation should succeed");
        // Within the cooldown and a sane clock → skip.
        assert!(cooldown_permits_skip(&state, not_before - 10));
        // Past the cooldown → check online.
        assert!(!cooldown_permits_skip(&state, not_before + 1));
        // Local clock below floor-300 → distrust cooldown.
        assert!(!cooldown_permits_skip(&state, floor - 301));
        // Local clock more than 24h ahead of floor → distrust cooldown.
        assert!(!cooldown_permits_skip(
            &state,
            floor + MAX_LOCAL_AHEAD_SECONDS + 1
        ));
        // Cooldown outside [floor, floor+17min] → distrust.
        let mut weird = state.clone();
        weird.next_success_check_not_before = Some(floor + MAX_COOLDOWN_AHEAD_SECONDS + 1);
        assert!(!cooldown_permits_skip(&weird, floor + 10));
        let mut below = state;
        below.next_success_check_not_before = Some(floor - 1);
        assert!(!cooldown_permits_skip(&below, floor - 10));
    }

    #[test]
    fn cached_install_forbidden_when_clock_below_floor() {
        let state = UpgradeState {
            trusted_time_floor: 10_000,
            ..Default::default()
        };
        assert!(!local_clock_permits_cached_install(&state, 9_000));
        assert!(local_clock_permits_cached_install(&state, 9_800));
        assert!(local_clock_permits_cached_install(&state, 20_000));
    }

    #[test]
    fn failure_backoff_doubles_and_caps() {
        let mut state = UpgradeState::default();
        let mut expected = 60;
        for _ in 0..8 {
            state = register_failure_backoff(&state, 1_000);
            assert_eq!(state.backoff_seconds, expected);
            assert!(backoff_defers(&state, 1_000));
            assert!(!backoff_defers(&state, 1_000 + expected));
            expected = (expected * 2).min(MAX_BACKOFF_SECONDS);
        }
        assert_eq!(state.backoff_seconds, MAX_BACKOFF_SECONDS);
        // An absurd backoff instant (clock damage) is ignored.
        let mut damaged = state.clone();
        damaged.backoff_not_before = Some(1_000 + MAX_BACKOFF_SECONDS + 10_000);
        assert!(!backoff_defers(&damaged, 1_000));
    }

    #[cfg(unix)]
    #[test]
    fn state_store_roundtrip_missing_and_corrupt() {
        let temp = tempfile::tempdir().expect("test fixture operation should succeed");
        let dir = validated_dir(&temp);
        // Missing → default.
        let state = read_state(&dir).expect("test fixture operation should succeed");
        assert_eq!(
            state
                .channel_state(UpgradeChannel::Stable)
                .max_control_revision,
            0
        );
        assert_eq!(state.generation_floor, 0);
        // Roundtrip.
        let m = manifest("1.2.3", 5, 7);
        let accepted = evaluate_manifest(&state, &m, Some(GOOD_DATE), GOOD_DATE)
            .expect("test fixture operation should succeed");
        write_state(&dir, &accepted.new_state).expect("test fixture operation should succeed");
        let reread = read_state(&dir).expect("test fixture operation should succeed");
        assert_eq!(reread.schema_version, STATE_SCHEMA_VERSION);
        let stable = reread.channel_state(UpgradeChannel::Stable);
        assert_eq!(stable.max_control_revision, 5);
        assert_eq!(stable.max_seen.as_deref(), Some("1.2.3"));
        assert_eq!(reread.generation_floor, 1);
        assert!(matches!(
            dir.stat_entry(STATE_FILE_NAME),
            Ok(Some(super::super::lock::EntryKind::Regular {
                mode: 0o600,
                ..
            }))
        ));
        // Corrupt → hard error, never a silent reset.
        dir.write_file_atomic(STATE_FILE_NAME, b"{ nope", 0o600)
            .expect("test fixture operation should succeed");
        assert!(matches!(
            read_state(&dir),
            Err(StateStoreError::Corrupt { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn state_store_refuses_a_symlinked_state_file() {
        let temp = tempfile::tempdir().expect("test fixture operation should succeed");
        let dir = validated_dir(&temp);
        std::os::unix::fs::symlink("/etc/passwd", temp.path().join(STATE_FILE_NAME))
            .expect("test fixture operation should succeed");

        assert!(matches!(
            read_state(&dir),
            Err(StateStoreError::Unreadable { .. })
        ));
    }

    #[test]
    fn jitter_is_deterministic_and_bounded() {
        let a = deterministic_jitter(&[7u8; 32]);
        assert_eq!(a, deterministic_jitter(&[7u8; 32]));
        assert!((0..SUCCESS_COOLDOWN_JITTER_SECONDS).contains(&a));
        let b = deterministic_jitter(&[8u8; 32]);
        assert!((0..SUCCESS_COOLDOWN_JITTER_SECONDS).contains(&b));
    }

    // ── CH-05 / CH-05c: v1→v2 migration, global floors, 3 throttle fields,
    //    per-channel anti-rollback isolation & floors merge ──

    #[cfg(unix)]
    #[test]
    fn v1_legacy_state_migrates_to_v2_stable_slot_and_preserves_all_floors_and_throttles() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = validated_dir(&temp);
        let v1_json = serde_json::json!({
            "schema_version": 1,
            "max_seen": "0.30.738",
            "artifact_identity": {
                "linux-amd64": {
                    "sha256": "a".repeat(64),
                    "size": 4096
                }
            },
            "max_control_revision": 12,
            "control_envelope_digest": "deadbeef",
            "generation_floor": 2,
            "trusted_time_floor": 1_782_900_000_i64,
            "next_success_check_not_before": 1_782_900_960_i64,
            "backoff_not_before": 1_782_900_120_i64,
            "backoff_seconds": 120
        });
        let raw = serde_json::to_vec_pretty(&v1_json).expect("serialize v1");
        dir.write_file_atomic(STATE_FILE_NAME, &raw, 0o600)
            .expect("write v1 fixture");

        let migrated = read_state(&dir).expect("read v1 state");
        assert_eq!(migrated.schema_version, STATE_SCHEMA_VERSION);
        // Legacy flat control fields migrated into channels["stable"].
        let stable = migrated.channel_state(UpgradeChannel::Stable);
        assert_eq!(stable.max_seen.as_deref(), Some("0.30.738"));
        assert_eq!(stable.max_control_revision, 12);
        assert_eq!(stable.control_envelope_digest.as_deref(), Some("deadbeef"));
        assert_eq!(
            stable.artifact_identity["linux-amd64"].sha256,
            "a".repeat(64)
        );
        assert_eq!(stable.artifact_identity["linux-amd64"].size, 4096);
        assert!(!migrated.channels.contains_key("beta"));

        // Global floors and ALL 3 throttle fields preserved intact.
        assert_eq!(migrated.generation_floor, 2);
        assert_eq!(migrated.trusted_time_floor, 1_782_900_000);
        assert_eq!(migrated.next_success_check_not_before, Some(1_782_900_960));
        assert_eq!(migrated.backoff_not_before, Some(1_782_900_120));
        assert_eq!(migrated.backoff_seconds, 120);

        // Write back as canonical v2 JSON and verify on-disk structure + round-trip.
        write_state(&dir, &migrated).expect("write v2 state");
        let on_disk: serde_json::Value = serde_json::from_slice(
            &dir.read_file(STATE_FILE_NAME)
                .expect("read back")
                .expect("present"),
        )
        .expect("parse v2 json");
        assert_eq!(on_disk["schema_version"], STATE_SCHEMA_VERSION);
        assert!(on_disk.get("max_seen").is_none());
        assert!(on_disk.get("max_control_revision").is_none());
        assert!(on_disk.get("artifact_identity").is_none());
        assert!(on_disk.get("control_envelope_digest").is_none());
        assert_eq!(on_disk["channels"]["stable"]["max_seen"], "0.30.738");
        assert_eq!(on_disk["channels"]["stable"]["max_control_revision"], 12);
        assert_eq!(on_disk["generation_floor"], 2);
        assert_eq!(on_disk["trusted_time_floor"], 1_782_900_000);
        assert_eq!(on_disk["next_success_check_not_before"], 1_782_900_960);
        assert_eq!(on_disk["backoff_not_before"], 1_782_900_120);
        assert_eq!(on_disk["backoff_seconds"], 120);

        let reread = read_state(&dir).expect("re-read v2 state");
        assert_eq!(reread, migrated);
    }

    #[cfg(unix)]
    #[test]
    fn v1_legacy_floors_file_migrates_into_stable_slot_on_read_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = validated_dir(&temp);
        let v1_floors = serde_json::json!({
            "schema_version": 1,
            "max_seen": "1.4.0",
            "max_control_revision": 9,
            "control_envelope_digest": "legacy-floor-digest",
            "generation_floor": 3,
            "trusted_time_floor": 500_000,
            "next_success_check_not_before": 500_900,
            "backoff_not_before": 500_200,
            "backoff_seconds": 60
        });
        dir.write_file_atomic(
            FLOORS_FILE_NAME,
            &serde_json::to_vec(&v1_floors).expect("serialize"),
            0o600,
        )
        .expect("write v1 floors");

        let state = read_state(&dir).expect("read state with v1 floors");
        assert_eq!(state.schema_version, STATE_SCHEMA_VERSION);
        assert_eq!(state.generation_floor, 3);
        assert_eq!(state.trusted_time_floor, 500_000);
        assert_eq!(state.next_success_check_not_before, Some(500_900));
        assert_eq!(state.backoff_not_before, Some(500_200));
        assert_eq!(state.backoff_seconds, 60);
        let stable = state.channel_state(UpgradeChannel::Stable);
        assert_eq!(stable.max_seen.as_deref(), Some("1.4.0"));
        assert_eq!(stable.max_control_revision, 9);
        assert_eq!(
            stable.control_envelope_digest.as_deref(),
            Some("legacy-floor-digest")
        );
    }

    #[test]
    fn global_generation_and_trusted_time_floors_are_monotone_across_channels() {
        // Stable raises generation_floor to 3 and trusted_time_floor to GOOD_DATE + 5000.
        let mut stable_m = manifest_for(UpgradeChannel::Stable, "1.2.3", 5, 7, "a");
        stable_m.min_key_generation = 3;
        let state = evaluate_manifest(
            &UpgradeState::default(),
            &stable_m,
            Some(GOOD_DATE + 5_000),
            GOOD_DATE + 5_000,
        )
        .expect("stable acceptance")
        .new_state;
        assert_eq!(state.generation_floor, 3);
        assert_eq!(state.trusted_time_floor, GOOD_DATE + 5_000);

        // Beta with lower min_key_generation is rejected by global generation_floor.
        let mut beta_low_gen = manifest_for(UpgradeChannel::Beta, "1.2.3", 1, 8, "b");
        beta_low_gen.min_key_generation = 2;
        assert_eq!(
            evaluate_manifest(
                &state,
                &beta_low_gen,
                Some(GOOD_DATE + 5_000),
                GOOD_DATE + 5_000
            )
            .unwrap_err(),
            StateRejection::GenerationFloorRollback {
                offered: 2,
                floor: 3,
            }
        );

        // Beta with gen 3 and higher trusted_time_floor advances the global time floor.
        let mut beta_ok = manifest_for(UpgradeChannel::Beta, "1.2.3", 1, 8, "b");
        beta_ok.min_key_generation = 3;
        let later_date = beta_ok.expires_at - 10;
        let state = evaluate_manifest(&state, &beta_ok, Some(later_date), later_date)
            .expect("beta acceptance")
            .new_state;
        assert_eq!(state.generation_floor, 3);
        assert_eq!(state.trusted_time_floor, later_date);

        // A stable manifest that expired before the beta-advanced trusted_time_floor
        // is rejected even if local_now is rolled back.
        let mut stable_expired = manifest_for(UpgradeChannel::Stable, "1.2.4", 6, 9, "a");
        stable_expired.min_key_generation = 3;
        stable_expired.expires_at = later_date - 1;
        assert!(matches!(
            evaluate_manifest(
                &state,
                &stable_expired,
                Some(GOOD_DATE),
                stable_expired.published_at
            ),
            Err(StateRejection::Expired { .. })
        ));
    }

    #[test]
    fn different_channels_do_not_block_each_other_on_version_revision_or_identity() {
        // Accept stable v2.0.0, control_revision=20, sha='a'*64.
        let stable_m = manifest_for(UpgradeChannel::Stable, "2.0.0", 20, 1, "a");
        let state = evaluate_manifest(
            &UpgradeState::default(),
            &stable_m,
            Some(GOOD_DATE),
            GOOD_DATE,
        )
        .expect("stable accepted")
        .new_state;

        // Beta with LOWER version (1.5.0) AND LOWER control_revision (1) is accepted!
        let beta_lower = manifest_for(UpgradeChannel::Beta, "1.5.0", 1, 2, "b");
        let state = evaluate_manifest(&state, &beta_lower, Some(GOOD_DATE), GOOD_DATE)
            .expect("beta must not be blocked by stable max_seen or max_control_revision")
            .new_state;

        // Beta with SAME version (2.0.0) as stable, DIFFERENT sha256 ('b'*64 vs 'a'*64),
        // and STILL lower control_revision (2 < 20) is accepted!
        let beta_same_ver_diff_hash = manifest_for(UpgradeChannel::Beta, "2.0.0", 2, 3, "b");
        let state = evaluate_manifest(&state, &beta_same_ver_diff_hash, Some(GOOD_DATE), GOOD_DATE)
            .expect(
                "beta same version with different artifact_identity must not be blocked by stable",
            )
            .new_state;

        // Both slots coexist cleanly without overwriting each other.
        let stable_slot = state.channel_state(UpgradeChannel::Stable);
        let beta_slot = state.channel_state(UpgradeChannel::Beta);
        assert_eq!(stable_slot.max_seen.as_deref(), Some("2.0.0"));
        assert_eq!(stable_slot.max_control_revision, 20);
        assert_eq!(
            stable_slot.artifact_identity["linux-amd64"].sha256,
            "a".repeat(64)
        );
        assert_eq!(beta_slot.max_seen.as_deref(), Some("2.0.0"));
        assert_eq!(beta_slot.max_control_revision, 2);
        assert_eq!(
            beta_slot.artifact_identity["linux-amd64"].sha256,
            "b".repeat(64)
        );

        // Same-channel invariants still hold strictly on beta independently of stable:
        // 1. version rollback
        assert!(matches!(
            evaluate_manifest(
                &state,
                &manifest_for(UpgradeChannel::Beta, "1.9.9", 3, 4, "b"),
                Some(GOOD_DATE),
                GOOD_DATE,
            ),
            Err(StateRejection::VersionRollback { .. })
        ));
        // 2. control_revision rollback
        assert_eq!(
            evaluate_manifest(
                &state,
                &manifest_for(UpgradeChannel::Beta, "2.0.0", 1, 4, "b"),
                Some(GOOD_DATE),
                GOOD_DATE,
            )
            .unwrap_err(),
            StateRejection::ControlRevisionRollback {
                offered: 1,
                accepted: 2,
            }
        );
        // 3. control_revision fork
        assert_eq!(
            evaluate_manifest(
                &state,
                &manifest_for(UpgradeChannel::Beta, "2.0.0", 2, 99, "b"),
                Some(GOOD_DATE),
                GOOD_DATE,
            )
            .unwrap_err(),
            StateRejection::ControlRevisionForked { revision: 2 }
        );
        // 4. same-version artifact_identity mutation within beta
        assert!(matches!(
            evaluate_manifest(
                &state,
                &manifest_for(UpgradeChannel::Beta, "2.0.0", 3, 5, "c"),
                Some(GOOD_DATE),
                GOOD_DATE,
            ),
            Err(StateRejection::ArtifactIdentityChanged { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn floors_file_merge_takes_monotone_upper_bound_across_global_throttles_and_channels() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = validated_dir(&temp);

        let mut main_state = UpgradeState {
            generation_floor: 2,
            trusted_time_floor: 1_000,
            next_success_check_not_before: Some(2_000),
            backoff_not_before: Some(1_500),
            backoff_seconds: 120,
            ..UpgradeState::default()
        };
        let stable_main = main_state.channel_state_mut(UpgradeChannel::Stable);
        stable_main.max_seen = Some("1.5.0".into());
        stable_main.max_control_revision = 10;
        stable_main.control_envelope_digest = Some("stable-10".into());
        let beta_main = main_state.channel_state_mut(UpgradeChannel::Beta);
        beta_main.max_seen = Some("1.2.0".into());
        beta_main.max_control_revision = 4;
        beta_main.control_envelope_digest = Some("beta-4".into());
        write_state(&dir, &main_state).expect("write main state");

        // Record floors where beta and some global/throttle fields are HIGHER,
        // while stable and other throttle fields are LOWER.
        let mut floors_update = UpgradeState {
            generation_floor: 4,
            trusted_time_floor: 800, // lower than main's 1_000
            next_success_check_not_before: Some(2_500), // higher than main's 2_000
            backoff_not_before: Some(1_200), // lower than main's 1_500
            backoff_seconds: 240,    // higher than main's 120
            ..UpgradeState::default()
        };
        let stable_floor = floors_update.channel_state_mut(UpgradeChannel::Stable);
        stable_floor.max_seen = Some("1.3.0".into()); // lower than main's 1.5.0
        stable_floor.max_control_revision = 8; // lower than main's 10
        stable_floor.control_envelope_digest = Some("stable-8".into());
        let beta_floor = floors_update.channel_state_mut(UpgradeChannel::Beta);
        beta_floor.max_seen = Some("1.6.0".into()); // higher than main's 1.2.0
        beta_floor.max_control_revision = 7; // higher than main's 4
        beta_floor.control_envelope_digest = Some("beta-7".into());
        record_acceptance_floors(&dir, &floors_update).expect("record floors");

        let effective = read_state(&dir).expect("read merged state");
        // Global floors take monotone upper bound.
        assert_eq!(effective.generation_floor, 4);
        assert_eq!(effective.trusted_time_floor, 1_000);
        // All 3 throttle fields take monotone upper bound.
        assert_eq!(effective.next_success_check_not_before, Some(2_500));
        assert_eq!(effective.backoff_not_before, Some(1_500));
        assert_eq!(effective.backoff_seconds, 240);
        // Stable keeps higher main values.
        let eff_stable = effective.channel_state(UpgradeChannel::Stable);
        assert_eq!(eff_stable.max_seen.as_deref(), Some("1.5.0"));
        assert_eq!(eff_stable.max_control_revision, 10);
        assert_eq!(
            eff_stable.control_envelope_digest.as_deref(),
            Some("stable-10")
        );
        // Beta advances to higher floors values.
        let eff_beta = effective.channel_state(UpgradeChannel::Beta);
        assert_eq!(eff_beta.max_seen.as_deref(), Some("1.6.0"));
        assert_eq!(eff_beta.max_control_revision, 7);
        assert_eq!(eff_beta.control_envelope_digest.as_deref(), Some("beta-7"));
    }
}
