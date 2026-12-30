//! `libra upgrade` CLI surface (manual signed-channel upgrade).
//!
//! The test binary is a dev build without the official install marker, so
//! every invocation deterministically resolves to the "not an official
//! install" (or, off the release matrix, "unsupported platform") outcome
//! BEFORE any network I/O — which is exactly the surface these tests pin:
//! friendly report-only `--check`, fail-closed install attempts, JSON shape,
//! and flag validation. The verified decide/install pipeline itself is
//! covered by `upgrade_auto_test` at the library level.
//!
//! SQR-317 adds the `sqr317_` group: the refusal / check / help /
//! configuration-diagnostic surfaces must publish read-only guidance only —
//! no download pipe, no source rebuild command, no direct settings rewrite —
//! while every machine field, status, exit code and stable error code stays
//! exactly as it was.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use serde_json::Value;
use sha2::Digest as _;
use tempfile::tempdir;

use super::{parse_cli_error_stderr, run_libra_command, run_libra_command_with_env};

/// The pre-registered SQR-317 source-handling table and read-only checklist.
///
/// It is registered independently of the production constants so the guards
/// below fail when the shipped guidance drifts from the approved wording class.
const SQR317_GUIDANCE_FIXTURE: &str = include_str!("../fixtures/sqr317_guidance.json");

fn sqr317_guidance() -> Value {
    serde_json::from_str(SQR317_GUIDANCE_FIXTURE).expect("sqr317 guidance fixture must parse")
}

fn sqr317_string_list(pointer: &str) -> Vec<String> {
    sqr317_guidance()
        .pointer(pointer)
        .and_then(Value::as_array)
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

fn sqr317_forbidden() -> Vec<String> {
    sqr317_string_list("/forbidden_substrings")
}

/// Every reason `text` fails the pre-registered read-only contract for
/// `surface` (missing required wording, or a published executable step).
///
/// Returned instead of asserted so the negative controls can prove the
/// checker actually detects each retired instruction class.
fn sqr317_violations(surface: &str, text: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for needle in sqr317_string_list(&format!("/surfaces/{surface}/must_include")) {
        if !text.contains(&needle) {
            violations.push(format!("missing required wording {needle:?}"));
        }
    }
    let lowered = text.to_ascii_lowercase();
    for forbidden in sqr317_forbidden() {
        if lowered.contains(&forbidden.to_ascii_lowercase()) {
            violations.push(format!("published executable step {forbidden:?}"));
        }
    }
    violations
}

/// Assert one surface satisfies its pre-registered `must_include` list and
/// publishes none of the forbidden executable steps.
fn assert_sqr317_read_only(surface: &str, text: &str) {
    let violations = sqr317_violations(surface, text);
    assert!(
        violations.is_empty(),
        "{surface} violates the SQR-317 read-only contract: {violations:?}, got:\n{text}"
    );
}

/// The pre-registered refusal exit code (also the real OS exit status).
fn sqr317_refusal_exit_code() -> i32 {
    sqr317_guidance()["machine_contract"]["refusal_exit_code"]
        .as_i64()
        .expect("refusal exit code must be an integer") as i32
}

/// `--check` is report-only: it must succeed (exit 0) on a dev binary and
/// say WHY nothing can be reported for it.
#[test]
fn upgrade_check_on_a_dev_binary_reports_and_exits_zero() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--check"], dir.path());
    assert!(
        output.status.success(),
        "--check must be informational: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("not an official signed install")
            || stdout.contains("outside the signed release matrix"),
        "stdout must explain the state: {stdout}"
    );
}

/// An install attempt from a dev binary fails closed with the stable
/// unsupported code and read-only guidance (SQR-317: no install-script hint).
#[test]
fn upgrade_install_on_a_dev_binary_fails_closed_with_hint() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--yes"], dir.path());
    assert!(
        !output.status.success(),
        "installing from a dev binary must be refused"
    );
    assert_eq!(
        output.status.code(),
        Some(128),
        "the refusal must terminate with the real OS exit status 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001", "stderr: {stderr}");
    assert_eq!(report.exit_code, 128, "stderr: {stderr}");
    let surface = if report.message.contains("not an official signed install") {
        "upgrade_refusal_not_official_install"
    } else {
        "upgrade_refusal_unsupported_platform"
    };
    assert_sqr317_read_only(
        surface,
        &format!("{}\n{}", report.message, report.hints.join("\n")),
    );
}

/// The interactive form behaves identically when it cannot even check
/// (no prompt is reachable before the official-install gate).
#[test]
fn upgrade_interactive_on_a_dev_binary_fails_closed_too() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade"], dir.path());
    assert!(!output.status.success());
    assert_eq!(
        output.status.code(),
        Some(128),
        "the interactive refusal must terminate with the real OS exit status 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
}

/// `--json upgrade --check` emits the machine envelope with a closed status
/// vocabulary and exits 0.
#[test]
fn upgrade_check_json_reports_machine_status() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["--json", "upgrade", "--check"], dir.path());
    assert!(
        output.status.success(),
        "json --check must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "report-only check mode must exit 0"
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
    let status = value["data"]["status"].as_str().unwrap_or_default();
    assert!(
        matches!(status, "not_official_install" | "unsupported_platform"),
        "unexpected status {status}: {value}"
    );
}

/// `--check` and `--yes` are mutually exclusive at the clap layer.
#[test]
fn upgrade_check_conflicts_with_yes() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--check", "--yes"], dir.path());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--check") || stderr.contains("cannot be used"),
        "clap must report the conflict: {stderr}"
    );
}

/// The command needs no repository: running it outside any repo must not
/// produce a repository error (the tempdir has no .libra).
#[test]
fn upgrade_works_outside_a_repository() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--check"], dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("not a libra repository"),
        "upgrade must not require a repository: {stderr}"
    );
}

/// The install scripts write the official-install marker with hand-rolled
/// JSON; this pins that byte shape to the Rust validator's schema so the
/// two can never drift apart silently.
#[test]
fn installer_marker_json_shape_matches_the_rust_schema() {
    let shell_shaped = r#"{"schema_version":1,"installed_at":"2026-09-02T00:00:00Z","install_source":"official_signed_manifest","platform":"linux-arm64","version":"0.22.10","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":12345,"manifest_key_id":"libra-release-1"}"#;
    let marker: libra::internal::upgrade::marker::InstallMarker =
        serde_json::from_str(shell_shaped).expect("installer-written marker must parse");
    assert_eq!(marker.schema_version, 1);
    assert_eq!(
        marker.install_source,
        libra::internal::upgrade::marker::OFFICIAL_INSTALL_SOURCE
    );
    assert_eq!(marker.version, "0.22.10");
    assert_eq!(marker.size, 12345);
    // Round-trips losslessly (the txn writer uses serde on the same struct).
    let reserialized = serde_json::to_string(&marker).expect("serialize");
    let reparsed: libra::internal::upgrade::marker::InstallMarker =
        serde_json::from_str(&reserialized).expect("round-trip");
    assert_eq!(marker, reparsed);
}

// ───────────────────────── SQR-317 read-only guidance ────────────────────────

/// The pre-registered table itself: this phase publishes no install command,
/// the three read-only steps are present, and every executable step that the
/// retired prompts used to offer is on the forbidden list.
#[test]
fn sqr317_guidance_fixture_registers_the_read_only_contract() {
    let fixture = sqr317_guidance();
    assert_eq!(fixture["schema_version"], 1);
    assert_eq!(fixture["card"], "SQR-317");
    assert_eq!(
        fixture["published_install_command"], false,
        "this phase must not publish an install command"
    );

    let steps = sqr317_string_list("/read_only_steps");
    assert_eq!(steps.len(), 3, "exactly three read-only actions: {steps:?}");

    let forbidden = sqr317_forbidden();
    for required in [
        "curl",
        "| sh",
        "install.sh",
        "install.ps1",
        "cargo build",
        "cargo install",
        // SQR-317 P1-11: the retired configuration-rewrite instructions must
        // be part of the SHARED negative controls, not just the targeted
        // settings tests.
        "libra config set",
        "libra config unset",
        "config set --global",
        "config unset --global",
    ] {
        assert!(
            forbidden.iter().any(|entry| entry == required),
            "the forbidden list must still cover {required:?}: {forbidden:?}"
        );
    }

    let table = fixture["source_handling_table"]
        .as_array()
        .expect("source_handling_table array");
    let ids: Vec<&str> = table.iter().filter_map(|row| row["id"].as_str()).collect();
    for required in [
        "official_signed_marker",
        "marker_absent",
        "marker_invalid",
        "no_trust_root",
        "source_checkout",
        "same_named_path_tool",
        "unsupported_platform",
        "config_schema_future",
        "upgrade_settings_invalid",
        "settings_persist_failed",
    ] {
        assert!(
            ids.contains(&required),
            "the pre-registered source-handling table must cover {required:?}: {ids:?}"
        );
    }
}

/// SQR-317 negative controls: the shared checker must actually DETECT every
/// retired instruction class, otherwise the positive guards prove nothing.
#[test]
fn sqr317_negative_controls_detect_every_retired_instruction_class() {
    let classes = sqr317_guidance()["forbidden_classes"]
        .as_object()
        .expect("the fixture must register forbidden instruction classes")
        .clone();
    for required in [
        "download_pipe",
        "installer_script",
        "source_rebuild",
        "reverse_migration",
        "config_rewrite",
    ] {
        assert!(
            classes.contains_key(required),
            "the negative-control classes must cover {required:?}: {:?}",
            classes.keys().collect::<Vec<_>>()
        );
    }

    for (class, samples) in &classes {
        let samples = samples
            .as_array()
            .unwrap_or_else(|| panic!("forbidden class {class} must hold an array"));
        assert!(
            !samples.is_empty(),
            "forbidden class {class} must register at least one sample"
        );
        for sample in samples {
            let sample = sample
                .as_str()
                .unwrap_or_else(|| panic!("forbidden class {class} must hold strings"));
            let text = format!(
                "this libra binary is not an official signed install; read-only next steps: keep \
                 this binary; {sample}"
            );
            let violations = sqr317_violations("upgrade_refusal_not_official_install", &text);
            assert!(
                !violations.is_empty(),
                "the shared checker must reject the retired {class} instruction {sample:?}"
            );
        }
    }

    // A clean surface must NOT produce a violation (the checker is not a
    // blanket reject).
    let clean =
        sqr317_guidance()["surfaces"]["upgrade_refusal_not_official_install"]["must_include"]
            .as_array()
            .expect("must_include array")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("; ");
    assert!(
        sqr317_violations("upgrade_refusal_not_official_install", &clean).is_empty(),
        "the shared checker must accept read-only guidance: {clean}"
    );
}

/// `--check` human output must publish read-only guidance for whichever
/// refusal outcome this build resolves to.
#[test]
fn sqr317_check_human_output_is_read_only() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--check"], dir.path());
    assert!(output.status.success());
    assert_eq!(output.status.code(), Some(0), "check mode must exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let surface = if stdout.contains("not an official signed install") {
        "upgrade_check_human_not_official_install"
    } else {
        "upgrade_check_human_unsupported_platform"
    };
    assert_sqr317_read_only(surface, &stdout);
}

/// The refusal keeps its stable code and exit code, and every hint is
/// read-only guidance.
#[test]
fn sqr317_refusal_keeps_the_stable_code_and_publishes_no_executable_step() {
    let contract = sqr317_guidance();
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--yes"], dir.path());
    assert!(!output.status.success());
    assert_eq!(
        output.status.code(),
        Some(sqr317_refusal_exit_code()),
        "the refusal must terminate with the real OS exit status: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(
        report.error_code,
        contract["machine_contract"]["refusal_stable_code"]
            .as_str()
            .expect("refusal stable code"),
        "stderr: {stderr}"
    );
    assert_eq!(
        report.exit_code,
        contract["machine_contract"]["refusal_exit_code"]
            .as_i64()
            .expect("refusal exit code") as i32,
        "stderr: {stderr}"
    );

    let surface = if report.message.contains("not an official signed install") {
        "upgrade_refusal_not_official_install"
    } else {
        "upgrade_refusal_unsupported_platform"
    };
    let rendered = format!("{}\n{}", report.message, report.hints.join("\n"));
    assert_sqr317_read_only(surface, &rendered);
    // Every hint must be guidance, never a command line or a fetchable URL.
    for hint in &report.hints {
        for executable in ["http://", "https://", "$(", "&&", ">>"] {
            assert!(
                !hint.contains(executable),
                "a refusal hint must not publish an executable step ({executable:?}): {hint}"
            );
        }
    }
}

/// The check-mode machine result must be field-by-field identical to the
/// pre-registered sample: same status vocabulary, same key set, same values,
/// and no extra or renamed field.
#[test]
fn sqr317_check_machine_result_matches_the_original_field_sample() {
    let contract = sqr317_guidance();
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["--json", "upgrade", "--check"], dir.path());
    assert!(output.status.success());
    assert_eq!(output.status.code(), Some(0), "check mode must exit 0");
    let value: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
    let data = value["data"].as_object().expect("data object");

    let allowed = sqr317_string_list("/machine_contract/upgrade_check_statuses");
    let status = data["status"].as_str().expect("status string");
    assert!(
        allowed.iter().any(|entry| entry == status),
        "status {status} is outside the original vocabulary {allowed:?}"
    );

    let expected_fields = sqr317_string_list("/machine_contract/upgrade_check_json_fields");
    let mut actual_fields: Vec<String> = data.keys().cloned().collect();
    actual_fields.sort();
    let mut expected_sorted = expected_fields.clone();
    expected_sorted.sort();
    assert_eq!(
        actual_fields, expected_sorted,
        "check-mode JSON fields must stay field-for-field identical"
    );

    // ALL SIX check-result fields pinned against exact expected values for the
    // channels this invocation actually selected.
    //
    // A dev/test binary carries no official-install marker, and no install
    // context can be resolved on an off-matrix host either, so the only legal
    // status is `not_official_install`; the channels come from the default
    // `upgrade.channel` (stable) on both sides.
    assert_eq!(status, "not_official_install", "{value}");
    assert_eq!(data["installed"], Value::Null, "{value}");
    assert_eq!(data["latest"], Value::Null, "{value}");
    assert_eq!(data["channel"], "stable", "{value}");
    assert_eq!(data["current_channel"], "stable", "{value}");
    assert_eq!(data["target_channel"], "stable", "{value}");
    assert!(
        !data.contains_key("migration_warning"),
        "a refusal status must not carry the channel-switch warning: {value}"
    );
    assert_eq!(
        contract["machine_contract"]["refusal_exit_code"]
            .as_i64()
            .expect("refusal exit code"),
        128,
        "the pre-registered refusal exit code must stay 128"
    );
}

/// The static help is corrected in this card (SQR-219 keeps the dynamic
/// switch warning): no direct reverse-migration advice, no executable step.
#[test]
fn sqr317_static_help_publishes_no_executable_step() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["upgrade", "--help"], dir.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "help must exit 0");
    let help = String::from_utf8_lossy(&output.stdout);
    assert_sqr317_read_only("upgrade_static_help", &help);
    // The switch syntax and confirmation contract must survive untouched.
    for preserved in [
        "libra upgrade --channel beta",
        "libra upgrade --channel stable --allow-downgrade",
        "--json upgrade --check",
        "never prompt",
    ] {
        assert!(
            help.contains(preserved),
            "static help must keep {preserved:?}:\n{help}"
        );
    }
}

/// Real-process error description: a damaged reserved upgrade settings file
/// must keep `LBR-UPGRADE-001` / exit 128 and describe read-only guidance.
///
/// (`libra help error-codes` renders `docs/error-codes.md`, which is owned by
/// the documentation sync, so the runtime description is measured here through
/// the real command instead.)
#[test]
fn sqr317_upgrade_settings_invalid_error_is_read_only() {
    let dir = tempdir().expect("tempdir");
    let settings = super::test_global_config_db(dir.path())
        .parent()
        .expect("isolated global config db parent")
        .join("upgrade")
        .join("settings.json");
    fs::create_dir_all(settings.parent().expect("settings parent")).expect("create settings dir");
    fs::write(&settings, b"{ not json").expect("write corrupt settings");

    let output = run_libra_command(
        &["--json", "config", "get", "--global", "upgrade.mode"],
        dir.path(),
    );
    assert!(!output.status.success());
    assert_eq!(
        output.status.code(),
        Some(128),
        "the settings refusal must terminate with the real OS exit status 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let payload: Value = serde_json::from_str(stderr.trim()).expect("JSON error envelope");

    let contract = sqr317_guidance();
    assert_eq!(
        payload["error_code"],
        contract["machine_contract"]["upgrade_settings_invalid_stable_code"]
            .as_str()
            .expect("upgrade settings stable code")
    );
    assert_eq!(payload["exit_code"], 128);
    assert_eq!(payload["category"], "config");

    let message = payload["message"].as_str().expect("error message");
    assert_sqr317_read_only("upgrade_settings_invalid_display", message);
    // The settings file itself must stay untouched by the refusal.
    assert_eq!(
        fs::read(&settings).expect("settings still readable"),
        b"{ not json",
        "a damaged settings file must be preserved, not rewritten"
    );
}

// ───────────────────── SQR-317 zero-network measurement ─────────────────────

/// A loopback connection counter that cannot silently miss an attempt.
///
/// The pump records every accepted connection AND every unexpected listener
/// error. `finish` stops the pump, joins it, and then runs a final
/// non-blocking drain on the shared listener, so a connection that was still
/// queued when the child exited is still counted.
struct Sqr317ConnectionCounter {
    listener: Arc<TcpListener>,
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    errors: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    pump: Option<std::thread::JoinHandle<()>>,
}

impl Sqr317ConnectionCounter {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(listener);

        let accepted = Arc::new(AtomicUsize::new(0));
        let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let pump_listener = Arc::clone(&shared);
        let pump_counter = Arc::clone(&accepted);
        let pump_errors = Arc::clone(&errors);
        let pump_stop = Arc::clone(&stop);
        let pump = std::thread::spawn(move || {
            loop {
                let stopping = pump_stop.load(Ordering::SeqCst);
                match pump_listener.accept() {
                    Ok((stream, _)) => {
                        pump_counter.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if stopping {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => {
                        // Never break silently: an unexpected listener error
                        // invalidates the zero-network measurement.
                        pump_errors
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(format!("loopback proxy accept failed: {error}"));
                        if stopping {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        });

        Ok(Self {
            listener: shared,
            addr,
            accepted,
            errors,
            stop,
            pump: Some(pump),
        })
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stop the pump, drain every still-queued connection, and return the
    /// total. Fails when the listener reported an unexpected error.
    fn finish(mut self) -> Result<usize, String> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.pump.take() {
            handle
                .join()
                .map_err(|_| "the loopback proxy pump thread panicked".to_string())?;
        }
        // Final drain: anything the child queued before it exited is counted
        // here, so a connection can never be lost to a shutdown race.
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    self.accepted.fetch_add(1, Ordering::SeqCst);
                    drop(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    self.errors
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(format!("loopback proxy drain failed: {error}"));
                    break;
                }
            }
        }
        let errors = self
            .errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if !errors.is_empty() {
            return Err(format!(
                "the zero-network measurement is invalid: {errors:?}"
            ));
        }
        Ok(self.accepted.load(Ordering::SeqCst))
    }
}

/// SQR-317 positive control: the zero-network counter must actually detect an
/// attempted loopback connection (otherwise a zero reading proves nothing).
#[test]
fn sqr317_loopback_counter_detects_an_attempted_connection() {
    let counter = Sqr317ConnectionCounter::start().expect("start the loopback counter");
    let addr = counter.addr();
    let stream = TcpStream::connect(addr).expect("connect to the loopback proxy");
    drop(stream);
    let accepted = counter.finish().expect("drain the loopback counter");
    assert!(
        accepted >= 1,
        "the zero-network counter must detect an attempted loopback connection (got {accepted})"
    );
}

/// Zero upgrade network requests: a loopback proxy records every outbound
/// connection attempt. A refusal or a guidance view must produce none.
#[test]
fn sqr317_refusal_and_guidance_make_zero_network_requests() {
    let counter = Sqr317ConnectionCounter::start().expect("bind loopback proxy");
    let proxy_url = counter.proxy_url();
    let env = [
        ("HTTPS_PROXY", proxy_url.as_str()),
        ("https_proxy", proxy_url.as_str()),
        ("HTTP_PROXY", proxy_url.as_str()),
        ("http_proxy", proxy_url.as_str()),
        ("ALL_PROXY", proxy_url.as_str()),
        ("all_proxy", proxy_url.as_str()),
        // The isolated child environment is built with `env_clear()`, so no
        // inherited proxy exclusions can leak in; these explicit empty values
        // pin that contract even if a caller adds them back.
        ("NO_PROXY", ""),
        ("no_proxy", ""),
    ];

    let dir = tempdir().expect("tempdir");
    for args in [
        &["upgrade", "--check"][..],
        &["--json", "upgrade", "--check"][..],
        &["upgrade", "--yes"][..],
        &["upgrade"][..],
        &["upgrade", "--help"][..],
    ] {
        let output = run_libra_command_with_env(args, dir.path(), &env);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // A network attempt would surface as a transport/protocol code.
        assert!(
            !stderr.contains("LBR-NET-001") && !stderr.contains("LBR-NET-002"),
            "{args:?} must not reach the network: {stderr}"
        );
    }

    let accepted = counter.finish().expect("drain the loopback counter");
    assert_eq!(
        accepted, 0,
        "refusing or viewing guidance must issue zero upgrade network requests"
    );
}

// ───────────────────── SQR-317 fail-closed filesystem measurement ───────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSample {
    kind: &'static str,
    len: u64,
    digest: String,
    modified: Option<SystemTime>,
}

/// Fail-closed recursive fingerprint.
///
/// Every traversal error (unreadable directory, unreadable entry, metadata
/// failure, unreadable file) is an ERROR — a snapshot that silently skipped a
/// path could not prove that nothing changed.
fn snapshot_tree(root: &Path) -> Result<BTreeMap<PathBuf, FileSample>, String> {
    fn walk(
        root: &Path,
        current: &Path,
        out: &mut BTreeMap<PathBuf, FileSample>,
    ) -> Result<(), String> {
        let entries = fs::read_dir(current)
            .map_err(|error| format!("cannot read directory {}: {error}", current.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "cannot read a directory entry in {}: {error}",
                    current.display()
                )
            })?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|error| {
                    format!(
                        "{} is not inside the snapshot root {}: {error}",
                        path.display(),
                        root.display()
                    )
                })?
                .to_path_buf();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
            let modified = metadata
                .modified()
                .map_err(|error| format!("cannot read mtime of {}: {error}", path.display()))?;
            if metadata.is_dir() {
                out.insert(
                    relative.clone(),
                    FileSample {
                        kind: "dir",
                        len: 0,
                        digest: String::new(),
                        modified: Some(modified),
                    },
                );
                walk(root, &path, out)?;
            } else if metadata.is_file() {
                let mut file = fs::File::open(&path)
                    .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
                let mut buffer = Vec::new();
                file.read_to_end(&mut buffer)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                out.insert(
                    relative,
                    FileSample {
                        kind: "file",
                        len: metadata.len(),
                        digest: hex::encode(sha2::Sha256::digest(&buffer)),
                        modified: Some(modified),
                    },
                );
            } else {
                out.insert(
                    relative,
                    FileSample {
                        kind: "other",
                        len: metadata.len(),
                        digest: String::new(),
                        modified: Some(modified),
                    },
                );
            }
        }
        Ok(())
    }

    let mut out = BTreeMap::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

/// Relative paths the harness designates as non-evidence inside a measured
/// root.
///
/// Round 3 (P1-09): this list is EMPTY. The harness writes its per-invocation
/// output captures into a dedicated directory that lives OUTSIDE the isolated
/// installation, the working directory and the identity root, so the
/// filesystem comparison needs no exclusion at all. A file named `capture`
/// inside `install/`, `work/` or `home/` is an ordinary, reportable change.
const SQR317_DESIGNATED_CAPTURE_PATHS: &[&str] = &[];

/// Fail closed unless the capture directory is outside every measured root.
///
/// An empty exclusion list is only sound while the captures really are
/// outside the measured trees; this proves it instead of assuming it.
fn sqr317_assert_capture_is_outside_measured_roots(
    capture: &Path,
    roots: &[(&str, &Path)],
) -> Result<(), String> {
    if !SQR317_DESIGNATED_CAPTURE_PATHS.is_empty() {
        return Err(
            "the SQR-317 measurement must not designate any non-evidence path inside a measured \
             root"
                .to_string(),
        );
    }
    let capture = capture.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize the capture directory {}: {error}",
            capture.display()
        )
    })?;
    for (label, root) in roots {
        let root = root.canonicalize().map_err(|error| {
            format!(
                "cannot canonicalize the measured {label} root {}: {error}",
                root.display()
            )
        })?;
        if capture.starts_with(&root) || root.starts_with(&capture) {
            return Err(format!(
                "the capture directory {} overlaps the measured {label} root {}",
                capture.display(),
                root.display()
            ));
        }
    }
    Ok(())
}

/// Every path that differs between two snapshots, excluding only the
/// explicitly designated capture paths.
fn sqr317_changed_paths(
    before: &BTreeMap<PathBuf, FileSample>,
    after: &BTreeMap<PathBuf, FileSample>,
    designated: &[&str],
) -> Vec<String> {
    let is_designated = |relative: &Path| {
        designated
            .iter()
            .any(|prefix| relative.starts_with(Path::new(prefix)))
    };
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for (path, sample) in before {
        if is_designated(path) {
            continue;
        }
        match after.get(path) {
            Some(other) if other == sample => {}
            Some(_) => {
                changed.insert(format!("modified: {}", path.display()));
            }
            None => {
                changed.insert(format!("removed: {}", path.display()));
            }
        }
    }
    for path in after.keys() {
        if is_designated(path) {
            continue;
        }
        if !before.contains_key(path) {
            changed.insert(format!("created: {}", path.display()));
        }
    }
    changed.into_iter().collect()
}

/// Fail-closed recursive copy of an approved install sample.
fn sqr317_copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|error| {
        format!(
            "cannot create the isolated install copy {}: {error}",
            to.display()
        )
    })?;
    let entries = fs::read_dir(from).map_err(|error| {
        format!(
            "cannot read the protected install dir {}: {error}",
            from.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "cannot read an entry of the protected install dir {}: {error}",
                from.display()
            )
        })?;
        let source = entry.path();
        let destination = to.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source)
            .map_err(|error| format!("cannot stat {}: {error}", source.display()))?;
        if metadata.is_dir() {
            sqr317_copy_tree(&source, &destination)?;
        } else if metadata.is_file() {
            fs::copy(&source, &destination).map_err(|error| {
                format!(
                    "cannot copy {} to {}: {error}",
                    source.display(),
                    destination.display()
                )
            })?;
        } else {
            return Err(format!(
                "approved install samples must not contain special files: {}",
                source.display()
            ));
        }
    }
    Ok(())
}

// ───────────────────── SQR-317 rehearsal helpers ───────────────────────────

/// The approved platform-specific executable basename.
const SQR317_APPROVED_TARGET_BINARY: &str = if cfg!(windows) { "libra.exe" } else { "libra" };

/// The approved rehearsal scope a signed sample must declare.
const SQR317_APPROVED_SCOPE: &str = "SQR-317-read-only-guidance-rehearsal";

/// The signed-sample domain. Bumped to `v4` in round 4: the signing input now
/// also binds the ROOT release `candidate_identity`, so the manifest's
/// candidate label can no longer be changed without breaking every detached
/// sample signature (P1-07).
const SQR317_SIGNING_DOMAIN: &str = "sqr317-install-sample-v4";

/// The manifest schema this harness accepts.
const SQR317_MANIFEST_SCHEMA_VERSION: u64 = 2;

/// The evidence-receipt schema this harness writes and accepts.
const SQR317_EVIDENCE_SCHEMA_VERSION: u64 = 1;

/// The ONE total budget for a complete sample: every invocation of one
/// approved install sample, including baselines, re-verification and capture
/// decoding, must finish inside this window (P1-10).
const SQR317_SAMPLE_BUDGET: Duration = Duration::from_secs(30);

/// A separately bounded grace period for reclaiming a timed-out child. It is
/// deliberately NOT charged against [`SQR317_SAMPLE_BUDGET`].
const SQR317_CLEANUP_GRACE: Duration = Duration::from_secs(5);

/// The refusal stable code, preserved from the original contract.
const SQR317_REFUSAL_CODE: &str = "LBR-UNSUPPORTED-001";

/// The platform identifier the deterministic official-marker control uses.
///
/// The production marker gate (`official_marker_for_target`) treats the
/// expected platform as an OPAQUE string, so a fixed identifier keeps the
/// deterministic control platform-independent without weakening parity.
#[cfg(unix)]
const SQR317_CONTROL_PLATFORM: &str = "linux-amd64";

/// The package version this build was compiled from.
const SQR317_PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The approved build identity of the CURRENT candidate for `sha256`.
///
/// Round 3 (P1-07): the identity is no longer just `libra@<version>`. It binds
/// the identity to the ACTUAL executable bytes the harness re-verifies, so two
/// different builds of the same package version can never be conflated.
fn sqr317_current_candidate_identity(sha256: &str) -> String {
    format!("libra@{SQR317_PACKAGE_VERSION}#sha256:{sha256}")
}

/// Parse `libra@<X.Y.Z>#sha256:<64 hex>` into `(version, digest)`.
fn sqr317_parse_build_identity(raw: &str) -> Result<(String, String), String> {
    let Some(rest) = raw.strip_prefix("libra@") else {
        return Err(format!(
            "build_identity {raw:?} must start with the approved \"libra@\" prefix"
        ));
    };
    let Some((version, digest)) = rest.split_once("#sha256:") else {
        return Err(format!(
            "build_identity {raw:?} must bind the executable digest as \"#sha256:<64 hex>\""
        ));
    };
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(format!(
            "build_identity {raw:?} must carry a canonical X.Y.Z package version"
        ));
    }
    for part in &parts {
        if !part.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!(
                "build_identity {raw:?} must carry a canonical X.Y.Z package version"
            ));
        }
    }
    if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "build_identity {raw:?} must bind a 64-character hexadecimal executable digest"
        ));
    }
    Ok((version.to_string(), digest.to_ascii_lowercase()))
}

/// The original installation state an approved sample declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Sqr317InstallState {
    OfficialMarker,
    NoMarker,
    InvalidMarker,
    OldBinary,
    UnsupportedPlatformControl,
}

impl Sqr317InstallState {
    fn as_str(self) -> &'static str {
        match self {
            Self::OfficialMarker => "official_marker",
            Self::NoMarker => "no_marker",
            Self::InvalidMarker => "invalid_marker",
            Self::OldBinary => "old_binary",
            Self::UnsupportedPlatformControl => "unsupported_platform_control",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "official_marker" => Ok(Self::OfficialMarker),
            "no_marker" => Ok(Self::NoMarker),
            "invalid_marker" => Ok(Self::InvalidMarker),
            "old_binary" => Ok(Self::OldBinary),
            "unsupported_platform_control" => Ok(Self::UnsupportedPlatformControl),
            other => Err(format!("unknown original_install_state {other:?}")),
        }
    }

    /// Whether this state's expectations assert the SQR-317 NEW-END guidance
    /// text.
    fn asserts_new_end_guidance(self) -> bool {
        matches!(
            self,
            Self::NoMarker | Self::InvalidMarker | Self::UnsupportedPlatformControl
        )
    }

    /// Whether this state must be the APPROVED CURRENT CANDIDATE build.
    ///
    /// Round 3 (P1-07): `OfficialMarker` is included — it executes the current
    /// static-help contract, so it must be the approved current build too.
    /// Only `OldBinary` is a genuinely historical executable.
    fn is_current_candidate(self) -> bool {
        !matches!(self, Self::OldBinary)
    }
}

