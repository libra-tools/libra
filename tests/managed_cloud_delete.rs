//! CS-12d integration tests: owner explicit deletion of managed repositories.
//!
//! Covers:
//! - Fresh owner profile running completely outside any `.libra` repository (zero self-managed D1/R2 access).
//! - Paginated `--list-subjects` and `--list-deletable` (showing both unpublished active repos with
//!   `current_generation: null` and published active repos with `fencing_epoch`), even when subject quota is full.
//! - Refusal without `--confirm-delete` (`CONFIRM_DELETE_REQUIRED` / `LBR-CLI-002`) before any network write.
//! - Conditional `POST /api/repository-storage/delete` with lost-202 recovery via identical `idempotency_key`.
//! - Refusals: `IDEMPOTENCY_CONFLICT` (reused key with different params), `STALE_EPOCH`,
//!   `INCARNATION_CHANGED`, and non-owner `ROLE_REQUIRED` (`LBR-AUTH-002`).
//! - Display / stable-code pins.

#[path = "helpers/managed_storage_https_server.rs"]
mod https_fixture;

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    process::{Command, Output},
};

use https_fixture::{LoopbackHttpsFixture, RepoFixture, ServerState, SubjectFixture};
use libra::command::cloud::{
    managed_delete::{
        ManagedDeletableListOutput, ManagedDeleteAcceptedOutput, ManagedDeleteSubjectsOutput,
    },
    managed_snapshot::ManagedCloudError,
    managed_sync::{MANAGED_CA_CERT_ENV, MANAGED_STORAGE_PROTOCOL_VERSION, MAX_DISCOVERY_PAGES},
};
use tempfile::tempdir;

fn managed_delete_bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra")
}

