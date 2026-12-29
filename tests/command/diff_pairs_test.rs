//! Integration tests for `libra diff-pairs` (`DFP-08` / `#810`, `t4070-diff-pairs.sh#2`).

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use tempfile::tempdir;

use super::{assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command};

fn run_libra_with_stdin(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(cwd))
        .args(args)
        .current_dir(cwd)
        .env("LIBRA_TEST", "1")
        .env_remove("LIBRA_ERROR_JSON")
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write stdin");
    }
    child.wait_with_output().expect("wait libra")
}

fn run_git_with_stdin(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut child = Command::new(GIT_BIN)
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", DEV_NULL)
        .env("GIT_CONFIG_SYSTEM", DEV_NULL)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write git stdin");
    }
    child.wait_with_output().expect("wait git")
}

/// DFP-08 AC3 & AC4 (TC-1078 / `t4070-diff-pairs.sh#2`):
/// `libra diff-tree -r -M -C -C -z base new | libra diff-pairs --raw -z`
/// must match both the upstream `diff-tree` output and `/usr/bin/git`
/// byte-for-byte, and `diff-pairs -z` must also render `-p`, `--stat`,
/// `--numstat`, `--name-only`, `--name-status`, and batch separators.
#[test]
fn diff_pairs_raw_z_and_formats_match_git_t4070() {
    let libra_dir = tempdir().expect("libra tempdir");
    let git_dir = tempdir().expect("git tempdir");
    let lp = libra_dir.path();
    let gp = git_dir.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        run_git_with_stdin(&["init", "-q"], gp, b"")
            .status
            .success()
    );

    let shared_body = (1..=12)
        .map(|i| format!("shared line {i:02}\n"))
        .collect::<String>();
    let mod_body = format!("{shared_body}extra modified line\n");
    let rename_body = (1..=12)
        .map(|i| format!("rename source line {i:02}\n"))
        .collect::<String>();

    for root in [lp, gp] {
        fs::write(root.join("keep.txt"), &shared_body).expect("write keep");
        fs::write(root.join("old.txt"), &rename_body).expect("write old");
        fs::write(root.join("edit.txt"), "one\ntwo\nthree\n").expect("write edit");
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "libra commit base",
    );
    assert!(run_git_with_stdin(&["add", "."], gp, b"").status.success());
    assert!(
        run_git_with_stdin(&["commit", "-q", "-m", "base"], gp, b"")
            .status
            .success()
    );

    for root in [lp, gp] {
        // Exact copy from unmodified file (`-C -C`), inexact copy from modified
        // file, rename, and modification.
        fs::write(root.join("copy_of_keep.txt"), &shared_body).expect("write copy_of_keep");
        fs::write(root.join("copy_mod.txt"), &mod_body).expect("write copy_mod");
        fs::remove_file(root.join("old.txt")).expect("remove old");
        fs::write(root.join("renamed.txt"), &rename_body).expect("write renamed");
        fs::write(root.join("edit.txt"), "one\ntwo_changed\nthree\n").expect("edit edit");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add new");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "new", "--no-verify"], lp),
        "libra commit new",
    );
    assert!(run_git_with_stdin(&["add", "-A"], gp, b"").status.success());
    assert!(
        run_git_with_stdin(&["commit", "-q", "-m", "new"], gp, b"")
            .status
            .success()
    );

    let l_dt = run_libra_command(
        &["diff-tree", "-r", "-M", "-C", "-C", "-z", "HEAD~1", "HEAD"],
        lp,
    );
    assert_cli_success(&l_dt, "libra diff-tree -r -M -C -C -z");
    let g_dt = run_git_with_stdin(
        &["diff-tree", "-r", "-M", "-C", "-C", "-z", "HEAD~1", "HEAD"],
        gp,
        b"",
    );
    assert!(g_dt.status.success());
    assert_eq!(
        l_dt.stdout, g_dt.stdout,
        "libra diff-tree -r -M -C -C -z must match Git byte-for-byte"
    );

    // Pipe directly into `libra diff-pairs --raw -z`: must match `diff-tree` byte-for-byte.
    let l_dp_raw = run_libra_with_stdin(&["diff-pairs", "--raw", "-z"], lp, &l_dt.stdout);
    assert_cli_success(&l_dp_raw, "libra diff-pairs --raw -z");
    assert_eq!(
        l_dp_raw.stdout, l_dt.stdout,
        "libra diff-pairs --raw -z must round-trip diff-tree --raw -z byte-for-byte"
    );

    // Verify `-p`, `--stat`, `--numstat`, `--name-only`, `--name-status` against Git diff-pairs.
    for flags in [
        &["-z", "-p"][..],
        &["-z", "--stat"][..],
        &["-z", "--numstat"][..],
        &["-z", "--name-only"][..],
        &["-z", "--name-status"][..],
        &["-z", "--full-index", "-p"][..],
    ] {
        let mut l_args = vec!["diff-pairs"];
        l_args.extend_from_slice(flags);
        let l_out = run_libra_with_stdin(&l_args, lp, &l_dt.stdout);
        assert_cli_success(&l_out, &format!("libra diff-pairs {flags:?}"));

        let mut g_args = vec!["diff-pairs"];
        g_args.extend_from_slice(flags);
        let g_out = run_git_with_stdin(&g_args, gp, &g_dt.stdout);
        assert!(g_out.status.success(), "git diff-pairs {flags:?}");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "libra diff-pairs {flags:?} must match Git"
        );
    }

    // Batch separator (`\0\0`) produces two batches separated by `\0` under `--raw -z`.
    let mut batched = l_dt.stdout.clone();
    batched.push(0);
    batched.extend_from_slice(&l_dt.stdout);
    let l_batched = run_libra_with_stdin(&["diff-pairs", "--raw", "-z"], lp, &batched);
    let g_batched = run_git_with_stdin(&["diff-pairs", "--raw", "-z"], gp, &batched);
    assert_cli_success(&l_batched, "libra diff-pairs batched");
    assert!(g_batched.status.success());
    assert_eq!(l_batched.stdout, g_batched.stdout);

    // Omitting `-z` fails with exit 129 (usage error, matching Git).
    let no_z = run_libra_with_stdin(&["diff-pairs", "--raw"], lp, &l_dt.stdout);
    assert_eq!(no_z.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&no_z.stderr).contains("working without -z is not supported"),
        "stderr: {}",
        String::from_utf8_lossy(&no_z.stderr)
    );

    // `--json` output envelope.
    let json_out = run_libra_with_stdin(&["--json", "diff-pairs", "-z"], lp, &l_dt.stdout);
    assert_cli_success(&json_out, "libra --json diff-pairs -z");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid diff-pairs json");
    assert_eq!(parsed["data"]["batches"].as_array().map(Vec::len), Some(1));
}