/// Required installation states for a release-matrix platform.
const SQR317_REQUIRED_MATRIX_STATES: [Sqr317InstallState; 4] = [
    Sqr317InstallState::OfficialMarker,
    Sqr317InstallState::NoMarker,
    Sqr317InstallState::InvalidMarker,
    Sqr317InstallState::OldBinary,
];

/// Required installation states for an off-matrix (unsupported-platform)
/// control sample.
const SQR317_REQUIRED_CONTROL_STATES: [Sqr317InstallState; 1] =
    [Sqr317InstallState::UnsupportedPlatformControl];

fn sqr317_required_states_for(platform: &str) -> &'static [Sqr317InstallState] {
    if libra::internal::upgrade::platform::Platform::parse(platform).is_some() {
        &SQR317_REQUIRED_MATRIX_STATES
    } else {
        &SQR317_REQUIRED_CONTROL_STATES
    }
}

/// One approved support channel and the platform classes it applies to.
///
/// Round 3 (P1-07): the support metadata is no longer merely non-empty — it
/// must be APPLICABLE to the declared platform class, and the read-only
/// checklist's trusted-support path must always be present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sqr317SupportChannel {
    id: &'static str,
    release_matrix: bool,
    off_matrix: bool,
    required: bool,
}

const SQR317_SUPPORT_CHANNELS: &[Sqr317SupportChannel] = &[
    Sqr317SupportChannel {
        id: "trusted_support",
        release_matrix: true,
        off_matrix: true,
        required: true,
    },
    Sqr317SupportChannel {
        id: "signed_release_matrix",
        release_matrix: true,
        off_matrix: false,
        required: false,
    },
    Sqr317SupportChannel {
        id: "approved_source_build_provenance",
        release_matrix: false,
        off_matrix: true,
        required: false,
    },
];

fn sqr317_support_channel(id: &str) -> Option<&'static Sqr317SupportChannel> {
    SQR317_SUPPORT_CHANNELS
        .iter()
        .find(|channel| channel.id == id)
}

/// Validate a declared support-channel list against the expected applicability
/// for `platform`'s class.
fn sqr317_validate_support_channels(platform: &str, channels: &[String]) -> Result<(), String> {
    let on_matrix = libra::internal::upgrade::platform::Platform::parse(platform).is_some();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for channel in channels {
        let Some(spec) = sqr317_support_channel(channel) else {
            return Err(format!(
                "platform {platform} declares the unknown support channel {channel:?}; the \
                 approved vocabulary is {:?}",
                SQR317_SUPPORT_CHANNELS
                    .iter()
                    .map(|entry| entry.id)
                    .collect::<Vec<_>>()
            ));
        };
        if !seen.insert(spec.id) {
            return Err(format!(
                "platform {platform} declares the support channel {channel:?} more than once"
            ));
        }
        let applicable = if on_matrix {
            spec.release_matrix
        } else {
            spec.off_matrix
        };
        if !applicable {
            return Err(format!(
                "platform {platform} declares the support channel {channel:?}, which is not \
                 applicable to its platform class"
            ));
        }
    }
    for spec in SQR317_SUPPORT_CHANNELS {
        if spec.required && !seen.contains(spec.id) {
            return Err(format!(
                "platform {platform} must declare the required support channel {:?}",
                spec.id
            ));
        }
    }
    Ok(())
}

/// The canonical host OS / architecture a release-matrix platform runs on.
fn sqr317_canonical_host(
    platform: libra::internal::upgrade::platform::Platform,
) -> (&'static str, &'static str) {
    use libra::internal::upgrade::platform::Platform;
    match platform {
        Platform::LinuxAmd64 => ("linux", "x86_64"),
        Platform::LinuxArm64 => ("linux", "aarch64"),
        Platform::DarwinArm64 => ("macos", "aarch64"),
        Platform::WindowsAmd64 => ("windows", "x86_64"),
    }
}

/// The host a rehearsal sample would run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sqr317Host {
    os: &'static str,
    arch: &'static str,
    platform: Option<libra::internal::upgrade::platform::Platform>,
}

impl Sqr317Host {
    fn current() -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            platform: libra::internal::upgrade::platform::Platform::current(),
        }
    }
}

/// The production outcome an invocation resolves to on a given host.
///
/// Round 3 (P1-06): the off-matrix observation is recorded as what production
/// ACTUALLY returns, not as what the rehearsal would like it to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sqr317ProductionOutcome {
    NotOfficialInstall,
    UnsupportedPlatform,
}

fn sqr317_expected_production_outcome(host: Sqr317Host) -> Sqr317ProductionOutcome {
    use libra::internal::upgrade::platform::PlatformSupport;
    match host.platform {
        // `manual_upgrade_check_with_options` reaches
        // `ManualCheckOutcome::UnsupportedPlatform` only for a `Some(platform)`
        // whose support is not `Supported`. Every published platform IS
        // `Supported` today, so this branch is unreachable on a real host.
        Some(platform) if platform.support() != PlatformSupport::Supported => {
            Sqr317ProductionOutcome::UnsupportedPlatform
        }
        // An off-matrix host (`Platform::current() == None`) fails
        // `resolve_install_context()`, which requires `Platform::current()?`,
        // so production returns `NotOfficialInstall`.
        _ => Sqr317ProductionOutcome::NotOfficialInstall,
    }
}

/// One approved, signed install sample — strictly typed.
///
/// A missing or wrongly typed field is a REJECTION, never an empty string:
/// the signing input must describe the sample exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sqr317Sample {
    id: String,
    platform: String,
    install_dir: PathBuf,
    target_binary: String,
    sha256: String,
    size: u64,
    original_install_state: Sqr317InstallState,
    approved_scope: String,
    build_identity: String,
    host_os: String,
    host_arch: String,
    support_channels: Vec<String>,
    signature_key_id: String,
    signature_ed25519_hex: String,
}

fn sqr317_required_string(sample: &Value, field: &str) -> Result<String, String> {
    let value = sample
        .get(field)
        .ok_or_else(|| format!("sample field {field:?} is missing"))?;
    let value = value
        .as_str()
        .ok_or_else(|| format!("sample field {field:?} must be a string"))?;
    if value.trim().is_empty() {
        return Err(format!("sample field {field:?} must not be empty"));
    }
    Ok(value.to_string())
}

fn sqr317_parse_sample(value: &Value) -> Result<Sqr317Sample, String> {
    let id = sqr317_required_string(value, "id")?;
    let platform = sqr317_required_string(value, "platform")?;
    let install_dir = PathBuf::from(sqr317_required_string(value, "install_dir")?);
    let target_binary = sqr317_required_string(value, "target_binary")?;
    let sha256 = sqr317_required_string(value, "sha256")?;
    let original_install_state =
        Sqr317InstallState::parse(&sqr317_required_string(value, "original_install_state")?)?;
    let approved_scope = sqr317_required_string(value, "approved_scope")?;
    let build_identity = sqr317_required_string(value, "build_identity")?;
    let host_os = sqr317_required_string(value, "host_os")?;
    let host_arch = sqr317_required_string(value, "host_arch")?;

    let size = value
        .get("size")
        .ok_or_else(|| "sample field \"size\" is missing".to_string())?
        .as_u64()
        .ok_or_else(|| "sample field \"size\" must be a non-negative integer".to_string())?;

    let support_channels = value
        .get("support_channels")
        .ok_or_else(|| "sample field \"support_channels\" is missing".to_string())?
        .as_array()
        .ok_or_else(|| "sample field \"support_channels\" must be an array".to_string())?
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_string)
                .filter(|entry| !entry.trim().is_empty())
                .ok_or_else(|| "support_channels must hold non-empty strings".to_string())
        })
        .collect::<Result<Vec<String>, String>>()?;
    if support_channels.is_empty() {
        return Err("sample field \"support_channels\" must not be empty".to_string());
    }

    let signature = value
        .get("signature")
        .ok_or_else(|| "sample field \"signature\" is missing".to_string())?;
    let signature_key_id = sqr317_required_string(signature, "key_id")?;
    let signature_ed25519_hex = sqr317_required_string(signature, "ed25519_hex")?;

    Ok(Sqr317Sample {
        id,
        platform,
        install_dir,
        target_binary,
        sha256,
        size,
        original_install_state,
        approved_scope,
        build_identity,
        host_os,
        host_arch,
        support_channels,
        signature_key_id,
        signature_ed25519_hex,
    })
}

/// Signing input for one approved install sample (SQR-317 / DEP-SQR-04).
///
/// Built from the TYPED sample, so a missing field can never silently become
/// an empty string in the signed message.
///
/// Round 4 (P1-07): the ROOT release `candidate_identity` is part of the
/// signed input, so a receipt can never attribute individually approved sample
/// executions to a different claimed release candidate.
fn sqr317_sample_signing_bytes(
    run_id: &str,
    candidate_identity: &str,
    sample: &Sqr317Sample,
) -> Vec<u8> {
    format!(
        "{SQR317_SIGNING_DOMAIN}\0{run_id}\0{candidate_identity}\0{id}\0{platform}\0{install_dir}\0{target_binary}\0{sha256}\0{size}\0{state}\0{scope}\0{build_identity}\0{host_os}\0{host_arch}\0{support_channels}",
        id = sample.id,
        platform = sample.platform,
        install_dir = sample.install_dir.display(),
        target_binary = sample.target_binary,
        sha256 = sample.sha256,
        size = sample.size,
        state = sample.original_install_state.as_str(),
        scope = sample.approved_scope,
        build_identity = sample.build_identity,
        host_os = sample.host_os,
        host_arch = sample.host_arch,
        support_channels = sample.support_channels.join(","),
    )
    .into_bytes()
}

/// Parse the approved ROOT release identity `libra@<X.Y.Z>#release:<label>`.
///
/// Round 4 (P1-07): the root identity is no longer "any non-empty string" —
/// it must carry the canonical package version of THIS build plus a bounded,
/// safe release label.
fn sqr317_parse_candidate_identity(raw: &str) -> Result<(String, String), String> {
    let Some(rest) = raw.strip_prefix("libra@") else {
        return Err(format!(
            "candidate_identity {raw:?} must start with the approved \"libra@\" prefix"
        ));
    };
    let Some((version, label)) = rest.split_once("#release:") else {
        return Err(format!(
            "candidate_identity {raw:?} must bind the release label as \"#release:<label>\""
        ));
    };
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|part| part.is_empty())
        || parts
            .iter()
            .any(|part| !part.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(format!(
            "candidate_identity {raw:?} must carry a canonical X.Y.Z package version"
        ));
    }
    if label.is_empty() || label.len() > 64 {
        return Err(format!(
            "candidate_identity {raw:?} must carry a release label of 1..=64 bytes"
        ));
    }
    if !label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "candidate_identity {raw:?} release label must only contain ASCII letters, digits, \
             '-', '_' or '.'"
        ));
    }
    Ok((version.to_string(), label.to_string()))
}

/// Round 4 (P1-07): every current-candidate sample of ONE platform must be the
/// SAME approved current build — identical build identity AND identical
/// executable digest. Two different current builds of the same package version
/// can therefore never be smuggled under one claimed release candidate, and a
/// historical sample must stay distinctly different from that current build.
fn sqr317_validate_current_candidate_parity(samples: &[Sqr317Sample]) -> Result<(), Vec<String>> {
    let mut current_by_platform: BTreeMap<&str, BTreeSet<(String, String)>> = BTreeMap::new();
    for sample in samples {
        if !sample.original_install_state.is_current_candidate() {
            continue;
        }
        current_by_platform
            .entry(sample.platform.as_str())
            .or_default()
            .insert((
                sample.build_identity.to_ascii_lowercase(),
                sample.sha256.to_ascii_lowercase(),
            ));
    }

    let mut problems = Vec::new();
    for (platform, identities) in &current_by_platform {
        if identities.len() > 1 {
            problems.push(format!(
                "platform {platform} mixes {} different current-candidate builds under one claimed \
                 release candidate; every current-candidate sample of a platform must share one \
                 approved build identity and executable digest: {identities:?}",
                identities.len()
            ));
        }
    }
    for sample in samples {
        if sample.original_install_state.is_current_candidate() {
            continue;
        }
        let Some(identities) = current_by_platform.get(sample.platform.as_str()) else {
            continue;
        };
        let key = (
            sample.build_identity.to_ascii_lowercase(),
            sample.sha256.to_ascii_lowercase(),
        );
        if identities.contains(&key) {
            problems.push(format!(
                "historical sample {} on platform {} shares the approved current-candidate build \
                 identity / executable digest; the historical binary must stay distinct",
                sample.id, sample.platform
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Round 4 (P1-07): bind the ROOT release `candidate_identity` to the approved
/// sample inventory.
///
/// The root identity must be canonical, must declare THIS build's package
/// version, must agree with every current-candidate sample's build version and
/// must not cover a platform that mixes several current builds.
fn sqr317_validate_candidate_binding(
    candidate_identity: &str,
    samples: &[Sqr317Sample],
) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    match sqr317_parse_candidate_identity(candidate_identity) {
        Err(error) => problems.push(error),
        Ok((version, _label)) => {
            if version != SQR317_PACKAGE_VERSION {
                problems.push(format!(
                    "the root candidate_identity declares version {version} but this build is \
                     {SQR317_PACKAGE_VERSION}"
                ));
            }
            for sample in samples {
                if !sample.original_install_state.is_current_candidate() {
                    continue;
                }
                match sqr317_parse_build_identity(&sample.build_identity) {
                    Ok((sample_version, _)) if sample_version != version => problems.push(format!(
                        "current-candidate sample {} declares build version {sample_version}, \
                         which is not the claimed release candidate version {version}",
                        sample.id
                    )),
                    Ok(_) => {}
                    Err(error) => problems.push(format!("sample {}: {error}", sample.id)),
                }
            }
        }
    }
    if let Err(mut found) = sqr317_validate_current_candidate_parity(samples) {
        problems.append(&mut found);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// One detached-signature trust key, decoupled from the production table so
/// deterministic guards can exercise the FULL signed positive path with a
/// locally generated key pair (round 4, P1-07 / R2-P1-01).
#[derive(Debug, Clone, Copy)]
struct Sqr317TrustKey {
    key_id: &'static str,
    ed25519_pubkey: [u8; 32],
}

/// The production trust root, projected onto the harness-local key type.
fn sqr317_production_trust_keys() -> Vec<Sqr317TrustKey> {
    libra::internal::upgrade::trusted_keys::active_trust_table()
        .iter()
        .map(|key| Sqr317TrustKey {
            key_id: key.key_id,
            ed25519_pubkey: key.ed25519_pubkey,
        })
        .collect()
}

/// Verify one sample's detached Ed25519 signature over the run + candidate +
/// sample binding.
fn sqr317_verify_sample_signature(
    run_id: &str,
    candidate_identity: &str,
    sample: &Sqr317Sample,
    trust: &[Sqr317TrustKey],
) -> Result<(), String> {
    let key = trust
        .iter()
        .find(|candidate| candidate.key_id == sample.signature_key_id)
        .ok_or_else(|| {
            format!(
                "sample {} is signed by {}, which this binary does not ship",
                sample.id, sample.signature_key_id
            )
        })?;
    let signature = hex_decode(&sample.signature_ed25519_hex)
        .ok_or_else(|| format!("sample {} signature is not hex", sample.id))?;
    let message = sqr317_sample_signing_bytes(run_id, candidate_identity, sample);
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key.ed25519_pubkey)
        .verify(&message, &signature)
        .map_err(|_| {
            format!(
                "sample {} signature does not verify against {} over the approved run / candidate \
                 / sample binding",
                sample.id, sample.signature_key_id
            )
        })
}

/// Reject any `target_binary` that is not exactly the approved platform
/// executable basename as a single normal path component.
fn sqr317_validate_target_binary_name(raw: &str) -> Result<(), String> {
    if raw != SQR317_APPROVED_TARGET_BINARY {
        return Err(format!(
            "target_binary must be the approved executable basename {SQR317_APPROVED_TARGET_BINARY:?}, got {raw:?}"
        ));
    }
    let mut components = Path::new(raw).components();
    match components.next() {
        Some(Component::Normal(_)) => {}
        other => {
            return Err(format!(
                "target_binary must be a single normal filename component, got {other:?}"
            ));
        }
    }
    if components.next().is_some() {
        return Err(format!(
            "target_binary must be a single normal filename component, got {raw:?}"
        ));
    }
    Ok(())
}

/// Resolve the executable inside `root`, proving containment even after
/// symlink resolution.
fn sqr317_contained_binary(root: &Path, name: &str) -> Result<PathBuf, String> {
    sqr317_validate_target_binary_name(name)?;
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize {}: {error}", root.display()))?;
    let candidate = canonical_root.join(name);
    let parent = candidate
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", candidate.display()))?;
    if parent != canonical_root.as_path() {
        return Err(format!(
            "{} escapes the isolated directory {}",
            candidate.display(),
            canonical_root.display()
        ));
    }
    let canonical = candidate
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize {}: {error}", candidate.display()))?;
    if canonical.parent() != Some(canonical_root.as_path()) {
        return Err(format!(
            "{} resolves outside the isolated directory {}",
            canonical.display(),
            canonical_root.display()
        ));
    }
    Ok(canonical)
}

/// Verify an executable's digest and size.
fn sqr317_verify_executable(
    path: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let digest = hex::encode(sha2::Sha256::digest(&bytes));
    if digest != expected_sha256 {
        return Err(format!(
            "{} digest {digest} does not match the approved {expected_sha256}",
            path.display()
        ));
    }
    if bytes.len() as u64 != expected_size {
        return Err(format!(
            "{} size {} does not match the approved {expected_size}",
            path.display(),
            bytes.len()
        ));
    }
    Ok(())
}

/// An isolated installation prepared for measurement.
struct Sqr317IsolatedInstall {
    dir: PathBuf,
    binary: PathBuf,
    sha256: String,
    size: u64,
}

/// Prepare an isolated installation from an approved source directory.
///
/// The runtime advisory lock is pre-created so the CLI's startup recovery
/// gate does not create it during the FIRST measured case (a first-run
/// artifact would otherwise look like an unauthorized write).
fn sqr317_prepare_isolated_install(
    scratch: &Path,
    source_dir: &Path,
    target_binary: &str,
) -> Result<Sqr317IsolatedInstall, String> {
    let install = scratch.join("install");
    fs::create_dir_all(&install)
        .map_err(|error| format!("cannot create {}: {error}", install.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&install, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot lock down {}: {error}", install.display()))?;
    }
    sqr317_copy_tree(source_dir, &install)?;

    let lock = install.join(libra::internal::upgrade::lock::LOCK_FILE_NAME);
    if !lock.exists() {
        fs::write(&lock, b"")
            .map_err(|error| format!("cannot prepare {}: {error}", lock.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot lock down {}: {error}", lock.display()))?;
        }
    }

    let binary = sqr317_contained_binary(&install, target_binary)?;
    let bytes =
        fs::read(&binary).map_err(|error| format!("cannot read {}: {error}", binary.display()))?;
    Ok(Sqr317IsolatedInstall {
        dir: install,
        sha256: hex::encode(sha2::Sha256::digest(&bytes)),
        size: bytes.len() as u64,
        binary,
    })
}

/// The child-only environment for a rehearsal process.
///
/// Built as an explicit list (applied after `env_clear()`), so the outer
/// process environment is never mutated and no inherited `LIBRA_*`
/// configuration override, proxy exclusion or operator variable can leak in.
///
/// `tmp` is a dedicated scratch directory that is NOT one of the measured
/// roots, so a runtime temp file can never be mistaken for a state change.
fn sqr317_child_env(home: &Path, tmp: &Path, proxy_url: Option<&str>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    #[cfg(windows)]
    {
        for key in [
            "SYSTEMROOT",
            "SYSTEMDRIVE",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "PATH",
        ] {
            if let Some(value) = std::env::var_os(key) {
                env.push((key.to_string(), value.to_string_lossy().into_owned()));
            }
        }
    }
    #[cfg(not(windows))]
    {
        env.push((
            "PATH".to_string(),
            "/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
        ));
    }

    let home_text = home.to_string_lossy().into_owned();
    let tmp_text = tmp.to_string_lossy().into_owned();
    env.push(("HOME".to_string(), home_text.clone()));
    env.push(("USERPROFILE".to_string(), home_text));
    env.push((
        "LIBRA_HOME".to_string(),
        home.join(".libra").to_string_lossy().into_owned(),
    ));
    env.push(("TMPDIR".to_string(), tmp_text.clone()));
    env.push(("TMP".to_string(), tmp_text.clone()));
    env.push(("TEMP".to_string(), tmp_text));
    env.push(("LANG".to_string(), "C".to_string()));
    env.push(("LC_ALL".to_string(), "C".to_string()));

    if let Some(url) = proxy_url {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            env.push((key.to_string(), url.to_string()));
        }
    }
    env
}

/// The distinct invocations a rehearsal can perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Sqr317Invocation {
    Check,
    RefusalInstall,
    Help,
    /// Observe eligibility through the PRODUCTION marker gate instead of
    /// spawning a network-touching child (P1-03).
    EligibilityControl,
}

impl Sqr317Invocation {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Check => &["upgrade", "--check"],
            Self::RefusalInstall => &["upgrade", "--yes"],
            Self::Help => &["upgrade", "--help"],
            Self::EligibilityControl => &[],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Check => "upgrade --check",
            Self::RefusalInstall => "upgrade --yes",
            Self::Help => "upgrade --help",
            Self::EligibilityControl => "production official-install eligibility control",
        }
    }
}

/// How one expectation is executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sqr317Execution {
    /// Spawn the isolated binary with `invocation.args()`.
    Child,
    /// Observe eligibility through the production marker gate on the isolated
    /// installation (no child process, no network).
    ProductionEligibilityControl,
}

/// Which filesystem changes a measured invocation may leave behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sqr317WritePolicy {
    /// The change set must be EMPTY across every measured root.
    NoWrites,
    /// Only the explicitly authorized verified-pipeline state paths inside the
    /// isolated installation may change (P1-09).
    AuthorizedVerifiedPipelineOnly,
}

/// How an output capture is decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sqr317CaptureDecoding {
    /// The capture must exist, be readable and be valid UTF-8.
    StrictUtf8,
    /// The capture must exist and be readable; bytes are decoded with an
    /// explicit, validated lossy contract and the number of replacement
    /// characters is recorded in the evidence.
    ValidatedLossy,
}

/// What one measured invocation must produce.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sqr317Expectation {
    invocation: Sqr317Invocation,
    execution: Sqr317Execution,
    expected_exit: Option<i32>,
    expected_eligibility: Option<Sqr317ObservedState>,
    stable_code: Option<&'static str>,
    /// The fixture surface whose `must_include` list must hold, or `None`
    /// when no SQR-317 text contract applies.
    surface: Option<&'static str>,
    /// Whether the shared forbidden list must be absent from the output.
    forbidden_must_be_absent: bool,
    /// Substrings that must NOT appear.
    must_not_contain: &'static [&'static str],
    network_free: bool,
    write_policy: Sqr317WritePolicy,
    capture_decoding: Sqr317CaptureDecoding,
}

/// Production-equivalent refusal eligibility (P1-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sqr317RefusalEligibility {
    /// The PRODUCTION marker validator classified this installation as
    /// NON-official, so production refuses and an affirmative install is a
    /// legitimate, observable measurement.
    RefusalEligible,
    /// The PRODUCTION marker validator classified this installation as
    /// OFFICIAL: production proceeds into the verified pipeline, so the
    /// rehearsal must never schedule an affirmative install.
    Official,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sqr317DispatchContext {
    eligibility: Sqr317RefusalEligibility,
    host: Sqr317Host,
}

/// Dispatch the expectation for the declared installation state, the
/// invocation AND the production-equivalent eligibility / host context.
fn sqr317_dispatch(
    state: Sqr317InstallState,
    invocation: Sqr317Invocation,
    context: Sqr317DispatchContext,
) -> Option<Sqr317Expectation> {
    use Sqr317InstallState as State;
    use Sqr317Invocation as Invocation;

    let refusal_exit = sqr317_refusal_exit_code();

    // P1-04: an affirmative install is NEVER scheduled unless the PRODUCTION
    // marker validator classified this installation as non-official. This
    // gate is independent of the DECLARED state, so a production-valid marker
    // (for example one whose digest uses uppercase hexadecimal) can never
    // enter an affirmative refusal plan.
    if invocation == Invocation::RefusalInstall
        && context.eligibility != Sqr317RefusalEligibility::RefusalEligible
    {
        return None;
    }
    // Defence in depth: an affirmatively declared official install never
    // receives an affirmative install, whatever the eligibility says.
    if invocation == Invocation::RefusalInstall && state == State::OfficialMarker {
        return None;
    }

    // P1-03: the verified network check for an official install cannot
    // complete inside this harness. `upgrade_http_client()` is `https_only`
    // and `manifest_url_for()` is a fixed production HTTPS endpoint, so no
    // loopback fixture can serve the manifest and no test may forge the
    // release signature. The official control therefore observes ELIGIBILITY
    // through the production marker gate and runs only non-network children.
    if state == State::OfficialMarker && invocation == Invocation::Check {
        return None;
    }

    if invocation == Invocation::EligibilityControl {
        return match state {
            State::OfficialMarker => Some(Sqr317Expectation {
                invocation,
                execution: Sqr317Execution::ProductionEligibilityControl,
                expected_exit: Some(0),
                expected_eligibility: Some(Sqr317ObservedState::MarkerOfficial),
                stable_code: None,
                surface: None,
                forbidden_must_be_absent: false,
                must_not_contain: &[],
                network_free: true,
                write_policy: Sqr317WritePolicy::NoWrites,
                capture_decoding: Sqr317CaptureDecoding::StrictUtf8,
            }),
            _ => None,
        };
    }

    // P1-05: a historical binary carries its own (pre-SQR-317) wording, so no
    // text contract is asserted — but it must still terminate NORMALLY and
    // reproduce the ORIGINAL exit/status contract of each invocation.
    if state == State::OldBinary {
        return Some(match invocation {
            Invocation::Check => Sqr317Expectation {
                invocation,
                execution: Sqr317Execution::Child,
                expected_exit: Some(0),
                expected_eligibility: None,
                stable_code: None,
                surface: None,
                forbidden_must_be_absent: false,
                must_not_contain: &[],
                network_free: true,
                write_policy: Sqr317WritePolicy::NoWrites,
                capture_decoding: Sqr317CaptureDecoding::ValidatedLossy,
            },
            Invocation::RefusalInstall => Sqr317Expectation {
                invocation,
                execution: Sqr317Execution::Child,
                expected_exit: Some(refusal_exit),
                expected_eligibility: None,
                stable_code: Some(SQR317_REFUSAL_CODE),
                surface: None,
                forbidden_must_be_absent: false,
                must_not_contain: &[],
                network_free: true,
                write_policy: Sqr317WritePolicy::NoWrites,
                capture_decoding: Sqr317CaptureDecoding::ValidatedLossy,
            },
            Invocation::Help => Sqr317Expectation {
                invocation,
                execution: Sqr317Execution::Child,
                expected_exit: Some(0),
                expected_eligibility: None,
                stable_code: None,
                surface: None,
                forbidden_must_be_absent: false,
                must_not_contain: &[],
                network_free: true,
                write_policy: Sqr317WritePolicy::NoWrites,
                capture_decoding: Sqr317CaptureDecoding::ValidatedLossy,
            },
            _ => return None,
        });
    }

    if invocation == Invocation::Help {
        // An official sample must never publish refusal wording.
        let must_not_contain: &'static [&'static str] = if state == State::OfficialMarker {
            &[
                "not an official signed install",
                "not_official_install",
                "outside the signed release matrix",
                "LBR-UNSUPPORTED-001",
            ]
        } else {
            &[]
        };
        return Some(Sqr317Expectation {
            invocation,
            execution: Sqr317Execution::Child,
            expected_exit: Some(0),
            expected_eligibility: None,
            stable_code: None,
            surface: Some("upgrade_static_help"),
            forbidden_must_be_absent: true,
            must_not_contain,
            network_free: true,
            write_policy: Sqr317WritePolicy::NoWrites,
            capture_decoding: Sqr317CaptureDecoding::StrictUtf8,
        });
    }

    // P1-06: the surfaces follow what production ACTUALLY resolves on this
    // host, not what the rehearsal would like it to resolve.
    let (check_surface, refusal_surface) = match sqr317_expected_production_outcome(context.host) {
        Sqr317ProductionOutcome::NotOfficialInstall => (
            "upgrade_check_human_not_official_install",
            "upgrade_refusal_not_official_install",
        ),
        Sqr317ProductionOutcome::UnsupportedPlatform => (
            "upgrade_check_human_unsupported_platform",
            "upgrade_refusal_unsupported_platform",
        ),
    };

    Some(match invocation {
        Invocation::Check => Sqr317Expectation {
            invocation,
            execution: Sqr317Execution::Child,
            expected_exit: Some(0),
            expected_eligibility: None,
            stable_code: None,
            surface: Some(check_surface),
            forbidden_must_be_absent: true,
            must_not_contain: &[],
            network_free: true,
            write_policy: Sqr317WritePolicy::NoWrites,
            capture_decoding: Sqr317CaptureDecoding::StrictUtf8,
        },
        Invocation::RefusalInstall => Sqr317Expectation {
            invocation,
            execution: Sqr317Execution::Child,
            expected_exit: Some(refusal_exit),
            expected_eligibility: None,
            stable_code: Some(SQR317_REFUSAL_CODE),
            surface: Some(refusal_surface),
            forbidden_must_be_absent: true,
            must_not_contain: &[],
            network_free: true,
            write_policy: Sqr317WritePolicy::NoWrites,
            capture_decoding: Sqr317CaptureDecoding::StrictUtf8,
        },
        _ => return None,
    })
}

/// Every permitted invocation for a declared state, in measurement order.
fn sqr317_invocation_plan(
    state: Sqr317InstallState,
    context: Sqr317DispatchContext,
) -> Vec<Sqr317Expectation> {
    [
        Sqr317Invocation::EligibilityControl,
        Sqr317Invocation::Check,
        Sqr317Invocation::RefusalInstall,
        Sqr317Invocation::Help,
    ]
    .into_iter()
    .filter_map(|invocation| sqr317_dispatch(state, invocation, context))
    .collect()
}

/// The installation state actually observed inside an isolated sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
enum Sqr317ObservedState {
    MarkerAbsent,
    MarkerInvalid,
    MarkerOfficial,
}

