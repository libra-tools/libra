//! Auto-upgrade end-to-end integration tests (plan-20260714 §A.11).
//!
//! Behind the `test-upgrade` feature (excluded from a bare `cargo test --all`
//! via `required-features`), these exercise the auto-upgrade subsystem across
//! process boundaries using the real built binary for candidate self-checks
//! and the public `internal::upgrade` API for the signature chain,
//! anti-rollback state, and the crash-recovery matrix.
//!
//! Endpoint/key injection is compile-time only (the `test-upgrade` feature),
//! so a release build cannot alter the trust root even with `LIBRA_TEST=1`.

#![cfg(all(feature = "test-upgrade", unix))]

use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

use base64::Engine as _;
use libra::internal::upgrade::{
    flow::{DecisionContext, FlowError, UpgradeDecision, decide_from_envelope},
    lock::InstallDir,
    manifest::{ReleaseVersion, SIGNATURE_DOMAIN_PREFIX, verify_envelope_bytes},
    marker::{
        InstallMarker, OFFICIAL_INSTALL_SOURCE, TARGET_BINARY_NAME, official_marker_for_target,
    },
    platform::Platform,
    settings::UpgradeChannel,
    state::{StateRejection, UpgradeState, evaluate_manifest},
    trusted_keys::{TrustedKey, test_injection},
    txn::{self, CANDIDATE_NAME, OldTarget, TxnError, TxnOutcome},
};
use sha2::Digest as _;

const SEED: [u8; 32] = [7u8; 32];
const NEXT_GENERATION_SEED: [u8; 32] = [8u8; 32];
/// Inside the payload lifetime `[2026-07-01, 2026-09-29)` (published_at is
/// 1_782_864_000; this is a few minutes later).
const GOOD_DATE: i64 = 1_782_864_100;

fn keypair() -> ring::signature::Ed25519KeyPair {
    ring::signature::Ed25519KeyPair::from_seed_unchecked(&SEED).unwrap()
}

fn pubkey() -> [u8; 32] {
    use ring::signature::KeyPair;
    keypair().public_key().as_ref().try_into().unwrap()
}

fn pubkey_for(seed: &[u8; 32]) -> [u8; 32] {
    use ring::signature::KeyPair;

    ring::signature::Ed25519KeyPair::from_seed_unchecked(seed)
        .unwrap()
        .public_key()
        .as_ref()
        .try_into()
        .unwrap()
}

/// Install the test trust key once (idempotent; first call wins).
fn install_test_trust() -> Vec<TrustedKey> {
    let keys: &'static [TrustedKey] = Box::leak(Box::new([TrustedKey {
        key_id: "test-key-1",
        ed25519_pubkey: pubkey(),
        not_before: 0,
        not_after: 4_102_444_800,
        generation: 1,
    }]));
    test_injection::inject_keys(keys);
    keys.to_vec()
}

fn artifact(platform: &str, version: &str) -> serde_json::Value {
    serde_json::json!({
        "platform": platform,
        "url": format!("https://download.libra.tools/libra/releases/v{version}/libra-{platform}"),
        "sha256": "a".repeat(64),
        "size": 4096,
    })
}

fn payload(version: &str, control: u64) -> serde_json::Value {
    payload_with_generation(version, control, 1)
}

fn payload_with_generation(
    version: &str,
    control: u64,
    min_key_generation: u32,
) -> serde_json::Value {
    serde_json::json!({
        "channel": "stable",
        "version": version,
        "control_revision": control,
        "published_at": "2026-07-01T00:00:00Z",
        "expires_at": "2026-09-29T00:00:00Z",
        "min_key_generation": min_key_generation,
        "paused": false,
        "revoked_versions": [],
        "artifacts": [
            artifact("linux-amd64", version),
            artifact("linux-arm64", version),
            artifact("darwin-arm64", version),
            artifact("windows-amd64", version),
        ],
    })
}

fn envelope(payload: &serde_json::Value) -> Vec<u8> {
    envelope_with_signers(payload, &[("test-key-1", SEED)])
}

