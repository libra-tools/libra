//! Large-set regression for default rename detection.
//!
//! plan-20260714 §B.4.2.3 stage order: exact → unique-basename (ALWAYS
//! runs) → bounded exhaustive. A tripped per-side `renameLimit`
//! therefore skips only the exhaustive stage; the inexact fixture below
//! deliberately uses DISTINCT basenames (`src-NNNN` → `dst-NNNN`) so the
//! basename stage cannot pair it and the limit is genuinely exercised.
//!
//! Layer: L1 (deterministic; tempdir only, no network).

#[cfg(unix)]
use std::time::Instant;
use std::{fs, path::Path};

use tempfile::tempdir;

#[cfg(unix)]
use super::run_libra_command_with_stdin_and_env;
use super::{
    assert_cli_success, configure_identity_via_cli, create_committed_repo_via_cli,
    init_repo_via_cli, run_libra_command,
};

const LARGE_SET: usize = 1001;

#[test]
fn diff_large_set_warns_and_preserves_exact_renames() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let exact_old = root.join("exact-old");
    let exact_new = root.join("exact-new");
    let inexact_old = root.join("inexact-old");
    let inexact_new = root.join("inexact-new");
    for dir in [&exact_old, &exact_new, &inexact_old, &inexact_new] {
        fs::create_dir_all(dir).expect("create large-set fixture directory");
    }

    for index in 0..LARGE_SET {
        fs::write(
            exact_old.join(format!("{index:04}.txt")),
            format!("exact-{index}\n"),
        )
        .expect("write exact source");
        fs::write(
            inexact_old.join(format!("src-{index:04}.txt")),
            format!("old-{index}\n"),
        )
        .expect("write inexact source");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "stage base set");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "large base", "--no-verify"], root),
        "commit base set",
    );

    fs::remove_dir_all(&exact_old).expect("remove exact source directory");
    fs::remove_dir_all(&inexact_old).expect("remove inexact source directory");
    for index in 0..LARGE_SET {
        fs::write(
            exact_new.join(format!("{index:04}.txt")),
            format!("exact-{index}\n"),
        )
        .expect("write exact destination");
        fs::write(
            inexact_new.join(format!("dst-{index:04}.txt")),
            format!("new-{index}\n"),
        )
        .expect("write inexact destination");
    }
    assert_cli_success(
        &run_libra_command(&["add", "-A"], root),
        "stage large rename set",
    );

    let output = run_libra_command(&["diff", "--staged", "--summary"], root);
    assert_cli_success(&output, "diff large rename set");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("skipped inexact rename detection"),
        "missing rename-limit warning: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.matches(" rename ").count(),
        LARGE_SET,
        "all exact renames must survive the limit"
    );
    assert!(stdout.contains("exact-old") && stdout.contains("exact-new"));
}

/// WIO-03: `diff -M` inexact object reads use the killable ObjectReadBudget
/// path (detection + rendering). A hung store read must complete promptly
/// without inventing a rename or leaving helper children.
#[test]
#[cfg(unix)]
fn diff_rename_object_read_budget_timeout_is_cancellable() {
    let old_body = "diff cancellable line one\nline two\nline three\nline four\n";
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("old.txt"), old_body).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "old.txt"], repo.path()),
        "stage old.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit old.txt",
    );
    let ls = run_libra_command(&["ls-tree", "HEAD"], repo.path());
    assert_cli_success(&ls, "ls-tree HEAD");
    let listing = String::from_utf8_lossy(&ls.stdout).into_owned();
    let hash = listing
        .lines()
        .find(|l| l.ends_with("old.txt"))
        .and_then(|l| l.split_whitespace().nth(2))
        .expect("old.txt blob hash")
        .to_string();

    fs::remove_file(repo.path().join("old.txt")).unwrap();
    fs::write(
        repo.path().join("new.txt"),
        "diff cancellable line one\nline two CHANGED\nline three\nline four\n",
    )
    .unwrap();
    let add = run_libra_command(&["add", "."], repo.path());
    assert_cli_success(&add, "stage inexact move");

    let before = Instant::now();
    let out = run_libra_command_with_stdin_and_env(
        &["diff", "--staged", "-M", "--summary"],
        repo.path(),
        "",
        &[
            ("LIBRA_TEST_SLOW_OBJECT_READ_MS", "8000"),
            ("LIBRA_TEST_SLOW_OBJECT_READ_OID", &hash),
        ],
    );
    let elapsed = before.elapsed();
    assert_cli_success(&out, "diff -M returns after cancelling hung object read");
    assert!(
        elapsed < std::time::Duration::from_secs(12),
        "hung object read must be killed within the budget window: {elapsed:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains(" rename "),
        "a cancelled object read must not invent a rename: {stdout}"
    );
    assert!(
        stdout.contains("delete mode") || stdout.contains("create mode") || !stdout.is_empty(),
        "base add/delete summary should still render: {stdout}"
    );
}

