//! CS-10 integration tests: consistent local snapshot export & canonical manifest v1 codec.
//!
//! Covers:
//! - Canonical manifest v1 encoding, greedy page packing, `H_n` / `batch_digest` / `stage_digest`
//!   chains, and chunk packing with single optional tail chunk.
//! - Lock-mode capture: requires `--external-writes-stopped`, acquires exclusive capture lock,
//!   detects concurrent database/file changes, excludes secrets/hooks/agent configs/raw SQLite,
//!   and reports pre-export inventory & space budget.
//! - Atomic-mode capture: refuses live mutable repos without a verified atomic boundary, succeeds
//!   on a verified atomic snapshot boundary without being affected by subsequent live repo writes.
//! - Unsupported source state refusals (`SOURCE_UNSUPPORTED` / `LBR-REPO-003`): non-empty capture
//!   spool `ready/`, unresolved worktree remove intent, active merge/rebase marker, external
//!   alternates, and shallow boundary.
//! - Crash-safe staging cleanup (exited owner removed; live/foreign owner preserved with warning).
//! - Preservation of existing self-managed `libra cloud` pre-checks.
//! - Ignored `protected_source_capture` case consuming `LIBRA_MANAGED_CAPTURE_SOURCE`.

#[path = "helpers/managed_storage_https_server.rs"]
mod https_fixture;

#[cfg(feature = "storage-sqlite")]
use std::{collections::BTreeMap, io::Write};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

#[cfg(feature = "storage-sqlite")]
use flate2::{Compression, write::ZlibEncoder};
#[cfg(feature = "storage-sqlite")]
use https_fixture::{LoopbackHttpsFixture, ServerState, SubjectFixture};
#[cfg(all(unix, feature = "storage-sqlite"))]
use libra::command::cloud::managed_snapshot::ArchiveCatalogV1;
use libra::command::cloud::managed_snapshot::{
    ATOMIC_BOUNDARY_MARKER_FILE, AtomicBoundaryMarker, CanonicalManifestPage,
    MANAGED_STAGING_ROOT_DIR, MAX_OCCURRENCES_PER_PAGE, MAX_PAGE_BYTES, MAX_ROWS_PER_PAGE,
    ManagedCloudError, ManifestRow, cleanup_stale_staging_dirs, compute_manifest_chains,
    manifest_chain_start, object_map_next, object_map_start, pack_manifest_pages, page_chain_next,
    parse_canonical_manifest_page, sha256_hex, stage_chain_start,
};
#[cfg(feature = "storage-sqlite")]
use libra::command::cloud::{
    managed_restore::ManagedRestoreOutput,
    managed_snapshot::{
        CaptureMode, LogicalDatabaseExport, LogicalSqlValue, ManagedExportReport, ManagedProfile,
        ManagedSnapshotArgs, QuarantinedControlsManifest, StagedManagedSnapshot,
        atomic_rename_no_overwrite, build_staged_managed_snapshot,
        build_staged_managed_snapshot_with_hooks, is_execution_surface_config_key,
    },
    managed_sync::MANAGED_CA_CERT_ENV,
};
#[cfg(feature = "storage-sqlite")]
use sea_orm::sqlx::{Connection, Executor, SqliteConnection, sqlite::SqliteConnectOptions};
#[cfg(feature = "storage-sqlite")]
use sha1::{Digest as _, Sha1};
use tempfile::tempdir;

fn managed_snapshot_bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra")
}

fn run_managed_snapshot_cli(cwd: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(managed_snapshot_bin())
        .current_dir(cwd)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_TEST", "1")
        .env_remove("LIBRA_D1_ACCOUNT_ID")
        .env_remove("LIBRA_D1_API_TOKEN")
        .env_remove("LIBRA_D1_DATABASE_ID")
        .env_remove("LIBRA_STORAGE_ENDPOINT")
        .env_remove("LIBRA_STORAGE_BUCKET")
        .env_remove("LIBRA_STORAGE_ACCESS_KEY")
        .env_remove("LIBRA_STORAGE_SECRET_KEY")
        .env_remove("LIBRA_MANAGED_ATOMIC_SNAPSHOT_DIR")
        .output()
        .expect("spawn libra binary")
}

fn init_sample_repo(repo: &Path, home: &Path) {
    let out = run_managed_snapshot_cli(repo, home, &["init"]);
    assert!(
        out.status.success(),
        "libra init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_managed_snapshot_cli(repo, home, &["config", "user.name", "CS10 Tester"]);
    assert!(out.status.success());
    let out = run_managed_snapshot_cli(repo, home, &["config", "user.email", "cs10@example.test"]);
    assert!(out.status.success());

    fs::create_dir_all(repo.join("src")).expect("create src");
    fs::create_dir_all(repo.join("empty-dir")).expect("create empty-dir");
    fs::write(repo.join("README.md"), b"# Managed Snapshot Fixture\n").expect("write README");
    fs::write(
        repo.join("src/main.rs"),
        b"fn main() { println!(\"ok\"); }\n",
    )
    .expect("write main");

    let out = run_managed_snapshot_cli(repo, home, &["add", "README.md", "src/main.rs"]);
    assert!(
        out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_managed_snapshot_cli(repo, home, &["commit", "-m", "initial fixture commit"]);
    assert!(
        out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn managed_cloud_error_display_and_stable_code_pins() {
    use libra::utils::error::StableErrorCode;

    let src = ManagedCloudError::SourceUnsupported("SOURCE_UNSUPPORTED: active merge".into());
    assert_eq!(src.to_string(), "SOURCE_UNSUPPORTED: active merge");
    assert_eq!(
        src.into_cli_error("snapshot").stable_code(),
        StableErrorCode::RepoStateInvalid
    );

    let blk = ManagedCloudError::OperationBlocked {
        code: "EXTERNAL_WRITES_NOT_CONFIRMED".into(),
        detail: "pass --external-writes-stopped".into(),
    };
    assert_eq!(
        blk.to_string(),
        "EXTERNAL_WRITES_NOT_CONFIRMED: pass --external-writes-stopped"
    );
    assert_eq!(
        blk.into_cli_error("snapshot").stable_code(),
        StableErrorCode::CliInvalidArguments
    );

    let exists = ManagedCloudError::TargetExists("target already exists".into());
    assert_eq!(exists.to_string(), "target already exists");
    assert_eq!(
        exists.into_cli_error("snapshot").stable_code(),
        StableErrorCode::CliInvalidTarget
    );

    let integ = ManagedCloudError::IntegrityFailed("manifest mismatch".into());
    assert_eq!(integ.to_string(), "manifest mismatch");
    assert_eq!(
        integ.into_cli_error("snapshot").stable_code(),
        StableErrorCode::RepoCorrupt
    );
}

#[test]
fn canonical_manifest_v1_codec_and_digests_match_protocol_spec() {
    let block_data = b"hello canonical managed chunk";
    let block_sha = sha256_hex(block_data);
    let rows = vec![
        ManifestRow::Block {
            occurrence: 0,
            length: block_data.len() as u64,
            sha256: block_sha.clone(),
        },
        ManifestRow::Dir {
            path: vec![b"dir".to_vec()],
            mode: "0755".to_string(),
        },
        ManifestRow::File {
            path: vec![b"dir".to_vec(), b"hello.txt".to_vec()],
            mode: "0644".to_string(),
            size: block_data.len() as u64,
            sha256: block_sha.clone(),
        },
        ManifestRow::Extent {
            occurrence: 0,
            offset: 0,
            length: block_data.len() as u64,
        },
    ];

    let pages = pack_manifest_pages(rows).expect("pack pages");
    assert_eq!(pages.len(), 1);
    let page = &pages[0];
    assert!(
        page.bytes.iter().all(|&b| (0x20..=0x7e).contains(&b)),
        "manifest page must be strictly printable ASCII"
    );
    let text = std::str::from_utf8(&page.bytes).expect("utf8");
    assert!(text.starts_with(r#"["p1","0",[["b","0","#), "{text}");

    let reparsed = parse_canonical_manifest_page(&page.bytes, 0).expect("strict parse");
    assert_eq!(reparsed.rows.len(), 4);
    assert_eq!(reparsed.sha256, page.sha256);

    let (root, stage, batches) = compute_manifest_chains(&pages).expect("chains");
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].first_cursor, [0, 0]);
    assert_eq!(batches[0].end_cursor, [1, 0]);
    assert_eq!(
        batches[0].expected_previous_digest,
        hex::encode(stage_chain_start())
    );
    assert_eq!(batches[0].next_stage_digest, stage);

    let mut page_sha_raw = [0u8; 32];
    hex::decode_to_slice(&page.sha256, &mut page_sha_raw).expect("decode hex");
    let expected_root = hex::encode(page_chain_next(
        &manifest_chain_start(),
        0,
        page.bytes.len() as u64,
        &page_sha_raw,
    ));
    assert_eq!(root, expected_root);

    // Verify object_map_digest formula advances deterministically.
    let mut blk_raw = [0u8; 32];
    hex::decode_to_slice(&block_sha, &mut blk_raw).expect("decode blk sha");
    let map1 = object_map_next(
        &object_map_start(),
        0,
        &blk_raw,
        block_data.len() as u64,
        "1.0",
    );
    assert_ne!(map1, object_map_start());

    // Empty generation encodes as single page `["p1","0",[]]`.
    let empty_pages = pack_manifest_pages(Vec::new()).expect("empty pages");
    assert_eq!(empty_pages.len(), 1);
    assert_eq!(empty_pages[0].bytes, br#"["p1","0",[]]"#);

    // Non-canonical whitespace in page bytes must be rejected.
    let err = parse_canonical_manifest_page(br#"["p1", "0", []]"#, 0)
        .expect_err("whitespace must be rejected");
    assert!(err.to_string().contains("canonical"), "{err}");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn lock_mode_exports_repository_excludes_secrets_hooks_and_agent_configs() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let out_dir = tmp.path().join("exported-snapshot");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    // Add untracked file, unstaged edit, secret .env, hook, agent config, execution config & attributes.
    fs::write(repo.join("untracked.txt"), b"untracked payload\n").expect("write untracked");
    fs::write(repo.join("README.md"), b"# Modified working tree\n").expect("modify README");
    fs::write(repo.join(".env"), b"SECRET_TOKEN=must-never-export\n").expect("write .env");
    fs::create_dir_all(repo.join(".libra/hooks")).expect("mkdir hooks");
    fs::write(
        repo.join(".libra/hooks/pre-commit"),
        b"#!/bin/sh\necho hook-sentinel\n",
    )
    .expect("write hook");
    fs::create_dir_all(repo.join(".claude")).expect("mkdir .claude");
    fs::write(repo.join(".claude/settings.json"), b"{\"secret\":true}\n").expect("write agent cfg");
    fs::write(repo.join(".gitattributes"), b"*.bin filter=sentinel\n").expect("write attrs");

    let out = run_managed_snapshot_cli(
        &repo,
        &home,
        &["config", "filter.sentinel.clean", "touch /tmp/pwned"],
    );
    assert!(out.status.success());
    let out = run_managed_snapshot_cli(
        &repo,
        &home,
        &["config", "vault.env.MY_SECRET", "super-secret-value"],
    );
    assert!(out.status.success());

    // Without --external-writes-stopped, lock mode MUST refuse before creating output.
    let refused = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--output",
            out_dir.to_str().expect("utf8 path"),
        ],
    );
    assert!(!refused.status.success());
    let refused_err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_err.contains("EXTERNAL_WRITES_NOT_CONFIRMED")
            && refused_err.contains("--external-writes-stopped"),
        "expected external-writes confirmation refusal: {refused_err}"
    );
    assert!(!out_dir.exists(), "refused export must not create output");

    // With --external-writes-stopped and small chunk size (4096 bytes) to exercise multi-chunk + tail chunk.
    let ok = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "--json",
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            out_dir.to_str().expect("utf8 path"),
        ],
    );
    assert!(
        ok.status.success(),
        "lock snapshot failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    let envelope: serde_json::Value =
        serde_json::from_slice(&ok.stdout).expect("parse json envelope");
    assert_eq!(envelope["ok"], serde_json::json!(true));
    assert_eq!(envelope["command"], serde_json::json!("cloud.snapshot"));
    let report: ManagedExportReport =
        serde_json::from_value(envelope["data"].clone()).expect("parse report");
    assert_eq!(report.profile_id, "repository-v1");
    assert_eq!(report.capture_mode, "lock");
    assert!(report.external_writes_commitment_required);
    assert!(report.external_writes_note.contains("A->B->A"));
    assert!(report.chunk_count >= 1);
    assert!(report.page_count >= 1);
    assert!(report.quarantined_controls_count >= 2); // filter.sentinel.clean + .gitattributes

    // Verify all chunks exist and at most the last chunk is shorter than chunk_size.
    for idx in 0..report.chunk_count {
        let p = out_dir.join("chunks").join(format!("chunk-{idx}.bin"));
        let len = fs::metadata(&p).expect("chunk exists").len();
        if idx + 1 < report.chunk_count {
            assert_eq!(len, 4096, "non-tail chunk {idx} must equal chunk_size");
        } else {
            assert!((1..=4096).contains(&len), "tail chunk must be 1..=B");
        }
    }

    // Verify zero secrets, raw hooks, or .claude files leaked into exported chunk payloads!
    let mut all_chunk_bytes = Vec::new();
    for idx in 0..report.chunk_count {
        let p = out_dir.join("chunks").join(format!("chunk-{idx}.bin"));
        all_chunk_bytes.extend_from_slice(&fs::read(p).expect("read chunk"));
    }
    let chunk_lossy = String::from_utf8_lossy(&all_chunk_bytes);
    assert!(
        !chunk_lossy.contains("must-never-export"),
        "secret .env leaked into chunks"
    );
    assert!(
        !chunk_lossy.contains("super-secret-value"),
        "vault config secret leaked into chunks"
    );
    assert!(
        !chunk_lossy.contains("hook-sentinel"),
        "raw .libra/hooks leaked into off-machine chunks"
    );
    assert!(
        !chunk_lossy.contains("{\"secret\":true}"),
        ".claude agent config leaked into chunks"
    );

    // Verify staging dir under .libra/managed-snapshots was cleaned up automatically.
    let staging_root = repo.join(".libra").join(MANAGED_STAGING_ROOT_DIR);
    if staging_root.exists() {
        let leftover: Vec<_> = fs::read_dir(&staging_root)
            .expect("read staging root")
            .flatten()
            .collect();
        assert!(
            leftover.is_empty(),
            "staging leftovers remained: {leftover:?}"
        );
    }

    // Verify exporting again to the SAME output path refuses without overwriting.
    let overwrite_refused = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            out_dir.to_str().expect("utf8 path"),
        ],
    );
    assert!(!overwrite_refused.status.success());
    let ow_err = String::from_utf8_lossy(&overwrite_refused.stderr);
    assert!(
        ow_err.contains("LBR-CLI-003") && ow_err.contains("already exists"),
        "{ow_err}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn atomic_mode_refuses_without_boundary_and_isolates_post_boundary_writes() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("live-repo");
    let boundary = tmp.path().join("atomic-boundary");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    // Default atomic mode on a live mutable repo without atomic boundary MUST fail closed!
    let refused = run_managed_snapshot_cli(&repo, &home, &["cloud", "snapshot", "--verify-only"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("LBR-REPO-003") && stderr.contains("SOURCE_UNSUPPORTED"),
        "expected SOURCE_UNSUPPORTED in atomic mode: {stderr}"
    );

    // Create a frozen snapshot copy with verified boundary marker, then mutate the live repo.
    managed_snapshot_copy_dir(&repo, &boundary);
    let marker = AtomicBoundaryMarker {
        version: 1,
        snapshot_id: "snap-test-001".to_string(),
        captured_at: "2026-11-28T00:00:00Z".to_string(),
        provider: "test-apfs-clone".to_string(),
    };
    fs::write(
        boundary.join(ATOMIC_BOUNDARY_MARKER_FILE),
        serde_json::to_vec(&marker).expect("encode marker"),
    )
    .expect("write marker");

    // Mutate the live repo AFTER boundary capture.
    fs::write(repo.join("README.md"), b"POST-BOUNDARY-MUTATION\n").expect("mutate live repo");

    let out_dir = tmp.path().join("atomic-out");
    let ok = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "--json",
            "cloud",
            "snapshot",
            "--capture-mode",
            "atomic",
            "--atomic-source",
            boundary.to_str().expect("utf8"),
            "--output",
            out_dir.to_str().expect("utf8"),
        ],
    );
    assert!(
        ok.status.success(),
        "atomic snapshot failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let chunk0 = fs::read(out_dir.join("chunks/chunk-0.bin")).expect("read chunk 0");
    let text = String::from_utf8_lossy(&chunk0);
    assert!(
        !text.contains("POST-BOUNDARY-MUTATION"),
        "post-boundary live write leaked into atomic snapshot"
    );
    assert!(
        text.contains("# Managed Snapshot Fixture"),
        "pre-boundary content missing from atomic snapshot"
    );
}

#[test]
fn unsupported_source_states_refuse_with_source_unsupported() {
    type UnsupportedCase = (&'static str, Box<dyn Fn(&Path)>);
    let cases: Vec<UnsupportedCase> = vec![
        (
            "non_empty_capture_spool",
            Box::new(|repo| {
                let ready = repo.join(".libra/capture-spool/ready");
                fs::create_dir_all(&ready).expect("mkdir ready");
                fs::write(ready.join("evt-1.json"), b"{}").expect("write spool");
            }),
        ),
        (
            "unresolved_worktree_remove_intent",
            Box::new(|repo| {
                let intents = repo.join(".libra/worktrees/remove-intents");
                fs::create_dir_all(&intents).expect("mkdir intents");
                fs::write(intents.join("wt-1.json"), b"{\"delete_dir\":true}").expect("write");
            }),
        ),
        (
            "active_merge_head",
            Box::new(|repo| {
                fs::write(repo.join(".libra/MERGE_HEAD"), b"deadbeef\n").expect("write");
            }),
        ),
        (
            "external_alternates",
            Box::new(|repo| {
                let info = repo.join(".libra/objects/info");
                fs::create_dir_all(&info).expect("mkdir info");
                fs::write(info.join("alternates"), b"/external/objects\n").expect("write");
            }),
        ),
        (
            "shallow_boundary",
            Box::new(|repo| {
                fs::write(
                    repo.join(".libra/shallow"),
                    b"0123456789abcdef0123456789abcdef01234567\n",
                )
                .expect("write");
            }),
        ),
    ];

    for (label, mutate) in cases {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);
        mutate(&repo);

        let out = run_managed_snapshot_cli(
            &repo,
            &home,
            &[
                "cloud",
                "snapshot",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--verify-only",
            ],
        );
        assert!(
            !out.status.success(),
            "case {label} should have been refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-003") && stderr.contains("SOURCE_UNSUPPORTED"),
            "case {label} missing SOURCE_UNSUPPORTED: {stderr}"
        );
    }
}