fn envelope_with_signers(payload: &serde_json::Value, signers: &[(&str, [u8; 32])]) -> Vec<u8> {
    let payload_bytes = serde_json::to_vec(payload).unwrap();
    let mut message = SIGNATURE_DOMAIN_PREFIX.to_vec();
    message.extend_from_slice(&payload_bytes);
    let signatures: Vec<_> = signers
        .iter()
        .map(|(key_id, seed)| {
            let keypair = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
            let signature = keypair.sign(&message);
            serde_json::json!({
                "key_id": key_id,
                "signature": base64::engine::general_purpose::STANDARD.encode(signature.as_ref()),
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "payload": base64::engine::general_purpose::STANDARD.encode(&payload_bytes),
        "signatures": signatures,
    }))
    .unwrap()
}

fn decision_context<'a>(state: &'a UpgradeState, trust: &'a [TrustedKey]) -> DecisionContext<'a> {
    DecisionContext {
        state,
        https_date: Some(GOOD_DATE),
        local_now: GOOD_DATE,
        trust,
        platform: Some(Platform::DarwinArm64),
        installed_version: ReleaseVersion::parse("1.0.0").unwrap(),
        installed_at_rfc3339: "2026-07-17T00:00:00Z",
        expected_channel: UpgradeChannel::Stable,
        installed_channel: UpgradeChannel::Stable,
        allow_downgrade: false,
    }
}

fn owned_dir() -> (tempfile::TempDir, InstallDir) {
    let guard = tempfile::tempdir().unwrap();
    let path = guard.path().canonicalize().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = InstallDir::open_validated(&path).unwrap();
    (guard, dir)
}

// ── §A.11 mandated: full signature + decision chain ──────────────────────────

#[test]
fn upgrade_full_verify_and_decide_installs_newer() {
    let trust = install_test_trust();
    let env = envelope(&payload("2.0.0", 5));
    let ctx = DecisionContext {
        state: &UpgradeState::default(),
        https_date: Some(GOOD_DATE),
        local_now: GOOD_DATE,
        trust: &trust,
        platform: Some(Platform::DarwinArm64),
        installed_version: ReleaseVersion::parse("1.0.0").unwrap(),
        installed_at_rfc3339: "2026-07-17T00:00:00Z",
        expected_channel: UpgradeChannel::Stable,
        installed_channel: UpgradeChannel::Stable,
        allow_downgrade: false,
    };
    match decide_from_envelope(&ctx, &env).unwrap() {
        UpgradeDecision::Install(plan) => {
            assert_eq!(plan.version, ReleaseVersion(2, 0, 0));
            assert_eq!(plan.marker.install_source, OFFICIAL_INSTALL_SOURCE);
        }
        other => panic!("expected install, got {other:?}"),
    }
}

#[test]
fn upgrade_release_binary_has_no_test_trust_root() {
    // The production table may contain ceremony keys, but test-only signing
    // material is never a production trust root.
    let env = envelope(&payload("2.0.0", 5));
    assert!(!libra::internal::upgrade::trusted_keys::PRODUCTION_TRUSTED_KEYS.is_empty());
    assert!(
        libra::internal::upgrade::trusted_keys::PRODUCTION_TRUSTED_KEYS
            .iter()
            .all(|key| key.key_id != "test-key-1")
    );
    assert!(
        verify_envelope_bytes(
            &env,
            libra::internal::upgrade::trusted_keys::PRODUCTION_TRUSTED_KEYS
        )
        .is_err()
    );
}

#[test]
fn upgrade_persisted_generation_floor_selects_new_signer_and_rejects_lower_policy() {
    let trust = vec![
        TrustedKey {
            key_id: "old-key",
            ed25519_pubkey: pubkey_for(&SEED),
            not_before: 0,
            not_after: 4_102_444_800,
            generation: 1,
        },
        TrustedKey {
            key_id: "new-key",
            ed25519_pubkey: pubkey_for(&NEXT_GENERATION_SEED),
            not_before: 0,
            not_after: 4_102_444_800,
            generation: 2,
        },
    ];
    let state = UpgradeState {
        generation_floor: 2,
        ..Default::default()
    };
    let old_only = envelope_with_signers(
        &payload_with_generation("2.0.0", 5, 1),
        &[("old-key", SEED)],
    );
    assert!(matches!(
        decide_from_envelope(&decision_context(&state, &trust), &old_only),
        Err(FlowError::State(
            StateRejection::SignerGenerationBelowFloor {
                offered: 1,
                floor: 2,
                ..
            }
        ))
    ));

    // The old signature deliberately appears first. Filtering by the durable
    // floor must select the generation-2 signature rather than reject a
    // valid dual-signed rotation envelope.
    let dual_signed = envelope_with_signers(
        &payload_with_generation("2.0.0", 5, 2),
        &[("old-key", SEED), ("new-key", NEXT_GENERATION_SEED)],
    );
    let UpgradeDecision::Install(plan) =
        decide_from_envelope(&decision_context(&state, &trust), &dual_signed).unwrap()
    else {
        panic!("expected a generation-2 dual-signed manifest to install");
    };
    assert_eq!(plan.marker.manifest_key_id, "new-key");

    let lower_policy = envelope_with_signers(
        &payload_with_generation("2.0.0", 5, 1),
        &[("new-key", NEXT_GENERATION_SEED)],
    );
    assert!(matches!(
        decide_from_envelope(&decision_context(&state, &trust), &lower_policy),
        Err(FlowError::State(StateRejection::GenerationFloorRollback {
            offered: 1,
            floor: 2,
        }))
    ));
}

#[test]
fn upgrade_persisted_floor_reports_effective_floor_when_no_key_qualifies() {
    // Persisted floor 3, only a generation-1 key in trust, manifest
    // min_key_generation 2: the eligible-set pass finds no key and the
    // full-table retry rejects on the weaker signed/compile-time floor (2).
    // The surfaced error must carry the EFFECTIVE three-source floor (3).
    let trust = vec![TrustedKey {
        key_id: "old-key",
        ed25519_pubkey: pubkey_for(&SEED),
        not_before: 0,
        not_after: 4_102_444_800,
        generation: 1,
    }];
    let state = UpgradeState {
        generation_floor: 3,
        ..Default::default()
    };
    let env = envelope_with_signers(
        &payload_with_generation("2.0.0", 5, 2),
        &[("old-key", SEED)],
    );
    assert!(matches!(
        decide_from_envelope(&decision_context(&state, &trust), &env),
        Err(FlowError::Manifest(
            libra::internal::upgrade::manifest::ManifestError::KeyGenerationBelowFloor {
                floor: 3,
                manifest_min: 2,
            }
        ))
    ));
}

#[test]
fn upgrade_windows_uses_the_signed_install_plan() {
    let trust = install_test_trust();
    let env = envelope(&payload("2.0.0", 5));
    let ctx = DecisionContext {
        state: &UpgradeState::default(),
        https_date: Some(GOOD_DATE),
        local_now: GOOD_DATE,
        trust: &trust,
        platform: Some(Platform::WindowsAmd64),
        installed_version: ReleaseVersion::parse("1.0.0").unwrap(),
        installed_at_rfc3339: "2026-07-17T00:00:00Z",
        expected_channel: UpgradeChannel::Stable,
        installed_channel: UpgradeChannel::Stable,
        allow_downgrade: false,
    };
    let UpgradeDecision::Install(plan) = decide_from_envelope(&ctx, &env).unwrap() else {
        panic!("Windows must produce a signed install plan");
    };
    assert_eq!(plan.artifact.platform, Platform::WindowsAmd64);
}

#[test]
fn upgrade_revocation_replay_rejected_by_control_revision() {
    let trust = install_test_trust();
    // Accept control revision 6 (a revocation bump), then a replayed older
    // revision 5 envelope must be rejected even though it is still valid.
    let accepted = evaluate_manifest(
        &UpgradeState::default(),
        &verify_envelope_bytes(&envelope(&payload("2.0.0", 6)), &trust).unwrap(),
        Some(GOOD_DATE),
        GOOD_DATE,
    )
    .unwrap()
    .new_state;
    let replay = verify_envelope_bytes(&envelope(&payload("2.0.0", 5)), &trust).unwrap();
    assert!(evaluate_manifest(&accepted, &replay, Some(GOOD_DATE), GOOD_DATE).is_err());
}

#[test]
fn upgrade_same_version_artifact_identity_immutable() {
    let trust = install_test_trust();
    let state = evaluate_manifest(
        &UpgradeState::default(),
        &verify_envelope_bytes(&envelope(&payload("2.0.0", 5)), &trust).unwrap(),
        Some(GOOD_DATE),
        GOOD_DATE,
    )
    .unwrap()
    .new_state;
    // Same version, mutated artifact identity → rejected.
    let mut forged = payload("2.0.0", 6);
    forged["artifacts"][0]["sha256"] = serde_json::json!("b".repeat(64));
    let forged = verify_envelope_bytes(&envelope(&forged), &trust).unwrap();
    assert!(evaluate_manifest(&state, &forged, Some(GOOD_DATE), GOOD_DATE).is_err());
}

// ── §A.11 mandated: candidate self-check across a real process boundary ───────

#[test]
fn upgrade_probe_entry_self_checks_the_running_binary() {
    let exe = env!("CARGO_BIN_EXE_libra");
    let version = installed_version_string(exe);
    let home = tempfile::tempdir().unwrap();
    // Correct version → exit 0.
    let ok = Command::new(exe)
        .env("HOME", home.path())
        .args([
            "__upgrade-probe",
            "--kind",
            "post-install",
            "--expected-version",
            &version,
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "probe should pass for the running version"
    );
    assert!(
        ok.stdout.is_empty() && ok.stderr.is_empty(),
        "probe is silent"
    );
    // Wrong version → nonzero, still silent, and does NOT run a user command.
    let bad = Command::new(exe)
        .env("HOME", home.path())
        .args([
            "__upgrade-probe",
            "--kind",
            "version",
            "--expected-version",
            "0.0.0-nope",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    // Malformed probe fails closed.
    let malformed = Command::new(exe)
        .env("HOME", home.path())
        .args([
            "__upgrade-probe",
            "--kind",
            "bogus",
            "--expected-version",
            &version,
        ])
        .output()
        .unwrap();
    assert_eq!(malformed.status.code(), Some(1));
}

/// The detached background worker (`libra __upgrade-background`) must exit 0
/// and print nothing even for a non-upgrade-manageable dev build: it runs
/// only the auto check (which silently skips — here the temp `LIBRA_HOME`
/// makes the effective mode `off`) and never a user command.
#[test]
fn upgrade_background_worker_is_silent_and_exits_zero_for_a_dev_build() {
    let exe = env!("CARGO_BIN_EXE_libra");
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(exe)
        .env("HOME", home.path())
        .arg("__upgrade-background")
        .env("LIBRA_HOME", home.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "the background worker must be silent"
    );
}

fn installed_version_string(exe: &str) -> String {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(exe)
        .env("HOME", home.path())
        .arg("--version")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .rsplit(' ')
        .next()
        .unwrap()
        .to_string()
}

// ── §A.11 mandated: transaction install + recovery across a fresh dir ─────────

fn marker_for(version: &str, bytes: &[u8]) -> InstallMarker {
    InstallMarker {
        schema_version: 1,
        installed_at: "2026-07-17T00:00:00Z".into(),
        install_source: OFFICIAL_INSTALL_SOURCE.into(),
        platform: "darwin-arm64".into(),
        version: version.into(),
        sha256: hex::encode(sha2::Sha256::digest(bytes)),
        size: bytes.len() as u64,
        manifest_key_id: "test-key-1".into(),
        channel: Some(UpgradeChannel::Stable),
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

#[test]
fn upgrade_present_txn_commit_then_marker_is_official() {
    let (_g, dir) = owned_dir();
    dir.write_file_atomic(TARGET_BINARY_NAME, b"OLD", 0o755)
        .unwrap();
    dir.write_file_atomic(CANDIDATE_NAME, b"NEW", 0o755)
        .unwrap();
    let old_marker = marker_for("1.0.0", b"OLD");
    libra::internal::upgrade::marker::write_marker(&dir, &old_marker).unwrap();

    let pass = |_: &InstallDir| Ok::<bool, TxnError>(true);
    let outcome = txn::run_install(
        &dir,
        OldTarget::Present {
            hash: hash(b"OLD"),
            marker_snapshot: Some(old_marker),
        },
        "2.0.0",
        &hash(b"NEW"),
        marker_for("2.0.0", b"NEW"),
        UpgradeState::default(),
        &pass,
        None,
    )
    .unwrap();
    assert_eq!(outcome, TxnOutcome::Installed);
    assert_eq!(
        dir.read_file(TARGET_BINARY_NAME).unwrap().as_deref(),
        Some(&b"NEW"[..])
    );
    let m = official_marker_for_target(&dir, "darwin-arm64")
        .unwrap()
        .unwrap();
    assert_eq!(m.version, "2.0.0");
}

#[test]
fn upgrade_present_probe_failure_rolls_back_and_restores_marker() {
    // A failing post-install probe on an upgrade must restore the previous
    // target byte-for-byte and its marker, then leave no transaction behind.
    let (_g, dir) = owned_dir();
    dir.write_file_atomic(TARGET_BINARY_NAME, b"OLD", 0o755)
        .unwrap();
    dir.write_file_atomic(CANDIDATE_NAME, b"NEW", 0o755)
        .unwrap();
    let old_marker = marker_for("1.0.0", b"OLD");
    libra::internal::upgrade::marker::write_marker(&dir, &old_marker).unwrap();

    let fail = |_: &InstallDir| Ok::<bool, TxnError>(false);
    let outcome = txn::run_install(
        &dir,
        OldTarget::Present {
            hash: hash(b"OLD"),
            marker_snapshot: Some(old_marker),
        },
        "2.0.0",
        &hash(b"NEW"),
        marker_for("2.0.0", b"NEW"),
        UpgradeState::default(),
        &fail,
        None,
    )
    .unwrap();
    assert_eq!(outcome, TxnOutcome::RolledBack);
    assert_eq!(
        dir.read_file(TARGET_BINARY_NAME).unwrap().as_deref(),
        Some(&b"OLD"[..])
    );
    let m = official_marker_for_target(&dir, "darwin-arm64")
        .unwrap()
        .unwrap();
    assert_eq!(m.version, "1.0.0");
    // A subsequent recovery finds nothing to do.
    let pass = |_: &InstallDir| Ok::<bool, TxnError>(true);
    assert_eq!(txn::recover(&dir, &pass).unwrap(), TxnOutcome::NoOp);
}

// Guard: this whole target requires the feature; without it, `cargo test --all`
// skips it (required-features). Provide a trivial reachable test so the target
// is not "empty" on platforms where the cfg holds.
#[test]
fn upgrade_platform_matrix_is_the_release_matrix() {
    assert_eq!(Platform::RELEASE_MATRIX.len(), 4);
    assert!(Path::new(env!("CARGO_BIN_EXE_libra")).exists());
}

// ── manual `libra upgrade` core (check → floors → revalidate → transact) ─────

use libra::internal::upgrade::{
    orchestrator::{ManualCheckOutcome, ManualInstallReport, manual_test_hooks},
    state::read_state,
};

/// Make `dir` an official install: a target named `libra` plus a marker
/// whose platform/sha256/size validate against it (§A.2).
fn seed_official_install(dir: &InstallDir, root: &std::path::Path) {
    let bytes = b"manual-flow fake target binary";
    std::fs::write(root.join(TARGET_BINARY_NAME), bytes).unwrap();
    libra::internal::upgrade::marker::write_marker(
        dir,
        &marker_for(env!("CARGO_PKG_VERSION"), bytes),
    )
    .unwrap();
}

/// Without a validating official marker the manual core refuses before any
/// state or decision work — the §A.2 gate is inside the shared core, so the
/// hooks (and this test) exercise the REAL gate.
#[tokio::test]
async fn manual_check_without_a_marker_is_not_official() {
    let trust = install_test_trust();
    let (guard, _dir) = owned_dir();
    let outcome = manual_test_hooks::manual_check_from_parts(
        guard.path().canonicalize().unwrap().as_path(),
        Platform::DarwinArm64,
        &envelope(&payload("99.0.0", 7)),
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ManualCheckOutcome::NotOfficialInstall));
}

/// The check must persist the accepted manifest's monotone floors BEFORE
/// returning `Available` — the confirmation window is unbounded, and a
/// concurrent process must see the new control floor at once.
#[tokio::test]
async fn manual_check_persists_floors_before_offering_the_install() {
    let trust = install_test_trust();
    let (guard, dir) = owned_dir();
    seed_official_install(&dir, &guard.path().canonicalize().unwrap());
    let env = envelope(&payload("99.0.0", 7));

    let outcome = manual_test_hooks::manual_check_from_parts(
        guard.path().canonicalize().unwrap().as_path(),
        Platform::DarwinArm64,
        &env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .expect("check succeeds");
    let ManualCheckOutcome::Available(upgrade) = outcome else {
        panic!("a newer signed version must be offered");
    };
    assert_eq!(upgrade.latest().to_string(), "99.0.0");
    // Floors are already durable, without install() or any decline step.
    let state = read_state(&dir).unwrap();
    assert_eq!(
        state
            .channel_state(UpgradeChannel::Stable)
            .max_control_revision,
        7,
        "accepted control revision must be durable at Available time"
    );
}

/// A pause published during the confirmation window wins: install() (here
/// its injected-envelope core) re-decides and refuses the stale plan.
#[tokio::test]
async fn manual_install_recheck_honours_a_pause_published_meanwhile() {
    let trust = install_test_trust();
    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    seed_official_install(&dir, &root);
    let offer = envelope(&payload("99.0.0", 7));
    let outcome = manual_test_hooks::manual_check_from_parts(
        &root,
        Platform::DarwinArm64,
        &offer,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .unwrap();
    let ManualCheckOutcome::Available(upgrade) = outcome else {
        panic!("offer expected");
    };

    let mut paused = payload("99.0.0", 8);
    paused["paused"] = serde_json::json!(true);
    let report = manual_test_hooks::install_with_envelope_and_candidate(
        *upgrade,
        &envelope(&paused),
        Some(GOOD_DATE),
        GOOD_DATE,
        b"never-used".to_vec(),
        &trust,
    )
    .await
    .expect("recheck path must not error");
    match report {
        ManualInstallReport::ControlChanged { detail } => {
            assert!(detail.contains("PAUSED"), "detail must say why: {detail}");
        }
        other => panic!("a pause must refuse the stale plan, got {other:?}"),
    }
    // The pause round's floors advanced too.
    assert_eq!(
        read_state(&dir)
            .unwrap()
            .channel_state(UpgradeChannel::Stable)
            .max_control_revision,
        8
    );
}

/// With the §A.5 lock held by another process, the manual install reports
/// `NotApplied` (and errors nothing) — floors were already persisted.
#[tokio::test]
async fn manual_install_reports_not_applied_while_the_lock_is_held() {
    let trust = install_test_trust();
    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    seed_official_install(&dir, &root);
    let offer = envelope(&payload("99.0.0", 7));
    let outcome = manual_test_hooks::manual_check_from_parts(
        &root,
        Platform::DarwinArm64,
        &offer,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .unwrap();
    let ManualCheckOutcome::Available(upgrade) = outcome else {
        panic!("offer expected");
    };

    let _held = dir.try_lock().unwrap().expect("lock acquired by the test");
    let report = manual_test_hooks::install_with_envelope_and_candidate(
        *upgrade,
        &offer,
        Some(GOOD_DATE),
        GOOD_DATE,
        b"candidate-bytes".to_vec(),
        &trust,
    )
    .await
    .expect("lock contention is not an error");
    assert_eq!(report, ManualInstallReport::NotApplied);
}

/// Skip reasons map onto the friendly outcome vocabulary.
#[tokio::test]
async fn manual_check_maps_paused_and_revoked_to_their_outcomes() {
    let trust = install_test_trust();

    let (guard, dir_a) = owned_dir();
    seed_official_install(&dir_a, &guard.path().canonicalize().unwrap());
    let mut paused = payload("99.0.0", 3);
    paused["paused"] = serde_json::json!(true);
    let outcome = manual_test_hooks::manual_check_from_parts(
        guard.path().canonicalize().unwrap().as_path(),
        Platform::DarwinArm64,
        &envelope(&paused),
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ManualCheckOutcome::Paused { .. }));

    let (guard2, dir_b) = owned_dir();
    seed_official_install(&dir_b, &guard2.path().canonicalize().unwrap());
    let mut revoked = payload("99.0.0", 3);
    revoked["revoked_versions"] = serde_json::json!(["99.0.0"]);
    let outcome = manual_test_hooks::manual_check_from_parts(
        guard2.path().canonicalize().unwrap().as_path(),
        Platform::DarwinArm64,
        &envelope(&revoked),
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ManualCheckOutcome::RevokedLatest { .. }));

    let (guard3, dir_c) = owned_dir();
    seed_official_install(&dir_c, &guard3.path().canonicalize().unwrap());
    let outcome = manual_test_hooks::manual_check_from_parts(
        guard3.path().canonicalize().unwrap().as_path(),
        Platform::DarwinArm64,
        &envelope(&payload("0.0.1", 3)),
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ManualCheckOutcome::UpToDate { .. }));
}

// ── CH-06b: dual-channel CLI switch, downgrade gate, forgery & beta->stable ──

fn channel_payload(
    channel: UpgradeChannel,
    version: &str,
    control: u64,
    candidate_bytes: &[u8],
) -> serde_json::Value {
    channel_payload_with_generation(channel, version, control, 1, candidate_bytes)
}

fn channel_payload_with_generation(
    channel: UpgradeChannel,
    version: &str,
    control: u64,
    min_key_generation: u32,
    candidate_bytes: &[u8],
) -> serde_json::Value {
    let sha = hash(candidate_bytes);
    let size = candidate_bytes.len() as u64;
    let artifacts: Vec<_> = Platform::RELEASE_MATRIX
        .iter()
        .map(|p| {
            let url = match channel {
                UpgradeChannel::Stable => {
                    format!("https://download.libra.tools/libra/releases/v{version}/libra-{p}")
                }
                UpgradeChannel::Beta => {
                    format!("https://download.libra.tools/libra/releases/beta/v{version}/libra-{p}")
                }
            };
            serde_json::json!({
                "platform": p.as_str(),
                "url": url,
                "sha256": sha,
                "size": size,
            })
        })
        .collect();
    serde_json::json!({
        "channel": channel.as_str(),
        "version": version,
        "control_revision": control,
        "published_at": "2026-07-01T00:00:00Z",
        "expires_at": "2026-09-29T00:00:00Z",
        "min_key_generation": min_key_generation,
        "paused": false,
        "revoked_versions": [],
        "artifacts": artifacts,
    })
}

fn seed_official_channel_install(
    dir: &InstallDir,
    root: &std::path::Path,
    platform: Platform,
    channel: Option<UpgradeChannel>,
    target_bytes: &[u8],
) {
    dir.write_file_atomic(TARGET_BINARY_NAME, target_bytes, 0o755)
        .unwrap();
    let marker = InstallMarker {
        schema_version: 1,
        installed_at: "2026-07-17T00:00:00Z".into(),
        install_source: OFFICIAL_INSTALL_SOURCE.into(),
        platform: platform.as_str().into(),
        version: env!("CARGO_PKG_VERSION").into(),
        sha256: hash(target_bytes),
        size: target_bytes.len() as u64,
        manifest_key_id: "test-key-1".into(),
        channel,
    };
    libra::internal::upgrade::marker::write_marker(dir, &marker).unwrap();
    assert!(root.join(TARGET_BINARY_NAME).exists());
}

fn json_output_config() -> libra::utils::output::OutputConfig {
    libra::utils::output::OutputConfig {
        json_format: Some(libra::utils::output::JsonFormat::Compact),
        ..libra::utils::output::OutputConfig::default()
    }
}

/// (a) `stable -> beta` same-version switch via CLI + orchestrator updates the
/// binary, stamps `InstallMarker.channel = Some(Beta)`, and persists
/// `settings.json` channel = `"beta"` only AFTER post-install probe passes.
#[tokio::test]
#[serial_test::serial(env)]
async fn ch06b_stable_to_beta_same_version_switch_persists_channel_after_probe() {
    use libra::{
        command::upgrade::{UpgradeArgs, cli_test_hooks},
        internal::upgrade::{
            home::LIBRA_HOME_ENV,
            settings::{UpgradeMode, read_channel, read_mode, write_channel, write_mode},
        },
        utils::output::OutputConfig,
    };

    let trust = install_test_trust();
    let home = tempfile::tempdir().unwrap();
    let _env = libra::utils::test::ScopedEnvVar::set(LIBRA_HOME_ENV, home.path());
    write_mode(UpgradeMode::Manual).unwrap();
    write_channel(UpgradeChannel::Stable).unwrap();

    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    let old_bin = b"#!/bin/sh\n# stable binary\nexit 0\n";
    let new_bin = b"#!/bin/sh\n# beta binary\nexit 0\n";
    seed_official_channel_install(
        &dir,
        &root,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Stable),
        old_bin,
    );

    let same_ver = env!("CARGO_PKG_VERSION");
    let beta_env = envelope(&channel_payload(UpgradeChannel::Beta, same_ver, 3, new_bin));

    let outcome = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        false,
    )
    .await
    .expect("same-version stable -> beta switch must be offered");
    assert!(matches!(outcome, ManualCheckOutcome::Available(_)));

    // Before install commits, settings.json must remain stable.
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));

    let beta_env_for_install = beta_env.clone();
    let trust_for_install = trust.clone();
    let candidate = new_bin.to_vec();
    let stdout = cli_test_hooks::run_upgrade_outcome(
        UpgradeArgs {
            check: false,
            yes: true,
            channel: Some(UpgradeChannel::Beta),
            allow_downgrade: false,
        },
        &OutputConfig::default(),
        UpgradeChannel::Stable,
        UpgradeChannel::Beta,
        outcome,
        false,
        |_| panic!("--yes must not prompt"),
        move |upgrade| {
            Box::pin(async move {
                manual_test_hooks::install_with_envelope_and_candidate(
                    upgrade,
                    &beta_env_for_install,
                    Some(GOOD_DATE),
                    GOOD_DATE,
                    candidate,
                    &trust_for_install,
                )
                .await
            })
        },
    )
    .await
    .expect("stable -> beta install must succeed");

    assert!(
        stdout.contains("channel: stable -> beta"),
        "human output must show channel transition: {stdout}"
    );
    assert!(
        !stdout.contains("libra-migrate --to sqlite"),
        "stable -> beta must not emit beta->stable migration warning: {stdout}"
    );

    // Binary updated, marker channel stamped, settings.json persisted preserving mode.
    assert_eq!(
        dir.read_file(TARGET_BINARY_NAME).unwrap().as_deref(),
        Some(&new_bin[..])
    );
    let marker = official_marker_for_target(&dir, Platform::LinuxAmd64.as_str())
        .unwrap()
        .expect("official marker must exist");
    assert_eq!(marker.channel, Some(UpgradeChannel::Beta));
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Beta));
    assert_eq!(read_mode().unwrap(), Some(UpgradeMode::Manual));
}

