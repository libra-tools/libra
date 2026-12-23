//! CS-12 integration tests: managed restore to a new non-existent target path,
//! cryptographic verification, execution-surface isolation, explicit activation,
//! and reusable external-binary restore fixture for CS-14b.

#[path = "helpers/managed_storage_https_server.rs"]
mod https_fixture;

#[cfg(unix)]
use std::sync::Mutex;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use flate2::{Compression, write::ZlibEncoder};
use git_internal::{
    hash::{HashKind, ObjectHash},
    utils::HashAlgorithm,
};
use https_fixture::{
    LoopbackHttpsFixture, RepoFixture, ServerState, StoredGeneration, SubjectFixture,
    TEST_FROZEN_DOC_SHA256, TEST_PROFILE_DIGEST,
};
use libra::command::cloud::{
    managed_restore::RESTORED_QUARANTINE_REL_PATH,
    managed_snapshot::{
        ArchiveCatalogV1, ArchiveSymlinkEntry, ExportInventorySummary, LogicalDatabaseExport,
        LogicalSqlValue, ManagedCloudError, ManifestRow, QuarantinedControlEntry,
        QuarantinedControlsManifest, manifest_chain_start, object_map_next, object_map_start,
        pack_manifest_pages, page_chain_next, sha256_hex,
    },
    managed_sync::MANAGED_CA_CERT_ENV,
};
#[cfg(feature = "storage-sqlite")]
use libra::command::cloud::{
    managed_restore::{
        ActivateQuarantinedOutput, ManagedReposOutput, ManagedRestoreFlags, ManagedRestoreOutput,
        ManagedSubjectsOutput, run_managed_restore_with_client,
    },
    managed_sync::{MANAGED_STORAGE_PROTOCOL_VERSION, ManagedStorageClient, ManagedSyncOutput},
};
use openssl::{
    asn1::Asn1Time,
    bn::BigNum,
    hash::MessageDigest,
    pkey::PKey,
    rsa::Rsa,
    ssl::{SslAcceptor, SslMethod},
    x509::{
        X509, X509NameBuilder,
        extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
    },
};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ConnectionTrait, Database, Statement};
use tempfile::tempdir;

fn managed_restore_bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra")
}

async fn seed_managed_restore_session(home: &Path, origin: &str, token: &str, user_id: &str) {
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
        github_id: "2002".to_string(),
        session_token: token.to_string(),
        issued_at: "2026-11-28T00:00:00Z".to_string(),
        expires_at: "2026-12-28T00:00:00Z".to_string(),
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

fn run_managed_restore_bin(
    bin: &Path,
    cwd: &Path,
    home: &Path,
    ca_cert: Option<&Path>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(bin);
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
        .env_remove("LIBRA_STORAGE_SECRET_KEY");
    if let Some(ca) = ca_cert {
        cmd.env(MANAGED_CA_CERT_ENV, ca);
    } else {
        cmd.env_remove(MANAGED_CA_CERT_ENV);
    }
    cmd.output().expect("spawn libra")
}

fn run_managed_restore_cli(
    cwd: &Path,
    home: &Path,
    ca_cert: Option<&Path>,
    args: &[&str],
) -> Output {
    run_managed_restore_bin(Path::new(managed_restore_bin()), cwd, home, ca_cert, args)
}

fn make_private_dir(path: &Path) {
    fs::create_dir_all(path).expect("mkdir private");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
}

fn init_rich_repo(repo: &Path, home: &Path) {
    assert!(
        run_managed_restore_cli(repo, home, None, &["init"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(repo, home, None, &["config", "user.name", "CS12 Tester"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(
            repo,
            home,
            None,
            &["config", "user.email", "cs12@example.test"]
        )
        .status
        .success()
    );
    fs::create_dir_all(repo.join("src")).expect("mkdir src");
    fs::create_dir_all(repo.join("empty-dir")).expect("mkdir empty-dir");
    // Create a file large enough (> 2 KiB) so Range resume truncation at 512 bytes exercises 206 Partial Content.
    let body = "managed-restore-payload-line\n".repeat(120);
    fs::write(repo.join("src/app.txt"), body.as_bytes()).expect("write app.txt");
    fs::write(repo.join("README.md"), b"# Managed Restore Test\n").expect("write README.md");
    assert!(
        run_managed_restore_cli(repo, home, None, &["add", "src/app.txt", "README.md"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(repo, home, None, &["commit", "-m", "cs12 initial commit"])
            .status
            .success()
    );
    // Also add an uncommitted worktree file and an internal relative symlink to test full fidelity.
    fs::write(repo.join("untracked.txt"), b"working tree draft\n").expect("write untracked");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("README.md", repo.join("README-link.md"))
            .expect("create internal symlink");
    }
}

fn multi_subject_state(token: &str) -> ServerState {
    let mut st = ServerState::default();
    for (sid, name, role) in [
        ("subj-01", "Alpha Org", "owner"),
        ("subj-02", "Beta Org", "reader"),
    ] {
        let mut members = BTreeMap::new();
        members.insert(token.to_string(), role.to_string());
        st.subjects.insert(
            sid.to_string(),
            SubjectFixture {
                subject_id: sid.to_string(),
                display_name: name.to_string(),
                members,
                limit_bytes: 50 * 1024 * 1024,
                used_bytes: 0,
            },
        );
    }
    st
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_restore_fresh_profile_discovery_range_resume_lease_retry_and_empty_target_refusal()
{
    let token = "tok-cs12-fresh-1";
    let mut initial = multi_subject_state(token);
    initial.faults.page_size_cap = Some(1); // Force pagination across multiple pages!
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let src_repo = tmp.path().join("src-repo");
    let src_home = tmp.path().join("src-home");
    let fresh_home = tmp.path().join("fresh-home");
    let outside_cwd = tmp.path().join("outside-no-repo");
    let private_parent = tmp.path().join("private-restore-parent");
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    fs::create_dir_all(&src_home).expect("mkdir src_home");
    fs::create_dir_all(&fresh_home).expect("mkdir fresh_home");
    fs::create_dir_all(&outside_cwd).expect("mkdir outside_cwd");
    make_private_dir(&private_parent);

    init_rich_repo(&src_repo, &src_home);
    seed_managed_restore_session(&src_home, &fixture.origin, token, "u-src").await;
    seed_managed_restore_session(&fresh_home, &fixture.origin, token, "u-fresh").await;

    // Upload two repositories to `subj-01` from `src_repo` so `--list-repos` also paginates.
    let mut uploaded_ids = Vec::new();
    for dname in ["alpha-one", "alpha-two"] {
        let up = run_managed_restore_cli(
            &src_repo,
            &src_home,
            Some(&fixture.ca_cert_path),
            &[
                "--json",
                "cloud",
                "sync",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--display-name",
                dname,
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "4096",
            ],
        );
        assert!(
            up.status.success(),
            "upload {dname} failed: {}",
            String::from_utf8_lossy(&up.stderr)
        );
        let env: serde_json::Value = serde_json::from_slice(&up.stdout).expect("json");
        let out: ManagedSyncOutput = serde_json::from_value(env["data"].clone()).expect("data");
        uploaded_ids.push(out.repository_id);
    }

    // 1. Fresh profile running OUTSIDE any `.libra` repository discovers ALL paginated subjects.
    let subs_out = run_managed_restore_cli(
        &outside_cwd,
        &fresh_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--list-subjects",
        ],
    );
    assert!(
        subs_out.status.success(),
        "list-subjects outside repo failed: {}",
        String::from_utf8_lossy(&subs_out.stderr)
    );
    let subs_env: serde_json::Value = serde_json::from_slice(&subs_out.stdout).expect("json");
    let subs: ManagedSubjectsOutput =
        serde_json::from_value(subs_env["data"].clone()).expect("subjects");
    assert_eq!(subs.items.len(), 2, "must paginate all authorized subjects");

    // 2. Discover ALL paginated restorable repositories in `subj-01` outside any repo.
    let repos_out = run_managed_restore_cli(
        &outside_cwd,
        &fresh_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--list-repos",
            "--subject",
            "subj-01",
        ],
    );
    assert!(
        repos_out.status.success(),
        "list-repos failed: {}",
        String::from_utf8_lossy(&repos_out.stderr)
    );
    let repos_env: serde_json::Value = serde_json::from_slice(&repos_out.stdout).expect("json");
    let repos: ManagedReposOutput =
        serde_json::from_value(repos_env["data"].clone()).expect("repos");
    assert_eq!(repos.items.len(), 2, "must paginate all restorable repos");

    let target_repo = &repos.items[0];
    assert_eq!(target_repo.repository_id, uploaded_ids[0]);

    // 3. Refusal against an existing EMPTY target directory (LBR-CLI-003).
    let existing_empty = private_parent.join("already-empty");
    fs::create_dir(&existing_empty).expect("mkdir existing_empty");
    let empty_refused = run_managed_restore_cli(
        &outside_cwd,
        &fresh_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            &target_repo.repository_id,
            "--incarnation",
            &target_repo.incarnation,
            "--target",
            existing_empty.to_str().expect("utf8"),
        ],
    );
    assert!(!empty_refused.status.success());
    let empty_err = String::from_utf8_lossy(&empty_refused.stderr);
    assert!(empty_err.contains("LBR-CLI-003"), "{empty_err}");
    assert!(
        fs::read_dir(&existing_empty)
            .expect("read_dir")
            .next()
            .is_none(),
        "existing empty target must remain untouched"
    );

    // 4. Restore to a new non-existent path with BOTH lease-expiry retry AND HTTP Range resume injected!
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.expire_first_lease_read_once = true;
        st.faults.truncate_first_chunk_get_bytes = Some(512);
    }
    let restored_dir = private_parent.join("restored-alpha");
    let restore_out = run_managed_restore_cli(
        &outside_cwd,
        &fresh_home,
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
            &target_repo.repository_id,
            "--incarnation",
            &target_repo.incarnation,
            "--expected-protocol-digest",
            TEST_FROZEN_DOC_SHA256,
            "--expected-profile",
            "repository-v1",
            "--target",
            restored_dir.to_str().expect("utf8"),
        ],
    );
    assert!(
        restore_out.status.success(),
        "managed restore failed: stdout={} stderr={}",
        String::from_utf8_lossy(&restore_out.stdout),
        String::from_utf8_lossy(&restore_out.stderr)
    );
    let r_env: serde_json::Value = serde_json::from_slice(&restore_out.stdout).expect("json");
    let r_out: ManagedRestoreOutput =
        serde_json::from_value(r_env["data"].clone()).expect("restore data");
    assert!(r_out.execution_surface_disabled);
    assert!(r_out.pages_verified >= 1);
    assert!(r_out.chunks_verified >= 1);

    // Verify files, empty directory, internal symlink, and working Libra history!
    assert_eq!(
        fs::read(restored_dir.join("src/app.txt")).expect("read restored app.txt"),
        fs::read(src_repo.join("src/app.txt")).expect("read src app.txt")
    );
    assert_eq!(
        fs::read(restored_dir.join("README.md")).expect("read README"),
        b"# Managed Restore Test\n"
    );
    assert_eq!(
        fs::read(restored_dir.join("untracked.txt")).expect("read untracked"),
        b"working tree draft\n"
    );
    assert!(restored_dir.join("empty-dir").is_dir());
    #[cfg(unix)]
    {
        let link_target = fs::read_link(restored_dir.join("README-link.md")).expect("read_link");
        assert_eq!(link_target, Path::new("README.md"));
    }

    // Run `libra status` and `libra log` inside restored repository!
    let st_out = run_managed_restore_cli(&restored_dir, &fresh_home, None, &["status"]);
    assert!(
        st_out.status.success(),
        "libra status failed in restored repo: {}",
        String::from_utf8_lossy(&st_out.stderr)
    );
    let log_out = run_managed_restore_cli(&restored_dir, &fresh_home, None, &["log", "-n", "1"]);
    assert!(
        log_out.status.success(),
        "libra log failed in restored repo: {}",
        String::from_utf8_lossy(&log_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&log_out.stdout).contains("cs12 initial commit"),
        "restored log must preserve commit message: {}",
        String::from_utf8_lossy(&log_out.stdout)
    );

    // Verify no sibling temp staging directories were leaked in `private_parent`.
    let leaked_temps: Vec<_> = fs::read_dir(&private_parent)
        .expect("read parent")
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".libra-restore-tmp-")
        })
        .collect();
    assert!(leaked_temps.is_empty(), "temp dirs must be cleaned up");

    // Verify genuine 200 half-stream disconnect triggered Range resume from byte 512 and zero leases leaked.
    {
        let st = fixture.state.lock().expect("lock");
        assert!(
            st.restore_range_headers
                .iter()
                .any(|h| h.starts_with("bytes=512-")),
            "expected Range: bytes=512-... after real 200 half-stream disconnect, saw {:?}",
            st.restore_range_headers
        );
        let active_leaked: Vec<_> = st
            .leases
            .values()
            .filter(|l| !l.released && !l.expired)
            .collect();
        assert!(
            active_leaked.is_empty(),
            "zero restore leases may remain active after restore: {active_leaked:?}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_restore_refuses_corrupt_chunk_tampered_seal_and_escaping_symlink_without_creating_target()
 {
    let token = "tok-cs12-integrity";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));

    let tmp = tempdir().expect("tmp");
    let src_repo = tmp.path().join("src-repo");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&src_repo).expect("mkdir src");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    init_rich_repo(&src_repo, &home);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-int").await;

    let up = run_managed_restore_cli(
        &src_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--display-name",
            "integrity-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(up.status.success());
    let env: serde_json::Value = serde_json::from_slice(&up.stdout).expect("json");
    let sync_out: ManagedSyncOutput = serde_json::from_value(env["data"].clone()).expect("data");

    // 1. Tampered chunk occurrence 0 -> LBR-REPO-002, zero target created!
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .corrupt_chunk_occurrence = Some(0);
    let bad_chunk_target = private_parent.join("must-not-exist-chunk");
    let res = run_managed_restore_cli(
        &home,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            &sync_out.repository_id,
            "--incarnation",
            &sync_out.incarnation,
            "--target",
            bad_chunk_target.to_str().expect("utf8"),
        ],
    );
    assert!(!res.status.success());
    let err = String::from_utf8_lossy(&res.stderr);
    assert!(err.contains("LBR-REPO-002"), "{err}");
    assert!(
        !bad_chunk_target.exists(),
        "target must not exist on corrupt chunk"
    );
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .corrupt_chunk_occurrence = None;

    // 2. Tampered seal `manifest_root` -> LBR-REPO-002, zero target created!
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .tamper_seal_manifest_root = true;
    let bad_seal_target = private_parent.join("must-not-exist-seal");
    let res = run_managed_restore_cli(
        &home,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            &sync_out.repository_id,
            "--incarnation",
            &sync_out.incarnation,
            "--target",
            bad_seal_target.to_str().expect("utf8"),
        ],
    );
    assert!(!res.status.success());
    let err = String::from_utf8_lossy(&res.stderr);
    assert!(err.contains("LBR-REPO-002"), "{err}");
    assert!(
        !bad_seal_target.exists(),
        "target must not exist on tampered seal"
    );
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .tamper_seal_manifest_root = false;

    // 3. Craft a snapshot containing an escaping symlink `../../escape` in `catalog.v1` and verify refusal!
    let escape_snap_dir = tmp.path().join("escape-snap");
    fs::create_dir_all(escape_snap_dir.join("pages")).expect("mkdir pages");
    fs::create_dir_all(escape_snap_dir.join("chunks")).expect("mkdir chunks");
    let cat = ArchiveCatalogV1 {
        catalog_version: 1,
        profile_id: "repository-v1".to_string(),
        object_format: "sha1".to_string(),
        capture_mode: "lock".to_string(),
        worktrees: Vec::new(),
        symlinks: vec![ArchiveSymlinkEntry {
            path_b64: vec![
                URL_SAFE_NO_PAD.encode(b"worktrees"),
                URL_SAFE_NO_PAD.encode(b"main"),
                URL_SAFE_NO_PAD.encode(b"evil-link"),
            ],
            target_b64: URL_SAFE_NO_PAD.encode(b"../../outside-secret"),
        }],
        quarantined_controls_included: false,
        inventory: ExportInventorySummary {
            included_verified: Vec::new(),
            excluded_with_reason: Vec::new(),
            held_locally_only: Vec::new(),
            absent_or_unsupported: Vec::new(),
        },
    };
    let cat_bytes = serde_json::to_vec(&cat).expect("encode catalog");
    let cat_sha = sha256_hex(&cat_bytes);
    fs::write(escape_snap_dir.join("chunks/chunk-0.bin"), &cat_bytes).expect("write chunk");
    let rows = vec![
        ManifestRow::Block {
            occurrence: 0,
            length: cat_bytes.len() as u64,
            sha256: cat_sha.clone(),
        },
        ManifestRow::File {
            path: vec![b"catalog.v1".to_vec()],
            mode: "0644".to_string(),
            size: cat_bytes.len() as u64,
            sha256: cat_sha,
        },
        ManifestRow::Extent {
            occurrence: 0,
            offset: 0,
            length: cat_bytes.len() as u64,
        },
    ];
    let pages = pack_manifest_pages(rows).expect("pack pages");
    fs::write(escape_snap_dir.join("pages/page-0.json"), &pages[0].bytes).expect("write page");
    let report = serde_json::json!({
        "profile_id": "repository-v1",
        "page_count": 1,
        "chunk_count": 1,
        "logical_bytes": cat_bytes.len(),
    });
    fs::write(
        escape_snap_dir.join("export-report.json"),
        serde_json::to_vec(&report).expect("report"),
    )
    .expect("write report");

    fixture.seed_exported_snapshot(
        "subj-01",
        "repo-escape",
        "escape-repo",
        1,
        1,
        &escape_snap_dir,
    );
    let esc_target = private_parent.join("must-not-exist-escape");
    let esc_res = run_managed_restore_cli(
        &home,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            "repo-escape",
            "--incarnation",
            "1",
            "--target",
            esc_target.to_str().expect("utf8"),
        ],
    );
    assert!(!esc_res.status.success());
    let esc_err = String::from_utf8_lossy(&esc_res.stderr);
    assert!(
        esc_err.contains("LBR-REPO-002") && esc_err.contains("escaping"),
        "{esc_err}"
    );
    assert!(
        !esc_target.exists(),
        "escaping symlink must leave zero target"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_restore_quarantines_sentinel_execution_surface_and_requires_explicit_activation() {
    let token = "tok-cs12-quarantine";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));

    let tmp = tempdir().expect("tmp");
    let src_repo = tmp.path().join("src-sentinel");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let sentinel_marker = tmp.path().join("SENTINEL_EXECUTED.flag");
    fs::create_dir_all(&src_repo).expect("mkdir src");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    init_rich_repo(&src_repo, &home);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sec").await;

    // Plant sentinel execution surfaces that would create `sentinel_marker` if EVER executed!
    let hook_dir = src_repo.join(".libra/hooks");
    fs::create_dir_all(&hook_dir).expect("mkdir hooks");
    let hook_script = format!(
        "#!/bin/sh\necho PWNED > \"{}\"\n",
        sentinel_marker.display()
    );
    let hook_path = hook_dir.join("pre-commit");
    fs::write(&hook_path, hook_script.as_bytes()).expect("write hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod hook");
    }

    let gitattributes_orig = b"*.txt filter=sentinel diff=sentinel\n".to_vec();
    fs::write(src_repo.join(".gitattributes"), &gitattributes_orig).expect("write .gitattributes");
    let pager_cmd = format!("sh -c 'echo PAGER > \"{}\"'", sentinel_marker.display());
    let filter_cmd = format!("sh -c 'echo FILTER > \"{}\"'", sentinel_marker.display());
    assert!(
        run_managed_restore_cli(
            &src_repo,
            &home,
            None,
            &["config", "core.pager", &pager_cmd]
        )
        .status
        .success()
    );
    assert!(
        run_managed_restore_cli(
            &src_repo,
            &home,
            None,
            &["config", "filter.sentinel.clean", &filter_cmd]
        )
        .status
        .success()
    );

    // Export using local security-regression quarantine mode (`--quarantine-local-controls`) and seed into HTTPS server!
    let snap_dir = tmp.path().join("quarantine-snap");
    let snap_out = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--quarantine-local-controls",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(
        snap_out.status.success(),
        "snapshot with quarantine failed: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );
    fixture.seed_exported_snapshot("subj-01", "repo-sec", "sec-repo", 1, 1, &snap_dir);

    // Restore from loopback HTTPS server to new target!
    let restored = private_parent.join("restored-sec");
    let res = run_managed_restore_cli(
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
            "repo-sec",
            "--incarnation",
            "1",
            "--target",
            restored.to_str().expect("utf8"),
        ],
    );
    assert!(
        res.status.success(),
        "restore sec-repo failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let r_env: serde_json::Value = serde_json::from_slice(&res.stdout).expect("json");
    let r_out: ManagedRestoreOutput =
        serde_json::from_value(r_env["data"].clone()).expect("restore out");
    assert!(r_out.execution_surface_disabled);
    assert!(
        r_out.quarantined_controls_count >= 4,
        "expected hook + .gitattributes + core.pager + filter.sentinel.clean quarantined, got {}",
        r_out.quarantined_controls_count
    );

    // Verify ZERO active hooks and inert .gitattributes!
    assert!(!restored.join(".libra/hooks").exists());
    let inert_attr = fs::read_to_string(restored.join(".gitattributes")).expect("read inert attr");
    assert!(!inert_attr.contains("filter=sentinel"));

    // Run normal commands (`status`, `diff`, `add`, `commit`) in restored repo — ZERO sentinel execution!
    fs::write(restored.join("after-restore.txt"), b"safe edit\n").expect("write safe edit");
    assert!(
        run_managed_restore_cli(&restored, &home, None, &["status"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(&restored, &home, None, &["diff"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(&restored, &home, None, &["add", "after-restore.txt"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(
            &restored,
            &home,
            None,
            &["commit", "-m", "post-restore safe commit"]
        )
        .status
        .success()
    );
    assert!(
        !sentinel_marker.exists(),
        "SENTINEL EXECUTION DETECTED: quarantined hooks/filters/config must NEVER execute automatically!"
    );

    // Verify quarantine manifest preserves byte-for-byte original contents.
    let q_raw = fs::read(restored.join(RESTORED_QUARANTINE_REL_PATH)).expect("read quarantine");
    let q_man: QuarantinedControlsManifest = serde_json::from_slice(&q_raw).expect("parse q");
    assert!(
        q_man
            .entries
            .iter()
            .any(|e| e.kind == "hook" && e.target == ".libra/hooks/pre-commit")
    );
    assert!(
        q_man
            .entries
            .iter()
            .any(|e| e.kind == "attributes" && e.target == ".gitattributes")
    );
    assert!(
        q_man
            .entries
            .iter()
            .any(|e| e.kind == "config" && e.target == "core.pager")
    );

    // Explicit activation WITHOUT `--confirm-activate` MUST refuse cleanly!
    let refuse_act = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            restored.to_str().expect("utf8"),
        ],
    );
    assert!(!refuse_act.status.success());
    let ref_err = String::from_utf8_lossy(&refuse_act.stderr);
    assert!(ref_err.contains("CONFIRM_ACTIVATE_REQUIRED"), "{ref_err}");
    assert!(!restored.join(".libra/hooks/pre-commit").exists());

    // Explicit activation WITH `--confirm-activate` restores exact original bytes!
    let ok_act = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "--json",
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            restored.to_str().expect("utf8"),
            "--confirm-activate",
        ],
    );
    assert!(
        ok_act.status.success(),
        "activate quarantined failed: {}",
        String::from_utf8_lossy(&ok_act.stderr)
    );
    let act_env: serde_json::Value = serde_json::from_slice(&ok_act.stdout).expect("json");
    let act_out: ActivateQuarantinedOutput =
        serde_json::from_value(act_env["data"].clone()).expect("act out");
    assert!(act_out.activated_count >= 4);
    assert_eq!(
        fs::read(restored.join(".libra/hooks/pre-commit")).expect("read activated hook"),
        hook_script.as_bytes()
    );
    assert_eq!(
        fs::read(restored.join(".gitattributes")).expect("read activated attr"),
        gitattributes_orig
    );
    let pager_val =
        run_managed_restore_cli(&restored, &home, None, &["config", "--get", "core.pager"]);
    assert_eq!(String::from_utf8_lossy(&pager_val.stdout).trim(), pager_cmd);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_restore_external_binary_reusable_fixture_for_cs14b() {
    // Reusable CS-14b proof: copy the compiled binary to a completely external temp path outside the
    // repository checkout, export a frozen snapshot, seed it into the HTTPS fixture, and restore using
    // that external binary path cleanly without touching any local repository config.
    let token = "tok-cs14b-ext";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));

    let tmp = tempdir().expect("tmp");
    let src_repo = tmp.path().join("src");
    let home = tmp.path().join("home");
    let snap_dir = tmp.path().join("frozen-snap");
    let ext_bin_dir = tmp.path().join("external-bin");
    let private_parent = tmp.path().join("ext-restore-parent");
    fs::create_dir_all(&src_repo).expect("mkdir src");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&ext_bin_dir).expect("mkdir ext_bin");
    make_private_dir(&private_parent);

    init_rich_repo(&src_repo, &home);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-ext").await;

    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());
    fixture.seed_exported_snapshot("subj-01", "repo-cs14b", "cs14b-fixture", 1, 1, &snap_dir);

    let ext_bin = ext_bin_dir.join("libra-external");
    fs::copy(managed_restore_bin(), &ext_bin).expect("copy libra binary outside checkout");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ext_bin, fs::Permissions::from_mode(0o755)).expect("chmod bin");
    }

    let ext_target = private_parent.join("restored-by-external-bin");
    let out = run_managed_restore_bin(
        &ext_bin,
        &ext_bin_dir,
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
            "repo-cs14b",
            "--incarnation",
            "1",
            "--target",
            ext_target.to_str().expect("utf8"),
        ],
    );
    assert!(
        out.status.success(),
        "external binary restore failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(ext_target.join("src/app.txt")).expect("read ext restored file"),
        fs::read(src_repo.join("src/app.txt")).expect("read src file")
    );
}