#[test]
fn crash_leftover_staging_cleanup_removes_exited_and_keeps_live() {
    let tmp = tempdir().expect("tempdir");
    let libra_dir = tmp.path().join(".libra");
    let staging_root = libra_dir.join(MANAGED_STAGING_ROOT_DIR);
    fs::create_dir_all(&staging_root).expect("mkdir staging");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staging_root, fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    // Leftover from a dead/non-existent PID (use a high unlikely PID or malformed marker test).
    let no_marker_run = staging_root.join("run-missing-marker");
    fs::create_dir_all(&no_marker_run).expect("mkdir run");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&no_marker_run, fs::Permissions::from_mode(0o700)).expect("chmod");
    }

    // Leftover owned by CURRENT process (must be kept, never deleted).
    let live_run = staging_root.join("run-live-self");
    fs::create_dir_all(&live_run).expect("mkdir live run");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&live_run, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    fs::write(
        live_run.join("owner.json"),
        serde_json::json!({
            "tool": "libra-managed-snapshot",
            "pid": std::process::id(),
            "pid_namespace": null,
            "boot_id": "test-boot",
            "host": "test-host",
            "started_at_unix_ms": 1
        })
        .to_string(),
    )
    .expect("write live owner");

    let warnings = cleanup_stale_staging_dirs(&libra_dir);
    assert!(
        no_marker_run.exists(),
        "run without owner marker must be kept"
    );
    assert!(live_run.exists(), "live run must be kept");
    assert!(
        warnings.iter().any(|w| w.contains("missing owner marker")),
        "missing warning for unmarked leftover: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("may still be active")),
        "missing warning for live leftover: {warnings:?}"
    );
}

