#![recursion_limit = "256"]
//! Task-local repository hook refuse policy and CLI/Harness regression gates
//! (plan-20261019 MC-23 AC-1..8).
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(feature = "storage-sqlite")]
use std::io::Write;
#[cfg(feature = "storage-sqlite")]
use std::process::Stdio;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use libra::{
    internal::repo_hooks::{
        AdvisoryOutcome, HookPolicy, RepoHook, RepoHookError, run_advisory_repo_hook,
        run_repo_hook_with_io, runnable_commit_hooks, with_hook_policy,
    },
    utils::{
        output::OutputConfig,
        test::{ChangeDirGuard, setup_with_new_libra_in},
    },
};
#[cfg(feature = "storage-sqlite")]
use serde_json::Value;
use serial_test::serial;

fn isolated_command(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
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
    #[cfg(not(windows))]
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    #[cfg(windows)]
    {
        for key in ["SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        let system_root = std::env::var_os("SYSTEMROOT")
            .or_else(|| std::env::var_os("WINDIR"))
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
        cmd.env("PATH", PathBuf::from(&system_root).join("System32"));
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd
}

fn run_cli(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Output {
    let out = isolated_command(args, cwd, extra_env)
        .output()
        .expect("run libra CLI");
    assert!(
        out.status.success(),
        "libra {:?} failed ({:?}): stdout={} stderr={}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn install_marker_hook(repo: &Path, hook_name: &str, marker_rel: &str) -> PathBuf {
    let hooks_dir = repo.join(".libra").join("hooks");
    fs::create_dir_all(&hooks_dir).expect("create hooks dir");
    #[cfg(not(windows))]
    {
        let hook_path = hooks_dir.join(hook_name);
        let script = format!("#!/bin/sh\necho ran > {marker_rel}\nexit 0\n");
        fs::write(&hook_path, script).expect("write custom hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755))
                .expect("chmod +x hook");
        }
    }
    #[cfg(windows)]
    {
        // `resolve_hook_path` checks `.ps1` before `.cmd`; remove shipped
        // no-op candidates so the custom .cmd hook wins precedence.
        for shipped in [
            hooks_dir.join(hook_name),
            hooks_dir.join(format!("{hook_name}.ps1")),
        ] {
            if shipped.exists() {
                fs::remove_file(&shipped).expect("remove shipped no-op hook");
            }
        }
        let hook_path = hooks_dir.join(format!("{hook_name}.cmd"));
        let script = format!("@echo off\r\necho ran > \"{marker_rel}\"\r\nexit /b 0\r\n");
        fs::write(&hook_path, script).expect("write custom hook");
    }
    repo.join(marker_rel)
}

fn init_cli_repo(extra_env: &[(&str, &str)]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_cli(&["init", "-b", "main"], repo.path(), extra_env);
    run_cli(
        &["config", "user.name", "Hook Tester"],
        repo.path(),
        extra_env,
    );
    run_cli(
        &["config", "user.email", "hook@example.com"],
        repo.path(),
        extra_env,
    );
    repo
}

#[cfg(feature = "storage-sqlite")]
fn run_bridge_commit(repo: &Path, extra_env: &[(&str, &str)]) -> Vec<Value> {
    let body = concat!(
        r#"{"jsonrpc":"2.0","method":"initialize","params":{"protocol":{"major":1,"minor":0}},"id":1}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"session.open","params":{"session_id":"s-hook"},"id":2}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"commit.create","params":{"operation_id":"op-hook-1","session_id":"s-hook","message":"bridge hook test","allow_empty":false,"expected_head":"","approval":{"decision":"approved","approver":"reviewer-1"}},"id":3}"#,
        "\n",
    );
    let mut child = isolated_command(&["agent", "bridge", "--stdio"], repo, extra_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra agent bridge");
    child
        .stdin
        .take()
        .expect("bridge stdin")
        .write_all(body.as_bytes())
        .expect("write bridge frames");
    let out = child.wait_with_output().expect("wait bridge");
    assert!(
        out.status.success(),
        "bridge failed ({:?}): stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8 bridge stdout")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("json bridge response"))
        .collect()
}

// ---------------------------------------------------------------------------
// MC-23 AC-1..4: in-process task-local HookPolicy::Refuse
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial(cwd)]
async fn refuse_scope_rejects_custom_pre_commit() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _cwd = ChangeDirGuard::new(repo.path());
    setup_with_new_libra_in(repo.path()).await;

    // Shipped default no-op pre-commit is not considered runnable.
    assert!(
        runnable_commit_hooks()
            .expect("inspect default hooks")
            .is_empty(),
        "fresh init shipped no-op pre-commit must not be reported runnable"
    );

    install_marker_hook(repo.path(), "pre-commit", "pre-commit-marker.txt");
    assert_eq!(
        runnable_commit_hooks().expect("inspect custom pre-commit"),
        vec![RepoHook::PreCommit]
    );

    let err = with_hook_policy(HookPolicy::Refuse, async {
        run_repo_hook_with_io(RepoHook::PreCommit, &[], None, None).await
    })
    .await
    .expect_err("HookPolicy::Refuse must reject custom pre-commit");
    assert!(matches!(
        err,
        RepoHookError::RefusedByPolicy {
            hook: RepoHook::PreCommit
        }
    ));
}

#[tokio::test]
#[serial(cwd)]
async fn refuse_scope_does_not_spawn_hook() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _cwd = ChangeDirGuard::new(repo.path());
    setup_with_new_libra_in(repo.path()).await;
    let marker = install_marker_hook(repo.path(), "pre-commit", "no-spawn-marker.txt");

    let _ = with_hook_policy(HookPolicy::Refuse, async {
        run_repo_hook_with_io(RepoHook::PreCommit, &[], None, None).await
    })
    .await
    .expect_err("HookPolicy::Refuse must refuse custom pre-commit");

    assert!(
        !marker.exists(),
        "refused hook must never spawn or create its marker file"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn refuse_scope_skips_advisory_post_commit() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _cwd = ChangeDirGuard::new(repo.path());
    setup_with_new_libra_in(repo.path()).await;
    let marker = install_marker_hook(repo.path(), "post-commit", "post-commit-marker.txt");
    assert_eq!(
        runnable_commit_hooks().expect("inspect custom post-commit"),
        vec![RepoHook::PostCommit]
    );

    let outcome = with_hook_policy(HookPolicy::Refuse, async {
        run_advisory_repo_hook(RepoHook::PostCommit, &[], None, &OutputConfig::default()).await
    })
    .await;

    assert_eq!(outcome, AdvisoryOutcome::RefusedByPolicy);
    assert!(
        !marker.exists(),
        "refused advisory post-commit must never spawn or create its marker file"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn outside_scope_runs_pre_commit() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _cwd = ChangeDirGuard::new(repo.path());
    setup_with_new_libra_in(repo.path()).await;
    let marker = install_marker_hook(repo.path(), "pre-commit", "allowed-marker.txt");

    let output = run_repo_hook_with_io(RepoHook::PreCommit, &[], None, None)
        .await
        .expect("outside Refuse scope, pre-commit must run")
        .expect("custom pre-commit must produce output");
    assert_eq!(output.exit_code, 0);
    assert!(
        marker.exists(),
        "outside Refuse scope, pre-commit must execute and create its marker file"
    );
}

// ---------------------------------------------------------------------------
// MC-23 AC-5..8: CLI and Harness bridge regressions (subprocess, no #[serial])
// ---------------------------------------------------------------------------

#[test]
fn cli_commit_still_runs_pre_commit() {
    let repo = init_cli_repo(&[]);
    let marker = install_marker_hook(repo.path(), "pre-commit", "cli-pre-marker.txt");
    fs::write(repo.path().join("f.txt"), "hello\n").expect("write file");
    run_cli(&["add", "f.txt"], repo.path(), &[]);
    run_cli(&["commit", "-m", "cli pre"], repo.path(), &[]);
    assert!(
        marker.exists(),
        "CLI `libra commit` must still execute custom pre-commit hook"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn bridge_commit_still_runs_pre_commit() {
    // Bridge mutation dispatch (`commit.create`) currently runs on SQLite repositories.
    let env: &[(&str, &str)] = &[("LIBRA_STORAGE_BACKEND", "sqlite")];
    let repo = init_cli_repo(env);
    let marker = install_marker_hook(repo.path(), "pre-commit", "bridge-pre-marker.txt");
    fs::write(repo.path().join("f.txt"), "hello\n").expect("write file");
    run_cli(&["add", "f.txt"], repo.path(), env);

    let frames = run_bridge_commit(repo.path(), env);
    assert_eq!(frames.len(), 3, "expected 3 bridge responses: {frames:?}");
    assert!(
        frames[2].get("result").is_some(),
        "bridge commit.create must succeed: {}",
        frames[2]
    );
    assert!(
        marker.exists(),
        "Harness bridge `commit.create` must still execute custom pre-commit hook"
    );
}

#[test]
fn cli_commit_still_runs_post_commit() {
    let repo = init_cli_repo(&[]);
    let marker = install_marker_hook(repo.path(), "post-commit", "cli-post-marker.txt");
    fs::write(repo.path().join("f.txt"), "hello\n").expect("write file");
    run_cli(&["add", "f.txt"], repo.path(), &[]);
    run_cli(&["commit", "-m", "cli post"], repo.path(), &[]);
    assert!(
        marker.exists(),
        "CLI `libra commit` must still execute custom post-commit hook"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn bridge_commit_still_runs_post_commit() {
    let env: &[(&str, &str)] = &[("LIBRA_STORAGE_BACKEND", "sqlite")];
    let repo = init_cli_repo(env);
    let marker = install_marker_hook(repo.path(), "post-commit", "bridge-post-marker.txt");
    fs::write(repo.path().join("f.txt"), "hello\n").expect("write file");
    run_cli(&["add", "f.txt"], repo.path(), env);

    let frames = run_bridge_commit(repo.path(), env);
    assert_eq!(frames.len(), 3, "expected 3 bridge responses: {frames:?}");
    assert!(
        frames[2].get("result").is_some(),
        "bridge commit.create must succeed: {}",
        frames[2]
    );
    assert!(
        marker.exists(),
        "Harness bridge `commit.create` must still execute custom post-commit hook"
    );
}