/// (b) Cross-channel downgrade blocked by default (target version < installed
/// version without `--allow-downgrade`) fails closed and leaves `settings.json`
/// untouched.
#[tokio::test]
#[serial_test::serial(env)]
async fn ch06b_cross_channel_downgrade_blocked_by_default_preserves_settings() {
    use libra::{
        command::upgrade::manual_error_to_cli,
        internal::upgrade::{
            home::LIBRA_HOME_ENV,
            orchestrator::ManualUpgradeError,
            settings::{UpgradeMode, read_channel, write_channel, write_mode},
        },
        utils::error::StableErrorCode,
    };

    let trust = install_test_trust();
    let home = tempfile::tempdir().unwrap();
    let _env = libra::utils::test::ScopedEnvVar::set(LIBRA_HOME_ENV, home.path());
    write_mode(UpgradeMode::Auto).unwrap();
    write_channel(UpgradeChannel::Stable).unwrap();

    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    let old_bin = b"#!/bin/sh\nexit 0\n";
    seed_official_channel_install(
        &dir,
        &root,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Stable),
        old_bin,
    );

    // 0.0.1 is strictly older than CARGO_PKG_VERSION.
    let older_beta_env = envelope(&channel_payload(UpgradeChannel::Beta, "0.0.1", 4, old_bin));
    let err = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &older_beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        false,
    )
    .await
    .err()
    .expect("cross-channel downgrade without --allow-downgrade must fail closed");
    assert!(matches!(
        err,
        ManualUpgradeError::CrossChannelDowngradeBlocked {
            installed_channel: UpgradeChannel::Stable,
            target_channel: UpgradeChannel::Beta,
            manifest: ReleaseVersion(0, 0, 1),
            ..
        }
    ));
    let cli_err = manual_error_to_cli("upgrade check failed", err);
    assert_eq!(
        cli_err.stable_code(),
        StableErrorCode::ConflictOperationBlocked
    );
    assert!(
        cli_err.message().contains("--allow-downgrade"),
        "error must explain --allow-downgrade: {}",
        cli_err.message()
    );
    // settings.json channel remains untouched.
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));
}