#[test]
fn diff_pairs_preserves_non_utf8_raw_paths_matching_git() {
    let libra_dir = tempdir().expect("libra tempdir");
    let git_dir = tempdir().expect("git tempdir");
    let lp = libra_dir.path();
    let gp = git_dir.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        run_git_with_stdin(&["init", "-q"], gp, b"")
            .status
            .success()
    );

    let b1_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"hello\n");
    assert_cli_success(&b1_l, "libra hash-object b1");
    let b1 = String::from_utf8_lossy(&b1_l.stdout).trim().to_string();
    let b2_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"world\n");
    assert_cli_success(&b2_l, "libra hash-object b2");
    let b2 = String::from_utf8_lossy(&b2_l.stdout).trim().to_string();

    let b1_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"hello\n");
    assert!(b1_g.status.success());
    let b2_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"world\n");
    assert!(b2_g.status.success());
    assert_eq!(b1, String::from_utf8_lossy(&b1_g.stdout).trim());
    assert_eq!(b2, String::from_utf8_lossy(&b2_g.stdout).trim());

    let mut mod_in = format!(":100644 100644 {b1} {b2} M\0").into_bytes();
    mod_in.extend_from_slice(b"dir/bad\xff.txt\0");

    for flags in [
        &["--raw", "-z"][..],
        &["--name-only", "-z"][..],
        &["--name-status", "-z"][..],
        &["--numstat", "-z"][..],
        &["-p", "-z"][..],
        &["--stat", "-z"][..],
        &["--raw", "-p", "-z"][..],
    ] {
        let mut l_args = vec!["diff-pairs"];
        l_args.extend_from_slice(flags);
        let l_out = run_libra_with_stdin(&l_args, lp, &mod_in);
        assert_cli_success(&l_out, &format!("libra diff-pairs non-utf8 {flags:?}"));

        let mut g_args = vec!["diff-pairs"];
        g_args.extend_from_slice(flags);
        let g_out = run_git_with_stdin(&g_args, gp, &mod_in);
        assert!(g_out.status.success(), "git diff-pairs non-utf8 {flags:?}");
        assert_eq!(
            l_out.stdout, g_out.stdout,
            "libra diff-pairs {flags:?} must match Git byte-for-byte on non-UTF-8 path"
        );
    }

    // Rename record with two raw non-UTF-8 paths.
    let mut ren_in = format!(":100644 100644 {b1} {b2} R050\0").into_bytes();
    ren_in.extend_from_slice(b"old\xff.txt\0new\xfe.txt\0");

    for flags in [
        &["--raw", "-z"][..],
        &["--name-only", "-z"][..],
        &["--name-status", "-z"][..],
        &["--numstat", "-z"][..],
        &["-p", "-z"][..],
    ] {
        let mut l_args = vec!["diff-pairs"];
        l_args.extend_from_slice(flags);
        let l_out = run_libra_with_stdin(&l_args, lp, &ren_in);
        assert_cli_success(
            &l_out,
            &format!("libra diff-pairs rename non-utf8 {flags:?}"),
        );

        let mut g_args = vec!["diff-pairs"];
        g_args.extend_from_slice(flags);
        let g_out = run_git_with_stdin(&g_args, gp, &ren_in);
        assert!(
            g_out.status.success(),
            "git diff-pairs rename non-utf8 {flags:?}"
        );
        assert_eq!(
            l_out.stdout, g_out.stdout,
            "libra diff-pairs rename {flags:?} must match Git byte-for-byte on non-UTF-8 paths"
        );
    }
}