async fn seed_managed_delete_session(home: &Path, origin: &str, token: &str, user_id: &str) {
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

fn run_managed_delete_cli(
    cwd: &Path,
    home: &Path,
    ca_cert: Option<&Path>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(managed_delete_bin());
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

fn delete_fixture_state(owner_token: &str, writer_token: &str) -> ServerState {
    let mut st = ServerState::default();
    let mut members = BTreeMap::new();
    members.insert(owner_token.to_string(), "owner".to_string());
    members.insert(writer_token.to_string(), "writer".to_string());
    // Subject quota is 100% FULL (used_bytes == limit_bytes) to prove owner delete still succeeds!
    st.subjects.insert(
        "subj-full".to_string(),
        SubjectFixture {
            subject_id: "subj-full".to_string(),
            display_name: "Quota Full Org".to_string(),
            members,
            limit_bytes: 1024,
            used_bytes: 1024,
        },
    );
    // 1. Unpublished active repository (current_generation == None).
    st.repos.insert(
        "repo-unpub".to_string(),
        RepoFixture {
            subject_id: "subj-full".to_string(),
            repository_id: "repo-unpub".to_string(),
            display_name: "Unpublished Active".to_string(),
            incarnation: 1,
            fencing_epoch: 3,
            state: "active".to_string(),
            current_generation: None,
            generations: BTreeMap::new(),
            delete_receipt: None,
        },
    );
    // 2. Published active repository (current_generation == Some(2)).
    st.repos.insert(
        "repo-pub".to_string(),
        RepoFixture {
            subject_id: "subj-full".to_string(),
            repository_id: "repo-pub".to_string(),
            display_name: "Published Active".to_string(),
            incarnation: 2,
            fencing_epoch: 5,
            state: "active".to_string(),
            current_generation: Some(2),
            generations: BTreeMap::new(),
            delete_receipt: None,
        },
    );
    st.faults.page_size_cap = Some(1);
    st
}

#[tokio::test]
async fn managed_delete_outside_repo_discovers_unpublished_confirms_recovers_lost_202_and_checks_conflicts()
 {
    let owner_tok = "tok-cs12d-owner";
    let writer_tok = "tok-cs12d-writer";
    let mut initial = delete_fixture_state(owner_tok, writer_tok);
    initial.faults.drop_first_delete_after_accept = true;
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let owner_home = tmp.path().join("owner-home");
    let writer_home = tmp.path().join("writer-home");
    let outside_cwd = tmp.path().join("no-repo-here");
    fs::create_dir_all(&owner_home).expect("mkdir owner_home");
    fs::create_dir_all(&writer_home).expect("mkdir writer_home");
    fs::create_dir_all(&outside_cwd).expect("mkdir outside_cwd");

    seed_managed_delete_session(&owner_home, &fixture.origin, owner_tok, "u-owner").await;
    seed_managed_delete_session(&writer_home, &fixture.origin, writer_tok, "u-writer").await;

    // 1. Owner lists subjects outside any `.libra` repo.
    let sub_out = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-subjects",
        ],
    );
    assert!(
        sub_out.status.success(),
        "list-subjects failed: {}",
        String::from_utf8_lossy(&sub_out.stderr)
    );
    let sub_env: serde_json::Value = serde_json::from_slice(&sub_out.stdout).expect("json");
    let subs: ManagedDeleteSubjectsOutput =
        serde_json::from_value(sub_env["data"].clone()).expect("subs");
    assert_eq!(subs.items.len(), 1);
    assert_eq!(subs.items[0].role, "owner");

    // 2. Non-owner (writer) is refused on `--list-deletable` (ROLE_REQUIRED / LBR-AUTH-002).
    let writer_list = run_managed_delete_cli(
        &outside_cwd,
        &writer_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-deletable",
            "--subject",
            "subj-full",
        ],
    );
    assert!(!writer_list.status.success());
    let w_err = String::from_utf8_lossy(&writer_list.stderr);
    assert!(
        w_err.contains("ROLE_REQUIRED") && w_err.contains("LBR-AUTH-002"),
        "{w_err}"
    );

    // 3. Owner paginates ALL deletable active repos (including unpublished `repo-unpub`!).
    let del_list = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-deletable",
            "--subject",
            "subj-full",
        ],
    );
    assert!(
        del_list.status.success(),
        "list-deletable failed: {}",
        String::from_utf8_lossy(&del_list.stderr)
    );
    let del_env: serde_json::Value = serde_json::from_slice(&del_list.stdout).expect("json");
    let deletables: ManagedDeletableListOutput =
        serde_json::from_value(del_env["data"].clone()).expect("deletables");
    assert_eq!(deletables.items.len(), 2);
    let unpub = deletables
        .items
        .iter()
        .find(|r| r.repository_id == "repo-unpub")
        .expect("unpublished active repo must be discoverable");
    assert!(unpub.current_generation.is_none());
    assert_eq!(unpub.fencing_epoch, "3");

    // 4. Missing `--confirm-delete` refuses BEFORE making any POST /delete network call!
    let log_len_before = fixture.state.lock().expect("lock").request_log.len();
    let unconfirmed = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-unpub",
            "--incarnation",
            "1",
            "--expected-fencing-epoch",
            "3",
        ],
    );
    assert!(!unconfirmed.status.success());
    let u_err = String::from_utf8_lossy(&unconfirmed.stderr);
    assert!(
        u_err.contains("CONFIRM_DELETE_REQUIRED") && u_err.contains("LBR-CLI-002"),
        "{u_err}"
    );
    assert_eq!(
        fixture.state.lock().expect("lock").request_log.len(),
        log_len_before,
        "unconfirmed delete must make ZERO network requests"
    );

    // 5. Explicit `--confirm-delete` on unpublished repo with `drop_first_delete_after_accept = true`
    //    retries automatically with the same idempotency_key and succeeds with 202 receipt!
    let fixed_key = "del-cs12d-unpub-fixed-key";
    let del_ok = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-unpub",
            "--incarnation",
            "1",
            "--expected-fencing-epoch",
            "3",
            "--confirm-delete",
            "--idempotency-key",
            fixed_key,
        ],
    );
    assert!(
        del_ok.status.success(),
        "delete with lost-202 retry failed: stdout={} stderr={}",
        String::from_utf8_lossy(&del_ok.stdout),
        String::from_utf8_lossy(&del_ok.stderr)
    );
    let ok_env: serde_json::Value = serde_json::from_slice(&del_ok.stdout).expect("json");
    let receipt: ManagedDeleteAcceptedOutput =
        serde_json::from_value(ok_env["data"].clone()).expect("receipt");
    assert_eq!(receipt.state, "deleting");
    assert_eq!(receipt.fencing_epoch, "4");
    assert!(receipt.deleted_generation.is_none());
    assert!(receipt.reclamation_note.contains("drain"));

    // 6. Reusing the SAME idempotency_key with DIFFERENT parameters -> IDEMPOTENCY_CONFLICT!
    let conflict = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-pub",
            "--incarnation",
            "2",
            "--expected-fencing-epoch",
            "5",
            "--expected-generation",
            "2",
            "--confirm-delete",
            "--idempotency-key",
            fixed_key,
        ],
    );
    assert!(!conflict.status.success());
    let c_err = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        c_err.contains("IDEMPOTENCY_CONFLICT") && c_err.contains("LBR-CONFLICT-002"),
        "{c_err}"
    );

    // 7. Stale fencing epoch -> STALE_EPOCH!
    let stale_ep = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-pub",
            "--incarnation",
            "2",
            "--expected-fencing-epoch",
            "4",
            "--expected-generation",
            "2",
            "--confirm-delete",
        ],
    );
    assert!(!stale_ep.status.success());
    let se_err = String::from_utf8_lossy(&stale_ep.stderr);
    assert!(se_err.contains("STALE_EPOCH"), "{se_err}");

    // 8. Changed incarnation -> INCARNATION_CHANGED!
    let wrong_inc = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-pub",
            "--incarnation",
            "99",
            "--expected-fencing-epoch",
            "5",
            "--expected-generation",
            "2",
            "--confirm-delete",
        ],
    );
    assert!(!wrong_inc.status.success());
    let wi_err = String::from_utf8_lossy(&wrong_inc.stderr);
    assert!(wi_err.contains("INCARNATION_CHANGED"), "{wi_err}");

    // 9. Non-owner attempting explicit delete -> ROLE_REQUIRED (LBR-AUTH-002)!
    let writer_del = run_managed_delete_cli(
        &outside_cwd,
        &writer_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-pub",
            "--incarnation",
            "2",
            "--expected-fencing-epoch",
            "5",
            "--expected-generation",
            "2",
            "--confirm-delete",
        ],
    );
    assert!(!writer_del.status.success());
    let wd_err = String::from_utf8_lossy(&writer_del.stderr);
    assert!(
        wd_err.contains("ROLE_REQUIRED") && wd_err.contains("LBR-AUTH-002"),
        "{wd_err}"
    );

    // 10. Owner deletes published repo cleanly even with full quota!
    let pub_del = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-full",
            "--repo-id",
            "repo-pub",
            "--incarnation",
            "2",
            "--expected-fencing-epoch",
            "5",
            "--expected-generation",
            "2",
            "--confirm-delete",
        ],
    );
    assert!(
        pub_del.status.success(),
        "owner delete of published repo failed: {}",
        String::from_utf8_lossy(&pub_del.stderr)
    );
    let p_env: serde_json::Value = serde_json::from_slice(&pub_del.stdout).expect("json");
    let p_rec: ManagedDeleteAcceptedOutput =
        serde_json::from_value(p_env["data"].clone()).expect("pub receipt");
    assert_eq!(p_rec.state, "deleting");
    assert_eq!(p_rec.deleted_generation.as_deref(), Some("2"));
    assert_eq!(p_rec.fencing_epoch, "6");
}