/// Production-equivalent refusal eligibility for an observed installation.
///
/// Production classifies an installation with
/// `official_marker_for_target(..).ok().flatten()`: only a validating marker
/// makes the install official, and everything else (absent marker, corrupt
/// marker, wrong schema, wrong source, platform/size/digest mismatch) is
/// NON-official and therefore refusal-eligible.
fn sqr317_affirmative_install_permitted(observed: Sqr317ObservedState) -> bool {
    !matches!(observed, Sqr317ObservedState::MarkerOfficial)
}

/// Inspect the isolated installation and classify its marker using the
/// PRODUCTION validator (P1-04).
///
/// This deliberately calls `official_marker_for_target` through a validated
/// `InstallDir` instead of re-implementing the comparison, so the rehearsal can
/// never disagree with production — including on a marker whose digest uses
/// uppercase hexadecimal, which production accepts via `eq_ignore_ascii_case`.
fn sqr317_observe_install_state(
    install: &Sqr317IsolatedInstall,
    expected_platform: &str,
) -> Result<Sqr317ObservedState, String> {
    use libra::internal::upgrade::{
        lock::InstallDir,
        marker::{MarkerError, official_marker_for_target},
    };

    let dir = InstallDir::open_validated(&install.dir).map_err(|error| {
        format!(
            "cannot open the isolated installation {} with the production install-directory \
             validator: {error}",
            install.dir.display()
        )
    })?;
    match official_marker_for_target(&dir, expected_platform) {
        Ok(Some(_marker)) => Ok(Sqr317ObservedState::MarkerOfficial),
        Ok(None) => Ok(Sqr317ObservedState::MarkerAbsent),
        Err(error) => match error {
            // Production maps every one of these to "not official".
            MarkerError::Corrupt(_)
            | MarkerError::Schema(_)
            | MarkerError::WrongSource(_)
            | MarkerError::TargetMismatch { .. }
            | MarkerError::Dir(_) => Ok(Sqr317ObservedState::MarkerInvalid),
            // The isolated installation itself is broken: fail closed.
            other => Err(format!(
                "cannot classify the isolated installation {}: {other}",
                install.dir.display()
            )),
        },
    }
}

/// The declared state must match what the isolated sample actually contains.
fn sqr317_validate_declared_state(
    declared: Sqr317InstallState,
    observed: Sqr317ObservedState,
) -> Result<(), String> {
    use Sqr317InstallState as Declared;
    use Sqr317ObservedState as Observed;
    match (declared, observed) {
        (Declared::NoMarker, Observed::MarkerAbsent) => Ok(()),
        (Declared::InvalidMarker, Observed::MarkerInvalid) => Ok(()),
        (Declared::OfficialMarker, Observed::MarkerOfficial) => Ok(()),
        (Declared::OldBinary, Observed::MarkerOfficial) => Err(
            "a historical-binary sample must not carry a valid official install marker".to_string(),
        ),
        (Declared::OldBinary, _) => Ok(()),
        (Declared::UnsupportedPlatformControl, Observed::MarkerOfficial) => Err(
            "an unsupported-platform control must not carry a valid official install marker"
                .to_string(),
        ),
        (Declared::UnsupportedPlatformControl, _) => Ok(()),
        (other, observed) => Err(format!(
            "the sample declares {other:?} but the isolated installation observes {observed:?}"
        )),
    }
}

/// Bounded child execution outcomes — timeout, abnormal termination and
/// cleanup failure are DISTINCT results.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sqr317RunOutcome {
    Exited { code: i32 },
    Signalled { signal: Option<i32> },
    TimedOut { reclaimed: bool },
    CleanupFailed { detail: String },
    DeadlineExceeded,
    SpawnFailed { detail: String },
}

fn sqr317_exit_signal(status: ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

fn sqr317_reap_bounded(child: &mut Child, grace: Duration) -> Result<ExitStatus, String> {
    let stop = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= stop {
                    return Err(
                        "the reclaimed child could not be reaped within the grace window"
                            .to_string(),
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(format!("cannot reap the reclaimed child: {error}")),
        }
    }
}

/// Reclaim a child under the SEPARATE, bounded cleanup grace period.
fn sqr317_reclaim(mut child: Child) -> Sqr317RunOutcome {
    if let Err(error) = child.kill() {
        let detail = format!("kill failed: {error}");
        return match sqr317_reap_bounded(&mut child, SQR317_CLEANUP_GRACE) {
            Ok(_) => Sqr317RunOutcome::CleanupFailed { detail },
            Err(reap) => Sqr317RunOutcome::CleanupFailed {
                detail: format!("{detail}; {reap}"),
            },
        };
    }
    match sqr317_reap_bounded(&mut child, SQR317_CLEANUP_GRACE) {
        Ok(_) => Sqr317RunOutcome::TimedOut { reclaimed: true },
        Err(detail) => Sqr317RunOutcome::CleanupFailed { detail },
    }
}

/// The single phase boundary whose deadline check observes an EXHAUSTED
/// cumulative sample budget while [`Sqr317DeterministicBudget`] is armed.
///
/// It is the boundary that accepts a fully measured sample, so arming it proves
/// that the final acceptance check — and not an earlier boundary — rejected a
/// result that would otherwise have been accepted (R4-P2-01).
const SQR317_FINAL_ACCEPTANCE_PHASE: &str = "the final acceptance boundary";

thread_local! {
    /// The armed phase (see [`Sqr317DeterministicBudget`]). `None` — the only
    /// state any other test ever observes — keeps the real wall clock.
    static SQR317_EXHAUSTED_PHASE: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// A narrowly scoped, deterministic stand-in for the deadline wall clock
/// (R4-P2-01).
///
/// The real clock cannot prove WHICH phase boundary rejected a sample: a
/// sub-millisecond deadline is usually already exhausted by the initial
/// pre-check, so a "budget expired during preparation" guard can silently
/// regress into testing the initial refusal path.
///
/// While this guard is armed, the deadline checks of the current thread become
/// fully deterministic: only the boundary tagged with `phase` observes an
/// exhausted budget, every other check — the initial pre-check, the child-wait
/// loop, the pre-spawn check and the post-invocation boundary — observes an
/// open budget, and the real `deadline` argument is ignored. The guard is
/// thread-local and disarms on drop, so no other test can observe it.
#[cfg(unix)]
struct Sqr317DeterministicBudget {
    _private: (),
}

#[cfg(unix)]
impl Sqr317DeterministicBudget {
    /// Arm the hook so that ONLY the boundary tagged with `phase` observes an
    /// exhausted cumulative sample budget.
    fn exhaust_only_at(phase: &'static str) -> Self {
        SQR317_EXHAUSTED_PHASE.with(|armed| armed.set(Some(phase)));
        Self { _private: () }
    }
}

#[cfg(unix)]
impl Drop for Sqr317DeterministicBudget {
    fn drop(&mut self) {
        SQR317_EXHAUSTED_PHASE.with(|armed| armed.set(None));
    }
}

/// Whether the cumulative sample deadline has already passed (P1-10).
fn sqr317_deadline_passed(deadline: Instant) -> bool {
    sqr317_deadline_passed_in_phase(deadline, None)
}

/// The phase-tagged deadline check used by the boundaries the deterministic
/// regression guards must isolate (R4-P2-01).
///
/// Untagged boundaries behave exactly as before. While the deterministic hook
/// is armed the real clock is bypassed entirely, so the guard outcome depends
/// only on the selected phase and never on host load.
fn sqr317_deadline_passed_in_phase(deadline: Instant, phase: Option<&str>) -> bool {
    if let Some(armed) = SQR317_EXHAUSTED_PHASE.with(std::cell::Cell::get) {
        return phase == Some(armed);
    }
    Instant::now() > deadline
}

/// Classify an ALREADY-REAPED child against the cumulative sample deadline.
///
/// Round 4 (P1-10): the child is reaped cleanly first, and only then is the
/// result classified — a completion observed after the applicable deadline is
/// `DeadlineExceeded`, never a silent success.
fn sqr317_classify_completed(status: ExitStatus, deadline: Instant) -> Sqr317RunOutcome {
    if sqr317_deadline_passed(deadline) {
        return Sqr317RunOutcome::DeadlineExceeded;
    }
    match status.code() {
        Some(code) => Sqr317RunOutcome::Exited { code },
        None => Sqr317RunOutcome::Signalled {
            signal: sqr317_exit_signal(status),
        },
    }
}

/// Run one rehearsal child under the SINGLE cumulative sample deadline.
///
/// The deadline is checked before any work AND again IMMEDIATELY before
/// spawning, after the potentially slow pre-spawn digest verification and
/// capture-file creation (P1-10). A child that already exited is still reaped,
/// but a result observed after the deadline is classified as a deadline
/// failure rather than a success.
#[allow(clippy::too_many_arguments)]
fn sqr317_run_bounded(
    program: &Path,
    cwd: &Path,
    args: &[&str],
    env: &[(String, String)],
    stdout_path: &Path,
    stderr_path: &Path,
    deadline: Instant,
    expected: Option<(&str, u64)>,
) -> Sqr317RunOutcome {
    if sqr317_deadline_passed(deadline) {
        return Sqr317RunOutcome::DeadlineExceeded;
    }
    // Re-verify the executable before spawning it. This can be slow, which is
    // exactly why the deadline is re-checked below.
    if let Some((sha256, size)) = expected
        && let Err(detail) = sqr317_verify_executable(program, sha256, size)
    {
        return Sqr317RunOutcome::SpawnFailed { detail };
    }
    let stdout = match fs::File::create(stdout_path) {
        Ok(file) => file,
        Err(error) => {
            return Sqr317RunOutcome::SpawnFailed {
                detail: format!("cannot create {}: {error}", stdout_path.display()),
            };
        }
    };
    let stderr = match fs::File::create(stderr_path) {
        Ok(file) => file,
        Err(error) => {
            return Sqr317RunOutcome::SpawnFailed {
                detail: format!("cannot create {}: {error}", stderr_path.display()),
            };
        }
    };

    // Budget check #2 — immediately before process creation.
    if sqr317_deadline_passed(deadline) {
        return Sqr317RunOutcome::DeadlineExceeded;
    }

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    command.env_clear();
    for (key, value) in env {
        command.env(key, value);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Sqr317RunOutcome::SpawnFailed {
                detail: format!("cannot spawn {}: {error}", program.display()),
            };
        }
    };

    loop {
        match child.try_wait() {
            // P1-10: the already-exited child is reaped here; a result observed
            // after the deadline is still a deadline failure.
            Ok(Some(status)) => return sqr317_classify_completed(status, deadline),
            Ok(None) => {
                if sqr317_deadline_passed(deadline) {
                    return sqr317_reclaim(child);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let detail = format!("cannot poll the approved sample process: {error}");
                return match sqr317_reclaim(child) {
                    Sqr317RunOutcome::CleanupFailed { detail: inner } => {
                        Sqr317RunOutcome::CleanupFailed {
                            detail: format!("{detail}; {inner}"),
                        }
                    }
                    _ => Sqr317RunOutcome::CleanupFailed { detail },
                };
            }
        }
    }
}

/// Why a measured plan stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sqr317PlanError {
    /// An environment prerequisite (timeout / reclamation) — recorded as
    /// BLOCKED, never as a pass.
    Blocked(String),
    /// A contract violation — a hard failure.
    Violation(String),
}

/// One measured case.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sqr317CaseObservation {
    label: &'static str,
    execution: &'static str,
    outcome: Sqr317RunOutcome,
    rendered: String,
    connections: usize,
    changed_install: Vec<String>,
    changed_work: Vec<String>,
    changed_home: Vec<String>,
    capture_replacements: usize,
    eligibility: Option<Sqr317ObservedState>,
}

/// The sanitized per-invocation outcome recorded in the evidence receipt
/// (P1-05). It carries no absolute path and no raw output text.
///
/// Round 4 (R3-P1-01): every observation is explicitly associated with the
/// `(sample_id, install_state)` it measured, so the release aggregation can
/// validate it against that sample's exact expected invocation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sqr317InvocationOutcome {
    sample_id: String,
    install_state: String,
    label: String,
    execution: String,
    termination: String,
    exit_code: Option<i32>,
    connections: u64,
    changed_path_count: u64,
    capture_replacements: u64,
    eligibility: Option<String>,
}

impl Sqr317CaseObservation {
    /// Every changed path across the three measured roots, for diagnostics.
    #[cfg(unix)]
    fn changed_paths_for_message(&self) -> Vec<String> {
        let mut all = Vec::new();
        all.extend_from_slice(&self.changed_install);
        all.extend_from_slice(&self.changed_work);
        all.extend_from_slice(&self.changed_home);
        all
    }

    fn sanitized(&self, sample_id: &str, install_state: &str) -> Sqr317InvocationOutcome {
        let (termination, exit_code) = match &self.outcome {
            Sqr317RunOutcome::Exited { code } => ("exited".to_string(), Some(*code)),
            Sqr317RunOutcome::Signalled { .. } => ("signalled".to_string(), None),
            Sqr317RunOutcome::TimedOut { .. } => ("timed_out".to_string(), None),
            Sqr317RunOutcome::CleanupFailed { .. } => ("cleanup_failed".to_string(), None),
            Sqr317RunOutcome::DeadlineExceeded => ("deadline_exceeded".to_string(), None),
            Sqr317RunOutcome::SpawnFailed { .. } => ("spawn_failed".to_string(), None),
        };
        Sqr317InvocationOutcome {
            sample_id: sample_id.to_string(),
            install_state: install_state.to_string(),
            label: self.label.to_string(),
            execution: self.execution.to_string(),
            termination,
            exit_code,
            connections: self.connections as u64,
            changed_path_count: (self.changed_install.len()
                + self.changed_work.len()
                + self.changed_home.len()) as u64,
            capture_replacements: self.capture_replacements as u64,
            eligibility: self.eligibility.map(|state| format!("{state:?}")),
        }
    }
}

/// Read an output capture. A missing or unreadable capture is a measurement
/// VIOLATION, never an empty string (R2-P1-02).
fn sqr317_read_capture_bytes(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path)
        .map_err(|error| format!("cannot read the output capture {}: {error}", path.display()))
}

/// Decode an output capture under an explicit, validated contract.
fn sqr317_decode_capture(
    path: &Path,
    policy: Sqr317CaptureDecoding,
) -> Result<(String, usize), String> {
    let bytes = sqr317_read_capture_bytes(path)?;
    match policy {
        Sqr317CaptureDecoding::StrictUtf8 => String::from_utf8(bytes)
            .map(|text| (text, 0usize))
            .map_err(|error| {
                format!(
                    "the output capture {} is not valid UTF-8: {error}",
                    path.display()
                )
            }),
        Sqr317CaptureDecoding::ValidatedLossy => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let replacements = text.chars().filter(|c| *c == '\u{FFFD}').count();
            Ok((text, replacements))
        }
    }
}

/// The ONLY paths an authorized verified-pipeline official check may change
/// inside the isolated installation: the anti-rollback state and its advisory
/// locks (P1-09).
const SQR317_AUTHORIZED_OFFICIAL_STATE_FILES: &[&str] = &[
    libra::internal::upgrade::state::STATE_FILE_NAME,
    libra::internal::upgrade::state::FLOORS_FILE_NAME,
    libra::internal::upgrade::lock::LOCK_FILE_NAME,
    libra::internal::upgrade::lock::FLOORS_LOCK_FILE_NAME,
];

/// Whether a `sqr317_changed_paths` entry is an authorized verified-pipeline
/// state change inside the isolated installation.
fn sqr317_is_authorized_official_write(entry: &str) -> bool {
    let Some((kind, path)) = entry.split_once(": ") else {
        return false;
    };
    if kind == "removed" {
        return false;
    }
    let relative = Path::new(path);
    let mut components = relative.components();
    let Some(Component::Normal(name)) = components.next() else {
        return false;
    };
    if components.next().is_some() {
        return false;
    }
    let Some(name) = name.to_str() else {
        return false;
    };
    SQR317_AUTHORIZED_OFFICIAL_STATE_FILES.contains(&name)
}

/// Apply the write policy to the three measured roots.
fn sqr317_evaluate_write_policy(
    label: &str,
    policy: Sqr317WritePolicy,
    changed_install: &[String],
    changed_work: &[String],
    changed_home: &[String],
) -> Result<(), String> {
    match policy {
        Sqr317WritePolicy::NoWrites => {
            let mut all = Vec::new();
            all.extend_from_slice(changed_install);
            all.extend_from_slice(changed_work);
            all.extend_from_slice(changed_home);
            if all.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "`{label}` changed the isolated installation, working directory or identity: \
                     {all:?}"
                ))
            }
        }
        Sqr317WritePolicy::AuthorizedVerifiedPipelineOnly => {
            if !changed_work.is_empty() || !changed_home.is_empty() {
                return Err(format!(
                    "`{label}` changed the working directory or identity outside the authorized \
                     verified-pipeline state: work={changed_work:?} home={changed_home:?}"
                ));
            }
            for entry in changed_install {
                if !sqr317_is_authorized_official_write(entry) {
                    return Err(format!(
                        "`{label}` changed an unauthorized path inside the isolated installation: \
                         {entry}"
                    ));
                }
            }
            Ok(())
        }
    }
}

/// Run one sample's full invocation plan against its isolated installation.
#[allow(clippy::too_many_arguments)]
fn sqr317_execute_plan(
    install: &Sqr317IsolatedInstall,
    work: &Path,
    home: &Path,
    tmp: &Path,
    capture: &Path,
    expected_platform: &str,
    extra_env: &[(&str, &str)],
    plan: &[Sqr317Expectation],
    deadline: Instant,
) -> Result<Vec<Sqr317CaseObservation>, Sqr317PlanError> {
    // P1-10: the cumulative sample deadline covers the COMPLETE sample, so an
    // already-exhausted budget refuses the plan before any filesystem change.
    if sqr317_deadline_passed(deadline) {
        return Err(Sqr317PlanError::Blocked(
            "the cumulative sample budget was already exhausted before the invocation plan \
             started"
                .to_string(),
        ));
    }
    for directory in [capture, work, home, tmp] {
        fs::create_dir_all(directory).map_err(|error| {
            Sqr317PlanError::Violation(format!("cannot create {}: {error}", directory.display()))
        })?;
    }
    sqr317_assert_capture_is_outside_measured_roots(
        capture,
        &[
            ("installation", install.dir.as_path()),
            ("working directory", work),
            ("identity", home),
        ],
    )
    .map_err(Sqr317PlanError::Violation)?;

    let mut observations = Vec::new();
    for expectation in plan {
        // P1-10: every phase boundary re-checks the cumulative sample deadline.
        if sqr317_deadline_passed(deadline) {
            return Err(Sqr317PlanError::Blocked(format!(
                "`{}` was never started: the cumulative sample budget was exhausted",
                expectation.invocation.label()
            )));
        }
        let counter = Sqr317ConnectionCounter::start().map_err(|error| {
            Sqr317PlanError::Violation(format!("cannot bind the loopback proxy: {error}"))
        })?;
        // The measured boundary is ALWAYS enforced; a case that may legitimately
        // reach the network records the attempt instead of asserting zero.
        let proxy_url = counter.proxy_url();
        let mut case_env = sqr317_child_env(home, tmp, Some(proxy_url.as_str()));
        for (key, value) in extra_env {
            case_env.push((key.to_string(), value.to_string()));
        }

        let stdout_path = capture.join("stdout.txt");
        let stderr_path = capture.join("stderr.txt");

        // Baseline immediately before the FIRST measured command of this case.
        let before_install = snapshot_tree(&install.dir).map_err(Sqr317PlanError::Violation)?;
        let before_work = snapshot_tree(work).map_err(Sqr317PlanError::Violation)?;
        let before_home = snapshot_tree(home).map_err(Sqr317PlanError::Violation)?;

        let (outcome, rendered, capture_replacements, eligibility) = match expectation.execution {
            Sqr317Execution::ProductionEligibilityControl => {
                let observed = sqr317_observe_install_state(install, expected_platform)
                    .map_err(Sqr317PlanError::Violation)?;
                if let Some(expected) = expectation.expected_eligibility
                    && observed != expected
                {
                    let _ = counter.finish();
                    return Err(Sqr317PlanError::Violation(format!(
                        "`{}` must observe {expected:?} through the production marker gate, got \
                         {observed:?}",
                        expectation.invocation.label()
                    )));
                }
                (
                    Sqr317RunOutcome::Exited { code: 0 },
                    format!("production marker gate observed {observed:?}"),
                    0usize,
                    Some(observed),
                )
            }
            Sqr317Execution::Child => {
                let outcome = sqr317_run_bounded(
                    &install.binary,
                    work,
                    expectation.invocation.args(),
                    &case_env,
                    &stdout_path,
                    &stderr_path,
                    deadline,
                    Some((&install.sha256, install.size)),
                );

                match &outcome {
                    Sqr317RunOutcome::Exited { .. } => {}
                    // P1-05: abnormal termination is NEVER a successful
                    // execution, whatever the declared contract says.
                    Sqr317RunOutcome::Signalled { .. } => {
                        let _ = counter.finish();
                        return Err(Sqr317PlanError::Violation(format!(
                            "`{}` terminated abnormally and must never count as a measured \
                             sample: {outcome:?}",
                            expectation.invocation.label()
                        )));
                    }
                    Sqr317RunOutcome::TimedOut { .. }
                    | Sqr317RunOutcome::CleanupFailed { .. }
                    | Sqr317RunOutcome::DeadlineExceeded
                    | Sqr317RunOutcome::SpawnFailed { .. } => {
                        let _ = counter.finish();
                        return Err(Sqr317PlanError::Blocked(format!(
                            "`{}` did not complete within the cumulative rehearsal budget: \
                             {outcome:?}",
                            expectation.invocation.label()
                        )));
                    }
                }

                // R2-P1-02: fail closed on missing / unreadable / undecodable
                // captures.
                let (stdout, replaced_out) =
                    sqr317_decode_capture(&stdout_path, expectation.capture_decoding)
                        .map_err(Sqr317PlanError::Violation)?;
                let (stderr, replaced_err) =
                    sqr317_decode_capture(&stderr_path, expectation.capture_decoding)
                        .map_err(Sqr317PlanError::Violation)?;
                (
                    outcome,
                    format!("{stdout}\n{stderr}"),
                    replaced_out + replaced_err,
                    None,
                )
            }
        };

        let connections = counter.finish().map_err(Sqr317PlanError::Violation)?;

        let after_install = snapshot_tree(&install.dir).map_err(Sqr317PlanError::Violation)?;
        let after_work = snapshot_tree(work).map_err(Sqr317PlanError::Violation)?;
        let after_home = snapshot_tree(home).map_err(Sqr317PlanError::Violation)?;

        // P1-09: no capture exclusion is applied to ANY measured root.
        let changed_install = sqr317_changed_paths(
            &before_install,
            &after_install,
            SQR317_DESIGNATED_CAPTURE_PATHS,
        );
        let changed_work =
            sqr317_changed_paths(&before_work, &after_work, SQR317_DESIGNATED_CAPTURE_PATHS);
        let changed_home =
            sqr317_changed_paths(&before_home, &after_home, SQR317_DESIGNATED_CAPTURE_PATHS);

        let label = expectation.invocation.label();

        if let Some(expected_exit) = expectation.expected_exit {
            match &outcome {
                Sqr317RunOutcome::Exited { code } if *code == expected_exit => {}
                other => {
                    return Err(Sqr317PlanError::Violation(format!(
                        "`{label}` must exit {expected_exit}, got {other:?}:\n{rendered}"
                    )));
                }
            }
        }
        if let Some(code) = expectation.stable_code
            && !rendered.contains(code)
        {
            return Err(Sqr317PlanError::Violation(format!(
                "`{label}` must publish the stable code {code}:\n{rendered}"
            )));
        }
        for needle in expectation.must_not_contain {
            if rendered.contains(needle) {
                return Err(Sqr317PlanError::Violation(format!(
                    "`{label}` must not publish {needle:?}:\n{rendered}"
                )));
            }
        }
        if expectation.forbidden_must_be_absent {
            let lowered = rendered.to_ascii_lowercase();
            for forbidden in sqr317_forbidden() {
                if lowered.contains(&forbidden.to_ascii_lowercase()) {
                    return Err(Sqr317PlanError::Violation(format!(
                        "`{label}` published the executable step {forbidden:?}:\n{rendered}"
                    )));
                }
            }
        }
        if let Some(surface) = expectation.surface {
            let violations = sqr317_violations(surface, &rendered);
            if !violations.is_empty() {
                return Err(Sqr317PlanError::Violation(format!(
                    "`{label}` violates the {surface} contract: {violations:?}:\n{rendered}"
                )));
            }
        }
        if expectation.network_free && connections != 0 {
            return Err(Sqr317PlanError::Violation(format!(
                "`{label}` must issue zero upgrade network requests (observed {connections})"
            )));
        }
        sqr317_evaluate_write_policy(
            label,
            expectation.write_policy,
            &changed_install,
            &changed_work,
            &changed_home,
        )
        .map_err(Sqr317PlanError::Violation)?;

        // The executed binary must never be replaced, whatever the outcome.
        sqr317_verify_executable(&install.binary, &install.sha256, install.size)
            .map_err(Sqr317PlanError::Violation)?;

        // P1-10: a result observed after the cumulative deadline is never
        // accepted as a measured success.
        if sqr317_deadline_passed(deadline) {
            return Err(Sqr317PlanError::Blocked(format!(
                "`{label}` completed after the cumulative sample budget was exhausted"
            )));
        }

        observations.push(Sqr317CaseObservation {
            label,
            execution: match expectation.execution {
                Sqr317Execution::Child => "child",
                Sqr317Execution::ProductionEligibilityControl => "production_eligibility_control",
            },
            outcome,
            rendered,
            connections,
            changed_install,
            changed_work,
            changed_home,
            capture_replacements,
            eligibility,
        });
    }
    // P1-10: the final acceptance boundary.
    // R4-P2-01: this boundary is phase-tagged so a deterministic guard can
    // prove it rejects a sample whose invocation completed successfully.
    if sqr317_deadline_passed_in_phase(deadline, Some(SQR317_FINAL_ACCEPTANCE_PHASE)) {
        return Err(Sqr317PlanError::Blocked(
            "the cumulative sample budget was exhausted before the sample could be accepted"
                .to_string(),
        ));
    }
    Ok(observations)
}

// ───────────────────── SQR-317 deterministic helper guards ──────────────────

#[test]
fn sqr317_target_binary_names_are_validated_and_contained() {
    assert!(sqr317_validate_target_binary_name(SQR317_APPROVED_TARGET_BINARY).is_ok());

    for rejected in [
        "",
        ".",
        "..",
        "/usr/bin/libra",
        "../libra",
        "sub/libra",
        "./libra",
        "libra.exe",
        "notlibra",
        "libra/",
    ] {
        if rejected == SQR317_APPROVED_TARGET_BINARY {
            continue;
        }
        assert!(
            sqr317_validate_target_binary_name(rejected).is_err(),
            "target_binary {rejected:?} must be rejected"
        );
    }

    // Containment: a resolved binary must stay directly inside the isolated
    // directory, even when a symlink tries to escape.
    let scratch = tempdir().expect("tempdir");
    let install = scratch.path().join("install");
    fs::create_dir_all(&install).expect("create install dir");
    let inside = install.join(SQR317_APPROVED_TARGET_BINARY);
    fs::write(&inside, b"payload").expect("write binary");

    let resolved = sqr317_contained_binary(&install, SQR317_APPROVED_TARGET_BINARY)
        .expect("a plain file inside the isolated directory is contained");
    assert_eq!(
        resolved.parent().expect("parent"),
        install.canonicalize().expect("canonical install")
    );

    // A symlink that points outside must NOT be accepted as the executable.
    let outside = scratch.path().join("outside");
    fs::create_dir_all(&outside).expect("create outside dir");
    fs::write(outside.join("escape"), b"payload").expect("write escape target");
    #[cfg(unix)]
    {
        fs::remove_file(&inside).expect("remove the staged file");
        std::os::unix::fs::symlink(outside.join("escape"), &inside)
            .expect("plant an escaping symlink");
        assert!(
            sqr317_contained_binary(&install, SQR317_APPROVED_TARGET_BINARY).is_err(),
            "a symlink that resolves outside the isolated directory must be rejected"
        );
    }
    let _ = outside;
}

#[test]
fn sqr317_executable_digest_and_size_are_reverified() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join(SQR317_APPROVED_TARGET_BINARY);
    fs::write(&path, b"approved-bytes").expect("write");
    let digest = hex::encode(sha2::Sha256::digest(b"approved-bytes"));

    assert!(sqr317_verify_executable(&path, &digest, 14).is_ok());
    assert!(sqr317_verify_executable(&path, &digest, 15).is_err());
    assert!(sqr317_verify_executable(&path, &"0".repeat(64), 14).is_err());
    assert!(sqr317_verify_executable(&dir.path().join("missing"), &digest, 14).is_err());
}

/// R2-P1-03: the environment guard compares `PathBuf` values built with the
/// same platform-native path operations, from an isolated temporary root.
#[test]
fn sqr317_child_environment_is_isolated_and_inherits_nothing() {
    let root = tempdir().expect("isolated environment root");
    let home = root.path().join("isolated").join("home");
    let tmp = root.path().join("isolated").join("tmp");
    let env = sqr317_child_env(&home, &tmp, Some("http://127.0.0.1:9"));

    let keys: BTreeSet<&str> = env.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        keys.len(),
        env.len(),
        "the child environment must not declare a duplicate key: {env:?}"
    );

    for forbidden in [
        "NO_PROXY",
        "no_proxy",
        "LIBRA_CONFIG_GLOBAL_DB",
        "LIBRA_CONFIG_SYSTEM_DB",
        "LIBRA_STORAGE_BUCKET",
        "LIBRA_STORAGE_ENDPOINT",
        "LIBRA_READ_POLICY",
        "LIBRA_TEST",
    ] {
        assert!(
            !keys.contains(forbidden),
            "the child environment must not carry {forbidden}: {env:?}"
        );
    }

    let path_of = |key: &str| {
        PathBuf::from(
            env.iter()
                .find(|(candidate, _)| candidate == key)
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| panic!("the child environment must define {key}")),
        )
    };
    assert_eq!(path_of("HOME"), home);
    assert_eq!(path_of("USERPROFILE"), home);
    assert_eq!(path_of("LIBRA_HOME"), home.join(".libra"));
    assert_eq!(path_of("TMPDIR"), tmp);
    assert_eq!(path_of("TMP"), tmp);
    assert_eq!(path_of("TEMP"), tmp);

    for proxy in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        assert_eq!(
            env.iter()
                .find(|(candidate, _)| candidate == proxy)
                .map(|(_, value)| value.as_str()),
            Some("http://127.0.0.1:9"),
            "every proxy variable must point at the measured boundary"
        );
    }

    // The builder is pure: it never mutates the outer process environment.
    assert_eq!(
        env,
        sqr317_child_env(&home, &tmp, Some("http://127.0.0.1:9"))
    );
    let without_proxy = sqr317_child_env(&home, &tmp, None);
    assert!(
        !without_proxy
            .iter()
            .any(|(key, _)| key.to_ascii_lowercase().ends_with("_proxy")),
        "no proxy variables may be declared without a measured boundary"
    );
}