/// (c) Cross-channel downgrade permitted with `--channel <other> --allow-downgrade`
/// (interactive confirmation warns prominently and defaults to No; `-y` installs),
/// AND still respects target-channel `max_seen` and global `generation_floor`.
#[tokio::test]
#[serial_test::serial(env)]
async fn ch06b_cross_channel_downgrade_with_flag_warns_installs_and_enforces_floors() {
    use libra::{
        command::upgrade::{UpgradeArgs, cli_test_hooks},
        internal::upgrade::{
            home::LIBRA_HOME_ENV,
            orchestrator::ManualUpgradeError,
            settings::{UpgradeMode, read_channel, write_channel, write_mode},
            state::{StateRejection, write_state},
        },
        utils::output::OutputConfig,
    };

    let trust = install_test_trust();
    let home = tempfile::tempdir().unwrap();
    let _env = libra::utils::test::ScopedEnvVar::set(LIBRA_HOME_ENV, home.path());
    write_mode(UpgradeMode::Manual).unwrap();
    write_channel(UpgradeChannel::Stable).unwrap();

    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    let old_bin = b"#!/bin/sh\n# stable\nexit 0\n";
    let older_beta_bin = b"#!/bin/sh\n# beta 0.0.2\nexit 0\n";
    seed_official_channel_install(
        &dir,
        &root,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Stable),
        old_bin,
    );

    let older_beta_env = envelope(&channel_payload(
        UpgradeChannel::Beta,
        "0.0.2",
        5,
        older_beta_bin,
    ));

    // Interactive prompt warns about downgrade and defaults to No; declining keeps settings stable.
    let outcome_decline = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &older_beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        true,
    )
    .await
    .expect("allow_downgrade=true must allow check");
    let mut saw_downgrade_prompt = false;
    let declined_out = cli_test_hooks::run_upgrade_outcome(
        UpgradeArgs {
            check: false,
            yes: false,
            channel: Some(UpgradeChannel::Beta),
            allow_downgrade: true,
        },
        &OutputConfig::default(),
        UpgradeChannel::Stable,
        UpgradeChannel::Beta,
        outcome_decline,
        true,
        |prompt| {
            saw_downgrade_prompt = true;
            assert!(
                !prompt.default_yes,
                "downgrade confirmation prompt must default to No"
            );
            let joined = prompt.lines.join("\n");
            assert!(joined.contains("VERSION DOWNGRADE"), "{joined}");
            assert!(
                joined.contains(&format!("v{} -> v0.0.2", env!("CARGO_PKG_VERSION"))),
                "{joined}"
            );
            Ok(false)
        },
        |_| panic!("declined downgrade must not install"),
    )
    .await
    .expect("declining returns Ok");
    assert!(saw_downgrade_prompt);
    assert!(declined_out.contains("upgrade cancelled"), "{declined_out}");
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));

    // Accepting with `-y` installs v0.0.2, updates marker & settings.json.
    let outcome_install = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &older_beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        true,
    )
    .await
    .expect("check succeeds");
    let env_clone = older_beta_env.clone();
    let trust_clone = trust.clone();
    let candidate = older_beta_bin.to_vec();
    let installed_out = cli_test_hooks::run_upgrade_outcome(
        UpgradeArgs {
            check: false,
            yes: true,
            channel: Some(UpgradeChannel::Beta),
            allow_downgrade: true,
        },
        &OutputConfig::default(),
        UpgradeChannel::Stable,
        UpgradeChannel::Beta,
        outcome_install,
        false,
        |_| panic!("--yes must not prompt"),
        move |upgrade| {
            Box::pin(async move {
                manual_test_hooks::install_with_envelope_and_candidate(
                    upgrade,
                    &env_clone,
                    Some(GOOD_DATE),
                    GOOD_DATE,
                    candidate,
                    &trust_clone,
                )
                .await
            })
        },
    )
    .await
    .expect("downgrade install with -y must succeed");
    assert!(
        installed_out.contains("downgraded and switched to v0.0.2 (channel: stable -> beta)"),
        "{installed_out}"
    );
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Beta));
    let marker = official_marker_for_target(&dir, Platform::LinuxAmd64.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(marker.channel, Some(UpgradeChannel::Beta));
    assert_eq!(marker.version, "0.0.2");

    // Still subject to target-channel anti-rollback (`max_seen`): a beta v0.0.1
    // envelope is rejected because beta slot already saw v0.0.2!
    let (guard2, dir2) = owned_dir();
    let root2 = guard2.path().canonicalize().unwrap();
    seed_official_channel_install(
        &dir2,
        &root2,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Stable),
        old_bin,
    );
    let mut seeded_state = UpgradeState::default();
    seeded_state
        .channel_state_mut(UpgradeChannel::Beta)
        .max_seen = Some("0.0.2".into());
    write_state(&dir2, &seeded_state).unwrap();
    let even_older_beta = envelope(&channel_payload(UpgradeChannel::Beta, "0.0.1", 6, old_bin));
    let err_slot = manual_test_hooks::manual_check_from_parts_for_channel(
        &root2,
        Platform::LinuxAmd64,
        &even_older_beta,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        true,
    )
    .await
    .err()
    .expect("target channel max_seen must still block rollback");
    assert!(matches!(
        err_slot,
        ManualUpgradeError::Verify(FlowError::State(StateRejection::VersionRollback { .. }))
    ));

    // And still subject to global `generation_floor`!
    let mut gen_state = UpgradeState {
        generation_floor: 2,
        ..Default::default()
    };
    gen_state.channel_state_mut(UpgradeChannel::Beta).max_seen = None;
    write_state(&dir2, &gen_state).unwrap();
    let err_gen = manual_test_hooks::manual_check_from_parts_for_channel(
        &root2,
        Platform::LinuxAmd64,
        &older_beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        true,
    )
    .await
    .err()
    .expect("global generation_floor must still block lower-gen signer");
    assert!(matches!(
        err_gen,
        ManualUpgradeError::Verify(FlowError::State(
            StateRejection::SignerGenerationBelowFloor { .. }
        ))
    ));
}