#[test]
fn managed_delete_error_display_pins() {
    let blocked = ManagedCloudError::OperationBlocked {
        code: "CONFIRM_DELETE_REQUIRED".to_string(),
        detail: "pass --confirm-delete".to_string(),
    };
    assert_eq!(
        blocked.to_string(),
        "CONFIRM_DELETE_REQUIRED: pass --confirm-delete"
    );
    assert_eq!(
        blocked.into_cli_error("delete").stable_code().as_str(),
        "LBR-CLI-002"
    );
}

#[tokio::test]
async fn managed_delete_tolerates_null_frozen_digest_and_sends_version_header() {
    let owner_tok = "tok-sr11b1-del-unfrozen";
    let writer_tok = "tok-sr11b1-del-writer";
    let mut initial = delete_fixture_state(owner_tok, writer_tok);
    initial.faults.unfrozen_protocol = true;
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let owner_home = tmp.path().join("owner-home");
    let outside_cwd = tmp.path().join("outside");
    fs::create_dir_all(&owner_home).expect("mkdir owner_home");
    fs::create_dir_all(&outside_cwd).expect("mkdir outside");
    seed_managed_delete_session(&owner_home, &fixture.origin, owner_tok, "u-owner").await;

    let sub_out = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-subjects",
        ],
    );
    assert!(
        sub_out.status.success(),
        "delete --list-subjects must tolerate frozen_doc_sha256: null: {}",
        String::from_utf8_lossy(&sub_out.stderr)
    );

    let del_out = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-deletable",
            "--subject",
            "subj-full",
        ],
    );
    assert!(
        del_out.status.success(),
        "delete --list-deletable must tolerate frozen_doc_sha256: null: {}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    let env: serde_json::Value = serde_json::from_slice(&del_out.stdout).expect("json");
    let deletables: ManagedDeletableListOutput =
        serde_json::from_value(env["data"].clone()).expect("deletables");
    assert_eq!(deletables.items.len(), 2);

    let st = fixture.state.lock().expect("lock");
    assert!(!st.received_version_headers.is_empty());
    for (route, hdr) in &st.received_version_headers {
        assert_eq!(
            hdr.as_deref(),
            Some(MANAGED_STORAGE_PROTOCOL_VERSION),
            "missing/wrong Libra-Storage-Version on {route}"
        );
    }
}