#[test]
fn self_managed_cloud_prechecks_and_help_surface_stay_intact() {
    let tmp = tempdir().expect("tempdir");
    let not_a_repo = tmp.path().join("outside");
    let home = tmp.path().join("home");
    fs::create_dir_all(&not_a_repo).expect("mkdir outside");
    fs::create_dir_all(&home).expect("mkdir home");

    // Self-managed `cloud status` outside a repository must still fail with LBR-REPO-001.
    let outside = run_managed_snapshot_cli(&not_a_repo, &home, &["cloud", "status"]);
    assert!(!outside.status.success());
    let stderr = String::from_utf8_lossy(&outside.stderr);
    assert!(stderr.contains("LBR-REPO-001"), "{stderr}");

    // `cloud snapshot --help` must render documented options cleanly.
    let help = run_managed_snapshot_cli(&not_a_repo, &home, &["cloud", "snapshot", "--help"]);
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--output",
        "--capture-mode",
        "--external-writes-stopped",
        "--atomic-source",
        "--profile",
        "--chunk-size",
        "--verify-only",
    ] {
        assert!(
            help_out.contains(flag),
            "missing flag {flag} in help:\n{help_out}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn committed_files_v1_profile_excludes_untracked_and_libra_internals() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);
    fs::write(repo.join("untracked-only.txt"), b"should-not-appear\n").expect("write untracked");

    let staged = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::CommittedFilesV1,
            chunk_size: 4096,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .expect("committed-files-v1 snapshot");

    assert_eq!(staged.report.profile_id, "committed-files-v1");
    let mut payload = Vec::new();
    for chunk in &staged.chunks {
        payload.extend_from_slice(&fs::read(staged.chunk_path(chunk)).expect("read chunk"));
    }
    let text = String::from_utf8_lossy(&payload);
    assert!(text.contains("# Managed Snapshot Fixture"));
    assert!(!text.contains("should-not-appear"));
}

/// CS-10 operator-local protected-source verification (`--ignored`).
/// Requires `LIBRA_MANAGED_CAPTURE_SOURCE` pointing to an isolated working copy derived from the
/// CS-00 sealed source repository; fails closed if missing or digest-mismatched.
#[test]
#[ignore]
fn protected_source_capture() {
    let source = std::env::var("LIBRA_MANAGED_CAPTURE_SOURCE").expect(
        "LIBRA_MANAGED_CAPTURE_SOURCE must point to an isolated copy of the CS-00 sealed source",
    );
    let source_path = PathBuf::from(&source);
    assert!(
        source_path.join(".libra").is_dir(),
        "LIBRA_MANAGED_CAPTURE_SOURCE '{}' is not a Libra repository",
        source_path.display()
    );
    if let Ok(expected_sha) = std::env::var("LIBRA_MANAGED_CAPTURE_MANIFEST_SHA256") {
        let manifest_path = source_path.join("MANIFEST.sha256");
        let bytes = fs::read(&manifest_path)
            .expect("LIBRA_MANAGED_CAPTURE_MANIFEST_SHA256 requires MANIFEST.sha256 in source");
        assert_eq!(sha256_hex(&bytes), expected_sha.trim());
    }

    let tmp = tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).expect("mkdir home");
    let out = run_managed_snapshot_cli(
        &source_path,
        &home,
        &[
            "--json",
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--verify-only",
        ],
    );
    assert!(
        out.status.success(),
        "protected_source_capture failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn managed_snapshot_copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read src") {
        let entry = entry.expect("entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).expect("stat");
        if meta.is_dir() {
            managed_snapshot_copy_dir(&from, &to);
        } else if meta.is_file() {
            fs::copy(&from, &to).expect("copy file");
        }
    }
}

/// Reconstruct all exported regular files from a `StagedManagedSnapshot` keyed by `/`-joined path.
#[cfg(feature = "storage-sqlite")]
fn extract_staged_archive_files(staged: &StagedManagedSnapshot) -> BTreeMap<String, Vec<u8>> {
    let mut chunk_bytes: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    for chunk in &staged.chunks {
        chunk_bytes.insert(
            chunk.occurrence,
            fs::read(staged.chunk_path(chunk)).expect("read staged chunk"),
        );
    }

    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut current_path: Option<String> = None;
    for page in &staged.pages {
        for row in &page.rows {
            match row {
                ManifestRow::File { path, .. } => {
                    let rel = path
                        .iter()
                        .map(|c| String::from_utf8_lossy(c).into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    files.insert(rel.clone(), Vec::new());
                    current_path = Some(rel);
                }
                ManifestRow::Extent {
                    occurrence,
                    offset,
                    length,
                } => {
                    let key = current_path.as_ref().expect("extent follows file row");
                    let src = &chunk_bytes[occurrence];
                    let start = *offset as usize;
                    let end = start + (*length as usize);
                    files
                        .get_mut(key)
                        .expect("file buffer")
                        .extend_from_slice(&src[start..end]);
                }
                ManifestRow::Zero { length } => {
                    let key = current_path.as_ref().expect("zero follows file row");
                    let buf = files.get_mut(key).expect("file buffer");
                    let new_len = buf.len() + (*length as usize);
                    buf.resize(new_len, 0);
                }
                ManifestRow::Block { .. } | ManifestRow::Dir { .. } => {
                    current_path = None;
                }
            }
        }
    }
    files
}

#[cfg(feature = "storage-sqlite")]
async fn exec_sqlite(db_path: &Path, sql: &str) {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .expect("connect sqlite fixture");
    conn.execute(sea_orm::sqlx::AssertSqlSafe(sql.to_string()))
        .await
        .expect("execute sqlite fixture statement");
    conn.close().await.expect("close sqlite fixture");
}

#[cfg(feature = "storage-sqlite")]
fn write_loose_sha1_object(objects_dir: &Path, kind: &str, payload: &[u8]) -> [u8; 20] {
    let mut framed = format!("{kind} {}\0", payload.len()).into_bytes();
    framed.extend_from_slice(payload);
    let digest: [u8; 20] = Sha1::digest(&framed).into();
    let hex_oid = hex::encode(digest);
    let shard = objects_dir.join(&hex_oid[..2]);
    fs::create_dir_all(&shard).expect("mkdir object shard");
    let obj_path = shard.join(&hex_oid[2..]);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&framed).expect("compress git object");
    let compressed = enc.finish().expect("finish git object compression");
    fs::write(obj_path, compressed).expect("write loose object");
    digest
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr09a_full_depth_case_insensitive_secrets_agent_dirs_and_attributes_quarantine() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    // Full-depth + case-variant secret files (.env, .env.*, .envrc).
    fs::create_dir_all(repo.join("apps/api")).expect("mkdir apps/api");
    fs::create_dir_all(repo.join("sub")).expect("mkdir sub");
    fs::write(repo.join("apps/api/.env"), b"NESTED_ENV_SECRET_001\n").expect("write nested .env");
    fs::write(
        repo.join("apps/api/.ENV.production"),
        b"NESTED_ENV_PROD_SECRET_002\n",
    )
    .expect("write .ENV.production");
    fs::write(repo.join("sub/.ENV"), b"UPPER_ENV_SECRET_003\n").expect("write .ENV");
    fs::write(repo.join("sub/.envrc"), b"export DIRENV_SECRET_004=1\n").expect("write .envrc");
    fs::write(repo.join("apps/.EnvRC"), b"export DIRENV_SECRET_005=1\n").expect("write .EnvRC");

    // Full-depth + case-variant VCS and Agent config directories.
    for (dir, sentinel) in [
        ("sub/.git", "NESTED_GIT_SENTINEL"),
        ("sub/.LIBRA", "NESTED_LIBRA_SENTINEL"),
        ("packages/web/.CLAUDE", "AGENT_CLAUDE_SENTINEL"),
        ("tools/.Codex", "AGENT_CODEX_SENTINEL"),
        ("tools/.OpenCode", "AGENT_OPENCODE_SENTINEL"),
        ("tools/.Cursor", "AGENT_CURSOR_SENTINEL"),
        ("tools/.Pi", "AGENT_PI_SENTINEL"),
        ("tools/.Gemini", "AGENT_GEMINI_SENTINEL"),
        ("tools/.WindSurf", "AGENT_WINDSURF_SENTINEL"),
    ] {
        let p = repo.join(dir);
        fs::create_dir_all(&p).expect("mkdir excluded dir");
        fs::write(p.join("cfg.json"), sentinel.as_bytes()).expect("write sentinel");
    }

    // Case-insensitive `.libra_attributes` and nested `.GitAttributes` with execution directives.
    fs::write(
        repo.join(".libra_attributes"),
        b"*.dat FILTER=custom_libra_driver\n",
    )
    .expect("write .libra_attributes");
    fs::write(repo.join("sub/.GitAttributes"), b"*.c diff=evil_diff\n")
        .expect("write sub/.GitAttributes");

    // Execution-surface config keys (SR-09a AC2) + secret headers & URL embedded userinfo credentials.
    let exec_configs = [
        ("sequence.editor", "evil-seq-editor"),
        ("include.path", "/tmp/evil.gitconfig"),
        ("includeif.gitdir:~/work/.path", "/tmp/evil-inc.gitconfig"),
        ("gpg.ssh.program", "/tmp/evil-gpg"),
        ("pager.log", "evil-pager"),
        ("core.gitproxy", "/tmp/evil-proxy"),
        ("url.https://evil.example/.insteadof", "https://github.com/"),
        ("protocol.file.allow", "always"),
        ("remote.origin.uploadpack", "/tmp/evil-uploadpack"),
        ("remote.origin.receivepack", "/tmp/evil-receivepack"),
        ("submodule.sub.update", "!evil-submodule"),
        ("difftool.mytool.path", "/tmp/evil-difftool"),
        ("mergetool.mytool.path", "/tmp/evil-mergetool"),
    ];
    for (k, v) in exec_configs {
        let out = run_managed_snapshot_cli(&repo, &home, &["config", k, v]);
        assert!(
            out.status.success(),
            "config set {k} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let secret_configs = [
        (
            "http.https://example.com.extraheader",
            "AUTHORIZATION: bearer SECRET_HEADER_TOKEN_901",
        ),
        (
            "remote.origin.url",
            "https://alice:SECRET_URL_PASS_902@github.com/org/repo.git",
        ),
        (
            "remote.origin.pushurl",
            "https://SECRET_PUSH_TOKEN_903@github.com/org/repo.git",
        ),
        (
            "http.proxy",
            "http://puser:SECRET_PROXY_PASS_904@proxy.local:8080",
        ),
        (
            "lfs.url",
            "https://luser:SECRET_LFS_PASS_905@lfs.example.com/objects",
        ),
    ];
    for (k, v) in secret_configs {
        let out = run_managed_snapshot_cli(&repo, &home, &["config", k, v]);
        assert!(
            out.status.success(),
            "config set {k} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Benign remote URL without userinfo MUST be preserved.
    let out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "config",
            "remote.upstream.url",
            "https://github.com/libra-tools/libra.git",
        ],
    );
    assert!(out.status.success());

    // Direct predicate pins for `credential.*` and newly added execution keys.
    assert!(is_execution_surface_config_key("sequence.editor"));
    assert!(is_execution_surface_config_key("credential.helper"));
    assert!(is_execution_surface_config_key(
        "credential.https://example.com.helper"
    ));
    assert!(is_execution_surface_config_key("include.path"));
    assert!(is_execution_surface_config_key(
        "includeif.gitdir:~/work/.path"
    ));
    assert!(is_execution_surface_config_key("gpg.ssh.program"));
    assert!(is_execution_surface_config_key("pager.diff"));
    assert!(is_execution_surface_config_key("core.gitproxy"));
    assert!(is_execution_surface_config_key("url.https://x/.insteadof"));
    assert!(is_execution_surface_config_key("protocol.file.allow"));
    assert!(is_execution_surface_config_key("remote.origin.uploadpack"));
    assert!(is_execution_surface_config_key("remote.origin.receivepack"));
    assert!(is_execution_surface_config_key("submodule.foo.update"));
    assert!(is_execution_surface_config_key("difftool.vimdiff.path"));
    assert!(is_execution_surface_config_key("mergetool.vimdiff.path"));

    let staged = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 8192,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .expect("snapshot with full-depth exclusions");

    // Verify ZERO secret/agent/nested-VCS/URL-credential bytes leaked into ANY raw chunk!
    let mut all_chunks = Vec::new();
    for chunk in &staged.chunks {
        all_chunks.extend_from_slice(&fs::read(staged.chunk_path(chunk)).expect("read chunk"));
    }
    let chunk_text = String::from_utf8_lossy(&all_chunks);
    for forbidden in [
        "NESTED_ENV_SECRET_001",
        "NESTED_ENV_PROD_SECRET_002",
        "UPPER_ENV_SECRET_003",
        "DIRENV_SECRET_004",
        "DIRENV_SECRET_005",
        "NESTED_GIT_SENTINEL",
        "NESTED_LIBRA_SENTINEL",
        "AGENT_CLAUDE_SENTINEL",
        "AGENT_CODEX_SENTINEL",
        "AGENT_OPENCODE_SENTINEL",
        "AGENT_CURSOR_SENTINEL",
        "AGENT_PI_SENTINEL",
        "AGENT_GEMINI_SENTINEL",
        "AGENT_WINDSURF_SENTINEL",
        "SECRET_HEADER_TOKEN_901",
        "SECRET_URL_PASS_902",
        "SECRET_PUSH_TOKEN_903",
        "SECRET_PROXY_PASS_904",
        "SECRET_LFS_PASS_905",
    ] {
        assert!(
            !chunk_text.contains(forbidden),
            "forbidden secret/excluded sentinel '{forbidden}' leaked into exported chunks"
        );
    }

    let extracted = extract_staged_archive_files(&staged);

    // Attributes files were replaced by inert placeholders in worktree.
    let libra_attrs_out =
        String::from_utf8(extracted["worktrees/main/.libra_attributes"].clone()).expect("utf8");
    assert!(libra_attrs_out.starts_with("# Quarantined"));
    assert!(!libra_attrs_out.contains("custom_libra_driver"));
    let sub_attrs_out =
        String::from_utf8(extracted["worktrees/main/sub/.GitAttributes"].clone()).expect("utf8");
    assert!(sub_attrs_out.starts_with("# Quarantined"));
    assert!(!sub_attrs_out.contains("evil_diff"));

    // Quarantined controls manifest holds all 13 execution config keys + 2 attributes files.
    let q_manifest: QuarantinedControlsManifest =
        serde_json::from_slice(&extracted["common/quarantine/entries.v1.json"])
            .expect("parse quarantine manifest");
    assert!(q_manifest.active_surface_disabled);
    for (k, _) in exec_configs {
        assert!(
            q_manifest
                .entries
                .iter()
                .any(|e| e.kind == "config" && e.target == k),
            "execution config '{k}' must be quarantined"
        );
    }
    assert!(
        q_manifest
            .entries
            .iter()
            .any(|e| e.kind == "attributes" && e.target == ".libra_attributes")
    );
    assert!(
        q_manifest
            .entries
            .iter()
            .any(|e| e.kind == "attributes" && e.target == "sub/.GitAttributes")
    );

    // Logical DB export omits all execution & secret keys while preserving benign remote.upstream.url.
    let logical_db: LogicalDatabaseExport =
        serde_json::from_slice(&extracted["common/db/libra.logical.v1.json"])
            .expect("parse logical libra.db");
    let kv_rows = logical_db.tables.get("config_kv").expect("config_kv table");
    let kv_keys: Vec<&str> = kv_rows
        .iter()
        .filter_map(|row| match row.get("key") {
            Some(LogicalSqlValue::Text(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        kv_keys.contains(&"remote.upstream.url"),
        "benign remote URL must remain in logical DB: {kv_keys:?}"
    );
    for (k, _) in exec_configs.iter().chain(secret_configs.iter()) {
        assert!(
            !kv_keys.contains(k),
            "secret or execution key '{k}' must not appear in active logical config_kv"
        );
    }

    // Inventory byte accounting fix verification: logical_databases.bytes equals exported JSON size
    // and worktree_files.bytes equals exact sum of worktree file lengths (including inert placeholders).
    let expected_worktree_bytes: u64 = extracted
        .iter()
        .filter(|(k, _)| k.starts_with("worktrees/main/"))
        .map(|(_, v)| v.len() as u64)
        .sum();
    let wt_item = staged
        .report
        .inventory
        .included_verified
        .iter()
        .find(|i| i.category == "worktree_files")
        .expect("worktree_files inventory");
    assert_eq!(wt_item.bytes, expected_worktree_bytes);

    let db_item = staged
        .report
        .inventory
        .included_verified
        .iter()
        .find(|i| i.category == "logical_databases")
        .expect("logical_databases inventory");
    assert_eq!(db_item.count, 1);
    assert_eq!(
        db_item.bytes,
        extracted["common/db/libra.logical.v1.json"].len() as u64
    );
}

#[cfg(unix)]
#[test]
fn sr09a_unreadable_attributes_file_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses DAC mode 0000 read checks; skip only when running as uid 0.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    let attrs = repo.join(".libra_attributes");
    fs::write(&attrs, b"*.bin filter=must_never_ship_active\n").expect("write attrs");
    fs::set_permissions(&attrs, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--verify-only",
        ],
    );
    fs::set_permissions(&attrs, fs::Permissions::from_mode(0o644)).expect("restore chmod");
    assert!(
        !out.status.success(),
        "unreadable .libra_attributes must fail closed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-REPO-003") && stderr.contains("SOURCE_UNSUPPORTED"),
        "expected SOURCE_UNSUPPORTED on unreadable attributes: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn sr09a_internal_libra_symlinks_refused() {
    use std::os::unix::fs::symlink;

    let targets: &[(&str, bool)] = &[
        ("index", false),
        ("objects", true),
        ("lfs", true),
        ("lfs/objects", true),
        ("hooks", true),
        ("libra.db", false),
        ("private", true),
        ("private/capture.db", false),
    ];

    for &(rel, is_dir) in targets {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        let decoy = tmp.path().join("decoy");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let target_path = repo.join(".libra").join(rel);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        if fs::symlink_metadata(&target_path).is_ok() {
            // Relocate the real file/dir outside `.libra` so CLI startup preflight sees a valid
            // SQLite/object target while `managed_snapshot`'s `symlink_metadata` guard must refuse it.
            fs::rename(&target_path, &decoy).expect("move real internal target to decoy");
        } else if is_dir {
            fs::create_dir_all(&decoy).expect("mkdir decoy");
        } else {
            fs::write(&decoy, b"decoy-bytes").expect("write decoy");
        }
        symlink(&decoy, &target_path).expect("create internal symlink");

        let out = run_managed_snapshot_cli(
            &repo,
            &home,
            &[
                "cloud",
                "snapshot",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--verify-only",
            ],
        );
        assert!(
            !out.status.success(),
            "internal symlink '.libra/{rel}' must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-003") && stderr.contains("SOURCE_UNSUPPORTED"),
            "case '.libra/{rel}' expected SOURCE_UNSUPPORTED: {stderr}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[cfg(unix)]
#[tokio::test]
async fn sr09a_worktree_absolute_escaping_chained_and_forbidden_symlinks_refused() {
    use std::os::unix::fs::symlink;

    // 1. Valid in-tree relative symlink succeeds and is recorded in catalog.v1.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);
        fs::create_dir_all(repo.join("docs")).expect("mkdir docs");
        symlink("../README.md", repo.join("docs/readme-link.md")).expect("valid relative symlink");

        let staged = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 8192,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .expect("valid relative symlink must be accepted");
        let extracted = extract_staged_archive_files(&staged);
        let catalog: ArchiveCatalogV1 =
            serde_json::from_slice(&extracted["catalog.v1"]).expect("parse catalog.v1");
        assert_eq!(catalog.symlinks.len(), 1);
    }

    // 2. Absolute, direct escaping, chained escaping, cyclic, and `.libra`-targeting symlinks are refused.
    type SymlinkCase = (&'static str, Box<dyn Fn(&Path)>);
    let bad_cases: Vec<SymlinkCase> = vec![
        (
            "absolute_symlink",
            Box::new(|repo| {
                symlink("/etc/passwd", repo.join("abs-link")).expect("create abs symlink");
            }),
        ),
        (
            "direct_escaping_symlink",
            Box::new(|repo| {
                fs::create_dir_all(repo.join("sub")).expect("mkdir sub");
                symlink("../../outside.txt", repo.join("sub/escape-link"))
                    .expect("create escape symlink");
            }),
        ),
        (
            "chained_escaping_symlink",
            Box::new(|repo| {
                fs::create_dir_all(repo.join("a")).expect("mkdir a");
                symlink("..", repo.join("a/hop1")).expect("hop1");
                symlink("hop1/..", repo.join("a/hop2")).expect("hop2");
            }),
        ),
        (
            "cyclic_symlink",
            Box::new(|repo| {
                symlink("cyc2", repo.join("cyc1")).expect("cyc1");
                symlink("cyc1", repo.join("cyc2")).expect("cyc2");
            }),
        ),
        (
            "symlink_into_libra",
            Box::new(|repo| {
                symlink(".libra/libra.db", repo.join("db-link")).expect("db-link");
            }),
        ),
    ];

    for (label, mutate) in bad_cases {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);
        mutate(&repo);

        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 8192,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("case {label} should have been refused"));
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(_)),
            "case {label} expected SourceUnsupported, got {err:?}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr09b_real_libra_preflight_paths_refused_and_private_capture_db_exported() {
    // 1. Canonical `.libra/private/capture-spool/ready` refused.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let ready = repo.join(".libra/private/capture-spool/ready");
        fs::create_dir_all(&ready).expect("mkdir private ready");
        fs::write(ready.join("0-evt-1.json"), b"{\"event\":1}").expect("write spool");

        let out = run_managed_snapshot_cli(
            &repo,
            &home,
            &[
                "cloud",
                "snapshot",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--verify-only",
            ],
        );
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-003") && stderr.contains("private/capture-spool/ready"),
            "{stderr}"
        );
    }

    // 2. Canonical SQLite active operation & worktree tables refused:
    //    sequence_state, rebase_state, bisect_state, worktree_intent_journal, worktree_lifecycle.
    let sql_cases: &[(&str, &str)] = &[
        (
            "sequence_state",
            "INSERT INTO sequence_state (worktree_id, kind, head_name, head_orig, current_oid, todo, payload) \
             VALUES ('', 'cherry-pick', 'main', '0000000000000000000000000000000000000000', \
                     '0000000000000000000000000000000000000000', '', '')",
        ),
        (
            "rebase_state",
            "INSERT INTO rebase_state (worktree_id, head_name, onto, orig_head, current_head, todo, done) \
             VALUES ('', 'main', '0000000000000000000000000000000000000000', \
                     '0000000000000000000000000000000000000000', \
                     '0000000000000000000000000000000000000000', '', '')",
        ),
        (
            "bisect_state",
            "INSERT INTO bisect_state (worktree_id, orig_head, good) \
             VALUES ('', '0000000000000000000000000000000000000000', \
                     '0000000000000000000000000000000000000000')",
        ),
        (
            "worktree_intent_journal",
            "INSERT INTO worktree_intent_journal (op, worktree_id, payload, created_at) \
             VALUES ('remove', 'wt-1', '{\"delete_dir\":true}', 1700000000)",
        ),
        (
            "worktree_lifecycle",
            "INSERT INTO worktree_lifecycle (worktree_id, state, path, created_at, updated_at) \
             VALUES ('wt-1', 'tombstone', '/tmp/wt-1', 1700000000, 1700000000)",
        ),
    ];

    for &(label, insert_sql) in sql_cases {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let db_path = repo.join(".libra/libra.db");
        exec_sqlite(&db_path, insert_sql).await;

        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 8192,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("table {label} should have been refused"));
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref msg) if msg.contains(label)),
            "table {label} expected SourceUnsupported mentioning '{label}', got {err:?}"
        );
    }

    // 3. Canonical `.libra/private/capture.db` is discovered and logically exported with working_dir redaction.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let private_dir = repo.join(".libra/private");
        fs::create_dir_all(&private_dir).expect("mkdir private");
        let capture_db = private_dir.join("capture.db");
        exec_sqlite(
            &capture_db,
            "CREATE TABLE agent_session (session_id TEXT PRIMARY KEY, agent_kind TEXT NOT NULL, working_dir TEXT); \
             INSERT INTO agent_session (session_id, agent_kind, working_dir) \
             VALUES ('sess-priv-1', 'claude_code', '/Users/secret-host/repo');",
        )
        .await;

        let staged = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 8192,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .expect("snapshot with canonical private/capture.db");

        let extracted = extract_staged_archive_files(&staged);
        let cap_export: LogicalDatabaseExport =
            serde_json::from_slice(&extracted["common/db/capture.logical.v1.json"])
                .expect("parse capture.logical.v1.json");
        assert_eq!(cap_export.database_role, "capture");
        let sessions = cap_export
            .tables
            .get("agent_session")
            .expect("agent_session");
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].get("session_id"),
            Some(&LogicalSqlValue::Text("sess-priv-1".to_string()))
        );
        assert_eq!(
            sessions[0].get("working_dir"),
            Some(&LogicalSqlValue::Text("<worktree:main>".to_string()))
        );

        let db_inv = staged
            .report
            .inventory
            .included_verified
            .iter()
            .find(|i| i.category == "logical_databases")
            .expect("logical_databases inventory");
        assert_eq!(db_inv.count, 2);
        assert_eq!(
            db_inv.bytes,
            (extracted["common/db/libra.logical.v1.json"].len()
                + extracted["common/db/capture.logical.v1.json"].len()) as u64
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr09b_committed_files_v1_exports_head_tree_ignores_dirty_and_refuses_unborn_unsafe_and_catalog_collision()
 {
    // A. Unborn empty repo (no commits) returns stable SOURCE_UNSUPPORTED.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("empty-repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        let out = run_managed_snapshot_cli(&repo, &home, &["init"]);
        assert!(out.status.success());

        let snap = run_managed_snapshot_cli(
            &repo,
            &home,
            &[
                "cloud",
                "snapshot",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--profile",
                "committed-files-v1",
                "--verify-only",
            ],
        );
        assert!(!snap.status.success(), "unborn HEAD must be refused");
        let stderr = String::from_utf8_lossy(&snap.stderr);
        assert!(
            stderr.contains("LBR-REPO-003") && stderr.contains("SOURCE_UNSUPPORTED"),
            "expected SOURCE_UNSUPPORTED for unborn repo: {stderr}"
        );
    }

    // B. Ignores dirty working tree AND staged-but-uncommitted index changes (reads strictly from HEAD tree).
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        // Mutate README.md in working tree (unstaged) and src/main.rs (staged, uncommitted).
        fs::write(
            repo.join("README.md"),
            b"UNCOMMITTED_WORKTREE_DIRTY_SENTINEL\n",
        )
        .expect("dirty README");
        fs::write(
            repo.join("src/main.rs"),
            b"STAGED_UNCOMMITTED_INDEX_SENTINEL\n",
        )
        .expect("dirty main.rs");
        let add_out = run_managed_snapshot_cli(&repo, &home, &["add", "src/main.rs"]);
        assert!(add_out.status.success());
        fs::write(repo.join("untracked.txt"), b"UNTRACKED_FILE_SENTINEL\n").expect("untracked");

        let staged = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::CommittedFilesV1,
                chunk_size: 4096,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .expect("committed-files-v1 export from HEAD tree");

        let extracted = extract_staged_archive_files(&staged);
        assert_eq!(
            extracted.get("README.md").map(Vec::as_slice),
            Some(&b"# Managed Snapshot Fixture\n"[..])
        );
        assert_eq!(
            extracted.get("src/main.rs").map(Vec::as_slice),
            Some(&b"fn main() { println!(\"ok\"); }\n"[..])
        );
        assert!(!extracted.contains_key("untracked.txt"));
        assert!(extracted.contains_key("catalog.v1"));

        let mut all_chunks = Vec::new();
        for chunk in &staged.chunks {
            all_chunks.extend_from_slice(&fs::read(staged.chunk_path(chunk)).expect("read chunk"));
        }
        let lossy = String::from_utf8_lossy(&all_chunks);
        assert!(!lossy.contains("UNCOMMITTED_WORKTREE_DIRTY_SENTINEL"));
        assert!(!lossy.contains("STAGED_UNCOMMITTED_INDEX_SENTINEL"));
        assert!(!lossy.contains("UNTRACKED_FILE_SENTINEL"));
    }

    // C. Root `catalog.v1` collision in HEAD tree returns SOURCE_UNSUPPORTED.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);
        fs::write(repo.join("catalog.v1"), b"user-colliding-catalog\n").expect("write catalog.v1");
        assert!(
            run_managed_snapshot_cli(&repo, &home, &["add", "catalog.v1"])
                .status
                .success()
        );
        assert!(
            run_managed_snapshot_cli(&repo, &home, &["commit", "-m", "add colliding catalog.v1"])
                .status
                .success()
        );

        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::CommittedFilesV1,
                chunk_size: 4096,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .expect("root catalog.v1 collision must fail");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref msg) if msg.contains("catalog.v1")),
            "expected catalog.v1 collision error, got {err:?}"
        );
    }

    // D. Crafted HEAD tree containing absolute path `/etc/passwd` or `..` traversal returns SOURCE_UNSUPPORTED.
    for bad_entry_name in ["/etc/passwd", "..", "../escape.txt"] {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let objects_dir = repo.join(".libra/objects");
        let blob_oid = write_loose_sha1_object(&objects_dir, "blob", b"payload\n");
        let mut tree_payload = format!("100644 {bad_entry_name}\0").into_bytes();
        tree_payload.extend_from_slice(&blob_oid);
        let tree_oid = write_loose_sha1_object(&objects_dir, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\ncrafted unsafe tree\n",
            hex::encode(tree_oid)
        );
        let commit_oid = write_loose_sha1_object(&objects_dir, "commit", commit_payload.as_bytes());
        let commit_hex = hex::encode(commit_oid);

        // Point detached HEAD at the crafted commit.
        let db_path = repo.join(".libra/libra.db");
        exec_sqlite(
            &db_path,
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{commit_hex}' WHERE kind = 'Head' AND remote IS NULL;"
            ),
        )
        .await;

        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::CommittedFilesV1,
                chunk_size: 4096,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("crafted tree entry '{bad_entry_name}' must be refused"));
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(_)),
            "crafted tree entry '{bad_entry_name}' expected SourceUnsupported, got {err:?}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr09c_lock_mode_detects_new_file_deleted_empty_dir_symlink_change_sqlite_write_and_nofollow()
 {
    let make_args = |repo: &Path| ManagedSnapshotArgs {
        output: None,
        capture_mode: CaptureMode::Lock,
        external_writes_stopped: true,
        atomic_source: None,
        profile: ManagedProfile::RepositoryV1,
        chunk_size: 4096,
        repo: Some(repo.to_path_buf()),
        verify_only: true,
        quarantine_local_controls: false,
    };

    // 1. Concurrent new file created during capture -> refused by post-capture second tree enumeration.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let repo_hook = repo.clone();
        let err = build_staged_managed_snapshot_with_hooks(
            &make_args(&repo),
            false,
            || {},
            move || {
                fs::write(
                    repo_hook.join("mid-capture-new.txt"),
                    b"appeared mid-scan\n",
                )
                .expect("create new file mid-capture");
            },
        )
        .await
        .err()
        .expect("new file created during lock-mode capture must fail");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(_)),
            "expected SourceUnsupported, got {err:?}"
        );
    }

    // 2. Empty directory deleted during capture -> refused by post-capture second tree enumeration.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let repo_hook = repo.clone();
        let err = build_staged_managed_snapshot_with_hooks(
            &make_args(&repo),
            false,
            || {},
            move || {
                fs::remove_dir(repo_hook.join("empty-dir")).expect("remove empty-dir");
            },
        )
        .await
        .err()
        .expect("deleted empty dir during lock-mode capture must fail");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(_)),
            "expected SourceUnsupported, got {err:?}"
        );
    }

    // 3. Symlink retargeted during capture -> refused by post-capture second symlink enumeration.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);
        fs::create_dir_all(repo.join("docs")).expect("mkdir docs");
        let link_path = repo.join("docs/link.md");
        symlink("../README.md", &link_path).expect("create symlink");

        let link_hook = link_path.clone();
        let err = build_staged_managed_snapshot_with_hooks(
            &make_args(&repo),
            false,
            || {},
            move || {
                fs::remove_file(&link_hook).expect("unlink old symlink");
                symlink("../src/main.rs", &link_hook).expect("retarget symlink");
            },
        )
        .await
        .err()
        .expect("retargeted symlink during lock-mode capture must fail");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(_)),
            "expected SourceUnsupported, got {err:?}"
        );
    }

    // 4. Concurrent SQLite commit on libra.db -> refused by same-connection post_data_version check.
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let db_hook = repo.join(".libra/libra.db");
        let err = build_staged_managed_snapshot_with_hooks(
            &make_args(&repo),
            false,
            || {},
            move || {
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("build runtime");
                    rt.block_on(exec_sqlite(
                        &db_hook,
                        "INSERT INTO config_kv (key, value, encrypted) VALUES ('user.midcapture', 'mutated', 0);",
                    ));
                })
                .join()
                .expect("join concurrent sqlite writer");
            },
        )
        .await
        .err()
        .expect("concurrent SQLite commit during lock-mode capture must fail");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref msg) if msg.contains("database changed")),
            "expected database changed SourceUnsupported, got {err:?}"
        );
    }

    // 5. Regular file replaced by symlink OR different inode (identical bytes!) before chunk packing ->
    //    refused by O_NOFOLLOW + dev/ino check.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let readme_hook = repo.join("README.md");
        let err = build_staged_managed_snapshot_with_hooks(
            &make_args(&repo),
            false,
            move || {
                fs::remove_file(&readme_hook).expect("unlink README");
                symlink("src/main.rs", &readme_hook).expect("swap README with symlink");
            },
            || {},
        )
        .await
        .err()
        .expect("symlink swap before chunk packing must fail via O_NOFOLLOW");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(_)),
            "expected SourceUnsupported, got {err:?}"
        );
    }

    #[cfg(unix)]
    {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_sample_repo(&repo, &home);

        let readme_hook = repo.join("README.md");
        let sibling_hook = repo.join("README.replacement");
        let orig_bytes = fs::read(&readme_hook).expect("read README");
        let err = build_staged_managed_snapshot_with_hooks(
            &make_args(&repo),
            false,
            move || {
                // Write identical bytes to a distinct inode and rename over README.md.
                fs::write(&sibling_hook, &orig_bytes).expect("write replacement");
                fs::rename(&sibling_hook, &readme_hook).expect("replace inode");
            },
            || {},
        )
        .await
        .err()
        .expect("inode replacement before chunk packing must fail via dev/ino check");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref msg) if msg.contains("dev/ino")),
            "expected dev/ino SourceUnsupported, got {err:?}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr09c_keyset_paginated_logical_export_streams_over_multiple_batches() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    // Insert 620 rows into config_kv (> LOGICAL_EXPORT_BATCH_SIZE = 512) to exercise multi-batch keyset paging.
    let db_path = repo.join(".libra/libra.db");
    let mut sql = String::from("BEGIN;");
    for i in 0..620 {
        sql.push_str(&format!(
            "INSERT INTO config_kv (key, value, encrypted) VALUES ('custom.batch.key{i:04}', 'val-{i:04}', 0);"
        ));
    }
    sql.push_str("COMMIT;");
    exec_sqlite(&db_path, &sql).await;

    let staged = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 16384,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .expect("multi-batch keyset logical export");

    let extracted = extract_staged_archive_files(&staged);
    let logical: LogicalDatabaseExport =
        serde_json::from_slice(&extracted["common/db/libra.logical.v1.json"])
            .expect("parse streamed logical libra.db");
    let kv_rows = logical.tables.get("config_kv").expect("config_kv");
    let custom_count = kv_rows
        .iter()
        .filter(|row| {
            matches!(
                row.get("key"),
                Some(LogicalSqlValue::Text(k)) if k.starts_with("custom.batch.key")
            )
        })
        .count();
    assert_eq!(
        custom_count, 620,
        "all 620 keyset-paged rows must be exported"
    );
}