#[test]
fn sqr317_invocation_dispatch_depends_on_state_invocation_and_eligibility() {
    use Sqr317InstallState as State;
    use Sqr317Invocation as Invocation;

    let matrix_host = Sqr317Host {
        os: "linux",
        arch: "x86_64",
        platform: Some(libra::internal::upgrade::platform::Platform::LinuxAmd64),
    };
    let refusal_eligible = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::RefusalEligible,
        host: matrix_host,
    };
    let official = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::Official,
        host: matrix_host,
    };

    // An affirmative install is NEVER run against an official install.
    assert!(
        sqr317_dispatch(
            State::OfficialMarker,
            Invocation::RefusalInstall,
            refusal_eligible
        )
        .is_none()
    );

    // P1-04: the affirmative gate is driven by the PRODUCTION marker
    // classification, not by the declared state. A production-valid marker
    // must never enter an affirmative refusal plan, whatever the state says.
    for state in [
        State::NoMarker,
        State::InvalidMarker,
        State::OldBinary,
        State::UnsupportedPlatformControl,
    ] {
        assert!(
            sqr317_dispatch(state, Invocation::RefusalInstall, official).is_none(),
            "{state:?} must not receive an affirmative install when production classifies the \
             installation as official"
        );
        assert!(
            sqr317_dispatch(state, Invocation::RefusalInstall, refusal_eligible).is_some(),
            "{state:?} must receive an affirmative install when production classifies the \
             installation as non-official"
        );
    }

    // P1-03: the official control is a non-installing eligibility observation.
    let official_check = sqr317_dispatch(State::OfficialMarker, Invocation::Check, official);
    assert!(
        official_check.is_none(),
        "the verified network check cannot complete in-harness for an official install"
    );
    let control = sqr317_dispatch(
        State::OfficialMarker,
        Invocation::EligibilityControl,
        official,
    )
    .expect("the official control must observe eligibility");
    assert_eq!(
        control.execution,
        Sqr317Execution::ProductionEligibilityControl
    );
    assert_eq!(
        control.expected_eligibility,
        Some(Sqr317ObservedState::MarkerOfficial)
    );
    assert!(control.network_free);
    assert_eq!(control.write_policy, Sqr317WritePolicy::NoWrites);

    // Help always succeeds and carries the static-help contract.
    for state in [
        State::OfficialMarker,
        State::NoMarker,
        State::InvalidMarker,
        State::UnsupportedPlatformControl,
    ] {
        let help = sqr317_dispatch(state, Invocation::Help, refusal_eligible)
            .expect("help is always permitted");
        assert_eq!(help.expected_exit, Some(0));
        assert_eq!(help.surface, Some("upgrade_static_help"));
    }

    // Check and refusal use their OWN fixtures, never each other's.
    let check =
        sqr317_dispatch(State::NoMarker, Invocation::Check, refusal_eligible).expect("check");
    let refusal = sqr317_dispatch(
        State::NoMarker,
        Invocation::RefusalInstall,
        refusal_eligible,
    )
    .expect("refusal install");
    assert_eq!(
        check.surface,
        Some("upgrade_check_human_not_official_install")
    );
    assert_eq!(
        refusal.surface,
        Some("upgrade_refusal_not_official_install")
    );
    assert_eq!(check.expected_exit, Some(0));
    assert_eq!(refusal.expected_exit, Some(sqr317_refusal_exit_code()));
    assert_eq!(refusal.stable_code, Some(SQR317_REFUSAL_CODE));
    assert_eq!(check.stable_code, None);

    // P1-05: a historical binary is measured against its ORIGINAL exit/status
    // contract, never against the new-end text — but it is no longer
    // observe-anything: normal termination and the approved exit are REQUIRED.
    for (invocation, expected_exit, expected_code) in [
        (Invocation::Check, Some(0), None),
        (
            Invocation::RefusalInstall,
            Some(sqr317_refusal_exit_code()),
            Some(SQR317_REFUSAL_CODE),
        ),
        (Invocation::Help, Some(0), None),
    ] {
        let observation = sqr317_dispatch(State::OldBinary, invocation, refusal_eligible)
            .expect("the historical contract must be measurable");
        assert_eq!(
            observation.expected_exit, expected_exit,
            "{invocation:?} must pin the original historical exit status"
        );
        assert_eq!(observation.stable_code, expected_code);
        assert_eq!(observation.surface, None);
        assert!(!observation.forbidden_must_be_absent);
        assert!(observation.network_free);
        assert_eq!(observation.write_policy, Sqr317WritePolicy::NoWrites);
        assert_eq!(
            observation.capture_decoding,
            Sqr317CaptureDecoding::ValidatedLossy
        );
    }

    // P1-07: every state that asserts the new-end text contract must also be
    // bound to the approved CURRENT candidate build — including
    // `OfficialMarker`, which executes the current static-help contract.
    for state in [
        State::OfficialMarker,
        State::NoMarker,
        State::InvalidMarker,
        State::UnsupportedPlatformControl,
    ] {
        assert!(
            state.asserts_new_end_guidance() || state == State::OfficialMarker,
            "{state:?} must assert the current build's contract"
        );
        assert!(
            state.is_current_candidate(),
            "{state:?} must be bound to the approved current candidate build"
        );
    }
    assert!(
        !State::OldBinary.is_current_candidate(),
        "a historical binary must never be treated as the current candidate"
    );

    // Every state's plan is complete and never contains an unpermitted
    // invocation.
    for state in [
        State::OfficialMarker,
        State::NoMarker,
        State::InvalidMarker,
        State::OldBinary,
        State::UnsupportedPlatformControl,
    ] {
        for context in [refusal_eligible, official] {
            let plan = sqr317_invocation_plan(state, context);
            assert!(
                !plan.is_empty(),
                "{state:?} / {context:?} must have a measurable plan"
            );
            if context.eligibility == Sqr317RefusalEligibility::Official {
                assert!(
                    plan.iter()
                        .all(|entry| entry.invocation != Invocation::RefusalInstall),
                    "{state:?} must never schedule an affirmative install for a production-valid \
                     marker"
                );
            }
        }
    }
}

/// P1-06: the off-matrix production routing is asserted as it actually is,
/// and the unreachable `UnsupportedPlatform` branch is documented rather than
/// expected.
#[test]
fn sqr317_off_matrix_routing_matches_the_real_production_path() {
    use libra::internal::upgrade::platform::{Platform, PlatformSupport};

    // Every published platform is `Supported`, so production's early
    // `UnsupportedPlatform` branch (`Some(platform)` whose support is not
    // `Supported`) is unreachable on a real host today.
    for platform in Platform::RELEASE_MATRIX {
        assert_eq!(
            platform.support(),
            PlatformSupport::Supported,
            "{platform} must stay supported; a change here needs the owning track"
        );
    }

    // An off-matrix host fails `resolve_install_context()` (which requires
    // `Platform::current()?`) and therefore resolves to `NotOfficialInstall`.
    let off_matrix = Sqr317Host {
        os: "linux",
        arch: "armv7",
        platform: None,
    };
    assert_eq!(
        sqr317_expected_production_outcome(off_matrix),
        Sqr317ProductionOutcome::NotOfficialInstall
    );

    // The off-matrix control therefore expects the NOT-OFFICIAL surfaces.
    let context = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::RefusalEligible,
        host: off_matrix,
    };
    let check = sqr317_dispatch(
        Sqr317InstallState::UnsupportedPlatformControl,
        Sqr317Invocation::Check,
        context,
    )
    .expect("control check");
    assert_eq!(
        check.surface,
        Some("upgrade_check_human_not_official_install"),
        "the real off-matrix observation must not expect an unreachable unsupported-platform \
         outcome"
    );

    // A controlled `UnsupportedPlatform` outcome is only reachable through a
    // platform whose support is not `Supported`; it is represented by the
    // `UnsupportedPlatform` surfaces, which the harness can dispatch when a
    // future production routing change makes it reachable.
    let mut controlled = off_matrix;
    controlled.platform = Some(Platform::LinuxAmd64);
    assert_eq!(
        sqr317_expected_production_outcome(controlled),
        Sqr317ProductionOutcome::NotOfficialInstall
    );
}

#[test]
fn sqr317_typed_sample_schema_rejects_lossy_metadata() {
    let complete = serde_json::json!({
        "id": "sample-1",
        "platform": "linux-amd64",
        "install_dir": "/protected/install",
        "target_binary": SQR317_APPROVED_TARGET_BINARY,
        "sha256": "a".repeat(64),
        "size": 4096,
        "original_install_state": "no_marker",
        "approved_scope": SQR317_APPROVED_SCOPE,
        "build_identity": sqr317_current_candidate_identity(&"a".repeat(64)),
        "host_os": "linux",
        "host_arch": "x86_64",
        "support_channels": ["trusted_support", "signed_release_matrix"],
        "signature": { "key_id": "libra-release-1", "ed25519_hex": "00" },
    });
    let parsed = sqr317_parse_sample(&complete).expect("a complete sample must parse");
    assert_eq!(parsed.id, "sample-1");
    assert_eq!(parsed.original_install_state, Sqr317InstallState::NoMarker);
    assert_eq!(parsed.support_channels.len(), 2);
    assert_eq!(parsed.host_os, "linux");
    assert_eq!(parsed.host_arch, "x86_64");

    // Every required field must be present and correctly typed — a missing
    // field must never degrade into an empty string in the signed input.
    for field in [
        "id",
        "platform",
        "install_dir",
        "target_binary",
        "sha256",
        "original_install_state",
        "approved_scope",
        "build_identity",
        "host_os",
        "host_arch",
        "support_channels",
        "signature",
    ] {
        let mut broken = complete.clone();
        broken.as_object_mut().expect("object").remove(field);
        assert!(
            sqr317_parse_sample(&broken).is_err(),
            "a sample missing {field:?} must be rejected"
        );
    }
    let mut wrong_type = complete.clone();
    wrong_type["size"] = serde_json::json!("4096");
    assert!(
        sqr317_parse_sample(&wrong_type).is_err(),
        "a wrongly typed size must be rejected"
    );
    let mut empty_channel = complete.clone();
    empty_channel["support_channels"] = serde_json::json!([]);
    assert!(
        sqr317_parse_sample(&empty_channel).is_err(),
        "an empty support-channel list must be rejected"
    );
    let mut unknown_state = complete.clone();
    unknown_state["original_install_state"] = serde_json::json!("whatever");
    assert!(
        sqr317_parse_sample(&unknown_state).is_err(),
        "an unknown installation state must be rejected"
    );

    // The approved scope is REQUIRED and must match the approved value.
    let mut wrong_scope = complete.clone();
    wrong_scope["approved_scope"] = serde_json::json!("something-else");
    let rejected_scope = sqr317_parse_sample(&wrong_scope).expect("parses");
    assert_ne!(rejected_scope.approved_scope, SQR317_APPROVED_SCOPE);

    // Build identity, host declaration, support channels and the ROOT release
    // candidate identity are part of the signed input (round 4, P1-07).
    let candidate = sqr317_test_candidate_identity();
    let signing = sqr317_sample_signing_bytes("run-1", &candidate, &parsed);
    let signing = String::from_utf8_lossy(&signing).to_string();
    assert!(signing.contains(SQR317_SIGNING_DOMAIN));
    assert!(signing.contains(&parsed.build_identity));
    assert!(signing.contains(&parsed.host_os));
    assert!(signing.contains(&parsed.host_arch));
    assert!(signing.contains(&parsed.support_channels[0]));
    assert!(signing.contains(SQR317_APPROVED_SCOPE));
    assert!(signing.contains("run-1"));
    assert!(signing.contains(&candidate));
    assert!(signing.contains(&parsed.sha256));
    assert!(signing.contains("4096"));
}

/// The approved ROOT release identity used by the deterministic guards.
///
/// Built from [`SQR317_PACKAGE_VERSION`] so it can never drift away from the
/// build under test.
fn sqr317_test_candidate_identity() -> String {
    format!("libra@{SQR317_PACKAGE_VERSION}#release:2026-12-30")
}

/// Round 4 (P1-07): the root release candidate identity must be canonical,
/// must declare THIS build's package version, must agree with every
/// current-candidate sample and must never cover a platform that mixes several
/// current builds.
#[test]
fn sqr317_root_candidate_identity_is_bound_to_the_approved_samples() {
    use Sqr317InstallState as State;
    use libra::internal::upgrade::platform::Platform;

    let mut complete = Vec::new();
    for platform in Platform::RELEASE_MATRIX {
        for state in SQR317_REQUIRED_MATRIX_STATES {
            complete.push(sqr317_sample(platform.as_str(), state));
        }
    }
    complete.push(sqr317_sample(
        "linux-armv7",
        State::UnsupportedPlatformControl,
    ));

    let approved = sqr317_test_candidate_identity();
    assert!(
        sqr317_validate_candidate_binding(&approved, &complete).is_ok(),
        "the approved root identity must bind to a complete inventory: {:?}",
        sqr317_validate_candidate_binding(&approved, &complete)
    );

    // A modified root candidate identity is REJECTED.
    for rejected in [
        "libra@0.0.1#release:2026-12-30".to_string(),
        format!("libra@{SQR317_PACKAGE_VERSION}"),
        "notlibra@0.23.1#release:x".to_string(),
        "libra@0.23#release:x".to_string(),
        format!("libra@{SQR317_PACKAGE_VERSION}#release:"),
        format!("libra@{SQR317_PACKAGE_VERSION}#sha256:aaaa"),
        format!("libra@{SQR317_PACKAGE_VERSION}#release:with space"),
        String::new(),
    ] {
        assert!(
            sqr317_validate_candidate_binding(&rejected, &complete).is_err(),
            "root candidate identity {rejected:?} must be rejected"
        );
    }

    // Mixed current builds under ONE claimed candidate must be rejected, even
    // when each sample is internally consistent.
    let mut mixed = complete.clone();
    for sample in mixed.iter_mut() {
        if sample.platform == "linux-amd64" && sample.original_install_state == State::NoMarker {
            sample.sha256 = "d".repeat(64);
            sample.build_identity = sqr317_current_candidate_identity(&sample.sha256);
        }
    }
    let problems = sqr317_validate_candidate_binding(&approved, &mixed)
        .expect_err("mixed current builds under one claimed candidate must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("mixes") && problem.contains("linux-amd64")),
        "the problem list must name the mixed platform: {problems:?}"
    );

    // The per-platform parity guard is also part of the inventory validator.
    assert!(
        sqr317_validate_sample_inventory(&mixed).is_err(),
        "the inventory validator must reject mixed current builds too"
    );

    // Historical samples must stay distinctly different: a platform whose
    // historical binary collides with its current build is still rejected.
    let mut colliding = complete.clone();
    for sample in colliding.iter_mut() {
        if sample.platform == "darwin-arm64" && sample.original_install_state == State::OldBinary {
            sample.sha256 = "a".repeat(64);
            sample.build_identity = sqr317_current_candidate_identity(&sample.sha256);
        }
    }
    assert!(
        sqr317_validate_candidate_binding(&approved, &colliding).is_err(),
        "a historical sample colliding with the current build must be rejected"
    );
}

/// Round 4 (P1-07): the root candidate identity is part of the DETACHED
/// signing input, so changing it in the manifest invalidates every already
/// signed sample. This exercises the real Ed25519 positive path with a locally
/// generated key pair instead of only the rejection paths.
#[test]
fn sqr317_signed_samples_reject_a_modified_root_candidate_identity() {
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    let seed = [0x42u8; 32];
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).expect("deterministic Ed25519 key pair");
    let mut public = [0u8; 32];
    public.copy_from_slice(pair.public_key().as_ref());
    let trust = [Sqr317TrustKey {
        key_id: "sqr317-deterministic-test-key",
        ed25519_pubkey: public,
    }];

    let candidate = sqr317_test_candidate_identity();
    let mut sample = sqr317_sample("linux-amd64", Sqr317InstallState::NoMarker);
    sample.signature_key_id = "sqr317-deterministic-test-key".to_string();
    let message = sqr317_sample_signing_bytes("run-1", &candidate, &sample);
    sample.signature_ed25519_hex = hex::encode(pair.sign(&message).as_ref());

    assert!(
        sqr317_verify_sample_signature("run-1", &candidate, &sample, &trust).is_ok(),
        "a sample signed over the approved run + candidate binding must verify"
    );

    // A modified root candidate identity must fail the detached signature.
    let other_candidate = format!("libra@{SQR317_PACKAGE_VERSION}#release:2027-01-01");
    assert!(
        sqr317_verify_sample_signature("run-1", &other_candidate, &sample, &trust).is_err(),
        "a modified root candidate_identity must invalidate the signed sample"
    );

    // A modified run id must fail too.
    assert!(
        sqr317_verify_sample_signature("run-2", &candidate, &sample, &trust).is_err(),
        "a modified run_id must invalidate the signed sample"
    );

    // A modified sample field must fail too.
    let mut tampered = sample.clone();
    tampered.sha256 = "e".repeat(64);
    tampered.build_identity = sqr317_current_candidate_identity(&tampered.sha256);
    assert!(
        sqr317_verify_sample_signature("run-1", &candidate, &tampered, &trust).is_err(),
        "a modified sample digest must invalidate the signed sample"
    );

    // An unknown signing key must be rejected, never silently accepted.
    let mut unknown_key = sample.clone();
    unknown_key.signature_key_id = "some-other-key".to_string();
    assert!(
        sqr317_verify_sample_signature("run-1", &candidate, &unknown_key, &trust).is_err(),
        "a sample signed by an unshipped key must be rejected"
    );
}

fn sqr317_sample(platform: &str, state: Sqr317InstallState) -> Sqr317Sample {
    let (host_os, host_arch) = match libra::internal::upgrade::platform::Platform::parse(platform) {
        Some(parsed) => {
            let (os, arch) = sqr317_canonical_host(parsed);
            (os.to_string(), arch.to_string())
        }
        None => ("linux".to_string(), "armv7".to_string()),
    };
    let sha256 = if state == Sqr317InstallState::OldBinary {
        "b".repeat(64)
    } else {
        "a".repeat(64)
    };
    let build_identity = if state == Sqr317InstallState::OldBinary {
        format!("libra@0.0.1#sha256:{sha256}")
    } else {
        sqr317_current_candidate_identity(&sha256)
    };
    let support_channels =
        if libra::internal::upgrade::platform::Platform::parse(platform).is_some() {
            vec![
                "trusted_support".to_string(),
                "signed_release_matrix".to_string(),
            ]
        } else {
            vec![
                "trusted_support".to_string(),
                "approved_source_build_provenance".to_string(),
            ]
        };
    Sqr317Sample {
        id: format!("{platform}-{}", state.as_str()),
        platform: platform.to_string(),
        install_dir: PathBuf::from("/protected/install"),
        target_binary: SQR317_APPROVED_TARGET_BINARY.to_string(),
        sha256,
        size: 4096,
        original_install_state: state,
        approved_scope: SQR317_APPROVED_SCOPE.to_string(),
        build_identity,
        host_os,
        host_arch,
        support_channels,
        signature_key_id: "libra-release-1".to_string(),
        signature_ed25519_hex: "00".to_string(),
    }
}

#[test]
fn sqr317_sample_coverage_must_be_unique_and_complete() {
    use Sqr317InstallState as State;
    use libra::internal::upgrade::platform::Platform;

    let mut complete = Vec::new();
    for platform in Platform::RELEASE_MATRIX {
        for state in SQR317_REQUIRED_MATRIX_STATES {
            complete.push(sqr317_sample(platform.as_str(), state));
        }
    }
    complete.push(sqr317_sample(
        "linux-armv7",
        State::UnsupportedPlatformControl,
    ));
    assert!(
        sqr317_validate_sample_inventory(&complete).is_ok(),
        "a complete matrix plus an unsupported-platform control must validate: {:?}",
        sqr317_validate_sample_inventory(&complete)
    );

    // A missing state must be rejected.
    let mut incomplete = complete.clone();
    incomplete.retain(|sample| {
        !(sample.platform == "linux-amd64" && sample.original_install_state == State::OldBinary)
    });
    let problems = sqr317_validate_sample_inventory(&incomplete)
        .expect_err("an incomplete state inventory must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("linux-amd64") && problem.contains("old_binary")),
        "the problem list must name the missing state: {problems:?}"
    );

    // A duplicated state must be rejected.
    let mut duplicated = complete.clone();
    duplicated.push(sqr317_sample("linux-amd64", State::NoMarker));
    let problems = sqr317_validate_sample_inventory(&duplicated)
        .expect_err("a duplicated state must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("duplicate")),
        "the problem list must name the duplicate: {problems:?}"
    );

    // An off-matrix platform must declare the explicit control state.
    let mut wrong_control = complete.clone();
    wrong_control.retain(|sample| sample.platform != "linux-armv7");
    wrong_control.push(sqr317_sample("linux-armv7", State::NoMarker));
    assert!(
        sqr317_validate_sample_inventory(&wrong_control).is_err(),
        "an off-matrix platform must declare the unsupported-platform control state"
    );
}

/// Validate that every declared platform carries a unique, complete set of
/// required installation states.
fn sqr317_validate_sample_coverage(samples: &[Sqr317Sample]) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    let mut seen: BTreeSet<(String, &'static str)> = BTreeSet::new();
    let mut by_platform: BTreeMap<String, BTreeSet<Sqr317InstallState>> = BTreeMap::new();

    for sample in samples {
        let key = (
            sample.platform.clone(),
            sample.original_install_state.as_str(),
        );
        if !seen.insert(key) {
            problems.push(format!(
                "duplicate sample for platform {} state {}",
                sample.platform,
                sample.original_install_state.as_str()
            ));
        }
        by_platform
            .entry(sample.platform.clone())
            .or_default()
            .insert(sample.original_install_state);
    }

    for (platform, states) in &by_platform {
        for required in sqr317_required_states_for(platform) {
            if !states.contains(required) {
                problems.push(format!(
                    "platform {platform} is missing the required state {}",
                    required.as_str()
                ));
            }
        }
        let allowed: BTreeSet<Sqr317InstallState> = sqr317_required_states_for(platform)
            .iter()
            .copied()
            .collect();
        for state in states {
            if !allowed.contains(state) {
                problems.push(format!(
                    "platform {platform} declares the unapproved state {}",
                    state.as_str()
                ));
            }
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// P1-07: every current-candidate sample must be bound to the approved current
/// build identity (which itself binds the executable digest), and every
/// historical sample must carry a DISTINCT identity and a DISTINCT executable.
fn sqr317_validate_build_identities(samples: &[Sqr317Sample]) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    let mut current_digests: BTreeSet<String> = BTreeSet::new();

    for sample in samples {
        match sqr317_parse_build_identity(&sample.build_identity) {
            Err(error) => problems.push(format!("sample {}: {error}", sample.id)),
            Ok((version, digest)) => {
                if !digest.eq_ignore_ascii_case(&sample.sha256) {
                    problems.push(format!(
                        "sample {} declares build_identity digest {digest} but the approved \
                         executable digest is {}",
                        sample.id, sample.sha256
                    ));
                }
                if sample.original_install_state.is_current_candidate() {
                    if version != SQR317_PACKAGE_VERSION {
                        problems.push(format!(
                            "sample {} is a current-candidate sample but declares version {version} \
                             instead of {SQR317_PACKAGE_VERSION}",
                            sample.id
                        ));
                    }
                    current_digests.insert(sample.sha256.to_ascii_lowercase());
                } else if version == SQR317_PACKAGE_VERSION {
                    problems.push(format!(
                        "sample {} is a historical-binary sample but declares the current \
                         package version {version}",
                        sample.id
                    ));
                }
            }
        }
    }

    for sample in samples {
        if sample.original_install_state != Sqr317InstallState::OldBinary {
            continue;
        }
        if current_digests.contains(&sample.sha256.to_ascii_lowercase()) {
            problems.push(format!(
                "historical sample {} shares its executable digest with a current-candidate \
                 sample; the historical binary must be a distinct executable",
                sample.id
            ));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// P1-06: a matrix sample must declare the canonical host of its platform, and
/// an off-matrix control must declare the exact OS/architecture it runs on.
fn sqr317_validate_host_declarations(samples: &[Sqr317Sample]) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    for sample in samples {
        match libra::internal::upgrade::platform::Platform::parse(&sample.platform) {
            Some(platform) => {
                let (os, arch) = sqr317_canonical_host(platform);
                if sample.host_os != os || sample.host_arch != arch {
                    problems.push(format!(
                        "sample {} declares host {}/{} but platform {} runs on {os}/{arch}",
                        sample.id, sample.host_os, sample.host_arch, sample.platform
                    ));
                }
            }
            None => {
                if sample.host_os.is_empty() || sample.host_arch.is_empty() {
                    problems.push(format!(
                        "off-matrix sample {} must declare the exact host OS and architecture",
                        sample.id
                    ));
                }
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// P1-07: support metadata must be applicable to the declared platform class.
fn sqr317_validate_support_metadata(samples: &[Sqr317Sample]) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    for sample in samples {
        if let Err(error) =
            sqr317_validate_support_channels(&sample.platform, &sample.support_channels)
        {
            problems.push(format!("sample {}: {error}", sample.id));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The complete approved-inventory validation used by the native harness.
fn sqr317_validate_sample_inventory(samples: &[Sqr317Sample]) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    if let Err(mut found) = sqr317_validate_sample_coverage(samples) {
        problems.append(&mut found);
    }
    if let Err(mut found) = sqr317_validate_build_identities(samples) {
        problems.append(&mut found);
    }
    if let Err(mut found) = sqr317_validate_host_declarations(samples) {
        problems.append(&mut found);
    }
    if let Err(mut found) = sqr317_validate_support_metadata(samples) {
        problems.append(&mut found);
    }
    // Round 4 (P1-07): one platform must never mix several current-candidate
    // builds under one claimed release candidate.
    if let Err(mut found) = sqr317_validate_current_candidate_parity(samples) {
        problems.append(&mut found);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

#[test]
fn sqr317_repeated_current_and_historical_identities_are_rejected() {
    use Sqr317InstallState as State;
    use libra::internal::upgrade::platform::Platform;

    let mut complete = Vec::new();
    for platform in Platform::RELEASE_MATRIX {
        for state in SQR317_REQUIRED_MATRIX_STATES {
            complete.push(sqr317_sample(platform.as_str(), state));
        }
    }
    assert!(sqr317_validate_build_identities(&complete).is_ok());

    // A historical sample that reuses the CURRENT candidate executable and
    // identity must be rejected.
    let mut repeated = complete.clone();
    for sample in repeated.iter_mut() {
        if sample.platform == "linux-amd64" && sample.original_install_state == State::OldBinary {
            sample.sha256 = "a".repeat(64);
            sample.build_identity = sqr317_current_candidate_identity(&sample.sha256);
        }
    }
    let problems = sqr317_validate_build_identities(&repeated)
        .expect_err("a historical sample reusing the current candidate must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("historical-binary sample")),
        "the problem list must name the historical/current collision: {problems:?}"
    );

    // A current-candidate sample that is not the approved build must be
    // rejected.
    let mut wrong_build = complete.clone();
    for sample in wrong_build.iter_mut() {
        if sample.platform == "linux-amd64" && sample.original_install_state == State::NoMarker {
            sample.build_identity = format!("libra@0.0.1#sha256:{}", sample.sha256);
        }
    }
    let problems = sqr317_validate_build_identities(&wrong_build)
        .expect_err("a current-candidate sample that is not the approved build must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("current-candidate sample")),
        "the problem list must name the build mismatch: {problems:?}"
    );

    // A build identity that does not bind the executable digest must be
    // rejected.
    let mut unbound = complete.clone();
    unbound[0].build_identity = format!("libra@{SQR317_PACKAGE_VERSION}#sha256:{}", "c".repeat(64));
    let problems = sqr317_validate_build_identities(&unbound)
        .expect_err("an identity that does not bind the executable digest must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("digest")),
        "the problem list must name the unbound digest: {problems:?}"
    );

    // A malformed identity must be rejected.
    for malformed in [
        "libra@0.23.1",
        "notlibra@1.2.3#sha256:aaaa",
        "libra@1.2#sha256:aaaa",
        "libra@1.2.3#sha256:zzzz",
        "libra@1.2.3#sha256:",
    ] {
        let mut broken = complete.clone();
        broken[0].build_identity = malformed.to_string();
        assert!(
            sqr317_validate_build_identities(&broken).is_err(),
            "build_identity {malformed:?} must be rejected"
        );
    }
}

#[test]
fn sqr317_inconsistent_support_metadata_is_rejected() {
    // The approved vocabulary must be applicable per platform class.
    assert!(
        sqr317_validate_support_channels(
            "linux-amd64",
            &[
                "trusted_support".to_string(),
                "signed_release_matrix".to_string()
            ]
        )
        .is_ok()
    );
    assert!(
        sqr317_validate_support_channels(
            "linux-armv7",
            &[
                "trusted_support".to_string(),
                "approved_source_build_provenance".to_string()
            ]
        )
        .is_ok()
    );

    // An off-matrix platform must not claim a signed release exists for it.
    assert!(
        sqr317_validate_support_channels(
            "linux-armv7",
            &[
                "trusted_support".to_string(),
                "signed_release_matrix".to_string()
            ]
        )
        .is_err(),
        "an off-matrix control must not declare the signed release matrix"
    );
    // An unknown channel must be rejected.
    assert!(
        sqr317_validate_support_channels("linux-amd64", &["whatever".to_string()]).is_err(),
        "an unknown support channel must be rejected"
    );
    // The required trusted-support path must always be present.
    assert!(
        sqr317_validate_support_channels("linux-amd64", &["signed_release_matrix".to_string()])
            .is_err(),
        "the required trusted-support channel must not be omitted"
    );
    // Duplicates must be rejected.
    assert!(
        sqr317_validate_support_channels(
            "linux-amd64",
            &["trusted_support".to_string(), "trusted_support".to_string()]
        )
        .is_err(),
        "a duplicated support channel must be rejected"
    );

    // The inventory validator surfaces the same problem.
    let mut samples: Vec<Sqr317Sample> =
        libra::internal::upgrade::platform::Platform::RELEASE_MATRIX
            .iter()
            .flat_map(|platform| {
                SQR317_REQUIRED_MATRIX_STATES
                    .iter()
                    .map(move |state| sqr317_sample(platform.as_str(), *state))
            })
            .collect();
    samples[0].support_channels = vec!["whatever".to_string()];
    let problems = sqr317_validate_support_metadata(&samples)
        .expect_err("inconsistent support metadata must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("whatever")),
        "the problem list must name the inconsistent channel: {problems:?}"
    );
}

#[test]
fn sqr317_sample_runnability_matches_the_native_host() {
    use libra::internal::upgrade::platform::Platform;

    let linux_amd64 = Sqr317Host {
        os: "linux",
        arch: "x86_64",
        platform: Some(Platform::LinuxAmd64),
    };
    let darwin_arm64 = Sqr317Host {
        os: "macos",
        arch: "aarch64",
        platform: Some(Platform::DarwinArm64),
    };
    let off_matrix_armv7 = Sqr317Host {
        os: "linux",
        arch: "armv7",
        platform: None,
    };
    let off_matrix_riscv = Sqr317Host {
        os: "linux",
        arch: "riscv64",
        platform: None,
    };

    let matrix = sqr317_sample("linux-amd64", Sqr317InstallState::NoMarker);
    assert!(sqr317_sample_runs_on_host(&matrix, linux_amd64));
    assert!(!sqr317_sample_runs_on_host(&matrix, darwin_arm64));
    assert!(!sqr317_sample_runs_on_host(&matrix, off_matrix_armv7));

    // P1-06: an off-matrix control is runnable ONLY on the exact off-matrix
    // OS/architecture it declares, not on every unknown host.
    let control = sqr317_sample(
        "linux-armv7",
        Sqr317InstallState::UnsupportedPlatformControl,
    );
    assert!(sqr317_sample_runs_on_host(&control, off_matrix_armv7));
    assert!(
        !sqr317_sample_runs_on_host(&control, off_matrix_riscv),
        "a different off-matrix host must not be treated as runnable"
    );
    assert!(!sqr317_sample_runs_on_host(&control, linux_amd64));
}

/// Whether a sample is runnable on `host` (P1-06: off-matrix samples are bound
/// to their exact declared OS/architecture).
fn sqr317_sample_runs_on_host(sample: &Sqr317Sample, host: Sqr317Host) -> bool {
    match libra::internal::upgrade::platform::Platform::parse(&sample.platform) {
        Some(platform) => {
            let (os, arch) = sqr317_canonical_host(platform);
            host.platform == Some(platform) && sample.host_os == os && sample.host_arch == arch
        }
        None => {
            host.platform.is_none() && sample.host_os == host.os && sample.host_arch == host.arch
        }
    }
}

/// R2-P1-04: validate the evidence destination BEFORE execution, WITHOUT any
/// filesystem side effect.
///
/// The destination must be absolute, must not contain a `..` component, and
/// its deepest existing ancestor is canonicalized and joined with the remaining
/// lexical components so the INTENDED path can be checked against every
/// protected installation root **before** anything is created. A rejected
/// destination therefore leaves the protected installation byte-identical.
fn sqr317_validate_evidence_root(raw: &str, protected: &[PathBuf]) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!(
            "SQR317_EVIDENCE_DIR {raw:?} must be an absolute path"
        ));
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(format!(
                    "SQR317_EVIDENCE_DIR {raw:?} must not contain a `..` component"
                ));
            }
            Component::Normal(_)
            | Component::RootDir
            | Component::Prefix(_)
            | Component::CurDir => {}
        }
    }

    // Resolve the deepest ancestor that already exists (a broken symlink counts
    // as existing and therefore fails closed on canonicalization).
    let mut existing = path.as_path();
    let mut remainder: Vec<PathBuf> = Vec::new();
    loop {
        if fs::symlink_metadata(existing).is_ok() {
            break;
        }
        let Some(name) = existing.file_name() else {
            return Err(format!(
                "cannot resolve an existing ancestor of the evidence directory {raw:?}"
            ));
        };
        remainder.push(PathBuf::from(name));
        let Some(parent) = existing.parent() else {
            return Err(format!(
                "cannot resolve an existing ancestor of the evidence directory {raw:?}"
            ));
        };
        existing = parent;
    }

    let canonical_ancestor = existing.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize the existing evidence ancestor {}: {error}",
            existing.display()
        )
    })?;
    if !canonical_ancestor.is_dir() {
        return Err(format!(
            "the existing evidence ancestor {} is not a directory",
            canonical_ancestor.display()
        ));
    }

    let mut intended = canonical_ancestor.clone();
    for component in remainder.iter().rev() {
        intended.push(component);
    }

    // Overlap rejection happens BEFORE any directory is created.
    let canonical_roots = protected
        .iter()
        .map(|root| {
            root.canonicalize().map_err(|error| {
                format!(
                    "cannot canonicalize the protected installation {}: {error}",
                    root.display()
                )
            })
        })
        .collect::<Result<Vec<PathBuf>, String>>()?;

    for canonical_root in &canonical_roots {
        if intended == *canonical_root
            || intended.starts_with(canonical_root)
            || canonical_root.starts_with(&intended)
        {
            return Err(format!(
                "the evidence directory {} overlaps the protected installation {}",
                intended.display(),
                canonical_root.display()
            ));
        }
    }

    // Only a fully validated destination is ever created.
    fs::create_dir_all(&intended).map_err(|error| {
        format!(
            "cannot create the evidence directory {}: {error}",
            intended.display()
        )
    })?;
    let canonical = intended.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize the evidence directory {}: {error}",
            intended.display()
        )
    })?;

    // Defence in depth: re-check the resolved destination after creation.
    for canonical_root in &canonical_roots {
        if canonical == *canonical_root
            || canonical.starts_with(canonical_root)
            || canonical_root.starts_with(&canonical)
        {
            return Err(format!(
                "the evidence directory {} overlaps the protected installation {}",
                canonical.display(),
                canonical_root.display()
            ));
        }
    }
    Ok(canonical)
}