#[tokio::test]
async fn managed_delete_discovery_rejects_cursor_cycles_and_1024_page_overflow() {
    let owner_tok = "tok-sr11b3-del-owner";
    let writer_tok = "tok-sr11b3-del-writer";
    let mut initial = delete_fixture_state(owner_tok, writer_tok);
    initial.faults.force_duplicate_cursor = Some("cur-del-cycle".to_string());
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let owner_home = tmp.path().join("owner-home");
    let outside_cwd = tmp.path().join("outside");
    fs::create_dir_all(&owner_home).expect("mkdir owner_home");
    fs::create_dir_all(&outside_cwd).expect("mkdir outside");
    seed_managed_delete_session(&owner_home, &fixture.origin, owner_tok, "u-owner").await;

    // 1. Duplicate cursor on `--list-deletable` fails closed on page 2 with PROTOCOL_UNSUPPORTED (LBR-NET-002).
    let del_cycle = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-deletable",
            "--subject",
            "subj-full",
        ],
    );
    assert!(!del_cycle.status.success());
    let dc_err = String::from_utf8_lossy(&del_cycle.stderr);
    assert!(
        dc_err.contains("PROTOCOL_UNSUPPORTED")
            && dc_err.contains("LBR-NET-002")
            && dc_err.contains("duplicate pagination cursor"),
        "expected duplicate cursor refusal on --list-deletable, got: {dc_err}"
    );
    assert_eq!(
        fixture.state.lock().expect("lock").request_log.len(),
        2,
        "--list-deletable cursor cycle must abort immediately on page 2"
    );

    // 2. Duplicate cursor on `--list-subjects` fails closed on page 2 too.
    fixture.state.lock().expect("lock").request_log.clear();
    let sub_cycle = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-subjects",
        ],
    );
    assert!(!sub_cycle.status.success());
    let sc_err = String::from_utf8_lossy(&sub_cycle.stderr);
    assert!(
        sc_err.contains("PROTOCOL_UNSUPPORTED") && sc_err.contains("LBR-NET-002"),
        "expected duplicate cursor refusal on --list-subjects, got: {sc_err}"
    );
    assert_eq!(fixture.state.lock().expect("lock").request_log.len(), 2);

    // 3. Unique cursors exceeding 1,024 pages on `--list-deletable` fail closed at exactly 1,024 pages.
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.force_duplicate_cursor = None;
        st.faults.infinite_unique_cursors = true;
        st.synthetic_cursor_seq = 0;
        st.request_log.clear();
    }
    let del_overflow = run_managed_delete_cli(
        &outside_cwd,
        &owner_home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "delete",
            "--host",
            &fixture.origin,
            "--list-deletable",
            "--subject",
            "subj-full",
        ],
    );
    assert!(!del_overflow.status.success());
    let do_err = String::from_utf8_lossy(&del_overflow.stderr);
    assert!(
        do_err.contains("PROTOCOL_UNSUPPORTED")
            && do_err.contains("LBR-NET-002")
            && do_err.contains("1024"),
        "expected 1,024-page overflow refusal on --list-deletable, got: {do_err}"
    );
    assert_eq!(
        fixture.state.lock().expect("lock").request_log.len(),
        MAX_DISCOVERY_PAGES,
        "--list-deletable must fail closed at exactly 1,024 pages"
    );
}