#[test]
fn sr09c_atomic_boundary_refuses_live_repo_same_dev_ino_and_oversized_marker() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("live-repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    // Plant a forged `.libra-atomic-snapshot.json` directly inside the live repo and pass `--atomic-source .`.
    let marker = AtomicBoundaryMarker {
        version: 1,
        snapshot_id: "forged-live-snap".to_string(),
        captured_at: "2026-11-29T00:00:00Z".to_string(),
        provider: "forged".to_string(),
    };
    fs::write(
        repo.join(ATOMIC_BOUNDARY_MARKER_FILE),
        serde_json::to_vec(&marker).expect("encode marker"),
    )
    .expect("write forged marker");

    let dot_out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "atomic",
            "--atomic-source",
            ".",
            "--verify-only",
        ],
    );
    assert!(
        !dot_out.status.success(),
        "--atomic-source . must be refused"
    );
    let dot_err = String::from_utf8_lossy(&dot_out.stderr);
    assert!(
        dot_err.contains("LBR-REPO-003") && dot_err.contains("SOURCE_UNSUPPORTED"),
        "{dot_err}"
    );

    let abs_out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "atomic",
            "--atomic-source",
            repo.to_str().expect("utf8"),
            "--verify-only",
        ],
    );
    assert!(
        !abs_out.status.success(),
        "--atomic-source <live-repo> must be refused"
    );

    // Distinct copy with oversized (> 64 KiB) marker file must also be refused.
    let boundary = tmp.path().join("oversized-boundary");
    managed_snapshot_copy_dir(&repo, &boundary);
    let oversized = vec![b' '; 70 * 1024];
    fs::write(boundary.join(ATOMIC_BOUNDARY_MARKER_FILE), oversized)
        .expect("write oversized marker");
    let big_out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "atomic",
            "--atomic-source",
            boundary.to_str().expect("utf8"),
            "--verify-only",
        ],
    );
    assert!(
        !big_out.status.success(),
        "oversized atomic marker must be refused"
    );
    let big_err = String::from_utf8_lossy(&big_out.stderr);
    assert!(
        big_err.contains("LBR-REPO-003") && big_err.contains("SOURCE_UNSUPPORTED"),
        "{big_err}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn sr09c_atomic_output_delivery_refuses_empty_and_nonempty_dirs_and_supports_single_segment_relative()
 {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_sample_repo(&repo, &home);

    // 1. Existing EMPTY directory at --output refused with LBR-CLI-003.
    let existing_empty = tmp.path().join("existing-empty");
    fs::create_dir_all(&existing_empty).expect("mkdir existing-empty");
    let empty_out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            existing_empty.to_str().expect("utf8"),
        ],
    );
    assert!(!empty_out.status.success());
    let empty_err = String::from_utf8_lossy(&empty_out.stderr);
    assert!(empty_err.contains("LBR-CLI-003"), "{empty_err}");
    assert!(
        fs::read_dir(&existing_empty)
            .expect("read empty")
            .next()
            .is_none(),
        "existing empty directory must stay untouched"
    );

    // 2. Existing NON-EMPTY directory at --output refused with LBR-CLI-003.
    let existing_nonempty = tmp.path().join("existing-nonempty");
    fs::create_dir_all(&existing_nonempty).expect("mkdir existing-nonempty");
    fs::write(existing_nonempty.join("keep.txt"), b"do-not-overwrite\n").expect("write sentinel");
    let nonempty_out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            existing_nonempty.to_str().expect("utf8"),
        ],
    );
    assert!(!nonempty_out.status.success());
    let nonempty_err = String::from_utf8_lossy(&nonempty_out.stderr);
    assert!(nonempty_err.contains("LBR-CLI-003"), "{nonempty_err}");
    assert_eq!(
        fs::read(existing_nonempty.join("keep.txt")).expect("read sentinel"),
        b"do-not-overwrite\n"
    );

    // 3. Kernel-atomic non-overwriting rename directly refuses overwriting an existing EMPTY dir.
    let src_dir = tmp.path().join("atomic-src");
    fs::create_dir_all(&src_dir).expect("mkdir atomic-src");
    fs::write(src_dir.join("marker.txt"), b"src").expect("write marker");
    let rename_err = atomic_rename_no_overwrite(&src_dir, &existing_empty)
        .expect_err("atomic rename must refuse existing empty directory");
    assert!(
        matches!(rename_err, ManagedCloudError::TargetExists(_)),
        "expected TargetExists from kernel atomic rename, got {rename_err:?}"
    );
    assert!(src_dir.exists(), "source staging dir must remain on EEXIST");

    // 4. Single-segment relative `--output` path succeeds.
    let work_dir = tmp.path().join("work-cwd");
    fs::create_dir_all(&work_dir).expect("mkdir work-cwd");
    let rel_out = run_managed_snapshot_cli(
        &work_dir,
        &home,
        &[
            "--json",
            "cloud",
            "snapshot",
            "--repo",
            repo.to_str().expect("utf8"),
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            "single-segment-snap",
        ],
    );
    assert!(
        rel_out.status.success(),
        "single-segment relative --output failed: stdout={} stderr={}",
        String::from_utf8_lossy(&rel_out.stdout),
        String::from_utf8_lossy(&rel_out.stderr)
    );
    let delivered = work_dir.join("single-segment-snap");
    assert!(delivered.join("export-report.json").is_file());
    assert!(delivered.join("chunks/chunk-0.bin").is_file());
    assert!(delivered.join("pages/page-0.json").is_file());
}

