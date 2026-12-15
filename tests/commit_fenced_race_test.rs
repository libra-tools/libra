#![recursion_limit = "256"]
//! Race gates for `vcs::commit_create_fenced` atomic HEAD CAS preconditions
//! (plan-20261019 MC-18 AC-6..8, MC-24 AC-1..4, MC-28 AC-4..6).
//!
//! Each test invokes `vcs::commit_create_fenced` in-process, pauses it after
//! writing the commit object and before entering `update_head_and_reflog` via
//! the `LIBRA_TEST=1` pause point, runs a competing `libra` subprocess to
//! mutate HEAD / switch branches / create the first commit on an unborn branch,
//! releases the pause, and verifies atomic fencing (`LBR-AGENT-038`), untouched
//! refs, and single/clean HEAD reflog entries on both SQLite and Redb.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{
    path::Path,
    process::{Command, Output},
    time::{Duration, Instant},
};

use libra::{
    command::{
        add::{self, AddArgs},
        commit::{self, CommitArgs},
    },
    internal::{
        ai::agent_bridge::vcs::{self, ExpectedParent, HeadRef},
        branch::Branch,
        config::ConfigKv,
        head::Head,
    },
    utils::{
        output::OutputConfig,
        test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
    },
};
use serde_json::Value;
use serial_test::serial;

fn isolated_cli(args: &[&str], cwd: &Path) -> Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C");
    cmd.output().expect("run competing libra subprocess")
}