#[test]
fn diff_pairs_quote_path_false_emits_raw_non_utf8_bytes_matching_git() {
    let libra_dir = tempdir().expect("libra tempdir");
    let git_dir = tempdir().expect("git tempdir");
    let lp = libra_dir.path();
    let gp = git_dir.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert_cli_success(
        &run_libra_command(&["config", "core.quotePath", "false"], lp),
        "libra config core.quotePath false",
    );
    assert!(
        run_git_with_stdin(&["init", "-q"], gp, b"")
            .status
            .success()
    );

    let b1_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"hello\n");
    assert_cli_success(&b1_l, "libra hash-object b1");
    let b1 = String::from_utf8_lossy(&b1_l.stdout).trim().to_string();
    let b2_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"world\n");
    assert_cli_success(&b2_l, "libra hash-object b2");
    let b2 = String::from_utf8_lossy(&b2_l.stdout).trim().to_string();

    let b1_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"hello\n");
    assert!(b1_g.status.success());
    let b2_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"world\n");
    assert!(b2_g.status.success());
    assert_eq!(b1, String::from_utf8_lossy(&b1_g.stdout).trim());
    assert_eq!(b2, String::from_utf8_lossy(&b2_g.stdout).trim());

    let mut mod_in = format!(":100644 100644 {b1} {b2} M\0").into_bytes();
    mod_in.extend_from_slice(b"dir/bad\xff.txt\0");

    for flags in [
        &["--raw", "-z"][..],
        &["--name-only", "-z"][..],
        &["--name-status", "-z"][..],
        &["--numstat", "-z"][..],
        &["-p", "-z"][..],
        &["--stat", "-z"][..],
        &["--raw", "-p", "-z"][..],
    ] {
        let mut l_args = vec!["diff-pairs"];
        l_args.extend_from_slice(flags);
        let l_out = run_libra_with_stdin(&l_args, lp, &mod_in);
        assert_cli_success(
            &l_out,
            &format!("libra diff-pairs quotePath=false {flags:?}"),
        );

        let mut g_args = vec!["-c", "core.quotePath=false", "diff-pairs"];
        g_args.extend_from_slice(flags);
        let g_out = run_git_with_stdin(&g_args, gp, &mod_in);
        assert!(
            g_out.status.success(),
            "git -c core.quotePath=false diff-pairs {flags:?}"
        );

        assert!(
            l_out.stdout.contains(&0xff),
            "libra diff-pairs {flags:?} with core.quotePath=false must preserve raw 0xff byte"
        );
        assert!(
            !l_out.stdout.windows(3).any(|w| w == b"\xef\xbf\xbd"),
            "libra diff-pairs {flags:?} with core.quotePath=false must not emit U+FFFD replacement bytes"
        );
        assert_eq!(
            l_out.stdout, g_out.stdout,
            "libra diff-pairs {flags:?} with core.quotePath=false must match Git byte-for-byte"
        );
    }

    // Rename + control char combined with raw non-UTF-8 byte, plus `--summary` and `--output`.
    let mut ren_in = format!(":100644 100644 {b1} {b2} R050\0").into_bytes();
    ren_in.extend_from_slice(b"dir/old\xff.txt\0dir/new\xfe.txt\0");
    for flags in [
        &["--raw", "-z"][..],
        &["--name-only", "-z"][..],
        &["--name-status", "-z"][..],
        &["-p", "-z"][..],
        &["--stat", "-z"][..],
        &["--summary", "-z"][..],
    ] {
        let mut l_args = vec!["diff-pairs"];
        l_args.extend_from_slice(flags);
        let l_out = run_libra_with_stdin(&l_args, lp, &ren_in);
        assert_cli_success(
            &l_out,
            &format!("libra diff-pairs rename quotePath=false {flags:?}"),
        );

        let mut g_args = vec!["-c", "core.quotePath=false", "diff-pairs"];
        g_args.extend_from_slice(flags);
        let g_out = run_git_with_stdin(&g_args, gp, &ren_in);
        assert!(
            g_out.status.success(),
            "git -c core.quotePath=false diff-pairs rename {flags:?}"
        );
        assert!(
            !l_out.stdout.windows(3).any(|w| w == b"\xef\xbf\xbd"),
            "libra diff-pairs rename {flags:?} must not emit U+FFFD"
        );
        assert_eq!(
            l_out.stdout, g_out.stdout,
            "libra diff-pairs rename {flags:?} with core.quotePath=false must match Git byte-for-byte"
        );
    }

    // Tab + 0xff must C-quote the tab while still preserving raw 0xff verbatim.
    let mut tab_in = format!(":100644 100644 {b1} {b2} M\0").into_bytes();
    tab_in.extend_from_slice(b"dir/bad\t\xff.txt\0");
    let out_file = lp.join("out.patch");
    let l_tab = run_libra_with_stdin(
        &[
            "diff-pairs",
            "-p",
            "-z",
            "--output",
            out_file.to_str().expect("utf8 output path"),
        ],
        lp,
        &tab_in,
    );
    assert_cli_success(&l_tab, "libra diff-pairs tab+0xff --output");
    let g_tab = run_git_with_stdin(
        &["-c", "core.quotePath=false", "diff-pairs", "-p", "-z"],
        gp,
        &tab_in,
    );
    assert!(g_tab.status.success());
    let written = fs::read(&out_file).expect("read --output patch");
    assert!(written.contains(&0xff));
    assert!(!written.windows(3).any(|w| w == b"\xef\xbf\xbd"));
    assert_eq!(written, g_tab.stdout);
}