/// (d) `--allow-downgrade` without `--channel`, or with same-channel `--channel`,
/// or invalid/padded `--channel` values fail closed with `LBR-CLI-002` (exit 129)
/// across the real `libra` CLI process boundary.
#[test]
fn ch06b_cli_allow_downgrade_and_invalid_channel_fail_closed_with_exit_129() {
    let exe = env!("CARGO_BIN_EXE_libra");
    let home = tempfile::tempdir().unwrap();

    // 1. --allow-downgrade without --channel -> LBR-CLI-002, exit 129.
    let out = Command::new(exe)
        .env("HOME", home.path())
        .args(["upgrade", "--allow-downgrade"])
        .env("LIBRA_HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(129));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(combined.contains("LBR-CLI-002"), "got: {combined}");

    // 2. --channel stable --allow-downgrade when already on stable -> LBR-CLI-002, exit 129.
    let out_same = Command::new(exe)
        .env("HOME", home.path())
        .args(["upgrade", "--channel", "stable", "--allow-downgrade"])
        .env("LIBRA_HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(out_same.status.code(), Some(129));
    let combined_same = format!(
        "{}{}",
        String::from_utf8_lossy(&out_same.stdout),
        String::from_utf8_lossy(&out_same.stderr)
    );
    assert!(
        combined_same.contains("LBR-CLI-002"),
        "got: {combined_same}"
    );

    // 3. Official install on `beta` (copied real binary + beta marker):
    //    --channel beta --allow-downgrade -> LBR-CLI-002, exit 129!
    if let Some(current_platform) = Platform::current() {
        let (install_guard, install_dir) = owned_dir();
        let install_root = install_guard.path().canonicalize().unwrap();
        let bin_bytes = std::fs::read(exe).unwrap();
        seed_official_channel_install(
            &install_dir,
            &install_root,
            current_platform,
            Some(UpgradeChannel::Beta),
            &bin_bytes,
        );
        let copied_exe = install_root.join(TARGET_BINARY_NAME);
        let out_beta_same = Command::new(&copied_exe)
            .env("HOME", home.path())
            .args(["upgrade", "--channel", "beta", "--allow-downgrade"])
            .env("LIBRA_HOME", home.path())
            .output()
            .unwrap();
        assert_eq!(
            out_beta_same.status.code(),
            Some(129),
            "stderr: {}",
            String::from_utf8_lossy(&out_beta_same.stderr)
        );
        let combined_beta = format!(
            "{}{}",
            String::from_utf8_lossy(&out_beta_same.stdout),
            String::from_utf8_lossy(&out_beta_same.stderr)
        );
        assert!(
            combined_beta.contains("LBR-CLI-002"),
            "got: {combined_beta}"
        );
    }

    // 4. Unknown or whitespace-padded --channel rejected with exit 129 / LBR-CLI-002.
    for bad in ["nightly", " beta ", "stable\n", ""] {
        let out_bad = Command::new(exe)
            .env("HOME", home.path())
            .args(["upgrade", "--channel", bad])
            .env("LIBRA_HOME", home.path())
            .output()
            .unwrap();
        assert_eq!(
            out_bad.status.code(),
            Some(129),
            "bad channel {bad:?} must exit 129"
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out_bad.stdout),
            String::from_utf8_lossy(&out_bad.stderr)
        );
        assert!(text.contains("LBR-CLI-002"), "bad channel {bad:?}: {text}");
    }
}

/// (e) Rollback on verify/pre-probe/post-probe failure preserves original
/// `settings.json` channel, original binary, and original `InstallMarker.channel`.
#[tokio::test]
#[serial_test::serial(env)]
async fn ch06b_rollback_on_probe_or_verify_failure_preserves_settings_channel() {
    use libra::internal::upgrade::{
        home::LIBRA_HOME_ENV,
        settings::{UpgradeMode, read_channel, read_mode, write_channel, write_mode},
    };

    let trust = install_test_trust();
    let home = tempfile::tempdir().unwrap();
    let _env = libra::utils::test::ScopedEnvVar::set(LIBRA_HOME_ENV, home.path());
    write_mode(UpgradeMode::Auto).unwrap();
    write_channel(UpgradeChannel::Stable).unwrap();

    let old_bin = b"#!/bin/sh\n# original stable\nexit 0\n";
    // Passes pre-install probe ($3 == "pre-install"), fails post-install ($3 == "post-install").
    let failing_post_bin =
        b"#!/bin/sh\nif [ \"$3\" = \"post-install\" ]; then exit 1; fi\nexit 0\n";
    let same_ver = env!("CARGO_PKG_VERSION");

    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    seed_official_channel_install(
        &dir,
        &root,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Stable),
        old_bin,
    );
    let beta_env = envelope(&channel_payload(
        UpgradeChannel::Beta,
        same_ver,
        5,
        failing_post_bin,
    ));
    let ManualCheckOutcome::Available(upgrade) =
        manual_test_hooks::manual_check_from_parts_for_channel(
            &root,
            Platform::LinuxAmd64,
            &beta_env,
            Some(GOOD_DATE),
            GOOD_DATE,
            &trust,
            UpgradeChannel::Beta,
            true,
            false,
        )
        .await
        .expect("check ok")
    else {
        panic!("expected Available");
    };

    let report = manual_test_hooks::install_with_envelope_and_candidate(
        *upgrade,
        &beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        failing_post_bin.to_vec(),
        &trust,
    )
    .await
    .expect("post-probe failure maps to RolledBack");
    assert_eq!(report, ManualInstallReport::RolledBack);

    // Original binary, marker channel, and settings.json (channel + mode) preserved!
    assert_eq!(
        dir.read_file(TARGET_BINARY_NAME).unwrap().as_deref(),
        Some(&old_bin[..])
    );
    let restored = official_marker_for_target(&dir, Platform::LinuxAmd64.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(restored.channel, Some(UpgradeChannel::Stable));
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));
    assert_eq!(read_mode().unwrap(), Some(UpgradeMode::Auto));
}