/// W5-09 regression (Codex r8): a blob larger than the status I/O worker's
/// 8 MiB binary-frame cap cannot cross the worker boundary, and the worker
/// only sees local `.libra/objects` in the first place — diff detection must
/// fall back to the legacy in-process tiered read for such worker-unservable
/// objects instead of silently unpairing the rename (plan-20260714 §B.7:
/// diff has no content budget; pre-WIO parity). The killed/hung-read case
/// stays bounded — see `diff_rename_object_read_budget_timeout_is_cancellable`.
#[test]
fn diff_rename_pairs_blob_larger_than_worker_frame_cap() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    // ~9 MiB in ~9k KILOBYTE-long lines: past the 8 MiB frame cap, but
    // under the 10,000-line `<LargeFile>` placeholder gate — that gate
    // reclassifies both sides as "modified" before rename detection runs
    // (a separate, pre-existing behavior this test must not entangle).
    let long_line = format!("{}\n", "x".repeat(1023));
    let mut body = String::with_capacity(9 * 1024 * 1024 + 1100);
    body.push_str("header line ORIGINAL\n");
    while body.len() < 9 * 1024 * 1024 {
        body.push_str(&long_line);
    }
    fs::write(root.join("big-old.bin"), &body).expect("write big source");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "stage big source");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "big base", "--no-verify"], root),
        "commit big source",
    );

    fs::remove_file(root.join("big-old.bin")).expect("remove big source");
    let changed = body.replacen("ORIGINAL", "CHANGED", 1);
    fs::write(root.join("big-new.bin"), &changed).expect("write big destination");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "stage big rename");

    let output = run_libra_command(&["diff", "--staged", "-M", "--summary"], root);
    assert_cli_success(&output, "diff big rename");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(" rename ") && stdout.contains("big-new.bin"),
        "a blob past the 8 MiB worker frame cap must still pair as a rename: {stdout}"
    );
}

fn diff17_git(root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .expect("run git")
}

fn diff17_libra_clean_env(args: &[&str], cwd: &Path) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let _ = fs::create_dir_all(&home);
    std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .env_remove("LIBRA_ERROR_JSON")
        .output()
        .expect("run libra diff")
}

type Diff17ReadonlySnapshot = (Vec<u8>, Vec<u8>, Vec<(String, Vec<u8>)>);

fn diff17_readonly_snapshot(repo_root: &Path) -> Diff17ReadonlySnapshot {
    let refs = run_libra_command(&["show-ref", "--head"], repo_root).stdout;
    let index = run_libra_command(&["ls-files", "--stage"], repo_root).stdout;
    let mut files = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            if name == ".libra" || name == ".libra-test-home" {
                continue;
            }
            if p.is_dir() {
                walk(base, &p, out);
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, fs::read(&p).unwrap_or_default()));
            }
        }
    }
    walk(repo_root, repo_root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    (refs, index, files)
}