/// R2-P1-04: publish a receipt through a FRESH, EXCLUSIVE destination.
///
/// `create_new(true)` maps to `O_CREAT | O_EXCL`, which refuses an existing
/// path — including an existing symlink — and `O_NOFOLLOW` is added on Unix as
/// a second barrier, so a pre-existing alias can never redirect the write
/// outside the validated evidence root.
fn sqr317_write_receipt_exclusive(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|error| {
        format!(
            "cannot create the fresh evidence receipt {}: {error}",
            path.display()
        )
    })?;
    file.write_all(bytes).map_err(|error| {
        format!(
            "cannot write the evidence receipt {}: {error}",
            path.display()
        )
    })?;
    file.sync_all().map_err(|error| {
        format!(
            "cannot flush the evidence receipt {}: {error}",
            path.display()
        )
    })?;
    Ok(())
}

/// R2-P1-04: a platform identifier must be a safe, single filename component.
fn sqr317_validate_platform_filename_component(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("a platform identifier must not be empty".to_string());
    }
    if raw.len() > 64 {
        return Err(format!(
            "platform identifier {raw:?} is longer than 64 bytes"
        ));
    }
    if raw == "." || raw == ".." || raw.starts_with('.') {
        return Err(format!(
            "platform identifier {raw:?} must not be a dot entry or start with a dot"
        ));
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "platform identifier {raw:?} must only contain ASCII letters, digits, '-', '_' or '.'"
        ));
    }
    let mut components = Path::new(raw).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(format!(
            "platform identifier {raw:?} must be a single normal path component"
        )),
    }
}

/// Derive a receipt path that provably stays inside the evidence root.
fn sqr317_receipt_path(evidence_root: &Path, platform: &str) -> Result<PathBuf, String> {
    sqr317_validate_platform_filename_component(platform)?;
    let path = evidence_root.join(format!("{platform}.json"));
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    if parent != evidence_root {
        return Err(format!(
            "the receipt path {} escapes the evidence root {}",
            path.display(),
            evidence_root.display()
        ));
    }
    Ok(path)
}

/// One native-host evidence receipt (R2-P1-01: strictly typed).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sqr317EvidenceReceipt {
    schema_version: u64,
    run_id: String,
    candidate_identity: String,
    platform: String,
    states: Vec<String>,
    measured: usize,
    blocked: Vec<String>,
    invocations: Vec<Sqr317InvocationOutcome>,
}

fn sqr317_strict_string(value: &Value, field: &str, context: &str) -> Result<String, String> {
    let raw = value
        .get(field)
        .ok_or_else(|| format!("{context}: field {field:?} is missing"))?;
    let text = raw
        .as_str()
        .ok_or_else(|| format!("{context}: field {field:?} must be a string, got {raw}"))?;
    if text.trim().is_empty() {
        return Err(format!("{context}: field {field:?} must not be empty"));
    }
    Ok(text.to_string())
}

fn sqr317_strict_string_array(
    value: &Value,
    field: &str,
    context: &str,
) -> Result<Vec<String>, String> {
    let raw = value
        .get(field)
        .ok_or_else(|| format!("{context}: field {field:?} is missing"))?;
    let array = raw
        .as_array()
        .ok_or_else(|| format!("{context}: field {field:?} must be an array, got {raw}"))?;
    let mut out = Vec::with_capacity(array.len());
    for (index, entry) in array.iter().enumerate() {
        let text = entry
            .as_str()
            .ok_or_else(|| format!("{context}: {field}[{index}] must be a string, got {entry}"))?;
        if text.trim().is_empty() {
            return Err(format!("{context}: {field}[{index}] must not be empty"));
        }
        out.push(text.to_string());
    }
    Ok(out)
}

fn sqr317_strict_u64(value: &Value, field: &str, context: &str) -> Result<u64, String> {
    value
        .get(field)
        .ok_or_else(|| format!("{context}: field {field:?} is missing"))?
        .as_u64()
        .ok_or_else(|| format!("{context}: field {field:?} must be a non-negative integer"))
}

fn sqr317_parse_invocation_outcome(
    context: &str,
    value: &Value,
) -> Result<Sqr317InvocationOutcome, String> {
    // R3-P1-01: every observation must name the sample and the installation
    // state it measured.
    let sample_id = sqr317_strict_string(value, "sample_id", context)?;
    let install_state = sqr317_strict_string(value, "install_state", context)?;
    if Sqr317InstallState::parse(&install_state).is_err() {
        return Err(format!(
            "{context}: unknown install_state {install_state:?}"
        ));
    }
    let label = sqr317_strict_string(value, "label", context)?;
    let execution = sqr317_strict_string(value, "execution", context)?;
    if !matches!(
        execution.as_str(),
        "child" | "production_eligibility_control"
    ) {
        return Err(format!("{context}: unknown execution {execution:?}"));
    }
    let termination = sqr317_strict_string(value, "termination", context)?;
    if !matches!(
        termination.as_str(),
        "exited"
            | "signalled"
            | "timed_out"
            | "cleanup_failed"
            | "deadline_exceeded"
            | "spawn_failed"
            | "eligibility_control"
    ) {
        return Err(format!("{context}: unknown termination {termination:?}"));
    }
    let exit_code = match value.get("exit_code") {
        None | Some(Value::Null) => None,
        Some(raw) => {
            // R3-P1-01 (round 5): the narrowing conversion is CHECKED. An
            // unchecked `as i32` silently wrapped `4294967296` to `0` and
            // `4294967424` to `128` — exactly the approved exit statuses — so
            // an otherwise complete but malformed receipt could satisfy the
            // expected-exit comparison below.
            let parsed = raw
                .as_i64()
                .ok_or_else(|| format!("{context}: exit_code must be an integer or null"))?;
            Some(i32::try_from(parsed).map_err(|_| {
                format!(
                    "{context}: exit_code {parsed} is outside the representable i32 exit-status \
                     range ({}..={})",
                    i32::MIN,
                    i32::MAX
                )
            })?)
        }
    };
    let connections = sqr317_strict_u64(value, "connections", context)?;
    let changed_path_count = sqr317_strict_u64(value, "changed_path_count", context)?;
    let capture_replacements = sqr317_strict_u64(value, "capture_replacements", context)?;
    let eligibility = match value.get("eligibility") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            raw.as_str()
                .ok_or_else(|| format!("{context}: eligibility must be a string or null"))?
                .to_string(),
        ),
    };
    Ok(Sqr317InvocationOutcome {
        sample_id,
        install_state,
        label,
        execution,
        termination,
        exit_code,
        connections,
        changed_path_count,
        capture_replacements,
        eligibility,
    })
}

/// Strictly parse one platform evidence receipt.
fn sqr317_parse_evidence(context: &str, value: &Value) -> Result<Sqr317EvidenceReceipt, String> {
    let schema_version = sqr317_strict_u64(value, "schema_version", context)?;
    if schema_version != SQR317_EVIDENCE_SCHEMA_VERSION {
        return Err(format!(
            "{context}: unsupported evidence schema_version {schema_version} (expected \
             {SQR317_EVIDENCE_SCHEMA_VERSION})"
        ));
    }
    let run_id = sqr317_strict_string(value, "run_id", context)?;
    let candidate_identity = sqr317_strict_string(value, "candidate_identity", context)?;
    let platform = sqr317_strict_string(value, "platform", context)?;
    let states = sqr317_strict_string_array(value, "states", context)?;
    let measured = sqr317_strict_u64(value, "measured", context)? as usize;
    let blocked = sqr317_strict_string_array(value, "blocked", context)?;
    let raw_invocations = value
        .get("invocations")
        .ok_or_else(|| format!("{context}: field \"invocations\" is missing"))?
        .as_array()
        .ok_or_else(|| format!("{context}: field \"invocations\" must be an array"))?;
    let mut invocations = Vec::with_capacity(raw_invocations.len());
    for (index, raw) in raw_invocations.iter().enumerate() {
        invocations.push(sqr317_parse_invocation_outcome(
            &format!("{context}: invocations[{index}]"),
            raw,
        )?);
    }
    Ok(Sqr317EvidenceReceipt {
        schema_version,
        run_id,
        candidate_identity,
        platform,
        states,
        measured,
        blocked,
        invocations,
    })
}

/// The approved single-run / single-candidate expectation the aggregate binds
/// to, together with the approved sample inventory (R2-P1-01).
struct Sqr317AggregateExpectation<'a> {
    run_id: &'a str,
    candidate_identity: &'a str,
    approved: &'a [Sqr317Sample],
}

fn sqr317_approved_states_for(platform: &str, approved: &[Sqr317Sample]) -> BTreeSet<String> {
    approved
        .iter()
        .filter(|sample| sample.platform == platform)
        .map(|sample| sample.original_install_state.as_str().to_string())
        .collect()
}

/// The EXACT invocation plan the release aggregation requires for a declared
/// installation state (R3-P1-01).
///
/// The plan is derived from the same dispatch policy the native harness uses,
/// with the production-equivalent eligibility each state resolves to: an
/// `official_marker` sample is classified OFFICIAL (so it never receives an
/// affirmative install), and every other state is refusal-eligible. The host
/// only selects the text surface, which the receipt evidence does not carry, so
/// a fixed matrix host is used here.
fn sqr317_expected_invocation_plan(state: Sqr317InstallState) -> Vec<Sqr317Expectation> {
    let eligibility = if state == Sqr317InstallState::OfficialMarker {
        Sqr317RefusalEligibility::Official
    } else {
        Sqr317RefusalEligibility::RefusalEligible
    };
    let host = Sqr317Host {
        os: "linux",
        arch: "x86_64",
        platform: Some(libra::internal::upgrade::platform::Platform::LinuxAmd64),
    };
    sqr317_invocation_plan(state, Sqr317DispatchContext { eligibility, host })
}

/// Validate a receipt's COMPLETE per-sample invocation evidence (R3-P1-01).
///
/// Every measured sample must carry exactly its expected invocation plan — no
/// missing, duplicate or unexpected observations — and every observation must
/// show the expected execution kind, a normal `exited` termination with the
/// expected exit status, zero upgrade network requests, zero unauthorized
/// changed paths and the required positive eligibility observation.
fn sqr317_validate_receipt_invocations(
    receipt: &Sqr317EvidenceReceipt,
    expected: &Sqr317AggregateExpectation<'_>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let platform = receipt.platform.as_str();
    let approved: Vec<&Sqr317Sample> = expected
        .approved
        .iter()
        .filter(|sample| sample.platform == platform)
        .collect();

    let mut by_sample: BTreeMap<&str, Vec<&Sqr317InvocationOutcome>> = BTreeMap::new();
    for invocation in &receipt.invocations {
        if !approved
            .iter()
            .any(|sample| sample.id == invocation.sample_id)
        {
            problems.push(format!(
                "platform {platform} records invocation evidence for sample {:?}, which is not \
                 part of the approved inventory for that platform",
                invocation.sample_id
            ));
            continue;
        }
        by_sample
            .entry(invocation.sample_id.as_str())
            .or_default()
            .push(invocation);
    }

    let mut expected_total = 0usize;
    for sample in &approved {
        let plan = sqr317_expected_invocation_plan(sample.original_install_state);
        expected_total += plan.len();
        let observed: &[&Sqr317InvocationOutcome] = by_sample
            .get(sample.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut label_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for invocation in observed {
            *label_counts.entry(invocation.label.as_str()).or_insert(0) += 1;
        }
        for (label, count) in &label_counts {
            if *count > 1 {
                problems.push(format!(
                    "platform {platform} sample {} records the invocation {label:?} {count} times",
                    sample.id
                ));
            }
        }
        let expected_labels: BTreeSet<&str> =
            plan.iter().map(|entry| entry.invocation.label()).collect();
        for label in label_counts.keys() {
            if !expected_labels.contains(label) {
                problems.push(format!(
                    "platform {platform} sample {} records the unexpected invocation {label:?}",
                    sample.id
                ));
            }
        }

        for expectation in &plan {
            let label = expectation.invocation.label();
            let Some(invocation) = observed.iter().find(|entry| entry.label == label) else {
                problems.push(format!(
                    "platform {platform} sample {} is missing the required invocation {label:?}",
                    sample.id
                ));
                continue;
            };
            if invocation.install_state != sample.original_install_state.as_str() {
                problems.push(format!(
                    "platform {platform} sample {} records invocation {label:?} under install \
                     state {:?}, not the approved state {}",
                    sample.id,
                    invocation.install_state,
                    sample.original_install_state.as_str()
                ));
            }
            let expected_execution = match expectation.execution {
                Sqr317Execution::Child => "child",
                Sqr317Execution::ProductionEligibilityControl => "production_eligibility_control",
            };
            if invocation.execution != expected_execution {
                problems.push(format!(
                    "platform {platform} sample {} invocation {label:?} executed as {:?}, not the \
                     approved {expected_execution:?}",
                    sample.id, invocation.execution
                ));
            }
            if invocation.termination != "exited" {
                problems.push(format!(
                    "platform {platform} sample {} invocation {label:?} terminated as {:?}; only a \
                     normal `exited` termination counts as measured evidence",
                    sample.id, invocation.termination
                ));
            }
            // R3-P1-01 (round 5): `exit_code` is already range-checked by
            // `sqr317_parse_invocation_outcome`, so this comparison can never
            // be satisfied by an integer that merely narrows into an approved
            // exit status.
            if invocation.exit_code != expectation.expected_exit {
                problems.push(format!(
                    "platform {platform} sample {} invocation {label:?} exited {:?}, not the \
                     approved {:?}",
                    sample.id, invocation.exit_code, expectation.expected_exit
                ));
            }
            if expectation.network_free && invocation.connections != 0 {
                problems.push(format!(
                    "platform {platform} sample {} invocation {label:?} issued {} upgrade network \
                     request(s); zero are approved",
                    sample.id, invocation.connections
                ));
            }
            match expectation.write_policy {
                Sqr317WritePolicy::NoWrites => {
                    if invocation.changed_path_count != 0 {
                        problems.push(format!(
                            "platform {platform} sample {} invocation {label:?} changed {} path(s) \
                             under the no-writes policy",
                            sample.id, invocation.changed_path_count
                        ));
                    }
                }
                Sqr317WritePolicy::AuthorizedVerifiedPipelineOnly => problems.push(format!(
                    "platform {platform} sample {} invocation {label:?} uses the verified-pipeline \
                     write allowlist, which receipt evidence cannot substantiate",
                    sample.id
                )),
            }
            match expectation.expected_eligibility {
                Some(state) => {
                    let expected_text = format!("{state:?}");
                    if invocation.eligibility.as_deref() != Some(expected_text.as_str()) {
                        problems.push(format!(
                            "platform {platform} sample {} invocation {label:?} must observe the \
                             positive eligibility {expected_text:?}, got {:?}",
                            sample.id, invocation.eligibility
                        ));
                    }
                }
                None => {
                    if invocation.eligibility.is_some() {
                        problems.push(format!(
                            "platform {platform} sample {} invocation {label:?} records an \
                             eligibility observation {:?} that its plan does not produce",
                            sample.id, invocation.eligibility
                        ));
                    }
                }
            }
        }
    }

    if receipt.invocations.len() != expected_total {
        problems.push(format!(
            "platform {platform} recorded {} invocation observation(s) but the approved invocation \
             plans require {expected_total}",
            receipt.invocations.len()
        ));
    }

    problems
}

/// Release-wide aggregation (R2-P1-01).
fn sqr317_aggregate_release_matrix(
    receipts: &[Sqr317EvidenceReceipt],
    expected: &Sqr317AggregateExpectation<'_>,
) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for receipt in receipts {
        if receipt.schema_version != SQR317_EVIDENCE_SCHEMA_VERSION {
            problems.push(format!(
                "platform {} declares the unsupported evidence schema_version {}",
                receipt.platform, receipt.schema_version
            ));
        }
        if receipt.run_id != expected.run_id {
            problems.push(format!(
                "platform {} belongs to run {:?}, not the approved run {:?}",
                receipt.platform, receipt.run_id, expected.run_id
            ));
        }
        if receipt.candidate_identity != expected.candidate_identity {
            problems.push(format!(
                "platform {} measured candidate {:?}, not the approved candidate {:?}",
                receipt.platform, receipt.candidate_identity, expected.candidate_identity
            ));
        }
        if !seen.insert(receipt.platform.clone()) {
            problems.push(format!(
                "duplicate native-host evidence for platform {}",
                receipt.platform
            ));
        }
        if receipt.invocations.is_empty() {
            problems.push(format!(
                "platform {} recorded no per-invocation outcomes",
                receipt.platform
            ));
        }
        for blocked in &receipt.blocked {
            problems.push(format!(
                "platform {} is blocked: {blocked}",
                receipt.platform
            ));
        }

        let approved_states = sqr317_approved_states_for(&receipt.platform, expected.approved);
        if approved_states.is_empty() {
            problems.push(format!(
                "platform {} is not part of the approved sample inventory",
                receipt.platform
            ));
            continue;
        }

        let mut declared: BTreeSet<String> = BTreeSet::new();
        for state in &receipt.states {
            if !declared.insert(state.clone()) {
                problems.push(format!(
                    "platform {} declares the state {state} more than once",
                    receipt.platform
                ));
            }
            if Sqr317InstallState::parse(state).is_err() {
                problems.push(format!(
                    "platform {} declares the unknown state {state}",
                    receipt.platform
                ));
            } else if !approved_states.contains(state) {
                problems.push(format!(
                    "platform {} declares the unexpected state {state}",
                    receipt.platform
                ));
            }
        }
        for required in &approved_states {
            if !declared.contains(required) {
                problems.push(format!(
                    "platform {} evidence is missing the required state {required}",
                    receipt.platform
                ));
            }
        }
        if receipt.measured != approved_states.len() {
            problems.push(format!(
                "platform {} measured {} sample(s) but the approved inventory requires {}",
                receipt.platform,
                receipt.measured,
                approved_states.len()
            ));
        }
        // R3-P1-01: complete and successful per-sample invocation evidence.
        problems.extend(sqr317_validate_receipt_invocations(receipt, expected));
    }

    for platform in libra::internal::upgrade::platform::Platform::RELEASE_MATRIX {
        if !seen.contains(platform.as_str()) {
            problems.push(format!(
                "no native-host evidence for release-matrix platform {}",
                platform.as_str()
            ));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// A genuine COMPLETE evidence receipt: every approved state of `platform`
/// contributes its full expected invocation plan (R3-P1-01).
fn sqr317_full_receipt(
    platform: &str,
    approved: &[Sqr317Sample],
    run_id: &str,
    candidate_identity: &str,
) -> Sqr317EvidenceReceipt {
    let states: Vec<String> = sqr317_approved_states_for(platform, approved)
        .into_iter()
        .collect();

    let mut ordered: Vec<&Sqr317Sample> = approved
        .iter()
        .filter(|sample| sample.platform == platform)
        .collect();
    ordered.sort_by_key(|sample| sample.original_install_state.as_str());

    let mut invocations = Vec::new();
    for sample in ordered {
        for expectation in sqr317_expected_invocation_plan(sample.original_install_state) {
            invocations.push(Sqr317InvocationOutcome {
                sample_id: sample.id.clone(),
                install_state: sample.original_install_state.as_str().to_string(),
                label: expectation.invocation.label().to_string(),
                execution: match expectation.execution {
                    Sqr317Execution::Child => "child",
                    Sqr317Execution::ProductionEligibilityControl => {
                        "production_eligibility_control"
                    }
                }
                .to_string(),
                termination: "exited".to_string(),
                exit_code: expectation.expected_exit,
                connections: 0,
                changed_path_count: 0,
                capture_replacements: 0,
                eligibility: expectation
                    .expected_eligibility
                    .map(|state| format!("{state:?}")),
            });
        }
    }

    Sqr317EvidenceReceipt {
        schema_version: SQR317_EVIDENCE_SCHEMA_VERSION,
        run_id: run_id.to_string(),
        candidate_identity: candidate_identity.to_string(),
        platform: platform.to_string(),
        measured: states.len(),
        states,
        blocked: Vec::new(),
        invocations,
    }
}

fn sqr317_approved_inventory() -> Vec<Sqr317Sample> {
    use libra::internal::upgrade::platform::Platform;
    let mut samples = Vec::new();
    for platform in Platform::RELEASE_MATRIX {
        for state in SQR317_REQUIRED_MATRIX_STATES {
            samples.push(sqr317_sample(platform.as_str(), state));
        }
    }
    samples.push(sqr317_sample(
        "linux-armv7",
        Sqr317InstallState::UnsupportedPlatformControl,
    ));
    samples
}

/// The INDEPENDENTLY APPROVED release input consumed by the release-wide
/// aggregation entry point (R2-P1-01).
///
/// It is loaded from `SQR317_INSTALLS` and its detached signatures are verified
/// against the shipped trust root, so the aggregation expectation is never
/// derived from the receipts it evaluates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sqr317ApprovedRelease {
    run_id: String,
    candidate_identity: String,
    samples: Vec<Sqr317Sample>,
}

/// Load and fully validate the independently approved release manifest.
///
/// Every declared sample must parse strictly, carry the approved scope, belong
/// to a unique + complete required-state inventory, be bound to the root
/// candidate identity and carry a detached signature that verifies over the
/// run + candidate + sample binding.
fn sqr317_load_approved_release(
    manifest_path: &Path,
    trust: &[Sqr317TrustKey],
) -> Result<Sqr317ApprovedRelease, String> {
    let bytes = fs::read(manifest_path).map_err(|error| {
        format!(
            "cannot read the approved release manifest {}: {error}",
            manifest_path.display()
        )
    })?;
    let manifest: Value = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "the approved release manifest {} is not JSON: {error}",
            manifest_path.display()
        )
    })?;

    let schema_version = manifest
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            "the approved release manifest must declare an integer schema_version".to_string()
        })?;
    if schema_version != SQR317_MANIFEST_SCHEMA_VERSION {
        return Err(format!(
            "the approved release manifest declares schema_version {schema_version} (expected \
             {SQR317_MANIFEST_SCHEMA_VERSION})"
        ));
    }

    let run_id = sqr317_strict_string(&manifest, "run_id", "approved manifest")?;
    let candidate_identity =
        sqr317_strict_string(&manifest, "candidate_identity", "approved manifest")?;

    let raw_samples = manifest
        .get("samples")
        .and_then(Value::as_array)
        .ok_or_else(|| "the approved release manifest must declare a samples array".to_string())?;
    if raw_samples.is_empty() {
        return Err("the approved release manifest must declare at least one sample".to_string());
    }
    let samples = raw_samples
        .iter()
        .map(sqr317_parse_sample)
        .collect::<Result<Vec<Sqr317Sample>, String>>()?;

    for sample in &samples {
        if sample.approved_scope != SQR317_APPROVED_SCOPE {
            return Err(format!(
                "sample {} is not approved for this rehearsal (scope {:?})",
                sample.id, sample.approved_scope
            ));
        }
    }

    sqr317_validate_sample_inventory(&samples)
        .map_err(|problems| format!("the approved sample inventory is incomplete: {problems:?}"))?;
    sqr317_validate_candidate_binding(&candidate_identity, &samples).map_err(|problems| {
        format!("the root candidate_identity is not bound to the approved samples: {problems:?}")
    })?;

    for sample in &samples {
        sqr317_verify_sample_signature(&run_id, &candidate_identity, sample, trust)?;
    }

    Ok(Sqr317ApprovedRelease {
        run_id,
        candidate_identity,
        samples,
    })
}

/// Release-wide aggregation bound to an INDEPENDENTLY APPROVED release input
/// (R2-P1-01).
///
/// The expected run id, candidate identity and sample inventory all come from
/// the signed manifest — never from the receipts being evaluated.
fn sqr317_aggregate_approved_release(
    evidence_dir: &Path,
    approved: &Sqr317ApprovedRelease,
) -> Result<(), Vec<String>> {
    let entries = fs::read_dir(evidence_dir).map_err(|error| {
        vec![format!(
            "cannot read the evidence directory {}: {error}",
            evidence_dir.display()
        )]
    })?;

    let mut receipts = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            vec![format!(
                "cannot read an evidence entry in {}: {error}",
                evidence_dir.display()
            )]
        })?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let bytes = fs::read(&path)
            .map_err(|error| vec![format!("cannot read {}: {error}", path.display())])?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| vec![format!("{} is not JSON: {error}", path.display())])?;
        let context = path.display().to_string();
        receipts.push(sqr317_parse_evidence(&context, &value).map_err(|error| vec![error])?);
    }

    let expectation = Sqr317AggregateExpectation {
        run_id: &approved.run_id,
        candidate_identity: &approved.candidate_identity,
        approved: &approved.samples,
    };
    sqr317_aggregate_release_matrix(&receipts, &expectation)
}

/// Serialize an approved release manifest (deterministic guards only).
fn sqr317_write_manifest(
    path: &Path,
    run_id: &str,
    candidate_identity: &str,
    samples: &[Sqr317Sample],
) {
    let value = serde_json::json!({
        "schema_version": SQR317_MANIFEST_SCHEMA_VERSION,
        "run_id": run_id,
        "candidate_identity": candidate_identity,
        "samples": samples
            .iter()
            .map(|sample| serde_json::json!({
                "id": sample.id,
                "platform": sample.platform,
                "install_dir": sample.install_dir.display().to_string(),
                "target_binary": sample.target_binary,
                "sha256": sample.sha256,
                "size": sample.size,
                "original_install_state": sample.original_install_state.as_str(),
                "approved_scope": sample.approved_scope,
                "build_identity": sample.build_identity,
                "host_os": sample.host_os,
                "host_arch": sample.host_arch,
                "support_channels": sample.support_channels,
                "signature": {
                    "key_id": sample.signature_key_id,
                    "ed25519_hex": sample.signature_ed25519_hex,
                },
            }))
            .collect::<Vec<_>>(),
    });
    fs::write(
        path,
        serde_json::to_vec_pretty(&value).expect("serialize manifest"),
    )
    .expect("write the approved manifest");
}

/// Serialize one evidence receipt (deterministic guards only).
fn sqr317_write_receipt(path: &Path, receipt: &Sqr317EvidenceReceipt) {
    let value = serde_json::json!({
        "schema_version": receipt.schema_version,
        "run_id": receipt.run_id,
        "candidate_identity": receipt.candidate_identity,
        "platform": receipt.platform,
        "states": receipt.states,
        "measured": receipt.measured,
        "blocked": receipt.blocked,
        "invocations": receipt
            .invocations
            .iter()
            .map(|entry| serde_json::json!({
                "sample_id": entry.sample_id,
                "install_state": entry.install_state,
                "label": entry.label,
                "execution": entry.execution,
                "termination": entry.termination,
                "exit_code": entry.exit_code,
                "connections": entry.connections,
                "changed_path_count": entry.changed_path_count,
                "capture_replacements": entry.capture_replacements,
                "eligibility": entry.eligibility,
            }))
            .collect::<Vec<_>>(),
    });
    fs::write(
        path,
        serde_json::to_vec_pretty(&value).expect("serialize receipt"),
    )
    .expect("write the evidence receipt");
}