/// (f) Cross-channel forged manifest (e.g. `stable` manifest returned for a
/// `beta` channel request, or `beta` manifest returned for a `stable` request)
/// fails closed and leaves `settings.json` untouched.
#[tokio::test]
#[serial_test::serial(env)]
async fn ch06b_cross_channel_forged_manifest_fails_closed() {
    use libra::internal::upgrade::{
        home::LIBRA_HOME_ENV,
        manifest::ManifestError,
        orchestrator::ManualUpgradeError,
        settings::{read_channel, write_channel},
    };

    let trust = install_test_trust();
    let home = tempfile::tempdir().unwrap();
    let _env = libra::utils::test::ScopedEnvVar::set(LIBRA_HOME_ENV, home.path());
    write_channel(UpgradeChannel::Stable).unwrap();

    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    let bin = b"#!/bin/sh\nexit 0\n";
    seed_official_channel_install(
        &dir,
        &root,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Stable),
        bin,
    );

    // Request beta, serve a validly-signed stable manifest -> must fail closed.
    let stable_env = envelope(&channel_payload(UpgradeChannel::Stable, "99.0.0", 7, bin));
    let err = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &stable_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Beta,
        true,
        false,
    )
    .await
    .err()
    .expect("stable manifest returned for beta request must fail closed");
    assert!(matches!(
        err,
        ManualUpgradeError::Verify(FlowError::Manifest(ManifestError::PayloadInvalid(_)))
    ));
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));

    // Reverse: request stable, serve a validly-signed beta manifest -> must fail closed.
    let beta_env = envelope(&channel_payload(UpgradeChannel::Beta, "99.0.0", 7, bin));
    let err_rev = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &beta_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Stable,
        true,
        false,
    )
    .await
    .err()
    .expect("beta manifest returned for stable request must fail closed");
    assert!(matches!(
        err_rev,
        ManualUpgradeError::Verify(FlowError::Manifest(ManifestError::PayloadInvalid(_)))
    ));
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));
}