fn assert_ok(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed ({:?}): stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn head_reflog_entries(repo: &Path) -> Vec<Value> {
    let out = isolated_cli(&["--json", "reflog", "show", "HEAD"], repo);
    assert_ok(&out, "reflog show HEAD");
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse reflog JSON");
    parsed["data"]["entries"]
        .as_array()
        .expect("reflog entries array")
        .clone()
}

async fn setup_repo_with_identity(repo: &Path) {
    commit::ensure_bridge_vcs_port_registered_for_test();
    setup_with_new_libra_in(repo).await;
}

async fn configure_identity_in_cwd() {
    ConfigKv::set("user.name", "Race Tester", false)
        .await
        .expect("set user.name");
    ConfigKv::set("user.email", "race@example.com", false)
        .await
        .expect("set user.email");
}

async fn stage_file(repo: &Path, name: &str, body: &str) {
    std::fs::write(repo.join(name), body).expect("write fixture file");
    add::execute_safe(
        AddArgs {
            pathspec: vec![name.to_string()],
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("stage fixture file");
}

async fn make_initial_commit() -> String {
    commit::run_commit(
        CommitArgs {
            allow_empty: true,
            message: Some("base".to_string()),
            ..CommitArgs::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("base commit");
    Head::current_commit()
        .await
        .expect("base HEAD commit")
        .to_string()
}

async fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pause marker {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct RaceOutcome {
    error_code: String,
    before_reflog_len: usize,
    after_reflog: Vec<Value>,
    competing_oid: String,
    main_oid: String,
    other_oid: Option<String>,
}

async fn run_commit_race(repo: &Path) -> RaceOutcome {
    let _cwd = ChangeDirGuard::new(repo);
    setup_repo_with_identity(repo).await;
    configure_identity_in_cwd().await;
    let base = make_initial_commit().await;
    let before_reflog_len = head_reflog_entries(repo).len();

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
    let _env_ready = ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_READY_FILE", &ready);
    let _env_go = ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_GO_FILE", &go);

    let fenced_fut = vcs::commit_create_fenced(
        "fenced commit",
        true,
        ExpectedParent::Commit(base),
        Some(HeadRef::Branch("main".to_string())),
        None,
    );
    let race_fut = async {
        wait_for_file(&ready).await;
        let out = isolated_cli(&["commit", "--allow-empty", "-m", "race"], repo);
        assert_ok(&out, "competing libra commit");
        let competing = Head::current_commit()
            .await
            .expect("competing commit HEAD")
            .to_string();
        std::fs::write(&go, b"go\n").expect("write go marker");
        competing
    };
    let (fenced_res, competing_oid) = tokio::join!(fenced_fut, race_fut);
    let err = fenced_res.expect_err("paused fenced commit must fail after competing commit");
    let main_oid = Branch::find_branch_result("main", None)
        .await
        .expect("query main")
        .expect("main branch exists")
        .commit
        .to_string();
    let after_reflog = head_reflog_entries(repo);

    RaceOutcome {
        error_code: err.stable_code.to_string(),
        before_reflog_len,
        after_reflog,
        competing_oid,
        main_oid,
        other_oid: None,
    }
}

async fn run_same_oid_switch_race(repo: &Path) -> RaceOutcome {
    let _cwd = ChangeDirGuard::new(repo);
    setup_repo_with_identity(repo).await;
    configure_identity_in_cwd().await;
    let base = make_initial_commit().await;
    let before_reflog_len = head_reflog_entries(repo).len();

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
    let _env_ready = ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_READY_FILE", &ready);
    let _env_go = ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_GO_FILE", &go);

    let fenced_fut = vcs::commit_create_fenced(
        "fenced-switch-commit",
        true,
        ExpectedParent::Commit(base.clone()),
        Some(HeadRef::Branch("main".to_string())),
        None,
    );
    let switch_fut = async {
        wait_for_file(&ready).await;
        let out = isolated_cli(&["switch", "-c", "other"], repo);
        assert_ok(&out, "competing libra switch -c other");
        std::fs::write(&go, b"go\n").expect("write go marker");
    };
    let (fenced_res, ()) = tokio::join!(fenced_fut, switch_fut);
    let err = fenced_res.expect_err("same-OID branch switch during pause must fail fenced commit");
    let main_oid = Branch::find_branch_result("main", None)
        .await
        .expect("query main")
        .expect("main branch exists")
        .commit
        .to_string();
    let other_oid = Branch::find_branch_result("other", None)
        .await
        .expect("query other")
        .expect("other branch exists")
        .commit
        .to_string();
    let after_reflog = head_reflog_entries(repo);

    RaceOutcome {
        error_code: err.stable_code.to_string(),
        before_reflog_len,
        after_reflog,
        competing_oid: base,
        main_oid,
        other_oid: Some(other_oid),
    }
}

async fn run_unborn_first_commit_race(repo: &Path) -> RaceOutcome {
    let _cwd = ChangeDirGuard::new(repo);
    setup_repo_with_identity(repo).await;
    configure_identity_in_cwd().await;
    stage_file(repo, "seed.txt", "seed\n").await;

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
    let _env_ready = ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_READY_FILE", &ready);
    let _env_go = ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_GO_FILE", &go);

    let fenced_fut = vcs::commit_create_fenced(
        "fenced-unborn",
        false,
        ExpectedParent::Unborn,
        Some(HeadRef::Branch("main".to_string())),
        None,
    );
    let race_fut = async {
        wait_for_file(&ready).await;
        let out = isolated_cli(&["commit", "-m", "first"], repo);
        assert_ok(&out, "competing first commit");
        let first = Head::current_commit()
            .await
            .expect("first commit HEAD")
            .to_string();
        std::fs::write(&go, b"go\n").expect("write go marker");
        first
    };
    let (fenced_res, competing_oid) = tokio::join!(fenced_fut, race_fut);
    let err = fenced_res.expect_err("competing first commit on unborn branch must fence");
    let main_oid = Branch::find_branch_result("main", None)
        .await
        .expect("query main")
        .expect("main branch exists")
        .commit
        .to_string();
    let after_reflog = head_reflog_entries(repo);

    RaceOutcome {
        error_code: err.stable_code.to_string(),
        before_reflog_len: 0,
        after_reflog,
        competing_oid,
        main_oid,
        other_oid: None,
    }
}

// ---------------------------------------------------------------------------
// MC-18 AC-6..8: OID race
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial(cwd, env)]
async fn fenced_commit_loses_race_with_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_commit_race(tmp.path()).await;
    assert_eq!(outcome.error_code, "LBR-AGENT-038");
}

#[tokio::test]
#[serial(cwd, env)]
async fn fenced_commit_race_keeps_other_ref() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_commit_race(tmp.path()).await;
    assert_eq!(outcome.main_oid, outcome.competing_oid);
}

#[tokio::test]
#[serial(cwd, env)]
async fn fenced_commit_race_single_reflog_entry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_commit_race(tmp.path()).await;
    assert_eq!(
        outcome.after_reflog.len(),
        outcome.before_reflog_len + 1,
        "HEAD reflog must gain exactly the competing commit's entry: {:?}",
        outcome.after_reflog
    );
    assert_eq!(
        outcome.after_reflog[0]["new_oid"].as_str(),
        Some(outcome.competing_oid.as_str())
    );
}

// ---------------------------------------------------------------------------
// MC-24 AC-1..4: same-OID symbolic HEAD switch race
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial(cwd, env)]
async fn same_oid_branch_switch_is_fenced() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_same_oid_switch_race(tmp.path()).await;
    assert_eq!(outcome.error_code, "LBR-AGENT-038");
}

#[tokio::test]
#[serial(cwd, env)]
async fn same_oid_switch_keeps_original_branch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_same_oid_switch_race(tmp.path()).await;
    assert_eq!(outcome.main_oid, outcome.competing_oid);
}

#[tokio::test]
#[serial(cwd, env)]
async fn same_oid_switch_keeps_other_branch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_same_oid_switch_race(tmp.path()).await;
    assert_eq!(
        outcome.other_oid.as_deref(),
        Some(outcome.competing_oid.as_str())
    );
}