/// R2-P1-01: the release-wide aggregation ENTRY POINT binds to an
/// independently approved, signed release input — never to the receipts it
/// evaluates, and never to a synthetic inventory.
#[test]
fn sqr317_aggregation_entry_point_binds_to_the_approved_release_input() {
    use libra::internal::upgrade::platform::Platform;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    const RUN_ID: &str = "run-2026-12-30-01";
    const KEY_ID: &str = "sqr317-deterministic-test-key";

    let seed = [0x24u8; 32];
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).expect("deterministic Ed25519 key pair");
    let mut public = [0u8; 32];
    public.copy_from_slice(pair.public_key().as_ref());
    let trust = [Sqr317TrustKey {
        key_id: KEY_ID,
        ed25519_pubkey: public,
    }];

    // An approved inventory whose off-matrix control is NOT the hardcoded
    // `linux-armv7` used by the synthetic builder.
    let mut samples = sqr317_approved_inventory();
    samples.retain(|sample| sample.platform != "linux-armv7");
    let mut riscv = sqr317_sample(
        "linux-riscv64",
        Sqr317InstallState::UnsupportedPlatformControl,
    );
    riscv.host_os = "linux".to_string();
    riscv.host_arch = "riscv64".to_string();
    samples.push(riscv);

    let candidate = sqr317_test_candidate_identity();
    for sample in samples.iter_mut() {
        sample.signature_key_id = KEY_ID.to_string();
        let message = sqr317_sample_signing_bytes(RUN_ID, &candidate, sample);
        sample.signature_ed25519_hex = hex::encode(pair.sign(&message).as_ref());
    }

    let scratch = tempdir().expect("tempdir");
    let manifest_path = scratch.path().join("sqr317-installs.json");
    sqr317_write_manifest(&manifest_path, RUN_ID, &candidate, &samples);

    let approved = sqr317_load_approved_release(&manifest_path, &trust)
        .expect("the signed approved release input must load");
    assert_eq!(approved.run_id, RUN_ID);
    assert_eq!(approved.candidate_identity, candidate);
    assert!(
        approved
            .samples
            .iter()
            .any(|sample| sample.platform == "linux-riscv64"),
        "the approved inventory must be the ACTUAL manifest inventory"
    );

    // A manifest whose root candidate identity was modified must not load.
    let tampered_manifest = scratch.path().join("tampered.json");
    sqr317_write_manifest(
        &tampered_manifest,
        RUN_ID,
        &format!("libra@{SQR317_PACKAGE_VERSION}#release:2099-01-01"),
        &samples,
    );
    assert!(
        sqr317_load_approved_release(&tampered_manifest, &trust).is_err(),
        "a modified root candidate_identity must invalidate the approved release input"
    );

    let write_evidence = |receipts: &[Sqr317EvidenceReceipt]| {
        let dir = scratch.path().join(format!("evidence-{}", receipts.len()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create evidence dir");
        for receipt in receipts {
            sqr317_write_receipt(&dir.join(format!("{}.json", receipt.platform)), receipt);
        }
        dir
    };

    let platforms: Vec<&str> = Platform::RELEASE_MATRIX
        .iter()
        .map(|platform| platform.as_str())
        .chain(std::iter::once("linux-riscv64"))
        .collect();
    let complete: Vec<Sqr317EvidenceReceipt> = platforms
        .iter()
        .map(|platform| sqr317_full_receipt(platform, &samples, RUN_ID, &candidate))
        .collect();

    let dir = write_evidence(&complete);
    assert!(
        sqr317_aggregate_approved_release(&dir, &approved).is_ok(),
        "complete evidence for the approved release must aggregate cleanly: {:?}",
        sqr317_aggregate_approved_release(&dir, &approved)
    );

    // A complete, internally consistent receipt set from the WRONG run.
    let wrong_run: Vec<Sqr317EvidenceReceipt> = platforms
        .iter()
        .map(|platform| sqr317_full_receipt(platform, &samples, "run-2020-01-01-01", &candidate))
        .collect();
    let dir = write_evidence(&wrong_run);
    let problems = sqr317_aggregate_approved_release(&dir, &approved)
        .expect_err("evidence from the wrong run must be rejected at the entry point");
    assert!(
        problems.iter().any(|problem| problem.contains("run")),
        "the problem list must name the wrong run: {problems:?}"
    );

    // A complete receipt set from the WRONG candidate.
    let wrong_candidate: Vec<Sqr317EvidenceReceipt> = platforms
        .iter()
        .map(|platform| {
            sqr317_full_receipt(
                platform,
                &samples,
                RUN_ID,
                &format!("libra@{SQR317_PACKAGE_VERSION}#release:2020-01-01"),
            )
        })
        .collect();
    let dir = write_evidence(&wrong_candidate);
    let problems = sqr317_aggregate_approved_release(&dir, &approved)
        .expect_err("evidence for the wrong candidate must be rejected at the entry point");
    assert!(
        problems.iter().any(|problem| problem.contains("candidate")),
        "the problem list must name the wrong candidate: {problems:?}"
    );

    // Receipts that disagree with the ACTUAL approved inventory.
    let mut disagreeing = complete.clone();
    disagreeing[0].states.retain(|state| state != "old_binary");
    disagreeing[0].measured = disagreeing[0].states.len();
    disagreeing[0]
        .invocations
        .retain(|entry| entry.install_state != "old_binary");
    let dir = write_evidence(&disagreeing);
    let problems = sqr317_aggregate_approved_release(&dir, &approved)
        .expect_err("receipts disagreeing with the approved inventory must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("old_binary")),
        "the problem list must name the missing approved state: {problems:?}"
    );

    // An approved off-matrix platform other than the hardcoded `linux-armv7`
    // must be accepted, not rejected.
    let without_off_matrix: Vec<Sqr317EvidenceReceipt> = complete
        .iter()
        .filter(|receipt| receipt.platform != "linux-riscv64")
        .cloned()
        .collect();
    let dir = write_evidence(&without_off_matrix);
    assert!(
        sqr317_aggregate_approved_release(&dir, &approved).is_ok(),
        "the matrix platforms alone must still aggregate against the approved inventory"
    );

    // And the hardcoded `linux-armv7` control is NOT part of the actual
    // approved inventory, so it must be rejected.
    let mut hardcoded_control = complete.clone();
    hardcoded_control.push(sqr317_full_receipt(
        "linux-armv7",
        &samples,
        RUN_ID,
        &candidate,
    ));
    let dir = write_evidence(&hardcoded_control);
    let problems = sqr317_aggregate_approved_release(&dir, &approved)
        .expect_err("an off-matrix platform outside the approved inventory must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("approved sample inventory")),
        "the problem list must name the unapproved off-matrix platform: {problems:?}"
    );
}

/// R3-P1-01 (round 5): an OTHERWISE COMPLETE serialized receipt set whose exit
/// code lies outside the representable `i32` exit-status range must be rejected
/// by the release aggregation entry point.
///
/// Before the checked conversion the evidence parser narrowed `4294967296` to
/// `0` and `4294967424` to `128` — exactly the approved exit statuses — so a
/// malformed but otherwise complete receipt could satisfy the expected-exit
/// comparison and pass release aggregation.
#[test]
fn sqr317_serialized_exit_codes_outside_the_i32_range_are_rejected() {
    use libra::internal::upgrade::platform::Platform;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    const RUN_ID: &str = "run-2026-12-30-03";
    const KEY_ID: &str = "sqr317-deterministic-exit-range-key";

    let seed = [0x35u8; 32];
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).expect("deterministic Ed25519 key pair");
    let mut public = [0u8; 32];
    public.copy_from_slice(pair.public_key().as_ref());
    let trust = [Sqr317TrustKey {
        key_id: KEY_ID,
        ed25519_pubkey: public,
    }];

    let candidate = sqr317_test_candidate_identity();
    let mut samples = sqr317_approved_inventory();
    for sample in samples.iter_mut() {
        sample.signature_key_id = KEY_ID.to_string();
        let message = sqr317_sample_signing_bytes(RUN_ID, &candidate, sample);
        sample.signature_ed25519_hex = hex::encode(pair.sign(&message).as_ref());
    }

    let scratch = tempdir().expect("tempdir");
    let manifest_path = scratch.path().join("sqr317-installs.json");
    sqr317_write_manifest(&manifest_path, RUN_ID, &candidate, &samples);
    let approved = sqr317_load_approved_release(&manifest_path, &trust)
        .expect("the signed approved release input must load");

    let platforms: Vec<&str> = Platform::RELEASE_MATRIX
        .iter()
        .map(|platform| platform.as_str())
        .collect();
    let complete: Vec<Sqr317EvidenceReceipt> = platforms
        .iter()
        .map(|platform| sqr317_full_receipt(platform, &samples, RUN_ID, &candidate))
        .collect();

    // The control: the untouched serialized receipt set aggregates cleanly, so
    // the only difference below is the single serialized exit code.
    let evidence_dir = scratch.path().join("evidence");
    fs::create_dir_all(&evidence_dir).expect("create the evidence dir");
    for receipt in &complete {
        sqr317_write_receipt(
            &evidence_dir.join(format!("{}.json", receipt.platform)),
            receipt,
        );
    }
    assert!(
        sqr317_aggregate_approved_release(&evidence_dir, &approved).is_ok(),
        "complete serialized evidence must aggregate cleanly: {:?}",
        sqr317_aggregate_approved_release(&evidence_dir, &approved)
    );

    let tampered_path = evidence_dir.join(format!("{}.json", platforms[0]));
    for (overflow, previously_narrowed) in [
        (4294967296i64, 0i64),
        (4294967424i64, 128i64),
        (-4294967296i64, 0i64),
    ] {
        // Restore the pristine serialized receipt, then patch exactly ONE
        // invocation whose approved exit status the unchecked narrowing used
        // to reproduce.
        sqr317_write_receipt(&tampered_path, &complete[0]);
        let mut value: Value =
            serde_json::from_slice(&fs::read(&tampered_path).expect("read the serialized receipt"))
                .expect("the serialized receipt must be JSON");
        let index = value["invocations"]
            .as_array()
            .expect("the receipt must declare an invocations array")
            .iter()
            .position(|entry| entry["exit_code"].as_i64() == Some(previously_narrowed))
            .unwrap_or_else(|| {
                panic!(
                    "the complete receipt must record an invocation approved to exit \
                     {previously_narrowed}"
                )
            });
        value["invocations"][index]["exit_code"] = serde_json::json!(overflow);
        fs::write(
            &tampered_path,
            serde_json::to_vec_pretty(&value).expect("serialize the tampered receipt"),
        )
        .expect("write the tampered receipt");

        let problems = sqr317_aggregate_approved_release(&evidence_dir, &approved).expect_err(
            "an otherwise complete receipt with an out-of-range exit code must be rejected",
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("outside the representable i32 exit-status range")),
            "the problem list must name the out-of-range exit code {overflow}: {problems:?}"
        );
    }

    // Restoring the pristine receipt makes the same evidence aggregate again,
    // so the rejection above is caused by the exit code and nothing else.
    sqr317_write_receipt(&tampered_path, &complete[0]);
    assert!(
        sqr317_aggregate_approved_release(&evidence_dir, &approved).is_ok(),
        "the restored complete evidence must aggregate cleanly again"
    );
}

#[test]
fn sqr317_release_matrix_aggregation_is_exact() {
    use libra::internal::upgrade::platform::Platform;

    const RUN_ID: &str = "run-2026-12-30-01";
    let candidate_owned = sqr317_test_candidate_identity();
    let candidate = candidate_owned.as_str();

    let approved = sqr317_approved_inventory();
    let expectation = Sqr317AggregateExpectation {
        run_id: RUN_ID,
        candidate_identity: candidate,
        approved: &approved,
    };

    let complete: Vec<Sqr317EvidenceReceipt> = Platform::RELEASE_MATRIX
        .iter()
        .map(|platform| sqr317_full_receipt(platform.as_str(), &approved, RUN_ID, candidate))
        .collect();
    assert!(
        sqr317_aggregate_release_matrix(&complete, &expectation).is_ok(),
        "complete four-platform evidence must aggregate cleanly: {:?}",
        sqr317_aggregate_release_matrix(&complete, &expectation)
    );

    // R3-P1-01: a complete matrix platform must record the full 11-invocation
    // plan (official 2 + no-marker 3 + invalid-marker 3 + historical 3).
    assert_eq!(
        complete[0].invocations.len(),
        11,
        "a matrix platform must record every expected invocation: {:?}",
        complete[0].invocations
    );

    // An extra off-matrix control is representable and does not break the
    // matrix requirement.
    let mut with_control = complete.clone();
    with_control.push(sqr317_full_receipt(
        "linux-armv7",
        &approved,
        RUN_ID,
        candidate,
    ));
    assert!(
        sqr317_aggregate_release_matrix(&with_control, &expectation).is_ok(),
        "an unsupported-platform control must be representable in the aggregate"
    );

    // A missing platform is never a silent pass.
    let partial: Vec<Sqr317EvidenceReceipt> = complete[..3].to_vec();
    let problems = sqr317_aggregate_release_matrix(&partial, &expectation)
        .expect_err("incomplete platform coverage must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("windows-amd64")),
        "the problem list must name the missing platform: {problems:?}"
    );

    // A blocked platform is never a silent pass.
    let mut blocked = complete.clone();
    blocked[0].blocked.push("timeout".to_string());
    let problems = sqr317_aggregate_release_matrix(&blocked, &expectation)
        .expect_err("a blocked platform must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("blocked")),
        "the problem list must name the blocked platform: {problems:?}"
    );

    // An incomplete state inventory is never a silent pass.
    let mut missing_state = complete.clone();
    missing_state[1]
        .states
        .retain(|state| state != "old_binary");
    let problems = sqr317_aggregate_release_matrix(&missing_state, &expectation)
        .expect_err("an incomplete state inventory must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("old_binary")),
        "the problem list must name the missing state: {problems:?}"
    );

    // R2-P1-01 negative controls.
    let mut mixed_run = complete.clone();
    mixed_run[2].run_id = "some-other-run".to_string();
    let problems = sqr317_aggregate_release_matrix(&mixed_run, &expectation)
        .expect_err("evidence from a different run must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("run")),
        "the problem list must name the mixed run: {problems:?}"
    );

    let mut mixed_candidate = complete.clone();
    mixed_candidate[1].candidate_identity = "libra@0.22.0#release:2026-01-01".to_string();
    let problems = sqr317_aggregate_release_matrix(&mixed_candidate, &expectation)
        .expect_err("evidence for a different candidate must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("candidate")),
        "the problem list must name the mixed candidate: {problems:?}"
    );

    let mut unsupported_schema = complete.clone();
    unsupported_schema[0].schema_version = SQR317_EVIDENCE_SCHEMA_VERSION + 1;
    let problems = sqr317_aggregate_release_matrix(&unsupported_schema, &expectation)
        .expect_err("an unsupported schema version must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("schema")),
        "the problem list must name the schema mismatch: {problems:?}"
    );

    let mut count_mismatch = complete.clone();
    count_mismatch[0].measured = 1;
    let problems = sqr317_aggregate_release_matrix(&count_mismatch, &expectation)
        .expect_err("a measurement-count mismatch must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("measured")),
        "the problem list must name the count mismatch: {problems:?}"
    );

    let mut duplicated_state = complete.clone();
    duplicated_state[0]
        .states
        .push("official_marker".to_string());
    let problems = sqr317_aggregate_release_matrix(&duplicated_state, &expectation)
        .expect_err("a duplicated state must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("more than once")),
        "the problem list must name the duplicate state: {problems:?}"
    );

    let mut unexpected_state = complete.clone();
    unexpected_state[0]
        .states
        .push("unsupported_platform_control".to_string());
    let problems = sqr317_aggregate_release_matrix(&unexpected_state, &expectation)
        .expect_err("an unexpected state must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("unexpected")),
        "the problem list must name the unexpected state: {problems:?}"
    );

    let mut unknown_state = complete.clone();
    unknown_state[0].states.push("whatever".to_string());
    let problems = sqr317_aggregate_release_matrix(&unknown_state, &expectation)
        .expect_err("an unknown state must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("unknown state")),
        "the problem list must name the unknown state: {problems:?}"
    );

    let mut no_invocations = complete.clone();
    no_invocations[0].invocations.clear();
    let problems = sqr317_aggregate_release_matrix(&no_invocations, &expectation)
        .expect_err("a receipt with no per-invocation outcomes must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("per-invocation")),
        "the problem list must name the missing outcomes: {problems:?}"
    );

    let mut unapproved_platform = complete.clone();
    unapproved_platform.push(sqr317_full_receipt(
        "plan9-amd64",
        &approved,
        RUN_ID,
        candidate,
    ));
    let problems = sqr317_aggregate_release_matrix(&unapproved_platform, &expectation)
        .expect_err("a platform outside the approved inventory must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("approved sample inventory")),
        "the problem list must name the unapproved platform: {problems:?}"
    );

    // R3-P1-01 negative controls: incomplete / duplicate / unexpected /
    // unsuccessful / network-touching / write-touching invocation evidence must
    // never pass, even when `blocked` is empty.

    // A MISSING required invocation.
    let mut missing_invocation = complete.clone();
    missing_invocation[0].invocations.remove(0);
    let problems = sqr317_aggregate_release_matrix(&missing_invocation, &expectation)
        .expect_err("a missing required invocation must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("missing the required invocation")),
        "the problem list must name the missing invocation: {problems:?}"
    );

    // A DUPLICATED invocation.
    let mut duplicate_invocation = complete.clone();
    let duplicate = duplicate_invocation[0].invocations[0].clone();
    duplicate_invocation[0].invocations.push(duplicate);
    let problems = sqr317_aggregate_release_matrix(&duplicate_invocation, &expectation)
        .expect_err("a duplicated invocation must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("times")),
        "the problem list must name the duplicated invocation: {problems:?}"
    );

    // An UNEXPECTED invocation.
    let mut unexpected_invocation = complete.clone();
    let mut extra = unexpected_invocation[0].invocations[0].clone();
    extra.label = "upgrade --channel beta".to_string();
    unexpected_invocation[0].invocations.push(extra);
    let problems = sqr317_aggregate_release_matrix(&unexpected_invocation, &expectation)
        .expect_err("an unexpected invocation must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("unexpected invocation")),
        "the problem list must name the unexpected invocation: {problems:?}"
    );

    // An invocation recorded under the WRONG sample / state.
    let mut misattributed = complete.clone();
    misattributed[0].invocations[0].install_state = "old_binary".to_string();
    let problems = sqr317_aggregate_release_matrix(&misattributed, &expectation)
        .expect_err("an invocation attributed to the wrong state must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("install state")),
        "the problem list must name the misattributed state: {problems:?}"
    );

    // An invocation for a sample OUTSIDE the approved inventory.
    let mut foreign_sample = complete.clone();
    foreign_sample[0].invocations[0].sample_id = "some-other-sample".to_string();
    let problems = sqr317_aggregate_release_matrix(&foreign_sample, &expectation)
        .expect_err("invocation evidence for an unapproved sample must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("not part of the approved inventory")),
        "the problem list must name the unapproved sample: {problems:?}"
    );

    // Every unsuccessful termination vocabulary must be rejected even with an
    // empty `blocked` array.
    for termination in [
        "signalled",
        "timed_out",
        "cleanup_failed",
        "deadline_exceeded",
        "spawn_failed",
        "eligibility_control",
    ] {
        let mut unsuccessful = complete.clone();
        unsuccessful[0].invocations[0].termination = termination.to_string();
        let problems = sqr317_aggregate_release_matrix(&unsuccessful, &expectation)
            .expect_err("an unsuccessful invocation must be rejected");
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("terminated as")),
            "the problem list must name the {termination:?} termination: {problems:?}"
        );
    }

    // A wrong exit status must be rejected.
    let mut wrong_exit = complete.clone();
    wrong_exit[0].invocations[0].exit_code = Some(1);
    let problems = sqr317_aggregate_release_matrix(&wrong_exit, &expectation)
        .expect_err("a wrong invocation exit status must be rejected");
    assert!(
        problems.iter().any(|problem| problem.contains("exited")),
        "the problem list must name the wrong exit status: {problems:?}"
    );

    // A wrong execution kind must be rejected.
    let mut wrong_execution = complete.clone();
    wrong_execution[0].invocations[0].execution = "production_eligibility_control".to_string();
    let problems = sqr317_aggregate_release_matrix(&wrong_execution, &expectation)
        .expect_err("a wrong execution kind must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("executed as")),
        "the problem list must name the wrong execution kind: {problems:?}"
    );

    // Nonzero network activity must be rejected.
    let mut networked = complete.clone();
    networked[0].invocations[0].connections = 3;
    let problems = sqr317_aggregate_release_matrix(&networked, &expectation)
        .expect_err("an invocation that reached the network must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("upgrade network request")),
        "the problem list must name the network activity: {problems:?}"
    );

    // Unauthorized changed paths must be rejected.
    let mut wrote = complete.clone();
    wrote[0].invocations[0].changed_path_count = 2;
    let problems = sqr317_aggregate_release_matrix(&wrote, &expectation)
        .expect_err("an invocation that changed paths must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("no-writes policy")),
        "the problem list must name the unauthorized write: {problems:?}"
    );

    // The official control must record its POSITIVE eligibility observation.
    let mut no_eligibility = complete.clone();
    let official = no_eligibility[0]
        .invocations
        .iter_mut()
        .find(|entry| entry.execution == "production_eligibility_control")
        .expect("the official control must record an eligibility observation");
    official.eligibility = None;
    let problems = sqr317_aggregate_release_matrix(&no_eligibility, &expectation)
        .expect_err("a missing positive eligibility observation must be rejected");
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("positive eligibility")),
        "the problem list must name the missing eligibility observation: {problems:?}"
    );
}

/// R2-P1-01 / R2-P1-02: the receipt parser is strict about types.
#[test]
fn sqr317_evidence_parser_rejects_malformed_entries() {
    let valid = serde_json::json!({
        "schema_version": SQR317_EVIDENCE_SCHEMA_VERSION,
        "run_id": "run-1",
        "candidate_identity": "libra@0.30.812#release:2026-12-30",
        "platform": "linux-amd64",
        "states": ["official_marker", "no_marker"],
        "measured": 2,
        "blocked": [],
        "invocations": [{
            "sample_id": "linux-amd64-no_marker",
            "install_state": "no_marker",
            "label": "upgrade --check",
            "execution": "child",
            "termination": "exited",
            "exit_code": 0,
            "connections": 0,
            "changed_path_count": 0,
            "capture_replacements": 0,
            "eligibility": null
        }]
    });
    assert!(sqr317_parse_evidence("receipt", &valid).is_ok());

    // R3-P1-01: an observation must name its sample and installation state.
    for field in ["sample_id", "install_state"] {
        let mut broken = valid.clone();
        broken["invocations"][0]
            .as_object_mut()
            .expect("invocation object")
            .remove(field);
        assert!(
            sqr317_parse_evidence("receipt", &broken).is_err(),
            "an invocation missing {field:?} must be rejected"
        );
    }
    let mut unknown_install_state = valid.clone();
    unknown_install_state["invocations"][0]["install_state"] = serde_json::json!("whatever");
    assert!(
        sqr317_parse_evidence("receipt", &unknown_install_state).is_err(),
        "an invocation with an unknown install_state must be rejected"
    );

    // A non-string state entry must be REJECTED, never silently dropped.
    let mut bad_state = valid.clone();
    bad_state["states"] = serde_json::json!(["official_marker", 7]);
    assert!(
        sqr317_parse_evidence("receipt", &bad_state).is_err(),
        "a non-string state entry must be rejected"
    );

    // A non-string blocked entry must be REJECTED, never silently dropped.
    let mut bad_blocked = valid.clone();
    bad_blocked["blocked"] = serde_json::json!([{ "reason": "timeout" }]);
    assert!(
        sqr317_parse_evidence("receipt", &bad_blocked).is_err(),
        "a non-string blocked entry must be rejected"
    );

    // An unsupported schema version must be rejected.
    let mut bad_schema = valid.clone();
    bad_schema["schema_version"] = serde_json::json!(99);
    assert!(sqr317_parse_evidence("receipt", &bad_schema).is_err());

    // A missing required field must be rejected.
    for field in [
        "schema_version",
        "run_id",
        "candidate_identity",
        "platform",
        "states",
        "measured",
        "blocked",
        "invocations",
    ] {
        let mut broken = valid.clone();
        broken.as_object_mut().expect("object").remove(field);
        assert!(
            sqr317_parse_evidence("receipt", &broken).is_err(),
            "a receipt missing {field:?} must be rejected"
        );
    }

    // An unknown execution / termination vocabulary must be rejected.
    let mut bad_execution = valid.clone();
    bad_execution["invocations"][0]["execution"] = serde_json::json!("whatever");
    assert!(sqr317_parse_evidence("receipt", &bad_execution).is_err());
    let mut bad_termination = valid.clone();
    bad_termination["invocations"][0]["termination"] = serde_json::json!("whatever");
    assert!(sqr317_parse_evidence("receipt", &bad_termination).is_err());

    // R3-P1-01 (round 5): an exit code outside the representable `i32`
    // exit-status range must be rejected AT THE PARSER, before the aggregate
    // comparison can ever see it. An unchecked narrowing used to turn
    // `4294967296` into `0` and `4294967424` into `128` — the approved exit
    // statuses — so malformed evidence could satisfy the expected-exit check.
    for (overflow, previously_narrowed) in [
        (4294967296i64, 0i64),
        (4294967424i64, 128i64),
        (-4294967296i64, 0i64),
    ] {
        #[allow(clippy::cast_possible_truncation)]
        let narrowed = overflow as i32;
        assert_eq!(
            i64::from(narrowed),
            previously_narrowed,
            "the rejected value must be one the unchecked narrowing used to turn into an approved \
             exit status"
        );

        let mut broken = valid.clone();
        broken["invocations"][0]["exit_code"] = serde_json::json!(overflow);
        let error = sqr317_parse_evidence("receipt", &broken)
            .expect_err("an out-of-range exit_code must be rejected");
        assert!(
            error.contains("outside the representable i32 exit-status range"),
            "the rejection must name the range violation for {overflow}: {error}"
        );
    }

    // The in-range boundaries are still accepted, so the range check is not a
    // blanket refusal of valid evidence.
    for in_range in [i64::from(i32::MIN), -1, 0, 128, i64::from(i32::MAX)] {
        let mut accepted = valid.clone();
        accepted["invocations"][0]["exit_code"] = serde_json::json!(in_range);
        assert!(
            sqr317_parse_evidence("receipt", &accepted).is_ok(),
            "the representable exit status {in_range} must still parse"
        );
    }

    // A non-integer exit code stays a type rejection.
    let mut bad_exit_type = valid.clone();
    bad_exit_type["invocations"][0]["exit_code"] = serde_json::json!("0");
    assert!(
        sqr317_parse_evidence("receipt", &bad_exit_type).is_err(),
        "a non-integer exit_code must be rejected"
    );
}

/// R2-P1-02: a missing, unreadable or undecodable capture is a measurement
/// violation, never an empty string.
#[test]
fn sqr317_capture_reads_fail_closed() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("stdout.txt");

    // A missing capture must fail closed.
    assert!(
        sqr317_decode_capture(&path, Sqr317CaptureDecoding::StrictUtf8).is_err(),
        "a missing capture must fail closed"
    );
    assert!(
        sqr317_decode_capture(&path, Sqr317CaptureDecoding::ValidatedLossy).is_err(),
        "a missing capture must fail closed under the historical policy too"
    );

    // An invalid-UTF-8 capture must fail closed under the strict policy.
    fs::write(&path, [0x66, 0x6f, 0xff, 0xfe]).expect("write invalid UTF-8");
    assert!(
        sqr317_decode_capture(&path, Sqr317CaptureDecoding::StrictUtf8).is_err(),
        "an invalid-UTF-8 capture must fail closed under the strict policy"
    );

    // The historical policy applies an explicit, validated lossy contract and
    // RECORDS the replacement count instead of silently dropping the bytes.
    let (text, replacements) = sqr317_decode_capture(&path, Sqr317CaptureDecoding::ValidatedLossy)
        .expect("the historical policy decodes lossy but explicitly");
    assert!(text.contains("fo"));
    assert!(
        replacements > 0,
        "the historical decode must record the replacement characters: {replacements}"
    );

    // A valid capture decodes cleanly under both policies.
    fs::write(&path, b"read-only next steps").expect("write valid capture");
    let (text, replacements) =
        sqr317_decode_capture(&path, Sqr317CaptureDecoding::StrictUtf8).expect("strict decode");
    assert_eq!(text, "read-only next steps");
    assert_eq!(replacements, 0);
}

/// P1-09: an official check may change ONLY the authorized verified-pipeline
/// state paths inside the isolated installation.
#[test]
fn sqr317_official_write_allowlist_rejects_unrelated_changes() {
    let authorized = [
        format!(
            "created: {}",
            libra::internal::upgrade::state::STATE_FILE_NAME
        ),
        format!(
            "modified: {}",
            libra::internal::upgrade::state::FLOORS_FILE_NAME
        ),
        format!(
            "modified: {}",
            libra::internal::upgrade::lock::LOCK_FILE_NAME
        ),
        format!(
            "created: {}",
            libra::internal::upgrade::lock::FLOORS_LOCK_FILE_NAME
        ),
    ];
    for entry in &authorized {
        assert!(
            sqr317_is_authorized_official_write(entry),
            "{entry} must be an authorized verified-pipeline state change"
        );
    }

    for unauthorized in [
        "created: .libra-official-install.json",
        "modified: libra",
        "created: settings.json",
        "removed: .libra-upgrade-state.json",
        "created: nested/.libra-upgrade-state.json",
        "created: capture/stdout.txt",
        "nonsense",
    ] {
        assert!(
            !sqr317_is_authorized_official_write(unauthorized),
            "{unauthorized} must NOT be authorized"
        );
    }

    // The policy evaluator rejects an unrelated write in ANY measured root.
    assert!(
        sqr317_evaluate_write_policy(
            "upgrade --check",
            Sqr317WritePolicy::AuthorizedVerifiedPipelineOnly,
            &authorized,
            &[],
            &[],
        )
        .is_ok()
    );
    assert!(
        sqr317_evaluate_write_policy(
            "upgrade --check",
            Sqr317WritePolicy::AuthorizedVerifiedPipelineOnly,
            &["created: capture/stdout.txt".to_string()],
            &[],
            &[],
        )
        .is_err(),
        "an unauthorized install-root write must be rejected"
    );
    assert!(
        sqr317_evaluate_write_policy(
            "upgrade --check",
            Sqr317WritePolicy::AuthorizedVerifiedPipelineOnly,
            &authorized,
            &["created: capture/stdout.txt".to_string()],
            &[],
        )
        .is_err(),
        "an unauthorized working-directory write must be rejected"
    );
    assert!(
        sqr317_evaluate_write_policy(
            "upgrade --check",
            Sqr317WritePolicy::AuthorizedVerifiedPipelineOnly,
            &authorized,
            &[],
            &["created: .libra/upgrade/settings.json".to_string()],
        )
        .is_err(),
        "an unauthorized identity-root write must be rejected"
    );
    assert!(
        sqr317_evaluate_write_policy(
            "upgrade --check",
            Sqr317WritePolicy::NoWrites,
            &authorized,
            &[],
            &[],
        )
        .is_err(),
        "the no-writes policy must reject even an authorized state change"
    );
}