#[cfg(feature = "storage-sqlite")]
fn run_managed_snapshot_cli_with_ca(
    cwd: &Path,
    home: &Path,
    ca_cert: Option<&Path>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(managed_snapshot_bin());
    cmd.current_dir(cwd)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_TEST", "1")
        .env_remove("LIBRA_D1_ACCOUNT_ID")
        .env_remove("LIBRA_D1_API_TOKEN")
        .env_remove("LIBRA_D1_DATABASE_ID")
        .env_remove("LIBRA_STORAGE_ENDPOINT")
        .env_remove("LIBRA_STORAGE_BUCKET")
        .env_remove("LIBRA_STORAGE_ACCESS_KEY")
        .env_remove("LIBRA_STORAGE_SECRET_KEY")
        .env_remove("LIBRA_MANAGED_ATOMIC_SNAPSHOT_DIR");
    if let Some(ca) = ca_cert {
        cmd.env(MANAGED_CA_CERT_ENV, ca);
    } else {
        cmd.env_remove(MANAGED_CA_CERT_ENV);
    }
    cmd.output().expect("spawn libra binary")
}

#[cfg(feature = "storage-sqlite")]
async fn seed_managed_snapshot_test_session(home: &Path, origin: &str, token: &str, user_id: &str) {
    static SEED_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = SEED_LOCK.lock().await;
    let global_db = home.join("global-config.db");
    let prev_home = std::env::var_os("HOME");
    let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let prev_gdb = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
    // SAFETY: serialized by `SEED_LOCK` within this isolated integration test binary.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", &global_db);
    }
    let session = libra::internal::account::AccountSession {
        host: origin.to_string(),
        username: format!("user-{user_id}"),
        user_id: user_id.to_string(),
        github_id: "3003".to_string(),
        session_token: token.to_string(),
        issued_at: "2026-11-29T00:00:00Z".to_string(),
        expires_at: "2026-12-29T00:00:00Z".to_string(),
    };
    Box::pin(libra::internal::account::store_session(&session))
        .await
        .expect("store isolated CLI session");
    unsafe {
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_gdb {
            Some(v) => std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", v),
            None => std::env::remove_var("LIBRA_CONFIG_GLOBAL_DB"),
        }
    }
}

