//! HF-14 / ADR-HF-14: remaining D15/D16 interactive flags fail closed.
//!
//! Guards:
//! - every `DECLINED_INTERACTIVE_FLAGS` row has a D15/D16 anchor
//! - `_compatibility.md` still defines those anchors
//! - each row has an integration spawn covering M-DECLINED X1–X5 / X7
//! - table-miss unknown flags stay `LBR-CLI-002` (X6)
//! - `--help` does not advertise the declined flags

#[path = "../helpers/gc14.rs"]
mod gc14;

use std::{fs, path::Path, process::Output};

use gc14::run_probe as run;
use libra::cli::DECLINED_INTERACTIVE_FLAGS;
use tempfile::tempdir;

fn run_at(args: &[&str], cwd: &Path) -> Output {
    gc14::repo_command(cwd, args)
        .output()
        .expect("run isolated Libra command")
}

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    let out = run_at(&["init"], repo);
    assert!(out.status.success(), "init: {:?}", out);
}

fn argv_for(entry: &libra::cli::DeclinedInteractiveFlag) -> Vec<&'static str> {
    let mut args = vec![entry.command];
    if let Some(nested) = entry.nested {
        args.push(nested);
    }
    args.push(entry.flags[0]);
    args
}

#[test]
fn declined_table_anchors_match_compatibility_docs() {
    let compat = include_str!("../../docs/development/commands/_compatibility.md");
    assert!(compat.contains("### D15：跨命令 patch mode"));
    assert!(compat.contains("### D16：交互式 rebase 和 todo 编辑"));
    assert!(
        DECLINED_INTERACTIVE_FLAGS
            .iter()
            .all(|entry| entry.docs_anchor == "D15" || entry.docs_anchor == "D16")
    );
    assert!(!DECLINED_INTERACTIVE_FLAGS.is_empty());
}

#[test]
fn declined_flags_are_unsupported_and_write_nothing() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    fs::write(repo.join("tracked.txt"), "v1\n").unwrap();
    assert!(run_at(&["add", "tracked.txt"], &repo).status.success());
    assert!(
        run_at(&["config", "user.name", "Tester"], &repo)
            .status
            .success()
    );
    assert!(
        run_at(&["config", "user.email", "t@example.com"], &repo)
            .status
            .success()
    );
    assert!(
        run_at(&["commit", "-m", "initial", "--no-verify"], &repo)
            .status
            .success()
    );
    fs::write(repo.join("tracked.txt"), "v2\n").unwrap();
    let before = run_at(&["status", "--porcelain"], &repo);
    let before_out = before.stdout.clone();

    for entry in DECLINED_INTERACTIVE_FLAGS {
        let args = argv_for(entry);
        let output = run_at(&args, &repo);
        assert_eq!(
            output.status.code(),
            Some(128),
            "{args:?} exit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("LBR-UNSUPPORTED-001"),
            "{args:?} code: {stderr}"
        );
        assert!(stderr.contains(entry.message), "{args:?} message: {stderr}");

        let json_args: Vec<&str> = std::iter::once("--json")
            .chain(args.iter().copied())
            .collect();
        let json = run_at(&json_args, &repo);
        assert_eq!(json.status.code(), Some(128), "{json_args:?}");
        let jerr = String::from_utf8_lossy(&json.stderr);
        assert!(
            jerr.contains("LBR-UNSUPPORTED-001"),
            "{json_args:?} envelope: {jerr}"
        );

        let after = run_at(&["status", "--porcelain"], &repo);
        assert_eq!(after.stdout, before_out, "{args:?} must write nothing");
    }
}

#[test]
fn table_miss_unknown_flag_stays_cli_invalid() {
    let output = run(&["add", "--bogus"]);
    assert_eq!(output.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "{stderr}");
    assert!(!stderr.contains("LBR-UNSUPPORTED-001"), "{stderr}");
}

#[test]
fn help_does_not_advertise_declined_flags() {
    for command in ["add", "commit", "restore", "checkout", "stash", "rebase"] {
        let output = run(&[command, "--help"]);
        assert!(
            output.status.success(),
            "{command} --help failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if command != "add" && command != "reset" && command != "checkout" {
            assert!(
                !text.contains("--auto-advance"),
                "{command} --help must not advertise --auto-advance"
            );
        }
        if command != "stash"
            && command != "add"
            && command != "commit"
            && command != "reset"
            && command != "restore"
            && command != "checkout"
        {
            assert!(
                !text.contains("--patch") && !text.contains(" -p,"),
                "{command} --help must not advertise -p/--patch: {text}"
            );
        }
        // HF-24 / ADR-HF-19 §7: rebase -i/--interactive is a public surface.
        // SAA-08: rebase -r/--rebase-merges is now supported.
        // CS-15a: commit -i/--include is Git's partial-commit include flag (not
        // --interactive). add -i remains declined (D15).
        if command == "rebase" {
            assert!(
                text.contains("--interactive") && text.contains(" -i,"),
                "rebase --help must advertise -i/--interactive after HF-24"
            );
            assert!(
                text.contains("--rebase-merges") && text.contains(" -r,"),
                "rebase --help must advertise -r/--rebase-merges after SAA-08"
            );
        } else if command == "commit" {
            assert!(
                text.contains("--interactive") && !text.contains("-i, --interactive"),
                "commit --help must advertise --interactive without stealing -i after CS-09"
            );
            assert!(
                text.contains("-i, --include"),
                "commit --help must advertise -i, --include after CS-15a"
            );
            assert!(
                text.contains("-p, --patch"),
                "commit --help must advertise -p, --patch after CS-15b"
            );
        } else {
            assert!(
                !text.contains("--interactive") && !text.contains(" -i,"),
                "{command} --help must not advertise -i/--interactive"
            );
        }
        if command != "rebase" {
            assert!(
                !text.contains("--rebase-merges"),
                "{command} --help must not advertise --rebase-merges"
            );
        }
    }
}