/// P1-09: a file named `capture` inside ANY measured root is an ordinary,
/// reportable change.
#[test]
fn sqr317_unauthorized_capture_files_in_every_measured_root_are_reported() {
    assert!(
        SQR317_DESIGNATED_CAPTURE_PATHS.is_empty(),
        "no measured root may designate a non-evidence path"
    );

    let dir = tempdir().expect("tempdir");
    for root in ["install", "work", "home"] {
        let root_path = dir.path().join(root);
        fs::create_dir_all(&root_path).expect("create measured root");
        fs::write(root_path.join("seed.txt"), b"seed").expect("seed the root");
        let before = snapshot_tree(&root_path).expect("baseline snapshot");

        fs::create_dir_all(root_path.join("capture")).expect("plant a capture directory");
        fs::write(root_path.join("capture").join("stdout.txt"), b"noise").expect("plant a capture");

        let after = snapshot_tree(&root_path).expect("post snapshot");
        let changed = sqr317_changed_paths(&before, &after, SQR317_DESIGNATED_CAPTURE_PATHS);
        assert!(
            changed
                .iter()
                .any(|entry| entry.contains("capture/stdout.txt")),
            "an unauthorized capture file inside {root}/ must be reported: {changed:?}"
        );
    }
}

/// R2-P1-04: the evidence root must never overlap a protected installation,
/// a rejected validation must be completely side-effect-free, a platform
/// identifier must be a safe filename component, and a receipt must never be
/// published through a pre-existing filesystem alias.
#[test]
fn sqr317_evidence_root_and_platform_names_are_validated() {
    let scratch = tempdir().expect("tempdir");
    let protected = scratch.path().join("protected-install");
    fs::create_dir_all(protected.join("nested")).expect("create protected install");
    fs::write(protected.join("libra"), b"approved-bytes").expect("seed the protected binary");
    fs::write(protected.join("nested").join("state.json"), b"{}").expect("seed protected state");
    let evidence = scratch.path().join("evidence");

    let before = snapshot_tree(&protected).expect("baseline protected fingerprint");

    assert!(
        sqr317_validate_evidence_root(
            evidence.to_str().expect("utf8"),
            std::slice::from_ref(&protected)
        )
        .is_ok(),
        "a sibling evidence directory must be accepted"
    );

    // An evidence directory INSIDE a protected installation must be rejected —
    // including a NESTED destination that does not exist yet.
    for inside in [
        protected.join("evidence"),
        protected.join("deeply").join("nested").join("evidence"),
    ] {
        assert!(
            sqr317_validate_evidence_root(
                inside.to_str().expect("utf8"),
                std::slice::from_ref(&protected)
            )
            .is_err(),
            "an evidence directory inside a protected installation must be rejected: {}",
            inside.display()
        );
        assert!(
            !inside.exists(),
            "a rejected evidence destination must not be created: {}",
            inside.display()
        );
    }
    // The protected installation root itself must be rejected too.
    assert!(
        sqr317_validate_evidence_root(
            protected.to_str().expect("utf8"),
            std::slice::from_ref(&protected)
        )
        .is_err(),
        "the protected installation root itself must be rejected"
    );

    // An evidence directory CONTAINING a protected installation must be
    // rejected too.
    assert!(
        sqr317_validate_evidence_root(
            scratch.path().to_str().expect("utf8"),
            std::slice::from_ref(&protected)
        )
        .is_err(),
        "an evidence directory containing a protected installation must be rejected"
    );
    // A relative evidence directory must be rejected.
    assert!(
        sqr317_validate_evidence_root("relative/evidence", std::slice::from_ref(&protected))
            .is_err(),
        "a relative evidence directory must be rejected"
    );
    // A `..` component must be rejected.
    assert!(
        sqr317_validate_evidence_root(
            scratch
                .path()
                .join("..")
                .join("escape")
                .to_str()
                .expect("utf8"),
            std::slice::from_ref(&protected)
        )
        .is_err(),
        "an evidence directory containing `..` must be rejected"
    );

    // R2-P1-04: a rejected validation must leave the protected installation
    // byte-identical.
    assert_eq!(
        before,
        snapshot_tree(&protected).expect("post-rejection protected fingerprint"),
        "a rejected evidence-root validation must not modify a protected installation"
    );

    // Only safe, single-component platform identifiers may name a receipt.
    for approved in [
        "linux-amd64",
        "darwin-arm64",
        "windows-amd64",
        "linux-armv7",
    ] {
        assert!(
            sqr317_validate_platform_filename_component(approved).is_ok(),
            "{approved} must be an approved filename component"
        );
    }
    for rejected in [
        "",
        ".",
        "..",
        ".hidden",
        "a/b",
        "a\\b",
        "../escape",
        "with space",
        "with\nnewline",
        "with\0nul",
        &"x".repeat(65),
    ] {
        assert!(
            sqr317_validate_platform_filename_component(rejected).is_err(),
            "platform identifier {rejected:?} must be rejected"
        );
    }

    let root = scratch.path().join("receipts");
    fs::create_dir_all(&root).expect("create receipt root");
    let receipt = sqr317_receipt_path(&root, "linux-amd64").expect("approved receipt path");
    assert_eq!(receipt.parent(), Some(root.as_path()));
    assert_eq!(
        receipt.file_name().and_then(|n| n.to_str()),
        Some("linux-amd64.json")
    );
    assert!(sqr317_receipt_path(&root, "../escape").is_err());

    // R2-P1-04: a fresh exclusive destination succeeds exactly once.
    sqr317_write_receipt_exclusive(&receipt, b"{\"fresh\":true}")
        .expect("a fresh receipt destination must be writable");
    assert_eq!(
        fs::read(&receipt).expect("read the fresh receipt"),
        b"{\"fresh\":true}"
    );
    assert!(
        sqr317_write_receipt_exclusive(&receipt, b"{\"again\":true}").is_err(),
        "an existing receipt destination must never be overwritten"
    );

    // R2-P1-04: a pre-existing symlink destination must be refused and the
    // aliased target must stay untouched.
    #[cfg(unix)]
    {
        let outside = scratch.path().join("outside.json");
        fs::write(&outside, b"original").expect("seed the aliased target");
        let aliased = sqr317_receipt_path(&root, "darwin-arm64").expect("approved receipt path");
        std::os::unix::fs::symlink(&outside, &aliased).expect("plant an aliased receipt path");
        assert!(
            sqr317_write_receipt_exclusive(&aliased, b"{\"hijacked\":true}").is_err(),
            "a receipt must never be published through an existing symlink destination"
        );
        assert_eq!(
            fs::read(&outside).expect("read the aliased target"),
            b"original",
            "an aliased receipt destination must stay untouched"
        );
    }
}

#[test]
fn sqr317_declared_install_state_must_match_the_isolated_sample() {
    use Sqr317InstallState as Declared;
    use Sqr317ObservedState as Observed;

    assert!(sqr317_validate_declared_state(Declared::NoMarker, Observed::MarkerAbsent).is_ok());
    assert!(
        sqr317_validate_declared_state(Declared::InvalidMarker, Observed::MarkerInvalid).is_ok()
    );
    assert!(
        sqr317_validate_declared_state(Declared::OfficialMarker, Observed::MarkerOfficial).is_ok()
    );
    assert!(sqr317_validate_declared_state(Declared::OldBinary, Observed::MarkerAbsent).is_ok());
    assert!(
        sqr317_validate_declared_state(
            Declared::UnsupportedPlatformControl,
            Observed::MarkerAbsent
        )
        .is_ok()
    );

    assert!(sqr317_validate_declared_state(Declared::NoMarker, Observed::MarkerOfficial).is_err());
    assert!(
        sqr317_validate_declared_state(Declared::InvalidMarker, Observed::MarkerAbsent).is_err()
    );
    assert!(
        sqr317_validate_declared_state(Declared::OfficialMarker, Observed::MarkerAbsent).is_err()
    );
    assert!(sqr317_validate_declared_state(Declared::OldBinary, Observed::MarkerOfficial).is_err());
}

/// P1-04: an uppercase-hexadecimal marker digest is PRODUCTION-valid, so the
/// rehearsal must classify it as official and must never schedule an
/// affirmative install for it.
#[cfg(unix)]
#[test]
fn sqr317_mixed_case_marker_digest_is_production_official() {
    use libra::internal::upgrade::marker::{MARKER_FILE_NAME, OFFICIAL_INSTALL_SOURCE};

    let scratch = tempdir().expect("isolated rehearsal root");
    let source = scratch.path().join("source-install");
    fs::create_dir_all(&source).expect("create source install");
    fs::write(
        source.join(SQR317_APPROVED_TARGET_BINARY),
        b"approved-candidate-bytes",
    )
    .expect("stage the approved executable");

    let install =
        sqr317_prepare_isolated_install(scratch.path(), &source, SQR317_APPROVED_TARGET_BINARY)
            .expect("prepare the isolated installation");

    let marker = serde_json::json!({
        "schema_version": 1,
        "installed_at": "2026-07-17T00:00:00Z",
        "install_source": OFFICIAL_INSTALL_SOURCE,
        "platform": SQR317_CONTROL_PLATFORM,
        "version": SQR317_PACKAGE_VERSION,
        // UPPERCASE hexadecimal: production compares with
        // `eq_ignore_ascii_case`, so this marker is VALID.
        "sha256": install.sha256.to_ascii_uppercase(),
        "size": install.size,
        "manifest_key_id": "libra-release-1",
    });
    fs::write(
        install.dir.join(MARKER_FILE_NAME),
        serde_json::to_vec(&marker).expect("serialize marker"),
    )
    .expect("write the official marker");

    let observed = sqr317_observe_install_state(&install, SQR317_CONTROL_PLATFORM)
        .expect("classify through the production marker gate");
    assert_eq!(
        observed,
        Sqr317ObservedState::MarkerOfficial,
        "an uppercase-hexadecimal digest must be classified with production semantics"
    );
    assert!(
        !sqr317_affirmative_install_permitted(observed),
        "a production-valid official marker must never be refusal-eligible"
    );

    // The same marker with a LOWERCASE digest must classify identically.
    let mut lower = marker.clone();
    lower["sha256"] = serde_json::json!(install.sha256);
    fs::write(
        install.dir.join(MARKER_FILE_NAME),
        serde_json::to_vec(&lower).expect("serialize marker"),
    )
    .expect("rewrite the official marker");
    assert_eq!(
        sqr317_observe_install_state(&install, SQR317_CONTROL_PLATFORM)
            .expect("classify through the production marker gate"),
        Sqr317ObservedState::MarkerOfficial
    );

    // A digest that genuinely differs must classify as INVALID and therefore
    // be refusal-eligible.
    let mut wrong = marker.clone();
    wrong["sha256"] = serde_json::json!("0".repeat(64));
    fs::write(
        install.dir.join(MARKER_FILE_NAME),
        serde_json::to_vec(&wrong).expect("serialize marker"),
    )
    .expect("rewrite the invalid marker");
    let observed = sqr317_observe_install_state(&install, SQR317_CONTROL_PLATFORM)
        .expect("classify through the production marker gate");
    assert_eq!(observed, Sqr317ObservedState::MarkerInvalid);
    assert!(sqr317_affirmative_install_permitted(observed));
}

/// P1-03: the official positive control is EXECUTED through its real
/// environment — the production marker gate on the isolated installation plus
/// a real child invocation — instead of only inspecting expectation structs.
#[cfg(unix)]
#[test]
fn sqr317_official_positive_control_completes_through_its_real_environment() {
    use libra::internal::upgrade::marker::{MARKER_FILE_NAME, OFFICIAL_INSTALL_SOURCE};

    let scratch = tempdir().expect("isolated rehearsal root");
    let source = scratch.path().join("source-install");
    fs::create_dir_all(&source).expect("create source install");
    fs::copy(
        super::gc14::libra_bin(),
        source.join(SQR317_APPROVED_TARGET_BINARY),
    )
    .expect("stage the approved executable");

    let install =
        sqr317_prepare_isolated_install(scratch.path(), &source, SQR317_APPROVED_TARGET_BINARY)
            .expect("prepare the isolated installation");

    let marker = serde_json::json!({
        "schema_version": 1,
        "installed_at": "2026-07-17T00:00:00Z",
        "install_source": OFFICIAL_INSTALL_SOURCE,
        "platform": SQR317_CONTROL_PLATFORM,
        "version": SQR317_PACKAGE_VERSION,
        "sha256": install.sha256.to_ascii_uppercase(),
        "size": install.size,
        "manifest_key_id": "libra-release-1",
    });
    fs::write(
        install.dir.join(MARKER_FILE_NAME),
        serde_json::to_vec(&marker).expect("serialize marker"),
    )
    .expect("write the official marker");

    // Production classifies this installation as OFFICIAL.
    let observed = sqr317_observe_install_state(&install, SQR317_CONTROL_PLATFORM)
        .expect("classify through the production marker gate");
    assert_eq!(observed, Sqr317ObservedState::MarkerOfficial);

    let context = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::Official,
        host: Sqr317Host::current(),
    };
    let plan = sqr317_invocation_plan(Sqr317InstallState::OfficialMarker, context);
    assert!(
        plan.iter()
            .all(|entry| entry.invocation != Sqr317Invocation::RefusalInstall),
        "the official control must never schedule an affirmative install: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|entry| entry.execution == Sqr317Execution::ProductionEligibilityControl),
        "the official control must include the production eligibility observation"
    );

    let work = scratch.path().join("work");
    let home = scratch.path().join("home");
    let tmp = scratch.path().join("tmp");
    // P1-09: captures live OUTSIDE every measured root.
    let capture = scratch.path().join("captures");

    let observations = sqr317_execute_plan(
        &install,
        &work,
        &home,
        &tmp,
        &capture,
        SQR317_CONTROL_PLATFORM,
        &[("LIBRA_TEST", "1"), ("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        &plan,
        Instant::now() + SQR317_SAMPLE_BUDGET,
    )
    .unwrap_or_else(|error| panic!("the official positive control failed: {error:?}"));

    assert!(
        observations.iter().any(|observation| observation.eligibility
            == Some(Sqr317ObservedState::MarkerOfficial)),
        "the positive control must complete through the production marker gate: {observations:?}"
    );
    assert!(
        observations
            .iter()
            .any(|observation| observation.label == "upgrade --help"),
        "the positive control must also complete a real child invocation: {observations:?}"
    );
    for observation in &observations {
        assert_eq!(
            observation.connections, 0,
            "`{}` must issue zero upgrade network requests",
            observation.label
        );
        assert!(
            observation.changed_install.is_empty()
                && observation.changed_work.is_empty()
                && observation.changed_home.is_empty(),
            "`{}` must leave an empty change set",
            observation.label
        );
    }
}

/// P1-05: the historical contract is EXECUTED against synthetic historical
/// binaries — normal termination plus the approved exit/status per original
/// invocation is REQUIRED, and abnormal termination, a wrong exit status and
/// unsupported command syntax are all rejected.
#[cfg(unix)]
#[test]
fn sqr317_historical_contract_rejects_abnormal_wrong_and_unsupported_outcomes() {
    use std::os::unix::fs::PermissionsExt;

    const STUB: &str = r#"#!/bin/sh
case "${SQR317_STUB_MODE:-accepted}" in
  signal)
    kill -9 $$
    ;;
  wrong_exit)
    echo "LBR-UNSUPPORTED-001" >&2
    exit 3
    ;;
  unsupported_syntax)
    echo "error: unexpected argument '--check' found" >&2
    exit 2
    ;;
  accepted)
    case "$*" in
      "upgrade --yes")
        echo "LBR-UNSUPPORTED-001" >&2
        exit 128
        ;;
      *)
        echo "historical read-only output"
        exit 0
        ;;
    esac
    ;;
  *)
    exit 97
    ;;
esac
"#;

    let context = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::RefusalEligible,
        host: Sqr317Host {
            os: "linux",
            arch: "x86_64",
            platform: Some(libra::internal::upgrade::platform::Platform::LinuxAmd64),
        },
    };
    let historical_plan = sqr317_invocation_plan(Sqr317InstallState::OldBinary, context);
    assert_eq!(
        historical_plan.len(),
        3,
        "the historical contract must measure check, refusal and help"
    );

    // One isolated installation per stub mode, each holding ONLY the synthetic
    // historical executable.
    let run_mode = |mode: &str| {
        let scratch = tempdir().expect("isolated rehearsal root");
        let source = scratch.path().join("source-install");
        fs::create_dir_all(&source).expect("create source install");
        let stub = source.join(SQR317_APPROVED_TARGET_BINARY);
        fs::write(&stub, STUB).expect("write the synthetic historical binary");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))
            .expect("make the stub executable");

        let install =
            sqr317_prepare_isolated_install(scratch.path(), &source, SQR317_APPROVED_TARGET_BINARY)
                .expect("prepare the isolated installation");

        let work = scratch.path().join("work");
        let home = scratch.path().join("home");
        let tmp = scratch.path().join("tmp");
        let capture = scratch.path().join("captures");

        let result = sqr317_execute_plan(
            &install,
            &work,
            &home,
            &tmp,
            &capture,
            SQR317_CONTROL_PLATFORM,
            &[("SQR317_STUB_MODE", mode)],
            &historical_plan,
            Instant::now() + SQR317_SAMPLE_BUDGET,
        );
        // Keep the scratch alive until the plan has finished.
        (result, scratch)
    };

    // 1. Accepted historical output: every invocation terminates normally with
    //    the approved exit/status and no new-end text contract is asserted.
    let (accepted, _scratch) = run_mode("accepted");
    let observations = accepted.unwrap_or_else(|error| {
        panic!("accepted historical output must satisfy the contract: {error:?}")
    });
    assert_eq!(observations.len(), 3);
    assert!(
        observations
            .iter()
            .any(|entry| entry.outcome == Sqr317RunOutcome::Exited { code: 128 }),
        "the historical refusal must exit 128"
    );
    for observation in &observations {
        assert!(
            observation.changed_install.is_empty()
                && observation.changed_work.is_empty()
                && observation.changed_home.is_empty(),
            "`{}` must leave an empty change set",
            observation.label
        );
        assert_eq!(observation.connections, 0);
    }

    // 2. Abnormal (signal) termination is NEVER a successful execution.
    let (signalled, _scratch) = run_mode("signal");
    match signalled {
        Err(Sqr317PlanError::Violation(reason)) => assert!(
            reason.contains("terminated abnormally"),
            "a signalled historical binary must be rejected as abnormal: {reason}"
        ),
        other => panic!("a signalled historical binary must be a violation: {other:?}"),
    }

    // 3. A wrong exit status is rejected.
    let (wrong_exit, _scratch) = run_mode("wrong_exit");
    match wrong_exit {
        Err(Sqr317PlanError::Violation(reason)) => assert!(
            reason.contains("must exit 0"),
            "a wrong historical exit status must be rejected: {reason}"
        ),
        other => panic!("a wrong historical exit status must be a violation: {other:?}"),
    }

    // 4. Unsupported command syntax (the historical binary does not accept the
    //    invocation) is rejected.
    let (unsupported, _scratch) = run_mode("unsupported_syntax");
    match unsupported {
        Err(Sqr317PlanError::Violation(reason)) => assert!(
            reason.contains("must exit 0"),
            "an unsupported historical invocation must be rejected: {reason}"
        ),
        other => panic!("an unsupported historical invocation must be a violation: {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn sqr317_bounded_execution_classifies_timeout_signal_and_reap() {
    let dir = tempdir().expect("tempdir");
    let env = sqr317_child_env(dir.path(), dir.path(), None);
    let sh = Path::new("/bin/sh");
    assert!(sh.exists(), "the bounded-execution guard needs /bin/sh");
    let stdout = dir.path().join("stdout.txt");
    let stderr = dir.path().join("stderr.txt");

    let exit = sqr317_run_bounded(
        sh,
        dir.path(),
        &["-c", "exit 7"],
        &env,
        &stdout,
        &stderr,
        Instant::now() + Duration::from_secs(30),
        None,
    );
    assert_eq!(exit, Sqr317RunOutcome::Exited { code: 7 });

    let signalled = sqr317_run_bounded(
        sh,
        dir.path(),
        &["-c", "kill -9 $$"],
        &env,
        &stdout,
        &stderr,
        Instant::now() + Duration::from_secs(30),
        None,
    );
    assert!(
        matches!(signalled, Sqr317RunOutcome::Signalled { .. }),
        "a process terminated without a numeric exit code must not be reported as reclaimed: {signalled:?}"
    );

    let timed_out = sqr317_run_bounded(
        sh,
        dir.path(),
        // `exec` replaces the shell, so the reclaimed child is the sleeper itself
        // and no orphan is left behind.
        &["-c", "exec sleep 30"],
        &env,
        &stdout,
        &stderr,
        Instant::now() + Duration::from_millis(300),
        None,
    );
    assert_eq!(
        timed_out,
        Sqr317RunOutcome::TimedOut { reclaimed: true },
        "a killed and reaped child must be reported as a reclaimed timeout"
    );

    // An exhausted total sample deadline must never spawn anything.
    let expired = sqr317_run_bounded(
        sh,
        dir.path(),
        &["-c", "exit 0"],
        &env,
        &stdout,
        &stderr,
        Instant::now() - Duration::from_secs(1),
        None,
    );
    assert_eq!(expired, Sqr317RunOutcome::DeadlineExceeded);

    // A digest mismatch must stop the spawn entirely.
    let mismatched = sqr317_run_bounded(
        sh,
        dir.path(),
        &["-c", "exit 0"],
        &env,
        &stdout,
        &stderr,
        Instant::now() + Duration::from_secs(30),
        Some((&"0".repeat(64), 1)),
    );
    assert!(
        matches!(mismatched, Sqr317RunOutcome::SpawnFailed { .. }),
        "an executable that fails re-verification must never be spawned: {mismatched:?}"
    );
}

/// P1-10: the deadline is re-checked IMMEDIATELY before spawning, after the
/// potentially slow pre-spawn digest verification.
#[cfg(unix)]
#[test]
fn sqr317_deadline_is_rechecked_immediately_before_spawn() {
    let dir = tempdir().expect("tempdir");
    let env = sqr317_child_env(dir.path(), dir.path(), None);
    let program = dir.path().join("big-payload");
    // A payload large enough that reading it for digest verification cannot
    // complete inside the sub-millisecond deadline below.
    let payload = vec![0x5au8; 64 * 1024 * 1024];
    fs::write(&program, &payload).expect("write the verification payload");
    let digest = hex::encode(sha2::Sha256::digest(&payload));
    let size = payload.len() as u64;
    drop(payload);

    let outcome = sqr317_run_bounded(
        &program,
        dir.path(),
        &["-c", "exit 0"],
        &env,
        &dir.path().join("stdout.txt"),
        &dir.path().join("stderr.txt"),
        // Passes the FIRST check, but expires during digest verification.
        Instant::now() + Duration::from_micros(500),
        Some((&digest, size)),
    );
    assert_eq!(
        outcome,
        Sqr317RunOutcome::DeadlineExceeded,
        "a slow pre-spawn verification must not smuggle a spawn past the sample deadline: \
         {outcome:?}"
    );
}

/// P1-10: ONE cumulative 30-second sample deadline spans every invocation, so
/// several individually-short invocations still cannot exceed the total budget.
///
/// R3-P2-01: a final invocation that legitimately starts just before expiry and
/// is still running at the deadline is reclaimed under the SEPARATE bounded
/// cleanup grace, so a successfully reclaimed `TimedOut` is a valid cumulative
/// budget termination. Failed cleanup, signals, unexpected exit codes and spawn
/// errors stay rejected.
#[cfg(unix)]
#[test]
fn sqr317_cumulative_sample_budget_is_enforced_across_invocations() {
    let dir = tempdir().expect("tempdir");
    let env = sqr317_child_env(dir.path(), dir.path(), None);
    let sh = Path::new("/bin/sh");
    assert!(sh.exists(), "the cumulative-budget guard needs /bin/sh");
    let stdout = dir.path().join("stdout.txt");
    let stderr = dir.path().join("stderr.txt");

    let started = Instant::now();
    let deadline = started + Duration::from_millis(400);
    let mut completed = 0usize;
    let mut refused = false;
    for _ in 0..10_000 {
        let outcome = sqr317_run_bounded(
            sh,
            dir.path(),
            &["-c", "exit 0"],
            &env,
            &stdout,
            &stderr,
            deadline,
            None,
        );
        match outcome {
            Sqr317RunOutcome::Exited { code: 0 } => completed += 1,
            // R3-P2-01: a bounded, successfully reclaimed timeout is a valid
            // cumulative-budget termination.
            Sqr317RunOutcome::DeadlineExceeded | Sqr317RunOutcome::TimedOut { reclaimed: true } => {
                refused = true;
                break;
            }
            other => panic!(
                "every individually-short invocation must exit normally or be refused by the \
                 cumulative budget: {other:?}"
            ),
        }
    }
    assert!(
        completed > 1,
        "several individually-short invocations must complete before the budget runs out: \
         {completed}"
    );
    assert!(
        refused,
        "the cumulative sample budget must eventually refuse a spawn (completed {completed})"
    );
    assert!(
        started.elapsed() < SQR317_SAMPLE_BUDGET,
        "the cumulative budget must stop the sample long before the 30 s allowance: {:?}",
        started.elapsed()
    );
}

/// P1-10: an ALREADY-EXITED child is still reaped cleanly, but a completion
/// observed after the applicable deadline is classified as a deadline failure
/// rather than a silent success.
#[cfg(unix)]
#[test]
fn sqr317_late_completion_is_classified_as_a_deadline_failure() {
    let sh = Path::new("/bin/sh");
    assert!(sh.exists(), "the late-completion guard needs /bin/sh");

    let within = Command::new(sh)
        .args(["-c", "exit 0"])
        .status()
        .expect("run a normal child");
    assert_eq!(
        sqr317_classify_completed(within, Instant::now() + Duration::from_secs(30)),
        Sqr317RunOutcome::Exited { code: 0 },
        "a completion inside the deadline must be accepted"
    );

    let late = Command::new(sh)
        .args(["-c", "exit 0"])
        .status()
        .expect("run a normal child");
    assert_eq!(
        sqr317_classify_completed(late, Instant::now() - Duration::from_secs(1)),
        Sqr317RunOutcome::DeadlineExceeded,
        "a completion observed after the deadline must never count as a success"
    );

    // A signalled child observed inside the deadline stays a signal.
    let signalled = Command::new(sh)
        .args(["-c", "kill -9 $$"])
        .status()
        .expect("run a signalled child");
    assert!(
        matches!(
            sqr317_classify_completed(signalled, Instant::now() + Duration::from_secs(30)),
            Sqr317RunOutcome::Signalled { .. }
        ),
        "a signalled child must not be reported as a normal exit"
    );
}

/// P1-10: the cumulative sample deadline covers the COMPLETE sample, including
/// preparation and the final acceptance boundary.
#[cfg(unix)]
#[test]
fn sqr317_complete_sample_budget_covers_preparation_and_final_acceptance() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempdir().expect("isolated rehearsal root");
    let source = scratch.path().join("source-install");
    fs::create_dir_all(&source).expect("create source install");
    let stub = source.join(SQR317_APPROVED_TARGET_BINARY);
    // `exec` replaces the shell, so the reclaimed child is the sleeper itself
    // and no orphan is left behind. The sleep makes expiry DURING the plan
    // deterministic instead of host-load dependent.
    fs::write(&stub, "#!/bin/sh\nexec sleep 1\n").expect("write the stub executable");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))
        .expect("make the stub executable");

    let install =
        sqr317_prepare_isolated_install(scratch.path(), &source, SQR317_APPROVED_TARGET_BINARY)
            .expect("prepare the isolated installation");

    let context = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::RefusalEligible,
        host: Sqr317Host {
            os: "linux",
            arch: "x86_64",
            platform: Some(libra::internal::upgrade::platform::Platform::LinuxAmd64),
        },
    };
    let plan = sqr317_invocation_plan(Sqr317InstallState::OldBinary, context);

    let work = scratch.path().join("work");
    let home = scratch.path().join("home");
    let tmp = scratch.path().join("tmp");
    let capture = scratch.path().join("captures");

    // An already-exhausted budget must refuse the plan BEFORE any filesystem
    // change.
    match sqr317_execute_plan(
        &install,
        &work,
        &home,
        &tmp,
        &capture,
        SQR317_CONTROL_PLATFORM,
        &[],
        &plan,
        Instant::now() - Duration::from_secs(1),
    ) {
        Err(Sqr317PlanError::Blocked(reason)) => assert!(
            reason.contains("cumulative"),
            "an exhausted budget must be reported as blocked: {reason}"
        ),
        other => panic!("an exhausted budget must block the plan: {other:?}"),
    }
    assert!(
        !work.exists() && !home.exists() && !tmp.exists() && !capture.exists(),
        "a refused plan must not create any measured root"
    );

    // A budget that expires DURING the plan must never produce accepted
    // evidence.
    match sqr317_execute_plan(
        &install,
        &work,
        &home,
        &tmp,
        &capture,
        SQR317_CONTROL_PLATFORM,
        &[],
        &plan,
        Instant::now() + Duration::from_millis(1),
    ) {
        Err(Sqr317PlanError::Blocked(reason)) => assert!(
            reason.contains("cumulative"),
            "an expired budget must be reported as blocked: {reason}"
        ),
        other => panic!("an expired budget must never yield accepted evidence: {other:?}"),
    }

    // R4-P2-01: a DETERMINISTIC final-acceptance control.
    //
    // The real-clock case above cannot establish WHICH boundary refused — an
    // expiry may land before the invocation, during the child, or on timeout
    // reclamation. Here the same single-invocation plan is first ACCEPTED end
    // to end (control), and then re-run with the deterministic budget armed so
    // that ONLY the final acceptance boundary observes an exhausted budget: the
    // invocation still completes normally, post-invocation processing still
    // completes, and the final acceptance boundary rejects a result that would
    // otherwise have been accepted.
    let acceptance_root = scratch.path().join("acceptance");
    fs::create_dir_all(&acceptance_root).expect("create the acceptance root");
    let fast_source = acceptance_root.join("source-install");
    fs::create_dir_all(&fast_source).expect("create the fast source install");
    let fast_stub = fast_source.join(SQR317_APPROVED_TARGET_BINARY);
    fs::write(&fast_stub, "#!/bin/sh\nexit 0\n").expect("write the fast stub executable");
    fs::set_permissions(&fast_stub, fs::Permissions::from_mode(0o755))
        .expect("make the fast stub executable");
    let fast_install = sqr317_prepare_isolated_install(
        &acceptance_root,
        &fast_source,
        SQR317_APPROVED_TARGET_BINARY,
    )
    .expect("prepare the fast isolated installation");

    // One invocation with no text contract: a historical `upgrade --check`
    // that must exit 0 under the `NoWrites` policy.
    let single = vec![
        sqr317_dispatch(
            Sqr317InstallState::OldBinary,
            Sqr317Invocation::Check,
            context,
        )
        .expect("a historical check invocation must be scheduled"),
    ];

    let control = sqr317_execute_plan(
        &fast_install,
        &acceptance_root.join("work-control"),
        &acceptance_root.join("home-control"),
        &acceptance_root.join("tmp-control"),
        &acceptance_root.join("captures-control"),
        SQR317_CONTROL_PLATFORM,
        &[],
        &single,
        Instant::now() + SQR317_SAMPLE_BUDGET,
    )
    .unwrap_or_else(|error| {
        panic!("the control invocation must complete and be accepted inside the budget: {error:?}")
    });
    assert_eq!(
        control.len(),
        1,
        "the control run must accept exactly one measured observation"
    );
    assert_eq!(
        control[0].outcome,
        Sqr317RunOutcome::Exited { code: 0 },
        "the control invocation must complete successfully inside the budget"
    );

    let armed_capture = acceptance_root.join("captures-armed");
    let armed = {
        let _budget = Sqr317DeterministicBudget::exhaust_only_at(SQR317_FINAL_ACCEPTANCE_PHASE);
        sqr317_execute_plan(
            &fast_install,
            &acceptance_root.join("work-armed"),
            &acceptance_root.join("home-armed"),
            &acceptance_root.join("tmp-armed"),
            &armed_capture,
            SQR317_CONTROL_PLATFORM,
            &[],
            &single,
            Instant::now() + SQR317_SAMPLE_BUDGET,
        )
    };
    match armed {
        Err(Sqr317PlanError::Blocked(reason)) => assert!(
            reason.contains("before the sample could be accepted"),
            "the FINAL acceptance boundary must reject the sample: {reason}"
        ),
        Err(other) => panic!("the final acceptance boundary must block, not violate: {other:?}"),
        Ok(_) => panic!("the final acceptance boundary must reject an over-budget sample"),
    }
    assert!(
        armed_capture.join("stdout.txt").exists(),
        "the armed run must still have executed the invocation before the final acceptance \
         boundary rejected it"
    );
}