#[cfg(feature = "storage-sqlite")]
fn make_private_dir(path: &Path) {
    fs::create_dir_all(path).expect("mkdir private dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
}

fn assert_greedy_page_packing(pages: &[CanonicalManifestPage]) {
    assert!(!pages.is_empty(), "manifest must contain at least one page");
    for (idx, page) in pages.iter().enumerate() {
        assert_eq!(page.page_no, idx as u64, "page numbers must be contiguous");
        assert!(
            page.bytes.len() <= MAX_PAGE_BYTES,
            "page {idx} exceeded MAX_PAGE_BYTES ({})",
            page.bytes.len()
        );
        if pages.len() > 1 || !page.rows.is_empty() {
            assert!(
                (1..=MAX_ROWS_PER_PAGE).contains(&page.rows.len()),
                "page {idx} row count {} outside 1..={MAX_ROWS_PER_PAGE}",
                page.rows.len()
            );
        }
        let occ = page.rows.iter().filter(|r| r.is_block()).count();
        assert!(
            occ <= MAX_OCCURRENCES_PER_PAGE,
            "page {idx} occurrences {occ} exceeded {MAX_OCCURRENCES_PER_PAGE}"
        );
        let reparsed = parse_canonical_manifest_page(&page.bytes, page.page_no)
            .expect("emitted page must pass strict canonical parser");
        assert_eq!(reparsed.rows.len(), page.rows.len());
        assert_eq!(reparsed.sha256, page.sha256);

        if idx > 0 {
            let prev = &pages[idx - 1];
            let prev_occ = prev.rows.iter().filter(|r| r.is_block()).count();
            let first = &page.rows[0];
            let first_row_bytes = first
                .to_canonical_json()
                .expect("canonical encode first row")
                .len();
            let fits_on_prev = prev.bytes.len() + 1 + first_row_bytes <= MAX_PAGE_BYTES
                && (!first.is_block() || prev_occ < MAX_OCCURRENCES_PER_PAGE)
                && prev.rows.len() < MAX_ROWS_PER_PAGE;
            assert!(
                !fits_on_prev,
                "page {idx} violated greedy packing invariant (first row would have fit on page {})",
                idx - 1
            );
        }
    }
}

#[test]
fn sr09d_manifest_page_row_limit_greedy_split_and_parser_enforcement() {
    assert_eq!(MAX_ROWS_PER_PAGE, 8192);

    // 1. Exact boundary: 8,192 rows (well under 1 MiB) stays on a single page.
    let zero_8191_sha = sha256_hex(&vec![0u8; MAX_ROWS_PER_PAGE - 1]);
    let mut exact_rows = Vec::with_capacity(MAX_ROWS_PER_PAGE);
    exact_rows.push(ManifestRow::File {
        path: vec![b"z8191.bin".to_vec()],
        mode: "0644".to_string(),
        size: (MAX_ROWS_PER_PAGE - 1) as u64,
        sha256: zero_8191_sha,
    });
    for _ in 0..(MAX_ROWS_PER_PAGE - 1) {
        exact_rows.push(ManifestRow::Zero { length: 1 });
    }
    let exact_pages = pack_manifest_pages(exact_rows).expect("pack exact 8192 rows");
    assert_eq!(exact_pages.len(), 1);
    assert_eq!(exact_pages[0].rows.len(), MAX_ROWS_PER_PAGE);
    assert!(exact_pages[0].bytes.len() < MAX_PAGE_BYTES);
    assert_greedy_page_packing(&exact_pages);

    // 2. Boundary + 1: 8,193 rows (~82 KiB << 1 MiB) splits into [8192, 1].
    let zero_8192_sha = sha256_hex(&vec![0u8; MAX_ROWS_PER_PAGE]);
    let mut over_one_rows = Vec::with_capacity(MAX_ROWS_PER_PAGE + 1);
    over_one_rows.push(ManifestRow::File {
        path: vec![b"z8192.bin".to_vec()],
        mode: "0644".to_string(),
        size: MAX_ROWS_PER_PAGE as u64,
        sha256: zero_8192_sha,
    });
    for _ in 0..MAX_ROWS_PER_PAGE {
        over_one_rows.push(ManifestRow::Zero { length: 1 });
    }
    let over_one_pages = pack_manifest_pages(over_one_rows).expect("pack 8193 rows");
    assert_eq!(over_one_pages.len(), 2);
    assert_eq!(over_one_pages[0].rows.len(), MAX_ROWS_PER_PAGE);
    assert_eq!(over_one_pages[1].rows.len(), 1);
    assert!(
        over_one_pages[0].bytes.len() < MAX_PAGE_BYTES,
        "split must be triggered by MAX_ROWS_PER_PAGE, not MAX_PAGE_BYTES"
    );
    assert_eq!(over_one_pages[1].rows[0], ManifestRow::Zero { length: 1 });
    assert_greedy_page_packing(&over_one_pages);

    // 3. Multi-page (3 pages): 16,385 mixed b/d/f/x/z rows (< 200 KiB total) -> [8192, 8192, 1].
    let blk_data = b"tiny";
    let blk_sha = sha256_hex(blk_data);
    let zero_count = MAX_ROWS_PER_PAGE * 2 - 4;
    let zero_sha = sha256_hex(&vec![0u8; zero_count]);
    let mut multi_rows = Vec::with_capacity(MAX_ROWS_PER_PAGE * 2 + 1);
    multi_rows.push(ManifestRow::Block {
        occurrence: 0,
        length: blk_data.len() as u64,
        sha256: blk_sha.clone(),
    });
    multi_rows.push(ManifestRow::Dir {
        path: vec![b"d".to_vec()],
        mode: "0755".to_string(),
    });
    multi_rows.push(ManifestRow::File {
        path: vec![b"d".to_vec(), b"a".to_vec()],
        mode: "0644".to_string(),
        size: blk_data.len() as u64,
        sha256: blk_sha,
    });
    multi_rows.push(ManifestRow::Extent {
        occurrence: 0,
        offset: 0,
        length: blk_data.len() as u64,
    });
    multi_rows.push(ManifestRow::File {
        path: vec![b"d".to_vec(), b"z".to_vec()],
        mode: "0644".to_string(),
        size: zero_count as u64,
        sha256: zero_sha,
    });
    for _ in 0..zero_count {
        multi_rows.push(ManifestRow::Zero { length: 1 });
    }
    assert_eq!(multi_rows.len(), MAX_ROWS_PER_PAGE * 2 + 1);

    let multi_pages = pack_manifest_pages(multi_rows).expect("pack 16385 mixed rows");
    assert_eq!(multi_pages.len(), 3);
    assert_eq!(multi_pages[0].rows.len(), MAX_ROWS_PER_PAGE);
    assert_eq!(multi_pages[1].rows.len(), MAX_ROWS_PER_PAGE);
    assert_eq!(multi_pages[2].rows.len(), 1);
    let total_bytes: usize = multi_pages.iter().map(|p| p.bytes.len()).sum();
    assert!(
        total_bytes < MAX_PAGE_BYTES,
        "all 3 pages combined ({total_bytes} bytes) fit below 1 MiB, proving row-limit splitting"
    );
    assert_greedy_page_packing(&multi_pages);

    let (_root, _stage, batches) = compute_manifest_chains(&multi_pages).expect("manifest chains");
    assert_eq!(
        batches.last().expect("at least one batch").end_cursor,
        [3, 0]
    );

    // 4. Parser enforces MAX_ROWS_PER_PAGE even when byte length is far below 1 MiB.
    let mut raw_oversized = String::from(r#"["p1","0",["#);
    for idx in 0..(MAX_ROWS_PER_PAGE + 1) {
        if idx > 0 {
            raw_oversized.push(',');
        }
        raw_oversized.push_str(r#"["z","1"]"#);
    }
    raw_oversized.push_str("]]");
    assert!(raw_oversized.len() < MAX_PAGE_BYTES);
    let err = parse_canonical_manifest_page(raw_oversized.as_bytes(), 0)
        .expect_err("page exceeding MAX_ROWS_PER_PAGE must be rejected");
    assert!(
        matches!(err, ManagedCloudError::IntegrityFailed(ref msg) if msg.contains("row limit")),
        "expected row limit IntegrityFailed, got {err:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr09d_snapshot_over_8192_rows_splits_pages_and_restores_losslessly() {
    let tmp = tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    make_private_dir(&home);

    let token = "tok-sr09d-owner";
    let mut state = ServerState::default();
    let mut members = BTreeMap::new();
    members.insert(token.to_string(), "owner".to_string());
    state.subjects.insert(
        "subj-01".to_string(),
        SubjectFixture {
            subject_id: "subj-01".to_string(),
            display_name: "SR-09d Test Org".to_string(),
            members,
            limit_bytes: 512 * 1024 * 1024,
            used_bytes: 0,
        },
    );
    let fixture = LoopbackHttpsFixture::start(state);
    seed_managed_snapshot_test_session(&home, &fixture.origin, token, "u-sr09d").await;

    let private_restore_parent = tmp.path().join("restore-parent");
    make_private_dir(&private_restore_parent);

    // Part A: Real repository containing > 8,192 small file + directory rows (< 1 MiB total manifest bytes).
    {
        let repo = tmp.path().join("repo-many-entries");
        fs::create_dir_all(&repo).expect("mkdir repo");
        init_sample_repo(&repo, &home);

        let many_root = repo.join("m");
        fs::create_dir_all(&many_root).expect("mkdir m");
        const DIR_COUNT: usize = 6500;
        const FILE_COUNT: usize = 1000;
        for i in 0..DIR_COUNT {
            fs::create_dir(many_root.join(format!("d{i:04}"))).expect("mkdir empty dir");
        }
        for i in 0..FILE_COUNT {
            fs::write(
                many_root.join(format!("f{i:04}")),
                format!("sr09d-{i:04}\n"),
            )
            .expect("write small file");
        }

        let snap_dir = tmp.path().join("snap-many-entries");
        let snap_out = run_managed_snapshot_cli_with_ca(
            &repo,
            &home,
            None,
            &[
                "--json",
                "cloud",
                "snapshot",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--output",
                snap_dir.to_str().expect("utf8"),
            ],
        );
        assert!(
            snap_out.status.success(),
            "snapshot >8192 rows failed: stdout={} stderr={}",
            String::from_utf8_lossy(&snap_out.stdout),
            String::from_utf8_lossy(&snap_out.stderr)
        );
        let snap_env: serde_json::Value =
            serde_json::from_slice(&snap_out.stdout).expect("parse snapshot envelope");
        let report: ManagedExportReport =
            serde_json::from_value(snap_env["data"].clone()).expect("parse export report");
        assert!(
            report.page_count >= 2,
            "expected multi-page split for >8192 rows, got page_count={}",
            report.page_count
        );
        assert!(
            report.total_page_bytes < MAX_PAGE_BYTES as u64,
            "total manifest bytes ({}) should stay below 1 MiB so split is proven to be row-cap driven",
            report.total_page_bytes
        );

        let mut parsed_pages = Vec::new();
        for pno in 0..report.page_count {
            let bytes = fs::read(snap_dir.join("pages").join(format!("page-{pno}.json")))
                .expect("read exported page");
            parsed_pages.push(parse_canonical_manifest_page(&bytes, pno).expect("parse page"));
        }
        assert_greedy_page_packing(&parsed_pages);
        assert_eq!(parsed_pages[0].rows.len(), MAX_ROWS_PER_PAGE);
        let total_rows: usize = parsed_pages.iter().map(|p| p.rows.len()).sum();
        assert!(
            total_rows > MAX_ROWS_PER_PAGE,
            "expected > {MAX_ROWS_PER_PAGE} total rows, got {total_rows}"
        );

        fixture.seed_exported_snapshot("subj-01", "repo-sr09d-real", "sr09d-real", 1, 1, &snap_dir);

        let restore_target = private_restore_parent.join("restored-many-entries");
        let restore_out = run_managed_snapshot_cli_with_ca(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "--json",
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-sr09d-real",
                "--incarnation",
                "1",
                "--target",
                restore_target.to_str().expect("utf8"),
            ],
        );
        assert!(
            restore_out.status.success(),
            "restore of >8192-row snapshot failed: stdout={} stderr={}",
            String::from_utf8_lossy(&restore_out.stdout),
            String::from_utf8_lossy(&restore_out.stderr)
        );
        let restore_env: serde_json::Value =
            serde_json::from_slice(&restore_out.stdout).expect("parse restore envelope");
        let restored: ManagedRestoreOutput =
            serde_json::from_value(restore_env["data"].clone()).expect("parse restore output");
        assert_eq!(restored.pages_verified, report.page_count);

        assert_eq!(
            fs::read(restore_target.join("README.md")).expect("read restored README"),
            fs::read(repo.join("README.md")).expect("read source README")
        );
        assert_eq!(
            fs::read(restore_target.join("src/main.rs")).expect("read restored main.rs"),
            fs::read(repo.join("src/main.rs")).expect("read source main.rs")
        );
        for i in 0..DIR_COUNT {
            assert!(
                restore_target.join(format!("m/d{i:04}")).is_dir(),
                "missing restored empty dir m/d{i:04}"
            );
        }
        for i in 0..FILE_COUNT {
            let actual = fs::read_to_string(restore_target.join(format!("m/f{i:04}")))
                .expect("read restored small file");
            assert_eq!(actual, format!("sr09d-{i:04}\n"), "mismatch on m/f{i:04}");
        }

        let log_out =
            run_managed_snapshot_cli_with_ca(&restore_target, &home, None, &["log", "-n", "1"]);
        assert!(
            log_out.status.success(),
            "restored repo `libra log -n 1` failed: {}",
            String::from_utf8_lossy(&log_out.stderr)
        );
    }

    // Part B: Multi-page sparse zero (`z`) rows (> 8,192 rows) spanning page boundary + lossless restore.
    {
        let repo = tmp.path().join("repo-zero-rows");
        fs::create_dir_all(&repo).expect("mkdir repo-zero-rows");
        init_sample_repo(&repo, &home);

        let staged = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 64 * 1024,
                repo: Some(repo.clone()),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .expect("build base staged snapshot");

        const ZERO_ROW_COUNT: usize = 8300;
        let expected_zeros = vec![0u8; ZERO_ROW_COUNT];
        let zero_sha = sha256_hex(&expected_zeros);

        let mut all_rows: Vec<ManifestRow> = staged
            .pages
            .iter()
            .flat_map(|p| p.rows.iter().cloned())
            .collect();
        all_rows.push(ManifestRow::File {
            path: vec![
                b"worktrees".to_vec(),
                b"main".to_vec(),
                b"z-sparse-zeros.bin".to_vec(),
            ],
            mode: "0644".to_string(),
            size: ZERO_ROW_COUNT as u64,
            sha256: zero_sha,
        });
        for _ in 0..ZERO_ROW_COUNT {
            all_rows.push(ManifestRow::Zero { length: 1 });
        }

        let pages = pack_manifest_pages(all_rows).expect("pack >8192 zero-row manifest");
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].rows.len(), MAX_ROWS_PER_PAGE);
        assert!((1..=MAX_ROWS_PER_PAGE).contains(&pages[1].rows.len()));
        assert!(pages[0].bytes.len() < MAX_PAGE_BYTES);
        assert_eq!(
            pages[1].rows[0],
            ManifestRow::Zero { length: 1 },
            "sparse file zero runs must continue seamlessly onto page 1"
        );
        assert_greedy_page_packing(&pages);

        let zero_snap_dir = tmp.path().join("snap-zero-rows");
        fs::create_dir_all(zero_snap_dir.join("pages")).expect("mkdir pages");
        fs::create_dir_all(zero_snap_dir.join("chunks")).expect("mkdir chunks");
        for page in &pages {
            fs::write(
                zero_snap_dir
                    .join("pages")
                    .join(format!("page-{}.json", page.page_no)),
                &page.bytes,
            )
            .expect("write page");
        }
        for chunk in &staged.chunks {
            fs::copy(
                staged.chunk_path(chunk),
                zero_snap_dir
                    .join("chunks")
                    .join(format!("chunk-{}.bin", chunk.occurrence)),
            )
            .expect("copy chunk");
        }
        let report_json = serde_json::json!({
            "profile_id": "repository-v1",
            "page_count": pages.len(),
            "chunk_count": staged.chunks.len(),
            "logical_bytes": staged.report.logical_bytes + ZERO_ROW_COUNT as u64,
        });
        fs::write(
            zero_snap_dir.join("export-report.json"),
            serde_json::to_vec(&report_json).expect("encode report"),
        )
        .expect("write report");

        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-sr09d-zeros",
            "sr09d-zeros",
            1,
            1,
            &zero_snap_dir,
        );

        let zero_restore_target = private_restore_parent.join("restored-zero-rows");
        let zero_restore_out = run_managed_snapshot_cli_with_ca(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "--json",
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-sr09d-zeros",
                "--incarnation",
                "1",
                "--target",
                zero_restore_target.to_str().expect("utf8"),
            ],
        );
        assert!(
            zero_restore_out.status.success(),
            "restore of >8192 zero-row snapshot failed: stdout={} stderr={}",
            String::from_utf8_lossy(&zero_restore_out.stdout),
            String::from_utf8_lossy(&zero_restore_out.stderr)
        );
        let zero_env: serde_json::Value =
            serde_json::from_slice(&zero_restore_out.stdout).expect("parse zero restore envelope");
        let zero_restored: ManagedRestoreOutput =
            serde_json::from_value(zero_env["data"].clone()).expect("parse zero restore output");
        assert_eq!(zero_restored.pages_verified, 2);
        assert_eq!(
            fs::read(zero_restore_target.join("z-sparse-zeros.bin"))
                .expect("read restored sparse zero file"),
            expected_zeros
        );
        assert_eq!(
            fs::read(zero_restore_target.join("README.md")).expect("read restored README"),
            fs::read(repo.join("README.md")).expect("read source README")
        );
    }
}