#[tokio::test]
#[serial(cwd, env)]
async fn same_oid_switch_no_fenced_reflog() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_same_oid_switch_race(tmp.path()).await;
    for entry in &outcome.after_reflog {
        let action = entry["action"].as_str().unwrap_or("");
        assert!(
            !action.contains("fenced-switch-commit"),
            "HEAD reflog must not contain the fenced commit: {entry}"
        );
    }
}

// ---------------------------------------------------------------------------
// MC-28 AC-4..6: unborn branch first-commit race
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial(cwd, env)]
async fn unborn_first_commit_race_is_fenced() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_unborn_first_commit_race(tmp.path()).await;
    assert_eq!(outcome.error_code, "LBR-AGENT-038");
}

#[tokio::test]
#[serial(cwd, env)]
async fn unborn_race_keeps_other_ref() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_unborn_first_commit_race(tmp.path()).await;
    assert_eq!(outcome.main_oid, outcome.competing_oid);
}

#[tokio::test]
#[serial(cwd, env)]
async fn unborn_race_single_reflog_entry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outcome = run_unborn_first_commit_race(tmp.path()).await;
    assert_eq!(
        outcome.after_reflog.len(),
        1,
        "HEAD reflog must contain only the competing first commit: {:?}",
        outcome.after_reflog
    );
    assert_eq!(
        outcome.after_reflog[0]["new_oid"].as_str(),
        Some(outcome.competing_oid.as_str())
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_publish_commit_fenced_atomic_fences_same_oid_head_switch() {
    use git_internal::hash::HashKind;
    use libra::storage::{
        GitStore, RedbGitStore, RefKey, RefTarget,
        git_store::{
            FencedCommitOutcome, FencedCommitRequest, FencedExpectedHeadRef, FencedExpectedParent,
            REFLOG_HEAD_REF_NAME, UpdateRefLogMeta,
        },
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let store = RedbGitStore::create(tmp.path().join("git.redb")).expect("create redb git store");
    let base_oid = format!("{:040x}", 1u64);
    let new_oid = format!("{:040x}", 2u64);
    let head_key = RefKey::LocalHead { worktree_id: None };
    let main_key = RefKey::LocalBranch {
        name: "main".to_string(),
    };
    let other_key = RefKey::LocalBranch {
        name: "other".to_string(),
    };

    store
        .update_ref_cas(
            &main_key,
            None,
            Some(&RefTarget::Direct(base_oid.clone())),
            &[],
        )
        .await
        .expect("seed main");
    store
        .update_ref_cas(
            &other_key,
            None,
            Some(&RefTarget::Direct(base_oid.clone())),
            &[],
        )
        .await
        .expect("seed other at same OID");
    // Symbolic HEAD switched from main -> other while both branches remain at base_oid.
    store
        .update_ref_cas(
            &head_key,
            None,
            Some(&RefTarget::Symbolic("other".to_string())),
            &[],
        )
        .await
        .expect("point HEAD to other");

    let req = FencedCommitRequest {
        worktree_id: None,
        hash_kind: HashKind::Sha1,
        expected_head_ref: Some(FencedExpectedHeadRef::Branch("main".to_string())),
        expected_parent: Some(FencedExpectedParent::Commit(base_oid.clone())),
        commit_id: new_oid,
        reflog_meta: UpdateRefLogMeta {
            committer_name: Some("Race Tester".to_string()),
            committer_email: Some("race@example.com".to_string()),
            timestamp: 1_795_362_500,
            action: "commit".to_string(),
            message: "fenced-redb-switch".to_string(),
        },
    };

    let outcome = store
        .publish_commit_fenced_atomic(&req)
        .await
        .expect("publish_commit_fenced_atomic must return typed outcome");
    assert!(
        matches!(outcome, FencedCommitOutcome::FenceChanged { .. }),
        "symbolic HEAD drift at same OID must return FenceChanged, got {outcome:?}"
    );
    assert_eq!(
        store.get_ref(&main_key).await.expect("get main"),
        Some(RefTarget::Direct(base_oid.clone())),
        "main branch must remain unchanged"
    );
    assert_eq!(
        store.get_ref(&other_key).await.expect("get other"),
        Some(RefTarget::Direct(base_oid)),
        "other branch must remain unchanged"
    );
    assert_eq!(
        store.get_ref(&head_key).await.expect("get HEAD"),
        Some(RefTarget::Symbolic("other".to_string())),
        "HEAD must stay on other"
    );
    assert!(
        store
            .list_reflog(REFLOG_HEAD_REF_NAME, None, None)
            .await
            .expect("HEAD reflog")
            .is_empty(),
        "HEAD reflog must remain untouched after FenceChanged"
    );
    assert!(
        store
            .list_reflog("refs/heads/main", None, None)
            .await
            .expect("main reflog")
            .is_empty(),
        "main branch reflog must remain untouched after FenceChanged"
    );
    assert!(
        store
            .list_reflog("refs/heads/other", None, None)
            .await
            .expect("other reflog")
            .is_empty(),
        "other branch reflog must remain untouched after FenceChanged"
    );
}