#[cfg(unix)]
#[test]
fn sqr317_snapshots_fail_closed_and_designate_nothing() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path().join("root");
    fs::create_dir_all(root.join("nested")).expect("create dirs");
    fs::write(root.join("file.txt"), b"payload").expect("write file");
    fs::write(root.join("nested").join("deep.txt"), b"deep").expect("write nested file");

    let before = snapshot_tree(&root).expect("snapshot must succeed");
    assert!(before.contains_key(Path::new("file.txt")));
    assert!(before.contains_key(Path::new("nested/deep.txt")));

    // A missing root is an ERROR, never an empty snapshot.
    assert!(
        snapshot_tree(&root.join("absent")).is_err(),
        "an unreadable directory must fail the snapshot closed"
    );

    // P1-09: no path inside any measured root is designated as non-evidence.
    assert!(
        SQR317_DESIGNATED_CAPTURE_PATHS.is_empty(),
        "the only designated non-evidence paths are outside the measured roots: \
         {SQR317_DESIGNATED_CAPTURE_PATHS:?}"
    );

    fs::create_dir_all(root.join("capture")).expect("create capture dir");
    fs::write(root.join("capture").join("stdout.txt"), b"noise").expect("write capture");
    fs::write(root.join("file.txt"), b"changed").expect("modify file");

    let after = snapshot_tree(&root).expect("snapshot must succeed");
    let changed = sqr317_changed_paths(&before, &after, SQR317_DESIGNATED_CAPTURE_PATHS);
    assert_eq!(
        changed,
        vec![
            "created: capture".to_string(),
            "created: capture/stdout.txt".to_string(),
            "modified: file.txt".to_string(),
        ],
        "every change inside a measured root must be reported: {changed:?}"
    );
}

#[cfg(unix)]
#[test]
fn sqr317_copy_helper_fails_closed() {
    let dir = tempdir().expect("tempdir");
    let source = dir.path().join("source");
    fs::create_dir_all(source.join("nested")).expect("create source");
    fs::write(source.join("file.txt"), b"payload").expect("write file");
    fs::write(source.join("nested").join("deep.txt"), b"deep").expect("write nested");

    let destination = dir.path().join("destination");
    sqr317_copy_tree(&source, &destination).expect("copy must succeed");
    assert_eq!(
        fs::read(destination.join("nested").join("deep.txt")).expect("read copy"),
        b"deep"
    );

    assert!(
        sqr317_copy_tree(&dir.path().join("absent"), &dir.path().join("other")).is_err(),
        "copying an unreadable source must fail closed"
    );
}

/// Deterministic end-to-end measurement of the refusal / check / help
/// surfaces against an ISOLATED installation of this build.
///
/// Baselines are established before the first measured command, the command
/// outcomes are asserted inside the measurement loop, and the isolated
/// installation, the working directory and the identity root are compared
/// after every case with NO exclusion at all.
#[cfg(unix)]
#[test]
fn sqr317_refusal_leaves_an_empty_change_set() {
    let scratch = tempdir().expect("isolated rehearsal root");

    // An isolated install directory holding ONLY the approved executable, so
    // the copy is a genuine non-official installation of this build.
    let source_install = scratch.path().join("source-install");
    fs::create_dir_all(&source_install).expect("create source install");
    fs::copy(
        super::gc14::libra_bin(),
        source_install.join(SQR317_APPROVED_TARGET_BINARY),
    )
    .expect("stage the approved executable");

    let install = sqr317_prepare_isolated_install(
        scratch.path(),
        &source_install,
        SQR317_APPROVED_TARGET_BINARY,
    )
    .expect("prepare the isolated installation");
    assert_eq!(
        install.binary,
        install
            .dir
            .canonicalize()
            .expect("canonical install")
            .join(SQR317_APPROVED_TARGET_BINARY),
        "the executed executable must resolve inside the isolated installation"
    );

    let work = scratch.path().join("work");
    let home = scratch.path().join("home");
    let tmp = scratch.path().join("tmp");
    // P1-09: captures live OUTSIDE every measured root.
    let capture = scratch.path().join("captures");

    let host = Sqr317Host::current();
    let host_platform = host
        .platform
        .map(|platform| platform.as_str().to_string())
        .unwrap_or_default();
    let observed = sqr317_observe_install_state(&install, &host_platform)
        .expect("inspect the isolated installation");
    assert_eq!(
        observed,
        Sqr317ObservedState::MarkerAbsent,
        "a staged dev binary must carry no official install marker"
    );
    sqr317_validate_declared_state(Sqr317InstallState::NoMarker, observed)
        .expect("the declared state must match the isolated sample");

    assert!(sqr317_affirmative_install_permitted(observed));
    let context = Sqr317DispatchContext {
        eligibility: Sqr317RefusalEligibility::RefusalEligible,
        host,
    };
    let plan = sqr317_invocation_plan(Sqr317InstallState::NoMarker, context);
    assert_eq!(
        plan.len(),
        3,
        "check, refusal and help must all be measured"
    );

    let observations = sqr317_execute_plan(
        &install,
        &work,
        &home,
        &tmp,
        &capture,
        &host_platform,
        &[("LIBRA_TEST", "1"), ("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        &plan,
        // P1-10: ONE cumulative 30-second sample deadline.
        Instant::now() + SQR317_SAMPLE_BUDGET,
    )
    .unwrap_or_else(|error| panic!("the deterministic rehearsal failed: {error:?}"));

    assert_eq!(observations.len(), 3);
    for observation in &observations {
        assert_eq!(
            observation.connections, 0,
            "`{}` must issue zero upgrade network requests",
            observation.label
        );
        assert!(
            observation.changed_install.is_empty()
                && observation.changed_work.is_empty()
                && observation.changed_home.is_empty(),
            "`{}` must leave an empty change set: {:?}",
            observation.label,
            observation.changed_paths_for_message()
        );
    }
    assert!(
        observations
            .iter()
            .any(|observation| observation.label == "upgrade --yes"
                && observation.rendered.contains(SQR317_REFUSAL_CODE)),
        "the refusal must publish the stable code"
    );
}

// ───────────────────── SQR-317 real signed-artifact rehearsal ────────────────

/// One runnable sample prepared for measurement.
///
/// Round 4 (P1-10): preparation itself is inside the cumulative sample budget,
/// so a slow fingerprint / copy / classification phase can no longer leave the
/// full execution allowance available.
struct Sqr317PreparedSample {
    protected_baseline: BTreeMap<PathBuf, FileSample>,
    install: Sqr317IsolatedInstall,
    plan: Vec<Sqr317Expectation>,
}

/// Prepare one runnable sample under the cumulative sample deadline.
///
/// Every phase boundary re-checks the deadline, so preparation can never
/// smuggle an over-budget sample into execution.
fn sqr317_prepare_sample(
    sample: &Sqr317Sample,
    host: Sqr317Host,
    scratch: &Path,
    deadline: Instant,
) -> Result<Sqr317PreparedSample, Sqr317PlanError> {
    let budget = |phase: &str| -> Result<(), Sqr317PlanError> {
        // R4-P2-01: every preparation boundary is phase-tagged, so a
        // deterministic guard can prove WHICH phase consumed the remaining
        // budget instead of only that some earlier check refused.
        if sqr317_deadline_passed_in_phase(deadline, Some(phase)) {
            Err(Sqr317PlanError::Blocked(format!(
                "the cumulative sample budget was exhausted during {phase}"
            )))
        } else {
            Ok(())
        }
    };

    budget("the start of sample preparation")?;

    let protected_baseline =
        snapshot_tree(&sample.install_dir).map_err(Sqr317PlanError::Violation)?;
    budget("protected-directory fingerprinting")?;

    let protected_binary = sqr317_contained_binary(&sample.install_dir, &sample.target_binary)
        .map_err(Sqr317PlanError::Violation)?;
    sqr317_verify_executable(&protected_binary, &sample.sha256, sample.size)
        .map_err(Sqr317PlanError::Violation)?;
    budget("the protected executable digest check")?;

    let install =
        sqr317_prepare_isolated_install(scratch, &sample.install_dir, &sample.target_binary)
            .map_err(Sqr317PlanError::Violation)?;
    budget("isolated installation copying")?;

    if install.sha256 != sample.sha256 {
        return Err(Sqr317PlanError::Violation(format!(
            "the copied executable digest {} does not match the approved {}",
            install.sha256, sample.sha256
        )));
    }
    if install.size != sample.size {
        return Err(Sqr317PlanError::Violation(format!(
            "the copied executable size {} does not match the approved {}",
            install.size, sample.size
        )));
    }
    budget("the copied executable digest check")?;

    let observed = sqr317_observe_install_state(&install, &sample.platform)
        .map_err(Sqr317PlanError::Violation)?;
    sqr317_validate_declared_state(sample.original_install_state, observed)
        .map_err(Sqr317PlanError::Violation)?;
    budget("marker classification")?;

    // P1-04: the affirmative gate follows the PRODUCTION classification.
    let context = Sqr317DispatchContext {
        eligibility: if sqr317_affirmative_install_permitted(observed) {
            Sqr317RefusalEligibility::RefusalEligible
        } else {
            Sqr317RefusalEligibility::Official
        },
        host,
    };
    let plan = sqr317_invocation_plan(sample.original_install_state, context);
    budget("invocation-plan construction")?;

    Ok(Sqr317PreparedSample {
        protected_baseline,
        install,
        plan,
    })
}

/// P1-10: preparation is inside the cumulative sample budget — an exhausted
/// budget must refuse before any preparation side effect.
#[cfg(unix)]
#[test]
fn sqr317_sample_preparation_is_inside_the_cumulative_budget() {
    use libra::internal::upgrade::platform::Platform;

    let scratch = tempdir().expect("isolated rehearsal root");
    let source = scratch.path().join("source-install");
    fs::create_dir_all(&source).expect("create the protected source install");
    fs::write(
        source.join(SQR317_APPROVED_TARGET_BINARY),
        b"approved-bytes",
    )
    .expect("stage the approved executable");
    let digest = hex::encode(sha2::Sha256::digest(b"approved-bytes"));

    let mut sample = sqr317_sample("linux-amd64", Sqr317InstallState::NoMarker);
    sample.install_dir = source.clone();
    sample.sha256 = digest.clone();
    sample.size = 14;
    sample.build_identity = sqr317_current_candidate_identity(&digest);

    let host = Sqr317Host {
        os: "linux",
        arch: "x86_64",
        platform: Some(Platform::LinuxAmd64),
    };

    // An already-exhausted budget must refuse BEFORE any preparation work.
    let refused_scratch = scratch.path().join("prep-refused");
    match sqr317_prepare_sample(
        &sample,
        host,
        &refused_scratch,
        Instant::now() - Duration::from_secs(1),
    ) {
        Err(Sqr317PlanError::Blocked(reason)) => assert!(
            reason.contains("cumulative sample budget"),
            "an exhausted budget must block preparation: {reason}"
        ),
        Err(other) => panic!("an exhausted budget must block preparation: {other:?}"),
        Ok(_) => panic!("an exhausted budget must block preparation"),
    }
    assert!(
        !refused_scratch.join("install").exists(),
        "a refused preparation must not create the isolated installation"
    );

    // A budget that expires DURING preparation must also block.
    let expired_scratch = scratch.path().join("prep-expired");
    match sqr317_prepare_sample(
        &sample,
        host,
        &expired_scratch,
        Instant::now() + Duration::from_nanos(1),
    ) {
        Err(Sqr317PlanError::Blocked(reason)) => assert!(
            reason.contains("cumulative sample budget"),
            "an expired budget must block preparation: {reason}"
        ),
        Err(other) => panic!("an expired budget must block preparation: {other:?}"),
        Ok(_) => panic!("an expired budget must block preparation"),
    }

    // R4-P2-01: DETERMINISTIC phase-boundary controls.
    //
    // The real-clock case above cannot establish WHICH boundary refused: a
    // sub-millisecond deadline is usually already exhausted by the initial
    // pre-check. With the deterministic budget armed for one selected phase,
    // preparation provably BEGINS inside the budget (the initial pre-check and
    // every earlier boundary observe an open budget), that phase consumes the
    // remaining budget, and the NEXT preparation boundary rejects with that
    // phase's specific reason.
    for (phase, scratch_name, isolated_copy_expected) in [
        (
            "protected-directory fingerprinting",
            "prep-phase-fingerprint",
            false,
        ),
        ("isolated installation copying", "prep-phase-copy", true),
    ] {
        let phase_scratch = scratch.path().join(scratch_name);
        let outcome = {
            let _budget = Sqr317DeterministicBudget::exhaust_only_at(phase);
            sqr317_prepare_sample(
                &sample,
                host,
                &phase_scratch,
                Instant::now() + SQR317_SAMPLE_BUDGET,
            )
        };
        match outcome {
            Err(Sqr317PlanError::Blocked(reason)) => {
                assert!(
                    reason.contains(phase),
                    "the rejection must name the selected phase {phase:?}: {reason}"
                );
                assert!(
                    !reason.contains("the start of sample preparation"),
                    "the INITIAL pre-check must never be the rejecting boundary here: {reason}"
                );
            }
            Err(other) => {
                panic!("an exhausted {phase:?} boundary must block preparation: {other:?}")
            }
            Ok(_) => panic!("an exhausted {phase:?} boundary must block preparation"),
        }
        if isolated_copy_expected {
            assert!(
                phase_scratch.join("install").exists(),
                "preparation must have progressed past the initial pre-check and completed the \
                 isolated copy before the {phase:?} boundary rejected"
            );
        }
    }

    // A sufficient budget prepares the sample end to end.
    let ok_scratch = scratch.path().join("prep-ok");
    let prepared = sqr317_prepare_sample(
        &sample,
        host,
        &ok_scratch,
        Instant::now() + SQR317_SAMPLE_BUDGET,
    )
    .unwrap_or_else(|error| panic!("preparation inside the budget must succeed: {error:?}"));
    assert_eq!(prepared.install.sha256, digest);
    assert_eq!(prepared.install.size, 14);
    assert_eq!(
        prepared.plan.len(),
        3,
        "a no-marker sample must prepare the check / refusal / help plan"
    );
    assert!(
        prepared
            .protected_baseline
            .contains_key(Path::new(SQR317_APPROVED_TARGET_BINARY)),
        "the protected baseline must fingerprint the approved executable"
    );
}

/// DEP-SQR-04 rehearsal: measure the real refusal, help, and check surfaces
/// on approved, read-only signed install samples ON THIS NATIVE HOST.
///
/// This group is `#[ignore]`d because it requires `SQR317_INSTALLS` — the
/// protected read-only manifest delivered by DEP-SQR-04. Nothing here is
/// synthesized: a missing manifest, an unverifiable signature, a digest
/// mismatch, or a state this host cannot run is a BLOCKED result, never a
/// pass.
///
/// The test name keeps the original card's `sqr317_real_` selector (R2-P2-01),
/// so `--run-ignored only --test-threads 1 sqr317_real_` still selects it.
/// Release-wide four-platform completeness is enforced separately by
/// [`sqr317_release_matrix_aggregation_is_complete`], which consumes the
/// per-platform evidence this test writes.
#[test]
#[ignore = "requires DEP-SQR-04 signed install samples via SQR317_INSTALLS"]
fn sqr317_real_native_host_install_samples_are_measured() {
    let manifest_path = std::env::var("SQR317_INSTALLS").unwrap_or_else(|_| {
        panic!(
            "SQR317_INSTALLS is unset: DEP-SQR-04 must deliver the protected read-only install \
             manifest before the real-artifact rehearsal can run"
        )
    });
    let evidence_dir_raw = std::env::var("SQR317_EVIDENCE_DIR").unwrap_or_else(|_| {
        panic!(
            "SQR317_EVIDENCE_DIR is unset: the native-host rehearsal must write its measured \
             evidence so the release-wide aggregation can consume it"
        )
    });

    let trust = sqr317_production_trust_keys();
    assert!(
        !trust.is_empty(),
        "the real-artifact rehearsal requires the production trust root"
    );

    // P1-07 / R2-P1-01: the independently approved release input — its schema,
    // sample inventory, root candidate binding and EVERY detached signature are
    // verified against the shipped trust root before anything is executed.
    let approved =
        sqr317_load_approved_release(Path::new(&manifest_path), &trust).unwrap_or_else(|error| {
            panic!("SQR317_INSTALLS is not an approved release input: {error}")
        });
    let run_id = approved.run_id.as_str();
    let candidate_identity = approved.candidate_identity.as_str();
    let samples = &approved.samples;

    // R2-P1-04: validate the evidence destination BEFORE any execution, so a
    // misconfigured operator can never make the harness write into a
    // protected installation — and the rejection is side-effect-free.
    let protected_roots: Vec<PathBuf> = samples
        .iter()
        .map(|sample| sample.install_dir.clone())
        .collect();
    let evidence_root = sqr317_validate_evidence_root(&evidence_dir_raw, &protected_roots)
        .unwrap_or_else(|error| panic!("SQR317_EVIDENCE_DIR is not usable: {error}"));

    let host = Sqr317Host::current();
    let mut blocked: Vec<String> = Vec::new();
    let mut measured = 0usize;
    let mut measured_states: Vec<String> = Vec::new();
    let mut host_platform_name: Option<String> = None;
    let mut invocations: Vec<Sqr317InvocationOutcome> = Vec::new();
    let mut protected_baselines: Vec<(String, PathBuf, BTreeMap<PathBuf, FileSample>)> = Vec::new();

    for sample in samples {
        assert!(
            sample.install_dir.is_absolute(),
            "sample {} install_dir must be absolute",
            sample.id
        );

        if !sqr317_sample_runs_on_host(sample, host) {
            // Another platform's sample is NOT blocked: it is deferred to its
            // own native host, and the aggregate check enforces completeness.
            // Its protected artifact is still bound by digest and size.
            let baseline = snapshot_tree(&sample.install_dir)
                .unwrap_or_else(|error| panic!("sample {}: {error}", sample.id));
            let protected_binary =
                sqr317_contained_binary(&sample.install_dir, &sample.target_binary)
                    .unwrap_or_else(|error| panic!("sample {}: {error}", sample.id));
            sqr317_verify_executable(&protected_binary, &sample.sha256, sample.size)
                .unwrap_or_else(|error| panic!("sample {}: {error}", sample.id));
            protected_baselines.push((sample.id.clone(), sample.install_dir.clone(), baseline));
            continue;
        }
        host_platform_name = Some(sample.platform.clone());

        // P1-10: the cumulative sample deadline starts BEFORE preparation —
        // protected fingerprinting, the protected digest check, copying, the
        // copied digest check, marker classification and plan construction are
        // all inside the budget.
        let deadline = Instant::now() + SQR317_SAMPLE_BUDGET;

        let scratch = tempdir().expect("isolated rehearsal root");
        let prepared = match sqr317_prepare_sample(sample, host, scratch.path(), deadline) {
            Ok(prepared) => prepared,
            Err(Sqr317PlanError::Blocked(reason)) => {
                blocked.push(format!("{}: {reason}", sample.id));
                continue;
            }
            Err(Sqr317PlanError::Violation(reason)) => {
                panic!(
                    "sample {} violated the SQR-317 contract: {reason}",
                    sample.id
                );
            }
        };
        protected_baselines.push((
            sample.id.clone(),
            sample.install_dir.clone(),
            prepared.protected_baseline,
        ));

        let work = scratch.path().join("work");
        let home = scratch.path().join("home");
        let tmp = scratch.path().join("tmp");
        // P1-09: captures live OUTSIDE every measured root.
        let capture = scratch.path().join("captures");

        match sqr317_execute_plan(
            &prepared.install,
            &work,
            &home,
            &tmp,
            &capture,
            &sample.platform,
            &[],
            &prepared.plan,
            // P1-10: the SAME cumulative sample deadline spans preparation and
            // execution, and is re-checked before final acceptance.
            deadline,
        ) {
            Ok(observations) => {
                measured += 1;
                measured_states.push(sample.original_install_state.as_str().to_string());
                // P1-05 / R3-P1-01: the sanitized per-invocation outcomes are
                // RETAINED and explicitly associated with their sample.
                invocations.extend(observations.iter().map(|entry| {
                    entry.sanitized(&sample.id, sample.original_install_state.as_str())
                }));
            }
            Err(Sqr317PlanError::Blocked(reason)) => {
                // Abort the sample immediately; never continue after a timeout
                // or a failed reclamation.
                blocked.push(format!("{}: {reason}", sample.id));
            }
            Err(Sqr317PlanError::Violation(reason)) => {
                panic!(
                    "sample {} violated the SQR-317 contract: {reason}",
                    sample.id
                );
            }
        }
    }

    let Some(host_platform_name) = host_platform_name else {
        panic!("no approved sample is runnable on this native host");
    };

    let receipt_path = sqr317_receipt_path(&evidence_root, &host_platform_name)
        .unwrap_or_else(|error| panic!("cannot derive the evidence receipt path: {error}"));
    let evidence = serde_json::json!({
        "schema_version": SQR317_EVIDENCE_SCHEMA_VERSION,
        "run_id": run_id,
        "candidate_identity": candidate_identity,
        "platform": host_platform_name,
        "states": measured_states,
        "measured": measured,
        "blocked": blocked,
        "invocations": invocations
            .iter()
            .map(|entry| serde_json::json!({
                "sample_id": entry.sample_id,
                "install_state": entry.install_state,
                "label": entry.label,
                "execution": entry.execution,
                "termination": entry.termination,
                "exit_code": entry.exit_code,
                "connections": entry.connections,
                "changed_path_count": entry.changed_path_count,
                "capture_replacements": entry.capture_replacements,
                "eligibility": entry.eligibility,
            }))
            .collect::<Vec<_>>(),
    });
    // R2-P1-04: a fresh, exclusive destination that refuses an existing alias.
    sqr317_write_receipt_exclusive(
        &receipt_path,
        &serde_json::to_vec_pretty(&evidence).expect("serialize evidence"),
    )
    .unwrap_or_else(|error| {
        panic!(
            "cannot write the measured evidence {}: {error}",
            receipt_path.display()
        )
    });

    // R2-P1-04: the final protected-directory fingerprint runs AFTER every
    // harness-owned output write.
    for (id, install_dir, baseline) in &protected_baselines {
        assert_eq!(
            baseline,
            &snapshot_tree(install_dir).unwrap_or_else(|error| panic!("sample {id}: {error}")),
            "sample {id} protected install directory must stay byte-identical"
        );
    }

    assert!(
        blocked.is_empty() && measured > 0,
        "SQR-317 native-host rehearsal is BLOCKED (measured {measured} sample(s)): {blocked:?}"
    );
}

/// Release-wide aggregation: every platform in `Platform::RELEASE_MATRIX`
/// must have native-host evidence from the SAME approved run and candidate,
/// with an exact state inventory, a matching measurement count, complete and
/// successful per-sample invocation evidence and nothing blocked.
///
/// R2-P1-01: the expected run id, candidate identity and sample inventory are
/// loaded from the INDEPENDENTLY APPROVED, signed release manifest
/// (`SQR317_INSTALLS`) — they are never derived from the receipts being
/// evaluated, and the synthetic inventory builder is confined to deterministic
/// unit tests.
#[test]
#[ignore = "requires DEP-SQR-04 per-platform evidence via SQR317_EVIDENCE_DIR"]
fn sqr317_release_matrix_aggregation_is_complete() {
    let manifest_path = std::env::var("SQR317_INSTALLS").unwrap_or_else(|_| {
        panic!(
            "SQR317_INSTALLS is unset: the release-wide aggregation cannot bind to an approved \
             run, candidate and sample inventory without the signed release manifest"
        )
    });
    let evidence_dir = std::env::var("SQR317_EVIDENCE_DIR").unwrap_or_else(|_| {
        panic!(
            "SQR317_EVIDENCE_DIR is unset: the release-wide aggregation cannot run without the \
             per-platform native-host evidence"
        )
    });

    let trust = sqr317_production_trust_keys();
    assert!(
        !trust.is_empty(),
        "the release-wide aggregation requires the production trust root"
    );

    let approved =
        sqr317_load_approved_release(Path::new(&manifest_path), &trust).unwrap_or_else(|error| {
            panic!("SQR317_INSTALLS is not an approved release input: {error}")
        });

    if let Err(problems) = sqr317_aggregate_approved_release(Path::new(&evidence_dir), &approved) {
        panic!("SQR-317 release-wide aggregation is INCOMPLETE: {problems:?}");
    }
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

// ───────────────────── SQR-317 configuration diagnostic ─────────────────────

/// Real-process configuration diagnostic: an old binary meeting a newer
/// global configuration schema keeps `LBR-CONFIG-001` / exit 128 and the
/// published detail keys, and publishes read-only guidance only.
#[cfg(feature = "storage-sqlite")]
#[test]
fn sqr317_config_schema_future_diagnostic_is_read_only() {
    use sea_orm::{ConnectionTrait, Statement};

    let dir = tempdir().expect("tempdir");
    let global_db = dir.path().join("future-global-config.db");
    let latest = libra::internal::db::schema::latest_schema_version_for_role(
        libra::internal::db::DatabaseRole::GlobalConfig,
    )
    .expect("read latest schema version")
    .expect("built-in migrations expose a latest schema version");
    let future = latest + 1;

    tokio::runtime::Runtime::new()
        .expect("fixture runtime")
        .block_on(async {
            let conn = libra::internal::db::create_database_for_role(
                global_db.to_str().expect("utf8 db path"),
                libra::internal::db::DatabaseRole::GlobalConfig,
            )
            .await
            .expect("create global config db");
            let backend = conn.get_database_backend();
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM configuration_schema_versions",
                [],
            ))
            .await
            .expect("clear schema versions");
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO configuration_schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
                [
                    future.into(),
                    "sqr317_future_schema".into(),
                    "2026-07-09T00:00:00Z".into(),
                ],
            ))
            .await
            .expect("insert future schema version");
            conn.close().await.expect("close global config db");
        });

    let output = run_libra_command_with_env(
        &["--json", "cloud", "status"],
        dir.path(),
        &[("LIBRA_CONFIG_GLOBAL_DB", global_db.to_str().unwrap())],
    );
    assert!(!output.status.success());
    assert_eq!(
        output.status.code(),
        Some(128),
        "the configuration diagnostic must terminate with the real OS exit status 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "JSON errors stay on stderr: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let payload: Value = serde_json::from_str(stderr.trim()).expect("JSON error envelope");

    let contract = sqr317_guidance();
    assert_eq!(
        payload["error_code"],
        contract["machine_contract"]["config_schema_future_stable_code"]
            .as_str()
            .expect("config stable code")
    );
    assert_eq!(
        payload["exit_code"],
        contract["machine_contract"]["config_schema_future_exit_code"]
            .as_i64()
            .expect("config exit code")
    );

    let details = payload["details"].as_object().expect("details object");
    let mut actual: Vec<String> = details.keys().cloned().collect();
    actual.sort();
    let mut expected = sqr317_string_list("/machine_contract/config_schema_future_detail_keys");
    expected.sort();
    assert_eq!(
        actual, expected,
        "the configuration diagnostic detail keys must stay field-for-field identical"
    );

    assert_sqr317_read_only("config_schema_future_diagnostic", &stderr);
    let install_command = details["install_command"]
        .as_str()
        .expect("install_command detail stays a string");
    assert_sqr317_read_only("config_schema_future_install_command", install_command);
    assert_eq!(
        install_command,
        libra::utils::client_storage::INSTALL_NEWER_LIBRA_COMMAND,
        "the published install_command detail must be the shared read-only value"
    );

    // Exactly two non-empty string hints — never an empty array and never a
    // silently skipped non-string entry.
    let hints = payload["hints"]
        .as_array()
        .expect("the envelope must carry a hints array");
    assert_eq!(
        hints.len(),
        2,
        "the configuration diagnostic must publish exactly two hints: {payload}"
    );
    let mut parsed: Vec<&str> = Vec::with_capacity(2);
    for (index, hint) in hints.iter().enumerate() {
        let hint = hint
            .as_str()
            .unwrap_or_else(|| panic!("hint {index} must be a string: {payload}"));
        assert!(
            !hint.trim().is_empty(),
            "hint {index} must not be empty: {payload}"
        );
        parsed.push(hint);
    }
    let joined = parsed.join("\n");
    for step in sqr317_string_list("/read_only_steps") {
        assert!(
            joined.contains(step.as_str()),
            "the published hints must still carry the read-only step {step:?}:\n{joined}"
        );
    }
    assert!(
        joined.contains("no install command is published for this state"),
        "the published hints must still state that no install command exists:\n{joined}"
    );
    assert!(
        joined.contains("use --offline or LIBRA_READ_POLICY=offline/local"),
        "the published hints must still carry the offline escape hatch:\n{joined}"
    );

    for hint in parsed {
        let lowered = hint.to_ascii_lowercase();
        for forbidden in sqr317_forbidden() {
            assert!(
                !lowered.contains(&forbidden.to_ascii_lowercase()),
                "a configuration hint must not publish {forbidden:?}: {hint}"
            );
        }
    }
}