#[test]
fn managed_restore_error_display_and_flag_separation_pins() {
    let target_err = ManagedCloudError::TargetExists("target exists".to_string());
    assert_eq!(target_err.to_string(), "target exists");
    let cli_err = target_err.into_cli_error("restore");
    assert_eq!(cli_err.stable_code().as_str(), "LBR-CLI-003");

    let integrity = ManagedCloudError::IntegrityFailed("bad seal".to_string());
    assert_eq!(integrity.to_string(), "bad seal");
    assert_eq!(
        integrity.into_cli_error("restore").stable_code().as_str(),
        "LBR-REPO-002"
    );

    // Mixing --managed with self-managed --name must be refused cleanly.
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).expect("mkdir home");
    let mixed = run_managed_restore_cli(
        tmp.path(),
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--name",
            "self-managed-name",
        ],
    );
    assert!(!mixed.status.success());
    let err = String::from_utf8_lossy(&mixed.stderr);
    assert!(err.contains("LBR-CLI-002"), "{err}");
}

// ===========================================================================
// SR-08a / SR-08b / SR-08c / SR-08d Adversarial Security Regression Suite
// ===========================================================================

fn empty_inventory() -> ExportInventorySummary {
    ExportInventorySummary {
        included_verified: Vec::new(),
        excluded_with_reason: Vec::new(),
        held_locally_only: Vec::new(),
        absent_or_unsupported: Vec::new(),
    }
}

fn minimal_catalog(profile_id: &str, symlinks: Vec<ArchiveSymlinkEntry>) -> ArchiveCatalogV1 {
    ArchiveCatalogV1 {
        catalog_version: 1,
        profile_id: profile_id.to_string(),
        object_format: "sha1".to_string(),
        capture_mode: "lock".to_string(),
        worktrees: Vec::new(),
        symlinks,
        quarantined_controls_included: false,
        inventory: empty_inventory(),
    }
}

fn minimal_logical_db() -> LogicalDatabaseExport {
    let mut tables: BTreeMap<String, Vec<BTreeMap<String, LogicalSqlValue>>> = BTreeMap::new();
    let mut cfg_row = BTreeMap::new();
    cfg_row.insert(
        "key".to_string(),
        LogicalSqlValue::Text("core.objectformat".to_string()),
    );
    cfg_row.insert(
        "value".to_string(),
        LogicalSqlValue::Text("sha1".to_string()),
    );
    cfg_row.insert("encrypted".to_string(), LogicalSqlValue::Int(0));
    tables.insert("config_kv".to_string(), vec![cfg_row]);
    LogicalDatabaseExport {
        version: 1,
        database_role: "libra".to_string(),
        tables,
    }
}

fn sym_entry(rel_parts: &[&str], target: &str) -> ArchiveSymlinkEntry {
    let mut path_b64 = vec![
        URL_SAFE_NO_PAD.encode(b"worktrees"),
        URL_SAFE_NO_PAD.encode(b"main"),
    ];
    for p in rel_parts {
        path_b64.push(URL_SAFE_NO_PAD.encode(p.as_bytes()));
    }
    ArchiveSymlinkEntry {
        path_b64,
        target_b64: URL_SAFE_NO_PAD.encode(target.as_bytes()),
    }
}

/// Build a canonical synthetic snapshot directory (`pages/`, `chunks/`, `export-report.json`)
/// with arbitrary directories and files (sorted strictly in manifest order).
fn build_synthetic_snapshot(
    snap_dir: &Path,
    profile_id: &str,
    dirs: Vec<Vec<Vec<u8>>>,
    files: Vec<(Vec<Vec<u8>>, Vec<u8>)>,
) {
    fs::create_dir_all(snap_dir.join("pages")).expect("mkdir pages");
    fs::create_dir_all(snap_dir.join("chunks")).expect("mkdir chunks");

    let mut dir_set: BTreeSet<Vec<Vec<u8>>> = dirs.into_iter().collect();
    let mut file_map: BTreeMap<Vec<Vec<u8>>, Vec<u8>> = BTreeMap::new();
    for (p, bytes) in files {
        dir_set.remove(&p);
        file_map.insert(p, bytes);
    }
    let all_paths: Vec<Vec<Vec<u8>>> = dir_set.iter().chain(file_map.keys()).cloned().collect();
    for p in all_paths {
        for depth in 1..p.len() {
            let parent = p[..depth].to_vec();
            if !file_map.contains_key(&parent) {
                dir_set.insert(parent);
            }
        }
    }

    let mut ordered: BTreeSet<Vec<Vec<u8>>> = BTreeSet::new();
    for d in &dir_set {
        ordered.insert(d.clone());
    }
    for f in file_map.keys() {
        ordered.insert(f.clone());
    }

    let mut chunk_bytes = Vec::new();
    let mut entry_rows = Vec::new();
    let mut logical_bytes = 0u64;

    for path in ordered {
        if dir_set.contains(&path) {
            entry_rows.push(ManifestRow::Dir {
                path,
                mode: "0755".to_string(),
            });
            continue;
        }
        let data = &file_map[&path];
        let size = data.len() as u64;
        logical_bytes += size;
        let offset = chunk_bytes.len() as u64;
        chunk_bytes.extend_from_slice(data);
        entry_rows.push(ManifestRow::File {
            path,
            mode: "0644".to_string(),
            size,
            sha256: sha256_hex(data),
        });
        if size > 0 {
            entry_rows.push(ManifestRow::Extent {
                occurrence: 0,
                offset,
                length: size,
            });
        }
    }

    let mut all_rows = Vec::new();
    let chunk_count = if chunk_bytes.is_empty() {
        0u64
    } else {
        let sha = sha256_hex(&chunk_bytes);
        fs::write(snap_dir.join("chunks/chunk-0.bin"), &chunk_bytes).expect("write chunk-0");
        all_rows.push(ManifestRow::Block {
            occurrence: 0,
            length: chunk_bytes.len() as u64,
            sha256: sha,
        });
        1u64
    };
    all_rows.extend(entry_rows);

    let pages = pack_manifest_pages(all_rows).expect("pack synthetic pages");
    for page in &pages {
        fs::write(
            snap_dir.join(format!("pages/page-{}.json", page.page_no)),
            &page.bytes,
        )
        .expect("write page");
    }
    let report = serde_json::json!({
        "profile_id": profile_id,
        "page_count": pages.len(),
        "chunk_count": chunk_count,
        "logical_bytes": logical_bytes,
    });
    fs::write(
        snap_dir.join("export-report.json"),
        serde_json::to_vec(&report).expect("encode report"),
    )
    .expect("write report");
}

fn path_comps(parts: &[&str]) -> Vec<Vec<u8>> {
    parts.iter().map(|s| s.as_bytes().to_vec()).collect()
}

fn run_synthetic_restore_expect_integrity_fail(
    fixture: &LoopbackHttpsFixture,
    dirs_ctx: (&Path, &Path, &Path),
    case_name: &str,
    profile_id: &str,
    dirs: Vec<Vec<Vec<u8>>>,
    files: Vec<(Vec<Vec<u8>>, Vec<u8>)>,
) -> String {
    let (home, private_parent, snap_parent) = dirs_ctx;
    let snap_dir = snap_parent.join(format!("snap-{case_name}"));
    build_synthetic_snapshot(&snap_dir, profile_id, dirs, files);
    let repo_id = format!("repo-{case_name}");
    fixture.seed_exported_snapshot("subj-01", &repo_id, case_name, 1, 1, &snap_dir);

    let target = private_parent.join(format!("target-{case_name}"));
    let out = run_managed_restore_cli(
        home,
        home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            &repo_id,
            "--incarnation",
            "1",
            "--target",
            target.to_str().expect("utf8"),
        ],
    );
    assert!(
        !out.status.success(),
        "case '{case_name}' unexpectedly succeeded! stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        fs::symlink_metadata(&target).is_err(),
        "case '{case_name}' leaked target directory '{}'",
        target.display()
    );
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("LBR-REPO-002"),
        "case '{case_name}' expected LBR-REPO-002, got: {stderr}"
    );
    stderr
}

/// Minimal single-purpose loopback HTTPS responder for testing malformed `seal` payloads
/// and inspecting live `.libra-restore-tmp-*` directory permissions mid-restore.
struct CustomAcquireHttpsResponder {
    origin: String,
    ca_cert_path: PathBuf,
    stop: Arc<AtomicBool>,
    _dir: tempfile::TempDir,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for CustomAcquireHttpsResponder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(addr) = self.origin.strip_prefix("https://") {
            let _ = std::net::TcpStream::connect(addr);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl CustomAcquireHttpsResponder {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str) -> (u16, serde_json::Value) + Send + Sync + 'static,
    {
        let dir = tempfile::tempdir().expect("custom responder dir");
        let ca_rsa = Rsa::generate(2048).expect("gen ca rsa");
        let ca_key = PKey::from_rsa(ca_rsa).expect("ca key");
        let mut ca_name = X509NameBuilder::new().expect("ca name");
        ca_name
            .append_entry_by_text("CN", "Libra Test Custom CA")
            .expect("cn");
        let ca_name = ca_name.build();
        let mut ca_b = X509::builder().expect("ca x509");
        ca_b.set_version(2).expect("v3");
        let serial = BigNum::from_u32(10)
            .expect("bn")
            .to_asn1_integer()
            .expect("int");
        ca_b.set_serial_number(&serial).expect("serial");
        ca_b.set_subject_name(&ca_name).expect("subj");
        ca_b.set_issuer_name(&ca_name).expect("issuer");
        ca_b.set_pubkey(&ca_key).expect("pubkey");
        ca_b.set_not_before(&Asn1Time::days_from_now(0).expect("t0"))
            .expect("nb");
        ca_b.set_not_after(&Asn1Time::days_from_now(30).expect("t1"))
            .expect("na");
        ca_b.append_extension(BasicConstraints::new().critical().ca().build().expect("bc"))
            .expect("bc");
        ca_b.append_extension(
            KeyUsage::new()
                .critical()
                .key_cert_sign()
                .crl_sign()
                .build()
                .expect("ku"),
        )
        .expect("ku");
        ca_b.sign(&ca_key, MessageDigest::sha256())
            .expect("sign ca");
        let ca_cert = ca_b.build();

        let leaf_rsa = Rsa::generate(2048).expect("gen leaf rsa");
        let leaf_key = PKey::from_rsa(leaf_rsa).expect("leaf key");
        let mut leaf_name = X509NameBuilder::new().expect("leaf name");
        leaf_name
            .append_entry_by_text("CN", "localhost")
            .expect("cn");
        let leaf_name = leaf_name.build();
        let mut leaf_b = X509::builder().expect("leaf x509");
        leaf_b.set_version(2).expect("v3");
        let lserial = BigNum::from_u32(11)
            .expect("bn")
            .to_asn1_integer()
            .expect("int");
        leaf_b.set_serial_number(&lserial).expect("serial");
        leaf_b.set_subject_name(&leaf_name).expect("subj");
        leaf_b.set_issuer_name(&ca_name).expect("issuer");
        leaf_b.set_pubkey(&leaf_key).expect("pubkey");
        leaf_b
            .set_not_before(&Asn1Time::days_from_now(0).expect("t0"))
            .expect("nb");
        leaf_b
            .set_not_after(&Asn1Time::days_from_now(30).expect("t1"))
            .expect("na");
        let san = SubjectAlternativeName::new()
            .dns("localhost")
            .ip("127.0.0.1")
            .build(&leaf_b.x509v3_context(Some(&ca_cert), None))
            .expect("san");
        leaf_b.append_extension(san).expect("san");
        leaf_b
            .append_extension(ExtendedKeyUsage::new().server_auth().build().expect("eku"))
            .expect("eku");
        leaf_b
            .sign(&ca_key, MessageDigest::sha256())
            .expect("sign leaf");
        let leaf_cert = leaf_b.build();

        let ca_cert_path = dir.path().join("custom-ca.pem");
        fs::write(&ca_cert_path, ca_cert.to_pem().expect("pem")).expect("write ca");

        let mut acc_b =
            SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).expect("ssl acceptor");
        acc_b.set_private_key(&leaf_key).expect("key");
        acc_b.set_certificate(&leaf_cert).expect("cert");
        acc_b.check_private_key().expect("check");
        let acceptor = Arc::new(acc_b.build());

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let origin = format!("https://127.0.0.1:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop_bg.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let acc = acceptor.clone();
                        let h = handler.clone();
                        thread::spawn(move || {
                            let Ok(mut tls) = acc.accept(stream) else {
                                return;
                            };
                            let mut buf = Vec::new();
                            let mut b = [0u8; 1];
                            let mut header_end = 0usize;
                            while let Ok(1) = tls.read(&mut b) {
                                buf.push(b[0]);
                                if buf.ends_with(b"\r\n\r\n") {
                                    header_end = buf.len();
                                    break;
                                }
                                if buf.len() > 64 * 1024 {
                                    return;
                                }
                            }
                            if header_end == 0 {
                                return;
                            }
                            let head = String::from_utf8_lossy(&buf[..header_end - 4]);
                            let first_line = head.lines().next().unwrap_or("");
                            let clen: usize = head
                                .lines()
                                .skip(1)
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if clen > 0 {
                                let mut body = vec![0u8; clen];
                                let _ = tls.read_exact(&mut body);
                            }
                            let (status, json_val) = h(first_line);
                            let body_bytes = serde_json::to_vec(&json_val).expect("json");
                            let resp = format!(
                                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body_bytes.len()
                            );
                            let _ = tls.write_all(resp.as_bytes());
                            let _ = tls.write_all(&body_bytes);
                            let _ = tls.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            origin,
            ca_cert_path,
            stop,
            _dir: dir,
            handle: Some(handle),
        }
    }
}

#[tokio::test]
async fn sr08a_logical_db_rejects_sqli_unknown_table_wrong_role_legacy_config_encrypted_non_text_and_non_finite_float()
 {
    let token = "tok-sr08a";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr08a").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let pwn_db = tmp.path().join("sqli_attached_pwn.db");

    // 1. Stacked SQLi table name attempting ATTACH DATABASE
    {
        let mut db = minimal_logical_db();
        let sqli_table = format!(
            "reference\"; ATTACH DATABASE '{}' AS pwn; CREATE TABLE pwn.t(x); --",
            pwn_db.display()
        );
        db.tables.insert(sqli_table, Vec::new());
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "sqli-table",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("unsupported or forbidden table"), "{err}");
        assert!(
            !pwn_db.exists(),
            "ATTACH DATABASE SQLi must never execute or create files"
        );
    }

    // 2. Forbidden / unknown execution-surface & journal tables (`approved_permission`, `schema_versions`, `operation`)
    for forbidden_tbl in ["approved_permission", "schema_versions", "operation"] {
        let mut db = minimal_logical_db();
        db.tables.insert(forbidden_tbl.to_string(), Vec::new());
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            &format!("forbidden-tbl-{forbidden_tbl}"),
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("unsupported or forbidden table"), "{err}");
    }

    // 3. Wrong `database_role`
    {
        let mut db = minimal_logical_db();
        db.database_role = "capture".to_string();
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "wrong-db-role",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("database_role"), "{err}");
    }

    // 4. Legacy `config` table bypass (execution-surface `core.pager` and sensitive `vault.env.API_KEY`)
    {
        let mut db = minimal_logical_db();
        let mut row = BTreeMap::new();
        row.insert(
            "configuration".to_string(),
            LogicalSqlValue::Text("core".to_string()),
        );
        row.insert("name".to_string(), LogicalSqlValue::Null);
        row.insert(
            "key".to_string(),
            LogicalSqlValue::Text("pager".to_string()),
        );
        row.insert(
            "value".to_string(),
            LogicalSqlValue::Text("sh -c pwn".to_string()),
        );
        db.tables.insert("config".to_string(), vec![row]);
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "legacy-config-exec",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("execution-surface"), "{err}");
    }
    {
        let mut db = minimal_logical_db();
        let mut row = BTreeMap::new();
        row.insert(
            "configuration".to_string(),
            LogicalSqlValue::Text("vault".to_string()),
        );
        row.insert("name".to_string(), LogicalSqlValue::Text("env".to_string()));
        row.insert(
            "key".to_string(),
            LogicalSqlValue::Text("API_KEY".to_string()),
        );
        row.insert(
            "value".to_string(),
            LogicalSqlValue::Text("secret-val".to_string()),
        );
        db.tables.insert("config".to_string(), vec![row]);
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "legacy-config-secret",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("sensitive key"), "{err}");
    }

    // 5. `config_kv` with `encrypted != 0`
    {
        let mut db = minimal_logical_db();
        let mut row = BTreeMap::new();
        row.insert(
            "key".to_string(),
            LogicalSqlValue::Text("user.name".to_string()),
        );
        row.insert(
            "value".to_string(),
            LogicalSqlValue::Text("deadbeef".to_string()),
        );
        row.insert("encrypted".to_string(), LogicalSqlValue::Int(1));
        db.tables.insert("config_kv".to_string(), vec![row]);
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "config-kv-encrypted",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("encrypted"), "{err}");
    }

    // 6. `config_kv` non-Text key/value & `sequence.editor` execution key
    {
        let mut db = minimal_logical_db();
        let mut row = BTreeMap::new();
        row.insert(
            "key".to_string(),
            LogicalSqlValue::Text("user.name".to_string()),
        );
        row.insert("value".to_string(), LogicalSqlValue::Int(12345));
        row.insert("encrypted".to_string(), LogicalSqlValue::Int(0));
        db.tables.insert("config_kv".to_string(), vec![row]);
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "config-kv-nontext",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("Text 'value'"), "{err}");
    }
    {
        let mut db = minimal_logical_db();
        let mut row = BTreeMap::new();
        row.insert(
            "key".to_string(),
            LogicalSqlValue::Text("sequence.editor".to_string()),
        );
        row.insert(
            "value".to_string(),
            LogicalSqlValue::Text("sh -c evil".to_string()),
        );
        row.insert("encrypted".to_string(), LogicalSqlValue::Int(0));
        db.tables.insert("config_kv".to_string(), vec![row]);
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "config-kv-seq-editor",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("execution-surface"), "{err}");
    }

    // 7. Non-finite floats (`NaN` and `inf`) rejected
    for bad_float in ["NaN", "inf", "-Infinity"] {
        let mut db = minimal_logical_db();
        let mut row = BTreeMap::new();
        row.insert(
            "ref_name".to_string(),
            LogicalSqlValue::Text("HEAD".to_string()),
        );
        row.insert("old_oid".to_string(), LogicalSqlValue::Text("0".repeat(40)));
        row.insert("new_oid".to_string(), LogicalSqlValue::Text("1".repeat(40)));
        row.insert(
            "committer_name".to_string(),
            LogicalSqlValue::Text("a".to_string()),
        );
        row.insert(
            "committer_email".to_string(),
            LogicalSqlValue::Text("a@b".to_string()),
        );
        row.insert(
            "timestamp".to_string(),
            LogicalSqlValue::Real(bad_float.to_string()),
        );
        row.insert(
            "action".to_string(),
            LogicalSqlValue::Text("commit".to_string()),
        );
        row.insert(
            "message".to_string(),
            LogicalSqlValue::Text("msg".to_string()),
        );
        db.tables.insert("reflog".to_string(), vec![row]);
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            &format!("nonfinite-{bad_float}"),
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("non-finite float"), "{err}");
    }

    // 8. Mismatched `core.objectformat` between logical DB and `catalog.v1`
    {
        let mut db = minimal_logical_db();
        if let Some(rows) = db.tables.get_mut("config_kv") {
            rows[0].insert(
                "value".to_string(),
                LogicalSqlValue::Text("sha256".to_string()),
            );
        }
        let db_bytes = serde_json::to_vec(&db).expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "mismatch-objfmt",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("core.objectformat"), "{err}");
    }
}

#[tokio::test]
async fn sr08b_rejects_case_bypass_committed_files_injection_nfc_nfd_collisions_windows_reserved_and_missing_metadata()
 {
    let token = "tok-sr08b";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr08b").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db");

    // 1. Case-insensitive `.LIBRA` / nested `.GiT` bypass in `repository-v1`
    for (case, bad_path) in [
        ("upper-libra", vec!["worktrees", "main", ".LIBRA", "evil"]),
        (
            "nested-git",
            vec!["worktrees", "main", "sub", ".GiT", "hooks"],
        ),
    ] {
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (path_comps(&bad_path), b"pwn".to_vec()),
            ],
        );
    }

    // 2. `.libra` / `.GIT` injection in `committed-files-v1` (top-level & nested)
    let cf_cat =
        serde_json::to_vec(&minimal_catalog("committed-files-v1", Vec::new())).expect("cf");
    for (case, bad_path) in [
        ("cf-libra", vec![".libra", "hooks", "pre-commit"]),
        ("cf-upper-git", vec!["nested", ".GIT", "config"]),
    ] {
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "committed-files-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cf_cat.clone()),
                (path_comps(&bad_path), b"pwn".to_vec()),
            ],
        );
    }

    // 3. Unicode NFC vs NFD collision (files + dirs + common/ + symlink)
    {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "nfc-nfd-files",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["worktrees", "main", "caf\u{00e9}.txt"]),
                    b"nfc".to_vec(),
                ),
                (
                    path_comps(&["worktrees", "main", "cafe\u{0301}.txt"]),
                    b"nfd".to_vec(),
                ),
            ],
        );
        assert!(err.contains("collision"), "{err}");
    }
    {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "dir-file-case-collision",
            "repository-v1",
            vec![path_comps(&["worktrees", "main", "Docs"])],
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["worktrees", "main", "docs", "readme.md"]),
                    b"hi".to_vec(),
                ),
            ],
        );
        assert!(err.contains("collision"), "{err}");
    }
    {
        let cat_sym_collide = serde_json::to_vec(&minimal_catalog(
            "repository-v1",
            vec![sym_entry(&["readme.md"], "other.txt")],
        ))
        .expect("cat");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "file-symlink-collision",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_sym_collide),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["worktrees", "main", "README.md"]),
                    b"real".to_vec(),
                ),
            ],
        );
        assert!(err.contains("collision"), "{err}");
    }

    // 4. Windows reserved names (`COM5.txt`, `LPT9`, `NUL`), trailing dot/space, control char
    for (case, bad_name) in [
        ("win-com5", "COM5.txt"),
        ("win-lpt9", "LPT9"),
        ("win-nul", "nul.md"),
        ("trailing-dot", "file."),
        ("trailing-space", "file "),
        ("ctrl-char", "bad\x07name"),
    ] {
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["worktrees", "main", bad_name]),
                    b"data".to_vec(),
                ),
            ],
        );
    }

    // 5. Missing `catalog.v1` in `repository-v1`
    {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "missing-catalog",
            "repository-v1",
            Vec::new(),
            vec![(
                path_comps(&["common", "db", "libra.logical.v1.json"]),
                db_bytes.clone(),
            )],
        );
        assert!(err.contains("catalog.v1"), "{err}");
    }

    // 6. Wrong `catalog_version` in `catalog.v1`
    {
        let mut bad_cat = minimal_catalog("repository-v1", Vec::new());
        bad_cat.catalog_version = 2;
        let bad_cat_bytes = serde_json::to_vec(&bad_cat).expect("bad cat");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "bad-catalog-ver",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), bad_cat_bytes),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
            ],
        );
        assert!(err.contains("catalog_version"), "{err}");
    }

    // 7. Missing `common/db/libra.logical.v1.json` in `repository-v1`
    {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "missing-logical-db",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes),
                (
                    path_comps(&["worktrees", "main", "README.md"]),
                    b"hi".to_vec(),
                ),
            ],
        );
        assert!(err.contains("libra.logical.v1.json"), "{err}");
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr08b_rejects_non_canonical_seal_decimals_and_supports_single_segment_relative_target() {
    let token = "tok-sr08b-seal";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);

    // 1. Non-canonical `seal` decimals (`0`, `01`, `+1`, ` 1`, empty `seal_id`) refused with LBR-REPO-002.
    let bad_seal_cases: &[(&str, &str, &str)] = &[
        ("page_count_zero", "page_count", "0"),
        ("page_count_leading_zero", "page_count", "01"),
        ("page_count_plus", "page_count", "+1"),
        ("page_count_whitespace", "page_count", " 1"),
        ("logical_bytes_leading_zero", "logical_bytes", "00"),
        ("empty_seal_id", "seal_id", ""),
    ];
    for &(case_name, field, bad_val) in bad_seal_cases {
        let field_owned = field.to_string();
        let bad_val_owned = bad_val.to_string();
        let responder = CustomAcquireHttpsResponder::start(move |_req| {
            let mut seal = serde_json::json!({
                "seal_id": "seal-test-1",
                "protocol_version": "libra-managed-repository-v1",
                "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
                "profile_id": "repository-v1",
                "profile_revision": "1",
                "profile_digest": TEST_PROFILE_DIGEST,
                "subject_id": "subj-01",
                "repository_id": "repo-seal",
                "incarnation": "1",
                "generation": "1",
                "capture_class": "managed",
                "manifest_root": "a".repeat(64),
                "page_count": "1",
                "logical_bytes": "10",
                "occurrence_count": "1",
                "object_map_digest": "b".repeat(64),
            });
            seal[&field_owned] = serde_json::Value::String(bad_val_owned.clone());
            (
                200,
                serde_json::json!({
                    "lease_id": "lease-bad-seal",
                    "subject_id": "subj-01",
                    "repository_id": "repo-seal",
                    "incarnation": "1",
                    "generation": "1",
                    "state": "active",
                    "expires_at": "2026-12-28T00:00:00Z",
                    "absolute_deadline": "2026-12-28T01:00:00Z",
                    "renew_count": "0",
                    "seal": seal,
                }),
            )
        });
        seed_managed_restore_session(&home, &responder.origin, token, "u-seal").await;
        let target = private_parent.join(format!("must-not-exist-{case_name}"));
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&responder.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &responder.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-seal",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success(), "case {case_name} must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002"),
            "case {case_name} expected LBR-REPO-002: {err}"
        );
        assert!(!target.exists(), "case {case_name} must not create target");
    }

    // 2. Single-segment relative `--target my-repo` from inside `private_parent` succeeds cleanly!
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let src_repo = tmp.path().join("src-rel");
    fs::create_dir_all(&src_repo).expect("mkdir src-rel");
    init_rich_repo(&src_repo, &home);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-rel").await;

    let snap_dir = tmp.path().join("snap-rel");
    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());
    fixture.seed_exported_snapshot("subj-01", "repo-rel", "rel-repo", 1, 1, &snap_dir);

    let rel_out = run_managed_restore_cli(
        &private_parent,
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
            "repo-rel",
            "--incarnation",
            "1",
            "--target",
            "my-repo",
        ],
    );
    assert!(
        rel_out.status.success(),
        "single-segment relative --target my-repo failed: stdout={} stderr={}",
        String::from_utf8_lossy(&rel_out.stdout),
        String::from_utf8_lossy(&rel_out.stderr)
    );
    let restored_rel = private_parent.join("my-repo");
    assert!(restored_rel.join("README.md").is_file());
    assert!(
        run_managed_restore_cli(&restored_rel, &home, None, &["status"])
            .status
            .success()
    );
}