/// (g) `beta -> stable` switch surfaces `libra-migrate --to sqlite` guidance in
/// `--check`, confirmation prompt, and completion output, AND `--json` includes
/// `channel`, `current_channel`, and `target_channel` alongside existing keys.
#[tokio::test]
#[serial_test::serial(env)]
async fn ch06b_beta_to_stable_surfaces_migration_guidance_and_json_channel_fields() {
    use libra::{
        command::upgrade::{UpgradeArgs, cli_test_hooks},
        internal::upgrade::{
            home::LIBRA_HOME_ENV,
            settings::{read_channel, write_channel},
        },
        utils::output::OutputConfig,
    };

    let trust = install_test_trust();
    let home = tempfile::tempdir().unwrap();
    let _env = libra::utils::test::ScopedEnvVar::set(LIBRA_HOME_ENV, home.path());
    write_channel(UpgradeChannel::Beta).unwrap();

    // 1. Real CLI `--json upgrade --check --channel stable` emits channel fields
    //    and preserves backward-compatible status/installed/latest keys.
    let exe = env!("CARGO_BIN_EXE_libra");
    let cli_json = Command::new(exe)
        .env("HOME", home.path())
        .args(["--json", "upgrade", "--check", "--channel", "stable"])
        .env("LIBRA_HOME", home.path())
        .output()
        .unwrap();
    assert!(
        cli_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cli_json.stderr)
    );
    let parsed_cli: serde_json::Value =
        serde_json::from_slice(&cli_json.stdout).expect("valid JSON envelope");
    assert_eq!(parsed_cli["ok"], true);
    assert_eq!(parsed_cli["command"], "upgrade");
    assert!(parsed_cli["data"].get("status").is_some());
    assert!(parsed_cli["data"].get("installed").is_some());
    assert!(parsed_cli["data"].get("latest").is_some());
    assert_eq!(parsed_cli["data"]["channel"], "stable");
    assert_eq!(parsed_cli["data"]["current_channel"], "beta");
    assert_eq!(parsed_cli["data"]["target_channel"], "stable");

    // 2. Full `beta -> stable` check (human & JSON), confirmation prompt, and install.
    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();
    let beta_bin = b"#!/bin/sh\n# beta\nexit 0\n";
    let stable_bin = b"#!/bin/sh\n# stable\nexit 0\n";
    seed_official_channel_install(
        &dir,
        &root,
        Platform::LinuxAmd64,
        Some(UpgradeChannel::Beta),
        beta_bin,
    );
    let same_ver = env!("CARGO_PKG_VERSION");
    let stable_env = envelope(&channel_payload(
        UpgradeChannel::Stable,
        same_ver,
        4,
        stable_bin,
    ));

    // --check human output includes channel transition and `libra-migrate --to sqlite`.
    let check_outcome = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &stable_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Stable,
        true,
        false,
    )
    .await
    .expect("beta -> stable check must succeed");
    let check_human = cli_test_hooks::run_upgrade_outcome(
        UpgradeArgs {
            check: true,
            yes: false,
            channel: Some(UpgradeChannel::Stable),
            allow_downgrade: false,
        },
        &OutputConfig::default(),
        UpgradeChannel::Beta,
        UpgradeChannel::Stable,
        check_outcome,
        false,
        |_| panic!("--check must not prompt"),
        |_| panic!("--check must not install"),
    )
    .await
    .expect("human check ok");
    assert!(
        check_human.contains("channel: beta -> stable"),
        "{check_human}"
    );
    assert!(
        check_human.contains("libra-migrate --to sqlite"),
        "human --check must warn about Redb migration: {check_human}"
    );

    // --check --json output includes channel fields + migration_warning cleanly.
    let check_json_outcome = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &stable_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Stable,
        true,
        false,
    )
    .await
    .expect("check ok");
    let check_json_raw = cli_test_hooks::run_upgrade_outcome(
        UpgradeArgs {
            check: true,
            yes: false,
            channel: Some(UpgradeChannel::Stable),
            allow_downgrade: false,
        },
        &json_output_config(),
        UpgradeChannel::Beta,
        UpgradeChannel::Stable,
        check_json_outcome,
        false,
        |_| panic!("--check must not prompt"),
        |_| panic!("--check must not install"),
    )
    .await
    .expect("json check ok");
    let check_json: serde_json::Value = serde_json::from_str(&check_json_raw).unwrap();
    assert_eq!(check_json["data"]["status"], "available");
    assert_eq!(check_json["data"]["installed"], same_ver);
    assert_eq!(check_json["data"]["latest"], same_ver);
    assert_eq!(check_json["data"]["channel"], "stable");
    assert_eq!(check_json["data"]["current_channel"], "beta");
    assert_eq!(check_json["data"]["target_channel"], "stable");
    assert!(
        check_json["data"]["migration_warning"]
            .as_str()
            .unwrap()
            .contains("libra-migrate --to sqlite")
    );

    // Interactive install: confirmation prompt AND completion output both surface
    // `libra-migrate --to sqlite`, and settings.json updates to `stable`.
    let install_outcome = manual_test_hooks::manual_check_from_parts_for_channel(
        &root,
        Platform::LinuxAmd64,
        &stable_env,
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
        UpgradeChannel::Stable,
        true,
        false,
    )
    .await
    .expect("check ok");
    let env_clone = stable_env.clone();
    let trust_clone = trust.clone();
    let candidate = stable_bin.to_vec();
    let mut prompt_warned = false;
    let install_out = cli_test_hooks::run_upgrade_outcome(
        UpgradeArgs {
            check: false,
            yes: false,
            channel: Some(UpgradeChannel::Stable),
            allow_downgrade: false,
        },
        &OutputConfig::default(),
        UpgradeChannel::Beta,
        UpgradeChannel::Stable,
        install_outcome,
        true,
        |prompt| {
            let text = prompt.lines.join("\n");
            assert!(text.contains("channel: beta -> stable"), "{text}");
            assert!(text.contains("libra-migrate --to sqlite"), "{text}");
            prompt_warned = true;
            Ok(true)
        },
        move |upgrade| {
            Box::pin(async move {
                manual_test_hooks::install_with_envelope_and_candidate(
                    upgrade,
                    &env_clone,
                    Some(GOOD_DATE),
                    GOOD_DATE,
                    candidate,
                    &trust_clone,
                )
                .await
            })
        },
    )
    .await
    .expect("beta -> stable install must succeed");
    assert!(prompt_warned);
    assert!(
        install_out.contains("switched to") && install_out.contains("channel: beta -> stable"),
        "{install_out}"
    );
    // Both the prompt section and completion section contain `libra-migrate --to sqlite`.
    assert!(
        install_out.matches("libra-migrate --to sqlite").count() >= 2,
        "expected migration guidance in both prompt and completion output: {install_out}"
    );
    assert_eq!(read_channel().unwrap(), Some(UpgradeChannel::Stable));
    let marker = official_marker_for_target(&dir, Platform::LinuxAmd64.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(marker.channel, Some(UpgradeChannel::Stable));
}

// ───────────────────────── SQR-317 read-only guidance ────────────────────────

/// SQR-317 pre-registered read-only guidance table (shared with
/// `tests/command/upgrade_cmd_test.rs` and the compat guard).
const SQR317_GUIDANCE_FIXTURE: &str = include_str!("fixtures/sqr317_guidance.json");

fn sqr317_guidance() -> serde_json::Value {
    serde_json::from_str(SQR317_GUIDANCE_FIXTURE).expect("sqr317 guidance fixture must parse")
}

fn sqr317_string_list(pointer: &str) -> Vec<String> {
    sqr317_guidance()
        .pointer(pointer)
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("sqr317 fixture must expose an array at {pointer}"))
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_else(|| panic!("sqr317 fixture {pointer} must hold strings"))
                .to_string()
        })
        .collect()
}

fn assert_sqr317_read_only(surface: &str, text: &str) {
    for needle in sqr317_string_list(&format!("/surfaces/{surface}/must_include")) {
        assert!(
            text.contains(&needle),
            "{surface} must include {needle:?}, got:\n{text}"
        );
    }
    let lowered = text.to_ascii_lowercase();
    for forbidden in sqr317_string_list("/forbidden_substrings") {
        assert!(
            !lowered.contains(&forbidden.to_ascii_lowercase()),
            "{surface} must not publish the executable step {forbidden:?}, got:\n{text}"
        );
    }
}

type Sqr317NeverInstall = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    ManualInstallReport,
                    libra::internal::upgrade::orchestrator::ManualUpgradeError,
                >,
            > + Send,
    >,
>;

fn sqr317_never_install(
    _upgrade: libra::internal::upgrade::orchestrator::ManualUpgrade,
) -> Sqr317NeverInstall {
    Box::pin(async { panic!("a refusal must never reach the installer") })
}