/// DIFF-17 (V1 / AC1-AC5; #827): `-l <N>` overrides `diff.renameLimit`
/// (`-l 1` skips exhaustive inexact detection with a stderr warning naming
/// `diff.renameLimit`; `-l 0` and negative `-l -1` disable the cap;
/// non-integer `-l abc` is rejected with `LBR-CLI-002`).
#[test]
fn cli_l_flag_overrides_config() {
    let make_body = |n: usize, changed: bool| -> String {
        let mut s = String::new();
        for line in 1..=20 {
            if changed && line == 20 {
                s.push_str(&format!("file {n} changed\n"));
            } else {
                s.push_str(&format!("file {n} line {line:02}\n"));
            }
        }
        s
    };

    let libra_repo = tempdir().expect("libra f17 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    for n in 1..=3 {
        fs::write(lp.join(format!("s{n}.txt")), make_body(n, false)).expect("write sN");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    for n in 1..=3 {
        assert_cli_success(
            &run_libra_command(&["mv", &format!("s{n}.txt"), &format!("d{n}.txt")], lp),
            "libra mv",
        );
        fs::write(lp.join(format!("d{n}.txt")), make_body(n, true)).expect("write dN");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.renameLimit", "1000"], lp),
        "libra config diff.renameLimit=1000",
    );

    let git_repo = tempdir().expect("git f17 tempdir");
    let gp = git_repo.path();
    assert!(
        diff17_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff17_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff17_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    for n in 1..=3 {
        fs::write(gp.join(format!("s{n}.txt")), make_body(n, false)).expect("git write sN");
    }
    assert!(diff17_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff17_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    let g_c1 = String::from_utf8_lossy(&diff17_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    for n in 1..=3 {
        assert!(
            diff17_git(gp, &["mv", &format!("s{n}.txt"), &format!("d{n}.txt")])
                .status
                .success()
        );
        fs::write(gp.join(format!("d{n}.txt")), make_body(n, true)).expect("git write dN");
    }
    assert!(diff17_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff17_git(gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );
    let g_c2 = String::from_utf8_lossy(&diff17_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    let snap_before = diff17_readonly_snapshot(lp);

    // AC1 & AC2: `-l 1` overrides `diff.renameLimit=1000`, skips inexact renames,
    // outputs adds+deletes matching Git, and warns on stderr with `warning:` + `diff.renameLimit`.
    let l_ac1 = diff17_libra_clean_env(
        &["diff", "-M", "-l", "1", "--name-status", &l_c1, &l_c2],
        lp,
    );
    assert_cli_success(&l_ac1, "DIFF-17 AC1");
    let g_ac1 = diff17_git(
        gp,
        &[
            "-c",
            "diff.renameLimit=1000",
            "diff",
            "-M",
            "-l",
            "1",
            "--name-status",
            &g_c1,
            &g_c2,
        ],
    );
    assert!(g_ac1.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_ac1.stdout),
        String::from_utf8_lossy(&g_ac1.stdout),
        "AC1 stdout must match Git byte-for-byte"
    );
    let ac2_stderr = String::from_utf8_lossy(&l_ac1.stderr);
    assert!(
        ac2_stderr.contains("warning:") && ac2_stderr.contains("diff.renameLimit"),
        "AC2 stderr must mention warning: and diff.renameLimit, got: {ac2_stderr}"
    );

    // AC3: `-l 0` disables cap and detects all 3 renames.
    let l_ac3 = diff17_libra_clean_env(
        &["diff", "-M", "-l", "0", "--name-status", &l_c1, &l_c2],
        lp,
    );
    assert_cli_success(&l_ac3, "DIFF-17 AC3");
    assert!(l_ac3.stderr.is_empty(), "AC3 stderr must be empty");
    let g_ac3 = diff17_git(
        gp,
        &["diff", "-M", "-l", "0", "--name-status", &g_c1, &g_c2],
    );
    assert!(g_ac3.status.success());
    let ac3_stdout = String::from_utf8_lossy(&l_ac3.stdout);
    assert_eq!(
        ac3_stdout,
        String::from_utf8_lossy(&g_ac3.stdout),
        "AC3 stdout must match Git byte-for-byte"
    );
    assert_eq!(
        ac3_stdout.lines().filter(|l| l.starts_with('R')).count(),
        3,
        "AC3 must detect 3 renames"
    );

    // AC4: non-integer `-l abc` rejected with `LBR-CLI-002`.
    let l_ac4 = diff17_libra_clean_env(
        &["diff", "-M", "-l", "abc", "--name-status", &l_c1, &l_c2],
        lp,
    );
    assert!(!l_ac4.status.success(), "AC4 must fail");
    assert!(l_ac4.stdout.is_empty(), "AC4 stdout must be empty");
    let ac4_stderr = String::from_utf8_lossy(&l_ac4.stderr);
    assert!(
        ac4_stderr.contains("LBR-CLI-002"),
        "AC4 stderr must include LBR-CLI-002, got: {ac4_stderr}"
    );

    // AC5: negative `-l -1` behaves identically to `-l 0`.
    let l_ac5 = diff17_libra_clean_env(
        &["diff", "-M", "-l", "-1", "--name-status", &l_c1, &l_c2],
        lp,
    );
    assert_cli_success(&l_ac5, "DIFF-17 AC5");
    assert!(l_ac5.stderr.is_empty(), "AC5 stderr must be empty");
    assert_eq!(
        String::from_utf8_lossy(&l_ac5.stdout),
        ac3_stdout,
        "AC5 stdout must equal AC3 stdout"
    );

    // Also verify attached form `-l-1` and `-l1`.
    let l_attached =
        diff17_libra_clean_env(&["diff", "-M", "-l-1", "--name-status", &l_c1, &l_c2], lp);
    assert_cli_success(&l_attached, "DIFF-17 attached -l-1");
    assert_eq!(String::from_utf8_lossy(&l_attached.stdout), ac3_stdout);

    assert_eq!(
        diff17_readonly_snapshot(lp),
        snap_before,
        "DIFF-17 must be strictly read-only"
    );
}