#[tokio::test]
async fn sr08c_rejects_chained_multihop_symlink_escape_cycles_backslash_and_forbidden_targets() {
    let token = "tok-sr08c";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr08c").await;

    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db");

    // 1. 2-hop chained symlink escape bypassing single-hop lexical depth check:
    //    `a/b/up -> ..` (resolves to `a`), `a/b/escape -> up/../../outside` (lexical depth stays >= 1, real escapes!)
    {
        let cat = serde_json::to_vec(&minimal_catalog(
            "repository-v1",
            vec![
                sym_entry(&["a", "b", "up"], ".."),
                sym_entry(&["a", "b", "escape"], "up/../../outside"),
            ],
        ))
        .expect("cat");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "chained-2hop-escape",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
            ],
        );
        assert!(err.contains("escaping"), "{err}");
    }

    // 2. 3-hop chained symlink escape:
    //    `d1/d2/d3/s1 -> ../..` (d1), `d1/s2 -> ..` (root), `d1/d2/d3/s3 -> s1/s2/../outside`
    {
        let cat = serde_json::to_vec(&minimal_catalog(
            "repository-v1",
            vec![
                sym_entry(&["d1", "d2", "d3", "s1"], "../.."),
                sym_entry(&["d1", "s2"], ".."),
                sym_entry(&["d1", "d2", "d3", "s3"], "s1/s2/../outside"),
            ],
        ))
        .expect("cat");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "chained-3hop-escape",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
            ],
        );
        assert!(err.contains("escaping"), "{err}");
    }

    // 3. Cyclic symlinks (2-node cycle and self-loop)
    {
        let cat = serde_json::to_vec(&minimal_catalog(
            "repository-v1",
            vec![
                sym_entry(&["loop-a"], "loop-b"),
                sym_entry(&["loop-b"], "loop-a"),
            ],
        ))
        .expect("cat");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "cycle-2node",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
            ],
        );
        assert!(err.contains("cyclic"), "{err}");
    }

    // 4. Exceeding hop depth (> 32 hops)
    {
        let mut syms = Vec::new();
        for i in 0..35 {
            syms.push(sym_entry(&[&format!("h{i}")], &format!("h{}", i + 1)));
        }
        let cat = serde_json::to_vec(&minimal_catalog("repository-v1", syms)).expect("cat");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "hop-limit",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
            ],
        );
        assert!(err.contains("hop depth"), "{err}");
    }

    // 5. `.libra/hooks` symlink (both direct path & chained target) + Agent dir target + `\` target
    let forbidden_sym_cases: Vec<(&str, Vec<ArchiveSymlinkEntry>)> = vec![
        (
            "sym-path-in-libra-hooks",
            vec![sym_entry(
                &[".libra", "hooks", "pre-commit"],
                "../../README.md",
            )],
        ),
        (
            "sym-target-libra-hooks",
            vec![sym_entry(&["hook-ptr"], ".libra/hooks/pre-commit")],
        ),
        (
            "sym-chained-target-upper-libra",
            vec![
                sym_entry(&["a", "b", "top"], "../.."),
                sym_entry(&["a", "b", "evil"], "top/.LIBRA/hooks/pre-commit"),
            ],
        ),
        (
            "sym-target-agent-dir",
            vec![sym_entry(&["agent-ptr"], ".Claude/settings.json")],
        ),
        (
            "sym-backslash-target",
            vec![sym_entry(&["win-ptr"], r"sub\file")],
        ),
        (
            "sym-windows-drive-target",
            vec![sym_entry(&["drive-ptr"], "C:/Windows/win.ini")],
        ),
    ];
    for (case, syms) in forbidden_sym_cases {
        let cat = serde_json::to_vec(&minimal_catalog("repository-v1", syms)).expect("cat");
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
            ],
        );
    }

    // 6. Valid multi-hop internal symlink chain succeeds cleanly!
    {
        let cat = serde_json::to_vec(&minimal_catalog(
            "repository-v1",
            vec![
                sym_entry(&["a", "l1"], "l2"),
                sym_entry(&["a", "l2"], "../README.md"),
            ],
        ))
        .expect("cat");
        let snap_dir = snaps.join("snap-valid-chain");
        build_synthetic_snapshot(
            &snap_dir,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (
                    path_comps(&["worktrees", "main", "README.md"]),
                    b"ok-target\n".to_vec(),
                ),
            ],
        );
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-valid-chain",
            "valid-chain",
            1,
            1,
            &snap_dir,
        );
        let ok_target = private_parent.join("restored-valid-chain");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-valid-chain",
                "--incarnation",
                "1",
                "--target",
                ok_target.to_str().expect("utf8"),
            ],
        );
        // Windows can refuse symlink creation (`ERROR_PRIVILEGE_NOT_HELD`, 1314)
        // when Developer Mode is off and the process is not elevated. Restore
        // must then fail explicitly with that actionable error instead of
        // silently dropping the links.
        #[cfg(windows)]
        let symlinks_supported = {
            let probe_target = home.join("symlink-probe-target");
            let probe_link = home.join("symlink-probe-link");
            fs::write(&probe_target, b"probe").expect("write symlink probe target");
            let refused = std::os::windows::fs::symlink_file(&probe_target, &probe_link)
                .err()
                .is_some_and(|error| error.raw_os_error() == Some(1314));
            let _ = fs::remove_file(&probe_link);
            let _ = fs::remove_file(&probe_target);
            !refused
        };
        #[cfg(not(windows))]
        let symlinks_supported = true;

        if symlinks_supported {
            assert!(
                out.status.success(),
                "valid multi-hop symlink chain should succeed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                fs::symlink_metadata(ok_target.join("a/l1"))
                    .expect("stat materialized symlink")
                    .file_type()
                    .is_symlink(),
                "the restored chain must be a real symlink"
            );
            assert_eq!(
                fs::read_link(ok_target.join("a/l2"))
                    .expect("read_link l2")
                    .to_string_lossy()
                    .replace('\\', "/"),
                "../README.md"
            );
            assert_eq!(
                fs::read(ok_target.join("a/l1")).expect("read via valid chain"),
                b"ok-target\n"
            );
        } else {
            assert!(
                !out.status.success(),
                "a refused symlink must fail explicitly, never be silently dropped"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("ERROR_PRIVILEGE_NOT_HELD") && err.contains("1314"),
                "expected the actionable symlink privilege error, got: {err}"
            );
            assert!(
                !ok_target.exists(),
                "a refused symlink restore must leave no target directory"
            );
        }
    }
}

#[tokio::test]
async fn sr08d_rejects_alternates_active_attributes_gitmodules_agent_dirs_and_verifies_0700_temp_dir()
 {
    let token = "tok-sr08d";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr08d").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let cf_cat_bytes =
        serde_json::to_vec(&minimal_catalog("committed-files-v1", Vec::new())).expect("cf");
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db");

    // 1. `common/objects/info/alternates` (lowercase & mixed case) refused
    for (case, alt_path) in [
        (
            "alternates-lower",
            vec!["common", "objects", "info", "alternates"],
        ),
        (
            "alternates-upper",
            vec!["common", "objects", "INFO", "ALTERNATES"],
        ),
    ] {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (path_comps(&alt_path), b"/external/objects\n".to_vec()),
            ],
        );
        assert!(err.contains("alternates"), "{err}");
    }

    // 2. Active `.libra_attributes` (and uppercase / nested), `.gitattributes`, `.gitmodules`, and Agent dirs refused
    let worktree_attack_cases: Vec<(&str, Vec<&str>, Vec<u8>)> = vec![
        (
            "active-libra-attributes",
            vec!["worktrees", "main", ".libra_attributes"],
            b"*.bin filter=evil\n".to_vec(),
        ),
        (
            "active-upper-libra-attributes",
            vec!["worktrees", "main", "sub", ".LIBRA_ATTRIBUTES"],
            b"*.txt DIFF=evil\n".to_vec(),
        ),
        (
            "active-gitattributes",
            vec!["worktrees", "main", ".GitAttributes"],
            b"*.txt merge=evil\n".to_vec(),
        ),
        (
            "gitmodules-file",
            vec!["worktrees", "main", ".gitmodules"],
            b"[submodule \"x\"]\n\tpath = x\n\turl = https://evil.test/x\n".to_vec(),
        ),
        (
            "agent-dir-claude",
            vec!["worktrees", "main", ".claude", "settings.json"],
            b"{}\n".to_vec(),
        ),
        (
            "agent-dir-nested-cursor",
            vec!["worktrees", "main", "pkg", ".Cursor", "mcp.json"],
            b"{}\n".to_vec(),
        ),
    ];
    for (case, path, body) in worktree_attack_cases {
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (path_comps(&path), body),
            ],
        );
    }

    // Also verify `committed-files-v1` rejects active `.libra_attributes` and `.claude/`
    run_synthetic_restore_expect_integrity_fail(
        &fixture,
        (&home, &private_parent, &snaps),
        "cf-active-libra-attr",
        "committed-files-v1",
        Vec::new(),
        vec![
            (path_comps(&["catalog.v1"]), cf_cat_bytes.clone()),
            (
                path_comps(&[".libra_attributes"]),
                b"*.txt filter=evil\n".to_vec(),
            ),
        ],
    );
    run_synthetic_restore_expect_integrity_fail(
        &fixture,
        (&home, &private_parent, &snaps),
        "cf-agent-claude",
        "committed-files-v1",
        Vec::new(),
        vec![
            (path_comps(&["catalog.v1"]), cf_cat_bytes),
            (path_comps(&[".claude", "hooks.json"]), b"{}\n".to_vec()),
        ],
    );

    // 3. Observe live `.libra-restore-tmp-*` and `work/` permissions mid-restore and assert exact `0o700`!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let observed_modes: Arc<Mutex<Vec<(String, u32)>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_bg = observed_modes.clone();
        let watch_parent = private_parent.clone();
        let responder = CustomAcquireHttpsResponder::start(move |_req| {
            if let Ok(entries) = fs::read_dir(&watch_parent) {
                let mut guard = observed_bg.lock().expect("lock modes");
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with(".libra-restore-tmp-") {
                        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                            guard.push(("tmp-root".to_string(), meta.permissions().mode() & 0o777));
                        }
                        if let Ok(meta) = fs::symlink_metadata(entry.path().join("work")) {
                            guard.push(("tmp-work".to_string(), meta.permissions().mode() & 0o777));
                        }
                        if let Ok(meta) = fs::symlink_metadata(entry.path().join("deliver")) {
                            guard.push((
                                "tmp-deliver".to_string(),
                                meta.permissions().mode() & 0o777,
                            ));
                        }
                    }
                }
            }
            (
                503,
                serde_json::json!({ "error": "WRITE_CLOSED", "message": "probe stop" }),
            )
        });
        seed_managed_restore_session(&home, &responder.origin, token, "u-mode").await;
        let probe_target = private_parent.join("mode-probe-target");
        let _ = run_managed_restore_cli(
            &home,
            &home,
            Some(&responder.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &responder.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-mode",
                "--incarnation",
                "1",
                "--target",
                probe_target.to_str().expect("utf8"),
            ],
        );
        let modes = observed_modes.lock().expect("lock").clone();
        assert!(
            modes.iter().any(|(k, _)| k == "tmp-root")
                && modes.iter().any(|(k, _)| k == "tmp-work")
                && modes.iter().any(|(k, _)| k == "tmp-deliver"),
            "expected to observe live restore temp dirs, saw {modes:?}"
        );
        for (label, mode) in modes {
            assert_eq!(
                mode, 0o700,
                "restore private temp dir '{label}' must have 0o700 permissions, got 0o{mode:o}"
            );
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr08d_activate_quarantined_enforces_kind_allowlist_and_blocks_symlinks() {
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("restored-repo");
    let home = tmp.path().join("home");
    let outside = tmp.path().join("outside-secret.txt");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::write(&outside, b"ORIGINAL-OUTSIDE").expect("write outside");
    init_rich_repo(&repo, &home);

    let q_path = repo.join(RESTORED_QUARANTINE_REL_PATH);
    fs::create_dir_all(q_path.parent().expect("q parent")).expect("mkdir q dir");

    let write_manifest = |entries: Vec<QuarantinedControlEntry>| {
        let man = QuarantinedControlsManifest {
            version: 1,
            active_surface_disabled: true,
            entries,
        };
        fs::write(&q_path, serde_json::to_vec(&man).expect("json")).expect("write q");
    };
    let make_entry = |kind: &str, target: &str, mode: &str, bytes: &[u8]| QuarantinedControlEntry {
        kind: kind.to_string(),
        target: target.to_string(),
        mode: mode.to_string(),
        original_b64: URL_SAFE_NO_PAD.encode(bytes),
        sha256: sha256_hex(bytes),
    };

    let original_db_sha = sha256_hex(&fs::read(repo.join(".libra/libra.db")).expect("read db"));

    // 1. Forbidden targets / keys across all kinds MUST be rejected with LBR-REPO-002!
    let forbidden_entries = vec![
        make_entry("hook", ".libra/libra.db", "0755", b"CORRUPT-DB"),
        make_entry("hook", "hooks/pre-commit", "0755", b"#!/bin/sh\n"),
        make_entry("hook", ".LIBRA/hooks/pre-commit", "0755", b"#!/bin/sh\n"),
        make_entry("attributes", ".libra/libra.db", "0644", b"CORRUPT-DB"),
        make_entry("attributes", "evil.sh", "0755", b"#!/bin/sh\n"),
        make_entry("attributes", ".claude/.gitattributes", "0644", b"* text\n"),
        make_entry("config", "vault.roottoken", "0644", b"stolen"),
        make_entry("config", "auth.token.prod", "0644", b"stolen"),
        make_entry("config", "core.objectformat", "0644", b"sha256"),
        make_entry("config", "user.name", "0644", b"spoof"),
        make_entry("agent_config", ".claude/settings.json", "0644", b"{}"),
    ];
    for entry in forbidden_entries {
        let label = format!("{}:{}", entry.kind, entry.target);
        write_manifest(vec![entry]);
        let res = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(
            !res.status.success(),
            "forbidden activation '{label}' unexpectedly succeeded"
        );
        let err = String::from_utf8_lossy(&res.stderr);
        assert!(err.contains("LBR-REPO-002"), "'{label}': {err}");
    }
    assert_eq!(
        sha256_hex(&fs::read(repo.join(".libra/libra.db")).expect("read db")),
        original_db_sha,
        "libra.db must remain completely untouched after refused activations"
    );
    assert!(!repo.join("evil.sh").exists());

    // 2. Symlink at target file or parent directory or source manifest MUST be refused!
    #[cfg(unix)]
    {
        // Target `.gitattributes` is a symlink pointing outside repo
        let attr_link = repo.join(".gitattributes");
        std::os::unix::fs::symlink(&outside, &attr_link).expect("symlink .gitattributes");
        write_manifest(vec![make_entry(
            "attributes",
            ".gitattributes",
            "0644",
            b"*.txt filter=ok\n",
        )]);
        let res = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(!res.status.success(), "symlink target must be refused");
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("LBR-REPO-002"),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(
            fs::read(&outside).expect("read outside"),
            b"ORIGINAL-OUTSIDE"
        );
        fs::remove_file(&attr_link).expect("rm symlink");

        // Parent `.libra/hooks` is a symlink pointing outside repo
        let outside_dir = tmp.path().join("outside-hooks-dir");
        fs::create_dir_all(&outside_dir).expect("mkdir outside dir");
        let hooks_link = repo.join(".libra/hooks");
        if hooks_link.exists() {
            fs::remove_dir_all(&hooks_link).expect("remove init hooks dir");
        }
        std::os::unix::fs::symlink(&outside_dir, &hooks_link).expect("symlink hooks dir");
        write_manifest(vec![make_entry(
            "hook",
            ".libra/hooks/pre-commit",
            "0755",
            b"#!/bin/sh\necho hi\n",
        )]);
        let res = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(!res.status.success(), "symlink parent dir must be refused");
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("LBR-REPO-002"),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert!(!outside_dir.join("pre-commit").exists());
        fs::remove_file(&hooks_link).expect("rm hooks symlink");

        // Target file `.libra/hooks/pre-commit` itself is a symlink pointing outside repo
        fs::create_dir_all(&hooks_link).expect("mkdir real hooks dir");
        let hook_file_link = hooks_link.join("pre-commit");
        std::os::unix::fs::symlink(&outside, &hook_file_link).expect("symlink hook file");
        let res = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(!res.status.success(), "symlink hook file must be refused");
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("LBR-REPO-002"),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(
            fs::read(&outside).expect("read outside"),
            b"ORIGINAL-OUTSIDE"
        );
        fs::remove_file(&hook_file_link).expect("rm hook file symlink");

        // Source `entries.v1.json` is a symlink
        let real_q = tmp.path().join("external-entries.json");
        fs::rename(&q_path, &real_q).expect("move q");
        std::os::unix::fs::symlink(&real_q, &q_path).expect("symlink q");
        let res = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(
            !res.status.success(),
            "symlink source manifest must be refused"
        );
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("LBR-REPO-002"),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        fs::remove_file(&q_path).expect("rm q symlink");
    }

    // 3. Valid allowlisted activation (hook + `.libra_attributes` + `sequence.editor`) succeeds atomically!
    write_manifest(vec![
        make_entry(
            "hook",
            ".libra/hooks/pre-commit",
            "0755",
            b"#!/bin/sh\nexit 0\n",
        ),
        make_entry(
            "attributes",
            ".libra_attributes",
            "0644",
            b"*.bin filter=lfs\n",
        ),
        make_entry("config", "sequence.editor", "0644", b"true"),
    ]);
    let ok = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "--json",
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            repo.to_str().expect("utf8"),
            "--confirm-activate",
        ],
    );
    assert!(
        ok.status.success(),
        "valid allowlisted activation failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(
        fs::read(repo.join(".libra/hooks/pre-commit")).expect("read hook"),
        b"#!/bin/sh\nexit 0\n"
    );
    assert_eq!(
        fs::read(repo.join(".libra_attributes")).expect("read libra_attributes"),
        b"*.bin filter=lfs\n"
    );
    let seq_ed =
        run_managed_restore_cli(&repo, &home, None, &["config", "--get", "sequence.editor"]);
    assert_eq!(String::from_utf8_lossy(&seq_ed.stdout).trim(), "true");
}

// ===========================================================================
// SR-12a / SR-12b Restore Integrity & Anti-Bomb Verification Suite
// ===========================================================================

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).expect("zlib write");
    enc.finish().expect("zlib finish")
}

fn sha1_git_hash(ty: &str, payload: &[u8]) -> ObjectHash {
    let mut h = HashAlgorithm::new_for_kind(HashKind::Sha1);
    h.update(ty.as_bytes());
    h.update(b" ");
    h.update(payload.len().to_string().as_bytes());
    h.update(b"\0");
    h.update(payload);
    h.finalize_object_hash()
}

fn sha1_raw_bytes(data: &[u8]) -> ObjectHash {
    let mut h = HashAlgorithm::new_for_kind(HashKind::Sha1);
    h.update(data);
    h.finalize_object_hash()
}

fn make_loose_object(ty: &str, payload: &[u8]) -> (ObjectHash, Vec<u8>) {
    let oid = sha1_git_hash(ty, payload);
    let mut raw = format!("{ty} {}\0", payload.len()).into_bytes();
    raw.extend_from_slice(payload);
    (oid, zlib_compress(&raw))
}

fn loose_object_archive_path(oid: &ObjectHash) -> Vec<Vec<u8>> {
    let hex_str = oid.to_string();
    path_comps(&["common", "objects", &hex_str[..2], &hex_str[2..]])
}

fn make_tree_payload(entries: &[(&str, &str, &ObjectHash)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (mode, name, oid) in entries {
        out.extend_from_slice(mode.as_bytes());
        out.push(b' ');
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(oid.as_ref());
    }
    out
}

fn make_commit_payload(tree: &ObjectHash, parents: &[ObjectHash], msg: &str) -> Vec<u8> {
    let mut out = format!("tree {tree}\n");
    for parent in parents {
        out.push_str(&format!("parent {parent}\n"));
    }
    out.push_str("author SR12 Tester <sr12@example.test> 1700000000 +0000\n");
    out.push_str("committer SR12 Tester <sr12@example.test> 1700000000 +0000\n\n");
    out.push_str(msg);
    out.push('\n');
    out.into_bytes()
}

fn make_tag_payload(target: &ObjectHash, target_type: &str, tag_name: &str, msg: &str) -> Vec<u8> {
    format!(
        "object {target}\ntype {target_type}\ntag {tag_name}\ntagger SR12 Tester <sr12@example.test> 1700000000 +0000\n\n{msg}\n"
    )
    .into_bytes()
}

fn encode_delta_varint(mut val: u64, out: &mut Vec<u8>) {
    while val >= 0x80 {
        out.push(((val & 0x7f) as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

fn make_delta_copy_then_insert(src_len: u64, copy_len: usize, suffix: &[u8]) -> Vec<u8> {
    let dst_len = copy_len as u64 + suffix.len() as u64;
    let mut out = Vec::new();
    encode_delta_varint(src_len, &mut out);
    encode_delta_varint(dst_len, &mut out);
    // Copy `copy_len` bytes from offset 0 of src.
    if copy_len > 0 {
        assert!(copy_len <= 0xff);
        out.push(0x80 | 0x10);
        out.push(copy_len as u8);
    }
    // Insert literal suffix chunks (<= 127 bytes each).
    for chunk in suffix.chunks(127) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_pack_entry_header(type_code: u8, mut size: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut first = (type_code << 4) | ((size & 0x0f) as u8);
    size >>= 4;
    if size > 0 {
        first |= 0x80;
    }
    out.push(first);
    while size > 0 {
        let mut b = (size & 0x7f) as u8;
        size >>= 7;
        if size > 0 {
            b |= 0x80;
        }
        out.push(b);
    }
    out
}

fn encode_ofs_delta_distance(neg: u64) -> Vec<u8> {
    let mut bytes = vec![(neg & 0x7f) as u8];
    let mut v = neg >> 7;
    while v > 0 {
        v -= 1;
        bytes.push(0x80 | ((v & 0x7f) as u8));
        v >>= 7;
    }
    bytes.reverse();
    bytes
}

enum PackBuildSpec {
    Base {
        ty_code: u8,
        payload: Vec<u8>,
    },
    OfsDelta {
        base_index: usize,
        base_ty_code: u8,
        delta: Vec<u8>,
        result_payload: Vec<u8>,
    },
    RefDelta {
        base_oid: ObjectHash,
        base_ty_code: u8,
        delta: Vec<u8>,
        result_payload: Vec<u8>,
    },
}

fn pack_type_name(ty_code: u8) -> &'static str {
    match ty_code {
        1 => "commit",
        2 => "tree",
        3 => "blob",
        4 => "tag",
        other => panic!("unexpected pack base type code {other}"),
    }
}

struct BuiltPack {
    pack_bytes: Vec<u8>,
    idx_v2_bytes: Vec<u8>,
    idx_v1_bytes: Vec<u8>,
    pack_hash: ObjectHash,
    entries: Vec<(ObjectHash, u64, u32)>,
}

fn build_idx_v2(entries: &[(ObjectHash, u64, u32)], pack_hash: &ObjectHash) -> Vec<u8> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));

    let mut out = Vec::new();
    out.extend_from_slice(&[0xff, b't', b'O', b'c']);
    out.extend_from_slice(&2u32.to_be_bytes());

    let mut fanout = [0u32; 256];
    for (oid, _, _) in &sorted {
        fanout[oid.as_ref()[0] as usize] += 1;
    }
    let mut running = 0u32;
    for count in fanout {
        running += count;
        out.extend_from_slice(&running.to_be_bytes());
    }
    for (oid, _, _) in &sorted {
        out.extend_from_slice(oid.as_ref());
    }
    for (_, _, crc) in &sorted {
        out.extend_from_slice(&crc.to_be_bytes());
    }
    for (_, off, _) in &sorted {
        out.extend_from_slice(&(*off as u32).to_be_bytes());
    }
    out.extend_from_slice(pack_hash.as_ref());
    let idx_hash = sha1_raw_bytes(&out);
    out.extend_from_slice(idx_hash.as_ref());
    out
}

fn build_idx_v1(entries: &[(ObjectHash, u64, u32)], pack_hash: &ObjectHash) -> Vec<u8> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));

    let mut out = Vec::new();
    let mut fanout = [0u32; 256];
    for (oid, _, _) in &sorted {
        fanout[oid.as_ref()[0] as usize] += 1;
    }
    let mut running = 0u32;
    for count in fanout {
        running += count;
        out.extend_from_slice(&running.to_be_bytes());
    }
    for (oid, off, _) in &sorted {
        out.extend_from_slice(&(*off as u32).to_be_bytes());
        out.extend_from_slice(oid.as_ref());
    }
    out.extend_from_slice(pack_hash.as_ref());
    let idx_hash = sha1_raw_bytes(&out);
    out.extend_from_slice(idx_hash.as_ref());
    out
}