/// SQR-317: both refusal outcomes keep the original stable code and exit code,
/// publish read-only guidance only, and never prompt or install.
#[tokio::test]
async fn sqr317_refusal_outcomes_publish_read_only_guidance_and_never_install() {
    use libra::{
        command::upgrade::{UpgradeArgs, cli_test_hooks},
        utils::{error::StableErrorCode, output::OutputConfig},
    };

    let contract = sqr317_guidance();
    let expected_code = contract["machine_contract"]["refusal_stable_code"]
        .as_str()
        .expect("refusal stable code");
    let expected_exit = contract["machine_contract"]["refusal_exit_code"]
        .as_i64()
        .expect("refusal exit code");

    for (outcome, surface) in [
        (
            ManualCheckOutcome::NotOfficialInstall,
            "upgrade_refusal_not_official_install",
        ),
        (
            ManualCheckOutcome::UnsupportedPlatform,
            "upgrade_refusal_unsupported_platform",
        ),
    ] {
        let error = cli_test_hooks::run_upgrade_outcome(
            UpgradeArgs {
                check: false,
                yes: true,
                channel: None,
                allow_downgrade: false,
            },
            &OutputConfig::default(),
            UpgradeChannel::Stable,
            UpgradeChannel::Stable,
            outcome,
            true,
            |_| panic!("a refusal must never reach the confirmation prompt"),
            sqr317_never_install,
        )
        .await
        .expect_err("a refusal must fail closed");

        assert_eq!(error.stable_code(), StableErrorCode::Unsupported);
        assert_eq!(error.stable_code().as_str(), expected_code);
        assert_eq!(error.exit_code() as i64, expected_exit);
        // Pin the ACTUAL exit status a real process would terminate with.
        assert_eq!(error.exit_code(), 128, "the refusal must exit 128");

        let rendered = format!(
            "{}\n{}",
            error.message(),
            error
                .hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_sqr317_read_only(surface, &rendered);
        // `with_hint` keeps at most two hints; both must be guidance.
        assert_eq!(error.hints().len(), 2, "rendered: {rendered}");
        for hint in error.hints() {
            for executable in ["http://", "https://", "$(", "&&", ">>"] {
                assert!(
                    !hint.as_str().contains(executable),
                    "a refusal hint must not publish an executable step ({executable:?}): {}",
                    hint.as_str()
                );
            }
        }
    }
}

/// SQR-317: check mode keeps the original status vocabulary and the original
/// machine field sample — no extra, renamed, or removed field.
#[tokio::test]
async fn sqr317_check_mode_keeps_the_original_status_and_fields() {
    use libra::{
        command::upgrade::{UpgradeArgs, cli_test_hooks},
        utils::output::OutputConfig,
    };

    let allowed = sqr317_string_list("/machine_contract/upgrade_check_statuses");
    let expected_fields = sqr317_string_list("/machine_contract/upgrade_check_json_fields");

    for (outcome, expected_status) in [
        (
            ManualCheckOutcome::NotOfficialInstall,
            "not_official_install",
        ),
        (
            ManualCheckOutcome::UnsupportedPlatform,
            "unsupported_platform",
        ),
    ] {
        assert!(
            allowed.iter().any(|entry| entry == expected_status),
            "{expected_status} must stay in the original vocabulary {allowed:?}"
        );

        let rendered = cli_test_hooks::run_upgrade_outcome(
            UpgradeArgs {
                check: true,
                yes: false,
                channel: None,
                allow_downgrade: false,
            },
            &json_output_config(),
            UpgradeChannel::Stable,
            UpgradeChannel::Stable,
            outcome,
            false,
            |_| panic!("check mode must never prompt"),
            sqr317_never_install,
        )
        .await
        .expect("check mode is report-only");

        let payload: serde_json::Value =
            serde_json::from_str(rendered.trim()).expect("one JSON document");
        let data = payload["data"].as_object().expect("data object");
        assert_eq!(data["status"], expected_status);
        // ALL SIX check-result fields pinned against the exact expected values
        // for the channels this invocation actually selected (stable -> stable).
        assert_eq!(data["installed"], serde_json::Value::Null, "{payload}");
        assert_eq!(data["latest"], serde_json::Value::Null, "{payload}");
        assert_eq!(data["channel"], "stable", "{payload}");
        assert_eq!(data["current_channel"], "stable", "{payload}");
        assert_eq!(data["target_channel"], "stable", "{payload}");

        let mut actual: Vec<String> = data.keys().cloned().collect();
        actual.sort();
        let mut expected = expected_fields.clone();
        expected.sort();
        assert_eq!(actual, expected, "check-mode JSON fields must not drift");
        assert!(
            !data.contains_key("migration_warning"),
            "a refusal status must not carry the channel-switch warning: {payload}"
        );

        // The human form of the same status must be read-only too.
        let human = cli_test_hooks::run_upgrade_outcome(
            UpgradeArgs {
                check: true,
                yes: false,
                channel: None,
                allow_downgrade: false,
            },
            &OutputConfig::default(),
            UpgradeChannel::Stable,
            UpgradeChannel::Stable,
            match expected_status {
                "not_official_install" => ManualCheckOutcome::NotOfficialInstall,
                _ => ManualCheckOutcome::UnsupportedPlatform,
            },
            false,
            |_| panic!("check mode must never prompt"),
            sqr317_never_install,
        )
        .await
        .expect("check mode is report-only");
        let surface = if expected_status == "not_official_install" {
            "upgrade_check_human_not_official_install"
        } else {
            "upgrade_check_human_unsupported_platform"
        };
        assert_sqr317_read_only(surface, &human);
    }
}

/// SQR-317: the post-install channel-persist failure prompt is read-only. The
/// write behaviour itself is unchanged (still `LBR-IO-002` / exit 128); only
/// the guidance stops recommending a direct rewrite.
#[test]
fn sqr317_settings_persist_failure_hint_is_read_only() {
    use libra::{
        command::upgrade::manual_error_to_cli, internal::upgrade::orchestrator::ManualUpgradeError,
        utils::error::StableErrorCode,
    };

    let contract = sqr317_guidance();
    let error = manual_error_to_cli(
        "upgrade failed",
        ManualUpgradeError::SettingsPersist {
            channel: UpgradeChannel::Beta,
            detail: "read-only filesystem".to_string(),
        },
    );

    assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
    assert_eq!(
        error.stable_code().as_str(),
        contract["machine_contract"]["settings_persist_failed_stable_code"]
            .as_str()
            .expect("settings persist stable code")
    );
    assert_eq!(error.exit_code(), 128);
    assert_eq!(error.hints().len(), 1, "exactly one guidance hint");

    let rendered = format!(
        "{}\n{}",
        error.message(),
        error
            .hints()
            .iter()
            .map(|hint| hint.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_sqr317_read_only("settings_persist_failed_hint", &rendered);
    // The retired hint told the operator to run `libra config set …`.
    assert!(
        !rendered.contains("libra config set"),
        "the persistence-failure prompt must not recommend a direct rewrite: {rendered}"
    );
}

/// SQR-317: the static help is corrected in this card while SQR-219 keeps the
/// dynamic channel-switch warning. The examples must publish no direct
/// reverse-migration advice and no executable reinstall step.
#[test]
fn sqr317_static_help_publishes_no_executable_step() {
    let help = libra::command::upgrade::UPGRADE_EXAMPLES;
    assert_sqr317_read_only("upgrade_static_help", help);
    assert!(
        !help.contains("libra-migrate --to sqlite"),
        "static help must not publish a direct reverse-migration command: {help}"
    );
    for preserved in [
        "libra upgrade --channel beta",
        "libra upgrade --channel stable --allow-downgrade",
        "--json upgrade --check",
        "never prompt",
    ] {
        assert!(
            help.contains(preserved),
            "static help must keep {preserved:?}: {help}"
        );
    }
    // SQR-219 owns the dynamic warning; this card must not have rewritten it.
    assert!(
        libra::command::upgrade::BETA_TO_STABLE_MIGRATION_WARNING
            .contains("libra-migrate --to sqlite"),
        "the dynamic channel-switch warning stays SQR-219's item"
    );
}

/// SQR-317: a marker that is PRESENT but fails validation (digest mismatch)
/// is the same non-official outcome as an absent marker, and the shared gate
/// still refuses before any state or decision work.
#[tokio::test]
async fn sqr317_invalid_marker_is_not_official() {
    let trust = install_test_trust();
    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();

    let bytes = b"manual-flow fake target binary";
    std::fs::write(root.join(TARGET_BINARY_NAME), bytes).unwrap();
    let mut marker = marker_for(env!("CARGO_PKG_VERSION"), bytes);
    marker.sha256 = "b".repeat(64);
    libra::internal::upgrade::marker::write_marker(&dir, &marker).unwrap();

    let outcome = manual_test_hooks::manual_check_from_parts(
        root.as_path(),
        Platform::DarwinArm64,
        &envelope(&payload("99.0.0", 7)),
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .expect("an invalid marker is a refusal, not an error");
    assert!(
        matches!(outcome, ManualCheckOutcome::NotOfficialInstall),
        "a marker that fails validation must be non-official"
    );
}

/// SQR-317: a marker whose provenance is not `official_signed_manifest` is
/// non-official too, and must not become upgrade-manageable.
#[tokio::test]
async fn sqr317_wrong_provenance_marker_is_not_official() {
    let trust = install_test_trust();
    let (guard, dir) = owned_dir();
    let root = guard.path().canonicalize().unwrap();

    let bytes = b"manual-flow fake target binary";
    std::fs::write(root.join(TARGET_BINARY_NAME), bytes).unwrap();
    let mut marker = marker_for(env!("CARGO_PKG_VERSION"), bytes);
    marker.install_source = "self_reported_version".to_string();
    libra::internal::upgrade::marker::write_marker(&dir, &marker).unwrap();

    let outcome = manual_test_hooks::manual_check_from_parts(
        root.as_path(),
        Platform::DarwinArm64,
        &envelope(&payload("99.0.0", 7)),
        Some(GOOD_DATE),
        GOOD_DATE,
        &trust,
    )
    .await
    .expect("a wrong-provenance marker is a refusal, not an error");
    assert!(
        matches!(outcome, ManualCheckOutcome::NotOfficialInstall),
        "a marker that does not claim official_signed_manifest must be non-official"
    );
}