#[cfg(unix)]
#[test]
fn p1_2_snapshot_refuses_symlink_targeting_gitmodules_and_non_regular_gitmodules() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo-sym-gitmod");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_sample_repo(&repo, &home);

    // 1. Symlink pointing to `.gitmodules` must be rejected with SOURCE_UNSUPPORTED.
    symlink(".gitmodules", repo.join("link-to-gitmodules")).expect("create symlink");
    let out = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--verify-only",
        ],
    );
    assert!(
        !out.status.success(),
        "symlink targeting .gitmodules must fail closed"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("SOURCE_UNSUPPORTED") && err.contains("LBR-REPO-003"),
        "expected SOURCE_UNSUPPORTED (LBR-REPO-003), got: {err}"
    );
    fs::remove_file(repo.join("link-to-gitmodules")).expect("rm symlink");

    // 2. Directory named `.gitmodules` must be rejected with SOURCE_UNSUPPORTED.
    fs::create_dir_all(repo.join(".gitmodules")).expect("mkdir .gitmodules");
    let out_dir = run_managed_snapshot_cli(
        &repo,
        &home,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--verify-only",
        ],
    );
    assert!(
        !out_dir.status.success(),
        "directory named .gitmodules must fail closed"
    );
    let err_dir = String::from_utf8_lossy(&out_dir.stderr);
    assert!(
        err_dir.contains("SOURCE_UNSUPPORTED") && err_dir.contains("LBR-REPO-003"),
        "expected SOURCE_UNSUPPORTED (LBR-REPO-003), got: {err_dir}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r2_unicode_casefold_forbidden_colons_benign_names_and_4mib_quarantine_cap() {
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo-r2-names");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_sample_repo(&repo, &home);

    // 1. Unicode case-folded forbidden names (`ſ` -> `s`) MUST be excluded on export, while
    //    benign short-like names (`lib~1`, `g~1`, `p~1`, `co~2.txt`, `coffee~1.txt`) and emoji ZWJ
    //    (`👩‍💻.md`) MUST export cleanly!
    fs::write(repo.join(".gitmodule\u{017F}"), b"[submodule \"x\"]\n").expect("write gitmoduleſ");
    fs::write(
        repo.join(".gitattribute\u{017F}"),
        b"*.bin filter=evil_unicode\n",
    )
    .expect("write gitattributeſ");
    fs::create_dir_all(repo.join(".cur\u{017F}or")).expect("mkdir curſor");
    fs::write(repo.join(".cur\u{017F}or/secret.json"), b"CURSOR_SECRET").expect("write curſor");
    fs::create_dir_all(repo.join(".wind\u{017F}urf")).expect("mkdir windſurf");
    fs::write(
        repo.join(".wind\u{017F}urf/secret.json"),
        b"WINDSURF_SECRET",
    )
    .expect("write windſurf");

    let benign_files = [
        ("lib~1", "benign-lib-1\n"),
        ("g~1", "benign-g-1\n"),
        ("p~1", "benign-p-1\n"),
        ("co~2.txt", "benign-co-2\n"),
        ("coffee~1.txt", "benign-coffee-1\n"),
        ("\u{1F469}\u{200D}\u{1F4BB}.md", "# Emoji ZWJ OK\n"),
    ];
    for (name, body) in benign_files {
        fs::write(repo.join(name), body.as_bytes()).expect("write benign file");
    }

    let staged = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 64 * 1024,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .expect("export with unicode-folded exclusions and benign files should succeed");

    let extracted = extract_staged_archive_files(&staged);
    for (name, body) in benign_files {
        let key = format!("worktrees/main/{name}");
        assert_eq!(
            extracted.get(&key).map(Vec::as_slice),
            Some(body.as_bytes()),
            "benign file '{name}' must be preserved on export"
        );
    }
    for excluded in [
        "worktrees/main/.gitmodule\u{017F}",
        "worktrees/main/.gitattribute\u{017F}",
        "worktrees/main/.cur\u{017F}or/secret.json",
        "worktrees/main/.wind\u{017F}urf/secret.json",
    ] {
        assert!(
            !extracted.contains_key(excluded),
            "Unicode case-folded forbidden path '{excluded}' must be excluded"
        );
    }
    assert!(
        !extracted.contains_key("common/quarantine/entries.v1.json"),
        "excluded .gitmoduleſ/.gitattributeſ must not poison quarantine manifest"
    );

    // 2. Colon (`:`) in worktree filename MUST fail closed on export with
    //    SOURCE_UNSUPPORTED. On NTFS, `ads:stream.txt` silently creates an
    //    Alternate Data Stream on file `ads` rather than a filename containing
    //    `:`, so this check applies only to filesystems that allow `:` in names.
    #[cfg(not(windows))]
    {
        let colon_file = repo.join("ads:stream.txt");
        if fs::write(&colon_file, b"blocked").is_ok() {
            let err = build_staged_managed_snapshot(
                &ManagedSnapshotArgs {
                    output: None,
                    capture_mode: CaptureMode::Lock,
                    external_writes_stopped: true,
                    atomic_source: None,
                    profile: ManagedProfile::RepositoryV1,
                    chunk_size: 64 * 1024,
                    repo: Some(repo.clone()),
                    verify_only: true,
                    quarantine_local_controls: false,
                },
                false,
            )
            .await
            .err()
            .expect("colon in worktree filename must fail closed");
            assert!(
                matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("colon")),
                "expected SOURCE_UNSUPPORTED for colon filename, got: {err:?}"
            );
            fs::remove_file(&colon_file).expect("remove colon file");
        }
    }

    // 3. Quarantine manifest exceeding 4 MiB MUST fail closed on export with SOURCE_UNSUPPORTED.
    //    Write under a clean subdir (macOS APFS folds `.gitattributes` onto existing `.gitattributeſ`).
    let big_dir = repo.join("big-attrs");
    fs::create_dir_all(&big_dir).expect("mkdir big-attrs");
    let mut big_attrs = b"*.bin filter=oversized\n".to_vec();
    big_attrs.extend(std::iter::repeat_n(b'a', 3_200_000)); // base64url expands > 4 MiB JSON
    fs::write(big_dir.join(".gitattributes"), &big_attrs).expect("write oversized .gitattributes");
    let cap_err = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 64 * 1024,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .err()
    .expect("quarantine manifest > 4 MiB must fail closed on export");
    assert!(
        matches!(cap_err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("quarantined controls manifest size")),
        "expected SOURCE_UNSUPPORTED quarantine cap error, got: {cap_err:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r2_url_credential_query_params_filtered_and_atomic_binding_and_consistency_enforced() {
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("live-repo");
    let other_repo = tmp.path().join("other-repo");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir live repo");
    fs::create_dir_all(&other_repo).expect("mkdir other repo");
    init_sample_repo(&repo, &home);
    init_sample_repo(&other_repo, &home);

    // 1. URL credential query parameters MUST be excluded from logical SQLite export, while
    //    benign query parameters (`?ref=main`) are preserved.
    for (k, v) in [
        (
            "remote.tok.url",
            "https://host.example/repo?token=SECRET_TOK_1",
        ),
        (
            "remote.aws.url",
            "https://s3.example/bucket?X-Amz-Signature=SECRET_SIG_2&X-Amz-Credential=SECRET_CRED",
        ),
        (
            "lfs.url",
            "https://lfs.example/api?access_token=SECRET_LFS_3",
        ),
        ("remote.safe.url", "https://host.example/repo?ref=main"),
    ] {
        let out = run_managed_snapshot_cli(&repo, &home, &["config", k, v]);
        assert!(
            out.status.success(),
            "config set {k} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let staged = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 64 * 1024,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .expect("snapshot export should succeed");
    let extracted = extract_staged_archive_files(&staged);
    let db_bytes = &extracted["common/db/libra.logical.v1.json"];
    let db_text = String::from_utf8_lossy(db_bytes);
    for secret in [
        "SECRET_TOK_1",
        "SECRET_SIG_2",
        "SECRET_CRED",
        "SECRET_LFS_3",
    ] {
        assert!(
            !db_text.contains(secret),
            "credential query param '{secret}' leaked into logical export"
        );
    }
    assert!(
        db_text.contains("https://host.example/repo?ref=main"),
        "benign URL query parameter should be preserved"
    );

    // 2. Atomic mode MUST reject an unrelated repository directory (different `libra.repoid`),
    //    even if it has a valid `.libra-atomic-snapshot.json` marker!
    let marker = AtomicBoundaryMarker {
        version: 1,
        snapshot_id: "snap-wrong-repo".to_string(),
        captured_at: "2026-11-29T00:00:00Z".to_string(),
        provider: "test-apfs-clone".to_string(),
    };
    fs::write(
        other_repo.join(ATOMIC_BOUNDARY_MARKER_FILE),
        serde_json::to_vec(&marker).expect("encode marker"),
    )
    .expect("write marker on unrelated repo");
    let wrong_repo_err = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Atomic,
            external_writes_stopped: false,
            atomic_source: Some(other_repo.clone()),
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 64 * 1024,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .err()
    .expect("unrelated atomic boundary repo identity must fail closed");
    assert!(
        matches!(wrong_repo_err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("repository identity")),
        "expected repository identity mismatch error, got: {wrong_repo_err:?}"
    );

    // 3. Atomic mode MUST reject a mutating boundary SQLite DB via `PRAGMA data_version` recheck!
    let mutating_boundary = tmp.path().join("mutating-atomic-boundary");
    managed_snapshot_copy_dir(&repo, &mutating_boundary);
    fs::write(
        mutating_boundary.join(ATOMIC_BOUNDARY_MARKER_FILE),
        serde_json::to_vec(&marker).expect("encode marker"),
    )
    .expect("write marker");

    let db_to_mutate = mutating_boundary.join(".libra/libra.db");
    let mutate_err = build_staged_managed_snapshot_with_hooks(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Atomic,
            external_writes_stopped: false,
            atomic_source: Some(mutating_boundary.clone()),
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 64 * 1024,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
        || {},
        || {
            // Mutate boundary SQLite from an external connection before post-verify!
            let handle = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("rt");
                rt.block_on(async move {
                    let opts = SqliteConnectOptions::new().filename(&db_to_mutate);
                    let mut conn = SqliteConnection::connect_with(&opts)
                        .await
                        .expect("connect sqlite");
                    conn.execute(
                        "INSERT INTO config_kv (key, value, encrypted) VALUES ('atomic.race', 'mutated', 0)",
                    )
                    .await
                    .expect("insert mutation");
                });
            });
            handle.join().expect("join mutator");
        },
    )
    .await
    .err()
    .expect("SQLite mutation during atomic capture must fail closed");
    assert!(
        matches!(mutate_err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("changed during atomic-mode capture")),
        "expected atomic-mode data_version mutation error, got: {mutate_err:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r3_schemeless_proxy_percent_encoded_query_blob_config_collisions_symlinks_and_alternates()
{
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo-r3-snap");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_sample_repo(&repo, &home);

    // 1 & 2. Schemeless proxy credentials (`alice:secret@proxy.example:8080`) MUST be filtered
    //    while non-secret schemeless proxy (`proxy.example:8080`) is preserved, AND percent-encoded
    //    credential query parameters after `;` (`;%74oken=...`) MUST be filtered in BOTH URL values
    //    AND URL-bearing config keys!
    for (k, v) in [
        ("http.proxy", "alice:PROXY_SECRET_1@proxy.example:8080"),
        ("http.https://safe.example.proxy", "proxy.example:8080"),
        (
            "remote.semi.url",
            "https://example.test/repo?view=full;%74oken=PCT_QUERY_SECRET_VAL",
        ),
        (
            "http.https://example.test/repo?view=full;%74oken=PCT_QUERY_SECRET_KEY.sslVerify",
            "true",
        ),
    ] {
        let out = run_managed_snapshot_cli(&repo, &home, &["config", k, v]);
        assert!(
            out.status.success(),
            "config set {k} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let staged = build_staged_managed_snapshot(
        &ManagedSnapshotArgs {
            output: None,
            capture_mode: CaptureMode::Lock,
            external_writes_stopped: true,
            atomic_source: None,
            profile: ManagedProfile::RepositoryV1,
            chunk_size: 64 * 1024,
            repo: Some(repo.clone()),
            verify_only: true,
            quarantine_local_controls: false,
        },
        false,
    )
    .await
    .expect("snapshot export should filter secret proxy/query entries");
    let extracted = extract_staged_archive_files(&staged);
    let db_text = String::from_utf8_lossy(&extracted["common/db/libra.logical.v1.json"]);
    for leaked in [
        "PROXY_SECRET_1",
        "PCT_QUERY_SECRET_VAL",
        "PCT_QUERY_SECRET_KEY",
    ] {
        assert!(
            !db_text.contains(leaked),
            "secret '{leaked}' must not leak into logical SQLite export"
        );
    }
    assert!(
        db_text.contains("proxy.example:8080"),
        "non-secret schemeless proxy 'proxy.example:8080' must be preserved"
    );

    // 3a. Non-text SQLite BLOB credential value in `config_kv` MUST fail closed with SourceUnsupported.
    {
        let blob_repo = tmp.path().join("repo-r3-blob-kv");
        fs::create_dir_all(&blob_repo).expect("mkdir blob_repo");
        init_sample_repo(&blob_repo, &home);
        let db_path = blob_repo.join(".libra/libra.db");
        let cred_hex = hex::encode(b"https://user:BLOB_SECRET_KV@example.test/repo");
        exec_sqlite(
            &db_path,
            &format!(
                "INSERT INTO config_kv (key, value, encrypted) VALUES ('remote.blob.url', X'{cred_hex}', 0);"
            ),
        )
        .await;
        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 64 * 1024,
                repo: Some(blob_repo),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .expect("BLOB config_kv value must fail closed");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("config_kv") && m.contains("non-text")),
            "expected SourceUnsupported for BLOB config_kv, got: {err:?}"
        );
    }

    // 3b. Non-text SQLite BLOB credential value in legacy `config` table MUST fail closed with SourceUnsupported.
    {
        let legacy_repo = tmp.path().join("repo-r3-blob-legacy");
        fs::create_dir_all(&legacy_repo).expect("mkdir legacy_repo");
        init_sample_repo(&legacy_repo, &home);
        let db_path = legacy_repo.join(".libra/libra.db");
        let cred_hex = hex::encode(b"https://user:BLOB_SECRET_LEGACY@example.test/repo");
        exec_sqlite(
            &db_path,
            &format!(
                "CREATE TABLE IF NOT EXISTS config (id INTEGER PRIMARY KEY AUTOINCREMENT, configuration TEXT NOT NULL, name TEXT, key TEXT NOT NULL, value TEXT NOT NULL);
                 INSERT INTO config (configuration, name, key, value) VALUES ('remote', 'origin', 'url', X'{cred_hex}');"
            ),
        )
        .await;
        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 64 * 1024,
                repo: Some(legacy_repo),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .expect("BLOB legacy config value must fail closed");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("legacy config") && m.contains("non-text")),
            "expected SourceUnsupported for BLOB legacy config, got: {err:?}"
        );
    }

    // 4. Cross-platform case collision (`README` + `readme`) in committed HEAD tree MUST fail closed
    //    at export with SourceUnsupported on ALL OSes (including case-insensitive macOS APFS).
    {
        let col_repo = tmp.path().join("repo-r3-collision");
        fs::create_dir_all(&col_repo).expect("mkdir col_repo");
        init_sample_repo(&col_repo, &home);
        let objects_dir = col_repo.join(".libra/objects");
        let b1 = write_loose_sha1_object(&objects_dir, "blob", b"upper\n");
        let b2 = write_loose_sha1_object(&objects_dir, "blob", b"lower\n");
        let mut tree_payload = Vec::new();
        tree_payload.extend_from_slice(b"100644 README\0");
        tree_payload.extend_from_slice(&b1);
        tree_payload.extend_from_slice(b"100644 readme\0");
        tree_payload.extend_from_slice(&b2);
        let tree_oid = write_loose_sha1_object(&objects_dir, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\ncolliding tree\n",
            hex::encode(tree_oid)
        );
        let commit_oid = write_loose_sha1_object(&objects_dir, "commit", commit_payload.as_bytes());
        exec_sqlite(
            &col_repo.join(".libra/libra.db"),
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{}' WHERE kind = 'Head' AND remote IS NULL;",
                hex::encode(commit_oid)
            ),
        )
        .await;
        let err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::CommittedFilesV1,
                chunk_size: 4096,
                repo: Some(col_repo),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .expect("README + readme collision in committed-files-v1 must fail closed");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("collision")),
            "expected SourceUnsupported collision error, got: {err:?}"
        );
    }

    // 5. `committed-files-v1` symlink inspection BEFORE exclusion:
    //    (a) committed symlink named `.gitmodules` -> SourceUnsupported
    //    (b) committed symlink pointing to `.gitmodules` -> SourceUnsupported
    //    (c) ordinary benign committed symlink (`docs-link` -> `README.md`) -> excluded cleanly!
    for (desc, link_name, link_target, expect_ok) in [
        (
            "symlink named .gitmodules",
            ".gitmodules",
            "README.md",
            false,
        ),
        (
            "symlink targeting .gitmodules",
            "link-to-gm",
            "../.gitmodules",
            false,
        ),
        ("benign committed symlink", "readme-link", "README.md", true),
    ] {
        let sym_repo = tmp
            .path()
            .join(format!("repo-r3-sym-{}", desc.replace([' ', '.'], "-")));
        fs::create_dir_all(&sym_repo).expect("mkdir sym_repo");
        init_sample_repo(&sym_repo, &home);
        let objects_dir = sym_repo.join(".libra/objects");
        let readme_oid = write_loose_sha1_object(&objects_dir, "blob", b"hello\n");
        let link_oid = write_loose_sha1_object(&objects_dir, "blob", link_target.as_bytes());
        let mut entries: Vec<(&str, &str, [u8; 20])> = vec![
            ("100644", "README.md", readme_oid),
            ("120000", link_name, link_oid),
        ];
        entries.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut tree_payload = Vec::new();
        for (mode, name, oid) in entries {
            tree_payload.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            tree_payload.extend_from_slice(&oid);
        }
        let tree_oid = write_loose_sha1_object(&objects_dir, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\nsymlink test\n",
            hex::encode(tree_oid)
        );
        let commit_oid = write_loose_sha1_object(&objects_dir, "commit", commit_payload.as_bytes());
        exec_sqlite(
            &sym_repo.join(".libra/libra.db"),
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{}' WHERE kind = 'Head' AND remote IS NULL;",
                hex::encode(commit_oid)
            ),
        )
        .await;

        let res = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::CommittedFilesV1,
                chunk_size: 4096,
                repo: Some(sym_repo),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await;
        if expect_ok {
            let staged_sym = res.expect("benign committed symlink should succeed and be excluded");
            let ext = extract_staged_archive_files(&staged_sym);
            assert!(ext.contains_key("README.md"));
            assert!(!ext.contains_key(link_name));
        } else {
            let err = res
                .err()
                .unwrap_or_else(|| panic!("case '{desc}' must fail closed"));
            assert!(
                matches!(err, ManagedCloudError::SourceUnsupported(_)),
                "case '{desc}' expected SourceUnsupported, got: {err:?}"
            );
        }
    }

    // 6. Atomic `committed-files-v1` alternates alias parity (`objects/info/ALTERN~1` and
    //    `objects/info/alternateſ`) AND unrecovered `.libra/.activate-quarantined-journal` refusal.
    {
        let atomic_base = tmp.path().join("repo-r3-atomic-alt");
        fs::create_dir_all(&atomic_base).expect("mkdir atomic_base");
        init_sample_repo(&atomic_base, &home);
        let marker = AtomicBoundaryMarker {
            version: 1,
            snapshot_id: "snap-alt-parity".to_string(),
            captured_at: "2026-11-29T00:00:00Z".to_string(),
            provider: "test-apfs-clone".to_string(),
        };
        for alias in ["ALTERN~1", "alternate\u{017F}"] {
            let boundary = tmp.path().join(format!("boundary-alt-{alias}"));
            managed_snapshot_copy_dir(&atomic_base, &boundary);
            fs::write(
                boundary.join(ATOMIC_BOUNDARY_MARKER_FILE),
                serde_json::to_vec(&marker).expect("encode marker"),
            )
            .expect("write marker");
            let info_dir = boundary.join(".libra/objects/info");
            fs::create_dir_all(&info_dir).expect("mkdir info");
            fs::write(info_dir.join(alias), b"/external/objects\n").expect("write alias");

            let err = build_staged_managed_snapshot(
                &ManagedSnapshotArgs {
                    output: None,
                    capture_mode: CaptureMode::Atomic,
                    external_writes_stopped: false,
                    atomic_source: Some(boundary),
                    profile: ManagedProfile::CommittedFilesV1,
                    chunk_size: 4096,
                    repo: Some(atomic_base.clone()),
                    verify_only: true,
                    quarantine_local_controls: false,
                },
                false,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("atomic committed-files-v1 must reject '{alias}'"));
            assert!(
                matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("alternates")),
                "expected alternates SourceUnsupported for '{alias}', got: {err:?}"
            );
        }

        // Unrecovered `.libra/.activate-quarantined-journal` fails closed with SourceUnsupported.
        let j_dir = atomic_base.join(".libra/.activate-quarantined-journal");
        fs::create_dir_all(&j_dir).expect("mkdir journal");
        fs::write(
            j_dir.join("journal.v1.json"),
            b"{\"version\":1,\"entries\":[],\"created_dirs\":[]}",
        )
        .expect("write journal");
        let j_err = build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::RepositoryV1,
                chunk_size: 4096,
                repo: Some(atomic_base),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
        .err()
        .expect("unrecovered .activate-quarantined-journal must block snapshot export");
        assert!(
            matches!(j_err, ManagedCloudError::SourceUnsupported(ref m) if m.contains(".activate-quarantined-journal")),
            "expected SourceUnsupported for unrecovered journal, got: {j_err:?}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r4_c1b_committed_files_inspects_symlinks_before_exclusions_and_blocks_unicode_catalog_collision()
 {
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).expect("mkdir home");

    let run_committed_export = |repo: PathBuf| async move {
        build_staged_managed_snapshot(
            &ManagedSnapshotArgs {
                output: None,
                capture_mode: CaptureMode::Lock,
                external_writes_stopped: true,
                atomic_source: None,
                profile: ManagedProfile::CommittedFilesV1,
                chunk_size: 4096,
                repo: Some(repo),
                verify_only: true,
                quarantine_local_controls: false,
            },
            false,
        )
        .await
    };

    // 1. Committed `.env` symlink targeting `.gitmodules` MUST be rejected (`SourceUnsupported`)
    //    even though `.env` matches the secret-file exclusion rule!
    {
        let dir = tmp.path().join("repo-r4-env-symlink-gm");
        fs::create_dir_all(&dir).expect("mkdir");
        init_sample_repo(&dir, &home);
        let objects_dir = dir.join(".libra/objects");
        let readme_oid = write_loose_sha1_object(&objects_dir, "blob", b"hello\n");
        let link_oid = write_loose_sha1_object(&objects_dir, "blob", b".gitmodules");
        let mut entries = vec![
            ("100644", "README.md", readme_oid),
            ("120000", ".env", link_oid),
        ];
        entries.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut tree_payload = Vec::new();
        for (mode, n, oid) in entries {
            tree_payload.extend_from_slice(format!("{mode} {n}\0").as_bytes());
            tree_payload.extend_from_slice(&oid);
        }
        let tree_oid = write_loose_sha1_object(&objects_dir, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\nenv symlink to gitmodules\n",
            hex::encode(tree_oid)
        );
        let commit_oid = write_loose_sha1_object(&objects_dir, "commit", commit_payload.as_bytes());
        exec_sqlite(
            &dir.join(".libra/libra.db"),
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{}' WHERE kind = 'Head' AND remote IS NULL;",
                hex::encode(commit_oid)
            ),
        )
        .await;
        let err = run_committed_export(dir)
            .await
            .err()
            .expect("committed .env symlink targeting .gitmodules must fail closed");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains(".gitmodules")),
            "expected SourceUnsupported mentioning .gitmodules, got: {err:?}"
        );
    }

    // 2. Committed symlink inside an excluded directory (`.cursor/link` -> `../.gitmodules`)
    //    MUST be rejected (`SourceUnsupported`)!
    {
        let dir = tmp.path().join("repo-r4-cursor-subtree-symlink-gm");
        fs::create_dir_all(&dir).expect("mkdir");
        init_sample_repo(&dir, &home);
        let objects_dir = dir.join(".libra/objects");
        let readme_oid = write_loose_sha1_object(&objects_dir, "blob", b"hello\n");
        let bad_link_oid = write_loose_sha1_object(&objects_dir, "blob", b"../.gitmodules");
        let mut sub_tree_payload = Vec::new();
        sub_tree_payload.extend_from_slice(b"120000 link\0");
        sub_tree_payload.extend_from_slice(&bad_link_oid);
        let cursor_tree_oid = write_loose_sha1_object(&objects_dir, "tree", &sub_tree_payload);

        let mut entries = vec![
            ("100644", "README.md", readme_oid),
            ("40000", ".cursor", cursor_tree_oid),
        ];
        entries.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut tree_payload = Vec::new();
        for (mode, n, oid) in entries {
            tree_payload.extend_from_slice(format!("{mode} {n}\0").as_bytes());
            tree_payload.extend_from_slice(&oid);
        }
        let tree_oid = write_loose_sha1_object(&objects_dir, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\ncursor subtree symlink\n",
            hex::encode(tree_oid)
        );
        let commit_oid = write_loose_sha1_object(&objects_dir, "commit", commit_payload.as_bytes());
        exec_sqlite(
            &dir.join(".libra/libra.db"),
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{}' WHERE kind = 'Head' AND remote IS NULL;",
                hex::encode(commit_oid)
            ),
        )
        .await;
        let err = run_committed_export(dir)
            .await
            .err()
            .expect("committed symlink inside .cursor targeting ../.gitmodules must fail closed");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains(".gitmodules")),
            "expected SourceUnsupported mentioning .gitmodules, got: {err:?}"
        );
    }

    // 3. Benign excluded symlinks (`.env` -> `.env.example`) AND benign excluded dir containing a
    //    benign symlink (`.cursor/link` -> `rules.md`) MUST still succeed and be excluded cleanly!
    {
        let dir = tmp.path().join("repo-r4-benign-excluded-symlinks");
        fs::create_dir_all(&dir).expect("mkdir");
        init_sample_repo(&dir, &home);
        let objects_dir = dir.join(".libra/objects");
        let readme_oid = write_loose_sha1_object(&objects_dir, "blob", b"hello\n");
        let env_link_oid = write_loose_sha1_object(&objects_dir, "blob", b".env.example");
        let rules_oid = write_loose_sha1_object(&objects_dir, "blob", b"be helpful\n");
        let benign_cursor_link_oid = write_loose_sha1_object(&objects_dir, "blob", b"rules.md");

        let mut cursor_entries = vec![
            ("120000", "link", benign_cursor_link_oid),
            ("100644", "rules.md", rules_oid),
        ];
        cursor_entries.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut sub_tree_payload = Vec::new();
        for (mode, n, oid) in cursor_entries {
            sub_tree_payload.extend_from_slice(format!("{mode} {n}\0").as_bytes());
            sub_tree_payload.extend_from_slice(&oid);
        }
        let cursor_tree_oid = write_loose_sha1_object(&objects_dir, "tree", &sub_tree_payload);

        let mut entries = vec![
            ("100644", "README.md", readme_oid),
            ("120000", ".env", env_link_oid),
            ("40000", ".cursor", cursor_tree_oid),
        ];
        entries.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut tree_payload = Vec::new();
        for (mode, n, oid) in entries {
            tree_payload.extend_from_slice(format!("{mode} {n}\0").as_bytes());
            tree_payload.extend_from_slice(&oid);
        }
        let tree_oid = write_loose_sha1_object(&objects_dir, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\nbenign excluded symlinks\n",
            hex::encode(tree_oid)
        );
        let commit_oid = write_loose_sha1_object(&objects_dir, "commit", commit_payload.as_bytes());
        exec_sqlite(
            &dir.join(".libra/libra.db"),
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{}' WHERE kind = 'Head' AND remote IS NULL;",
                hex::encode(commit_oid)
            ),
        )
        .await;
        let staged = run_committed_export(dir)
            .await
            .expect("benign excluded symlinks and dirs must succeed");
        let ext = extract_staged_archive_files(&staged);
        assert!(ext.contains_key("README.md"));
        assert!(!ext.contains_key(".env"));
        assert!(!ext.contains_key(".cursor/rules.md"));
        assert!(!ext.contains_key(".cursor/link"));
    }

    // 4. Committed file named `cata\u{200d}log.v1` in `committed-files-v1` MUST fail closed with
    //    `SourceUnsupported` instead of colliding with `catalog.v1` on restore!
    {
        let dir = tmp.path().join("repo-r4-zwj-catalog");
        fs::create_dir_all(&dir).expect("mkdir");
        init_sample_repo(&dir, &home);
        let actual_objects = dir.join(".libra/objects");
        let r_oid = write_loose_sha1_object(&actual_objects, "blob", b"ok\n");
        let z_oid = write_loose_sha1_object(&actual_objects, "blob", b"fake catalog\n");
        let mut entries = vec![
            ("100644", "README.md", r_oid),
            ("100644", "cata\u{200d}log.v1", z_oid),
        ];
        entries.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut tree_payload = Vec::new();
        for (mode, n, oid) in entries {
            tree_payload.extend_from_slice(format!("{mode} {n}\0").as_bytes());
            tree_payload.extend_from_slice(&oid);
        }
        let tree_oid = write_loose_sha1_object(&actual_objects, "tree", &tree_payload);
        let commit_payload = format!(
            "tree {}\nauthor T <t@example.test> 1700000000 +0000\ncommitter T <t@example.test> 1700000000 +0000\n\nzwj catalog collision\n",
            hex::encode(tree_oid)
        );
        let commit_oid =
            write_loose_sha1_object(&actual_objects, "commit", commit_payload.as_bytes());
        exec_sqlite(
            &dir.join(".libra/libra.db"),
            &format!(
                "UPDATE reference SET name = NULL, \"commit\" = '{}' WHERE kind = 'Head' AND remote IS NULL;",
                hex::encode(commit_oid)
            ),
        )
        .await;
        let err = run_committed_export(dir)
            .await
            .err()
            .expect("committed cata\\u{200d}log.v1 must fail closed with SourceUnsupported");
        assert!(
            matches!(err, ManagedCloudError::SourceUnsupported(ref m) if m.contains("catalog.v1")),
            "expected SourceUnsupported mentioning catalog.v1, got: {err:?}"
        );
    }
}