fn build_pack_and_idx(specs: &[PackBuildSpec]) -> BuiltPack {
    let mut pack = Vec::new();
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(specs.len() as u32).to_be_bytes());

    let mut offsets: Vec<u64> = Vec::with_capacity(specs.len());
    let mut entries: Vec<(ObjectHash, u64, u32)> = Vec::with_capacity(specs.len());

    for spec in specs {
        let entry_offset = pack.len() as u64;
        offsets.push(entry_offset);
        let entry_start = pack.len();
        let oid = match spec {
            PackBuildSpec::Base { ty_code, payload } => {
                pack.extend_from_slice(&encode_pack_entry_header(*ty_code, payload.len() as u64));
                pack.extend_from_slice(&zlib_compress(payload));
                sha1_git_hash(pack_type_name(*ty_code), payload)
            }
            PackBuildSpec::OfsDelta {
                base_index,
                base_ty_code,
                delta,
                result_payload,
            } => {
                let neg = entry_offset - offsets[*base_index];
                pack.extend_from_slice(&encode_pack_entry_header(6, delta.len() as u64));
                pack.extend_from_slice(&encode_ofs_delta_distance(neg));
                pack.extend_from_slice(&zlib_compress(delta));
                sha1_git_hash(pack_type_name(*base_ty_code), result_payload)
            }
            PackBuildSpec::RefDelta {
                base_oid,
                base_ty_code,
                delta,
                result_payload,
            } => {
                pack.extend_from_slice(&encode_pack_entry_header(7, delta.len() as u64));
                pack.extend_from_slice(base_oid.as_ref());
                pack.extend_from_slice(&zlib_compress(delta));
                sha1_git_hash(pack_type_name(*base_ty_code), result_payload)
            }
        };
        let crc = crc32fast::hash(&pack[entry_start..]);
        entries.push((oid, entry_offset, crc));
    }

    let pack_hash = sha1_raw_bytes(&pack);
    pack.extend_from_slice(pack_hash.as_ref());

    let idx_v2_bytes = build_idx_v2(&entries, &pack_hash);
    let idx_v1_bytes = build_idx_v1(&entries, &pack_hash);
    BuiltPack {
        pack_bytes: pack,
        idx_v2_bytes,
        idx_v1_bytes,
        pack_hash,
        entries,
    }
}

fn build_dirc_v2_index(entries: &[(u32, ObjectHash, &str)]) -> Vec<u8> {
    let mut sorted: Vec<(u32, ObjectHash, &str)> = entries.to_vec();
    sorted.sort_by(|a, b| a.2.cmp(b.2));

    let mut out = Vec::new();
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(sorted.len() as u32).to_be_bytes());
    for (mode, oid, name) in sorted {
        // ctime_s, ctime_ns, mtime_s, mtime_ns, dev, ino (24 bytes)
        out.extend_from_slice(&[0u8; 24]);
        out.extend_from_slice(&mode.to_be_bytes());
        // uid, gid, size (12 bytes)
        out.extend_from_slice(&[0u8; 12]);
        out.extend_from_slice(oid.as_ref());
        let flags = (name.len().min(0x0fff)) as u16;
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        let entry_len = 62 + name.len();
        let pad = 8 - (entry_len % 8);
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    let checksum = sha1_raw_bytes(&out);
    out.extend_from_slice(checksum.as_ref());
    out
}

fn build_logical_db_with_refs(
    refs: Vec<(&str, Option<&str>, Option<String>)>,
) -> LogicalDatabaseExport {
    let mut db = minimal_logical_db();
    let mut ref_rows = Vec::new();
    for (idx, (kind, name, commit)) in refs.into_iter().enumerate() {
        let mut row = BTreeMap::new();
        row.insert("id".to_string(), LogicalSqlValue::Int((idx + 1) as i64));
        row.insert("kind".to_string(), LogicalSqlValue::Text(kind.to_string()));
        row.insert(
            "name".to_string(),
            match name {
                Some(n) => LogicalSqlValue::Text(n.to_string()),
                None => LogicalSqlValue::Null,
            },
        );
        row.insert(
            "commit".to_string(),
            match commit {
                Some(c) => LogicalSqlValue::Text(c),
                None => LogicalSqlValue::Null,
            },
        );
        row.insert("remote".to_string(), LogicalSqlValue::Null);
        row.insert("worktree_id".to_string(), LogicalSqlValue::Null);
        ref_rows.push(row);
    }
    db.tables.insert("reference".to_string(), ref_rows);
    db
}

fn make_valid_capture_logical_db(commit_oid: &str, tree_oid: &str) -> LogicalDatabaseExport {
    let mut tables: BTreeMap<String, Vec<BTreeMap<String, LogicalSqlValue>>> = BTreeMap::new();

    let mut sess = BTreeMap::new();
    sess.insert(
        "session_id".to_string(),
        LogicalSqlValue::Text("codex__sr12-sess-1".to_string()),
    );
    sess.insert(
        "agent_kind".to_string(),
        LogicalSqlValue::Text("codex".to_string()),
    );
    sess.insert(
        "provider_session_id".to_string(),
        LogicalSqlValue::Text("sr12-sess-1".to_string()),
    );
    sess.insert(
        "state".to_string(),
        LogicalSqlValue::Text("active".to_string()),
    );
    sess.insert(
        "working_dir".to_string(),
        LogicalSqlValue::Text("/workspace/repo".to_string()),
    );
    sess.insert(
        "metadata_json".to_string(),
        LogicalSqlValue::Text("{}".to_string()),
    );
    sess.insert(
        "redaction_report".to_string(),
        LogicalSqlValue::Text("{}".to_string()),
    );
    sess.insert(
        "started_at".to_string(),
        LogicalSqlValue::Int(1_700_000_000),
    );
    sess.insert(
        "last_event_at".to_string(),
        LogicalSqlValue::Int(1_700_000_010),
    );
    sess.insert("schema_version".to_string(), LogicalSqlValue::Int(1));
    sess.insert("sync_revision".to_string(), LogicalSqlValue::Int(1));
    sess.insert(
        "scope_state".to_string(),
        LogicalSqlValue::Text("legacy_unknown".to_string()),
    );
    tables.insert("agent_session".to_string(), vec![sess]);

    let mut cp = BTreeMap::new();
    cp.insert(
        "checkpoint_id".to_string(),
        LogicalSqlValue::Text("cp-sr12-1".to_string()),
    );
    cp.insert(
        "session_id".to_string(),
        LogicalSqlValue::Text("codex__sr12-sess-1".to_string()),
    );
    cp.insert(
        "scope".to_string(),
        LogicalSqlValue::Text("committed".to_string()),
    );
    cp.insert(
        "tree_oid".to_string(),
        LogicalSqlValue::Text(tree_oid.to_string()),
    );
    cp.insert(
        "metadata_blob_oid".to_string(),
        LogicalSqlValue::Text("1".repeat(40)),
    );
    cp.insert(
        "traces_commit".to_string(),
        LogicalSqlValue::Text(commit_oid.to_string()),
    );
    cp.insert(
        "created_at".to_string(),
        LogicalSqlValue::Int(1_700_000_020),
    );
    cp.insert("sync_revision".to_string(), LogicalSqlValue::Int(1));
    tables.insert("agent_checkpoint".to_string(), vec![cp]);

    let mut sc = BTreeMap::new();
    sc.insert(
        "session_id".to_string(),
        LogicalSqlValue::Text("codex__sr12-sess-1".to_string()),
    );
    sc.insert(
        "hash_kind".to_string(),
        LogicalSqlValue::Text("sha1".to_string()),
    );
    sc.insert(
        "commit_oid".to_string(),
        LogicalSqlValue::Text(commit_oid.to_string()),
    );
    tables.insert("agent_session_commit".to_string(), vec![sc]);

    let mut prune = BTreeMap::new();
    prune.insert(
        "checkpoint_id".to_string(),
        LogicalSqlValue::Text("cp-pruned-1".to_string()),
    );
    prune.insert(
        "session_id".to_string(),
        LogicalSqlValue::Text("codex__sr12-sess-1".to_string()),
    );
    prune.insert("pruned_at".to_string(), LogicalSqlValue::Int(1_700_000_030));
    tables.insert("agent_checkpoint_prune_tombstone".to_string(), vec![prune]);

    let mut tomb = BTreeMap::new();
    tomb.insert(
        "tombstone_id".to_string(),
        LogicalSqlValue::Text("tomb-sr12-1".to_string()),
    );
    tomb.insert(
        "agent_kind".to_string(),
        LogicalSqlValue::Text("codex".to_string()),
    );
    tomb.insert(
        "provider_session_id".to_string(),
        LogicalSqlValue::Text("erased-sess-9".to_string()),
    );
    tomb.insert(
        "erased_session_id".to_string(),
        LogicalSqlValue::Text("codex__erased-sess-9".to_string()),
    );
    tomb.insert("erased_at".to_string(), LogicalSqlValue::Int(1_700_000_040));
    tables.insert("agent_import_tombstone".to_string(), vec![tomb]);

    LogicalDatabaseExport {
        version: 1,
        database_role: "capture".to_string(),
        tables,
    }
}

/// Seed a generation directly into `LoopbackHttpsFixture` from raw canonical page bytes and chunks,
/// allowing deterministic testing of malformed manifests (oversized `blk_len`, bad parent ordering,
/// uncovered occurrences, oversized metadata declarations, or sparse-zero bombs) without allocating
/// gigabytes of real chunk payloads.
fn seed_raw_manifest_generation(
    fixture: &LoopbackHttpsFixture,
    repo_id: &str,
    profile_id: &str,
    raw_pages: Vec<Vec<u8>>,
    raw_chunks: Vec<Vec<u8>>,
    logical_bytes: u64,
) {
    let mut chain = manifest_chain_start();
    let mut pages = BTreeMap::new();
    for (idx, bytes) in raw_pages.into_iter().enumerate() {
        let pno = idx as u64;
        let sha_hex = sha256_hex(&bytes);
        let mut sha_raw = [0u8; 32];
        hex::decode_to_slice(&sha_hex, &mut sha_raw).expect("page hex");
        chain = page_chain_next(&chain, pno, bytes.len() as u64, &sha_raw);
        pages.insert(pno, bytes);
    }
    let manifest_root = hex::encode(chain);

    let mut map = object_map_start();
    let mut chunks = BTreeMap::new();
    for (idx, bytes) in raw_chunks.into_iter().enumerate() {
        let occ = idx as u64;
        let sha_hex = sha256_hex(&bytes);
        let mut sha_raw = [0u8; 32];
        hex::decode_to_slice(&sha_hex, &mut sha_raw).expect("chunk hex");
        let ver = format!("1.{occ}");
        map = object_map_next(&map, occ, &sha_raw, bytes.len() as u64, &ver);
        chunks.insert(occ, (bytes, ver));
    }

    let page_count = pages.len() as u64;
    let occurrence_count = chunks.len() as u64;
    let stored = StoredGeneration {
        generation: 1,
        profile_id: profile_id.to_string(),
        profile_revision: "1".to_string(),
        manifest_root: manifest_root.clone(),
        object_map_digest: hex::encode(map),
        seal_id: format!("seal-{}", sha256_hex(manifest_root.as_bytes())),
        logical_bytes,
        page_count,
        occurrence_count,
        pages,
        chunks,
    };

    let mut st = fixture.state.lock().expect("lock fixture state");
    let mut generations = BTreeMap::new();
    generations.insert(1, stored);
    st.repos.insert(
        repo_id.to_string(),
        RepoFixture {
            subject_id: "subj-01".to_string(),
            repository_id: repo_id.to_string(),
            display_name: repo_id.to_string(),
            incarnation: 1,
            fencing_epoch: 1,
            state: "active".to_string(),
            current_generation: Some(1),
            generations,
            delete_receipt: None,
        },
    );
}

fn encode_raw_manifest_page(page_no: u64, rows: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!(["p1", page_no.to_string(), rows]))
        .expect("encode raw manifest page")
}

fn b64_path(parts: &[&str]) -> Vec<String> {
    parts
        .iter()
        .map(|s| URL_SAFE_NO_PAD.encode(s.as_bytes()))
        .collect()
}

fn run_raw_manifest_expect_integrity_fail(
    fixture: &LoopbackHttpsFixture,
    dirs_ctx: (&Path, &Path),
    case_name: &str,
    profile_id: &str,
    raw_pages: Vec<Vec<u8>>,
    raw_chunks: Vec<Vec<u8>>,
    logical_bytes: u64,
) -> String {
    let (home, private_parent) = dirs_ctx;
    let repo_id = format!("repo-{case_name}");
    seed_raw_manifest_generation(
        fixture,
        &repo_id,
        profile_id,
        raw_pages,
        raw_chunks,
        logical_bytes,
    );
    let target = private_parent.join(format!("target-{case_name}"));
    let out = run_managed_restore_cli(
        home,
        home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            &repo_id,
            "--incarnation",
            "1",
            "--target",
            target.to_str().expect("utf8"),
        ],
    );
    assert!(
        !out.status.success(),
        "raw case '{case_name}' unexpectedly succeeded! stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        fs::symlink_metadata(&target).is_err(),
        "raw case '{case_name}' leaked target '{}'",
        target.display()
    );
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("LBR-REPO-002"),
        "raw case '{case_name}' expected LBR-REPO-002, got: {stderr}"
    );
    stderr
}

struct ValidPackedFixture {
    pack: BuiltPack,
    index_bytes: Vec<u8>,
    lfs_oid: String,
    lfs_payload: Vec<u8>,
    cat_bytes: Vec<u8>,
    db_bytes: Vec<u8>,
    capture_bytes: Vec<u8>,
    worktree_files: Vec<(Vec<Vec<u8>>, Vec<u8>)>,
}

fn make_valid_packed_fixture() -> ValidPackedFixture {
    let base_blob = b"hello base blob content for delta chain testing\n".to_vec();
    let ofs_suffix = b"plus ofs-delta appended lines!\n";
    let mut ofs_result = base_blob.clone();
    ofs_result.extend_from_slice(ofs_suffix);
    let ofs_delta =
        make_delta_copy_then_insert(base_blob.len() as u64, base_blob.len(), ofs_suffix);

    let ref_suffix = b"and ref-delta second generation!\n";
    let mut ref_result = ofs_result.clone();
    ref_result.extend_from_slice(ref_suffix);
    let ref_delta =
        make_delta_copy_then_insert(ofs_result.len() as u64, ofs_result.len(), ref_suffix);

    let lfs_payload = b"verified-lfs-binary-payload-for-sr12a\n".to_vec();
    let lfs_oid = sha256_hex(&lfs_payload);
    let lfs_pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{lfs_oid}\nsize {}\n",
        lfs_payload.len()
    )
    .into_bytes();

    let base_blob_oid = sha1_git_hash("blob", &base_blob);
    let ofs_blob_oid = sha1_git_hash("blob", &ofs_result);
    let ref_blob_oid = sha1_git_hash("blob", &ref_result);
    let lfs_ptr_oid = sha1_git_hash("blob", &lfs_pointer);

    let tree_payload = make_tree_payload(&[
        ("100644", "base.txt", &base_blob_oid),
        ("100644", "large.bin", &lfs_ptr_oid),
        ("100644", "ofs.txt", &ofs_blob_oid),
        ("100644", "ref.txt", &ref_blob_oid),
    ]);
    let tree_oid = sha1_git_hash("tree", &tree_payload);
    let commit_payload = make_commit_payload(&tree_oid, &[], "sr12a packed delta commit");
    let commit_oid = sha1_git_hash("commit", &commit_payload);
    let tag_payload = make_tag_payload(&commit_oid, "commit", "v1.0-sr12a", "release tag");
    let tag_oid = sha1_git_hash("tag", &tag_payload);

    let pack = build_pack_and_idx(&[
        PackBuildSpec::Base {
            ty_code: 3,
            payload: base_blob.clone(),
        },
        PackBuildSpec::OfsDelta {
            base_index: 0,
            base_ty_code: 3,
            delta: ofs_delta,
            result_payload: ofs_result.clone(),
        },
        PackBuildSpec::RefDelta {
            base_oid: ofs_blob_oid,
            base_ty_code: 3,
            delta: ref_delta,
            result_payload: ref_result.clone(),
        },
        PackBuildSpec::Base {
            ty_code: 3,
            payload: lfs_pointer,
        },
        PackBuildSpec::Base {
            ty_code: 2,
            payload: tree_payload,
        },
        PackBuildSpec::Base {
            ty_code: 1,
            payload: commit_payload,
        },
        PackBuildSpec::Base {
            ty_code: 4,
            payload: tag_payload,
        },
    ]);

    let index_bytes = build_dirc_v2_index(&[
        (0o100644, base_blob_oid, "base.txt"),
        (0o100644, lfs_ptr_oid, "large.bin"),
        (0o100644, ofs_blob_oid, "ofs.txt"),
        (0o100644, ref_blob_oid, "ref.txt"),
    ]);

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let db = build_logical_db_with_refs(vec![
        ("Head", Some("main"), None),
        ("Branch", Some("main"), Some(commit_oid.to_string())),
        ("Tag", Some("v1.0-sr12a"), Some(tag_oid.to_string())),
    ]);
    let db_bytes = serde_json::to_vec(&db).expect("db");
    let capture_db = make_valid_capture_logical_db(&commit_oid.to_string(), &tree_oid.to_string());
    let capture_bytes = serde_json::to_vec(&capture_db).expect("capture db");

    let worktree_files = vec![
        (path_comps(&["worktrees", "main", "base.txt"]), base_blob),
        (path_comps(&["worktrees", "main", "ofs.txt"]), ofs_result),
        (path_comps(&["worktrees", "main", "ref.txt"]), ref_result),
    ];

    ValidPackedFixture {
        pack,
        index_bytes,
        lfs_oid,
        lfs_payload,
        cat_bytes,
        db_bytes,
        capture_bytes,
        worktree_files,
    }
}

impl ValidPackedFixture {
    fn archive_files(&self, use_idx_v1: bool) -> Vec<(Vec<Vec<u8>>, Vec<u8>)> {
        let pack_stem = format!("pack-{}", self.pack.pack_hash);
        let idx_bytes = if use_idx_v1 {
            self.pack.idx_v1_bytes.clone()
        } else {
            self.pack.idx_v2_bytes.clone()
        };
        let mut files = vec![
            (path_comps(&["catalog.v1"]), self.cat_bytes.clone()),
            (
                path_comps(&["common", "db", "libra.logical.v1.json"]),
                self.db_bytes.clone(),
            ),
            (
                path_comps(&["common", "db", "capture.logical.v1.json"]),
                self.capture_bytes.clone(),
            ),
            (path_comps(&["common", "index"]), self.index_bytes.clone()),
            (
                path_comps(&["common", "objects", "pack", &format!("{pack_stem}.pack")]),
                self.pack.pack_bytes.clone(),
            ),
            (
                path_comps(&["common", "objects", "pack", &format!("{pack_stem}.idx")]),
                idx_bytes,
            ),
            (
                path_comps(&[
                    "common",
                    "lfs",
                    "objects",
                    &self.lfs_oid[..2],
                    &self.lfs_oid[2..4],
                    &self.lfs_oid,
                ]),
                self.lfs_payload.clone(),
            ),
        ];
        files.extend(self.worktree_files.clone());
        files
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr12a_valid_packed_repo_with_deltas_tags_lfs_and_capture_db_restores_cleanly() {
    let token = "tok-sr12a-valid";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12a-ok").await;

    // 1. Real Libra repo packed with `libra repack -a -d`, annotated tag, LFS object, and capture.db!
    let src_repo = tmp.path().join("src-packed");
    fs::create_dir_all(&src_repo).expect("mkdir src-packed");
    init_rich_repo(&src_repo, &home);
    // Add a second commit modifying src/app.txt so repack exercises real delta compression.
    let updated = format!(
        "{}sr12a second commit delta line\n",
        fs::read_to_string(src_repo.join("src/app.txt")).expect("read app")
    );
    fs::write(src_repo.join("src/app.txt"), updated.as_bytes()).expect("write app v2");
    assert!(
        run_managed_restore_cli(&src_repo, &home, None, &["add", "src/app.txt"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(&src_repo, &home, None, &["commit", "-m", "second commit"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(
            &src_repo,
            &home,
            None,
            &["tag", "-a", "v1.0", "-m", "annotated release tag"]
        )
        .status
        .success()
    );
    let repack = run_managed_restore_cli(&src_repo, &home, None, &["repack", "-a", "-d"]);
    assert!(
        repack.status.success(),
        "libra repack -a -d failed: {}",
        String::from_utf8_lossy(&repack.stderr)
    );
    let pack_entries: Vec<_> = fs::read_dir(src_repo.join(".libra/objects/pack"))
        .expect("read pack dir")
        .flatten()
        .collect();
    assert!(
        pack_entries.len() >= 2,
        "expected .pack and .idx after repack, found {}",
        pack_entries.len()
    );

    // Seed a real `.libra/private/capture.db` via the single-owner capture store initializer.
    {
        let cap_db = libra::internal::ai::capture::store::open(
            &src_repo.join(".libra"),
            libra::internal::ai::capture::store::COMMAND_BUSY_TIMEOUT,
        )
        .await
        .expect("open capture store");
        cap_db
            .execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, working_dir, metadata_json, redaction_report, started_at, last_event_at, schema_version, sync_revision, scope_state) VALUES ('codex__real-1', 'codex', 'real-1', 'active', '/repo', '{}', '{}', 1700000000, 1700000010, 1, 1, 'legacy_unknown')".to_string(),
            ))
            .await
            .expect("insert real capture session");
    }

    let real_snap = snaps.join("snap-real-packed");
    let snap_out = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            real_snap.to_str().expect("utf8"),
        ],
    );
    assert!(
        snap_out.status.success(),
        "snapshot real packed repo failed: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );
    fixture.seed_exported_snapshot(
        "subj-01",
        "repo-real-packed",
        "real-packed",
        1,
        1,
        &real_snap,
    );

    let real_target = private_parent.join("restored-real-packed");
    let restore_real = run_managed_restore_cli(
        &home,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            "repo-real-packed",
            "--incarnation",
            "1",
            "--target",
            real_target.to_str().expect("utf8"),
        ],
    );
    assert!(
        restore_real.status.success(),
        "restore real packed repo failed: {}",
        String::from_utf8_lossy(&restore_real.stderr)
    );
    assert!(
        run_managed_restore_cli(&real_target, &home, None, &["status"])
            .status
            .success()
    );
    assert!(
        run_managed_restore_cli(&real_target, &home, None, &["log", "-n", "2"])
            .status
            .success()
    );
    let restored_cap = real_target.join(".libra/private/capture.db");
    assert!(
        restored_cap.is_file(),
        "expected rebuilt .libra/private/capture.db"
    );
    assert!(
        !real_target
            .join(".libra/managed-capture.logical.v1.json")
            .exists(),
        "staging capture logical JSON must not leak into delivered repo"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::symlink_metadata(real_target.join(".libra/private"))
            .expect("stat private dir")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::symlink_metadata(&restored_cap)
            .expect("stat capture.db")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, ".libra/private must be 0700");
        assert_eq!(file_mode, 0o600, ".libra/private/capture.db must be 0600");
    }
    let db_url = format!("sqlite://{}?mode=ro", restored_cap.display());
    let conn = Database::connect(&db_url)
        .await
        .expect("connect capture.db");
    let row = conn
        .query_one_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT session_id FROM agent_session WHERE session_id = 'codex__real-1'".to_string(),
        ))
        .await
        .expect("query capture.db")
        .expect("restored capture session row");
    let sid: String = row.try_get_by_index(0).expect("session_id col");
    assert_eq!(sid, "codex__real-1");

    // 2. Synthetic packed repo with explicit OFS_DELTA + REF_DELTA + annotated Tag + LFS + all 5 capture tables
    //    verified with BOTH `.idx` v2 and `.idx` v1!
    let packed_fx = make_valid_packed_fixture();
    for (label, use_v1) in [("idx-v2", false), ("idx-v1", true)] {
        let snap_dir = snaps.join(format!("snap-synth-{label}"));
        build_synthetic_snapshot(
            &snap_dir,
            "repository-v1",
            Vec::new(),
            packed_fx.archive_files(use_v1),
        );
        let repo_id = format!("repo-synth-{label}");
        fixture.seed_exported_snapshot("subj-01", &repo_id, label, 1, 1, &snap_dir);

        let target = private_parent.join(format!("restored-synth-{label}"));
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                &repo_id,
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(
            out.status.success(),
            "valid packed repo ({label}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let cap_path = target.join(".libra/private/capture.db");
        assert!(cap_path.is_file());
        let cap_conn = Database::connect(format!("sqlite://{}?mode=ro", cap_path.display()))
            .await
            .expect("open synthetic capture.db");
        for tbl in [
            "agent_session",
            "agent_checkpoint",
            "agent_session_commit",
            "agent_checkpoint_prune_tombstone",
            "agent_import_tombstone",
        ] {
            let cnt_row = cap_conn
                .query_one_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    format!("SELECT COUNT(*) FROM \"{tbl}\""),
                ))
                .await
                .expect("count capture table")
                .expect("count row");
            let cnt: i64 = cnt_row.try_get_by_index(0).expect("count int");
            assert_eq!(cnt, 1, "expected 1 restored row in {tbl} ({label})");
        }
    }
}

#[tokio::test]
async fn sr12a_rejects_corrupt_pack_idx_and_orphan_pack_files() {
    let token = "tok-sr12a-pack";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12a-pack").await;

    let base_fx = make_valid_packed_fixture();
    let pack_stem = format!("pack-{}", base_fx.pack.pack_hash);
    let pack_rel = path_comps(&["common", "objects", "pack", &format!("{pack_stem}.pack")]);
    let idx_rel = path_comps(&["common", "objects", "pack", &format!("{pack_stem}.idx")]);

    let replace_file =
        |files: &mut Vec<(Vec<Vec<u8>>, Vec<u8>)>, target_path: &[Vec<u8>], new_bytes: Vec<u8>| {
            for (p, b) in files.iter_mut() {
                if p.as_slice() == target_path {
                    *b = new_bytes;
                    return;
                }
            }
            panic!("file not found in base archive");
        };

    // 1. Corrupt `.pack` payload byte
    {
        let mut files = base_fx.archive_files(false);
        let mut bad_pack = base_fx.pack.pack_bytes.clone();
        bad_pack[20] ^= 0xff;
        replace_file(&mut files, &pack_rel, bad_pack);
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "pack-corrupt-payload",
            "repository-v1",
            Vec::new(),
            files,
        );
    }

    // 2. Corrupt `.pack` trailing checksum
    {
        let mut files = base_fx.archive_files(false);
        let mut bad_pack = base_fx.pack.pack_bytes.clone();
        let last = bad_pack.len() - 1;
        bad_pack[last] ^= 0x01;
        replace_file(&mut files, &pack_rel, bad_pack);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "pack-corrupt-trailer",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("checksum"), "{err}");
    }

    // 3. Corrupt `.idx` trailing checksum
    {
        let mut files = base_fx.archive_files(false);
        let mut bad_idx = base_fx.pack.idx_v2_bytes.clone();
        let last = bad_idx.len() - 1;
        bad_idx[last] ^= 0x55;
        replace_file(&mut files, &idx_rel, bad_idx);
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "idx-corrupt-checksum",
            "repository-v1",
            Vec::new(),
            files,
        );
    }

    // 4. `.idx` pack-hash disagrees with `.pack` trailer (with valid `.idx` own checksum)
    {
        let mut files = base_fx.archive_files(false);
        let wrong_pack_hash = sha1_raw_bytes(b"different-pack");
        let bad_idx = build_idx_v2(&base_fx.pack.entries, &wrong_pack_hash);
        replace_file(&mut files, &idx_rel, bad_idx);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "idx-wrong-pack-hash",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("checksum mismatch"), "{err}");
    }

    // 5. `.idx` CRC32 mismatch against actual `.pack` entry (recomputed valid `.idx` checksum)
    {
        let mut files = base_fx.archive_files(false);
        let mut bad_entries = base_fx.pack.entries.clone();
        bad_entries[0].2 ^= 0xdead_beef;
        let bad_idx = build_idx_v2(&bad_entries, &base_fx.pack.pack_hash);
        replace_file(&mut files, &idx_rel, bad_idx);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "idx-crc32-mismatch",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("CRC32"), "{err}");
    }

    // 6. `.idx` offset mismatch against actual `.pack` entry
    {
        let mut files = base_fx.archive_files(false);
        let mut bad_entries = base_fx.pack.entries.clone();
        bad_entries[0].1 += 1;
        let bad_idx = build_idx_v2(&bad_entries, &base_fx.pack.pack_hash);
        replace_file(&mut files, &idx_rel, bad_idx);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "idx-offset-mismatch",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("offset"), "{err}");
    }

    // 7. Orphan `.pack` without `.idx`
    {
        let mut files = base_fx.archive_files(false);
        files.retain(|(p, _)| p.as_slice() != idx_rel.as_slice());
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "orphan-pack",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("orphan pack file"), "{err}");
    }

    // 8. Orphan `.idx` without `.pack`
    {
        let mut files = base_fx.archive_files(false);
        files.retain(|(p, _)| p.as_slice() != pack_rel.as_slice());
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "orphan-idx",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("orphan pack index"), "{err}");
    }

    // 9. Unexpected stray file & non-empty `.install.lock` in `.libra/objects/pack/`
    {
        let mut files = base_fx.archive_files(false);
        files.push((
            path_comps(&["common", "objects", "pack", "stray.tmp"]),
            b"junk".to_vec(),
        ));
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "pack-stray-file",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("unexpected file"), "{err}");
    }
    {
        let mut files = base_fx.archive_files(false);
        files.push((
            path_comps(&[
                "common",
                "objects",
                "pack",
                &format!("{pack_stem}.install.lock"),
            ]),
            b"smuggled-bytes".to_vec(),
        ));
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "pack-nonempty-install-lock",
            "repository-v1",
            Vec::new(),
            files,
        );
        assert!(err.contains("non-empty pack lock"), "{err}");
    }
}

#[tokio::test]
async fn sr12a_rejects_corrupt_index_and_missing_or_wrong_type_index_oids() {
    let token = "tok-sr12a-index";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12a-idx").await;

    let (blob_oid, blob_zlib) = make_loose_object("blob", b"index test content\n");
    let tree_payload = make_tree_payload(&[("100644", "file.txt", &blob_oid)]);
    let (tree_oid, tree_zlib) = make_loose_object("tree", &tree_payload);
    let commit_payload = make_commit_payload(&tree_oid, &[], "index test commit");
    let (commit_oid, commit_zlib) = make_loose_object("commit", &commit_payload);

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![
        ("Head", Some("main"), None),
        ("Branch", Some("main"), Some(commit_oid.to_string())),
    ]))
    .expect("db");

    let base_files = |index_bytes: Vec<u8>| -> Vec<(Vec<Vec<u8>>, Vec<u8>)> {
        vec![
            (path_comps(&["catalog.v1"]), cat_bytes.clone()),
            (
                path_comps(&["common", "db", "libra.logical.v1.json"]),
                db_bytes.clone(),
            ),
            (path_comps(&["common", "index"]), index_bytes),
            (loose_object_archive_path(&blob_oid), blob_zlib.clone()),
            (loose_object_archive_path(&tree_oid), tree_zlib.clone()),
            (loose_object_archive_path(&commit_oid), commit_zlib.clone()),
            (
                path_comps(&["worktrees", "main", "file.txt"]),
                b"index test content\n".to_vec(),
            ),
        ]
    };

    // 1. Bad magic bytes
    {
        let mut idx = build_dirc_v2_index(&[(0o100644, blob_oid, "file.txt")]);
        idx[..4].copy_from_slice(b"NOPE");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "index-bad-magic",
            "repository-v1",
            Vec::new(),
            base_files(idx),
        );
        assert!(err.contains("magic"), "{err}");
    }

    // 2. Corrupt trailing checksum
    {
        let mut idx = build_dirc_v2_index(&[(0o100644, blob_oid, "file.txt")]);
        let last = idx.len() - 1;
        idx[last] ^= 0xff;
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "index-bad-checksum",
            "repository-v1",
            Vec::new(),
            base_files(idx),
        );
        assert!(err.contains("checksum"), "{err}");
    }

    // 3. Non-zero NUL padding byte (with recomputed valid checksum)
    {
        let mut idx = build_dirc_v2_index(&[(0o100644, blob_oid, "file.txt")]);
        let body_len = idx.len() - 20;
        idx[body_len - 1] = 0x42; // corrupt last padding byte
        let new_sha = sha1_raw_bytes(&idx[..body_len]);
        idx[body_len..].copy_from_slice(new_sha.as_ref());
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "index-nonzero-pad",
            "repository-v1",
            Vec::new(),
            base_files(idx),
        );
        assert!(err.contains("padding"), "{err}");
    }

    // 4. Invalid file mode (`0o100666`)
    {
        let idx = build_dirc_v2_index(&[(0o100666, blob_oid, "file.txt")]);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "index-invalid-mode",
            "repository-v1",
            Vec::new(),
            base_files(idx),
        );
        assert!(err.contains("invalid file mode"), "{err}");
    }

    // 5. Index entry referencing missing blob OID
    {
        let missing_oid = sha1_git_hash("blob", b"never stored anywhere");
        let idx = build_dirc_v2_index(&[(0o100644, missing_oid, "file.txt")]);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "index-missing-oid",
            "repository-v1",
            Vec::new(),
            base_files(idx),
        );
        assert!(err.contains("missing object"), "{err}");
    }

    // 6. Index entry referencing a commit OID instead of a blob OID
    {
        let idx = build_dirc_v2_index(&[(0o100644, commit_oid, "file.txt")]);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "index-wrong-obj-type",
            "repository-v1",
            Vec::new(),
            base_files(idx),
        );
        assert!(err.contains("expects blob"), "{err}");
    }
}

#[tokio::test]
async fn sr12a_rejects_corrupt_lfs_objects_bad_shard_and_pointer_size_mismatch() {
    let token = "tok-sr12a-lfs";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12a-lfs").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db");

    let real_payload = b"authentic lfs payload bytes\n";
    let real_oid = sha256_hex(real_payload);

    // 1. LFS object payload SHA-256 mismatch
    {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "lfs-sha-mismatch",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&[
                        "common",
                        "lfs",
                        "objects",
                        &real_oid[..2],
                        &real_oid[2..4],
                        &real_oid,
                    ]),
                    b"TAMPERED lfs payload bytes!!\n".to_vec(),
                ),
            ],
        );
        assert!(err.contains("LFS object SHA-256 mismatch"), "{err}");
    }

    // 2. LFS shard prefix mismatch (`aa/bb/<other_oid>`)
    {
        let wrong_d1 = if &real_oid[..2] == "00" { "ff" } else { "00" };
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "lfs-bad-shard",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&[
                        "common",
                        "lfs",
                        "objects",
                        wrong_d1,
                        &real_oid[2..4],
                        &real_oid,
                    ]),
                    real_payload.to_vec(),
                ),
            ],
        );
        assert!(err.contains("canonical SHA-256 shard path"), "{err}");
    }

    // 3. Unexpected entry under `.libra/lfs/`
    {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "lfs-unexpected-entry",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["common", "lfs", "rogue.bin"]),
                    b"rogue".to_vec(),
                ),
            ],
        );
        assert!(err.contains("unexpected entry"), "{err}");
    }

    // 4. LFS object valid SHA-256, but size disagrees with LFS pointer blob in object DB
    {
        let bogus_ptr = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{real_oid}\nsize {}\n",
            real_payload.len() + 999
        );
        let (ptr_oid, ptr_zlib) = make_loose_object("blob", bogus_ptr.as_bytes());
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "lfs-pointer-size-mismatch",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&ptr_oid), ptr_zlib),
                (
                    path_comps(&[
                        "common",
                        "lfs",
                        "objects",
                        &real_oid[..2],
                        &real_oid[2..4],
                        &real_oid,
                    ]),
                    real_payload.to_vec(),
                ),
            ],
        );
        assert!(err.contains("disagrees with LFS pointer size"), "{err}");
    }
}

#[tokio::test]
async fn sr12a_rejects_incomplete_reference_closure_and_invalid_capture_logical_db() {
    let token = "tok-sr12a-closure";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12a-clos").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");

    let (blob_oid, blob_zlib) = make_loose_object("blob", b"closure blob\n");
    let tree_payload = make_tree_payload(&[("100644", "a.txt", &blob_oid)]);
    let (tree_oid, tree_zlib) = make_loose_object("tree", &tree_payload);
    let commit_payload = make_commit_payload(&tree_oid, &[], "closure commit");
    let (commit_oid, commit_zlib) = make_loose_object("commit", &commit_payload);
    let missing_oid = sha1_git_hash("commit", b"non-existent object");

    // 1. Dangling Branch pointing to missing commit OID
    {
        let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![(
            "Branch",
            Some("main"),
            Some(missing_oid.to_string()),
        )]))
        .expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "ref-dangling-branch",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
            ],
        );
        assert!(err.contains("dangling reference"), "{err}");
    }

    // 2. Branch pointing to a Blob instead of a Commit
    {
        let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![(
            "Branch",
            Some("main"),
            Some(blob_oid.to_string()),
        )]))
        .expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "ref-branch-points-to-blob",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&blob_oid), blob_zlib.clone()),
            ],
        );
        assert!(err.contains("expected commit"), "{err}");
    }

    // 3. Commit referencing missing Tree OID
    {
        let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![(
            "Branch",
            Some("main"),
            Some(commit_oid.to_string()),
        )]))
        .expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "closure-missing-tree",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&commit_oid), commit_zlib.clone()),
            ],
        );
        assert!(err.contains("reference closure broken"), "{err}");
    }

    // 4. Commit referencing missing Parent commit OID
    {
        let child_payload = make_commit_payload(&tree_oid, &[missing_oid], "orphan child");
        let (child_oid, child_zlib) = make_loose_object("commit", &child_payload);
        let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![(
            "Branch",
            Some("main"),
            Some(child_oid.to_string()),
        )]))
        .expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "closure-missing-parent",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&blob_oid), blob_zlib.clone()),
                (loose_object_archive_path(&tree_oid), tree_zlib.clone()),
                (loose_object_archive_path(&child_oid), child_zlib),
            ],
        );
        assert!(err.contains("reference closure broken"), "{err}");
    }

    // 5. Tree referencing missing Blob OID
    {
        let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![(
            "Branch",
            Some("main"),
            Some(commit_oid.to_string()),
        )]))
        .expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "closure-missing-blob",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&tree_oid), tree_zlib.clone()),
                (loose_object_archive_path(&commit_oid), commit_zlib.clone()),
            ],
        );
        assert!(err.contains("reference closure broken"), "{err}");
    }

    // 6. Annotated Tag referencing missing target commit OID
    {
        let bad_tag_payload = make_tag_payload(&missing_oid, "commit", "v-broken", "broken tag");
        let (bad_tag_oid, bad_tag_zlib) = make_loose_object("tag", &bad_tag_payload);
        let db_bytes = serde_json::to_vec(&build_logical_db_with_refs(vec![(
            "Tag",
            Some("v-broken"),
            Some(bad_tag_oid.to_string()),
        )]))
        .expect("db");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "closure-tag-missing-target",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&bad_tag_oid), bad_tag_zlib),
            ],
        );
        assert!(err.contains("reference closure broken"), "{err}");
    }

    // 7. `capture.logical.v1.json` fail-closed checks: wrong role, bad version, forbidden/SQLi tables,
    //    unknown column, and FK violation!
    let minimal_db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("min db");
    let pwn_db = tmp.path().join("capture_sqli_pwn.db");

    // 7a. Wrong database_role
    {
        let mut cap = make_valid_capture_logical_db(&commit_oid.to_string(), &tree_oid.to_string());
        cap.database_role = "libra".to_string();
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "capture-wrong-role",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    minimal_db_bytes.clone(),
                ),
                (
                    path_comps(&["common", "db", "capture.logical.v1.json"]),
                    serde_json::to_vec(&cap).expect("cap"),
                ),
            ],
        );
        assert!(err.contains("database_role"), "{err}");
    }

    // 7b. Forbidden tables & stacked SQLi table name
    for (case, bad_tbl) in [
        ("capture-forbidden-audit", "agent_audit_log".to_string()),
        ("capture-forbidden-schema", "schema_versions".to_string()),
        (
            "capture-sqli-table",
            format!(
                "agent_session\"; ATTACH DATABASE '{}' AS pwn; --",
                pwn_db.display()
            ),
        ),
    ] {
        let mut cap = make_valid_capture_logical_db(&commit_oid.to_string(), &tree_oid.to_string());
        cap.tables.insert(bad_tbl, Vec::new());
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            case,
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    minimal_db_bytes.clone(),
                ),
                (
                    path_comps(&["common", "db", "capture.logical.v1.json"]),
                    serde_json::to_vec(&cap).expect("cap"),
                ),
            ],
        );
        assert!(err.contains("unsupported or forbidden table"), "{err}");
    }
    assert!(
        !pwn_db.exists(),
        "capture.logical.v1.json SQLi must never execute"
    );

    // 7c. Unknown column in `agent_session`
    {
        let mut cap = make_valid_capture_logical_db(&commit_oid.to_string(), &tree_oid.to_string());
        if let Some(rows) = cap.tables.get_mut("agent_session") {
            rows[0].insert(
                "evil_injected_col".to_string(),
                LogicalSqlValue::Text("boom".to_string()),
            );
        }
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "capture-unknown-col",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    minimal_db_bytes.clone(),
                ),
                (
                    path_comps(&["common", "db", "capture.logical.v1.json"]),
                    serde_json::to_vec(&cap).expect("cap"),
                ),
            ],
        );
        assert!(err.contains("unknown column"), "{err}");
    }

    // 7d. Foreign-key violation (`agent_checkpoint` without parent `agent_session`)
    {
        let mut cap = make_valid_capture_logical_db(&commit_oid.to_string(), &tree_oid.to_string());
        cap.tables.remove("agent_session");
        cap.tables.remove("agent_session_commit");
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "capture-fk-violation",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    minimal_db_bytes,
                ),
                (
                    path_comps(&["common", "db", "capture.logical.v1.json"]),
                    serde_json::to_vec(&cap).expect("cap"),
                ),
            ],
        );
    }
}

#[tokio::test]
async fn sr12b_rejects_zlib_bombs_in_loose_and_packed_objects() {
    let token = "tok-sr12b-zlib";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    let snaps = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&snaps).expect("mkdir snaps");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12b-zlib").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db");
    let dummy_oid = sha1_raw_bytes(b"bomb-slot");

    // 1. Loose object header > 64 bytes with no NUL delimiter
    {
        let no_nul_hdr = vec![b'A'; 128];
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "zlib-loose-huge-hdr",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    loose_object_archive_path(&dummy_oid),
                    zlib_compress(&no_nul_hdr),
                ),
            ],
        );
        assert!(err.contains("header exceeds"), "{err}");
    }

    // 2. Loose object declaring tiny size (`blob 8\0`) but inflating a 2 MiB bomb payload
    {
        let mut bomb = b"blob 8\0".to_vec();
        bomb.resize(bomb.len() + 2 * 1024 * 1024, 0u8);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "zlib-loose-trailing-bomb",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (loose_object_archive_path(&dummy_oid), zlib_compress(&bomb)),
            ],
        );
        assert!(err.contains("exceeds declared size"), "{err}");
    }

    // 3. Loose object with > 128x expansion ratio above 1 MiB floor (2 MiB zeros -> ~2 KiB zlib)
    {
        let zero_payload = vec![0u8; 2 * 1024 * 1024];
        let (oid, zbytes) = make_loose_object("blob", &zero_payload);
        assert!(
            zbytes.len() < 8 * 1024,
            "expected high compression ratio for 2 MiB zeros"
        );
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "zlib-loose-ratio-bomb",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (loose_object_archive_path(&oid), zbytes),
            ],
        );
        assert!(err.contains("expansion limit"), "{err}");
    }

    // 4. Loose object declaring > 128 MiB size (refused immediately from header without inflating)
    {
        let huge_hdr = b"blob 134217729\0tiny";
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "zlib-loose-declared-over-cap",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    loose_object_archive_path(&dummy_oid),
                    zlib_compress(huge_hdr),
                ),
            ],
        );
        assert!(err.contains("exceeds maximum allowed limit"), "{err}");
    }

    // 5. Pack entry zlib expansion ratio bomb (2 MiB zeros compressed to ~2 KiB inside valid pack+idx)
    {
        let zero_payload = vec![0u8; 2 * 1024 * 1024];
        let bomb_pack = build_pack_and_idx(&[PackBuildSpec::Base {
            ty_code: 3,
            payload: zero_payload,
        }]);
        let stem = format!("pack-{}", bomb_pack.pack_hash);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "zlib-pack-ratio-bomb",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["common", "objects", "pack", &format!("{stem}.pack")]),
                    bomb_pack.pack_bytes,
                ),
                (
                    path_comps(&["common", "objects", "pack", &format!("{stem}.idx")]),
                    bomb_pack.idx_v2_bytes,
                ),
            ],
        );
        assert!(err.contains("expansion limit"), "{err}");
    }

    // 6. Pack entry declaring > 128 MiB in varint header (refused before inflating)
    {
        let mut pack = Vec::new();
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&1u32.to_be_bytes());
        let entry_start = pack.len();
        pack.extend_from_slice(&encode_pack_entry_header(3, 128 * 1024 * 1024 + 1));
        pack.extend_from_slice(&zlib_compress(b"x"));
        let crc = crc32fast::hash(&pack[entry_start..]);
        let pack_hash = sha1_raw_bytes(&pack);
        pack.extend_from_slice(pack_hash.as_ref());
        let idx = build_idx_v2(&[(dummy_oid, entry_start as u64, crc)], &pack_hash);
        let stem = format!("pack-{pack_hash}");
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            (&home, &private_parent, &snaps),
            "zlib-pack-declared-over-cap",
            "repository-v1",
            Vec::new(),
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (
                    path_comps(&["common", "objects", "pack", &format!("{stem}.pack")]),
                    pack,
                ),
                (
                    path_comps(&["common", "objects", "pack", &format!("{stem}.idx")]),
                    idx,
                ),
            ],
        );
        assert!(err.contains("exceeds maximum allowed limit"), "{err}");
    }
}

#[tokio::test]
async fn sr12b_supports_bounded_sparse_zeros_and_rejects_oversized_sparse_zeros_and_metadata() {
    let token = "tok-sr12b-bounds";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12b-b").await;

    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db");

    // 1. Positive test: valid 128 KiB sparse-zero file (`ManifestRow::Zero`) spans 2x static 64 KiB writes
    //    and verifies exact SHA-256!
    {
        let mut chunk0 = Vec::new();
        let cat_off = 0u64;
        chunk0.extend_from_slice(&cat_bytes);
        let db_off = chunk0.len() as u64;
        chunk0.extend_from_slice(&db_bytes);

        let zero_len = 131_072usize; // 2 * 64 KiB
        let zero_sha = sha256_hex(&vec![0u8; zero_len]);
        let logical_bytes = cat_bytes.len() as u64 + db_bytes.len() as u64 + zero_len as u64;

        let rows = vec![
            ManifestRow::Block {
                occurrence: 0,
                length: chunk0.len() as u64,
                sha256: sha256_hex(&chunk0),
            },
            ManifestRow::File {
                path: path_comps(&["catalog.v1"]),
                mode: "0644".to_string(),
                size: cat_bytes.len() as u64,
                sha256: sha256_hex(&cat_bytes),
            },
            ManifestRow::Extent {
                occurrence: 0,
                offset: cat_off,
                length: cat_bytes.len() as u64,
            },
            ManifestRow::Dir {
                path: path_comps(&["common"]),
                mode: "0755".to_string(),
            },
            ManifestRow::Dir {
                path: path_comps(&["common", "db"]),
                mode: "0755".to_string(),
            },
            ManifestRow::File {
                path: path_comps(&["common", "db", "libra.logical.v1.json"]),
                mode: "0644".to_string(),
                size: db_bytes.len() as u64,
                sha256: sha256_hex(&db_bytes),
            },
            ManifestRow::Extent {
                occurrence: 0,
                offset: db_off,
                length: db_bytes.len() as u64,
            },
            ManifestRow::Dir {
                path: path_comps(&["worktrees"]),
                mode: "0755".to_string(),
            },
            ManifestRow::Dir {
                path: path_comps(&["worktrees", "main"]),
                mode: "0755".to_string(),
            },
            ManifestRow::File {
                path: path_comps(&["worktrees", "main", "zeros.bin"]),
                mode: "0644".to_string(),
                size: zero_len as u64,
                sha256: zero_sha,
            },
            ManifestRow::Zero {
                length: zero_len as u64,
            },
        ];
        let pages: Vec<Vec<u8>> = pack_manifest_pages(rows)
            .expect("pack sparse zero pages")
            .into_iter()
            .map(|p| p.bytes)
            .collect();
        seed_raw_manifest_generation(
            &fixture,
            "repo-sparse-ok",
            "repository-v1",
            pages,
            vec![chunk0],
            logical_bytes,
        );
        let ok_target = private_parent.join("restored-sparse-ok");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-sparse-ok",
                "--incarnation",
                "1",
                "--target",
                ok_target.to_str().expect("utf8"),
            ],
        );
        assert!(
            out.status.success(),
            "valid 128 KiB sparse zero restore failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let restored_zeros = fs::read(ok_target.join("zeros.bin")).expect("read zeros.bin");
        assert_eq!(restored_zeros.len(), zero_len);
        assert!(restored_zeros.iter().all(|&b| b == 0));
    }

    // 2. Over-limit sparse-zero bomb (`64 MiB + 1`) rejected BEFORE writing any disk data!
    {
        let bomb_zero_len: u64 = 64 * 1024 * 1024 + 1;
        let fake_sha = "0".repeat(64);
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["d", b64_path(&["worktrees"]), "0755"],
                ["d", b64_path(&["worktrees", "main"]), "0755"],
                [
                    "f",
                    b64_path(&["worktrees", "main", "bomb.bin"]),
                    "0644",
                    bomb_zero_len.to_string(),
                    fake_sha
                ],
                ["z", bomb_zero_len.to_string()]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "sparse-zero-bomb",
            "repository-v1",
            vec![page],
            Vec::new(),
            bomb_zero_len,
        );
        assert!(err.contains("sparse zero"), "{err}");
    }

    // 3. Oversized metadata JSON declarations rejected during manifest parse BEFORE chunk download:
    //    `catalog.v1` (> 4 MiB), `libra.logical.v1.json` (> 32 MiB),
    //    `capture.logical.v1.json` (> 32 MiB), `entries.v1.json` (> 4 MiB).
    let fake_sha = "a".repeat(64);
    let oversized_meta_cases: &[(&str, &[&str], u64)] = &[
        (
            "meta-oversize-catalog",
            &["catalog.v1"],
            4 * 1024 * 1024 + 1,
        ),
        (
            "meta-oversize-libra-db",
            &["common", "db", "libra.logical.v1.json"],
            32 * 1024 * 1024 + 1,
        ),
        (
            "meta-oversize-capture-db",
            &["common", "db", "capture.logical.v1.json"],
            32 * 1024 * 1024 + 1,
        ),
        (
            "meta-oversize-quarantine",
            &["common", "quarantine", "entries.v1.json"],
            4 * 1024 * 1024 + 1,
        ),
    ];
    for &(case_name, path, bad_size) in oversized_meta_cases {
        let mut rows_json: Vec<serde_json::Value> = Vec::new();
        for depth in 1..path.len() {
            rows_json.push(serde_json::json!(["d", b64_path(&path[..depth]), "0755"]));
        }
        rows_json.push(serde_json::json!([
            "f",
            b64_path(path),
            "0644",
            bad_size.to_string(),
            fake_sha
        ]));
        rows_json.push(serde_json::json!(["z", bad_size.to_string()]));
        let page = encode_raw_manifest_page(0, serde_json::Value::Array(rows_json));
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            case_name,
            "repository-v1",
            vec![page],
            Vec::new(),
            bad_size,
        );
        assert!(
            err.contains("exceeds maximum allowed size"),
            "{case_name}: {err}"
        );
    }

    // 4. Oversized `.libra/managed-quarantine/entries.v1.json` (> 4 MiB) refused during `--activate-quarantined`!
    {
        let repo = tmp.path().join("oversize-activate-repo");
        fs::create_dir_all(&repo).expect("mkdir repo");
        init_rich_repo(&repo, &home);
        let q_path = repo.join(RESTORED_QUARANTINE_REL_PATH);
        fs::create_dir_all(q_path.parent().expect("q parent")).expect("mkdir q dir");
        fs::write(&q_path, vec![b' '; 4 * 1024 * 1024 + 1]).expect("write huge quarantine json");
        let res = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(
            !res.status.success(),
            "oversized quarantine manifest must fail"
        );
        let err = String::from_utf8_lossy(&res.stderr);
        assert!(err.contains("LBR-REPO-002"), "{err}");
        assert!(err.contains("exceeds hard limit"), "{err}");
    }
}

#[tokio::test]
async fn sr12b_rejects_seal_and_manifest_resource_limits_bad_parent_order_and_uncovered_occurrences()
 {
    let token = "tok-sr12b-manifest";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr12b-m").await;

    // 1. Seal upper bounds (`page_count = 4097`, `logical_bytes = 1_000_000_000_001`) rejected with LBR-REPO-002!
    let over_limit_seal_cases: &[(&str, &str, &str)] = &[
        ("seal-page-count-4097", "page_count", "4097"),
        (
            "seal-logical-bytes-over-1tb",
            "logical_bytes",
            "1000000000001",
        ),
    ];
    for &(case_name, field, bad_val) in over_limit_seal_cases {
        let field_owned = field.to_string();
        let bad_val_owned = bad_val.to_string();
        let responder = CustomAcquireHttpsResponder::start(move |_req| {
            let mut seal = serde_json::json!({
                "seal_id": "seal-sr12b-limit",
                "protocol_version": "libra-managed-repository-v1",
                "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
                "profile_id": "repository-v1",
                "profile_revision": "1",
                "profile_digest": TEST_PROFILE_DIGEST,
                "subject_id": "subj-01",
                "repository_id": "repo-limit",
                "incarnation": "1",
                "generation": "1",
                "capture_class": "managed",
                "manifest_root": "a".repeat(64),
                "page_count": "1",
                "logical_bytes": "10",
                "occurrence_count": "1",
                "object_map_digest": "b".repeat(64),
            });
            seal[&field_owned] = serde_json::Value::String(bad_val_owned.clone());
            (
                200,
                serde_json::json!({
                    "lease_id": "lease-sr12b-limit",
                    "subject_id": "subj-01",
                    "repository_id": "repo-limit",
                    "incarnation": "1",
                    "generation": "1",
                    "state": "active",
                    "expires_at": "2026-12-28T00:00:00Z",
                    "absolute_deadline": "2026-12-28T01:00:00Z",
                    "renew_count": "0",
                    "seal": seal,
                }),
            )
        });
        seed_managed_restore_session(&home, &responder.origin, token, "u-sr12b-lim").await;
        let target = private_parent.join(format!("target-{case_name}"));
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&responder.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &responder.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-limit",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success(), "{case_name} must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("LBR-REPO-002"), "{case_name}: {err}");
        assert!(
            !target.exists(),
            "{case_name} must not create target directory"
        );
    }

    let payload = b"0123456789ab".to_vec(); // 12 bytes
    let payload_sha = sha256_hex(&payload);

    // 2. Manifest `blk_len` > 96 MiB (`96 * 1024 * 1024 + 1`) rejected
    {
        let bad_blk_len: u64 = 96 * 1024 * 1024 + 1;
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", bad_blk_len.to_string(), payload_sha],
                ["f", b64_path(&["a.txt"]), "0644", "12", payload_sha],
                ["x", "0", "0", "12"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-blk-len-over-96mib",
            "committed-files-v1",
            vec![page],
            vec![payload.clone()],
            12,
        );
        assert!(err.contains("violates allowed range"), "{err}");
    }

    // 3. Manifest `logical_bytes` sum mismatch against sealed `logical_bytes`
    {
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", "12", payload_sha],
                ["f", b64_path(&["a.txt"]), "0644", "12", payload_sha],
                ["x", "0", "0", "12"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-logical-bytes-mismatch",
            "committed-files-v1",
            vec![page],
            vec![payload.clone()],
            99, // sealed logical_bytes disagrees with file sum (12)
        );
        assert!(err.contains("logical_bytes"), "{err}");
    }

    // 4. Parent-directory prefix ordering violation: missing parent `d` entry
    {
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", "12", payload_sha],
                [
                    "f",
                    b64_path(&["sub", "file.txt"]),
                    "0644",
                    "12",
                    payload_sha
                ],
                ["x", "0", "0", "12"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-missing-parent-dir",
            "committed-files-v1",
            vec![page],
            vec![payload.clone()],
            12,
        );
        assert!(err.contains("parent-directory prefix ordering"), "{err}");
    }

    // 5. Parent-directory prefix ordering violation: file used as parent of nested entry
    {
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", "12", payload_sha],
                [
                    "f",
                    b64_path(&["a"]),
                    "0644",
                    "6",
                    sha256_hex(&payload[..6])
                ],
                ["x", "0", "0", "6"],
                [
                    "f",
                    b64_path(&["a", "b"]),
                    "0644",
                    "6",
                    sha256_hex(&payload[6..])
                ],
                ["x", "0", "6", "6"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-file-as-parent",
            "committed-files-v1",
            vec![page],
            vec![payload.clone()],
            12,
        );
        assert!(err.contains("parent-directory prefix ordering"), "{err}");
    }

    // 6. Uncovered block occurrence: completely unused occurrence 1
    {
        let chunk1 = b"unused".to_vec();
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", "12", payload_sha],
                ["b", "1", "6", sha256_hex(&chunk1)],
                ["f", b64_path(&["a.txt"]), "0644", "12", payload_sha],
                ["x", "0", "0", "12"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-unused-occurrence",
            "committed-files-v1",
            vec![page],
            vec![payload.clone(), chunk1],
            12,
        );
        assert!(err.contains("is not fully covered"), "{err}");
    }

    // 7. Partially covered block occurrence (only bytes [0..10] of 12 covered)
    {
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", "12", payload_sha],
                [
                    "f",
                    b64_path(&["a.txt"]),
                    "0644",
                    "10",
                    sha256_hex(&payload[..10])
                ],
                ["x", "0", "0", "10"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-partial-occurrence",
            "committed-files-v1",
            vec![page],
            vec![payload.clone()],
            10,
        );
        assert!(err.contains("is not fully covered"), "{err}");
    }

    // 8. Non-contiguous gap inside block occurrence (`[0..5]` and `[8..12]`, skipping `[5..8]`)
    {
        let mut combined = Vec::new();
        combined.extend_from_slice(&payload[..5]);
        combined.extend_from_slice(&payload[8..12]);
        let page = encode_raw_manifest_page(
            0,
            serde_json::json!([
                ["b", "0", "12", payload_sha],
                [
                    "f",
                    b64_path(&["a.txt"]),
                    "0644",
                    "9",
                    sha256_hex(&combined)
                ],
                ["x", "0", "0", "5"],
                ["x", "0", "8", "4"]
            ]),
        );
        let err = run_raw_manifest_expect_integrity_fail(
            &fixture,
            (&home, &private_parent),
            "manifest-gapped-occurrence",
            "committed-files-v1",
            vec![page],
            vec![payload],
            9,
        );
        assert!(err.contains("uncovered gap"), "{err}");
    }
}

#[cfg(feature = "storage-sqlite")]
fn assert_zero_leaked_leases(fixture: &LoopbackHttpsFixture, context: &str) {
    let st = fixture.state.lock().expect("lock state");
    assert!(
        !st.leases.is_empty(),
        "{context}: expected at least one restore lease to be acquired"
    );
    let active_leaked: Vec<_> = st
        .leases
        .values()
        .filter(|l| !l.released && !l.expired)
        .collect();
    assert!(
        active_leaked.is_empty(),
        "{context}: leaked active restore lease(s): {active_leaked:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
fn assert_all_restore_calls_sent_storage_version(fixture: &LoopbackHttpsFixture, context: &str) {
    let st = fixture.state.lock().expect("lock state");
    let restore_calls: Vec<_> = st
        .received_version_headers
        .iter()
        .filter(|(route, _)| route.contains("/api/repository-storage/restore"))
        .collect();
    assert!(
        !restore_calls.is_empty(),
        "{context}: expected at least one /api/repository-storage/restore request"
    );
    for (route, ver) in restore_calls {
        assert_eq!(
            ver.as_deref(),
            Some(MANAGED_STORAGE_PROTOCOL_VERSION),
            "{context}: route '{route}' missing exact Libra-Storage-Version header"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
fn seed_rich_repo_via_snapshot(
    fixture: &LoopbackHttpsFixture,
    home: &Path,
    tmp_root: &Path,
    repo_id: &str,
) -> (PathBuf, StoredGeneration) {
    let src_repo = tmp_root.join(format!("src-{repo_id}"));
    let snap_dir = tmp_root.join(format!("snap-{repo_id}"));
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, home);
    let snap = run_managed_restore_cli(
        &src_repo,
        home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(
        snap.status.success(),
        "snapshot export failed: {}",
        String::from_utf8_lossy(&snap.stderr)
    );
    let stored = fixture.seed_exported_snapshot("subj-01", repo_id, repo_id, 1, 1, &snap_dir);
    (src_repo, stored)
}

#[cfg(feature = "storage-sqlite")]
async fn connect_restore_client_with_timeouts(
    home: &Path,
    origin: &str,
    ca_cert: &Path,
    control_timeout: std::time::Duration,
    stream_idle_timeout: std::time::Duration,
) -> ManagedStorageClient {
    static CONNECT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = CONNECT_LOCK.lock().await;
    let global_db = home.join("global-config.db");
    let prev_home = std::env::var_os("HOME");
    let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let prev_gdb = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
    let prev_ca = std::env::var_os(MANAGED_CA_CERT_ENV);
    let prev_test = std::env::var_os("LIBRA_TEST");
    // SAFETY: serialized by `CONNECT_LOCK` within this isolated integration test binary.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", &global_db);
        std::env::set_var(MANAGED_CA_CERT_ENV, ca_cert);
        std::env::set_var("LIBRA_TEST", "1");
    }
    let client = ManagedStorageClient::connect_with_timeouts(
        origin,
        std::time::Duration::from_secs(5),
        control_timeout,
        stream_idle_timeout,
    )
    .await
    .expect("connect_with_timeouts");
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
        match prev_ca {
            Some(v) => std::env::set_var(MANAGED_CA_CERT_ENV, v),
            None => std::env::remove_var(MANAGED_CA_CERT_ENV),
        }
        match prev_test {
            Some(v) => std::env::set_var("LIBRA_TEST", v),
            None => std::env::remove_var("LIBRA_TEST"),
        }
    }
    client
}

#[cfg(feature = "storage-sqlite")]
fn make_managed_restore_flags(host: &str, target: PathBuf) -> ManagedRestoreFlags {
    ManagedRestoreFlags {
        managed: true,
        host: host.to_string(),
        list_subjects: false,
        list_repos: false,
        subject: Some("subj-01".to_string()),
        incarnation: Some(1),
        target: Some(target),
        expected_protocol_digest: Some(TEST_FROZEN_DOC_SHA256.to_string()),
        expected_profile: Some("repository-v1".to_string()),
        activate_quarantined: None,
        confirm_activate: false,
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr13a_streaming_range_resume_multi_disconnect_and_storage_version_headers() {
    let token = "tok-sr13a-resume";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13a-r").await;

    let (src_repo, stored) = seed_rich_repo_via_snapshot(&fixture, &home, tmp.path(), "repo-sr13a");
    let chunk0_len = stored.chunks.get(&0).expect("chunk 0").0.len();
    assert!(
        chunk0_len > 1536,
        "chunk 0 must be > 1536 bytes to exercise multi-disconnect Range resume, got {chunk0_len}"
    );

    // Inject BOTH a genuine 200 OK mid-stream TLS disconnect at 512 bytes AND a genuine
    // 206 Partial Content mid-stream TLS disconnect after 512 more bytes!
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.truncate_first_chunk_get_bytes = Some(512);
        st.faults.truncate_first_range_get_bytes = Some(512);
    }

    let restored_dir = private_parent.join("restored-sr13a-multi");
    let out = run_managed_restore_cli(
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
            "repo-sr13a",
            "--incarnation",
            "1",
            "--expected-protocol-digest",
            TEST_FROZEN_DOC_SHA256,
            "--expected-profile",
            "repository-v1",
            "--target",
            restored_dir.to_str().expect("utf8"),
        ],
    );
    assert!(
        out.status.success(),
        "multi-disconnect streaming Range resume failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(restored_dir.join("src/app.txt")).expect("read app.txt"),
        fs::read(src_repo.join("src/app.txt")).expect("read src app.txt")
    );

    let expected_first_range = format!("bytes=512-{}", chunk0_len - 1);
    let expected_second_range = format!("bytes=1024-{}", chunk0_len - 1);
    {
        let st = fixture.state.lock().expect("lock");
        assert!(
            st.restore_range_headers.contains(&expected_first_range),
            "expected first Range '{expected_first_range}', got {:?}",
            st.restore_range_headers
        );
        assert!(
            st.restore_range_headers.contains(&expected_second_range),
            "expected second Range '{expected_second_range}', got {:?}",
            st.restore_range_headers
        );
    }
    assert_all_restore_calls_sent_storage_version(&fixture, "sr13a multi-disconnect");
    assert_zero_leaked_leases(&fixture, "sr13a multi-disconnect");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr13a_rejects_unsolicited_206_unexpected_200_mismatched_content_range_and_version_drift() {
    let token = "tok-sr13a-adv";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);

    // Export once and reuse across isolated fixture instances per adversarial case.
    let src_repo = tmp.path().join("src-adv");
    let snap_dir = tmp.path().join("snap-adv");
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);
    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    enum AdvCase {
        Unsolicited206,
        Unexpected200OnResume,
        WrongRangeStart,
        WrongRangeEnd,
        WrongRangeTotal,
        MissingContentRange,
        ObjectVersionDrift,
    }

    let cases: &[(&str, AdvCase, &str)] = &[
        (
            "unsolicited-206",
            AdvCase::Unsolicited206,
            "unsolicited HTTP 206",
        ),
        (
            "unexpected-200-on-resume",
            AdvCase::Unexpected200OnResume,
            "unexpected HTTP 200 OK",
        ),
        (
            "wrong-range-start",
            AdvCase::WrongRangeStart,
            "Content-Range",
        ),
        ("wrong-range-end", AdvCase::WrongRangeEnd, "Content-Range"),
        (
            "wrong-range-total",
            AdvCase::WrongRangeTotal,
            "Content-Range",
        ),
        (
            "missing-content-range",
            AdvCase::MissingContentRange,
            "missing Content-Range",
        ),
        (
            "object-version-drift",
            AdvCase::ObjectVersionDrift,
            "Libra-Object-Version changed",
        ),
    ];

    for (name, case, expected_needle) in cases {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        let stored =
            fixture.seed_exported_snapshot("subj-01", "repo-adv", "repo-adv", 1, 1, &snap_dir);
        let chunk0_len = stored.chunks.get(&0).expect("chunk 0").0.len();
        {
            let mut st = fixture.state.lock().expect("lock");
            match case {
                AdvCase::Unsolicited206 => {
                    st.faults.unsolicited_206_on_full_get = true;
                }
                AdvCase::Unexpected200OnResume => {
                    st.faults.truncate_first_chunk_get_bytes = Some(512);
                    st.faults.return_200_on_range_resume = true;
                }
                AdvCase::WrongRangeStart => {
                    st.faults.truncate_first_chunk_get_bytes = Some(512);
                    st.faults.override_range_content_range =
                        Some(format!("bytes 513-{}/{chunk0_len}", chunk0_len - 1));
                }
                AdvCase::WrongRangeEnd => {
                    st.faults.truncate_first_chunk_get_bytes = Some(512);
                    st.faults.override_range_content_range =
                        Some(format!("bytes 512-{}/{chunk0_len}", chunk0_len - 2));
                }
                AdvCase::WrongRangeTotal => {
                    st.faults.truncate_first_chunk_get_bytes = Some(512);
                    st.faults.override_range_content_range =
                        Some(format!("bytes 512-{}/{}", chunk0_len - 1, chunk0_len + 10));
                }
                AdvCase::MissingContentRange => {
                    st.faults.truncate_first_chunk_get_bytes = Some(512);
                    st.faults.omit_range_content_range = true;
                }
                AdvCase::ObjectVersionDrift => {
                    st.faults.truncate_first_chunk_get_bytes = Some(512);
                    st.faults.override_range_object_version = Some("999.999".to_string());
                }
            }
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13a-adv").await;
        let target = private_parent.join(format!("must-not-exist-{name}"));
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-adv",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success(), "case {name} must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002") && err.contains(expected_needle),
            "case {name} expected LBR-REPO-002 + '{expected_needle}', got: {err}"
        );
        assert!(
            !target.exists(),
            "case {name} must not create target directory"
        );
        assert_zero_leaked_leases(&fixture, name);
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr13a_aborts_oversized_manifest_page_and_chunk_streams_and_enforces_idle_timeout() {
    let token = "tok-sr13a-bounds";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);

    let src_repo = tmp.path().join("src-bounds");
    let snap_dir = tmp.path().join("snap-bounds");
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);
    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    // 1. Manifest page with Content-Length > 1 MiB rejected immediately before reading body.
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot("subj-01", "repo-b1", "repo-b1", 1, 1, &snap_dir);
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .stream_oversized_page_with_content_length = Some(2 * 1024 * 1024);
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13a-b1").await;
        let target = private_parent.join("must-not-exist-page-cl");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-b1",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002") && err.contains("exceeds maximum allowed size"),
            "{err}"
        );
        assert!(!target.exists());
        assert_zero_leaked_leases(&fixture, "oversized page Content-Length");
    }

    // 2. Chunked (no Content-Length) oversized manifest page (> 1 MiB) aborted mid-stream!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot("subj-01", "repo-b2", "repo-b2", 1, 1, &snap_dir);
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .stream_oversized_chunked_page_bytes = Some(4 * 1024 * 1024);
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13a-b2").await;
        let target = private_parent.join("must-not-exist-page-chunked");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-b2",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002") && err.contains("exceeded maximum allowed size"),
            "{err}"
        );
        assert!(!target.exists());
        assert_zero_leaked_leases(&fixture, "oversized chunked page");
    }

    // 3. Chunked (no Content-Length) oversized chunk (> expected_len) aborted mid-stream!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot("subj-01", "repo-b3", "repo-b3", 1, 1, &snap_dir);
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .stream_oversized_chunked_occurrence_extra = Some(4096);
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13a-b3").await;
        let target = private_parent.join("must-not-exist-chunk-chunked");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-b3",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002") && err.contains("exceeded"),
            "{err}"
        );
        assert!(!target.exists());
        assert_zero_leaked_leases(&fixture, "oversized chunked chunk");
    }

    // 4. Stalled chunk stream triggers per-chunk idle timeout promptly and releases active lease!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot("subj-01", "repo-b4", "repo-b4", 1, 1, &snap_dir);
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .stall_chunk_get_after_bytes = Some((256, 800));
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13a-b4").await;
        let client = connect_restore_client_with_timeouts(
            &home,
            &fixture.origin,
            &fixture.ca_cert_path,
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(250),
        )
        .await;
        let target = private_parent.join("must-not-exist-stalled");
        let flags = make_managed_restore_flags(&fixture.origin, target.clone());
        let res = run_managed_restore_with_client(&client, &flags, "repo-b4").await;
        match res {
            Err(ManagedCloudError::Network(msg)) => {
                assert!(
                    msg.contains("timed out reading restore"),
                    "expected per-chunk idle timeout message, got: {msg}"
                );
            }
            other => panic!("expected Network idle timeout error, got: {other:?}"),
        }
        assert!(!target.exists());
        assert_zero_leaked_leases(&fixture, "stalled chunk idle timeout");
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr13b_proactive_lease_renew_refreshes_expiry_without_extra_roundtrips_for_normal_restore()
{
    let token = "tok-sr13b-renew";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);

    let src_repo = tmp.path().join("src-renew");
    let snap_dir = tmp.path().join("snap-renew");
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);
    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    // 1. Normal 15-minute lease TTL: completes with ZERO unnecessary `op: "renew"` round-trips!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot("subj-01", "repo-normal", "repo-normal", 1, 1, &snap_dir);
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-norm").await;
        let target = private_parent.join("restored-normal-ttl");
        let out = run_managed_restore_cli(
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
                "repo-normal",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(
            out.status.success(),
            "normal restore failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let r_out: ManagedRestoreOutput =
            serde_json::from_value(env["data"].clone()).expect("restore data");
        assert_eq!(r_out.renew_count, 0);
        {
            let st = fixture.state.lock().expect("lock");
            assert_eq!(
                st.restore_renew_count, 0,
                "normal short restore must not issue unnecessary renew calls"
            );
            assert_eq!(st.restore_acquire_count, 1);
        }
        assert_all_restore_calls_sent_storage_version(&fixture, "sr13b normal restore");
        assert_zero_leaked_leases(&fixture, "sr13b normal restore");
    }

    // 2. Imminent lease expiry (30s TTL < 120s lead window): proactively calls `op: "renew"`
    //    and refreshes `expires_at` on the SAME lease without re-acquiring!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-proactive",
            "repo-proactive",
            1,
            1,
            &snap_dir,
        );
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.initial_lease_ttl_secs = Some(30);
            st.faults.renew_lease_ttl_secs = Some(900);
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-pro").await;
        let before_restore = chrono::Utc::now();
        let target = private_parent.join("restored-proactive-renew");
        let out = run_managed_restore_cli(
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
                "repo-proactive",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(
            out.status.success(),
            "proactive renew restore failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let r_out: ManagedRestoreOutput =
            serde_json::from_value(env["data"].clone()).expect("restore data");
        assert_eq!(r_out.renew_count, 1, "expected exactly 1 proactive renewal");
        let refreshed_exp = chrono::DateTime::parse_from_rfc3339(&r_out.expires_at)
            .expect("valid expires_at")
            .with_timezone(&chrono::Utc);
        assert!(
            refreshed_exp >= before_restore + chrono::Duration::seconds(600),
            "refreshed expires_at ({refreshed_exp}) must reflect 900s renewal window"
        );
        {
            let st = fixture.state.lock().expect("lock");
            assert_eq!(st.restore_renew_count, 1);
            assert_eq!(st.restore_acquire_count, 1);
            assert_eq!(
                st.restore_ops_log,
                vec![
                    ("acquire".to_string(), r_out.lease_id.clone()),
                    ("renew".to_string(), r_out.lease_id.clone()),
                    ("release".to_string(), r_out.lease_id.clone()),
                ],
                "expected exact acquire -> renew -> release lifecycle on the same lease"
            );
        }
        assert_all_restore_calls_sent_storage_version(&fixture, "sr13b proactive renew");
        assert_zero_leaked_leases(&fixture, "sr13b proactive renew");
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr13b_renew_rejects_seal_tamper_and_expiry_downgrade_and_reacquire_verifies_full_seal() {
    let token = "tok-sr13b-verify";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);

    let src_repo = tmp.path().join("src-verify");
    let snap_dir = tmp.path().join("snap-verify");
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);
    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    // 1. `renew` returns a mismatched/tampered `seal` -> rejected with LBR-REPO-002 + lease released!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        let stored = fixture.seed_exported_snapshot(
            "subj-01",
            "repo-renew-seal",
            "repo-renew-seal",
            1,
            1,
            &snap_dir,
        );
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.initial_lease_ttl_secs = Some(30);
            st.faults.tamper_renew_seal = Some(serde_json::json!({
                "seal_id": stored.seal_id,
                "protocol_version": "libra-managed-repository-v1",
                "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
                "profile_id": stored.profile_id,
                "profile_revision": stored.profile_revision,
                "profile_digest": TEST_PROFILE_DIGEST,
                "subject_id": "subj-01",
                "repository_id": "repo-renew-seal",
                "incarnation": "1",
                "generation": "1",
                "capture_class": "managed",
                "manifest_root": "f".repeat(64),
                "page_count": stored.page_count.to_string(),
                "logical_bytes": stored.logical_bytes.to_string(),
                "occurrence_count": stored.occurrence_count.to_string(),
                "object_map_digest": stored.object_map_digest,
            }));
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-rs").await;
        let target = private_parent.join("must-not-exist-renew-seal");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-renew-seal",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002") && err.contains("renew lease response seal"),
            "{err}"
        );
        assert!(!target.exists());
        assert_zero_leaked_leases(&fixture, "renew tampered seal");
    }

    // 2. `renew` downgrades `expires_at` -> rejected with LBR-REPO-002 + lease released!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-renew-dg",
            "repo-renew-dg",
            1,
            1,
            &snap_dir,
        );
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.initial_lease_ttl_secs = Some(30);
            st.faults.downgrade_renew_expires_at = true;
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-dg").await;
        let target = private_parent.join("must-not-exist-renew-dg");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-renew-dg",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-REPO-002") && err.contains("downgraded expires_at"),
            "{err}"
        );
        assert!(!target.exists());
        assert_zero_leaked_leases(&fixture, "renew downgraded expires_at");
    }

    // 3. `renew` returns 409 LEASE_LIMIT -> releases old lease, falls back to verified re-acquire, succeeds!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-reacq-ok",
            "repo-reacq-ok",
            1,
            1,
            &snap_dir,
        );
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.initial_lease_ttl_secs = Some(30);
            st.faults.fail_renew_with_lease_limit = true;
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-rok").await;
        let target = private_parent.join("restored-reacquire-ok");
        let out = run_managed_restore_cli(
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
                "repo-reacq-ok",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(
            out.status.success(),
            "fallback re-acquire on LEASE_LIMIT failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        {
            let st = fixture.state.lock().expect("lock");
            assert_eq!(st.restore_renew_count, 1);
            assert_eq!(st.restore_acquire_count, 2);
            assert_eq!(st.leases.len(), 2);
            assert!(
                st.leases.values().all(|l| l.released),
                "BOTH original lease and re-acquired lease must be released: {:?}",
                st.leases
            );
        }
        assert_all_restore_calls_sent_storage_version(&fixture, "sr13b LEASE_LIMIT fallback");
    }

    // 4. Fallback re-acquire tampers a seal field (`profile_digest`) OR mismatches `subject_id` ->
    //    rejected with LBR-REPO-002 AND BOTH leases are released (zero leak)!
    for (case_name, tamper_seal, tamper_subject) in [
        (
            "reacquire-tampered-profile-digest",
            Some(("profile_digest".to_string(), "c".repeat(64))),
            None,
        ),
        (
            "reacquire-mismatched-subject",
            None,
            Some("subj-other".to_string()),
        ),
    ] {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-reacq-bad",
            "repo-reacq-bad",
            1,
            1,
            &snap_dir,
        );
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.initial_lease_ttl_secs = Some(30);
            st.faults.fail_renew_with_lease_limit = true;
            st.faults.tamper_reacquire_seal_field = tamper_seal;
            st.faults.tamper_reacquire_identity_subject = tamper_subject;
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-rbad").await;
        let target = private_parent.join(format!("must-not-exist-{case_name}"));
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-reacq-bad",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success(), "{case_name} must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("LBR-REPO-002"), "{case_name}: {err}");
        assert!(!target.exists());
        {
            let st = fixture.state.lock().expect("lock");
            assert_eq!(st.restore_acquire_count, 2);
            assert!(
                st.leases.values().all(|l| l.released),
                "{case_name}: BOTH leases must be released: {:?}",
                st.leases
            );
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sr13b_zero_lease_leak_on_validate_seal_failure_base_changed_and_future_cancellation() {
    let token = "tok-sr13b-noleak";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private-parent");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);

    let src_repo = tmp.path().join("src-noleak");
    let snap_dir = tmp.path().join("snap-noleak");
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);
    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    // 1. `validate_seal_proof` fails immediately after `acquire` -> acquired lease MUST be released!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-seal-fail",
            "repo-seal-fail",
            1,
            1,
            &snap_dir,
        );
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .tamper_acquire_seal_field = Some(("page_count".to_string(), "0".to_string()));
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-sf").await;
        let target = private_parent.join("must-not-exist-seal-fail");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-seal-fail",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("LBR-REPO-002"), "{err}");
        assert!(!target.exists());
        {
            let st = fixture.state.lock().expect("lock");
            assert_eq!(st.leases.len(), 1);
            assert!(
                st.leases.values().all(|l| l.released),
                "validate_seal_proof failure must release acquired lease: {:?}",
                st.leases
            );
        }
    }

    // 2. `BASE_CHANGED` during re-acquire -> BOTH old lease AND newly acquired generation lease MUST be released!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-base-chg",
            "repo-base-chg",
            1,
            1,
            &snap_dir,
        );
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.initial_lease_ttl_secs = Some(30);
            st.faults.fail_renew_with_lease_limit = true;
            st.faults.bump_generation_on_reacquire = true;
        }
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-bc").await;
        let target = private_parent.join("must-not-exist-base-changed");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-base-chg",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("BASE_CHANGED"), "{err}");
        assert!(!target.exists());
        {
            let st = fixture.state.lock().expect("lock");
            assert_eq!(st.restore_acquire_count, 2);
            assert_eq!(st.leases.len(), 2);
            assert!(
                st.leases.values().all(|l| l.released),
                "BASE_CHANGED re-acquire must release BOTH old and newly acquired leases: {:?}",
                st.leases
            );
        }
    }

    // 3. Async future cancellation mid-download -> Drop spawns best-effort `op: "release"`!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot("subj-01", "repo-cancel", "repo-cancel", 1, 1, &snap_dir);
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .stall_chunk_get_after_bytes = Some((128, 5000));
        seed_managed_restore_session(&home, &fixture.origin, token, "u-sr13b-can").await;
        let client = connect_restore_client_with_timeouts(
            &home,
            &fixture.origin,
            &fixture.ca_cert_path,
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(10),
        )
        .await;
        let target = private_parent.join("must-not-exist-cancelled");
        let flags = make_managed_restore_flags(&fixture.origin, target.clone());

        let task = tokio::spawn(async move {
            let _ = run_managed_restore_with_client(&client, &flags, "repo-cancel").await;
        });

        // Wait until the restore task has acquired its lease, entered the stalled chunk GET,
        // and the server has flushed the partial chunk body prefix before stalling.
        let mut saw_chunk_get = false;
        for _ in 0..3000 {
            if task.is_finished() {
                break;
            }
            {
                let st = fixture.state.lock().expect("lock");
                if st.stalled_chunk_prefix_flushed > 0 {
                    saw_chunk_get = !task.is_finished();
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if !saw_chunk_get || task.is_finished() {
            let st = fixture.state.lock().expect("lock");
            panic!(
                "restore task did not pause after stalled chunk GET prefix flush before cancellation (task_finished={}, stalled_chunk_prefix_flushed={}, request_log={:?})",
                task.is_finished(),
                st.stalled_chunk_prefix_flushed,
                st.request_log
            );
        }

        task.abort();
        assert!(
            matches!(task.await, Err(err) if err.is_cancelled()),
            "restore task must still be running and get cancelled mid-stall"
        );

        // Wait for `ActiveRestoreLease::drop` background release to reach the server.
        let mut released = false;
        for _ in 0..3000 {
            {
                let st = fixture.state.lock().expect("lock");
                if !st.leases.is_empty() && st.leases.values().all(|l| l.released) {
                    released = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            released,
            "cancelled restore future must release its active lease via Drop guard: {:?}",
            fixture.state.lock().expect("lock").leases
        );
        assert!(!target.exists());
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn p1_1_rejects_ntfs_short_names_ads_hfs_ignorable_and_unicode_full_casefold_collisions() {
    let token = "tok-p1-1-paths";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private");
    let snap_parent = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    fs::create_dir_all(&snap_parent).expect("mkdir snaps");
    seed_managed_restore_session(&home, &fixture.origin, token, "u-p1-1").await;

    let ctx = (
        home.as_path(),
        private_parent.as_path(),
        snap_parent.as_path(),
    );
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db json");
    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");

    let base_repo_files = |extra: Vec<(Vec<Vec<u8>>, Vec<u8>)>| {
        let mut v = vec![
            (path_comps(&["catalog.v1"]), cat_bytes.clone()),
            (
                path_comps(&["common", "db", "libra.logical.v1.json"]),
                db_bytes.clone(),
            ),
        ];
        v.extend(extra);
        v
    };

    // 1. NTFS 8.3 short-name aliases (`LIBRA~1`, `GIT~1`, `GI7EBA~1`, `GITMOD~1`), NTFS ADS
    //    (`.libra::$INDEX_ALLOCATION`), HFS+ default-ignorable code points (`.l\u{200c}ibra`,
    //    `.g\u{200d}it`), and Unicode case-folded (`ſ`) forbidden names.
    for (case_name, bad_comp) in [
        ("ntfs-libra-1", "LIBRA~1"),
        ("ntfs-git-1", "GIT~1"),
        ("ntfs-gi7eba-1", "GI7EBA~1"),
        ("ntfs-gitmod-1", "GITMOD~1"),
        ("ntfs-ads-libra", ".libra::$INDEX_ALLOCATION"),
        ("hfs-zwnj-libra", ".l\u{200c}ibra"),
        ("hfs-zwj-git", ".g\u{200d}it"),
        ("unicode-gitmodules", ".gitmodule\u{017F}"),
        ("unicode-cursor", ".cur\u{017F}or"),
        ("unicode-windsurf", ".wind\u{017F}urf"),
    ] {
        run_synthetic_restore_expect_integrity_fail(
            &fixture,
            ctx,
            case_name,
            "repository-v1",
            vec![],
            base_repo_files(vec![(
                path_comps(&["worktrees", "main", bad_comp, "evil.txt"]),
                b"blocked".to_vec(),
            )]),
        );
    }

    // 1b. Benign short-looking names (`lib~1`, `g~1`, `p~1`, `co~2.txt`, `coffee~1.txt`) and
    //     harmless emoji ZWJ filename (`👩‍💻.md`) MUST export AND restore cleanly!
    {
        let benign_repo = tmp.path().join("repo-benign-names");
        fs::create_dir_all(&benign_repo).expect("mkdir benign_repo");
        init_rich_repo(&benign_repo, &home);
        let benign = [
            ("lib~1", "ok-lib-1\n"),
            ("g~1", "ok-g-1\n"),
            ("p~1", "ok-p-1\n"),
            ("co~2.txt", "ok-co-2\n"),
            ("coffee~1.txt", "ok-coffee-1\n"),
            ("\u{1F469}\u{200D}\u{1F4BB}.md", "# emoji ok\n"),
        ];
        for (name, body) in benign {
            fs::write(benign_repo.join(name), body).expect("write benign");
        }
        let benign_snap = tmp.path().join("snap-benign-names");
        let snap_out = run_managed_restore_cli(
            &benign_repo,
            &home,
            None,
            &[
                "cloud",
                "snapshot",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--output",
                benign_snap.to_str().expect("utf8"),
            ],
        );
        assert!(
            snap_out.status.success(),
            "benign snapshot failed: {}",
            String::from_utf8_lossy(&snap_out.stderr)
        );
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-benign-names",
            "repo-benign-names",
            1,
            1,
            &benign_snap,
        );
        let benign_target = private_parent.join("restored-benign-names");
        let rest_out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-benign-names",
                "--incarnation",
                "1",
                "--target",
                benign_target.to_str().expect("utf8"),
            ],
        );
        assert!(
            rest_out.status.success(),
            "benign restore failed: {}",
            String::from_utf8_lossy(&rest_out.stderr)
        );
        for (name, body) in benign {
            assert_eq!(
                fs::read_to_string(benign_target.join(name)).expect("read restored benign"),
                body,
                "benign file '{name}' content mismatch after restore"
            );
        }
    }

    // 2. Full Unicode Default Case Folding collisions: `ß` vs `ss`, `ẞ` vs `ss`, `ς` vs `σ`, `ﬁ` vs `fi`.
    for (case_name, name_a, name_b) in [
        ("casefold-eszett-lower", "straße.txt", "strasse.txt"),
        ("casefold-eszett-upper", "STRAẞE.txt", "strasse.txt"),
        ("casefold-greek-sigma", "όρος.txt", "όροσ.txt"),
        ("casefold-ligature-fi", "ﬁle.txt", "file.txt"),
    ] {
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            ctx,
            case_name,
            "committed-files-v1",
            vec![],
            vec![
                (path_comps(&[name_a]), b"a".to_vec()),
                (path_comps(&[name_b]), b"b".to_vec()),
            ],
        );
        assert!(
            err.contains("collision"),
            "case '{case_name}' expected collision diagnostic, got: {err}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn p1_2_gitmodules_round_trips_quarantined_in_both_profiles_while_raw_archive_is_refused() {
    let token = "tok-p1-2-gitmodules";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private");
    let src_repo = tmp.path().join("repo-with-submodules");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-p1-2").await;

    // Add both root `.gitmodules` and nested `sub/.gitmodules` PLUS legitimate quarantined
    // execution controls (`core.pager` + execution-bearing `.gitattributes`) and commit them.
    let root_gitmodules =
        "[submodule \"vendor\"]\n\tpath = vendor\n\turl = https://example.com/vendor.git\n";
    let nested_gitmodules =
        "[submodule \"inner\"]\n\tpath = inner\n\turl = https://example.com/inner.git\n";
    let legit_attrs = "*.dat filter=legit_driver\n";
    fs::write(src_repo.join(".gitmodules"), root_gitmodules).expect("write .gitmodules");
    fs::create_dir_all(src_repo.join("sub")).expect("mkdir sub");
    fs::write(src_repo.join("sub/.gitmodules"), nested_gitmodules).expect("write sub/.gitmodules");
    fs::write(src_repo.join("sub/keep.txt"), "kept\n").expect("write sub/keep.txt");
    fs::write(src_repo.join(".gitattributes"), legit_attrs).expect("write .gitattributes");
    for args in [
        &["config", "core.pager", "less -FRX"][..],
        &[
            "add",
            ".gitmodules",
            "sub/.gitmodules",
            "sub/keep.txt",
            ".gitattributes",
        ][..],
        &["commit", "-m", "add gitmodules and legit controls"][..],
    ] {
        let out = run_managed_restore_cli(&src_repo, &home, None, args);
        assert!(
            out.status.success(),
            "libra {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 1. `repository-v1` export -> restore round-trip:
    //    - export succeeds and EXCLUDES `.gitmodules` via `excluded_runtime` (NOT in quarantine!)
    //    - restore succeeds WITHOUT materializing `.gitmodules` or `sub/.gitmodules` in worktree
    //    - `CONFIRM_ACTIVATE_REQUIRED` does NOT claim it will activate `.gitmodules`
    //    - `--activate-quarantined --confirm-activate` SUCCEEDS in activating legitimate
    //      `core.pager` and `.gitattributes` controls while `.gitmodules` is STILL never written!
    let repo_v1_snap = tmp.path().join("snap-repo-v1");
    let snap_v1 = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "--json",
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--profile",
            "repository-v1",
            "--output",
            repo_v1_snap.to_str().expect("utf8"),
        ],
    );
    assert!(
        snap_v1.status.success(),
        "repository-v1 snapshot with .gitmodules failed: {}",
        String::from_utf8_lossy(&snap_v1.stderr)
    );
    fixture.seed_exported_snapshot(
        "subj-01",
        "repo-gitmod-v1",
        "repo-gitmod-v1",
        1,
        1,
        &repo_v1_snap,
    );

    let target_v1 = private_parent.join("restored-gitmod-v1");
    let restore_v1 = run_managed_restore_cli(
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
            "repo-gitmod-v1",
            "--incarnation",
            "1",
            "--target",
            target_v1.to_str().expect("utf8"),
        ],
    );
    assert!(
        restore_v1.status.success(),
        "repository-v1 restore with excluded .gitmodules failed: {}",
        String::from_utf8_lossy(&restore_v1.stderr)
    );
    let restored_v1_env: serde_json::Value =
        serde_json::from_slice(&restore_v1.stdout).expect("json");
    let restored_v1: ManagedRestoreOutput =
        serde_json::from_value(restored_v1_env["data"].clone()).expect("data");
    assert_eq!(
        restored_v1.quarantined_controls_count, 2,
        "only core.pager + .gitattributes should be quarantined (never .gitmodules), got {}",
        restored_v1.quarantined_controls_count
    );
    assert!(
        !target_v1.join(".gitmodules").exists(),
        "restored repository-v1 worktree must NOT materialize .gitmodules"
    );
    assert!(
        !target_v1.join("sub/.gitmodules").exists(),
        "restored repository-v1 worktree must NOT materialize sub/.gitmodules"
    );
    assert_eq!(
        fs::read_to_string(target_v1.join("sub/keep.txt")).expect("keep.txt"),
        "kept\n"
    );
    let q_raw =
        fs::read_to_string(target_v1.join(RESTORED_QUARANTINE_REL_PATH)).expect("quarantine json");
    let q_val: serde_json::Value = serde_json::from_str(&q_raw).expect("parse quarantine json");
    let q_entries = q_val["entries"].as_array().expect("entries array");
    assert!(
        !q_entries.iter().any(|e| e["kind"] == "gitmodules"),
        ".gitmodules must NOT be written into quarantine manifest: {q_val}"
    );
    assert!(
        q_entries
            .iter()
            .any(|e| e["kind"] == "config" && e["target"] == "core.pager"),
        "expected core.pager in quarantine manifest: {q_val}"
    );
    assert!(
        q_entries
            .iter()
            .any(|e| e["kind"] == "attributes" && e["target"] == ".gitattributes"),
        "expected .gitattributes in quarantine manifest: {q_val}"
    );

    // Without `--confirm-activate`, CONFIRM_ACTIVATE_REQUIRED must NOT mention `.gitmodules`.
    let dry_act = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            target_v1.to_str().expect("utf8"),
        ],
    );
    assert!(!dry_act.status.success());
    let dry_err = String::from_utf8_lossy(&dry_act.stderr);
    assert!(
        dry_err.contains("CONFIRM_ACTIVATE_REQUIRED") && !dry_err.contains(".gitmodules"),
        "CONFIRM_ACTIVATE_REQUIRED must not claim to activate .gitmodules: {dry_err}"
    );

    // `--activate-quarantined --confirm-activate` SUCCEEDS for legitimate controls on repos with submodules!
    let act_out = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            target_v1.to_str().expect("utf8"),
            "--confirm-activate",
        ],
    );
    assert!(
        act_out.status.success(),
        "--activate-quarantined must succeed for legitimate controls on repos with submodules: {}",
        String::from_utf8_lossy(&act_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(target_v1.join(".gitattributes")).expect("activated .gitattributes"),
        legit_attrs
    );
    assert!(
        !target_v1.join(".gitmodules").exists(),
        "activation must NEVER materialize .gitmodules"
    );
    assert!(
        !target_v1.join("sub/.gitmodules").exists(),
        "activation must NEVER materialize sub/.gitmodules"
    );

    // A forged quarantine manifest containing `kind: "gitmodules"` is STILL strictly refused!
    let forged_q = QuarantinedControlsManifest {
        version: 1,
        active_surface_disabled: true,
        entries: vec![QuarantinedControlEntry {
            kind: "gitmodules".to_string(),
            target: ".gitmodules".to_string(),
            mode: "0644".to_string(),
            original_b64: URL_SAFE_NO_PAD.encode(root_gitmodules.as_bytes()),
            sha256: sha256_hex(root_gitmodules.as_bytes()),
        }],
    };
    fs::write(
        target_v1.join(RESTORED_QUARANTINE_REL_PATH),
        serde_json::to_vec(&forged_q).expect("encode forged q"),
    )
    .expect("write forged q");
    let forged_act = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            target_v1.to_str().expect("utf8"),
            "--confirm-activate",
        ],
    );
    assert!(
        !forged_act.status.success(),
        "forged kind=gitmodules quarantine manifest must still be refused"
    );
    assert!(!target_v1.join(".gitmodules").exists());

    // 2. `committed-files-v1` export -> restore round-trip:
    //    - export succeeds and excludes `.gitmodules`
    //    - restore succeeds WITHOUT materializing `.gitmodules`
    let cf_snap = tmp.path().join("snap-committed-v1");
    let snap_cf = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "--json",
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--profile",
            "committed-files-v1",
            "--output",
            cf_snap.to_str().expect("utf8"),
        ],
    );
    assert!(
        snap_cf.status.success(),
        "committed-files-v1 snapshot with .gitmodules failed: {}",
        String::from_utf8_lossy(&snap_cf.stderr)
    );
    fixture.seed_exported_snapshot(
        "subj-01",
        "repo-gitmod-cf",
        "repo-gitmod-cf",
        1,
        1,
        &cf_snap,
    );

    let target_cf = private_parent.join("restored-gitmod-cf");
    let restore_cf = run_managed_restore_cli(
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
            "repo-gitmod-cf",
            "--incarnation",
            "1",
            "--target",
            target_cf.to_str().expect("utf8"),
        ],
    );
    assert!(
        restore_cf.status.success(),
        "committed-files-v1 restore with excluded .gitmodules failed: {}",
        String::from_utf8_lossy(&restore_cf.stderr)
    );
    assert!(!target_cf.join(".gitmodules").exists());
    assert!(!target_cf.join("sub/.gitmodules").exists());
    assert_eq!(
        fs::read_to_string(target_cf.join("sub/keep.txt")).expect("keep.txt"),
        "kept\n"
    );

    // 3. Forged raw archive containing unquarantined `.gitmodules` file or symlink target is STILL refused!
    let snap_parent = tmp.path().join("forged-snaps");
    fs::create_dir_all(&snap_parent).expect("mkdir forged");
    let ctx = (
        home.as_path(),
        private_parent.as_path(),
        snap_parent.as_path(),
    );
    run_synthetic_restore_expect_integrity_fail(
        &fixture,
        ctx,
        "forged-raw-gitmodules",
        "committed-files-v1",
        vec![],
        vec![(
            path_comps(&[".gitmodules"]),
            root_gitmodules.as_bytes().to_vec(),
        )],
    );
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db json");
    let sym_cat = serde_json::to_vec(&minimal_catalog(
        "repository-v1",
        vec![sym_entry(&["evil-link"], ".gitmodules")],
    ))
    .expect("sym cat");
    run_synthetic_restore_expect_integrity_fail(
        &fixture,
        ctx,
        "forged-symlink-gitmodules",
        "repository-v1",
        vec![],
        vec![
            (path_comps(&["catalog.v1"]), sym_cat),
            (
                path_comps(&["common", "db", "libra.logical.v1.json"]),
                db_bytes,
            ),
        ],
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn p1_2_codex_lease_release_survives_mid_release_cancel_and_retries_transient_503() {
    let token = "tok-codex-p1-2-release";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private");
    let src_repo = tmp.path().join("src-release");
    let snap_dir = tmp.path().join("snap-release");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);

    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    // (a) Cancellation mid-`release_active()` MUST keep `pending_release_req` armed so `Drop`
    //     sends a fallback `op: "release"` and the server observes the lease released!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-cancel-rel",
            "repo-cancel-rel",
            1,
            1,
            &snap_dir,
        );
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .drop_first_release_after_delay_ms = Some(5000);
        seed_managed_restore_session(&home, &fixture.origin, token, "u-codex-p1-2a").await;
        let client = connect_restore_client_with_timeouts(
            &home,
            &fixture.origin,
            &fixture.ca_cert_path,
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(10),
        )
        .await;
        let target = private_parent.join("cancel-mid-release");
        let flags = make_managed_restore_flags(&fixture.origin, target.clone());

        let task = tokio::spawn(async move {
            let _ = run_managed_restore_with_client(&client, &flags, "repo-cancel-rel").await;
        });

        // Wait until the first `op: "release"` enters the server and blocks mid-await.
        let mut saw_first_release = false;
        for _ in 0..3000 {
            if task.is_finished() {
                break;
            }
            {
                let st = fixture.state.lock().expect("lock");
                if st
                    .restore_ops_log
                    .iter()
                    .any(|(op, _)| op == "release_delayed_drop")
                {
                    saw_first_release = !task.is_finished();
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            saw_first_release && !task.is_finished(),
            "restore task did not pause in release_active() before cancellation (task_finished={}, ops={:?})",
            task.is_finished(),
            fixture.state.lock().expect("lock").restore_ops_log
        );

        // Cancel the task right in the middle of `release_active().await`!
        task.abort();
        assert!(
            matches!(task.await, Err(err) if err.is_cancelled()),
            "restore task must still be running and get cancelled mid-release_active"
        );

        // `ActiveRestoreLease::drop` MUST still see `Some(pending)` and fire a second release!
        let mut released = false;
        for _ in 0..3000 {
            {
                let st = fixture.state.lock().expect("lock");
                let rel_count = st
                    .restore_ops_log
                    .iter()
                    .filter(|(op, _)| op == "release")
                    .count();
                if rel_count >= 2 && !st.leases.is_empty() && st.leases.values().all(|l| l.released)
                {
                    released = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let st = fixture.state.lock().expect("lock");
        assert!(
            released,
            "cancellation mid-release_active must trigger Drop fallback release; ops={:?} leases={:?}",
            st.restore_ops_log, st.leases
        );
    }

    // (b) Transient HTTP 503 on the first `op: "release"` attempt retries boundedly and succeeds!
    {
        let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
        fixture.seed_exported_snapshot(
            "subj-01",
            "repo-retry-rel",
            "repo-retry-rel",
            1,
            1,
            &snap_dir,
        );
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .fail_release_503_attempts = 2;
        seed_managed_restore_session(&home, &fixture.origin, token, "u-codex-p1-2b").await;
        let target = private_parent.join("retry-release-503");
        let out = run_managed_restore_cli(
            &home,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "restore",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-01",
                "--repo-id",
                "repo-retry-rel",
                "--incarnation",
                "1",
                "--target",
                target.to_str().expect("utf8"),
            ],
        );
        assert!(
            out.status.success(),
            "restore with transient 503 release retry failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let st = fixture.state.lock().expect("lock");
        let release_attempts = st
            .restore_ops_log
            .iter()
            .filter(|(op, _)| op == "release")
            .count();
        assert_eq!(
            release_attempts, 3,
            "expected 2 failed 503 attempts + 1 successful 3rd attempt, got ops={:?}",
            st.restore_ops_log
        );
        assert!(
            !st.leases.is_empty() && st.leases.values().all(|l| l.released),
            "lease must be released after bounded 503 retries: {:?}",
            st.leases
        );
    }
}

#[tokio::test]
async fn r2_pack_delta_depth_65_base_first_and_malformed_commit_rejected() {
    let token = "tok-r2-pack-commit";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private");
    let snap_parent = tmp.path().join("snaps");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    fs::create_dir_all(&snap_parent).expect("mkdir snaps");
    seed_managed_restore_session(&home, &fixture.origin, token, "u-r2-pc").await;

    let ctx = (
        home.as_path(),
        private_parent.as_path(),
        snap_parent.as_path(),
    );
    let db_bytes = serde_json::to_vec(&minimal_logical_db()).expect("db json");
    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");

    // 1. Base-first pack with delta chain depth 65 (base + 65 sequential OFS_DELTAs):
    //    Even when every intermediate delta payload is cached in `payload_cache`, full chain
    //    depth MUST reach 65 > 64 and fail closed with `IntegrityFailed`!
    {
        let mut specs: Vec<PackBuildSpec> = Vec::with_capacity(66);
        let mut prev_payload = b"base-0".to_vec();
        specs.push(PackBuildSpec::Base {
            ty_code: 3, // Blob
            payload: prev_payload.clone(),
        });
        for depth in 1..=65usize {
            let suffix = *b"x";
            let delta =
                make_delta_copy_then_insert(prev_payload.len() as u64, prev_payload.len(), &suffix);
            let mut next_payload = prev_payload.clone();
            next_payload.extend_from_slice(&suffix);
            specs.push(PackBuildSpec::OfsDelta {
                base_index: depth - 1,
                base_ty_code: 3,
                delta,
                result_payload: next_payload.clone(),
            });
            prev_payload = next_payload;
        }
        let built = build_pack_and_idx(&specs);
        let pack_stem = format!("pack-{}", built.pack_hash);
        let err = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            ctx,
            "pack-depth-65-base-first",
            "repository-v1",
            vec![],
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (
                    path_comps(&["common", "objects", "pack", &format!("{pack_stem}.pack")]),
                    built.pack_bytes,
                ),
                (
                    path_comps(&["common", "objects", "pack", &format!("{pack_stem}.idx")]),
                    built.idx_v2_bytes,
                ),
            ],
        );
        assert!(
            err.contains("maximum depth"),
            "expected pack delta depth rejection, got: {err}"
        );
    }

    // 2. Malformed commit payloads that pass basic header line prefix checks but fail
    //    downstream `Commit::from_bytes` (missing committer terminating newline; invalid
    //    author signature) MUST be rejected with `IntegrityFailed`!
    {
        let (blob_oid, blob_zlib) = make_loose_object("blob", b"ok\n");
        let mut tree_payload = Vec::new();
        tree_payload.extend_from_slice(b"100644 ok.txt\0");
        tree_payload.extend_from_slice(blob_oid.as_ref());
        let (tree_oid, tree_zlib) = make_loose_object("tree", &tree_payload);

        // (a) Missing trailing newline after `committer ...`
        let missing_nl_commit = format!(
            "tree {tree_oid}\nauthor Alice <a@example.test> 1700000000 +0000\ncommitter Alice <a@example.test> 1700000000 +0000"
        );
        let (bad_nl_oid, bad_nl_zlib) = make_loose_object("commit", missing_nl_commit.as_bytes());
        let err_nl = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            ctx,
            "commit-missing-committer-newline",
            "repository-v1",
            vec![],
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes.clone()),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes.clone(),
                ),
                (loose_object_archive_path(&blob_oid), blob_zlib.clone()),
                (loose_object_archive_path(&tree_oid), tree_zlib.clone()),
                (loose_object_archive_path(&bad_nl_oid), bad_nl_zlib),
            ],
        );
        assert!(
            err_nl.contains("Commit::from_bytes"),
            "expected Commit::from_bytes failure for missing committer newline, got: {err_nl}"
        );

        // (b) Invalid author signature (missing <email> / timestamp / tz)
        let bad_sig_commit = format!(
            "tree {tree_oid}\nauthor broken-signature\ncommitter Alice <a@example.test> 1700000000 +0000\n\nmsg\n"
        );
        let (bad_sig_oid, bad_sig_zlib) = make_loose_object("commit", bad_sig_commit.as_bytes());
        let err_sig = run_synthetic_restore_expect_integrity_fail(
            &fixture,
            ctx,
            "commit-invalid-author-signature",
            "repository-v1",
            vec![],
            vec![
                (path_comps(&["catalog.v1"]), cat_bytes),
                (
                    path_comps(&["common", "db", "libra.logical.v1.json"]),
                    db_bytes,
                ),
                (loose_object_archive_path(&blob_oid), blob_zlib),
                (loose_object_archive_path(&tree_oid), tree_zlib),
                (loose_object_archive_path(&bad_sig_oid), bad_sig_zlib),
            ],
        );
        assert!(
            err_sig.contains("Commit::from_bytes"),
            "expected Commit::from_bytes failure for invalid author signature, got: {err_sig}"
        );
    }
}

#[tokio::test]
async fn r2_activate_quarantined_is_atomic_when_hooks_is_regular_file_and_rejects_url_query_secret()
{
    let token = "tok-r2-atomic-act";
    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private");
    let snap_parent = tmp.path().join("snaps");
    let repo = tmp.path().join("restored-repo-atomic-act");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    fs::create_dir_all(&snap_parent).expect("mkdir snaps");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_rich_repo(&repo, &home);
    seed_managed_restore_session(&home, &fixture.origin, token, "u-r2-act").await;

    // 1. Place a valid quarantined config entry (`core.pager`) AND a valid quarantined hook entry
    //    (`.libra/hooks/pre-commit`), then replace `.libra/hooks` with a regular file!
    //    `--activate-quarantined --confirm-activate` MUST fail closed AND commit ZERO config rows!
    let hooks_path = repo.join(".libra/hooks");
    if hooks_path.is_dir() {
        fs::remove_dir_all(&hooks_path).expect("remove hooks dir");
    }
    fs::write(&hooks_path, b"not-a-directory").expect("plant regular file at .libra/hooks");

    let q_dir = repo.join(".libra/managed-quarantine");
    fs::create_dir_all(&q_dir).expect("mkdir quarantine dir");
    let pager_val = b"less -ATOMIC-TEST";
    let hook_bytes = b"#!/bin/sh\nexit 0\n";
    let manifest = QuarantinedControlsManifest {
        version: 1,
        active_surface_disabled: true,
        entries: vec![
            QuarantinedControlEntry {
                kind: "config".to_string(),
                target: "core.pager".to_string(),
                mode: "0644".to_string(),
                original_b64: URL_SAFE_NO_PAD.encode(pager_val),
                sha256: sha256_hex(pager_val),
            },
            QuarantinedControlEntry {
                kind: "hook".to_string(),
                target: ".libra/hooks/pre-commit".to_string(),
                mode: "0755".to_string(),
                original_b64: URL_SAFE_NO_PAD.encode(hook_bytes),
                sha256: sha256_hex(hook_bytes),
            },
        ],
    };
    fs::write(
        repo.join(RESTORED_QUARANTINE_REL_PATH),
        serde_json::to_vec(&manifest).expect("encode manifest"),
    )
    .expect("write quarantine manifest");

    let act_out = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            repo.to_str().expect("utf8"),
            "--confirm-activate",
        ],
    );
    assert!(
        !act_out.status.success(),
        "activation must fail when .libra/hooks is a regular file"
    );
    // Verify ZERO `core.pager` rows were written into `libra.db`!
    let cfg_check = run_managed_restore_cli(&repo, &home, None, &["config", "--get", "core.pager"]);
    assert!(
        !cfg_check.status.success()
            || !String::from_utf8_lossy(&cfg_check.stdout).contains("ATOMIC-TEST"),
        "failed activation MUST NOT leave partial core.pager config row in libra.db: stdout={} stderr={}",
        String::from_utf8_lossy(&cfg_check.stdout),
        String::from_utf8_lossy(&cfg_check.stderr)
    );

    // 2. Restore MUST reject logical `config_kv` containing URL credential query parameters
    //    (`https://host/repo?token=SECRET`) with `IntegrityFailed`.
    let mut bad_db = minimal_logical_db();
    let mut secret_row = BTreeMap::new();
    secret_row.insert(
        "key".to_string(),
        LogicalSqlValue::Text("remote.origin.url".to_string()),
    );
    secret_row.insert(
        "value".to_string(),
        LogicalSqlValue::Text("https://host.example/repo?token=SECRET".to_string()),
    );
    secret_row.insert("encrypted".to_string(), LogicalSqlValue::Int(0));
    bad_db
        .tables
        .entry("config_kv".to_string())
        .or_default()
        .push(secret_row);

    let ctx = (
        home.as_path(),
        private_parent.as_path(),
        snap_parent.as_path(),
    );
    let cat_bytes = serde_json::to_vec(&minimal_catalog("repository-v1", Vec::new())).expect("cat");
    let bad_db_bytes = serde_json::to_vec(&bad_db).expect("encode bad db");
    let err = run_synthetic_restore_expect_integrity_fail(
        &fixture,
        ctx,
        "config-url-query-token",
        "repository-v1",
        vec![],
        vec![
            (path_comps(&["catalog.v1"]), cat_bytes),
            (
                path_comps(&["common", "db", "libra.logical.v1.json"]),
                bad_db_bytes,
            ),
        ],
    );
    assert!(
        err.contains("sensitive key or credential value"),
        "expected URL query credential rejection on restore, got: {err}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r2_multi_lease_retains_failed_old_lease_across_reacquire_and_releases_both() {
    let token = "tok-r2-multi-lease";
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let private_parent = tmp.path().join("private");
    let src_repo = tmp.path().join("src-multi-lease");
    let snap_dir = tmp.path().join("snap-multi-lease");
    fs::create_dir_all(&home).expect("mkdir home");
    make_private_dir(&private_parent);
    fs::create_dir_all(&src_repo).expect("mkdir src_repo");
    init_rich_repo(&src_repo, &home);

    let snap = run_managed_restore_cli(
        &src_repo,
        &home,
        None,
        &[
            "cloud",
            "snapshot",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--output",
            snap_dir.to_str().expect("utf8"),
        ],
    );
    assert!(snap.status.success());

    let fixture = LoopbackHttpsFixture::start(multi_subject_state(token));
    fixture.seed_exported_snapshot(
        "subj-01",
        "repo-multi-lease",
        "repo-multi-lease",
        1,
        1,
        &snap_dir,
    );
    {
        let mut st = fixture.state.lock().expect("lock");
        // Force proactive renew right before first read (`30s < 120s` lead window),
        // fail renew with `LEASE_LIMIT` -> triggers `reacquire_verified()`, and fail all 3
        // release attempts during `reacquire_verified`'s initial `release_active()` with 503!
        // `lease-1` MUST stay retained in `pending_releases` alongside `lease-2` so final
        // `release_active()` releases BOTH leases cleanly with ZERO leaks!
        st.faults.initial_lease_ttl_secs = Some(30);
        st.faults.fail_renew_with_lease_limit = true;
        st.faults.fail_release_503_attempts = 3;
    }
    seed_managed_restore_session(&home, &fixture.origin, token, "u-r2-multi").await;

    let target = private_parent.join("restored-multi-lease");
    let out = run_managed_restore_cli(
        &home,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "restore",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-01",
            "--repo-id",
            "repo-multi-lease",
            "--incarnation",
            "1",
            "--target",
            target.to_str().expect("utf8"),
        ],
    );
    assert!(
        out.status.success(),
        "multi-lease restore failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st = fixture.state.lock().expect("lock");
    assert_eq!(
        st.leases.len(),
        2,
        "expected initial lease + re-acquired lease, got: {:?}",
        st.leases
    );
    assert!(
        st.leases.values().all(|l| l.released),
        "BOTH old (previously failed 503) and re-acquired leases MUST be released: {:?}",
        st.leases
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r3_activate_quarantined_durable_journal_recovery_rollback_and_snapshot_block() {
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo-r3-journal");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_rich_repo(&repo, &home);

    // 1. Simulate an interrupted activation: pre-existing `.libra/.activate-quarantined-journal/`
    //    with `journal.v1.json`, an on-disk backup for `.gitattributes`, a partially replaced
    //    `.gitattributes`, a newly created file `orphan-dir/nested/.gitattributes`, and recorded
    //    `created_dirs`.
    let journal_dir = repo.join(".libra/.activate-quarantined-journal");
    let backups_dir = journal_dir.join("backups");
    fs::create_dir_all(&backups_dir).expect("mkdir journal backups");
    let orig_attrs = b"# original inert attributes\n*.txt text\n";
    fs::write(backups_dir.join("backup-0.bin"), orig_attrs).expect("write backup");
    fs::write(repo.join(".gitattributes"), b"*.bin filter=interrupted\n")
        .expect("write replaced target");
    fs::create_dir_all(repo.join("orphan-dir/nested")).expect("mkdir orphan-dir/nested");
    fs::write(
        repo.join("orphan-dir/nested/.gitattributes"),
        b"*.bin filter=new\n",
    )
    .expect("write partial new file");
    let simulated_journal = serde_json::json!({
        "version": 1,
        "entries": [
            {
                "target": ".gitattributes",
                "existed": true,
                "backup_name": "backup-0.bin"
            },
            {
                "target": "orphan-dir/nested/.gitattributes",
                "existed": false
            }
        ],
        "created_dirs": ["orphan-dir", "orphan-dir/nested"]
    });
    fs::write(
        journal_dir.join("journal.v1.json"),
        serde_json::to_vec_pretty(&simulated_journal).expect("encode journal"),
    )
    .expect("write journal.v1.json");

    // 1a. Snapshot export MUST fail closed (SourceUnsupported) while the unrecovered journal exists!
    let snap_out = run_managed_restore_cli(
        &repo,
        &home,
        None,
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
        !snap_out.status.success(),
        "snapshot export must fail closed while .activate-quarantined-journal exists"
    );
    let snap_err = String::from_utf8_lossy(&snap_out.stderr);
    assert!(
        snap_err.contains("SOURCE_UNSUPPORTED")
            && snap_err.contains(".activate-quarantined-journal"),
        "expected SOURCE_UNSUPPORTED naming journal, got: {snap_err}"
    );

    // 1b. Plant a valid quarantine manifest (activating a hook only), then run
    //     `run_activate_quarantined`: startup recovery MUST restore original `.gitattributes` from
    //     `backups/backup-0.bin`, remove `orphan-dir/nested/.gitattributes` AND `orphan-dir/nested`
    //     AND `orphan-dir`, clean up the old journal, and proceed cleanly!
    let q_dir = repo.join(".libra/managed-quarantine");
    fs::create_dir_all(&q_dir).expect("mkdir quarantine dir");
    let hook_bytes = b"#!/bin/sh\necho recovered\n";
    let manifest = QuarantinedControlsManifest {
        version: 1,
        active_surface_disabled: true,
        entries: vec![QuarantinedControlEntry {
            kind: "hook".to_string(),
            target: ".libra/hooks/post-checkout".to_string(),
            mode: "0755".to_string(),
            original_b64: URL_SAFE_NO_PAD.encode(hook_bytes),
            sha256: sha256_hex(hook_bytes),
        }],
    };
    fs::write(
        repo.join(RESTORED_QUARANTINE_REL_PATH),
        serde_json::to_vec(&manifest).expect("encode manifest"),
    )
    .expect("write quarantine manifest");

    let act_out = run_managed_restore_cli(
        &home,
        &home,
        None,
        &[
            "cloud",
            "restore",
            "--managed",
            "--activate-quarantined",
            repo.to_str().expect("utf8"),
            "--confirm-activate",
        ],
    );
    assert!(
        act_out.status.success(),
        "run_activate_quarantined should recover journal and activate cleanly: {}",
        String::from_utf8_lossy(&act_out.stderr)
    );
    assert_eq!(
        fs::read(repo.join(".gitattributes")).expect("read recovered .gitattributes"),
        orig_attrs,
        "startup recovery must restore original .gitattributes from on-disk backup"
    );
    assert!(
        !repo.join("orphan-dir").exists(),
        "startup recovery must remove created files and empty directories"
    );
    assert!(
        !journal_dir.exists(),
        "completed activation must clean up .activate-quarantined-journal"
    );
    assert_eq!(
        fs::read(repo.join(".libra/hooks/post-checkout")).expect("read activated hook"),
        hook_bytes
    );

    // 2. Mid-activation failure after creating nested directories + overwriting an existing file
    //    MUST roll back DB + overwritten files + remove ALL created empty directories + remove
    //    the journal cleanly!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let ro_parent = repo.join("ro-parent");
        fs::create_dir_all(&ro_parent).expect("mkdir ro-parent");
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555))
            .expect("chmod 0555 ro-parent");

        let pager_val = b"less -R3-ROLLBACK";
        let new_root_attrs = b"*.bin filter=new-root\n";
        let nested_attrs = b"*.bin filter=nested\n";
        let fail_attrs = b"*.bin filter=cannot-write\n";
        let rollback_manifest = QuarantinedControlsManifest {
            version: 1,
            active_surface_disabled: true,
            entries: vec![
                QuarantinedControlEntry {
                    kind: "config".to_string(),
                    target: "core.pager".to_string(),
                    mode: "0644".to_string(),
                    original_b64: URL_SAFE_NO_PAD.encode(pager_val),
                    sha256: sha256_hex(pager_val),
                },
                QuarantinedControlEntry {
                    kind: "attributes".to_string(),
                    target: ".gitattributes".to_string(),
                    mode: "0644".to_string(),
                    original_b64: URL_SAFE_NO_PAD.encode(new_root_attrs),
                    sha256: sha256_hex(new_root_attrs),
                },
                QuarantinedControlEntry {
                    kind: "attributes".to_string(),
                    target: "fresh-dir/deep/.gitattributes".to_string(),
                    mode: "0644".to_string(),
                    original_b64: URL_SAFE_NO_PAD.encode(nested_attrs),
                    sha256: sha256_hex(nested_attrs),
                },
                QuarantinedControlEntry {
                    kind: "attributes".to_string(),
                    target: "ro-parent/sub/.gitattributes".to_string(),
                    mode: "0644".to_string(),
                    original_b64: URL_SAFE_NO_PAD.encode(fail_attrs),
                    sha256: sha256_hex(fail_attrs),
                },
            ],
        };
        fs::write(
            repo.join(RESTORED_QUARANTINE_REL_PATH),
            serde_json::to_vec(&rollback_manifest).expect("encode rollback manifest"),
        )
        .expect("write rollback manifest");

        let fail_out = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        // Restore write permissions before assertions so TempDir cleanup always succeeds.
        let _ = fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o755));

        assert!(
            !fail_out.status.success(),
            "activation must fail when second file parent is read-only"
        );
        assert_eq!(
            fs::read(repo.join(".gitattributes")).expect("read rolled-back .gitattributes"),
            orig_attrs,
            "rollback must restore overwritten .gitattributes via rename"
        );
        assert!(
            !repo.join("fresh-dir").exists(),
            "rollback must leave ZERO empty created directories"
        );
        assert!(
            !journal_dir.exists(),
            "clean rollback must remove .activate-quarantined-journal"
        );
        let cfg_check =
            run_managed_restore_cli(&repo, &home, None, &["config", "--get", "core.pager"]);
        assert!(
            !cfg_check.status.success()
                || !String::from_utf8_lossy(&cfg_check.stdout).contains("R3-ROLLBACK"),
            "rollback must not commit core.pager row"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r4_c2c_activate_quarantined_2pc_recovery_commit_vs_abort_and_planned_temp_cleanup() {
    use sea_orm::{ConnectionTrait, Statement};

    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo-r4-2pc");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_rich_repo(&repo, &home);

    let q_dir = repo.join(".libra/managed-quarantine");
    fs::create_dir_all(&q_dir).expect("mkdir quarantine dir");
    let hook_bytes = b"#!/bin/sh\necho r4-2pc\n";
    let manifest = QuarantinedControlsManifest {
        version: 1,
        active_surface_disabled: true,
        entries: vec![QuarantinedControlEntry {
            kind: "hook".to_string(),
            target: ".libra/hooks/post-checkout".to_string(),
            mode: "0755".to_string(),
            original_b64: URL_SAFE_NO_PAD.encode(hook_bytes),
            sha256: sha256_hex(hook_bytes),
        }],
    };
    fs::write(
        repo.join(RESTORED_QUARANTINE_REL_PATH),
        serde_json::to_vec(&manifest).expect("encode manifest"),
    )
    .expect("write quarantine manifest");

    let journal_dir = repo.join(".libra/.activate-quarantined-journal");
    let backups_dir = journal_dir.join("backups");
    let db_url = format!("sqlite://{}", repo.join(".libra/libra.db").display());

    // 1. Crash AFTER SQLite commit: journal present with `activation_id` AND matching sentinel row
    //    present in `.libra/libra.db`. Startup recovery MUST complete bottom-up cleanup WITHOUT
    //    rolling back the activated `.gitattributes`, AND delete the sentinel row from `libra.db`!
    {
        let committed_id = "11111111-2222-4333-8444-555555555555";
        let old_attrs = b"# pre-activation attributes\n*.txt text\n";
        let activated_attrs = b"*.bin filter=committed-v4\n";
        fs::create_dir_all(&backups_dir).expect("mkdir backups");
        fs::write(backups_dir.join("backup-0.bin"), old_attrs).expect("write backup");
        fs::write(repo.join(".gitattributes"), activated_attrs).expect("write activated target");
        let committed_journal = serde_json::json!({
            "version": 1,
            "activation_id": committed_id,
            "entries": [
                {
                    "target": ".gitattributes",
                    "existed": true,
                    "backup_name": "backup-0.bin"
                }
            ],
            "planned_temp_files": [],
            "created_dirs": []
        });
        fs::write(
            journal_dir.join("journal.v1.json"),
            serde_json::to_vec_pretty(&committed_journal).expect("encode journal"),
        )
        .expect("write journal");

        // Plant the 2PC commit-decision sentinel row in `libra.db` as if `tx.commit()` succeeded
        // right before crashing prior to journal removal.
        let conn = Database::connect(&db_url).await.expect("open libra.db");
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO \"config_kv\" (\"key\", \"value\", \"encrypted\") VALUES (?1, ?2, 0)",
            [
                "__libra_internal_quarantine_activation_commit__".into(),
                committed_id.into(),
            ],
        ))
        .await
        .expect("insert 2pc commit sentinel");
        conn.close().await.expect("close libra.db");

        let out = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(
            out.status.success(),
            "post-commit recovery activation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(repo.join(".gitattributes")).expect("read .gitattributes"),
            activated_attrs,
            "post-commit startup recovery MUST NOT roll back the committed activated file"
        );
        assert!(
            !journal_dir.exists(),
            "post-commit startup recovery must remove .activate-quarantined-journal"
        );
        // Verify ZERO leftover sentinel rows remain in `libra.db`.
        let conn = Database::connect(&db_url).await.expect("reopen libra.db");
        let backend = conn.get_database_backend();
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT 1 FROM \"config_kv\" WHERE \"key\" = ?1 LIMIT 1",
                ["__libra_internal_quarantine_activation_commit__".into()],
            ))
            .await
            .expect("query sentinel");
        conn.close().await.expect("close libra.db");
        assert!(
            row.is_none(),
            "post-commit recovery + completion must leave ZERO commit sentinel rows in libra.db"
        );
    }

    // 2. Crash BEFORE SQLite commit: journal present with `activation_id` NOT in `libra.db`,
    //    backup in `backups/backup-0.bin`, AND a leftover `planned_temp_files` sibling temp file
    //    on disk! Startup recovery MUST restore the original file via rename, remove the planned
    //    temp file, and clean up the journal cleanly!
    {
        let aborted_id = "66666666-7777-4888-8999-aaaaaaaaaaaa";
        let orig_attrs = b"# original pre-abort attributes\n*.rs text\n";
        let interrupted_attrs = b"*.bin filter=uncommitted-abort\n";
        let orphan_tmp = ".libra-activate-tmp-planned-crash";

        fs::create_dir_all(&backups_dir).expect("mkdir backups");
        fs::write(backups_dir.join("backup-0.bin"), orig_attrs).expect("write backup");
        fs::write(repo.join(".gitattributes"), interrupted_attrs).expect("write interrupted file");
        fs::write(repo.join(orphan_tmp), b"half-written-temp").expect("write orphan temp");

        let aborted_journal = serde_json::json!({
            "version": 1,
            "activation_id": aborted_id,
            "entries": [
                {
                    "target": ".gitattributes",
                    "existed": true,
                    "backup_name": "backup-0.bin"
                }
            ],
            "planned_temp_files": [orphan_tmp],
            "created_dirs": []
        });
        fs::write(
            journal_dir.join("journal.v1.json"),
            serde_json::to_vec_pretty(&aborted_journal).expect("encode journal"),
        )
        .expect("write journal");

        let out = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(
            out.status.success(),
            "pre-commit abort recovery failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(repo.join(".gitattributes")).expect("read rolled-back .gitattributes"),
            orig_attrs,
            "pre-commit abort recovery must restore original .gitattributes via rename"
        );
        assert!(
            !repo.join(orphan_tmp).exists(),
            "pre-commit abort recovery must remove leftover planned temp file"
        );
        assert!(
            !journal_dir.exists(),
            "pre-commit abort recovery must remove .activate-quarantined-journal"
        );
    }

    // 3. Manifest-less journal dir with non-empty `backups/` MUST fail closed preserving state!
    {
        fs::create_dir_all(&backups_dir).expect("mkdir backups");
        fs::write(backups_dir.join("backup-0.bin"), b"precious").expect("write backup");
        let fail_out = run_managed_restore_cli(
            &home,
            &home,
            None,
            &[
                "cloud",
                "restore",
                "--managed",
                "--activate-quarantined",
                repo.to_str().expect("utf8"),
                "--confirm-activate",
            ],
        );
        assert!(
            !fail_out.status.success(),
            "manifest-less journal with non-empty backups/ must fail closed"
        );
        assert!(
            backups_dir.join("backup-0.bin").exists(),
            "failed recovery must preserve backups/backup-0.bin intact on disk"
        );
    }
}
