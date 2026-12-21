//! Tests merge command scenarios including fast-forward handling and conflict reporting.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{fs, path::Path};

use git_internal::internal::object::commit::Commit;
use libra::{
    command::load_object,
    common_utils::parse_commit_msg,
    internal::{branch::Branch, head::Head},
    utils::test::ChangeDirGuard,
};
use serial_test::serial;

use super::{
    assert_cli_success, configure_identity_via_cli, create_committed_repo_via_cli, fixture_cache,
    init_repo_via_cli, parse_cli_error_stderr, parse_json_stdout, run_libra_command,
    run_libra_command_with_env, run_libra_command_with_stdin, run_libra_command_with_stdin_and_env,
};

mod auto_merge;
mod gpg_sign;
mod message_options;
mod quit;
mod signoff;

fn rev_full(repo: &Path, spec: &str) -> String {
    let out = run_libra_command(&["rev-parse", spec], repo);
    assert_cli_success(&out, spec);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn merge_base_abbrev7(repo: &Path, a: &str, b: &str) -> String {
    let out = run_libra_command(&["merge-base", a, b], repo);
    assert_cli_success(&out, "merge-base");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .chars()
        .take(7)
        .collect()
}

fn commit_file(repo: &Path, file: &str, content: &str, message: &str) {
    let path = repo.join(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("failed to create parent directory");
    }
    std::fs::write(path, content).expect("failed to write file");
    assert_cli_success(&run_libra_command(&["add", file], repo), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-verify"], repo),
        "commit file",
    );
}

fn commit_parents(repo: &Path) -> Vec<String> {
    let output = run_libra_command(&["cat-file", "-p", "HEAD"], repo);
    assert_cli_success(&output, "read HEAD commit");
    String::from_utf8(output.stdout)
        .expect("commit object is utf-8")
        .lines()
        .filter_map(|line| line.strip_prefix("parent ").map(str::to_string))
        .collect()
}

fn create_branch_commit(repo: &Path, branch: &str, file: &str, content: &str) -> String {
    assert_cli_success(
        &run_libra_command(&["branch", branch], repo),
        "create octopus branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", branch], repo),
        "checkout octopus branch",
    );
    commit_file(repo, file, content, &format!("commit {branch}"));
    let tip = head_commit(repo);
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo),
        "return to octopus main",
    );
    tip
}

fn merge_driver_repo(attribute: Option<&str>, default_driver: Option<&str>) -> tempfile::TempDir {
    merge_driver_repo_for_path("driver.txt", attribute, default_driver)
}

fn merge_driver_repo_for_path(
    file: &str,
    attribute: Option<&str>,
    default_driver: Option<&str>,
) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let file_path = root.join(file);
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent).expect("failed to create merge-driver parent");
    }
    std::fs::write(&file_path, "top\nbase\nbottom\n").expect("failed to write merge-driver base");
    let mut paths = vec![file];
    if let Some(attribute) = attribute {
        std::fs::write(root.join(".gitattributes"), format!("*.txt {attribute}\n"))
            .expect("failed to write merge attributes");
        paths.push(".gitattributes");
    }
    assert_cli_success(
        &run_libra_command(&["add", paths[0]], root),
        "add driver base",
    );
    if paths.len() == 2 {
        assert_cli_success(
            &run_libra_command(&["add", paths[1]], root),
            "add merge attributes",
        );
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "driver base", "--no-verify"], root),
        "commit driver base",
    );
    if let Some(driver) = default_driver {
        assert_cli_success(
            &run_libra_command(&["config", "merge.default", driver], root),
            "configure default merge driver",
        );
    }
    assert_cli_success(
        &run_libra_command(&["branch", "driver-side"], root),
        "create side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "driver-side"], root),
        "checkout side",
    );
    commit_file(root, file, "top\ntheirs\nbottom\n", "driver theirs");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    commit_file(root, file, "top\nours\nbottom\n", "driver ours");
    repo
}

#[cfg(unix)]
fn shell_quote_test(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn external_driver_fixture_command(root: &Path, mode: &str) -> (String, std::path::PathBuf) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/merge-driver.sh");
    let log = root.join(format!("driver-{mode}.log"));
    let command = format!(
        "sh {} {} {} %O %A %B %L %P %S %X %Y",
        shell_quote_test(&fixture.to_string_lossy()),
        shell_quote_test(mode),
        shell_quote_test(&log.to_string_lossy())
    );
    (command, log)
}

#[cfg(unix)]
fn configure_external_driver(root: &Path, mode: &str) -> std::path::PathBuf {
    let (command, log) = external_driver_fixture_command(root, mode);
    assert_cli_success(
        &run_libra_command(&["config", "merge.custom.driver", command.as_str()], root),
        "configure external merge driver",
    );
    log
}

#[test]
fn merge_driver_dispatches_builtin_attributes_and_defaults() {
    struct Case {
        attribute: Option<&'static str>,
        default_driver: Option<&'static str>,
        clean: bool,
        marker: bool,
        label: &'static str,
    }

    for case in [
        Case {
            attribute: Some("merge"),
            default_driver: None,
            clean: false,
            marker: true,
            label: "set means text",
        },
        Case {
            attribute: Some("merge=text"),
            default_driver: None,
            clean: false,
            marker: true,
            label: "named text",
        },
        Case {
            attribute: Some("-merge"),
            default_driver: None,
            clean: false,
            marker: false,
            label: "unset means binary",
        },
        Case {
            attribute: Some("merge=binary"),
            default_driver: None,
            clean: false,
            marker: false,
            label: "named binary",
        },
        Case {
            attribute: Some("merge=union"),
            default_driver: None,
            clean: true,
            marker: false,
            label: "named union",
        },
        Case {
            attribute: Some("merge=unknown"),
            default_driver: Some("union"),
            clean: false,
            marker: true,
            label: "unknown attribute falls back to text",
        },
        Case {
            attribute: None,
            default_driver: Some("union"),
            clean: true,
            marker: false,
            label: "configured default",
        },
        Case {
            attribute: None,
            default_driver: Some("unknown"),
            clean: false,
            marker: true,
            label: "unknown default falls back to text",
        },
        Case {
            attribute: None,
            default_driver: None,
            clean: false,
            marker: true,
            label: "implicit text default",
        },
    ] {
        let repo = merge_driver_repo(case.attribute, case.default_driver);
        let output = run_libra_command(&["merge", "driver-side", "--no-verify"], repo.path());
        assert_eq!(
            output.status.success(),
            case.clean,
            "{}: unexpected status {:?}: {}",
            case.label,
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let content = std::fs::read_to_string(repo.path().join("driver.txt"))
            .expect("failed to read merge-driver result");
        assert_eq!(
            content.contains("<<<<<<<"),
            case.marker,
            "{}: unexpected merge result: {content:?}",
            case.label
        );
        if case.clean {
            let ours = content.find("ours").expect("clean union must retain ours");
            let theirs = content
                .find("theirs")
                .expect("clean union must retain theirs");
            assert!(
                ours < theirs,
                "{}: union order must be ours then theirs",
                case.label
            );
        }
        if case
            .attribute
            .is_some_and(|value| value == "-merge" || value == "merge=binary")
        {
            assert_eq!(
                content, "top\nours\nbottom\n",
                "{}: binary keeps ours whole",
                case.label
            );
        }
    }
}

#[test]
fn merge_driver_union_binary_input_keeps_ours_without_markers() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    std::fs::write(root.join("driver.bin"), b"base\0bytes").unwrap();
    std::fs::write(root.join(".gitattributes"), "*.bin merge=union\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.bin", ".gitattributes"], root),
        "add union-binary base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "union-binary base", "--no-verify"], root),
        "commit union-binary base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "driver-side"], root),
        "create union-binary side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "driver-side"], root),
        "checkout union-binary side",
    );
    std::fs::write(root.join("driver.bin"), b"theirs\0bytes").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.bin"], root),
        "add union-binary theirs",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "union-binary theirs", "--no-verify"],
            root,
        ),
        "commit union-binary theirs",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout union-binary main",
    );
    std::fs::write(root.join("driver.bin"), b"ours\0bytes").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.bin"], root),
        "add union-binary ours",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "union-binary ours", "--no-verify"], root),
        "commit union-binary ours",
    );

    let output = run_libra_command(&["merge", "driver-side", "--no-verify"], root);
    assert!(
        !output.status.success(),
        "binary union fallback must conflict"
    );
    assert_eq!(
        std::fs::read(root.join("driver.bin")).unwrap(),
        b"ours\0bytes"
    );
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_clean_result_is_read_from_percent_a() {
    let repo = merge_driver_repo(Some("merge=custom"), None);
    let root = repo.path();
    let log = configure_external_driver(root, "clean");

    let output = run_libra_command(&["merge", "driver-side", "--no-verify"], root);
    assert_cli_success(&output, "external driver clean merge");
    assert_eq!(
        std::fs::read(root.join("driver.txt")).expect("read external merge result"),
        b"external result\n"
    );
    let invocation = std::fs::read_to_string(log).expect("read driver invocation");
    for expected in [
        "base=top\nbase\nbottom",
        "ours=top\nours\nbottom",
        "theirs=top\ntheirs\nbottom",
        "marker=7",
        "path=driver.txt",
        "ancestor=base",
        "ours-label=HEAD",
        "theirs-label=driver-side",
    ] {
        assert!(
            invocation.contains(expected),
            "missing {expected:?} in {invocation:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_conflict_result_survives_strategy_options_and_exit_128() {
    for (mode, option, expected) in [
        ("conflict", Some("ours"), b"external conflict\n".as_slice()),
        (
            "conflict128",
            Some("theirs"),
            b"external conflict 128\n".as_slice(),
        ),
    ] {
        let repo = merge_driver_repo(Some("merge=custom"), None);
        let root = repo.path();
        configure_external_driver(root, mode);
        let mut args = vec!["merge", "driver-side", "--no-verify"];
        if let Some(option) = option {
            args.extend(["-X", option]);
        }

        let output = run_libra_command(&args, root);
        assert_eq!(
            output.status.code(),
            Some(1),
            "external status {mode} remains a content conflict: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read(root.join("driver.txt")).expect("read external conflict"),
            expected,
            "-X must not replace an external driver's %A result"
        );
        let stages = run_libra_command(&["ls-files", "-s", "driver.txt"], root);
        assert_cli_success(&stages, "inspect conflict stages");
        let listing = String::from_utf8_lossy(&stages.stdout);
        for stage in [" 1\t", " 2\t", " 3\t"] {
            assert!(
                listing.contains(stage),
                "missing stage {stage:?}: {listing}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_accepts_an_empty_percent_a_result() {
    let repo = merge_driver_repo(Some("merge=custom"), None);
    let root = repo.path();
    configure_external_driver(root, "empty");

    let output = run_libra_command(&["merge", "driver-side", "--no-verify"], root);
    assert_cli_success(&output, "empty external result is a clean merge");
    assert_eq!(
        std::fs::metadata(root.join("driver.txt"))
            .expect("empty merged file")
            .len(),
        0
    );
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_result_survives_an_independent_add_add_mode_conflict() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    std::fs::write(root.join(".gitattributes"), "*.txt merge=custom\n")
        .expect("write external-driver attributes");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes"], root),
        "add external-driver attributes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "driver attributes", "--no-verify"], root),
        "commit external-driver attributes",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "driver-side"], root),
        "create driver side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "driver-side"], root),
        "checkout driver side",
    );
    std::fs::write(root.join("driver.txt"), "theirs\n").expect("write executable side");
    std::fs::set_permissions(
        root.join("driver.txt"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("make side executable");
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add executable side",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add executable", "--no-verify"], root),
        "commit executable side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    commit_file(root, "driver.txt", "ours\n", "add regular");
    configure_external_driver(root, "clean");

    let output = run_libra_command(&["merge", "driver-side", "--no-verify"], root);
    assert_eq!(
        output.status.code(),
        Some(1),
        "the independent mode conflict must remain unmerged: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(root.join("driver.txt")).expect("read mode-conflict result"),
        b"external result\n",
        "the external driver's clean content must survive the mode conflict"
    );
    let stages = run_libra_command(&["ls-files", "-s", "driver.txt"], root);
    assert_cli_success(&stages, "inspect mode-conflict stages");
    let listing = String::from_utf8_lossy(&stages.stdout);
    assert!(
        listing.contains("100644 ") && listing.contains(" 2\t"),
        "{listing}"
    );
    assert!(
        listing.contains("100755 ") && listing.contains(" 3\t"),
        "{listing}"
    );
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_sq_quotes_a_hostile_path_without_executing_it() {
    let file = "odd '$(touch PWNED)'.txt";
    let repo = merge_driver_repo_for_path(file, Some("merge=custom"), None);
    let root = repo.path();
    let log = configure_external_driver(root, "clean");

    let output = run_libra_command(&["merge", "driver-side", "--no-verify"], root);
    assert_cli_success(&output, "hostile-looking path is data, not shell code");
    assert_eq!(
        std::fs::read(root.join(file)).expect("merged hostile-looking path"),
        b"external result\n"
    );
    assert!(
        !root.join("PWNED").exists(),
        "path command substitution ran"
    );
    let invocation = std::fs::read_to_string(log).expect("driver path log");
    assert!(invocation.contains(&format!("path={file}")), "{invocation}");
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_protects_temporary_paths_under_a_hostile_worktree_name() {
    let parent = tempfile::tempdir().expect("hostile worktree parent");
    let root = parent.path().join("repo $(touch PWNED)");
    std::fs::create_dir(&root).expect("create hostile worktree path");
    init_repo_via_cli(&root);
    configure_identity_via_cli(&root);
    std::fs::write(root.join("seed.txt"), "seed\n").expect("write initial file");
    assert_cli_success(&run_libra_command(&["add", "seed.txt"], &root), "add seed");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "seed", "--no-verify"], &root),
        "commit seed",
    );
    std::fs::write(root.join("driver.txt"), "top\nbase\nbottom\n").expect("write driver base");
    std::fs::write(root.join(".gitattributes"), "*.txt merge=custom\n")
        .expect("write driver attribute");
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt", ".gitattributes"], &root),
        "add driver base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "driver base", "--no-verify"], &root),
        "commit driver base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "driver-side"], &root),
        "create side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "driver-side"], &root),
        "checkout side",
    );
    commit_file(&root, "driver.txt", "top\ntheirs\nbottom\n", "theirs");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], &root),
        "checkout main",
    );
    commit_file(&root, "driver.txt", "top\nours\nbottom\n", "ours");
    configure_external_driver(&root, "clean");

    let output = run_libra_command(&["merge", "driver-side", "--no-verify"], &root);
    assert_cli_success(&output, "external merge in hostile worktree path");
    assert_eq!(
        std::fs::read(root.join("driver.txt")).expect("read external result"),
        b"external result\n"
    );
    assert!(
        !root.join("PWNED").exists(),
        "temporary path executed shell code"
    );
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_reads_a_global_driver_for_the_configured_default() {
    let repo = merge_driver_repo(None, Some("custom"));
    let root = repo.path();
    let global = tempfile::tempdir().expect("isolated global config");
    let global_db = global.path().join("config.db");
    let (command, _) = external_driver_fixture_command(root, "clean");
    let global_db_value = global_db.to_string_lossy().into_owned();
    let configured = run_libra_command_with_stdin_and_env(
        &[
            "config",
            "--global",
            "Merge.custom.Driver",
            command.as_str(),
        ],
        root,
        "",
        &[("LIBRA_CONFIG_GLOBAL_DB", global_db_value.as_str())],
    );
    assert_cli_success(&configured, "configure global external driver");

    let output = run_libra_command_with_stdin_and_env(
        &["merge", "driver-side", "--no-verify"],
        root,
        "",
        &[("LIBRA_CONFIG_GLOBAL_DB", global_db_value.as_str())],
    );
    assert_cli_success(&output, "global default external driver");
    assert_eq!(
        std::fs::read(root.join("driver.txt")).expect("global driver result"),
        b"external result\n"
    );
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_errors_leave_head_index_and_worktree_unchanged() {
    for mode in ["error129", "signal"] {
        let repo = merge_driver_repo(Some("merge=custom"), None);
        let root = repo.path();
        let log = configure_external_driver(root, mode);
        let head_before = head_commit(root);
        let index_before = std::fs::read(root.join(".libra/index")).expect("read index");
        let worktree_before = std::fs::read(root.join("driver.txt")).expect("read worktree");

        let output = run_libra_command(&["merge", "driver-side", "--no-verify"], root);
        assert!(!output.status.success(), "{mode} must be fatal");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("external merge driver 'custom'"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("tests/fixtures/merge-driver.sh"),
            "the configured command leaked: {stderr}"
        );
        assert_eq!(head_commit(root), head_before);
        assert_eq!(
            std::fs::read(root.join(".libra/index")).expect("read unchanged index"),
            index_before
        );
        assert_eq!(
            std::fs::read(root.join("driver.txt")).expect("read unchanged worktree"),
            worktree_before
        );
        if mode == "signal" {
            let temp_root = std::fs::read_to_string(log.with_extension("log.temp-root"))
                .expect("signal fixture records its protected temp root");
            assert!(
                !Path::new(temp_root.trim()).exists(),
                "parent RAII must remove the interrupted driver's temporary directory"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_reports_an_unavailable_shell_without_leaking_the_command() {
    let repo = merge_driver_repo(Some("merge=custom"), None);
    let root = repo.path();
    configure_external_driver(root, "clean");
    let head_before = head_commit(root);
    let index_before = std::fs::read(root.join(".libra/index")).expect("read index");

    let output = run_libra_command_with_stdin_and_env(
        &["merge", "driver-side", "--no-verify"],
        root,
        "",
        &[("PATH", "/definitely-missing")],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("could not start"), "{stderr}");
    assert!(stderr.contains("merge.custom.driver"), "{stderr}");
    assert!(
        !stderr.contains("merge-driver.sh"),
        "command leaked: {stderr}"
    );
    assert_eq!(head_commit(root), head_before);
    assert_eq!(
        std::fs::read(root.join(".libra/index")).expect("unchanged index"),
        index_before
    );
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_uses_recursive_and_top_level_labels_without_strategy_override() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    std::fs::write(root.join("p.txt"), "0\n").expect("write root");
    assert_cli_success(&run_libra_command(&["add", "p.txt"], root), "add root");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], root),
        "commit root",
    );

    for (branch, content) in [("a", "a\n"), ("b", "b\n")] {
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], root),
            "checkout main",
        );
        assert_cli_success(
            &run_libra_command(&["branch", branch], root),
            "create branch",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", branch], root),
            "checkout branch",
        );
        commit_file(root, "p.txt", content, "side edit");
    }
    for (from, tip, other, resolution) in [("a", "x", "b", "x\n"), ("b", "y", "a", "y\n")] {
        assert_cli_success(
            &run_libra_command(&["checkout", from], root),
            "checkout side",
        );
        assert_cli_success(&run_libra_command(&["branch", tip], root), "create tip");
        assert_cli_success(&run_libra_command(&["checkout", tip], root), "checkout tip");
        assert_eq!(
            run_libra_command(&["merge", other], root).status.code(),
            Some(1)
        );
        std::fs::write(root.join("p.txt"), resolution).expect("resolve side merge");
        assert_cli_success(&run_libra_command(&["add", "p.txt"], root), "stage side");
        assert_cli_success(
            &run_libra_command(&["merge", "--continue", "--no-verify"], root),
            "finish side merge",
        );
    }

    assert_cli_success(
        &run_libra_command(&["checkout", "x"], root),
        "checkout final ours",
    );
    std::fs::write(root.join(".gitattributes"), "*.txt merge=custom\n")
        .expect("write external attribute");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes"], root),
        "add external attribute",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "external attribute", "--no-verify"], root),
        "commit external attribute",
    );
    let log = configure_external_driver(root, "conflict");

    let output = run_libra_command(&["merge", "y", "-X", "ours", "--no-verify"], root);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        std::fs::read(root.join("p.txt")).expect("external recursive result"),
        b"external conflict\n"
    );
    let invocations = std::fs::read_to_string(log).expect("recursive driver log");
    for expected in [
        "ancestor=merged common ancestors",
        "ours-label=Temporary merge branch 1",
        "theirs-label=Temporary merge branch 2",
        "ancestor=base",
        "ours-label=HEAD",
        "theirs-label=y",
    ] {
        assert!(
            invocations.contains(expected),
            "missing {expected:?}: {invocations}"
        );
    }
}

#[cfg(unix)]
#[test]
fn merge_ext_driver_caches_the_rename_conflict_replay() {
    let ours = "line1\nours\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let theirs = "line1\ntheirs\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let repo = create_rename_repo(Some(ours), theirs);
    let root = repo.path();
    std::fs::write(root.join(".gitattributes"), "*.txt merge=custom\n")
        .expect("write external attribute");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes"], root),
        "add external attribute",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "external attribute", "--no-verify"], root),
        "commit external attribute",
    );
    let log = configure_external_driver(root, "conflict");

    let output = run_libra_command(&["merge", "feature", "--no-verify"], root);
    assert_eq!(output.status.code(), Some(1));
    let invocations = std::fs::read_to_string(log).expect("rename driver log");
    assert_eq!(
        invocations.matches("mode=conflict").count(),
        1,
        "incremental conflict-state replay must reuse the external result: {invocations}"
    );
    assert_eq!(
        std::fs::read(root.join("new.txt")).expect("external rename result"),
        b"external conflict\n"
    );
}

#[test]
fn test_merge_cli_missing_branch_returns_error_1() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["merge", "no-such"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(stderr.contains("error: no-such - not something we can merge"));
}

#[test]
fn test_merge_json_fast_forward_outputs_summary() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );

    std::fs::write(temp_path.join("file.txt"), "Feature content").expect("failed to write file");
    assert_cli_success(&run_libra_command(&["add", "."], temp_path), "add file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "Add feature content", "--no-verify"],
            temp_path,
        ),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );

    let output = run_libra_command(&["--json", "merge", "feature"], temp_path);
    assert_cli_success(&output, "json merge feature");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "merge");
    assert_eq!(json["data"]["strategy"], "fast-forward");
    assert_eq!(json["data"]["up_to_date"], false);
    assert_eq!(json["data"]["files_changed"], 1);
    assert!(json["data"]["old_commit"].as_str().is_some());
    assert!(json["data"]["commit"].as_str().is_some());
    assert!(output.stderr.is_empty());
}

#[test]
fn test_merge_json_already_up_to_date_outputs_summary() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );

    let output = run_libra_command(&["--json", "merge", "feature"], temp_path);
    assert_cli_success(&output, "json merge up to date");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "merge");
    assert_eq!(json["data"]["strategy"], "already-up-to-date");
    assert_eq!(json["data"]["up_to_date"], true);
    assert_eq!(json["data"]["files_changed"], 0);
    assert!(json["data"]["old_commit"].as_str().is_some());
    assert!(json["data"]["commit"].is_null());
    assert!(output.stderr.is_empty());
}

#[test]
fn test_merge_machine_outputs_single_json_line() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );

    let output = run_libra_command(&["--machine", "merge", "feature"], temp_path);
    assert_cli_success(&output, "machine merge feature");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected one JSON line, got: {stdout}"
    );
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("expected JSON");
    assert_eq!(json["command"], "merge");
    assert_eq!(json["data"]["strategy"], "already-up-to-date");
    assert!(output.stderr.is_empty());
}

#[test]
fn test_merge_machine_fast_forward_outputs_single_json_line() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );

    std::fs::write(temp_path.join("file.txt"), "Feature content").expect("failed to write file");
    assert_cli_success(&run_libra_command(&["add", "."], temp_path), "add file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "Add feature content", "--no-verify"],
            temp_path,
        ),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );

    let output = run_libra_command(&["--machine", "merge", "feature"], temp_path);
    assert_cli_success(&output, "machine merge feature");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected one JSON line, got: {stdout}"
    );
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("expected JSON");
    assert_eq!(json["command"], "merge");
    assert_eq!(json["data"]["strategy"], "fast-forward");
    assert_eq!(json["data"]["up_to_date"], false);
    assert_eq!(json["data"]["files_changed"], 1);
    assert!(output.stderr.is_empty());
}

#[tokio::test]
/// Test fast-forward merge of local branches
async fn test_merge_fast_forward() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );

    // Commit changes on the feature branch
    std::fs::write(temp_path.join("file.txt"), "Feature content").expect("Failed to write file");
    assert_cli_success(&run_libra_command(&["add", "."], temp_path), "add file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "Add feature content", "--no-verify"],
            temp_path,
        ),
        "commit",
    );

    // Switch back to the main branch and perform fast-forward merge
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );

    let merge_output = run_libra_command(&["merge", "feature"], temp_path);
    assert!(
        merge_output.status.success(),
        "Fast-forward merge failed: {}",
        String::from_utf8_lossy(&merge_output.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
/// Test merging a remote branch
async fn test_merge_remote_branch() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );

    std::fs::write(temp_path.join("remote.txt"), "Remote content").expect("Failed to write file");
    assert_cli_success(&run_libra_command(&["add", "."], temp_path), "add file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "Add remote content", "--no-verify"],
            temp_path,
        ),
        "commit",
    );

    let _guard = ChangeDirGuard::new(temp_path);
    let feature_commit = Head::current_commit()
        .await
        .expect("feature branch should have a tip");
    Branch::update_branch("feature", &feature_commit.to_string(), Some("origin"))
        .await
        .unwrap();

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );

    let merge_output = run_libra_command(&["merge", "origin/feature"], temp_path);
    assert!(
        merge_output.status.success(),
        "Merge remote branch failed: {}",
        String::from_utf8_lossy(&merge_output.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
/// Test JSON output when merging a remote branch reference.
async fn test_merge_json_remote_branch_outputs_summary() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );

    std::fs::write(temp_path.join("remote.txt"), "Remote content").expect("Failed to write file");
    assert_cli_success(&run_libra_command(&["add", "."], temp_path), "add file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "Add remote content", "--no-verify"],
            temp_path,
        ),
        "commit",
    );

    let _guard = ChangeDirGuard::new(temp_path);
    let feature_commit = Head::current_commit()
        .await
        .expect("feature branch should have a tip");
    Branch::update_branch("feature", &feature_commit.to_string(), Some("origin"))
        .await
        .unwrap();

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );

    let output = run_libra_command(
        &["--json", "merge", "refs/remotes/origin/feature"],
        temp_path,
    );
    assert_cli_success(&output, "json merge remote branch");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "merge");
    assert_eq!(json["data"]["strategy"], "fast-forward");
    assert_eq!(json["data"]["up_to_date"], false);
    assert_eq!(json["data"]["files_changed"], 1);
    assert!(json["data"]["commit"].as_str().is_some());
    assert!(output.stderr.is_empty());
}

#[tokio::test]
#[serial(cwd)]
/// Test merging diverged branches with non-overlapping changes.
async fn test_merge_diverged_branch_creates_two_parent_commit() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    let output = run_libra_command(&["branch", "branch1"], temp_path);
    assert!(output.status.success(), "Failed to create branch1");

    let output = run_libra_command(&["checkout", "branch1"], temp_path);
    assert!(output.status.success(), "Failed to checkout branch1");

    commit_file(
        temp_path,
        "branch1.txt",
        "Branch1 content",
        "Add branch1 content",
    );

    let output = run_libra_command(&["checkout", "main"], temp_path);
    assert!(output.status.success(), "Failed to checkout main");

    let output = run_libra_command(&["branch", "branch2"], temp_path);
    assert!(output.status.success(), "Failed to create branch2");

    let output = run_libra_command(&["checkout", "branch2"], temp_path);
    assert!(output.status.success(), "Failed to checkout branch2");

    commit_file(
        temp_path,
        "branch2.txt",
        "Branch2 content",
        "Add branch2 content",
    );

    let output = run_libra_command(&["checkout", "branch1"], temp_path);
    assert!(output.status.success(), "Failed to checkout branch1");

    let merge_output = run_libra_command(&["merge", "branch2"], temp_path);
    assert_cli_success(&merge_output, "three-way merge");
    let stdout = String::from_utf8_lossy(&merge_output.stdout);
    assert!(
        stdout.contains("Merge made by the 'ort' strategy."),
        "merge should report its selected backend, stdout: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(temp_path.join("branch1.txt")).expect("read branch1"),
        "Branch1 content"
    );
    assert_eq!(
        std::fs::read_to_string(temp_path.join("branch2.txt")).expect("read branch2"),
        "Branch2 content"
    );

    let _guard = ChangeDirGuard::new(temp_path);
    let head = Head::current_commit()
        .await
        .expect("merge should create HEAD");
    let commit: Commit = load_object(&head).expect("load merge commit");
    assert_eq!(
        commit.parent_commit_ids.len(),
        2,
        "diverged merge should create a two-parent commit"
    );
    let (message, _) = parse_commit_msg(&commit.message);
    assert!(
        message.starts_with("Merge branch 'branch2'"),
        "merge commit must retain its generated message, got: {}",
        commit.message
    );
}

#[test]
fn merge_octopus_creates_a_multi_parent_commit_in_command_line_order() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = head_commit(root);
    let alpha = create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    let beta = create_branch_commit(root, "beta", "beta.txt", "beta\n");
    let gamma = create_branch_commit(root, "gamma", "gamma.txt", "gamma\n");

    let output = run_libra_command(&["merge", "alpha", "beta", "gamma", "--no-verify"], root);
    assert_cli_success(&output, "octopus merge");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("octopus"),
        "the successful strategy should be visible: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(commit_parents(root), vec![original, alpha, beta, gamma]);
    for file in ["alpha.txt", "beta.txt", "gamma.txt"] {
        assert!(root.join(file).is_file(), "{file} should be merged");
    }
}

#[test]
fn merge_octopus_verifies_every_target_before_mutation() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], root),
        "enable signing for the first octopus target",
    );
    let alpha = create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], root),
        "disable signing for the later octopus target",
    );
    let beta = create_branch_commit(root, "beta", "beta.txt", "beta\n");
    let head_before = head_commit(root);
    let index_before = run_libra_command(&["ls-files", "-s"], root).stdout;

    let output = run_libra_command(
        &[
            "merge",
            "--verify-signatures",
            "alpha",
            "beta",
            "--no-verify",
        ],
        root,
    );
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "{stderr}");
    assert!(
        stderr.contains(&format!("commit {beta} does not have a GPG signature")),
        "the signed first target {alpha} must not hide the unsigned later target: {stderr}"
    );
    assert_eq!(head_commit(root), head_before, "HEAD must not move");
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], root).stdout,
        index_before,
        "index must not move"
    );
    assert!(!root.join("alpha.txt").exists());
    assert!(!root.join("beta.txt").exists());
    assert!(!root.join(".libra/merge-state.json").exists());
    assert!(!root.join(".libra/merge-autostash.json").exists());
}

#[test]
fn merge_octopus_uses_the_hypothetical_merged_heads_as_each_rounds_base() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = head_commit(root);

    assert_cli_success(
        &run_libra_command(&["branch", "shared"], root),
        "create shared ancestor branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "shared"], root),
        "checkout shared ancestor branch",
    );
    commit_file(root, "f", "one\n", "add shared f");

    assert_cli_success(
        &run_libra_command(&["branch", "first"], root),
        "create first branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "first"], root),
        "checkout first branch",
    );
    commit_file(root, "first.txt", "first\n", "advance first");
    let first = head_commit(root);

    assert_cli_success(
        &run_libra_command(&["checkout", "shared"], root),
        "return to shared ancestor",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "target"], root),
        "create target branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "target"], root),
        "checkout target branch",
    );
    commit_file(root, "f", "two\n", "update shared f");
    let target = head_commit(root);

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "independent"], root),
        "create independent branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "independent"], root),
        "checkout independent branch",
    );
    commit_file(root, "f", "one\n", "independently add the same f");
    let independent = head_commit(root);
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to main for octopus",
    );

    // Git computes the final round's base between `target` and a
    // hypothetical merge of `first` + `independent`. That base is `shared`,
    // so `f=two` is a clean one-sided update. Treating the base as the common
    // ancestor of all three heads would incorrectly use `main` and report an
    // add/add conflict.
    let output = run_libra_command(
        &["merge", "first", "independent", "target", "--no-verify"],
        root,
    );
    assert_cli_success(&output, "octopus hypothetical-merge-base merge");
    assert_eq!(
        std::fs::read_to_string(root.join("f")).expect("read merged f"),
        "two\n"
    );
    assert_eq!(
        commit_parents(root),
        vec![original, first, independent, target]
    );
}

#[test]
fn merge_octopus_rejects_heads_without_one_global_common_ancestor() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = head_commit(root);
    let index_before = run_libra_command(&["ls-files", "-s"], root).stdout;

    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "second-root"], root),
        "create second root",
    );
    commit_file(root, "second.txt", "second\n", "second root");
    assert_cli_success(
        &run_libra_command(&["branch", "connected"], root),
        "create connected branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "connected"], root),
        "checkout connected branch",
    );
    commit_file(root, "connected.txt", "connected\n", "advance second root");
    let connected = head_commit(root);

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "bridge"], root),
        "create bridge branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "bridge"], root),
        "checkout bridge branch",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "merge",
                "--allow-unrelated-histories",
                "second-root",
                "--no-verify",
            ],
            root,
        ),
        "create a bridge commit between the roots",
    );
    let bridge = head_commit(root);
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to original root",
    );

    // `bridge` shares the original root with HEAD and the second root with
    // `connected`, so a merely sequential base check can merge both. Git's
    // octopus entry gate instead requires one common ancestor across HEAD and
    // every target, which this graph deliberately lacks.
    let output = run_libra_command(&["merge", "bridge", "connected", "--no-verify"], root);
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("refusing to merge unrelated histories"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(head_commit(root), original);
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], root).stdout,
        index_before
    );
    assert!(!root.join("second.txt").exists());
    assert!(!root.join("connected.txt").exists());
    assert!(!root.join(".libra/merge-state.json").exists());

    let allowed = run_libra_command(
        &[
            "merge",
            "--allow-unrelated-histories",
            "bridge",
            "connected",
            "--no-verify",
        ],
        root,
    );
    assert_cli_success(&allowed, "explicitly allowed chain-connected octopus");
    assert_eq!(commit_parents(root), vec![original, bridge, connected]);
    assert!(root.join("second.txt").is_file());
    assert!(root.join("connected.txt").is_file());
}

#[test]
fn merge_octopus_ours_strategy_records_all_parents_and_keeps_head_tree() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = head_commit(root);
    let alpha = create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    let beta = create_branch_commit(root, "beta", "beta.txt", "beta\n");

    let output = run_libra_command(
        &["merge", "-s", "ours", "alpha", "beta", "--no-verify"],
        root,
    );
    assert_cli_success(&output, "octopus ours merge");
    assert_eq!(commit_parents(root), vec![original, alpha, beta]);
    assert!(!root.join("alpha.txt").exists());
    assert!(!root.join("beta.txt").exists());
}

#[test]
fn merge_octopus_conflict_is_atomic() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    commit_file(root, "shared.txt", "base\n", "octopus base");
    create_branch_commit(root, "alpha", "shared.txt", "alpha\n");
    create_branch_commit(root, "beta", "shared.txt", "beta\n");
    let head_before = head_commit(root);
    let index_before = run_libra_command(&["ls-files", "-s"], root).stdout;
    let worktree_before = std::fs::read(root.join("shared.txt")).expect("read base worktree");

    let output = run_libra_command(&["merge", "alpha", "beta", "--no-verify"], root);
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "{stderr}");
    assert!(
        stderr.contains("Should not be doing an octopus"),
        "{stderr}"
    );
    assert_eq!(head_commit(root), head_before, "HEAD must not move");
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], root).stdout,
        index_before,
        "index must stay byte-identical"
    );
    assert_eq!(
        std::fs::read(root.join("shared.txt")).expect("read worktree after refusal"),
        worktree_before,
        "worktree must stay byte-identical"
    );
    assert!(
        !root.join(".libra/merge-state.json").exists(),
        "an octopus conflict is not hand-resolvable state"
    );
}

#[test]
fn merge_octopus_dry_run_reports_conflict_without_writes() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    commit_file(root, "shared.txt", "base\n", "octopus base");
    create_branch_commit(root, "alpha", "shared.txt", "alpha\n");
    create_branch_commit(root, "beta", "shared.txt", "beta\n");
    let head_before = head_commit(root);
    let index_before = run_libra_command(&["ls-files", "-s"], root).stdout;

    let output = run_libra_command(&["merge", "--dry-run", "alpha", "beta"], root);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Would conflict in: shared.txt"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(head_commit(root), head_before);
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], root).stdout,
        index_before
    );
    assert_eq!(
        std::fs::read_to_string(root.join("shared.txt")).expect("read dry-run worktree"),
        "base\n"
    );
}

#[test]
fn merge_octopus_autostash_restores_local_changes_after_success() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    commit_file(root, "local.txt", "base\n", "local base");
    create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    create_branch_commit(root, "beta", "beta.txt", "beta\n");
    std::fs::write(root.join("local.txt"), "dirty\n").expect("write dirty tracked file");

    let output = run_libra_command(
        &["merge", "--autostash", "alpha", "beta", "--no-verify"],
        root,
    );
    assert_cli_success(&output, "octopus --autostash");
    assert_eq!(
        std::fs::read_to_string(root.join("local.txt")).expect("read restored local file"),
        "dirty\n"
    );
    assert!(root.join("alpha.txt").is_file());
    assert!(root.join("beta.txt").is_file());
    assert!(!root.join(".libra/merge-autostash.json").exists());
}

#[test]
fn merge_octopus_autostash_restores_local_changes_after_preflight_failure() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    commit_file(root, "local.txt", "base\n", "local base");
    create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    create_branch_commit(root, "beta", "collision.txt", "target\n");
    let head_before = head_commit(root);
    let index_before = run_libra_command(&["ls-files", "-s"], root).stdout;
    std::fs::write(root.join("local.txt"), "dirty\n").expect("write dirty tracked file");
    std::fs::write(root.join("collision.txt"), "untracked\n").expect("write untracked collision");

    let output = run_libra_command(
        &["merge", "--autostash", "alpha", "beta", "--no-verify"],
        root,
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("untracked working tree file"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(head_commit(root), head_before, "HEAD must not move");
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], root).stdout,
        index_before,
        "index must not move"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("local.txt")).expect("read restored dirty file"),
        "dirty\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("collision.txt")).expect("read untracked file"),
        "untracked\n"
    );
    assert!(!root.join("alpha.txt").exists());
    assert!(!root.join(".libra/merge-autostash.json").exists());
}

#[test]
fn merge_octopus_drops_redundant_heads_but_never_fast_forwards() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = head_commit(root);
    assert_cli_success(
        &run_libra_command(&["branch", "ancestor"], root),
        "create ancestor",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "ancestor"], root),
        "checkout ancestor",
    );
    commit_file(root, "first.txt", "first\n", "first");
    let redundant = head_commit(root);
    assert_cli_success(
        &run_libra_command(&["branch", "descendant"], root),
        "create descendant",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "descendant"], root),
        "checkout descendant",
    );
    commit_file(root, "second.txt", "second\n", "second");
    let descendant = head_commit(root);
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to main",
    );

    let output = run_libra_command(
        &[
            "merge",
            "--no-commit",
            "ancestor",
            "descendant",
            "--no-verify",
        ],
        root,
    );
    assert_cli_success(&output, "octopus redundant head no-commit merge");
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join(".libra/merge-state.json")).expect("read reduced octopus state"),
    )
    .expect("parse reduced octopus state");
    assert_eq!(state["targets"], serde_json::json!([descendant]));
    assert_eq!(state["target_refs"], serde_json::json!(["descendant"]));
    assert_eq!(state["target"], descendant);
    assert_eq!(state["target_ref"], "descendant");
    let continued = run_libra_command(&["--json", "merge", "--continue", "--no-verify"], root);
    assert_cli_success(&continued, "continue reduced octopus merge");
    assert_eq!(
        parse_json_stdout(&continued)["data"]["strategy"],
        "octopus",
        "continued multi-head state must retain its strategy"
    );
    assert_ne!(
        head_commit(root),
        descendant,
        "octopus must not fast-forward"
    );
    assert_eq!(
        commit_parents(root),
        vec![original, descendant],
        "the ancestor target {redundant} is redundant"
    );
}

#[test]
fn merge_octopus_reports_already_up_to_date_when_every_head_is_reachable() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "old-a"], root), "old-a");
    assert_cli_success(&run_libra_command(&["branch", "old-b"], root), "old-b");
    commit_file(root, "new.txt", "new\n", "advance main");
    let before = head_commit(root);

    let output = run_libra_command(&["merge", "old-a", "old-b"], root);
    assert_cli_success(&output, "up-to-date octopus");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Already up to date."),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(head_commit(root), before);
}

#[test]
fn merge_octopus_ff_only_refuses_without_mutation() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    create_branch_commit(root, "beta", "beta.txt", "beta\n");
    let before = head_commit(root);

    let output = run_libra_command(&["merge", "--ff-only", "alpha", "beta"], root);
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Not possible to fast-forward"), "{stderr}");
    assert!(
        stderr.contains("Diverging branches can't be fast-forwarded"),
        "{stderr}"
    );
    assert_eq!(head_commit(root), before);
    assert!(!root.join("alpha.txt").exists());
    assert!(!root.join("beta.txt").exists());
}

#[test]
fn merge_octopus_no_commit_records_all_targets_and_abort_restores() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let alpha = create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    let beta = create_branch_commit(root, "beta", "beta.txt", "beta\n");
    let before = head_commit(root);

    let output = run_libra_command(
        &["merge", "--no-commit", "alpha", "beta", "--no-verify"],
        root,
    );
    assert_cli_success(&output, "octopus --no-commit");
    assert_eq!(head_commit(root), before);
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join(".libra/merge-state.json")).expect("read octopus state"),
    )
    .expect("parse octopus state");
    assert_eq!(state["targets"], serde_json::json!([alpha, beta]));
    assert_eq!(state["target_refs"], serde_json::json!(["alpha", "beta"]));
    assert_eq!(state["target"], alpha);
    assert_eq!(state["target_ref"], "alpha, beta");

    assert_cli_success(
        &run_libra_command(&["merge", "--abort"], root),
        "abort octopus --no-commit",
    );
    assert_eq!(head_commit(root), before);
    assert!(!root.join("alpha.txt").exists());
    assert!(!root.join("beta.txt").exists());
    assert!(!root.join(".libra/merge-state.json").exists());
}

#[test]
fn merge_octopus_no_commit_continues_with_every_parent() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = head_commit(root);
    let alpha = create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    let beta = create_branch_commit(root, "beta", "beta.txt", "beta\n");

    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-commit", "alpha", "beta", "--no-verify"],
            root,
        ),
        "octopus --no-commit",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue", "--no-verify"], root),
        "continue octopus",
    );
    assert_eq!(commit_parents(root), vec![original, alpha, beta]);
}

#[test]
fn test_merge_custom_message_via_dash_m() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();

    assert!(
        run_libra_command(&["checkout", "-b", "feat"], p)
            .status
            .success(),
        "create+checkout feat"
    );
    commit_file(p, "feat.txt", "feat content", "feat commit");
    assert!(
        run_libra_command(&["checkout", "main"], p).status.success(),
        "checkout main"
    );
    commit_file(p, "main.txt", "main content", "main commit");

    let merge = run_libra_command(&["merge", "-m", "MY CUSTOM MERGE MSG", "feat"], p);
    assert_cli_success(&merge, "merge -m custom feat");

    // The merge commit (HEAD) should carry the custom subject.
    let log = run_libra_command(&["log", "-n", "1", "--pretty=%s"], p);
    assert_cli_success(&log, "log -n 1 --pretty=%s");
    let subject = String::from_utf8_lossy(&log.stdout);
    assert!(
        subject.contains("MY CUSTOM MERGE MSG"),
        "merge commit subject should be the -m message, got: {subject}"
    );
}

#[test]
fn test_merge_squash_stages_without_committing() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert!(
        run_libra_command(&["checkout", "-b", "feat"], p)
            .status
            .success(),
        "checkout -b feat"
    );
    commit_file(p, "feat.txt", "feat content", "feat commit");
    assert!(
        run_libra_command(&["checkout", "main"], p).status.success(),
        "checkout main"
    );
    commit_file(p, "main.txt", "main content", "main commit");

    let before = run_libra_command(&["rev-parse", "HEAD"], p);
    let before_head = String::from_utf8_lossy(&before.stdout).trim().to_string();

    let merge = run_libra_command(&["merge", "--squash", "feat"], p);
    assert_cli_success(&merge, "merge --squash feat");
    let merge_out = String::from_utf8_lossy(&merge.stdout);
    assert!(
        merge_out.contains("Squash commit"),
        "expected squash message, got: {merge_out}"
    );

    // --squash must NOT move HEAD, but the merged file must be in the worktree.
    let after = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        before_head,
        "--squash must not move HEAD"
    );
    assert!(
        p.join("feat.txt").exists(),
        "merged file should be staged into the worktree"
    );

    // The staged result is finalized with a normal commit, which advances HEAD.
    let commit = run_libra_command(&["commit", "-m", "squashed merge", "--no-verify"], p);
    assert_cli_success(&commit, "commit after squash");
    let final_head = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_ne!(
        String::from_utf8_lossy(&final_head.stdout).trim(),
        before_head,
        "HEAD should advance after committing the squashed result"
    );
}

#[test]
fn test_merge_no_commit_then_continue() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert!(
        run_libra_command(&["checkout", "-b", "feat"], p)
            .status
            .success(),
        "checkout -b feat"
    );
    commit_file(p, "feat.txt", "feat content", "feat commit");
    assert!(
        run_libra_command(&["checkout", "main"], p).status.success(),
        "checkout main"
    );
    commit_file(p, "main.txt", "main content", "main commit");

    let before = run_libra_command(&["rev-parse", "HEAD"], p);
    let before_head = String::from_utf8_lossy(&before.stdout).trim().to_string();

    // --no-commit stages the merge but does not move HEAD.
    let merge = run_libra_command(&["merge", "--no-commit", "feat"], p);
    assert_cli_success(&merge, "merge --no-commit feat");
    assert!(
        String::from_utf8_lossy(&merge.stdout).contains("stopped before committing"),
        "expected the no-commit message, got: {}",
        String::from_utf8_lossy(&merge.stdout)
    );
    let mid = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_eq!(
        String::from_utf8_lossy(&mid.stdout).trim(),
        before_head,
        "--no-commit must not move HEAD"
    );
    assert!(
        p.join("feat.txt").exists(),
        "merged file should be staged into the worktree"
    );

    // merge --continue finalizes the two-parent commit and advances HEAD.
    let cont = run_libra_command(&["merge", "--continue"], p);
    assert_cli_success(&cont, "merge --continue");
    let after = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_ne!(
        String::from_utf8_lossy(&after.stdout).trim(),
        before_head,
        "HEAD should advance after merge --continue"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_merge_same_file_non_overlapping_edits_merges_without_conflict() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    commit_file(
        temp_path,
        "tracked.txt",
        "line 1\nline 2\nline 3\nline 4\nline 5\n",
        "Prepare shared merge fixture",
    );

    let output = run_libra_command(&["branch", "feature"], temp_path);
    assert_cli_success(&output, "create feature");

    let output = run_libra_command(&["checkout", "feature"], temp_path);
    assert_cli_success(&output, "checkout feature");

    commit_file(
        temp_path,
        "tracked.txt",
        "line 1\nline 2\nline 3\nline 4\nline 5 from feature\n",
        "Edit last line on feature",
    );

    let output = run_libra_command(&["checkout", "main"], temp_path);
    assert_cli_success(&output, "checkout main");

    commit_file(
        temp_path,
        "tracked.txt",
        "line 1 from main\nline 2\nline 3\nline 4\nline 5\n",
        "Edit first line on main",
    );

    let merge_output = run_libra_command(&["merge", "feature"], temp_path);
    assert_cli_success(&merge_output, "non-overlapping same-file merge");

    let merged = std::fs::read_to_string(temp_path.join("tracked.txt")).expect("read merged file");
    assert_eq!(
        merged, "line 1 from main\nline 2\nline 3\nline 4\nline 5 from feature\n",
        "non-overlapping same-file edits should merge without conflict markers"
    );
    assert!(
        !merged.contains("<<<<<<<") && !merged.contains("=======") && !merged.contains(">>>>>>>"),
        "clean same-file merge must not leave conflict markers: {merged}"
    );
    assert!(
        !temp_path.join(".libra").join("merge-state.json").exists(),
        "clean same-file merge must not leave merge state"
    );

    let _guard = ChangeDirGuard::new(temp_path);
    let head = Head::current_commit()
        .await
        .expect("merge should create HEAD");
    let commit: Commit = load_object(&head).expect("load merge commit");
    assert_eq!(
        commit.parent_commit_ids.len(),
        2,
        "clean same-file merge should create a two-parent commit"
    );
}

#[test]
fn test_merge_diverged_nested_directory_file_survives_three_way() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(
        temp_path,
        "nested/feature.txt",
        "feature nested\n",
        "feature nested",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");

    let output = run_libra_command(&["merge", "feature"], temp_path);
    assert_cli_success(&output, "nested three-way merge");
    assert_eq!(
        std::fs::read_to_string(temp_path.join("nested").join("feature.txt"))
            .expect("read nested feature file"),
        "feature nested\n"
    );
}

#[test]
/// Test JSON envelope for a clean three-way merge.
fn test_merge_json_diverged_branch_outputs_three_way_summary() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    let output = run_libra_command(&["branch", "branch1"], temp_path);
    assert!(output.status.success(), "Failed to create branch1");

    let output = run_libra_command(&["checkout", "branch1"], temp_path);
    assert!(output.status.success(), "Failed to checkout branch1");

    commit_file(
        temp_path,
        "branch1.txt",
        "Branch1 content",
        "Add branch1 content",
    );

    let output = run_libra_command(&["checkout", "main"], temp_path);
    assert!(output.status.success(), "Failed to checkout main");

    let output = run_libra_command(&["branch", "branch2"], temp_path);
    assert!(output.status.success(), "Failed to create branch2");

    let output = run_libra_command(&["checkout", "branch2"], temp_path);
    assert!(output.status.success(), "Failed to checkout branch2");

    commit_file(
        temp_path,
        "branch2.txt",
        "Branch2 content",
        "Add branch2 content",
    );

    let output = run_libra_command(&["checkout", "branch1"], temp_path);
    assert!(output.status.success(), "Failed to checkout branch1");

    let merge_output = run_libra_command(&["--json", "merge", "branch2"], temp_path);
    assert_cli_success(&merge_output, "json three-way merge");
    assert!(merge_output.stderr.is_empty());
    let json = parse_json_stdout(&merge_output);
    assert_eq!(json["command"], "merge");
    assert_eq!(json["data"]["strategy"], "three-way");
    assert_eq!(json["data"]["up_to_date"], false);
    assert_eq!(
        json["data"]["parents"].as_array().expect("parents").len(),
        2
    );
    assert!(
        json["data"]["commit"].as_str().is_some(),
        "json should report the merge commit: {json}"
    );
}

#[test]
fn test_merge_conflict_writes_markers_status_hints_and_abort_restores() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(
        temp_path,
        "tracked.txt",
        "feature change\n",
        "feature change",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "tracked.txt", "main change\n", "main change");

    let output = run_libra_command(&["merge", "feature"], temp_path);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(stderr.contains("merge has conflicts in tracked.txt"));
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint.contains("libra merge --continue")),
        "conflict error should hint continue: {:?}",
        report.hints
    );

    let conflicted = std::fs::read_to_string(temp_path.join("tracked.txt")).expect("read conflict");
    assert!(conflicted.contains("<<<<<<< HEAD"), "{conflicted}");
    assert!(conflicted.contains("======="), "{conflicted}");
    assert!(conflicted.contains(">>>>>>>"), "{conflicted}");

    let status = run_libra_command(&["status"], temp_path);
    assert_cli_success(&status, "status during merge");
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_stdout.contains("You are in the middle of a merge with 'feature'."),
        "status should mention merge state, stdout: {status_stdout}"
    );
    assert!(status_stdout.contains("libra merge --continue"));
    assert!(status_stdout.contains("libra merge --abort"));

    let abort = run_libra_command(&["merge", "--abort"], temp_path);
    assert_cli_success(&abort, "merge abort");
    assert_eq!(
        std::fs::read_to_string(temp_path.join("tracked.txt")).expect("read restored file"),
        "main change\n"
    );
    assert!(
        !temp_path.join(".libra").join("merge-state.json").exists(),
        "abort should remove merge state"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_merge_continue_after_resolving_conflict_creates_two_parent_commit() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(
        temp_path,
        "tracked.txt",
        "feature change\n",
        "feature change",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "tracked.txt", "main change\n", "main change");

    let output = run_libra_command(&["merge", "feature"], temp_path);
    assert_eq!(output.status.code(), Some(1));

    std::fs::write(temp_path.join("tracked.txt"), "resolved change\n").expect("write resolution");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], temp_path),
        "stage resolution",
    );
    let status = run_libra_command(&["status"], temp_path);
    assert_cli_success(&status, "status after staged resolution");
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_stdout.contains("all conflicts fixed"),
        "status should acknowledge staged conflict resolution, stdout: {status_stdout}"
    );
    let continued = run_libra_command(&["merge", "--continue"], temp_path);
    assert_cli_success(&continued, "merge continue");
    let stdout = String::from_utf8_lossy(&continued.stdout);
    assert!(stdout.contains("Merge completed."), "stdout: {stdout}");

    let _guard = ChangeDirGuard::new(temp_path);
    let head = Head::current_commit()
        .await
        .expect("merge continue should create HEAD");
    let commit: Commit = load_object(&head).expect("load continued merge commit");
    assert_eq!(commit.parent_commit_ids.len(), 2);
    let (message, _) = parse_commit_msg(&commit.message);
    assert!(
        message.starts_with("Merge branch 'feature'"),
        "merge --continue must retain its generated message, got: {}",
        commit.message
    );
    assert_eq!(
        std::fs::read_to_string(temp_path.join("tracked.txt")).expect("read resolved file"),
        "resolved change\n"
    );
    assert!(!temp_path.join(".libra").join("merge-state.json").exists());
}

#[test]
fn test_merge_continue_refuses_unstaged_resolution_edits() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(
        temp_path,
        "tracked.txt",
        "feature change\n",
        "feature change",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "tracked.txt", "main change\n", "main change");

    let output = run_libra_command(&["merge", "feature"], temp_path);
    assert_eq!(output.status.code(), Some(1));

    std::fs::write(temp_path.join("tracked.txt"), "staged resolution\n").expect("write resolution");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], temp_path),
        "stage resolution",
    );
    std::fs::write(temp_path.join("tracked.txt"), "unstaged follow-up\n")
        .expect("write unstaged follow-up");

    let continued = run_libra_command(&["merge", "--continue"], temp_path);
    let (_stderr, report) = parse_cli_error_stderr(&continued.stderr);
    assert_eq!(continued.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(report.message.contains("uncommitted changes"));
    assert_eq!(
        std::fs::read_to_string(temp_path.join("tracked.txt")).expect("read follow-up"),
        "unstaged follow-up\n"
    );
}

#[test]
fn test_merge_dirty_worktree_refuses_before_state() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "tracked.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");
    std::fs::write(temp_path.join("tracked.txt"), "dirty\n").expect("write dirty file");

    let output = run_libra_command(&["merge", "feature"], temp_path);
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "dirty refusal must not dump status to stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        report
            .message
            .contains("Your local changes to the following files would be overwritten by merge:")
            && report.message.contains("tracked.txt"),
        "unexpected refusal message: {}",
        report.message
    );
    assert!(
        !temp_path.join(".libra").join("merge-state.json").exists(),
        "dirty refusal should not create merge state"
    );
}

#[test]
fn test_merge_untracked_overwrite_refuses_before_head_update() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(
        temp_path,
        "clobber.txt",
        "from feature\n",
        "feature clobber",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    std::fs::write(temp_path.join("clobber.txt"), "untracked local\n")
        .expect("write untracked clobber");

    let output = run_libra_command(&["merge", "feature"], temp_path);
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        report
            .message
            .contains("untracked working tree file would be overwritten"),
        "message: {}",
        report.message
    );
    assert_eq!(
        std::fs::read_to_string(temp_path.join("clobber.txt")).expect("read untracked file"),
        "untracked local\n"
    );
    assert!(!temp_path.join(".libra").join("merge-state.json").exists());
}

/// `libra merge --help` surfaces the EXAMPLES banner so users see the
/// supported fast-forward / remote-ref / JSON forms before hitting the
/// `MergeNonFastForward` runtime error. Cross-cutting `--help` EXAMPLES
/// rollout per `docs/development/commands/_general.md` item B.
#[test]
fn test_merge_help_lists_examples_banner() {
    let repo = tempfile::tempdir().expect("tempdir for merge --help");
    let output = run_libra_command(&["merge", "--help"], repo.path());
    assert!(
        output.status.success(),
        "merge --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "merge --help should include EXAMPLES banner, stdout: {stdout}"
    );
    assert!(
        stdout.contains("NOTES:"),
        "merge --help should call out the Not possible to fast-forward limitation, stdout: {stdout}"
    );
    for invocation in [
        "libra merge feature-x",
        "libra merge origin/main",
        "libra merge --json",
    ] {
        assert!(
            stdout.contains(invocation),
            "merge --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

#[test]
fn test_merge_no_edit_accepts_default_message() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");

    // `--no-edit` accepts the auto-generated merge message without an editor;
    // that is Libra's default unless the user explicitly passes `--edit`.
    let output = run_libra_command(&["merge", "feature", "--no-edit"], temp_path);
    assert_cli_success(&output, "merge feature --no-edit");
    let log = run_libra_command(&["log", "--oneline", "-n", "1"], temp_path);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("Merge branch 'feature'"),
        "merge commit landed with the default message: {:?}",
        String::from_utf8_lossy(&log.stdout)
    );
}

#[test]
fn test_merge_no_stat_short_n_and_long_are_accepted() {
    // `-n`/`--no-stat` suppress Git's post-merge diffstat. Libra's merge never
    // prints a diffstat, so both are accepted no-ops that produce a normal merge.
    for flag in ["-n", "--no-stat"] {
        let temp_repo = create_committed_repo_via_cli();
        let temp_path = temp_repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], temp_path),
            "create feature",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], temp_path),
            "checkout feature",
        );
        commit_file(temp_path, "feature.txt", "feature\n", "feature change");
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], temp_path),
            "checkout main",
        );
        commit_file(temp_path, "main.txt", "main\n", "main change");

        let output = run_libra_command(&["merge", "feature", flag], temp_path);
        assert_cli_success(&output, &format!("merge feature {flag}"));
        // No diffstat is printed (Libra never shows one); the merge still happens.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains(" | ")
                && !stdout.contains("file changed")
                && !stdout.contains("files changed"),
            "merge {flag} prints no diffstat: {stdout}"
        );
        let log = run_libra_command(&["log", "--oneline", "-n", "1"], temp_path);
        assert!(
            String::from_utf8_lossy(&log.stdout)
                .to_lowercase()
                .contains("merge"),
            "merge {flag} created a merge commit"
        );
    }
}

#[test]
fn test_merge_no_progress_is_accepted_noop() {
    // `--no-progress` suppresses a progress meter. Libra's merge never renders
    // one, so it is an accepted no-op that produces a normal merge.
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");

    let output = run_libra_command(&["merge", "feature", "--no-progress"], temp_path);
    assert_cli_success(&output, "merge feature --no-progress");
    let log = run_libra_command(&["log", "--oneline", "-n", "1"], temp_path);
    assert!(
        String::from_utf8_lossy(&log.stdout)
            .to_lowercase()
            .contains("merge"),
        "merge --no-progress created a merge commit"
    );
}

#[test]
fn test_merge_no_verify_signatures_is_accepted_noop() {
    // `--no-verify-signatures` skips GPG signature verification of the merged
    // commits. Libra's merge never verifies signatures, so it is an accepted
    // no-op that produces a normal merge.
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");

    let output = run_libra_command(&["merge", "feature", "--no-verify-signatures"], temp_path);
    assert_cli_success(&output, "merge feature --no-verify-signatures");
    let log = run_libra_command(&["log", "--oneline", "-n", "1"], temp_path);
    assert!(
        String::from_utf8_lossy(&log.stdout)
            .to_lowercase()
            .contains("merge"),
        "merge --no-verify-signatures created a merge commit"
    );
}

#[test]
fn test_merge_no_rerere_autoupdate_is_accepted_noop() {
    // `--no-rerere-autoupdate` skips updating the rerere index. Libra has no
    // rerere, so it is an accepted no-op that produces a normal merge.
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");

    let output = run_libra_command(&["merge", "feature", "--no-rerere-autoupdate"], temp_path);
    assert_cli_success(&output, "merge feature --no-rerere-autoupdate");
    let log = run_libra_command(&["log", "--oneline", "-n", "1"], temp_path);
    assert!(
        String::from_utf8_lossy(&log.stdout)
            .to_lowercase()
            .contains("merge"),
        "merge --no-rerere-autoupdate created a merge commit"
    );
}

#[test]
fn test_merge_no_gpg_sign_is_accepted_noop() {
    // `--no-gpg-sign` skips signing the merge commit. It still produces a normal
    // merge when no signing policy would otherwise apply.
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "main.txt", "main\n", "main change");

    let output = run_libra_command(&["merge", "feature", "--no-gpg-sign"], temp_path);
    assert_cli_success(&output, "merge feature --no-gpg-sign");
    let log = run_libra_command(&["log", "--oneline", "-n", "1"], temp_path);
    assert!(
        String::from_utf8_lossy(&log.stdout)
            .to_lowercase()
            .contains("merge"),
        "merge --no-gpg-sign created a merge commit"
    );
}

#[test]
fn test_merge_stat_prints_diffstat_for_three_way() {
    // `--stat` prints a diffstat of what the merge brought in. Three-way setup:
    // feature.txt on `feature`, main.txt on `main`, so merging `feature` adds
    // feature.txt relative to the pre-merge main tip.
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(p, "feature.txt", "feature line\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file(p, "main.txt", "main line\n", "main change");

    let out = run_libra_command(&["merge", "--stat", "feature"], p);
    assert_cli_success(&out, "merge --stat feature");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("feature.txt"),
        "diffstat must name the merged-in file: {stdout}"
    );
    assert!(
        stdout.contains(" | "),
        "diffstat must have a per-file bar line: {stdout}"
    );
    assert!(
        stdout.contains("file changed") || stdout.contains("files changed"),
        "diffstat must have a summary line: {stdout}"
    );
}

#[test]
fn test_merge_stat_prints_diffstat_for_fast_forward() {
    // Fast-forward: `main` is strictly behind `feature`, so merging fast-forwards
    // and `--stat` reports the files feature added.
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(p, "ff.txt", "ff line\n", "ff change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );

    let out = run_libra_command(&["merge", "--stat", "feature"], p);
    assert_cli_success(&out, "merge --stat feature (ff)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Fast-forward"),
        "expected a fast-forward: {stdout}"
    );
    assert!(
        stdout.contains("ff.txt") && stdout.contains(" | "),
        "fast-forward --stat must print the diffstat: {stdout}"
    );
}

#[test]
fn test_merge_stat_no_stat_toggle_last_wins() {
    // `--stat`/`--no-stat` is a last-one-wins toggle.
    let make = || -> tempfile::TempDir {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], p),
            "branch feature",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], p),
            "checkout feature",
        );
        commit_file(p, "feature.txt", "feature line\n", "feature change");
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        commit_file(p, "main.txt", "main line\n", "main change");
        repo
    };

    // `--no-stat --stat` → stat wins → diffstat printed.
    let repo = make();
    let out = run_libra_command(&["merge", "--no-stat", "--stat", "feature"], repo.path());
    assert_cli_success(&out, "merge --no-stat --stat");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("file changed")
            || String::from_utf8_lossy(&out.stdout).contains("files changed"),
        "last --stat wins → diffstat printed"
    );

    // `--stat --no-stat` → no-stat wins → no diffstat.
    let repo = make();
    let out = run_libra_command(&["merge", "--stat", "--no-stat", "feature"], repo.path());
    assert_cli_success(&out, "merge --stat --no-stat");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains(" | ") && !stdout.contains("file changed"),
        "last --no-stat wins → no diffstat: {stdout}"
    );
}

#[test]
fn test_merge_stat_suppressed_in_json_machine_and_quiet_modes() {
    // `--stat` must never corrupt structured (`--json`/`--machine`) output or
    // break `--quiet` silence: the diffstat is human-only.
    let setup = || -> tempfile::TempDir {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], p),
            "branch feature",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], p),
            "checkout feature",
        );
        commit_file(p, "feature.txt", "feature line\n", "feature change");
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        commit_file(p, "main.txt", "main line\n", "main change");
        repo
    };
    let no_stat_text =
        |s: &str| !s.contains(" | ") && !s.contains("file changed") && !s.contains("files changed");

    // `--json --stat`: stdout is a single parseable JSON envelope, no diffstat text.
    let repo = setup();
    let out = run_libra_command(&["--json", "merge", "--stat", "feature"], repo.path());
    assert_cli_success(&out, "--json merge --stat");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("--json stdout must be a single JSON record");
    assert_eq!(json["command"], "merge");
    assert!(
        no_stat_text(&stdout),
        "no diffstat text in JSON stdout: {stdout}"
    );

    // `--machine --stat`: NDJSON stays clean (machine implies json + quiet).
    let repo = setup();
    let out = run_libra_command(&["--machine", "merge", "--stat", "feature"], repo.path());
    assert_cli_success(&out, "--machine merge --stat");
    assert!(
        no_stat_text(&String::from_utf8_lossy(&out.stdout)),
        "no diffstat text in machine stdout"
    );

    // `--quiet --stat`: stdout stays empty.
    let repo = setup();
    let out = run_libra_command(&["--quiet", "merge", "--stat", "feature"], repo.path());
    assert_cli_success(&out, "--quiet merge --stat");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "quiet must suppress the diffstat"
    );
}

#[test]
fn test_merge_verify_signatures_accepts_signed_rejects_unsigned() {
    // `merge --verify-signatures` validates the merged tip's PGP signature
    // against the local vault key, aborting if it is unsigned (or invalid).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // dev: a branch whose tip is a SIGNED commit (vault PGP signing on; `libra
    // init` already provisioned the vault key, so enabling the config is enough).
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], p),
        "enable vault signing",
    );
    assert_cli_success(&run_libra_command(&["branch", "dev"], p), "branch dev");
    assert_cli_success(&run_libra_command(&["checkout", "dev"], p), "checkout dev");
    std::fs::write(p.join("dev.txt"), "dev\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dev.txt"], p), "add dev.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dev-signed", "--no-verify"], p),
        "signed dev commit",
    );

    // dev2: a branch (from the original base) whose tip is UNSIGNED.
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], p),
        "disable vault signing",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(&run_libra_command(&["branch", "dev2"], p), "branch dev2");
    assert_cli_success(
        &run_libra_command(&["checkout", "dev2"], p),
        "checkout dev2",
    );
    std::fs::write(p.join("dev2.txt"), "dev2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dev2.txt"], p), "add dev2.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dev2-unsigned", "--no-verify"], p),
        "unsigned dev2 commit",
    );

    // Signed tip → merge --verify-signatures succeeds (proves the signed-content
    // reconstruction round-trips against the vault key).
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main again",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--verify-signatures", "dev"], p),
        "merge of a signed tip",
    );

    // Unsigned tip → aborts before merging.
    let bad = run_libra_command(&["merge", "--verify-signatures", "dev2"], p);
    assert!(
        !bad.status.success(),
        "merge of an unsigned tip must abort: {}",
        String::from_utf8_lossy(&bad.stdout)
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("does not have a GPG signature"),
        "unsigned-merge error should name the missing signature: {}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // Without verification, the unsigned tip merges fine.
    assert_cli_success(
        &run_libra_command(&["merge", "--no-verify-signatures", "dev2"], p),
        "unsigned tip merges without verification",
    );

    // A signed commit whose message starts with whitespace (preserved via
    // --cleanup=verbatim) must still verify: the signed-content reconstruction
    // takes the message verbatim, not trimmed.
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], p),
        "re-enable vault signing",
    );
    assert_cli_success(&run_libra_command(&["branch", "dev3"], p), "branch dev3");
    assert_cli_success(
        &run_libra_command(&["checkout", "dev3"], p),
        "checkout dev3",
    );
    std::fs::write(p.join("dev3.txt"), "dev3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dev3.txt"], p), "add dev3.txt");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=verbatim",
                "-m",
                "  leading-space subject",
                "--no-verify",
            ],
            p,
        ),
        "signed commit with leading-whitespace message",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main for dev3",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--verify-signatures", "dev3"], p),
        "signed leading-whitespace-message tip verifies (message taken verbatim)",
    );

    // A signed message whose body itself contains the signature END-marker text
    // must still verify: the body is located by the signature block's offset, not
    // by searching for the marker (which would mis-select the body copy).
    assert_cli_success(&run_libra_command(&["branch", "dev4"], p), "branch dev4");
    assert_cli_success(
        &run_libra_command(&["checkout", "dev4"], p),
        "checkout dev4",
    );
    std::fs::write(p.join("dev4.txt"), "dev4\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dev4.txt"], p), "add dev4.txt");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=verbatim",
                "-m",
                "body mentions -----END PGP SIGNATURE----- inline",
                "--no-verify",
            ],
            p,
        ),
        "signed commit whose body contains the END marker text",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main for dev4",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--verify-signatures", "dev4"], p),
        "signed tip whose message contains the END marker still verifies",
    );
}

/// A three-way `merge` conflict on one line of a multi-line file produces
/// LINE-LEVEL markers (matching Git): shared context lines stay OUTSIDE the
/// `<<<<<<< / ======= / >>>>>>>` region. Fails under the old whole-file
/// presentation (which enclosed every line of each side).
#[test]
fn test_merge_conflict_is_line_level() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();

    commit_file(p, "shared.txt", "top\nl1\nl2\nl3\nbottom\n", "base shared");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(
        p,
        "shared.txt",
        "top\nl1\nFEATURE\nl3\nbottom\n",
        "feature edit",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "shared.txt", "top\nl1\nMAIN\nl3\nbottom\n", "main edit");

    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "merge conflict exits 128");
    let body = std::fs::read_to_string(p.join("shared.txt")).expect("read conflict");

    assert!(
        body.starts_with("top\nl1\n<<<<<<< HEAD\n"),
        "shared prefix precedes the markers: {body:?}"
    );
    assert!(
        body.ends_with("l3\nbottom\n"),
        "shared suffix follows the markers: {body:?}"
    );
    let ours = body
        .split_once("<<<<<<< HEAD\n")
        .and_then(|(_, rest)| rest.split_once("\n======="))
        .map(|(mid, _)| mid)
        .expect("conflict region present");
    assert_eq!(
        ours, "MAIN",
        "ours hunk is just the diverging line: {body:?}"
    );
    assert!(
        body.contains("\nFEATURE\n"),
        "theirs hunk present: {body:?}"
    );
    assert!(
        !ours.contains("top") && !ours.contains("bottom"),
        "shared lines must not be inside the conflict region: {body:?}"
    );
}

/// Build a one-line both-modified conflict repo (`shared.txt`) with `feature`
/// diverging from `main`, without running the merge yet.
fn create_diverged_repo_for_conflict() -> tempfile::TempDir {
    fixture_cache::standard_fixture(
        "merge-diverged-conflict",
        include_bytes!("merge_test.rs"),
        build_diverged_repo_for_conflict,
    )
}

fn build_diverged_repo_for_conflict() -> tempfile::TempDir {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(
        p,
        "shared.txt",
        "top\nl1\nORIG\nl3\nbottom\n",
        "base shared",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(
        p,
        "shared.txt",
        "top\nl1\nFEATURE\nl3\nbottom\n",
        "feature edit",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "shared.txt", "top\nl1\nMAIN\nl3\nbottom\n", "main edit");
    temp_repo
}

/// `merge.conflictStyle = diff3` adds the `||||||| <merge-base abbrev7>` block
/// with the common-ancestor content between ours and the `=======` separator
/// (HF-04 / ADR-HF-05 L8a).
#[test]
fn test_merge_conflict_diff3_markers() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    let merge_base = merge_base_abbrev7(p, "main", "feature");
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
        "set conflictStyle",
    );

    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "merge conflict exits 128");
    let body = std::fs::read_to_string(p.join("shared.txt")).expect("read conflict");
    assert!(
        body.contains(&format!(
            "<<<<<<< HEAD\nMAIN\n||||||| {merge_base}\nORIG\n=======\nFEATURE\n"
        )),
        "diff3 emits the merge-base abbrev between ours and the separator: {body:?}"
    );
}

/// An unsupported `merge.conflictStyle` is a
/// hard error when a conflict must be rendered — never a silent fall-back to
/// the default marker format — and nothing is written (no merge state).
#[test]
fn test_merge_conflict_style_invalid_rejected() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "bogus"], p),
        "set conflictStyle",
    );

    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(128), "invalid style is fatal");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsupported merge.conflictStyle 'bogus'"),
        "actionable error names the bad value: {stderr}"
    );
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state is left behind when the style is rejected"
    );
    let body = std::fs::read_to_string(p.join("shared.txt")).expect("read file");
    assert!(
        !body.contains("<<<<<<<"),
        "no conflict markers were written: {body:?}"
    );
}

/// MG-10 G5: a bad presentation setting is irrelevant when a single-base
/// three-way merge has no conflict to render. Multi-base folds remain the
/// documented exception because their synthetic ancestor can contain markers.
#[test]
fn merge_conflict_refine_invalid_style_does_not_block_clean_merge() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "base.txt", "base\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(p, "theirs.txt", "theirs\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file(p, "ours.txt", "ours\n", "main change");
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "bogus"], p),
        "set invalid style",
    );

    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "clean merge does not need conflictStyle",
    );
    assert_eq!(std::fs::read(p.join("ours.txt")).unwrap(), b"ours\n");
    assert_eq!(std::fs::read(p.join("theirs.txt")).unwrap(), b"theirs\n");
}

/// MG-10 G1/G2: zealous refinement keeps a change both sides made identically
/// outside the marker block, while the genuinely different line remains a
/// conflict. The old direct-diffy presentation kept `SAME` inside the block.
#[test]
fn merge_conflict_refine_adopts_same_change_outside_markers() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "shared.txt", "top\nbase-a\nbase-b\nbottom\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(
        p,
        "shared.txt",
        "top\nFEATURE\nSAME\nbottom\n",
        "feature edit",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file(p, "shared.txt", "top\nMAIN\nSAME\nbottom\n", "main edit");
    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "real conflict remains");
    let body = std::fs::read_to_string(p.join("shared.txt")).expect("read conflict");
    assert_eq!(
        body,
        "top\n<<<<<<< HEAD\nMAIN\n=======\nFEATURE\n>>>>>>> feature\nSAME\nbottom\n"
    );
}

/// MG-10 G3: zdiff3 retains the complete base hunk but moves the common prefix
/// and suffix of the two postimages outside the conflict markers.
#[test]
fn merge_conflict_refine_zdiff3_trims_common_edges() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "shared.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(
        p,
        "shared.txt",
        "1\n2\n3\n4\nA\nX\nC\nY\nE\n7\n8\n9\n",
        "feature edit",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file(
        p,
        "shared.txt",
        "1\n2\n3\n4\nA\nB\nC\nD\nE\n7\n8\n9\n",
        "main edit",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "zdiff3"], p),
        "set zdiff3",
    );

    let merge_base = merge_base_abbrev7(p, "main", "feature");
    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "zdiff3 conflict exits 128");
    let body = std::fs::read_to_string(p.join("shared.txt")).expect("read conflict");
    assert_eq!(
        body,
        format!(
            "1\n2\n3\n4\nA\n<<<<<<< HEAD\nB\nC\nD\n||||||| {merge_base}\n5\n6\n=======\nX\nC\nY\n>>>>>>> feature\nE\n7\n8\n9\n"
        ),
        "zdiff3 follows Git's edge-only refinement"
    );
}

/// MG-10 G6: when all three source files use CRLF, every generated marker line
/// uses CRLF as well. Content and marker lines are checked as bytes.
#[test]
fn merge_conflict_refine_crlf_markers_follow_input() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "shared.txt", "top\r\nBASE\r\nbottom\r\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(
        p,
        "shared.txt",
        "top\r\nFEATURE\r\nbottom\r\n",
        "feature edit",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file(p, "shared.txt", "top\r\nMAIN\r\nbottom\r\n", "main edit");

    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "CRLF conflict exits 128");
    let body = std::fs::read(p.join("shared.txt")).expect("read conflict bytes");
    let marker_lines: Vec<&[u8]> = body
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| matches!(line.first(), Some(b'<') | Some(b'=') | Some(b'>')))
        .collect();
    assert_eq!(
        marker_lines.len(),
        3,
        "expected three merge markers: {body:?}"
    );
    assert!(
        marker_lines.iter().all(|line| line.ends_with(b"\r\n")),
        "all generated marker lines must follow CRLF input: {body:?}"
    );
}

/// Build one same-path divergent merge for the MG-11 input-normalization
/// matrix. `ours` is committed on main and `theirs` on feature.
fn create_diverged_whitespace_repo(
    base: &str,
    ours: &str,
    theirs: &str,
    attribute: Option<&str>,
) -> tempfile::TempDir {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    let explicit = attribute.is_some_and(|value| {
        !value
            .split_whitespace()
            .any(|token| matches!(token, "-text" | "text=auto"))
            && value
                .split_whitespace()
                .any(|token| token == "text" || token.starts_with("eol="))
    });
    let automatic =
        attribute.is_some_and(|value| value.split_whitespace().any(|token| token == "text=auto"));
    let info = p.join(".libra/info/attributes");
    if explicit || automatic {
        // Keep a historical CRLF merge base while ordinary explicit add now
        // writes LF. The ours commit records normalization; this preserves
        // the old -X renormalize conflict matrix without asking add to store
        // bytes that contradict its new clean policy. Auto merge fixtures
        // likewise need historical raw commits; ordinary auto staging is
        // covered separately by the i861 add and TC-1324 tests.
        std::fs::create_dir_all(info.parent().unwrap()).unwrap();
        std::fs::write(&info, "shared.txt -text\n").unwrap();
    }
    let historical_base = if explicit {
        base.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        base.to_owned()
    };
    std::fs::write(p.join("shared.txt"), historical_base).expect("write whitespace base");
    let mut paths = vec!["shared.txt"];
    if let Some(attribute) = attribute {
        std::fs::write(p.join(".gitattributes"), format!("*.txt {attribute}\n"))
            .expect("write text attributes");
        paths.push(".gitattributes");
    }
    assert_cli_success(&run_libra_command(&["add", paths[0]], p), "add base");
    if paths.len() == 2 {
        assert_cli_success(&run_libra_command(&["add", paths[1]], p), "add attributes");
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "whitespace base", "--no-verify"], p),
        "commit whitespace base",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(p, "shared.txt", theirs, "theirs substantive edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    if explicit {
        std::fs::write(&info, "shared.txt text\n").unwrap();
        commit_file(
            p,
            "shared.txt",
            &ours.replace("\r\n", "\n"),
            "ours normalization-only edit",
        );
        std::fs::remove_file(&info).unwrap();
    } else {
        commit_file(p, "shared.txt", ours, "ours normalization-only edit");
        if automatic {
            std::fs::remove_file(&info).unwrap();
        }
    }
    temp_repo
}

/// MG-11 G1-G4/G8: each whitespace strategy option makes an ours-side
/// comparison-only edit equal to base, so the substantive theirs edit merges
/// cleanly. Original text is backfilled and new lines use ours' CRLF.
#[test]
fn merge_x_whitespace_options_merge_original_text_and_keep_ours_eol() {
    struct Case {
        option: &'static str,
        base: &'static str,
        ours: &'static str,
        theirs: &'static str,
        expected: &'static [u8],
    }
    for case in [
        Case {
            option: "ignore-space-change",
            base: "top\nvalue = base\nbottom\n",
            ours: "top\r\nvalue   =   base\r\nbottom\r\n",
            theirs: "top\nvalue = theirs\nbottom\n",
            expected: b"top\r\nvalue = theirs\r\nbottom\r\n",
        },
        Case {
            option: "ignore-all-space",
            base: "top\nalpha beta\nbottom\n",
            ours: "top\r\nalphabeta\r\nbottom\r\n",
            theirs: "top\nalpha gamma\nbottom\n",
            expected: b"top\r\nalpha gamma\r\nbottom\r\n",
        },
        Case {
            option: "ignore-space-at-eol",
            base: "top\nvalue\nbottom\n",
            ours: "top\r\nvalue   \r\nbottom\r\n",
            theirs: "top\nchanged\nbottom\n",
            expected: b"top\r\nchanged\r\nbottom\r\n",
        },
        Case {
            option: "ignore-cr-at-eol",
            base: "top\nvalue\nbottom\n",
            ours: "top\r\nvalue\r\nbottom\r\n",
            theirs: "top\nchanged\nbottom\n",
            expected: b"top\r\nchanged\r\nbottom\r\n",
        },
    ] {
        let temp_repo = create_diverged_whitespace_repo(case.base, case.ours, case.theirs, None);
        let p = temp_repo.path();
        let out = run_libra_command(&["merge", "-X", case.option, "feature"], p);
        assert_cli_success(&out, case.option);
        assert_eq!(
            std::fs::read(p.join("shared.txt")).expect("read normalized merge"),
            case.expected,
            "{} must compare normalized lines but emit original text",
            case.option,
        );
    }
}

/// MG-11 G5/G6/G8: config and explicit `-X renormalize` both canonicalize
/// historical text/eol-attributed inputs for comparison. Ours is now stored
/// canonically as LF by explicit add, so the merge retains ours-side LF.
#[test]
fn merge_x_whitespace_renormalize_config_and_option_are_equivalent() {
    for explicit in [false, true] {
        let temp_repo = create_diverged_whitespace_repo(
            "top\nbase\nbottom\n",
            "top\r\nbase\r\nbottom\r\n",
            "top\nfeature\nbottom\n",
            Some("eol=lf"),
        );
        let p = temp_repo.path();
        let out = if explicit {
            run_libra_command(&["merge", "-X", "renormalize", "feature"], p)
        } else {
            assert_cli_success(
                &run_libra_command(&["config", "merge.renormalize", "true"], p),
                "configure renormalize",
            );
            run_libra_command(&["merge", "feature"], p)
        };
        assert_cli_success(&out, "renormalized merge");
        assert_eq!(
            std::fs::read(p.join("shared.txt")).expect("read renormalized merge"),
            b"top\nfeature\nbottom\n",
            "explicit={explicit}",
        );
    }
}

/// MG-11: the scoped attribute bridge follows the text/eol decisions without
/// claiming unsupported clean/smudge filters. `eol` implies text, `text=auto`
/// converts text only, and an explicit `-text` or binary input stays untouched.
#[test]
fn merge_x_whitespace_renormalize_honors_text_attribute_modes() {
    let auto_text = create_diverged_whitespace_repo(
        "top\nbase\nbottom\n",
        "top\r\nbase\r\nbottom\r\n",
        "top\nfeature\nbottom\n",
        Some("text=auto"),
    );
    let p = auto_text.path();
    assert_cli_success(
        &run_libra_command(&["merge", "-X", "renormalize", "feature"], p),
        "text=auto normalizes textual input",
    );
    assert_eq!(
        std::fs::read(p.join("shared.txt")).expect("read auto-text result"),
        b"top\r\nfeature\r\nbottom\r\n"
    );

    let unset = create_diverged_whitespace_repo(
        "top\nbase\nbottom\n",
        "top\r\nbase\r\nbottom\r\n",
        "top\nfeature\nbottom\n",
        Some("-text eol=lf"),
    );
    let p = unset.path();
    let out = run_libra_command(&["merge", "-X", "renormalize", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "-text disables conversion");

    let binary = create_diverged_whitespace_repo(
        "top\0\nbase\nbottom\n",
        "top\0\r\nbase\r\nbottom\r\n",
        "top\0\nfeature\nbottom\n",
        Some("text=auto"),
    );
    let p = binary.path();
    let out = run_libra_command(&["merge", "-X", "renormalize", "feature"], p);
    assert_eq!(
        out.status.code(),
        Some(1),
        "text=auto does not rewrite binary input"
    );
    let rendered = std::fs::read(p.join("shared.txt")).expect("read binary result");
    assert!(
        rendered
            .windows(b"top\0\r\nbase\r\nbottom\r\n".len())
            .any(|window| window == b"top\0\r\nbase\r\nbottom\r\n"),
        "text=auto leaves the ours binary bytes untouched inside the text driver's whole-file conflict: {rendered:?}"
    );
}

/// MG-11 G7: the last explicit renormalize toggle overrides configuration.
/// Turning it off restores the original unresolved CRLF-vs-LF merge.
#[test]
fn merge_x_whitespace_no_renormalize_overrides_config() {
    let temp_repo = create_diverged_whitespace_repo(
        "top\nbase\nbottom\n",
        "top\r\nbase\r\nbottom\r\n",
        "top\nfeature\nbottom\n",
        Some("text eol=lf"),
    );
    let p = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.renormalize", "true"], p),
        "configure renormalize",
    );
    let out = run_libra_command(
        &[
            "merge",
            "-X",
            "renormalize",
            "-X",
            "no-renormalize",
            "feature",
        ],
        p,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "last no-renormalize restores the conflict"
    );
    assert!(
        std::fs::read(p.join("shared.txt"))
            .expect("read conflict")
            .windows(b"<<<<<<<".len())
            .any(|window| window == b"<<<<<<<"),
        "the unnormalized merge leaves conflict markers"
    );
}

/// MG-11 G10 and option composition: whitespace comparison remains
/// independent from `-X ours`, and the stronger requested whitespace mode is
/// selected regardless of ordering.
#[test]
fn merge_x_whitespace_composes_with_favor_and_repeated_options() {
    let temp_repo = create_diverged_whitespace_repo(
        "top\nalpha beta\nbottom\n",
        "top\nalphabeta\nbottom\n",
        "top\nalpha gamma\nbottom\n",
        None,
    );
    let p = temp_repo.path();
    let out = run_libra_command(
        &[
            "merge",
            "-X",
            "ignore-space-at-eol",
            "-X",
            "ours",
            "-X",
            "ignore-all-space",
            "feature",
        ],
        p,
    );
    assert_cli_success(&out, "composed whitespace/favor options");
    assert_eq!(
        std::fs::read(p.join("shared.txt")).expect("read composed merge"),
        b"top\nalpha gamma\nbottom\n",
        "ignore-all-space resolves before the otherwise-unused favor"
    );
}

/// MG-11: `ll_merge()` renormalizes before selecting the low-level driver, so
/// an external driver must receive canonical LF inputs too. Its `%A` result is
/// emitted with the canonical ours-side LF under Libra's output contract.
#[cfg(unix)]
#[test]
fn merge_x_whitespace_renormalizes_external_driver_inputs() {
    let temp_repo = create_diverged_whitespace_repo(
        "top\nbase\nbottom\n",
        "top\r\nours\r\nbottom\r\n",
        "top\nfeature\nbottom\n",
        Some("text eol=lf merge=custom"),
    );
    let p = temp_repo.path();
    configure_external_driver(p, "copy-theirs-lf");

    let out = run_libra_command(&["merge", "-X", "renormalize", "feature"], p);
    assert_cli_success(&out, "renormalized external-driver merge");
    assert_eq!(
        std::fs::read(p.join("shared.txt")).expect("read external merge result"),
        b"top\nfeature\nbottom\n"
    );

    let raw = create_diverged_whitespace_repo(
        "top\nbase\nbottom\n",
        "top\r\nours\r\nbottom\r\n",
        "top\nfeature\nbottom\n",
        Some("text eol=lf merge=custom"),
    );
    let p = raw.path();
    configure_external_driver(p, "copy-theirs-lf");
    let out = run_libra_command(&["merge", "-X", "ignore-all-space", "feature"], p);
    assert!(
        !out.status.success(),
        "whitespace-only options must not canonicalize external-driver inputs"
    );
    let (stderr, _report) = parse_cli_error_stderr(&out.stderr);
    assert!(
        stderr.contains("external merge driver 'custom'"),
        "{stderr}"
    );
}

/// MG-11: strict config validation belongs to the real three-way engine. It
/// must happen before mutation there, while fast-forward/up-to-date operations
/// and an explicit option override bypass an invalid configured default.
#[test]
fn merge_x_whitespace_validates_renormalize_only_when_consumed() {
    let diverged = create_diverged_whitespace_repo(
        "top\nbase\nbottom\n",
        "top\r\nbase\r\nbottom\r\n",
        "top\nfeature\nbottom\n",
        Some("text eol=lf"),
    );
    let p = diverged.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.renormalize", "sometimes"], p),
        "configure invalid renormalize value",
    );
    let head_before = head_commit(p);
    let index_before = std::fs::read(p.join(".libra/index")).expect("read index");
    let worktree_before = std::fs::read(p.join("shared.txt")).expect("read worktree");
    let invalid = run_libra_command(&["merge", "feature"], p);
    assert!(!invalid.status.success());
    let (stderr, _report) = parse_cli_error_stderr(&invalid.stderr);
    assert!(stderr.contains("merge.renormalize"), "{stderr}");
    assert_eq!(head_commit(p), head_before);
    assert_eq!(
        std::fs::read(p.join(".libra/index")).expect("read unchanged index"),
        index_before
    );
    assert_eq!(
        std::fs::read(p.join("shared.txt")).expect("read unchanged worktree"),
        worktree_before
    );

    let explicit = run_libra_command(&["merge", "-X", "renormalize", "feature"], p);
    assert_cli_success(&explicit, "explicit option overrides invalid config");

    let fast_forward = create_committed_repo_via_cli();
    let p = fast_forward.path();
    commit_file(p, "f.txt", "base\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(p, "f.txt", "ahead\n", "ahead");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.renormalize", "sometimes"], p),
        "configure invalid renormalize value",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "fast-forward does not consume renormalize config",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "up-to-date does not consume renormalize config",
    );
}

// ---------------------------------------------------------------------------
// `merge --dry-run` (Libra extension, lore.md §1.3): preview the outcome
// writing NOTHING — no HEAD/index/worktree/merge-state/object-store mutation.
// Exit 0 for ff/up-to-date/clean; exit 1 when the merge would conflict.
// ---------------------------------------------------------------------------

/// HEAD commit hash via `--json log -n1`-free plumbing: read `.libra` HEAD via
/// `rev-parse`-equivalent CLI (`libra rev-parse HEAD`).
fn head_commit(p: &Path) -> String {
    let out = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&out, "rev-parse HEAD");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Count every file under `.libra/objects` (loose objects), recursively.
fn count_loose_objects(p: &Path) -> usize {
    fn walk(dir: &Path, total: &mut usize) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, total);
                } else {
                    *total += 1;
                }
            }
        }
    }
    let mut total = 0;
    walk(&p.join(".libra").join("objects"), &mut total);
    total
}

#[test]
fn test_merge_dry_run_fast_forward_writes_nothing() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "co feat");
    commit_file(p, "file.txt", "feature content\n", "feature edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");

    let head_before = head_commit(p);
    let objects_before = count_loose_objects(p);
    let operations_before = operation_count(p);
    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_cli_success(&out, "dry-run ff");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["strategy"], "fast-forward");
    assert_eq!(json["data"]["dry_run"], true);
    assert!(json["data"].get("would_conflict").is_none());
    // Nothing was written: HEAD unchanged, worktree file absent, no state.
    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert_eq!(
        count_loose_objects(p),
        objects_before,
        "a dry-run must not write objects"
    );
    assert!(
        !p.join("file.txt").exists(),
        "worktree must not receive the feature file"
    );
    assert!(!p.join(".libra").join("merge-state.json").exists());
    // And no OPERATION row (§C.9): the sequencer boundary persists one before
    // the handler runs, so mapping a dry run to a control action would write to
    // the operation log for a command documented to write nothing.
    assert_eq!(
        operation_count(p),
        operations_before,
        "a dry run must not record an operation"
    );
}

/// How many operations the log holds — the assertion a dry run needs, since
/// the control boundary writes its row before the handler is reached.
fn operation_count(repo: &Path) -> u64 {
    let out = run_libra_command(&["--json", "op", "log", "-n", "100"], repo);
    assert_cli_success(&out, "op log");
    parse_json_stdout(&out)["data"]["total"]
        .as_u64()
        .expect("op log total")
}

fn latest_operation_status(repo: &Path) -> String {
    let output = run_libra_command(&["--json", "op", "log", "-n", "1"], repo);
    assert_cli_success(&output, "op log latest operation");
    parse_json_stdout(&output)["data"]["operations"][0]["status"]
        .as_str()
        .expect("latest operation status")
        .to_owned()
}

#[test]
fn test_merge_dry_run_already_up_to_date() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_cli_success(&out, "dry-run up-to-date");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["up_to_date"], true);
    assert_eq!(json["data"]["dry_run"], true);
}

#[test]
#[serial(cwd, env, hash_kind)]
fn test_merge_dry_run_clean_three_way_writes_no_objects() {
    // Divergent but non-overlapping edits: a clean three-way preview. The
    // auto-merged blob must be computed in memory only — the object store,
    // HEAD, index, worktree, and merge state all stay untouched.
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "shared.txt", "top\nl1\nl2\nl3\nbottom\n", "base shared");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "co feat");
    commit_file(
        p,
        "shared.txt",
        "top\nFEATURE\nl2\nl3\nbottom\n",
        "feature edit",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "shared.txt", "top\nl1\nl2\nMAIN\nbottom\n", "main edit");

    let head_before = head_commit(p);
    let objects_before = count_loose_objects(p);
    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_cli_success(&out, "dry-run clean three-way");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["strategy"], "three-way");
    assert_eq!(json["data"]["dry_run"], true);
    assert!(json["data"]["commit"].is_null(), "no merge commit created");
    assert!(json["data"].get("would_conflict").is_none());

    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert_eq!(
        count_loose_objects(p),
        objects_before,
        "a dry-run must not write objects (auto-merged blobs stay in memory)"
    );
    assert!(!p.join(".libra").join("merge-state.json").exists());
    assert_eq!(
        std::fs::read_to_string(p.join("shared.txt")).unwrap(),
        "top\nl1\nl2\nMAIN\nbottom\n",
        "worktree untouched"
    );
}

#[test]
fn test_merge_dry_run_conflict_exits_1_and_writes_nothing() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    let head_before = head_commit(p);

    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_eq!(
        out.status.code(),
        Some(1),
        "would-conflict preview exits 1 (an outcome signal, not the 128 of a real conflict)"
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["dry_run"], true);
    assert_eq!(json["data"]["would_conflict"], true);
    assert!(
        json["data"]["conflicted_paths"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("shared.txt"))),
        "conflicted_paths names the path: {json}"
    );

    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert!(!p.join(".libra").join("merge-state.json").exists());
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(
        !body.contains("<<<<<<<"),
        "no conflict markers written by a preview: {body:?}"
    );
}

#[test]
fn test_merge_json_schema_freeze_no_dry_run_fields_on_real_merge() {
    // A REAL merge's JSON must not grow the dry_run/would_conflict keys.
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    let out = run_libra_command(&["--json", "merge", "feature"], p);
    assert_cli_success(&out, "real merge");
    let json = parse_json_stdout(&out);
    assert!(json["data"].get("dry_run").is_none());
    assert!(json["data"].get("would_conflict").is_none());
}

#[test]
fn test_merge_dry_run_clap_exclusions() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    for argv in [
        &["merge", "--dry-run", "--continue"][..],
        &["merge", "--dry-run", "--abort"][..],
        &["merge", "--dry-run", "--squash", "feature"][..],
        &["merge", "--restart", "feature"][..],
        &["merge", "--restart", "--no-ff"][..],
        &["merge", "--restart", "--dry-run"][..],
    ] {
        let out = run_libra_command(argv, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "clap must reject {argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ---------------------------------------------------------------------------
// `merge --restart` (Libra extension, lore.md §1.3): abort the in-progress
// conflicted merge (discarding resolution work, exactly like --abort) and
// re-run the SAME merge against the recorded target commit.
// ---------------------------------------------------------------------------

#[test]
fn test_merge_restart_regenerates_fresh_conflict() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    let head_before = head_commit(p);
    let out = run_libra_command(&["merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "initial conflict");

    // Simulate partial resolution work that --restart must DISCARD.
    std::fs::write(p.join("shared.txt"), "half-resolved\n").unwrap();

    let out = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(
        out.status.code(),
        Some(1),
        "the re-run reproduces the conflict (normal merge exit): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(
        body.contains("<<<<<<< HEAD") && !body.contains("half-resolved"),
        "fresh markers regenerated, user edits discarded: {body:?}"
    );
    assert!(
        p.join(".libra").join("merge-state.json").exists(),
        "a fresh merge state exists after restart"
    );
    assert_eq!(head_commit(p), head_before, "HEAD is back at orig_head");
    // The restarted merge is resumable exactly like a normal conflicted merge.
    assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "abort");
}

#[test]
fn test_merge_restart_without_merge_in_progress_errors() {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    let out = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(out.status.code(), Some(128), "no merge in progress");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no merge in progress"),
        "actionable error: {stderr}"
    );
}

#[test]
fn test_merge_restart_refuses_staged_no_commit_merge() {
    // `--no-commit` persists MergeState with NO conflicts; --restart must
    // refuse (it would discard the staged result and could fast-forward),
    // leaving the staged merge fully intact.
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "shared.txt", "top\nl1\nl2\nl3\nbottom\n", "base shared");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "co feat");
    commit_file(
        p,
        "shared.txt",
        "top\nFEATURE\nl2\nl3\nbottom\n",
        "feature edit",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "shared.txt", "top\nl1\nl2\nMAIN\nbottom\n", "main edit");

    assert_cli_success(
        &run_libra_command(&["merge", "--no-commit", "feature"], p),
        "clean --no-commit merge",
    );
    assert!(p.join(".libra").join("merge-state.json").exists());
    let head_before = head_commit(p);

    let out = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(out.status.code(), Some(128), "restart refused");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no conflicted merge to restart"),
        "actionable refusal: {stderr}"
    );
    // The staged no-commit merge is untouched and still finishable.
    assert_eq!(head_commit(p), head_before, "HEAD untouched");
    assert!(
        p.join(".libra").join("merge-state.json").exists(),
        "staged merge state preserved"
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], p),
        "staged merge still finishable",
    );
}

// ── merge --autostash (lore.md §1.8) ────────────────────────────────────────

/// Diverged repo WITHOUT conflicts: feature edits its own file.
fn create_diverged_repo_clean() -> tempfile::TempDir {
    fixture_cache::standard_fixture(
        "merge-diverged-clean",
        include_bytes!("merge_test.rs"),
        build_diverged_repo_clean,
    )
}

fn build_diverged_repo_clean() -> tempfile::TempDir {
    let temp_repo = create_committed_repo_via_cli();
    let p = temp_repo.path();
    commit_file(p, "base.txt", "base\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "feature.txt", "feature\n", "feature edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "main.txt", "main\n", "main edit");
    temp_repo
}

/// MG-13 G1/G2/G12/G14: explicit ort/recursive use the existing three-way
/// result category while the selected backend is exposed through an additive
/// JSON field. The implicit single-head default is ort as well.
#[test]
fn merge_strategy_ort_recursive_and_default_report_the_selected_backend() {
    for (strategy_args, expected) in [
        (&[][..], "ort"),
        (&["-s", "ort"][..], "ort"),
        (&["-s", "recursive"][..], "recursive"),
    ] {
        let repo = create_diverged_repo_clean();
        let mut args = vec!["--json", "merge"];
        args.extend_from_slice(strategy_args);
        args.push("feature");
        args.push("--no-verify");
        let output = run_libra_command(&args, repo.path());
        assert_cli_success(&output, expected);
        let json = parse_json_stdout(&output);
        assert_eq!(
            json["data"]["strategy"], "three-way",
            "the existing outcome field remains backward compatible: {json}"
        );
        assert_eq!(json["data"]["selected_strategy"], expected, "{json}");
        assert!(repo.path().join("feature.txt").is_file());
        assert!(repo.path().join("main.txt").is_file());
    }
}

/// MG-13 G3/G6/G7: resolve deliberately ignores rename detection. A rename
/// plus an edit therefore becomes one clean add and one modify/delete conflict,
/// with an explicit human notice explaining the degraded result.
#[test]
fn merge_strategy_resolve_degrades_a_rename_to_delete_add_with_notice() {
    let theirs = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let repo = create_rename_repo(None, theirs);
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "not-a-bool"], root),
        "install a value resolve must not consume",
    );
    let output = run_libra_command(&["merge", "-s", "resolve", "feature"], root);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("resolve strategy disables rename detection")
            && stdout.contains("old.txt")
            && stdout.contains("new.txt")
            && stdout.contains("delete/add"),
        "the degraded rename must be actionable: {stdout}"
    );
    assert_eq!(
        index_stage_lines(root, "old.txt").len(),
        2,
        "base + theirs remain unresolved at the deleted source"
    );
    assert_eq!(
        index_stage_lines(root, "new.txt").len(),
        1,
        "the renamed destination is a clean stage-0 add"
    );
    assert_eq!(read_merge_state(root)["strategy"], "resolve");
}

/// MG-13 G9/G10/G14: failed strategies are evaluated without mutation, the
/// first clean strategy is replayed once, and human-only progress never leaks
/// into the JSON envelope.
#[test]
fn merge_strategy_repeated_values_stop_at_the_first_clean_strategy() {
    let theirs = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let repo = create_rename_repo(None, theirs);
    let root = repo.path();
    let output = run_libra_command(
        &[
            "merge",
            "-s",
            "resolve",
            "-s",
            "ort",
            "-s",
            "ours",
            "feature",
            "--no-verify",
        ],
        root,
    );
    assert_cli_success(&output, "resolve-to-ort fallback");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let resolve = stdout.find("Trying merge strategy resolve...");
    let ort = stdout.find("Trying merge strategy ort...");
    assert!(
        resolve.is_some() && ort.is_some() && resolve < ort,
        "strategies must be tried in command-line order: {stdout}"
    );
    assert!(
        stdout.contains("Merge made by the 'ort' strategy."),
        "the success message must name the selected backend: {stdout}"
    );
    assert!(
        !stdout.contains("Trying merge strategy ours..."),
        "no strategy after the first clean result may run: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("new.txt")).expect("merged rename destination"),
        theirs
    );
    assert!(!root.join("old.txt").exists());

    let repo = create_rename_repo(None, theirs);
    let output = run_libra_command(
        &[
            "--json",
            "merge",
            "-s",
            "resolve",
            "-s",
            "recursive",
            "feature",
            "--no-verify",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "machine-clean strategy fallback");
    let stdout = String::from_utf8(output.stdout).expect("JSON is UTF-8");
    assert!(!stdout.contains("Trying merge strategy"), "{stdout}");
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON envelope");
    assert_eq!(json["data"]["strategy"], "three-way");
    assert_eq!(json["data"]["selected_strategy"], "recursive");
}

/// MG-13 G11: when every strategy conflicts, replay the result with the
/// smallest Git-style score (conflicted paths + unresolved stage entries).
/// Here ort leaves three stages at the renamed destination (score 4), while
/// resolve leaves two at the source (score 3), so resolve must win.
#[test]
fn merge_strategy_all_conflicts_replays_the_lowest_score() {
    let ours = "line1\nours\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let theirs = "line1\ntheirs\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let repo = create_rename_repo(Some(ours), theirs);
    let root = repo.path();
    let output = run_libra_command(&["merge", "-s", "ort", "-s", "resolve", "feature"], root);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Trying merge strategy ort..."), "{stdout}");
    assert!(
        stdout.contains("Trying merge strategy resolve..."),
        "{stdout}"
    );
    assert!(
        stdout.contains("Using the resolve strategy to prepare resolving by hand."),
        "{stdout}"
    );
    assert_eq!(read_merge_state(root)["strategy"], "resolve");
    assert_eq!(index_stage_lines(root, "old.txt").len(), 2);
    assert_eq!(index_stage_lines(root, "new.txt").len(), 1);
}

/// A restart must replay the backend persisted with the conflict. In this
/// fixture resolve conflicts while ort would merge cleanly, so silently
/// falling back to the default would complete a different merge.
#[test]
fn merge_strategy_restart_preserves_the_selected_backend() {
    let theirs = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let repo = create_rename_repo(None, theirs);
    let root = repo.path();
    let initial = run_libra_command(&["merge", "-s", "resolve", "feature"], root);
    assert_eq!(initial.status.code(), Some(1), "{initial:?}");
    assert_eq!(read_merge_state(root)["strategy"], "resolve");

    let restarted = run_libra_command(&["merge", "--restart"], root);
    assert_eq!(
        restarted.status.code(),
        Some(1),
        "restart must reproduce the resolve conflict: {restarted:?}"
    );
    assert_eq!(read_merge_state(root)["strategy"], "resolve");
    assert_eq!(index_stage_lines(root, "old.txt").len(), 2);
    assert_eq!(index_stage_lines(root, "new.txt").len(), 1);
    assert_cli_success(&run_libra_command(&["merge", "--abort"], root), "abort");
}

/// MG-13 G8: clap rejects an unknown backend before repository mutation and
/// names the supported replacements in the actionable usage error.
#[test]
fn merge_strategy_unknown_name_lists_supported_values() {
    let repo = create_diverged_repo_clean();
    let before = head_commit(repo.path());
    let output = run_libra_command(&["merge", "-s", "mystery", "feature"], repo.path());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002", "{stderr}");
    assert!(
        stderr.contains("Could not find merge strategy 'mystery'."),
        "{stderr}"
    );
    assert_eq!(head_commit(repo.path()), before);
}

/// MG-13 G13/G14: a strategy-free multi-head invocation continues to select
/// octopus, and reports that backend additively without changing `strategy`.
#[test]
fn merge_strategy_default_multi_head_remains_octopus() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    create_branch_commit(root, "beta", "beta.txt", "beta\n");
    let output = run_libra_command(&["--json", "merge", "alpha", "beta", "--no-verify"], root);
    assert_cli_success(&output, "default octopus strategy");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["strategy"], "octopus");
    assert_eq!(json["data"]["selected_strategy"], "octopus");

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    create_branch_commit(root, "alpha", "alpha.txt", "alpha\n");
    create_branch_commit(root, "beta", "beta.txt", "beta\n");
    let before = head_commit(root);
    let output = run_libra_command(&["merge", "-s", "ort", "alpha", "beta"], root);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "{stderr}");
    assert!(
        stderr.contains("Not handling anything other than two heads merge."),
        "{stderr}"
    );
    assert!(
        stderr.contains("Merge with strategy ort failed."),
        "{stderr}"
    );
    assert_eq!(head_commit(root), before, "rejection must precede mutation");
}

/// MP2-18 (#1025 / t7600#59 / TC-1991): multi-head merges with explicit
/// two-head-only strategies fail with Git exit-2 diagnostics instead of
/// `LBR-UNSUPPORTED-001` (128), participate in multi-`-s` fallback chains, and
/// restore autostashed changes cleanly on exit-2 failure.
#[test]
fn multi_head_non_octopus_strategy_attempt_and_fallback() {
    let setup = || {
        let repo = create_committed_repo_via_cli();
        let root = repo.path();
        commit_file(root, "file", "base\n", "c0");
        create_branch_commit(root, "c2", "f2", "2\n");
        create_branch_commit(root, "c3", "f3", "3\n");
        repo
    };

    // 1. Single two-head-only strategies (`recursive`, `ort`, `resolve`) exit 2
    //    with Git's two diagnostic lines and untouched HEAD/worktree.
    for strategy in ["recursive", "ort", "resolve"] {
        let repo = setup();
        let root = repo.path();
        let before = head_commit(root);
        let out = run_libra_command(&["merge", "-s", strategy, "c2", "c3"], root);
        assert_eq!(out.status.code(), Some(2), "strategy={strategy}: {out:?}");
        assert!(
            out.stdout.is_empty(),
            "strategy={strategy} expected empty stdout, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("error: Not handling anything other than two heads merge."),
            "strategy={strategy} stderr:\n{stderr}"
        );
        assert!(
            stderr.contains(&format!("Merge with strategy {strategy} failed.")),
            "strategy={strategy} stderr:\n{stderr}"
        );
        assert_eq!(head_commit(root), before);
        assert!(!root.join("f2").exists() && !root.join("f3").exists());
    }

    // 2. Multi-`-s` fallback `-s recursive -s octopus c2 c3` rewinds and succeeds via octopus.
    let repo_ok = setup();
    let p_ok = repo_ok.path();
    let out_ok = run_libra_command(
        &[
            "merge",
            "-s",
            "recursive",
            "-s",
            "octopus",
            "c2",
            "c3",
            "--no-verify",
        ],
        p_ok,
    );
    assert_cli_success(&out_ok, "multi-head -s recursive -s octopus");
    let stdout_ok = String::from_utf8_lossy(&out_ok.stdout);
    assert!(
        stdout_ok.contains("Trying merge strategy recursive..."),
        "{stdout_ok}"
    );
    assert!(
        stdout_ok.contains("Rewinding the tree to pristine..."),
        "{stdout_ok}"
    );
    assert!(
        stdout_ok.contains("Trying merge strategy octopus..."),
        "{stdout_ok}"
    );
    assert!(
        stdout_ok.contains("Merge made by the 'octopus' strategy."),
        "{stdout_ok}"
    );
    assert!(
        String::from_utf8_lossy(&out_ok.stderr)
            .contains("error: Not handling anything other than two heads merge."),
        "{}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    assert_eq!(commit_parents(p_ok).len(), 3);
    assert!(p_ok.join("f2").is_file() && p_ok.join("f3").is_file());

    // 3. Multi-`-s` fallback `-s ort -s resolve c2 c3` fails all strategies with exit 2.
    let repo_fail = setup();
    let p_fail = repo_fail.path();
    let before_fail = head_commit(p_fail);
    let out_fail = run_libra_command(&["merge", "-s", "ort", "-s", "resolve", "c2", "c3"], p_fail);
    assert_eq!(out_fail.status.code(), Some(2), "{out_fail:?}");
    let stdout_fail = String::from_utf8_lossy(&out_fail.stdout);
    assert!(
        stdout_fail.contains("Trying merge strategy ort..."),
        "{stdout_fail}"
    );
    assert!(
        stdout_fail.contains("Rewinding the tree to pristine..."),
        "{stdout_fail}"
    );
    assert!(
        stdout_fail.contains("Trying merge strategy resolve..."),
        "{stdout_fail}"
    );
    let stderr_fail = String::from_utf8_lossy(&out_fail.stderr);
    assert!(
        stderr_fail.contains("Not handling anything other than two heads merge."),
        "{stderr_fail}"
    );
    assert!(
        stderr_fail.contains("No merge strategy handled the merge."),
        "{stderr_fail}"
    );
    assert_eq!(head_commit(p_fail), before_fail);

    // 4. TC-1991: `-s recursive --autostash c2 c3` on dirty worktree stashes, fails exit 2,
    //    re-applies autostash, preserves worktree edits, and leaves `stash list` empty.
    let repo_stash = setup();
    let p_stash = repo_stash.path();
    let before_stash = head_commit(p_stash);
    fs::write(p_stash.join("file"), "base\ndirty\n").unwrap();
    let out_stash = run_libra_command(
        &["merge", "-s", "recursive", "--autostash", "c2", "c3"],
        p_stash,
    );
    assert_eq!(out_stash.status.code(), Some(2), "{out_stash:?}");
    let stdout_stash = String::from_utf8_lossy(&out_stash.stdout);
    assert!(
        stdout_stash.contains("Created autostash: "),
        "stdout:\n{stdout_stash}"
    );
    let stderr_stash = String::from_utf8_lossy(&out_stash.stderr);
    assert!(
        stderr_stash.contains("Not handling anything other than two heads merge."),
        "stderr:\n{stderr_stash}"
    );
    assert!(
        stderr_stash.contains("Merge with strategy recursive failed."),
        "stderr:\n{stderr_stash}"
    );
    assert!(
        stderr_stash.contains("Applied autostash."),
        "stderr:\n{stderr_stash}"
    );
    assert_eq!(head_commit(p_stash), before_stash);
    assert_eq!(
        fs::read_to_string(p_stash.join("file")).unwrap(),
        "base\ndirty\n"
    );
    assert_eq!(stash_list_len(p_stash), 0, "stash list must remain empty");
    assert!(!p_stash.join(".libra/merge-autostash.json").exists());
}

fn stash_list_len(p: &Path) -> usize {
    let out = run_libra_command(&["stash", "list"], p);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

#[test]
fn test_merge_autostash_clean_merge_reapplies() {
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    // Clean tree: strict no-op (no stash, normal merge).
    let out = run_libra_command(&["--json", "merge", "feature", "--autostash"], p);
    assert_cli_success(&out, "clean-tree autostash merge");
    let json = parse_json_stdout(&out);
    assert!(
        json["data"].get("autostash").is_none(),
        "clean tree adds no autostash marker: {json}"
    );
    // Re-merge with a dirty tree in a fresh repo.
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    std::fs::write(p.join("base.txt"), "dirty edit\n").unwrap();
    let out = run_libra_command(&["--json", "merge", "feature", "--autostash"], p);
    assert_cli_success(&out, "dirty autostash merge");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["autostash"].as_str(),
        Some("applied"),
        "{json}"
    );
    // The dirty edit is back, and the stash list is empty (never entered).
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "dirty edit\n"
    );
    assert_eq!(stash_list_len(p), 0, "autostash never enters stash list");
    // The merge result is present too.
    assert!(p.join("feature.txt").exists());
}

#[test]
fn test_merge_autostash_restores_staged_and_worktree_layers() {
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    std::fs::write(p.join("base.txt"), "staged only\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "stage edit");
    std::fs::write(p.join("base.txt"), "base\n").unwrap();

    let out = run_libra_command(&["merge", "feature", "--autostash"], p);
    assert_cli_success(&out, "layered autostash merge");
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "base\n"
    );

    let staged = run_libra_command(&["ls-files", "--stage", "base.txt"], p);
    assert_cli_success(&staged, "inspect restored staged entry");
    let staged = String::from_utf8(staged.stdout).unwrap();
    let staged_oid = staged
        .split_whitespace()
        .nth(1)
        .expect("stage row has object id");
    let blob = run_libra_command(&["cat-file", "-p", staged_oid], p);
    assert_cli_success(&blob, "read restored staged blob");
    assert_eq!(blob.stdout, b"staged only\n");
}

#[test]
fn test_merge_autostash_conflict_holds_then_abort_restores() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    let out = run_libra_command(&["merge", "feature", "--autostash"], p);
    assert_eq!(out.status.code(), Some(1), "conflict exits 128");
    // Held: dirty changes absent from the conflicted tree, stash list empty.
    assert!(
        !p.join("unrelated.txt").exists(),
        "held autostash removes the dirty file from the conflict worktree"
    );
    assert_eq!(stash_list_len(p), 0, "held autostash not in stash list");
    assert!(
        p.join(".libra/merge-autostash.json").exists(),
        "sidecar holds the stash"
    );
    assert_cli_success(
        &run_libra_command(&["maintenance", "run", "--task", "gc"], p),
        "gc preserves held merge autostash",
    );
    // --abort restores the pre-merge tree AND re-applies the autostash.
    let abort = run_libra_command(&["--json", "merge", "--abort"], p);
    assert_cli_success(&abort, "abort");
    let json = parse_json_stdout(&abort);
    assert_eq!(
        json["data"]["autostash"].as_str(),
        Some("applied"),
        "{json}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "precious\n"
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
}

/// M-SEQ S6 (#477 HF-26): `reset --hard` after a conflicted `--autostash`
/// merge promotes the held commit into the visible stash list.
#[test]
fn test_reset_hard_after_merge_conflict_promotes_autostash() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    let out = run_libra_command(&["merge", "feature", "--autostash"], p);
    assert_eq!(out.status.code(), Some(1), "conflict exits 128");
    assert_eq!(stash_list_len(p), 0, "held autostash not yet in stash list");
    assert!(p.join(".libra/merge-autostash.json").exists());
    let reset = run_libra_command(&["reset", "--hard"], p);
    assert_cli_success(&reset, "reset --hard");
    let stderr = String::from_utf8_lossy(&reset.stderr);
    assert!(
        stderr.contains("Autostash exists; creating a new stash entry."),
        "MP2-06 AC1 (t7600#64 / TC-1824): missing verbatim autostash notice:\n{stderr}"
    );
    assert!(
        stderr.contains("Your changes are safe in the stash."),
        "MP2-06 AC1 (t7600#64 / TC-1824): missing verbatim safe-in-stash notice:\n{stderr}"
    );
    assert!(
        !stderr.contains("warning: Autostash exists"),
        "MP2-06 AC1: must not prefix autostash notice with warning::\n{stderr}"
    );
    assert!(
        !p.join(".libra/merge-state.json").exists(),
        "merge-state.json cleared"
    );
    assert!(
        !p.join(".libra/merge-autostash.json").exists(),
        "merge-autostash.json cleared"
    );
    assert_eq!(stash_list_len(p), 1, "held autostash is now stash@{{0}}");
    assert_cli_success(&run_libra_command(&["stash", "pop"], p), "stash pop");
    assert_eq!(
        std::fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "precious\n"
    );
}

/// M-MCOMMIT MC10 (#477 HF-27): commit after a conflicted `--autostash` merge
/// applies the held autostash.
#[test]
fn test_commit_after_autostash_merge_applies_autostash() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    assert_eq!(
        run_libra_command(&["merge", "feature", "--autostash"], p)
            .status
            .code(),
        Some(1)
    );
    std::fs::write(p.join("shared.txt"), "top\nl1\nRESOLVED\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
    let committed = run_libra_command(&["commit", "-m", "finish", "--no-verify"], p);
    assert_cli_success(&committed, "MC10 commit");
    assert_eq!(commit_parents(p).len(), 2, "MC10 two parents");
    assert!(!p.join(".libra/merge-state.json").exists());
    assert!(!p.join(".libra/merge-autostash.json").exists());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&committed.stdout),
        String::from_utf8_lossy(&committed.stderr)
    );
    assert!(
        combined.contains("Applied autostash") || combined.contains("autostash"),
        "MC10 mentions autostash: {combined}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "precious\n"
    );
}

/// M-MCOMMIT MC12 (#477 HF-27): squash merge then commit uses SQUASH_MSG.
#[test]
fn test_commit_after_squash_uses_squash_message() {
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--squash", "feature"], p),
        "squash",
    );
    assert!(
        p.join(".libra/SQUASH_MSG").exists(),
        "squash writes SQUASH_MSG"
    );
    assert!(!p.join(".libra/merge-state.json").exists());
    let committed = run_libra_command(&["commit", "--no-edit", "--no-verify"], p);
    assert_cli_success(&committed, "MC12 commit");
    assert_eq!(commit_parents(p).len(), 1, "MC12 single parent");
    let cat = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    let body = String::from_utf8_lossy(&cat.stdout);
    assert!(
        body.contains("Squashed commit of the following:"),
        "MC12 squash message: {body}"
    );
    assert!(
        !p.join(".libra/SQUASH_MSG").exists(),
        "MC12 deletes SQUASH_MSG"
    );
}

#[test]
fn test_merge_autostash_conflict_resolve_continue_reapplies() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    let out = run_libra_command(&["merge", "feature", "--autostash"], p);
    assert_eq!(out.status.code(), Some(1));
    // Resolve and continue; the autostash comes back after the merge commit.
    std::fs::write(p.join("shared.txt"), "top\nl1\nRESOLVED\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add");
    let cont = run_libra_command(&["--json", "merge", "--continue"], p);
    assert_cli_success(&cont, "continue");
    let json = parse_json_stdout(&cont);
    assert_eq!(
        json["data"]["autostash"].as_str(),
        Some("applied"),
        "{json}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "precious\n"
    );
    assert_eq!(stash_list_len(p), 0);
}

#[test]
fn test_merge_autostash_restart_preserves_held_stash() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    let out = run_libra_command(&["merge", "feature", "--autostash"], p);
    assert_eq!(out.status.code(), Some(1));
    // Restart re-conflicts; the held stash must survive (not demoted).
    let restart = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(restart.status.code(), Some(1), "re-conflicts");
    assert_eq!(stash_list_len(p), 0, "held stash NOT demoted by restart");
    assert!(
        p.join(".libra/merge-autostash.json").exists(),
        "sidecar survives restart"
    );
    // Abort finally restores everything.
    assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "abort");
    assert_eq!(
        std::fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "precious\n"
    );
}

#[test]
fn test_merge_autostash_start_failure_restores_immediately() {
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    std::fs::write(p.join("base.txt"), "dirty edit\n").unwrap();
    // --ff-only on diverged branches is refused AFTER the stash was taken:
    // the dirty tree must be restored before the error propagates.
    let out = run_libra_command(&["merge", "feature", "--ff-only", "--autostash"], p);
    assert!(!out.status.success(), "ff-only diverged refused");
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "dirty edit\n",
        "start failure restores the dirty tree"
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
    assert_eq!(stash_list_len(p), 0);
}

#[test]
fn test_merge_autostash_config_and_validation() {
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    // merge.autostash=true enables without the flag.
    assert_cli_success(
        &run_libra_command(&["config", "merge.autostash", "true"], p),
        "set config",
    );
    std::fs::write(p.join("base.txt"), "dirty edit\n").unwrap();
    let out = run_libra_command(&["--json", "merge", "feature"], p);
    assert_cli_success(&out, "config-enabled autostash");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["autostash"].as_str(),
        Some("applied"),
        "{json}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "dirty edit\n"
    );
    // Invalid config value is a HARD error (not silently off).
    let temp_repo = create_diverged_repo_clean();
    let p = temp_repo.path();
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file(p, "base.txt", "feature base\n", "feature touches base");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.autostash", "sometimes"], p),
        "set bad config",
    );
    std::fs::write(p.join("base.txt"), "dirty edit\n").unwrap();
    let out = run_libra_command(&["merge", "feature"], p);
    assert!(!out.status.success(), "invalid merge.autostash is fatal");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("merge.autostash"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // --no-autostash overrides the (invalid) config: merge refuses the
    // overlapping dirty file via the normal overlap guard instead.
    let out = run_libra_command(&["merge", "feature", "--no-autostash"], p);
    assert!(!out.status.success());
    assert!(
        std::fs::read_to_string(p.join("base.txt")).unwrap() == "dirty edit\n",
        "no-autostash leaves the tree alone"
    );
    // clap exclusions.
    let out = run_libra_command(&["merge", "--continue", "--autostash"], p);
    assert_eq!(out.status.code(), Some(129));
    let out = run_libra_command(&["merge", "feature", "--dry-run", "--autostash"], p);
    assert_eq!(out.status.code(), Some(129));
}

/// Regression: `Commit::from_tree_id` hardcodes `mega <admin@mega.org>` as both
/// author and committer. Every merge-commit path used it, so merge commits
/// silently discarded `user.name` / `user.email`. All three paths must now carry
/// the configured identity.
#[tokio::test]
#[serial(cwd)]
async fn test_merge_commit_carries_configured_identity() {
    for (label, extra_args) in [
        ("three-way", Vec::new()),
        ("no-ff", vec!["--no-ff"]),
        ("ours-strategy", vec!["-s", "ours"]),
    ] {
        let temp_repo = create_committed_repo_via_cli();
        let temp_path = temp_repo.path();

        assert_cli_success(
            &run_libra_command(&["branch", "feature"], temp_path),
            "create feature",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], temp_path),
            "checkout feature",
        );
        commit_file(temp_path, "feature.txt", "feature\n", "feature commit");
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], temp_path),
            "checkout main",
        );
        commit_file(temp_path, "main.txt", "main\n", "main commit");

        let mut args = vec!["merge", "feature"];
        args.extend_from_slice(&extra_args);
        assert_cli_success(&run_libra_command(&args, temp_path), label);

        let _guard = ChangeDirGuard::new(temp_path);
        let head = Head::current_commit().await.expect("merge moved HEAD");
        let commit: Commit = load_object(&head).expect("load merge commit");
        assert_eq!(
            commit.parent_commit_ids.len(),
            2,
            "{label} should record two parents"
        );
        assert_eq!(
            (
                commit.author.name.as_str(),
                commit.author.email.as_str(),
                commit.committer.name.as_str(),
                commit.committer.email.as_str(),
            ),
            (
                "Test User",
                "test@example.com",
                "Test User",
                "test@example.com",
            ),
            "{label} merge commit must use the configured identity, not the hardcoded default"
        );
    }
}

/// `-m` overrides the message of a conflicted merge; it must also carry the
/// configured identity. `--edit` is covered separately in message_options.
#[tokio::test]
#[serial(cwd)]
async fn test_merge_continue_accepts_message_override_and_configured_identity() {
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], temp_path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], temp_path),
        "checkout feature",
    );
    commit_file(temp_path, "tracked.txt", "feature change\n", "feature");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], temp_path),
        "checkout main",
    );
    commit_file(temp_path, "tracked.txt", "main change\n", "main");

    // Conflict, then resolve.
    assert_eq!(
        run_libra_command(&["merge", "feature"], temp_path)
            .status
            .code(),
        Some(1)
    );
    std::fs::write(temp_path.join("tracked.txt"), "resolved\n").expect("write resolution");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], temp_path),
        "stage resolution",
    );

    assert_cli_success(
        &run_libra_command(
            &["merge", "--continue", "-m", "custom merge subject"],
            temp_path,
        ),
        "merge continue with -m",
    );

    let _guard = ChangeDirGuard::new(temp_path);
    let head = Head::current_commit().await.expect("continue moved HEAD");
    let commit: Commit = load_object(&head).expect("load continued merge commit");
    assert_eq!(commit.parent_commit_ids.len(), 2);
    let (message, _) = parse_commit_msg(&commit.message);
    assert!(
        message.starts_with("custom merge subject"),
        "-m must override the message stored at merge start, got: {}",
        commit.message
    );
    assert!(
        !message.contains("Merge feature into main"),
        "the stored default must not survive the override, got: {}",
        commit.message
    );
    assert_eq!(
        (commit.author.name.as_str(), commit.author.email.as_str()),
        ("Test User", "test@example.com"),
        "continued merge commit must use the configured identity"
    );
}

// ── ADR-MG-01 gitlink (submodule) fail-closed ────────────────────────────────
//
// Libra is a monorepo client and never merges submodule content. A three-way
// merge that would have to ARBITRATE a `160000` gitlink is refused before
// anything is written; a gitlink all three sides already agree on is carried
// through untouched. `merge`, `rebase` and `cherry-pick` share one guard, so
// the refusal text is identical apart from the operation name.

/// The submodule pointer the fixtures start from. A gitlink names a commit of
/// ANOTHER repository, so nothing requires it to exist here — which is exactly
/// why merging one cannot be resolved locally.
const GITLINK_BASE: &str = "0123456789abcdef0123456789abcdef01234567";
/// A different pointer, used to make one side of the merge move the submodule.
const GITLINK_MOVED: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn stdout_trimmed(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Build a repository whose base commit tracks a `vendor` gitlink, with a
/// `feature` branch that adds `side.txt` and sets the gitlink to
/// `feature_gitlink`, and a `main` tip that adds `ours.txt`.
///
/// Everything is composed with plumbing (`update-index --cacheinfo` /
/// `write-tree` / `commit-tree` / `update-ref`) so no checkout ever has to
/// materialize the submodule, and `main`'s index is restored to the base tree
/// before the final commit — the fixture therefore starts from a clean status.
fn create_gitlink_repo(feature_gitlink: &str) -> tempfile::TempDir {
    create_gitlink_repo_with(feature_gitlink, false)
}

/// [`create_gitlink_repo`], optionally making both sides edit `tracked.txt` so
/// the merge stops on a real content conflict while the submodule pointer stays
/// untouched.
fn create_gitlink_repo_with(feature_gitlink: &str, conflicting: bool) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "stage the base gitlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add submodule", "--no-verify"], p),
        "commit the base gitlink",
    );
    let base = head_commit(p);

    let side_blob = {
        let out = run_libra_command(&["hash-object", "-w", "--stdin"], p);
        assert!(out.status.success(), "hash-object must succeed");
        stdout_trimmed(&out)
    };
    // `hash-object --stdin` with no stdin body hashes the empty blob, which is
    // all this fixture needs: the point is that `feature` touches a file.
    let mut stage_feature = vec![
        "update-index".to_string(),
        "--cacheinfo".to_string(),
        format!("100644,{side_blob},side.txt"),
        "--cacheinfo".to_string(),
        format!("160000,{feature_gitlink},vendor"),
    ];
    if conflicting {
        let their_tracked = {
            let out =
                run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, "theirs edit\n");
            assert!(out.status.success(), "hash-object must succeed");
            stdout_trimmed(&out)
        };
        stage_feature.push("--cacheinfo".to_string());
        stage_feature.push(format!("100644,{their_tracked},tracked.txt"));
    }
    let stage_feature: Vec<&str> = stage_feature.iter().map(String::as_str).collect();
    assert_cli_success(
        &run_libra_command(&stage_feature, p),
        "stage the feature tree",
    );
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let feature = {
        let out = run_libra_command(&["commit-tree", &tree, "-p", &base, "-m", "feature"], p);
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/feature", &feature], p),
        "create refs/heads/feature",
    );

    // Put main's index back to the base tree: `side.txt` was only ever an index
    // entry, and the gitlink goes back to the pointer the base commit records.
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "side.txt"], p),
        "unstage side.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "restore the base gitlink",
    );

    std::fs::write(p.join("ours.txt"), "ours\n").expect("write ours.txt");
    assert_cli_success(&run_libra_command(&["add", "ours.txt"], p), "add ours.txt");
    if conflicting {
        std::fs::write(p.join("tracked.txt"), "ours edit\n").expect("write tracked.txt");
        assert_cli_success(
            &run_libra_command(&["add", "tracked.txt"], p),
            "add tracked.txt",
        );
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
        "commit ours",
    );

    repo
}

/// The `vendor` line of `libra ls-tree <rev>`, or `None` when the tree has no
/// such entry (which is what the silent-drop bug used to produce).
fn gitlink_tree_line(p: &Path, rev: &str) -> Option<String> {
    let out = run_libra_command(&["ls-tree", rev], p);
    assert_cli_success(&out, "ls-tree");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.ends_with("\tvendor"))
        .map(|line| line.to_string())
}

#[test]
fn merge_gitlink_divergent_pointer_is_refused_before_any_write() {
    let repo = create_gitlink_repo(GITLINK_MOVED);
    let p = repo.path();
    let head_before = head_commit(p);

    let output = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert!(
        stderr.contains("'vendor'"),
        "the refusal must name the gitlink path, got: {stderr}"
    );
    assert!(
        stderr.contains("Libra does not support submodules"),
        "the refusal must say why it cannot be resolved, got: {stderr}"
    );
    // Fail-closed means fail BEFORE writing: no merge state, no moved HEAD, and
    // nothing from the other side staged or materialized.
    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "a refused merge must not record merge state"
    );
    assert!(
        !p.join("side.txt").exists(),
        "a refused merge must not write the other side's files"
    );
}

#[test]
fn merge_gitlink_agreed_pointer_passes_through_untouched() {
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();

    let output = run_libra_command(&["merge", "feature"], p);
    assert_cli_success(&output, "a submodule no side moved needs no decision");

    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "the merge result must keep the submodule pointer verbatim"
    );
    // Regression guard for the silent-drop this card removed: the merge must
    // also leave the repository clean, i.e. the index still records the gitlink.
    let status = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&status, "status after merge");
    assert!(
        !String::from_utf8_lossy(&status.stdout).contains("vendor"),
        "the carried-through submodule must not show up as a change"
    );
}

#[test]
fn merge_gitlink_rebase_consumer_refuses_divergent_pointer() {
    let repo = create_gitlink_repo(GITLINK_MOVED);
    let p = repo.path();

    let head_before = head_commit(p);
    let output = run_libra_command(&["rebase", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    // Same shared guard as merge: identical wording apart from the operation.
    assert!(
        stderr.contains(
            "rebase would have to merge the submodule (gitlink) entry 'vendor': Libra does not support submodules"
        ),
        "rebase must refuse through the shared gitlink guard, got: {stderr}"
    );
    // The refusal must land before the start path's writes: the aux sidecar,
    // the HEAD detach, and the rebase state row.
    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert!(
        !p.join(".libra").join("rebase-aux.json").exists(),
        "a refused rebase must not write the aux sidecar"
    );
    assert!(
        !p.join("side.txt").exists(),
        "a refused rebase must not materialize the replayed side"
    );
    let status = run_libra_command(&["status", "--short", "--branch"], p);
    assert_cli_success(&status, "status after a refused rebase");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("## main"),
        "a refused rebase must leave the branch checked out, not a detached HEAD"
    );
}

#[test]
fn merge_gitlink_rebase_consumer_passes_through_agreed_pointer() {
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();

    let output = run_libra_command(&["rebase", "feature"], p);
    assert_cli_success(&output, "rebase over an unchanged submodule");

    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "the replayed commit must keep the submodule pointer verbatim"
    );
}

#[test]
fn merge_gitlink_cherry_pick_consumer_refuses_divergent_pointer() {
    let repo = create_gitlink_repo(GITLINK_MOVED);
    let p = repo.path();
    let feature = {
        let out = run_libra_command(&["rev-parse", "feature"], p);
        assert_cli_success(&out, "rev-parse feature");
        stdout_trimmed(&out)
    };

    let head_before = head_commit(p);
    let output = run_libra_command(&["cherry-pick", &feature], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert!(
        stderr.contains(
            "cherry-pick would have to merge the submodule (gitlink) entry 'vendor': Libra does not support submodules"
        ),
        "cherry-pick must refuse through the shared gitlink guard, got: {stderr}"
    );
    // Refused before the first index/worktree/state write.
    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert!(
        !p.join("side.txt").exists(),
        "a refused pick must not materialize the picked side"
    );
    let status = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&status, "status after a refused cherry-pick");
    assert!(
        !String::from_utf8_lossy(&status.stdout).contains("side.txt"),
        "a refused pick must not stage the picked side"
    );
}

#[test]
fn merge_gitlink_cherry_pick_consumer_passes_through_agreed_pointer() {
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    let feature = {
        let out = run_libra_command(&["rev-parse", "feature"], p);
        assert_cli_success(&out, "rev-parse feature");
        stdout_trimmed(&out)
    };

    let output = run_libra_command(&["cherry-pick", &feature], p);
    assert_cli_success(&output, "cherry-pick over an unchanged submodule");

    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "the picked commit must keep the submodule pointer verbatim"
    );
}

#[test]
fn merge_gitlink_agreed_pointer_survives_conflict_and_continue() {
    let repo = create_gitlink_repo_with(GITLINK_BASE, true);
    let p = repo.path();

    let conflicted = run_libra_command(&["merge", "feature"], p);
    let (_, report) = parse_cli_error_stderr(&conflicted.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-002",
        "the fixture must stop on a real content conflict, not on the submodule"
    );

    std::fs::write(p.join("tracked.txt"), "resolved\n").expect("resolve the conflict");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "stage the resolution",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue", "--no-verify"], p),
        "finish the conflicted merge",
    );

    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "a submodule carried across a CONFLICTED merge must survive --continue"
    );
}

#[test]
fn merge_gitlink_divergent_pointer_refused_before_autostash_writes() {
    // The three-way engine's own gate runs after `--autostash` has created a
    // stash commit, fsynced its sidecar, and reset the working tree — so the
    // refusal has to happen in the wrapper, ahead of all three (ADR-MG-01 G1).
    let repo = create_gitlink_repo(GITLINK_MOVED);
    let p = repo.path();
    std::fs::write(p.join("tracked.txt"), "dirty\n").expect("dirty the worktree");

    let output = run_libra_command(&["merge", "--autostash", "feature"], p);
    let (_, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).expect("read tracked.txt"),
        "dirty\n",
        "the refused merge must not have stashed and reset the working tree"
    );
    assert!(
        !p.join(".libra").join("merge-autostash.json").exists(),
        "a refused merge must not leave an autostash sidecar"
    );
    let stash = run_libra_command(&["stash", "list"], p);
    assert_cli_success(&stash, "stash list after a refused merge");
    assert!(
        String::from_utf8_lossy(&stash.stdout).trim().is_empty(),
        "a refused merge must not create a stash entry"
    );
}

#[test]
fn merge_gitlink_agreed_pointer_survives_a_conflicted_rebase_replay() {
    // A replay that BOTH carries a pass-through gitlink and stops on a real
    // content conflict: the conflict path stages and materializes the merged
    // entries, and a submodule pointer has no blob to write.
    let repo = create_gitlink_repo_with(GITLINK_BASE, true);
    let p = repo.path();

    let conflicted = run_libra_command(&["rebase", "feature"], p);
    let (_, report) = parse_cli_error_stderr(&conflicted.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-001",
        "the fixture must stop on a content conflict, not on the submodule"
    );

    std::fs::write(p.join("tracked.txt"), "resolved\n").expect("resolve the conflict");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "stage the resolution",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--continue"], p),
        "finish the conflicted rebase",
    );

    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "a submodule carried across a CONFLICTED replay must survive --continue"
    );
}

#[test]
fn merge_gitlink_hard_reset_restores_a_tree_carrying_a_pointer() {
    // `reset --hard` rebuilds the index from the tree and restores the working
    // tree from it; a gitlink names a SUBMODULE's commit, which is not an
    // object of this repository, so neither step may ask for it as a blob.
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    std::fs::write(p.join("ours.txt"), "dirty\n").expect("dirty a tracked file");
    // A user who checked the submodule out by hand: the gitlink path is a real
    // DIRECTORY, so the removal loop must not try to unlink it and the
    // untracked-overwrite check must not count its contents.
    std::fs::create_dir_all(p.join("vendor")).expect("materialize the submodule directory");
    std::fs::write(p.join("vendor").join("inner.txt"), "submodule\n").expect("submodule content");

    let output = run_libra_command(&["reset", "--hard", "HEAD"], p);
    assert_cli_success(&output, "hard reset in a repository carrying a gitlink");
    assert!(
        p.join("vendor").join("inner.txt").exists(),
        "a checked-out submodule directory is not Libra's to delete"
    );

    assert_eq!(
        std::fs::read_to_string(p.join("ours.txt")).expect("read ours.txt"),
        "ours\n",
        "the hard reset must still restore ordinary files"
    );
    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "the submodule pointer stays in the tree"
    );
    let files = run_libra_command(&["ls-files", "-s"], p);
    assert_cli_success(&files, "ls-files after a hard reset");
    assert!(
        String::from_utf8_lossy(&files.stdout)
            .lines()
            .any(|line| line.starts_with("160000") && line.ends_with("vendor")),
        "the rebuilt index keeps the gitlink entry"
    );
}

/// `main` carries `vendor` at [`GITLINK_BASE`]; `feature` is a DIRECT CHILD of
/// it that moves the pointer to [`GITLINK_MOVED`]. HEAD stays on `main`, so the
/// branch is an ancestor of `feature` — the shape `rebase` fast-forwards and
/// `cherry-pick --ff` fast-forwards, neither of which arbitrates anything.
fn create_gitlink_fast_forward_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "stage the base gitlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add submodule", "--no-verify"], p),
        "commit the base gitlink",
    );
    let base = head_commit(p);

    let side_blob = {
        let out = run_libra_command(&["hash-object", "-w", "--stdin"], p);
        assert!(out.status.success(), "hash-object must succeed");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("100644,{side_blob},side.txt"),
                "--cacheinfo",
                &format!("160000,{GITLINK_MOVED},vendor"),
            ],
            p,
        ),
        "stage the child tree",
    );
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let child = {
        let out = run_libra_command(
            &["commit-tree", &tree, "-p", &base, "-m", "move submodule"],
            p,
        );
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/feature", &child], p),
        "create refs/heads/feature",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "side.txt"], p),
        "unstage side.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "restore the base gitlink",
    );

    repo
}

#[test]
fn merge_gitlink_fast_forward_rebase_adopts_a_moved_pointer() {
    // A rebase whose merge base IS the branch tip fast-forwards onto the
    // upstream tree wholesale: nothing is arbitrated, so a MOVED submodule
    // pointer must be adopted rather than refused.
    let repo = create_gitlink_fast_forward_repo();
    let p = repo.path();

    let output = run_libra_command(&["rebase", "feature"], p);
    assert_cli_success(&output, "fast-forward rebase over a moved submodule");

    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_MOVED}\tvendor").as_str()),
        "the fast-forward adopts the upstream pointer"
    );
}

#[test]
fn merge_gitlink_fast_forward_pick_adopts_a_moved_pointer_only_with_ff() {
    // `cherry-pick --ff` on a direct child of HEAD advances HEAD without
    // replaying, so it decides nothing and a moved pointer is adopted. The same
    // pick WITHOUT `--ff` performs a three-way apply and must be refused — the
    // preflight has to tell the two apart.
    let repo = create_gitlink_fast_forward_repo();
    let p = repo.path();
    let child = {
        let out = run_libra_command(&["rev-parse", "feature"], p);
        assert_cli_success(&out, "rev-parse feature");
        stdout_trimmed(&out)
    };

    let replayed = run_libra_command(&["cherry-pick", &child], p);
    let (_, report) = parse_cli_error_stderr(&replayed.stderr);
    assert_eq!(
        report.error_code, "LBR-UNSUPPORTED-001",
        "a replaying pick still has to arbitrate the moved pointer"
    );

    let output = run_libra_command(&["cherry-pick", "--ff", &child], p);
    assert_cli_success(&output, "fast-forward pick over a moved submodule");
    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_MOVED}\tvendor").as_str()),
        "the fast-forward pick adopts the moved pointer"
    );
}

/// Run `git` in `cwd`, asserting success. Used only by the `pull --rebase`
/// fixture below: `pull` needs a real remote, and git is the one tool that can
/// author a gitlink-bearing history on the far side.
fn git_in(args: &[&str], cwd: &Path) -> String {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git output is utf8")
        .trim()
        .to_string()
}

#[test]
fn merge_gitlink_pull_rebase_refuses_before_its_autostash() {
    // `pull --rebase` is a SECOND entry into the replay and pushes its own
    // autostash before handing off, so the refusal has to come from `pull`
    // itself — the gate inside the rebase start path would already be too late.
    let temp_root = tempfile::tempdir().expect("temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git_in(
        &["init", "--bare", remote_dir.to_str().unwrap()],
        temp_root.path(),
    );
    git_in(&["init", work_dir.to_str().unwrap()], temp_root.path());
    git_in(&["config", "user.name", "Libra Tester"], &work_dir);
    git_in(&["config", "user.email", "tester@example.com"], &work_dir);

    std::fs::write(work_dir.join("README.md"), "hello\n").expect("write README");
    git_in(&["add", "README.md"], &work_dir);
    git_in(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{GITLINK_BASE},vendor"),
        ],
        &work_dir,
    );
    git_in(&["commit", "-m", "initial commit"], &work_dir);
    let branch = git_in(&["rev-parse", "--abbrev-ref", "HEAD"], &work_dir);
    git_in(
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        &work_dir,
    );
    git_in(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    let local = tempfile::tempdir().expect("local repo");
    let p = local.path();
    assert_cli_success(&run_libra_command(&["init"], p), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Libra Tester"], p),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], p),
        "set user.email",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
            p,
        ),
        "remote add",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], p),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "branch.main.merge",
                &format!("refs/heads/{branch}"),
            ],
            p,
        ),
        "set branch.main.merge",
    );
    assert_cli_success(&run_libra_command(&["pull"], p), "initial pull");
    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "the fetched history carries the submodule pointer"
    );

    // Diverge: a local commit, and a remote commit that MOVES the pointer.
    std::fs::write(p.join("local.txt"), "local\n").expect("write local.txt");
    assert_cli_success(
        &run_libra_command(&["add", "local.txt"], p),
        "add local.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local work", "--no-verify"], p),
        "local commit",
    );
    let head_before = head_commit(p);

    git_in(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{GITLINK_MOVED},vendor"),
        ],
        &work_dir,
    );
    std::fs::write(work_dir.join("remote.txt"), "remote\n").expect("write remote.txt");
    git_in(&["add", "remote.txt"], &work_dir);
    git_in(&["commit", "-m", "move submodule"], &work_dir);
    git_in(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    std::fs::write(p.join("local.txt"), "dirty\n").expect("dirty the worktree");
    let output = run_libra_command(&["pull", "--rebase", "--autostash"], p);
    let (_, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert_eq!(
        std::fs::read_to_string(p.join("local.txt")).expect("read local.txt"),
        "dirty\n",
        "the refused pull must not have stashed and reset the working tree"
    );
    let stash = run_libra_command(&["stash", "list"], p);
    assert_cli_success(&stash, "stash list after a refused pull --rebase");
    assert!(
        String::from_utf8_lossy(&stash.stdout).trim().is_empty(),
        "a refused pull must not create a stash entry"
    );
}

/// `main` has no submodule; `feature` is a direct child that ADDS `vendor` at
/// [`GITLINK_BASE`]. HEAD stays on `main`, so the merge fast-forwards.
fn create_gitlink_adding_fast_forward_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = head_commit(p);

    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "stage the gitlink",
    );
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let child = {
        let out = run_libra_command(
            &["commit-tree", &tree, "-p", &base, "-m", "add submodule"],
            p,
        );
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/feature", &child], p),
        "create refs/heads/feature",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "vendor"], p),
        "unstage the gitlink",
    );

    repo
}

#[test]
fn merge_gitlink_refuses_to_replace_an_untracked_file_at_the_pointer_path() {
    // Materializing a `160000` entry creates a DIRECTORY placeholder, which
    // would delete a plain file sitting exactly there. That path is matched
    // exactly (files UNDER a submodule directory belong to the submodule and
    // are not overwritten), and the refusal lands before HEAD moves.
    let repo = create_gitlink_adding_fast_forward_repo();
    let p = repo.path();
    std::fs::write(p.join("vendor"), "not a submodule\n").expect("write untracked file");
    let head_before = head_commit(p);

    let output = run_libra_command(&["merge", "feature"], p);
    let (_, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert_eq!(head_commit(p), head_before, "HEAD must not move");
    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the untracked file"),
        "not a submodule\n",
        "the untracked file must survive the refusal"
    );
}

#[test]
fn merge_gitlink_leaves_a_checked_out_submodule_directory_untouched() {
    // The same fast-forward, but the path is a real submodule checkout: its
    // files are untracked and live UNDER the pointer, so they neither block the
    // merge nor get deleted by it.
    let repo = create_gitlink_adding_fast_forward_repo();
    let p = repo.path();
    std::fs::create_dir_all(p.join("vendor")).expect("materialize the submodule");
    std::fs::write(p.join("vendor").join("inner.txt"), "submodule\n").expect("submodule content");

    let output = run_libra_command(&["merge", "feature"], p);
    assert_cli_success(&output, "fast-forward adopting a checked-out submodule");

    assert_eq!(
        std::fs::read_to_string(p.join("vendor").join("inner.txt")).expect("read submodule file"),
        "submodule\n",
        "the submodule checkout is not Libra's to touch"
    );
    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "the pointer is adopted"
    );
}

/// [`create_gitlink_repo`] plus a `dropped` branch: a direct child of HEAD whose
/// tree no longer declares `vendor`.
fn create_gitlink_dropping_repo() -> tempfile::TempDir {
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    let base = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "vendor"], p),
        "stage the removal",
    );
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let child = {
        let out = run_libra_command(
            &["commit-tree", &tree, "-p", &base, "-m", "drop submodule"],
            p,
        );
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/dropped", &child], p),
        "create refs/heads/dropped",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "restore the gitlink",
    );
    repo
}

#[test]
fn merge_gitlink_fast_forward_dropping_a_pointer_refuses_before_moving_head() {
    // `restore` refuses to replace a NON-EMPTY materialized submodule directory
    // (its own long-standing contract). The fast-forward restores AFTER moving
    // the ref, so that refusal has to be raised beforehand — otherwise the
    // branch ends up ahead of the index and the working tree.
    let repo = create_gitlink_dropping_repo();
    let p = repo.path();
    std::fs::create_dir_all(p.join("vendor")).expect("materialize the submodule");
    std::fs::write(p.join("vendor").join("inner.txt"), "submodule\n").expect("submodule content");
    let head_before = head_commit(p);

    let output = run_libra_command(&["merge", "dropped"], p);
    let (stderr, _) = parse_cli_error_stderr(&output.stderr);

    assert!(
        stderr.contains("refusing to replace non-empty worktree directory 'vendor'"),
        "the refusal must name the submodule directory, got: {stderr}"
    );
    assert_eq!(
        head_commit(p),
        head_before,
        "the refusal must land BEFORE the ref moves"
    );
    assert!(
        p.join("vendor").join("inner.txt").exists(),
        "the submodule checkout survives"
    );
    assert_eq!(
        gitlink_tree_line(p, "HEAD").as_deref(),
        Some(format!("160000 commit {GITLINK_BASE}\tvendor").as_str()),
        "HEAD still declares the pointer"
    );
}

#[test]
fn merge_gitlink_fast_forward_dropping_a_pointer_clears_an_empty_placeholder() {
    // With only Libra's own empty placeholder there, the same fast-forward
    // completes and HEAD, the index and the working tree all agree.
    let repo = create_gitlink_dropping_repo();
    let p = repo.path();
    std::fs::create_dir_all(p.join("vendor")).expect("materialize the placeholder");

    let output = run_libra_command(&["merge", "dropped"], p);
    assert_cli_success(&output, "fast-forward dropping an unmaterialized submodule");

    assert_eq!(
        gitlink_tree_line(p, "HEAD"),
        None,
        "the tree drops the pointer"
    );
    let files = run_libra_command(&["ls-files", "-s"], p);
    assert_cli_success(&files, "ls-files after the drop");
    assert!(
        !String::from_utf8_lossy(&files.stdout).contains("vendor"),
        "the index drops the pointer too"
    );
}

#[test]
fn merge_gitlink_restore_refuses_to_delete_an_untracked_file_at_the_pointer_path() {
    // `restore --source` materializes a `160000` entry as a directory
    // placeholder, which would remove a plain file sitting exactly there. An
    // UNTRACKED file is the user's, so the whole restore is refused before any
    // write; files BENEATH a checked-out submodule are untouched either way.
    let repo = create_gitlink_adding_fast_forward_repo();
    let p = repo.path();
    std::fs::write(p.join("vendor"), "not a submodule\n").expect("write untracked file");

    let output = run_libra_command(&["restore", "--source", "feature", "--worktree", "."], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("refusing to replace worktree path 'vendor'"),
        "the refusal must name the path, got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the untracked file"),
        "not a submodule\n",
        "the untracked file must survive"
    );
}

#[test]
fn merge_gitlink_cleanliness_gate_ignores_a_submodule_but_not_a_plain_file() {
    // The gate (`status::changes_to_be_staged`, read by
    // `switch::ensure_clean_status`) ignores the two shapes Libra expects for a
    // `160000` entry — absent (never materialized) and a directory (checked out
    // by the user) — otherwise no repository containing a submodule could merge
    // at all. A plain file at that path is neither, and must NOT be waved
    // through silently.
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "an unmaterialized submodule must not read as a dirty worktree",
    );

    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    std::fs::create_dir_all(p.join("vendor")).expect("materialize the submodule");
    std::fs::write(p.join("vendor").join("inner.txt"), "submodule\n").expect("submodule content");
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "a checked-out submodule directory must not read as a dirty worktree",
    );

    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    std::fs::write(p.join("vendor"), "not a submodule\n").expect("write a file at the path");
    let refused = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&refused.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-002",
        "a plain file where a submodule belongs is a dirty worktree, not a no-op"
    );
    assert!(
        stderr.contains("Your local changes to the following files would be overwritten by merge:")
            && stderr.contains("vendor"),
        "the gate must name the dirty worktree path, got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the file"),
        "not a submodule\n"
    );
}

#[test]
fn merge_gitlink_multi_pick_refusal_survives_a_later_empty_commit() {
    // The whole-sequence preflight stops modelling at a pick the sequencer
    // would reject for its own reason (here: an empty commit without
    // `--allow-empty`). It must still decide on what it modelled so far —
    // otherwise the divergent pointer in the FIRST pick escapes the gate and is
    // applied before the per-pick guard refuses it.
    let repo = create_gitlink_repo(GITLINK_MOVED);
    let p = repo.path();
    let diverging = {
        let out = run_libra_command(&["rev-parse", "feature"], p);
        assert_cli_success(&out, "rev-parse feature");
        stdout_trimmed(&out)
    };
    // An empty commit on top of `feature`: same tree, so the pick would stop
    // with `EmptyCommit` rather than a gitlink verdict.
    let feature_tree = {
        let out = run_libra_command(&["rev-parse", "feature^{tree}"], p);
        assert_cli_success(&out, "rev-parse feature tree");
        stdout_trimmed(&out)
    };
    let empty = {
        let out = run_libra_command(
            &[
                "commit-tree",
                &feature_tree,
                "-p",
                &diverging,
                "-m",
                "empty",
            ],
            p,
        );
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    let head_before = head_commit(p);

    let output = run_libra_command(&["cherry-pick", &diverging, &empty], p);
    let (_, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(
        report.error_code, "LBR-UNSUPPORTED-001",
        "the first pick's divergent pointer must still be refused"
    );
    assert_eq!(head_commit(p), head_before, "no pick may be applied");
}

#[test]
fn merge_gitlink_restore_refuses_a_file_left_where_the_index_records_a_pointer() {
    // "Tracked" is not enough to make a path replaceable: the index entry here
    // IS the gitlink, so the file at that path was never written by Libra and
    // is not recoverable from the object store. Only ordinary tracked content
    // may be replaced by the directory placeholder.
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    std::fs::write(p.join("vendor"), "left behind\n").expect("write a file at the path");

    let output = run_libra_command(&["restore", "--source", "HEAD", "--worktree", "."], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("refusing to replace worktree path 'vendor'"),
        "the refusal must name the path, got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the file"),
        "left behind\n"
    );
}

#[test]
fn merge_gitlink_hard_reset_keeps_a_file_left_where_the_index_records_a_pointer() {
    // `reset --hard` to a tree WITHOUT the pointer must not delete that file
    // either: Libra never materialized the submodule, so nothing at that path
    // is its to remove. (`cherry-pick --ff` delegates here.)
    let repo = create_gitlink_dropping_repo();
    let p = repo.path();
    std::fs::write(p.join("vendor"), "left behind\n").expect("write a file at the path");
    let dropped = {
        let out = run_libra_command(&["rev-parse", "dropped"], p);
        assert_cli_success(&out, "rev-parse dropped");
        stdout_trimmed(&out)
    };

    let output = run_libra_command(&["reset", "--hard", &dropped], p);
    assert_cli_success(&output, "hard reset dropping the pointer");

    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the file"),
        "left behind\n",
        "a file at a former submodule path is not Libra's to delete"
    );
}

#[test]
fn merge_gitlink_restore_refuses_to_drop_a_pointer_over_user_content() {
    // The other direction across the same path: the source no longer declares
    // the submodule, so a plain restore would REMOVE whatever is there. That
    // content is the user's — Libra never wrote it — so the restore refuses
    // before touching anything.
    let repo = create_gitlink_dropping_repo();
    let p = repo.path();
    std::fs::write(p.join("vendor"), "left behind\n").expect("write a file at the path");

    let output = run_libra_command(&["restore", "--source", "dropped", "--worktree", "."], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("refusing to replace worktree path 'vendor'"),
        "the refusal must name the path, got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the file"),
        "left behind\n"
    );
}

#[test]
fn merge_gitlink_overlay_restore_still_refuses_a_source_present_replacement() {
    // `--overlay` only suppresses DELETION of paths the source omits. A source
    // that REPLACES the submodule with an ordinary blob still writes, so the
    // guard must stay armed for it.
    let repo = create_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    let base = head_commit(p);
    let blob = {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, "replaced\n");
        assert!(out.status.success(), "hash-object must succeed");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("100644,{blob},vendor"),
            ],
            p,
        ),
        "stage a blob at the submodule path",
    );
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let replaced = {
        let out = run_libra_command(
            &["commit-tree", &tree, "-p", &base, "-m", "submodule to file"],
            p,
        );
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/replaced", &replaced], p),
        "create refs/heads/replaced",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},vendor"),
            ],
            p,
        ),
        "restore the gitlink",
    );
    std::fs::write(p.join("vendor"), "left behind\n").expect("write a file at the path");

    let output = run_libra_command(
        &[
            "restore",
            "--overlay",
            "--source",
            "replaced",
            "--worktree",
            ".",
        ],
        p,
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("refusing to replace worktree path 'vendor'"),
        "the refusal must name the path, got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("vendor")).expect("read the file"),
        "left behind\n"
    );
}

#[test]
fn merge_gitlink_fast_forward_rebase_refuses_before_moving_the_ref() {
    // `rebase`'s fast-forward branch materializes the worktree AFTER updating
    // the ref and the index, so a transition the materialization would refuse
    // (here: a non-empty submodule directory the upstream tree drops) has to be
    // caught first — otherwise the branch runs ahead of the working tree.
    let repo = create_gitlink_dropping_repo();
    let p = repo.path();
    std::fs::create_dir_all(p.join("vendor")).expect("materialize the submodule");
    std::fs::write(p.join("vendor").join("inner.txt"), "submodule\n").expect("submodule content");
    let head_before = head_commit(p);

    let output = run_libra_command(&["rebase", "dropped"], p);
    let (stderr, _) = parse_cli_error_stderr(&output.stderr);

    assert!(
        stderr.contains("refusing to replace non-empty worktree directory 'vendor'"),
        "the refusal must name the submodule directory, got: {stderr}"
    );
    assert_eq!(
        head_commit(p),
        head_before,
        "the refusal must land BEFORE the ref moves"
    );
    assert!(
        p.join("vendor").join("inner.txt").exists(),
        "the submodule checkout survives"
    );
}

// ---------------------------------------------------------------------------
// MG-02: criss-cross histories (several merge bases) and the recursive virtual
// ancestor they are folded into.
// ---------------------------------------------------------------------------

/// A criss-cross history, the shape Git's `t6024-recursive-merge.sh`
/// (git@`3cb9185f6`) is built around: two branches that merged each other, so
/// the two tips below have TWO merge bases and neither dominates the other.
///
/// ```text
///            ┌─ a(f=1) ─┐    x = merge(a, b) ── ours (adds t)
///   main(o) ─┤          ├────
///            └─ b(g=1) ─┘    y = merge(b, a) ── theirs (f=2, g=2)
/// ```
///
/// `merge_bases(ours, theirs) == {a, b}`, and the fixture is chosen so that
/// EITHER single base gives the wrong answer: relative to `a` the `g` edits on
/// both sides look divergent, relative to `b` the `f` edits do. Only the
/// recursive ancestor (`f=1, g=1`) explains both sides' history.
fn create_crisscross_repo() -> tempfile::TempDir {
    fixture_cache::standard_fixture(
        "merge-crisscross",
        include_bytes!("merge_test.rs"),
        build_crisscross_repo,
    )
}

fn build_crisscross_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("f.txt"), "0\n").expect("write f");
    std::fs::write(p.join("g.txt"), "0\n").expect("write g");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "g.txt"], p),
        "add roots",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "commit root",
    );

    for (branch, file, content) in [("a", "f.txt", "1\n"), ("b", "g.txt", "1\n")] {
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        assert_cli_success(&run_libra_command(&["branch", branch], p), "create branch");
        assert_cli_success(
            &run_libra_command(&["checkout", branch], p),
            "checkout branch",
        );
        commit_file(p, file, content, "side edit");
    }

    // The two merges have to be made from THROWAWAY branches: merging `b` into
    // `a` itself would leave `a` an ancestor of the result, and the second
    // merge would fast-forward instead of criss-crossing.
    for (from, tip, other) in [("a", "x", "b"), ("b", "y", "a")] {
        assert_cli_success(&run_libra_command(&["checkout", from], p), "checkout side");
        assert_cli_success(&run_libra_command(&["branch", tip], p), "create tip branch");
        assert_cli_success(&run_libra_command(&["checkout", tip], p), "checkout tip");
        assert_cli_success(
            &run_libra_command(&["merge", other], p),
            "criss-cross merge",
        );
    }

    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    commit_file(p, "t.txt", "ours\n", "ours-only file");

    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "checkout y");
    std::fs::write(p.join("f.txt"), "2\n").expect("write f");
    std::fs::write(p.join("g.txt"), "2\n").expect("write g");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "g.txt"], p),
        "add edits",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs edits", "--no-verify"], p),
        "commit theirs",
    );

    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    repo
}

fn read_merge_state(p: &Path) -> serde_json::Value {
    let raw = std::fs::read(p.join(".libra").join("merge-state.json"))
        .expect("merge-state.json written by a conflicted merge");
    serde_json::from_slice(&raw).expect("merge-state.json is json")
}

/// G6: with two merge bases, folding them into a virtual ancestor merges
/// cleanly where picking either single base reports a conflict.
#[test]
fn merge_crisscross_folds_both_bases_and_merges_cleanly() {
    let repo = create_crisscross_repo();
    let p = repo.path();

    let output = run_libra_command(&["--json", "merge", "y"], p);
    assert_cli_success(&output, "criss-cross merge");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["strategy"], "three-way");
    assert!(
        json["data"]["conflicted_paths"].is_null(),
        "a clean merge omits the key entirely (frozen schema): {json}"
    );
    assert_eq!(
        json["data"]["files_changed"], 2,
        "only the two files `theirs` re-edited change"
    );

    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).expect("f"),
        "2\n",
        "the virtual ancestor already carries f=1, so theirs' edit applies cleanly"
    );
    assert_eq!(std::fs::read_to_string(p.join("g.txt")).expect("g"), "2\n");
    assert_eq!(
        std::fs::read_to_string(p.join("t.txt")).expect("t"),
        "ours\n",
        "our side's own file survives"
    );

    let raw = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    assert_cli_success(&raw, "cat-file the merge commit");
    assert_eq!(
        String::from_utf8_lossy(&raw.stdout)
            .lines()
            .filter(|line| line.starts_with("parent "))
            .count(),
        2,
        "a criss-cross merge still records the two REAL parents, not the virtual ancestor"
    );
}

/// G6 (conflict half) + G7: when the sides really do diverge relative to the
/// virtual ancestor the merge conflicts as usual — and the state it writes
/// records no `base`, because a virtual ancestor is a one-shot object that must
/// not become a GC root (ADR-MG-04).
#[test]
fn merge_crisscross_conflict_records_no_virtual_base_in_the_state() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    // Diverge from the virtual ancestor (f=1) on OUR side too, so f is a real
    // both-modified conflict; g stays clean.
    commit_file(p, "f.txt", "ours-2\n", "ours re-edits f");

    let output = run_libra_command(&["merge", "y"], p);
    assert_eq!(
        output.status.code(),
        Some(1),
        "the merge conflicts (LBR-CONFLICT-002)"
    );
    let conflicted = std::fs::read_to_string(p.join("f.txt")).expect("f");
    assert!(
        conflicted.contains("<<<<<<< HEAD") && conflicted.contains("ours-2"),
        "the OUTER conflict keeps the default seven-character markers: {conflicted}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("g.txt")).expect("g"),
        "2\n",
        "the path the virtual ancestor explains still merges cleanly"
    );

    let state = read_merge_state(p);
    assert!(
        state.get("base").is_none_or(serde_json::Value::is_null),
        "the virtual ancestor is never recorded as the merge base: {state}"
    );
    assert!(
        state["conflicted_paths"]
            .as_array()
            .expect("conflicted_paths")
            .iter()
            .any(|path| path == "f.txt"),
        "the conflicted path is recorded: {state}"
    );
}

/// The single-base path is untouched by MG-02: an ordinary diverged merge still
/// records its real base and merges exactly as before.
#[test]
fn merge_crisscross_single_base_merge_is_unchanged() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "shared.txt", "base\n", "shared base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "feature.txt", "feature\n", "feature file");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "main.txt", "main\n", "main file");
    let base = head_commit(p);

    let output = run_libra_command(&["--json", "merge", "feature"], p);
    assert_cli_success(&output, "single-base merge");
    assert_eq!(parse_json_stdout(&output)["data"]["strategy"], "three-way");
    assert_ne!(head_commit(p), base, "a merge commit was created");
    assert!(p.join("feature.txt").exists() && p.join("main.txt").exists());
}

/// `--allow-unrelated-histories` keeps its virtual EMPTY base: zero merge bases
/// is still zero, not something the fold is asked to build.
#[test]
fn merge_crisscross_unrelated_histories_keep_the_empty_base() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "imported"], p),
        "orphan branch",
    );
    std::fs::write(p.join("imported.txt"), "imported\n").expect("write imported");
    assert_cli_success(&run_libra_command(&["add", "imported.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "imported root", "--no-verify"], p),
        "commit orphan",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");

    let refused = run_libra_command(&["merge", "imported"], p);
    assert_eq!(refused.status.code(), Some(128), "unrelated by default");

    let output = run_libra_command(
        &["--json", "merge", "--allow-unrelated-histories", "imported"],
        p,
    );
    assert_cli_success(&output, "unrelated merge with the empty base");
    assert_eq!(parse_json_stdout(&output)["data"]["strategy"], "three-way");
    assert!(p.join("imported.txt").exists() && p.join("tracked.txt").exists());
}

/// `--restart` recomputes the virtual ancestor from the REAL bases and lands on
/// the same conflict — the fold is deterministic (bases folded in hex order).
#[test]
fn merge_crisscross_restart_recomputes_the_virtual_ancestor() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    commit_file(p, "f.txt", "ours-2\n", "ours re-edits f");
    let ours = head_commit(p);

    assert_eq!(
        run_libra_command(&["merge", "y"], p).status.code(),
        Some(1),
        "the merge conflicts"
    );
    let first = std::fs::read_to_string(p.join("f.txt")).expect("f");
    // Overwrite the conflict resolution: --restart must discard it.
    std::fs::write(p.join("f.txt"), "hand-resolved\n").expect("resolve");

    let restarted = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(restarted.status.code(), Some(1), "the restart re-conflicts");
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).expect("f"),
        first,
        "the recomputed ancestor reproduces the same conflict byte for byte"
    );
    assert_eq!(head_commit(p), ours, "HEAD is still the pre-merge commit");
}

/// Every loose object currently on disk, as `<dir><file>` object ids.
fn loose_object_ids(p: &Path) -> std::collections::BTreeSet<String> {
    let mut ids = std::collections::BTreeSet::new();
    let objects = p.join(".libra").join("objects");
    let Ok(dirs) = std::fs::read_dir(&objects) else {
        return ids;
    };
    for dir in dirs.flatten() {
        let prefix = dir.file_name().to_string_lossy().to_string();
        if prefix.len() != 2 {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(dir.path()) {
            for file in files.flatten() {
                ids.insert(format!("{prefix}{}", file.file_name().to_string_lossy()));
            }
        }
    }
    ids
}

/// Age every loose object past the prune grace window and drive the GC
/// quarantine's two phases explicitly, the way `maintenance_test` does, instead
/// of waiting an hour.
fn prune_unreachable_objects(p: &Path) -> String {
    let objects = p.join(".libra").join("objects");
    let aged = std::process::Command::new("find")
        .arg(&objects)
        .args([
            "-type",
            "f",
            "-exec",
            "touch",
            "-t",
            "200001010000",
            "{}",
            ";",
        ])
        .status()
        .expect("spawn find");
    assert!(aged.success(), "backdate the loose objects");

    let first = run_libra_command(&["maintenance", "run", "--task", "gc"], p);
    assert_cli_success(&first, "gc quarantines the unreachable objects");
    let ledger_path = p.join(".libra").join("gc-prune-candidates.json");
    let ledger: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&ledger_path).expect("ledger")).expect("ledger json");
    let aged_ledger: serde_json::Map<String, serde_json::Value> = ledger
        .as_object()
        .expect("ledger object")
        .keys()
        .map(|oid| (oid.clone(), serde_json::json!(0)))
        .collect();
    assert!(
        !aged_ledger.is_empty(),
        "something unreachable must have been quarantined"
    );
    std::fs::write(
        &ledger_path,
        serde_json::to_vec(&serde_json::Value::Object(aged_ledger)).expect("serialize"),
    )
    .expect("age the ledger");

    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], p);
    assert_cli_success(&gc, "gc prunes without a dangling-reference error");
    String::from_utf8_lossy(&gc.stdout).to_string()
}

/// G8 + G9: the virtual ancestor is NOT a GC root. `maintenance gc` reclaims
/// the exact objects the fold created, mid-merge, without any
/// dangling-reference complaint — and `--restart` brings those same object ids
/// back, which is ADR-MG-04's whole recovery contract (the fold is
/// deterministic, so recomputation is bit-identical).
#[test]
fn merge_crisscross_gc_reclaims_the_virtual_ancestor_and_restart_recovers() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    commit_file(p, "f.txt", "ours-2\n", "ours re-edits f");

    let before_merge = loose_object_ids(p);
    assert_eq!(
        run_libra_command(&["merge", "y"], p).status.code(),
        Some(1),
        "the merge conflicts and leaves state behind"
    );
    let conflicted = std::fs::read_to_string(p.join("f.txt")).expect("f");
    let created: std::collections::BTreeSet<String> = loose_object_ids(p)
        .difference(&before_merge)
        .cloned()
        .collect();
    assert!(
        !created.is_empty(),
        "the merge writes the virtual ancestor's objects"
    );

    let target_before = read_merge_state(p)["target"].clone();
    let gc_out = prune_unreachable_objects(p);
    let after_gc = loose_object_ids(p);
    let pruned: Vec<String> = created.difference(&after_gc).cloned().collect();
    // The synthetic COMMIT is always new; its tree usually is not, because
    // folding two bases reproduces a tree an earlier merge already wrote and
    // object storage is content-addressed. What matters is that whatever the
    // fold DID add is unrooted and reclaimable.
    assert!(
        !pruned.is_empty(),
        "the virtual ancestor is unrooted, so gc takes it (created={created:?}, \
         gc said: {gc_out})"
    );
    assert_eq!(
        read_merge_state(p)["target"],
        target_before,
        "the merge state survives the prune intact — it never named the virtual ancestor, \
         so the sidecar root check has nothing to fail closed on"
    );

    // Recovery does not depend on the reclaimed objects: --restart rebuilds the
    // ancestor from the real merge bases, byte for byte.
    let restarted = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(
        restarted.status.code(),
        Some(1),
        "the restart re-runs the merge and re-conflicts"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).expect("f"),
        conflicted,
        "the ancestor recomputed after the prune is the same one"
    );
    let after_restart = loose_object_ids(p);
    let missing: Vec<&String> = pruned
        .iter()
        .filter(|oid| !after_restart.contains(*oid))
        .collect();
    assert!(
        missing.is_empty(),
        "every reclaimed object is recomputed by --restart: {missing:?}"
    );
}

/// MG-02 G10 + MG-12 G13: the additive octopus fields stay empty for a
/// single-head recursive merge, and a state file from before either extension
/// or `AUTO_MERGE` still drives `--abort` to completion.
#[test]
fn merge_crisscross_merge_state_keeps_the_older_schema_readable() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    commit_file(p, "f.txt", "ours-2\n", "ours re-edits f");
    let ours = head_commit(p);

    assert_eq!(
        run_libra_command(&["merge", "y"], p).status.code(),
        Some(1),
        "the merge conflicts"
    );
    let state = read_merge_state(p);
    let known = [
        "head_name",
        "orig_head",
        "target",
        "target_ref",
        "targets",
        "target_refs",
        "base",
        "strategy",
        "allow_unrelated_histories",
        "skip_hooks",
        "signing_policy",
        "signoff",
        "show_stat",
        "conflicted_paths",
        "message",
        "auto_merge",
        // Injected at the JSON layer by `MergeState::save` (W2 worktree
        // ownership), not part of the merge's own schema.
        "owner_scope",
    ];
    for key in state.as_object().expect("state object").keys() {
        assert!(
            known.contains(&key.as_str()),
            "the state contains an unknown field; found '{key}'"
        );
    }
    assert_eq!(state["targets"], serde_json::json!([]));
    assert_eq!(state["target_refs"], serde_json::json!([]));

    // Rewrite it in the pre-P1-07b shape (no strategy / unrelated / hook flags,
    // no base) and confirm it is still a state this binary can finish.
    let old_schema = serde_json::json!({
        "owner_scope": state["owner_scope"],
        "head_name": state["head_name"],
        "orig_head": state["orig_head"],
        "target": state["target"],
        "target_ref": state["target_ref"],
        "conflicted_paths": state["conflicted_paths"],
        "message": state["message"],
    });
    std::fs::write(
        p.join(".libra").join("merge-state.json"),
        serde_json::to_vec(&old_schema).expect("serialize"),
    )
    .expect("write old-schema state");

    let aborted = run_libra_command(&["merge", "--abort"], p);
    assert_cli_success(&aborted, "abort reads the older state schema");
    assert_eq!(head_commit(p), ours);
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).expect("f"),
        "ours-2\n"
    );
}

/// A criss-cross `--dry-run` previews the folded result and still writes
/// nothing: the fold keeps its blobs in memory and materializes no virtual
/// tree or commit when the merge is only being previewed.
#[test]
fn merge_crisscross_dry_run_previews_without_writing_objects() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    let head_before = head_commit(p);
    let objects_before = count_loose_objects(p);

    let output = run_libra_command(&["--json", "merge", "--dry-run", "y"], p);
    assert_cli_success(&output, "criss-cross dry run");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["dry_run"], true);
    assert!(
        json["data"]["would_conflict"].is_null(),
        "a clean preview omits `would_conflict` (frozen schema): {json}"
    );
    assert_eq!(json["data"]["files_changed"], 2);

    assert_eq!(count_loose_objects(p), objects_before, "no objects written");
    assert_eq!(head_commit(p), head_before);
    assert!(!p.join(".libra").join("merge-state.json").exists());
    assert_eq!(std::fs::read_to_string(p.join("f.txt")).expect("f"), "1\n");
}

/// A history with THREE merge bases, which forces the fold to run more than one
/// step: `merge_bases_of_folded` has to answer for the ancestor already folded
/// from `a` and `b` before `c` can be folded in.
///
/// ```text
///            ┌─ a(f=1) ─┐
///   main(o) ─┼─ b(g=1) ─┼── x = ((a ⊕ b) ⊕ c) ── ours
///            └─ c(h=1) ─┘   y = ((b ⊕ c) ⊕ a) ── theirs
/// ```
///
/// `merge_bases(ours, theirs) == {a, b, c}`, and EVERY single base is wrong:
/// relative to `a` the `g`/`h` edits look divergent, relative to `b` the `f`/`h`
/// ones do, and relative to `c` the `f`/`g` ones do. Only the folded ancestor
/// (`f=1, g=1, h=1`) explains both sides.
fn create_three_base_crisscross_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for file in ["f.txt", "g.txt", "h.txt"] {
        std::fs::write(p.join(file), "0\n").expect("write root file");
    }
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "g.txt", "h.txt"], p),
        "add roots",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "commit root",
    );

    for (branch, file) in [("a", "f.txt"), ("b", "g.txt"), ("c", "h.txt")] {
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        assert_cli_success(&run_libra_command(&["branch", branch], p), "create branch");
        assert_cli_success(
            &run_libra_command(&["checkout", branch], p),
            "checkout branch",
        );
        commit_file(p, file, "1\n", "side edit");
    }

    for (from, tip, others) in [("a", "x", ["b", "c"]), ("b", "y", ["c", "a"])] {
        assert_cli_success(&run_libra_command(&["checkout", from], p), "checkout side");
        assert_cli_success(&run_libra_command(&["branch", tip], p), "create tip branch");
        assert_cli_success(&run_libra_command(&["checkout", tip], p), "checkout tip");
        for other in others {
            assert_cli_success(
                &run_libra_command(&["merge", other], p),
                "criss-cross merge",
            );
        }
    }

    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "checkout y");
    for file in ["f.txt", "g.txt", "h.txt"] {
        std::fs::write(p.join(file), "2\n").expect("write theirs");
    }
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "g.txt", "h.txt"], p),
        "add theirs",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs edits", "--no-verify"], p),
        "commit theirs",
    );

    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    repo
}

/// G1 + G2 + G6 at three bases: the two fold steps produce ONE ancestor that
/// resolves the paths no single base can, the one genuinely divergent path
/// still conflicts, and `--restart` recomputes the whole fold byte-identically
/// (the fold order is fixed, so a recompute cannot land anywhere else).
#[test]
fn merge_crisscross_three_merge_bases_fold_into_one_ancestor() {
    let repo = create_three_base_crisscross_repo();
    let p = repo.path();
    // Diverge from the folded ancestor (f=1) on our side too, so `f` is a real
    // both-modified conflict while `g` and `h` stay clean.
    commit_file(p, "f.txt", "ours-2\n", "ours re-edits f");
    let ours = head_commit(p);

    assert_eq!(
        run_libra_command(&["merge", "y"], p).status.code(),
        Some(1),
        "only the genuinely divergent path conflicts"
    );
    let conflicted = std::fs::read_to_string(p.join("f.txt")).expect("f");
    assert!(
        conflicted.contains("<<<<<<< HEAD") && conflicted.contains("ours-2"),
        "f.txt carries the outer conflict: {conflicted}"
    );
    for file in ["g.txt", "h.txt"] {
        assert_eq!(
            std::fs::read_to_string(p.join(file)).expect("clean path"),
            "2\n",
            "{file} merges cleanly ONLY through the ancestor folded from all three bases"
        );
    }
    let state = read_merge_state(p);
    assert!(
        state.get("base").is_none_or(serde_json::Value::is_null),
        "the folded ancestor is not recorded as the merge base: {state}"
    );

    std::fs::write(p.join("f.txt"), "hand-resolved\n").expect("resolve");
    let restarted = run_libra_command(&["merge", "--restart"], p);
    assert_eq!(restarted.status.code(), Some(1), "the restart re-conflicts");
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).expect("f"),
        conflicted,
        "two fold steps recompute to the same ancestor, so the conflict is identical"
    );
    assert_eq!(head_commit(p), ours, "HEAD is still the pre-merge commit");
}

/// G5 end to end: a conflict recorded INSIDE the virtual ancestor keeps markers
/// two characters wider than the merge that reads it back. With
/// `merge.conflictStyle=diff3` the ancestor's content is printed in the
/// `|||||||` block of the outer conflict, so both widths are visible in one
/// file — and the nested ones carry Git's temporary-branch labels.
#[test]
fn merge_crisscross_nested_conflict_markers_are_wider_than_the_outer_ones() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
        "configure diff3",
    );
    std::fs::write(p.join("p.txt"), "0\n").expect("write p");
    assert_cli_success(&run_libra_command(&["add", "p.txt"], p), "add p");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "commit root",
    );

    // Both sides change the SAME line, so folding the two bases conflicts.
    for (branch, content) in [("a", "a\n"), ("b", "b\n")] {
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        assert_cli_success(&run_libra_command(&["branch", branch], p), "create branch");
        assert_cli_success(
            &run_libra_command(&["checkout", branch], p),
            "checkout branch",
        );
        commit_file(p, "p.txt", content, "side edit");
    }

    // The criss-cross merges themselves conflict; resolve each by hand so the
    // recorded trees do NOT contain what the fold will compute.
    for (from, tip, other, resolution) in [("a", "x", "b", "x\n"), ("b", "y", "a", "y\n")] {
        assert_cli_success(&run_libra_command(&["checkout", from], p), "checkout side");
        assert_cli_success(&run_libra_command(&["branch", tip], p), "create tip branch");
        assert_cli_success(&run_libra_command(&["checkout", tip], p), "checkout tip");
        assert_eq!(
            run_libra_command(&["merge", other], p).status.code(),
            Some(1),
            "the criss-cross merge conflicts"
        );
        std::fs::write(p.join("p.txt"), resolution).expect("resolve");
        assert_cli_success(&run_libra_command(&["add", "p.txt"], p), "stage resolution");
        assert_cli_success(
            &run_libra_command(&["merge", "--continue", "--no-verify"], p),
            "finish the criss-cross merge",
        );
    }

    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    assert_eq!(
        run_libra_command(&["merge", "y"], p).status.code(),
        Some(1),
        "ours and theirs both differ from the folded ancestor"
    );

    let text = std::fs::read_to_string(p.join("p.txt")).expect("p");
    assert!(
        text.contains("<<<<<<<<< Temporary merge branch 1")
            && text.contains(">>>>>>>>> Temporary merge branch 2"),
        "the ancestor's own conflict is nine characters wide (7 + 2 x depth 1) and labelled \
         the way Git labels a virtual-ancestor merge: {text}"
    );
    assert!(
        text.contains("<<<<<<<<<< HEAD"),
        "the outer merge's markers are widened past the nested ones, so the two levels can \
         never be confused: {text}"
    );
}

/// `--dry-run` must not touch a leftover autostash sidecar either: recovering
/// one promotes it into the stash list and deletes the file, and both are
/// writes. A preview leaves it exactly where it found it, for the next REAL
/// merge to recover.
#[test]
fn merge_crisscross_dry_run_leaves_a_stale_autostash_sidecar_untouched() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    // A syntactically valid sidecar naming an object that does not exist: a
    // real merge would refuse to proceed past it, a preview must not even read
    // it as something to act on.
    let sidecar = p.join(".libra").join("merge-autostash.json");
    let stale = r#"{"stash_commit":"0123456789abcdef0123456789abcdef01234567"}"#;
    std::fs::write(&sidecar, stale).expect("plant a stale sidecar");
    let stashes_before = stash_list_len(p);
    let objects_before = count_loose_objects(p);

    let output = run_libra_command(&["--json", "merge", "--dry-run", "y"], p);
    assert_cli_success(&output, "dry run with a stale sidecar present");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["dry_run"], true);
    assert!(
        json["data"]["autostash"].is_null(),
        "a preview reports no autostash outcome: {json}"
    );

    assert_eq!(
        std::fs::read_to_string(&sidecar).expect("sidecar still present"),
        stale,
        "the stale sidecar is neither recovered nor rewritten by a preview"
    );
    assert_eq!(
        stash_list_len(p),
        stashes_before,
        "nothing promoted to the stash list"
    );
    assert_eq!(count_loose_objects(p), objects_before, "no objects written");
}

/// The width ceiling on the COMMAND path: with more merge bases than Libra
/// folds, `merge` is refused with `LBR-UNSUPPORTED-001` before it loads a
/// single base commit or tree, and — like every refusal — writes nothing.
///
/// The fixture builds 33 mutually independent common ancestors (`a01`..`a33`
/// off `main`) and two tips that each reach all of them by different routes.
#[test]
fn merge_crisscross_more_bases_than_the_width_ceiling_is_refused_before_loading() {
    const WIDTH: usize = 33;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let names: Vec<String> = (1..=WIDTH).map(|i| format!("a{i:02}")).collect();
    for name in &names {
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        assert_cli_success(
            &run_libra_command(&["branch", name], p),
            "create base branch",
        );
        assert_cli_success(&run_libra_command(&["checkout", name], p), "checkout base");
        commit_file(p, &format!("{name}.txt"), "1\n", "independent ancestor");
    }
    // x folds a01..a33 in order; y folds a33..a01 in reverse. Both reach every
    // ancestor, neither reaches the other, and no ancestor dominates another.
    for (tip, order) in [
        ("x", names.clone()),
        ("y", names.iter().rev().cloned().collect::<Vec<_>>()),
    ] {
        assert_cli_success(
            &run_libra_command(&["checkout", &order[0]], p),
            "checkout first",
        );
        assert_cli_success(&run_libra_command(&["branch", tip], p), "create tip");
        assert_cli_success(&run_libra_command(&["checkout", tip], p), "checkout tip");
        for other in &order[1..] {
            assert_cli_success(&run_libra_command(&["merge", other], p), "fold ancestor in");
        }
    }
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    commit_file(p, "ours.txt", "ours\n", "diverge ours");
    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "checkout y");
    commit_file(p, "theirs.txt", "theirs\n", "diverge theirs");
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");

    let head_before = head_commit(p);
    let operations_before = operation_count(p);
    let output = run_libra_command(&["merge", "y"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128), "refused: {stderr}");
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert!(
        stderr.contains("folded from 33 merge bases, more than the 32 Libra folds"),
        "the refusal names the width: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD untouched");
    assert_eq!(
        operation_count(p),
        operations_before + 1,
        "the refused mutation is recorded exactly once"
    );
    assert_eq!(latest_operation_status(p), "failed");
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state written"
    );
    assert!(!p.join("theirs.txt").exists(), "worktree untouched");

    // `--ff-only` never folds either: a diverged history is refused as
    // Not possible to fast-forward (LBR-CONFLICT-002), exactly as with one merge base —
    // the width ceiling must not pre-empt that verdict.
    let ff_only = run_libra_command(&["merge", "--ff-only", "y"], p);
    let (ff_stderr, ff_report) = parse_cli_error_stderr(&ff_only.stderr);
    assert_eq!(ff_only.status.code(), Some(128), "refused: {ff_stderr}");
    assert_eq!(
        ff_report.error_code, "LBR-CONFLICT-002",
        "--ff-only reports Not possible to fast-forward, not the width ceiling: {ff_stderr}"
    );
    assert!(
        !ff_stderr.contains("merge bases"),
        "the width ceiling stays out of a --ff-only verdict: {ff_stderr}"
    );

    // `-s ours` never folds, so it is never refused for width.
    let ours = run_libra_command(&["--json", "merge", "-s", "ours", "y"], p);
    assert_cli_success(&ours, "-s ours ignores the width ceiling");
    assert_eq!(parse_json_stdout(&ours)["data"]["strategy"], "ours");
}

/// MG-03 G4 end to end: the flattening path is still selectable under the test
/// sentinel and produces the same merge — same tree, same files_changed — as
/// the default incremental walk.
#[test]
fn merge_tree_walk_flat_switch_matches_the_incremental_default() {
    let run = |flat: bool| -> (String, serde_json::Value) {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::create_dir_all(p.join("deep/er/dir")).expect("dirs");
        std::fs::write(p.join("deep/er/dir/leaf.txt"), "0\n").expect("leaf");
        std::fs::write(p.join("top.txt"), "0\n").expect("top");
        assert_cli_success(&run_libra_command(&["add", "."], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
            "root",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
        commit_file(p, "top.txt", "ours\n", "ours edit");
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], p),
            "co feature",
        );
        commit_file(p, "deep/er/dir/leaf.txt", "theirs\n", "theirs deep edit");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
        let mut env: Vec<(&str, &str)> = vec![("LIBRA_TEST", "1")];
        if flat {
            env.push(("LIBRA_TEST_MERGE_TREE_WALK", "flat"));
        }
        let output =
            run_libra_command_with_stdin_and_env(&["--json", "merge", "feature"], p, "", &env);
        assert_cli_success(&output, "merge under the selected tree walk");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json summary");
        let tree = run_libra_command(&["rev-parse", "HEAD^{tree}"], p);
        assert_cli_success(&tree, "tree id");
        (
            String::from_utf8_lossy(&tree.stdout).trim().to_string(),
            json["data"].clone(),
        )
    };
    let (incremental_tree, incremental) = run(false);
    let (flat_tree, flat) = run(true);
    assert_eq!(
        incremental_tree, flat_tree,
        "both paths write the same merged tree"
    );
    assert_eq!(incremental["files_changed"], flat["files_changed"]);
    assert_eq!(
        incremental["files_changed"], 1,
        "only the deep leaf changed relative to ours"
    );
    assert_eq!(incremental["strategy"], "three-way");
}

/// MG-03 G1/G2/G5 at the PRODUCTION entry: the default `libra merge` takes the
/// incremental walk and reads only the trees along the changed paths — proven
/// through the `LIBRA_TEST_MERGE_TREE_STATS` seam rather than an in-memory
/// graph. A deep subtree all three sides share is never opened; the subtree
/// theirs changed is opened once per side per differing level.
#[test]
fn merge_tree_walk_default_is_incremental_and_reads_only_changed_paths() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for dir in ["shared/a/b/c", "moved/x/y"] {
        std::fs::create_dir_all(p.join(dir)).expect("dirs");
    }
    std::fs::write(p.join("shared/a/b/c/leaf.txt"), "0\n").expect("shared leaf");
    std::fs::write(p.join("moved/x/y/leaf.txt"), "0\n").expect("moved leaf");
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "moved/x/y/leaf.txt", "theirs\n", "theirs deep edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    // An untracked file under the SHARED subtree: the untracked-collision check
    // must not expand `shared/` for it (ours already has that subtree; nothing
    // under it is written), so the read bound below still holds.
    std::fs::write(p.join("shared/a/b/untracked.txt"), "stray\n").expect("untracked");

    let stats_dir = tempfile::tempdir().expect("stats dir");
    let stats = stats_dir.path().join("stats.json");
    let stats_path = stats.to_string_lossy().to_string();
    let output = run_libra_command_with_stdin_and_env(
        &["--json", "merge", "feature"],
        p,
        "",
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_MERGE_TREE_STATS", &stats_path),
        ],
    );
    assert_cli_success(&output, "default merge");
    let recorded: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&stats).expect("stats written")).expect("stats json");
    assert_eq!(
        recorded["walk"], "incremental",
        "the default merge takes the pruning walk"
    );
    let reads = recorded["tree_reads"].as_u64().expect("tree_reads") as usize;
    // Per pass: 3 distinct roots + `moved/x/y` (three levels, two distinct
    // sides: base == ours, theirs) = 9; `shared/…` is identical everywhere: 0.
    // Two passes read from the store — the preflight gate's and the engine's,
    // each with its own cache — so the whole merge is bounded by 2 × 9.
    assert!(
        reads <= 2 * (3 + 6),
        "tree reads are bounded by the changed path, not the tree: {reads} ({recorded})"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("moved/x/y/leaf.txt")).expect("merged leaf"),
        "theirs\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("top.txt")).expect("top"),
        "ours\n"
    );

    // The same repository shape under the flat switch records the flat walk.
    let repo2 = create_committed_repo_via_cli();
    let q = repo2.path();
    std::fs::write(q.join("a.txt"), "0\n").expect("a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], q), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], q),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], q), "branch");
    commit_file(q, "b.txt", "ours\n", "ours");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], q),
        "co feature",
    );
    commit_file(q, "a.txt", "theirs\n", "theirs");
    assert_cli_success(&run_libra_command(&["checkout", "main"], q), "co main");
    let output = run_libra_command_with_stdin_and_env(
        &["merge", "feature"],
        q,
        "",
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_MERGE_TREE_WALK", "flat"),
            ("LIBRA_TEST_MERGE_TREE_STATS", &stats_path),
        ],
    );
    assert_cli_success(&output, "flat merge");
    let recorded: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&stats).expect("stats written")).expect("stats json");
    assert_eq!(recorded["walk"], "flat");
}

/// MG-03: an untracked FILE whose path is an ancestor of a subtree the merge
/// would adopt verbatim collides exactly as the flattening path's per-leaf
/// check says it does — refused before HEAD, index or worktree change.
#[test]
fn merge_tree_walk_refuses_untracked_ancestor_of_an_adopted_subtree() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "top.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(
        p,
        "newdir/sub/leaf.txt",
        "theirs\n",
        "theirs adds a subtree",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    // An untracked FILE at `newdir` blocks the adopted `newdir/…` subtree.
    std::fs::write(p.join("newdir"), "untracked file, not a directory\n").expect("untracked");
    let head_before = head_commit(p);
    let objects_before = count_loose_objects(p);

    let output = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "refused: {stderr}");
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("newdir"),
        "the colliding untracked path is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD untouched");
    assert_eq!(
        std::fs::read_to_string(p.join("newdir")).expect("untracked survives"),
        "untracked file, not a directory\n"
    );
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
    assert!(
        count_loose_objects(p) <= objects_before + 1,
        "no tree or commit written (at most the auto-merge's blob-free walk): before \
         {objects_before}, after {}",
        count_loose_objects(p)
    );
}

/// MG-03: a `pre-merge-commit` hook that drops an untracked file UNDER a
/// subtree the merge adopts verbatim is caught by the post-hook recheck — the
/// collision set is recomputed after every hook, never reused — so the merge
/// is refused before HEAD moves, exactly as the flattening path refuses it.
#[cfg(unix)]
#[test]
fn merge_tree_walk_rechecks_hook_created_files_under_adopted_subtrees() {
    use std::os::unix::fs::PermissionsExt;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "top.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(
        p,
        "newdir/sub/leaf.txt",
        "theirs\n",
        "theirs adds a subtree",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    // The hook creates a file at a path the adopted subtree will write.
    let hooks = p.join(".libra").join("hooks");
    std::fs::create_dir_all(&hooks).expect("hooks dir");
    let hook = hooks.join("pre-merge-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nmkdir -p \"$LIBRA_WORK_TREE/newdir/sub\"\nprintf 'hook\\n' > \"$LIBRA_WORK_TREE/newdir/sub/leaf.txt\"\n",
    )
    .expect("write hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let head_before = head_commit(p);

    let output = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "refused: {stderr}");
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("newdir/sub/leaf.txt"),
        "the hook-created colliding path is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD untouched");
    assert_eq!(
        std::fs::read_to_string(p.join("newdir/sub/leaf.txt")).expect("hook file survives"),
        "hook\n",
        "the untracked file the hook wrote is not overwritten"
    );
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
}

/// MG-03: a subtree theirs ADDED is enumerated in full by the read-only gate
/// before anything is written (an added directory has no counterpart on the
/// other sides, so nothing about it can be skipped). With one of its nested
/// tree objects missing from the store the merge fails the way the flattening
/// path failed — while reading the trees — and HEAD, the index and the working
/// tree are untouched. (Trees the walk leaves unopened are HEAD's own; see the
/// unopened-tree invariant on `incremental_merge_trees`.)
#[test]
fn merge_tree_walk_refuses_an_added_subtree_with_a_missing_nested_tree() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "top.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(
        p,
        "newdir/sub/leaf.txt",
        "theirs\n",
        "theirs adds a nested subtree",
    );
    // Only the leaf's tree differs from the base at the top level; the adopted
    // `newdir/` subtree's nested `sub/` tree is what goes missing.
    let nested = run_libra_command(&["rev-parse", "feature:newdir/sub"], p);
    assert_cli_success(&nested, "resolve the nested tree");
    let nested_id = String::from_utf8_lossy(&nested.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    let object = p
        .join(".libra")
        .join("objects")
        .join(&nested_id[..2])
        .join(&nested_id[2..]);
    assert!(
        object.exists(),
        "the nested tree is a loose object: {}",
        object.display()
    );
    std::fs::remove_file(&object).expect("simulate a missing nested tree");
    let head_before = head_commit(p);

    let output = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128), "refused: {stderr}");
    assert_eq!(
        report.error_code, "LBR-REPO-002",
        "a missing tree is repository corruption"
    );
    assert!(
        stderr.contains(&nested_id),
        "the unreadable tree is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD never moved");
    assert!(
        !p.join("newdir").exists(),
        "nothing of the adopted subtree was written"
    );
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("top.txt")).expect("top"),
        "ours\n"
    );
}

/// MG-03: a `refs/replace` substitution on a ROOT tree is honoured identically
/// by both walks — the flattening path loads roots through the
/// replacement-aware loader and nested trees raw, and the incremental path
/// mirrors exactly that (roots via `replace::resolve`, nested via the raw
/// loader) — so default and flat merges agree, and both see the replacement.
#[test]
fn merge_tree_walk_root_tree_replacement_is_honoured_identically_by_both_walks() {
    let run = |flat: bool| -> (String, serde_json::Value, String) {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::write(p.join("a.txt"), "0\n").expect("a");
        std::fs::write(p.join("b.txt"), "0\n").expect("b");
        assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
            "root",
        );
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], p),
            "branch feature",
        );
        assert_cli_success(&run_libra_command(&["branch", "alt"], p), "branch alt");
        commit_file(p, "b.txt", "ours\n", "ours edit");
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], p),
            "co feature",
        );
        commit_file(p, "a.txt", "theirs\n", "theirs edit");
        let feature_tree = run_libra_command(&["rev-parse", "feature^{tree}"], p);
        assert_cli_success(&feature_tree, "feature tree");
        // The replacement: a root tree where a.txt says something else.
        assert_cli_success(&run_libra_command(&["checkout", "alt"], p), "co alt");
        commit_file(p, "a.txt", "replaced\n", "alt edit");
        let alt_tree = run_libra_command(&["rev-parse", "alt^{tree}"], p);
        assert_cli_success(&alt_tree, "alt tree");
        assert_cli_success(
            &run_libra_command(
                &[
                    "replace",
                    String::from_utf8_lossy(&feature_tree.stdout).trim(),
                    String::from_utf8_lossy(&alt_tree.stdout).trim(),
                ],
                p,
            ),
            "replace feature's root tree",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
        let mut env: Vec<(&str, &str)> = vec![("LIBRA_TEST", "1")];
        if flat {
            env.push(("LIBRA_TEST_MERGE_TREE_WALK", "flat"));
        }
        let output =
            run_libra_command_with_stdin_and_env(&["--json", "merge", "feature"], p, "", &env);
        assert_cli_success(&output, "merge with a replaced root tree");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json summary");
        let tree = run_libra_command(&["rev-parse", "HEAD^{tree}"], p);
        assert_cli_success(&tree, "merged tree");
        (
            String::from_utf8_lossy(&tree.stdout).trim().to_string(),
            json["data"].clone(),
            std::fs::read_to_string(p.join("a.txt")).expect("a"),
        )
    };
    let (incremental_tree, incremental, incremental_a) = run(false);
    let (flat_tree, flat, flat_a) = run(true);
    assert_eq!(
        incremental_a, "replaced\n",
        "the replacement root tree is what gets merged"
    );
    assert_eq!(
        flat_a, incremental_a,
        "both walks see the same replaced root"
    );
    assert_eq!(
        incremental_tree, flat_tree,
        "both walks write the same merged tree"
    );
    assert_eq!(incremental["files_changed"], flat["files_changed"]);
}

/// MG-03: a nested tree that all three sides SHARE and the walk therefore never
/// opens is still read by the checkout — which now runs before the commit and
/// HEAD are written — so a missing shared tree fails with HEAD, index and
/// working tree untouched, exactly as the flattening path's up-front read did.
#[test]
fn merge_tree_walk_missing_shared_tree_fails_before_head_moves() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("shared/a/b")).expect("dirs");
    std::fs::write(p.join("shared/a/b/leaf.txt"), "0\n").expect("shared leaf");
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "other.txt", "theirs\n", "theirs edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    let shared = run_libra_command(&["rev-parse", "HEAD:shared/a"], p);
    assert_cli_success(&shared, "resolve the shared nested tree");
    let shared_id = String::from_utf8_lossy(&shared.stdout).trim().to_string();
    let object = p
        .join(".libra")
        .join("objects")
        .join(&shared_id[..2])
        .join(&shared_id[2..]);
    assert!(object.exists(), "loose object: {}", object.display());
    std::fs::remove_file(&object).expect("simulate a missing shared tree");
    let head_before = head_commit(p);
    let index_before = std::fs::read(p.join(".libra/index")).expect("index bytes");

    let output = run_libra_command(&["merge", "feature"], p);
    // Both walks reach the missing tree through the same reader (`Tree::load`
    // inside the index rebuild here; inside flattening on the flat walk), which
    // aborts rather than returning a structured report — a pre-existing,
    // path-independent shape. What this test pins is WHEN: before HEAD, the
    // index or the working tree changed.
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "the merge cannot complete: {stderr}"
    );
    assert!(
        stderr.contains(&shared_id),
        "the unreadable tree is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD never moved");
    assert_eq!(
        std::fs::read(p.join(".libra/index")).expect("index bytes"),
        index_before,
        "the index is untouched"
    );
    assert!(
        !p.join("other.txt").exists(),
        "nothing of the merge result was written"
    );
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
}

/// MG-03: with a replaced root tree that CONFLICTS, the conflict state names
/// the replaced content on stage 3 — identically on both walks — so
/// `restore --theirs` and `--continue` operate on what was actually merged.
#[test]
fn merge_tree_walk_conflict_stages_follow_the_replaced_root_on_both_walks() {
    let run = |flat: bool| -> String {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::write(p.join("a.txt"), "0\n").expect("a");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
            "root",
        );
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], p),
            "branch feature",
        );
        assert_cli_success(&run_libra_command(&["branch", "alt"], p), "branch alt");
        commit_file(p, "a.txt", "ours\n", "ours edit");
        assert_cli_success(
            &run_libra_command(&["checkout", "feature"], p),
            "co feature",
        );
        commit_file(p, "a.txt", "theirs\n", "theirs edit");
        let feature_tree = run_libra_command(&["rev-parse", "feature^{tree}"], p);
        assert_cli_success(&feature_tree, "feature tree");
        assert_cli_success(&run_libra_command(&["checkout", "alt"], p), "co alt");
        commit_file(p, "a.txt", "replaced\n", "alt edit");
        let alt_tree = run_libra_command(&["rev-parse", "alt^{tree}"], p);
        assert_cli_success(&alt_tree, "alt tree");
        assert_cli_success(
            &run_libra_command(
                &[
                    "replace",
                    String::from_utf8_lossy(&feature_tree.stdout).trim(),
                    String::from_utf8_lossy(&alt_tree.stdout).trim(),
                ],
                p,
            ),
            "replace feature's root tree",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
        let mut env: Vec<(&str, &str)> = vec![("LIBRA_TEST", "1")];
        if flat {
            env.push(("LIBRA_TEST_MERGE_TREE_WALK", "flat"));
        }
        let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", &env);
        assert_eq!(
            output.status.code(),
            Some(1),
            "the replaced root conflicts with ours"
        );
        assert_cli_success(
            &run_libra_command(&["restore", "--theirs", "a.txt"], p),
            "restore theirs from stage 3",
        );
        std::fs::read_to_string(p.join("a.txt")).expect("a")
    };
    let incremental = run(false);
    let flat = run(true);
    assert_eq!(
        incremental, "replaced\n",
        "stage 3 is the REPLACED root's content"
    );
    assert_eq!(
        flat, incremental,
        "both walks record the same stage-3 entry"
    );
}

/// Build the nested-gitlink fixture shared by the two MG-03 G9/G10 CLI tests:
/// `main` (ours) carries `deps/vendor/lib` = [`GITLINK_BASE`] plus `deps/keep.txt`,
/// then edits only `top.txt`, so the whole `deps/` subtree still equals the base
/// on ours — the shape the incremental walk prunes past. `feature` (theirs) is
/// the base tree plus `side.txt`, with the gitlink set to `feature_gitlink`.
fn create_nested_gitlink_repo(feature_gitlink: &str) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    std::fs::create_dir_all(p.join("deps")).expect("deps");
    std::fs::write(p.join("deps/keep.txt"), "keep\n").expect("keep");
    assert_cli_success(
        &run_libra_command(&["add", "top.txt", "deps/keep.txt"], p),
        "add files",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},deps/vendor/lib"),
            ],
            p,
        ),
        "stage the nested base gitlink",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "base with nested submodule", "--no-verify"],
            p,
        ),
        "commit the base",
    );
    let base = head_commit(p);

    let side_blob = {
        let out = run_libra_command(&["hash-object", "-w", "--stdin"], p);
        assert!(out.status.success(), "hash-object must succeed");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("100644,{side_blob},side.txt"),
                "--cacheinfo",
                &format!("160000,{feature_gitlink},deps/vendor/lib"),
            ],
            p,
        ),
        "stage the feature tree",
    );
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let feature = {
        let out = run_libra_command(&["commit-tree", &tree, "-p", &base, "-m", "feature"], p);
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/feature", &feature], p),
        "create refs/heads/feature",
    );
    // Put main's index back to the base tree, then make ours' own change at
    // the ROOT only, leaving `deps/` byte-identical to the base.
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "side.txt"], p),
        "unstage side.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{GITLINK_BASE},deps/vendor/lib"),
            ],
            p,
        ),
        "restore the base gitlink in main's index",
    );
    commit_file(p, "top.txt", "ours\n", "ours edits top only");
    repo
}

/// MG-03 G9 at the CLI: a gitlink buried two directories deep inside a subtree
/// that equals the base on OUR side — the walk would adopt `deps/` from theirs
/// without opening it — is still arbitration when theirs moved the pointer, and
/// is refused before anything is written, naming the nested path.
#[test]
fn merge_gitlink_nested_changed_pointer_inside_a_pruned_subtree_is_refused() {
    let repo = create_nested_gitlink_repo(GITLINK_MOVED);
    let p = repo.path();
    let head_before = head_commit(p);
    let index_before = std::fs::read(p.join(".libra/index")).expect("index bytes");
    let operations_before = operation_count(p);

    let output = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128), "refused: {stderr}");
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert!(
        stderr.contains("deps/vendor/lib"),
        "the nested gitlink path is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD untouched");
    assert_eq!(
        std::fs::read(p.join(".libra/index")).expect("index bytes"),
        index_before,
        "index untouched"
    );
    assert_eq!(
        operation_count(p),
        operations_before + 1,
        "the refused mutation is recorded exactly once"
    );
    assert_eq!(latest_operation_status(p), "failed");
    assert!(!p.join("side.txt").exists(), "worktree untouched");
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
}

/// MG-03 G10 at the CLI: the same nested gitlink, identical on all three sides,
/// passes through inside the pruned `deps/` subtree — the merge succeeds, the
/// result still carries the pointer, and the production read counter shows the
/// subtree was never opened (only the three distinct root trees, per pass).
#[test]
fn merge_gitlink_nested_identical_pointer_inside_a_pruned_subtree_passes_through() {
    let repo = create_nested_gitlink_repo(GITLINK_BASE);
    let p = repo.path();
    let stats_dir = tempfile::tempdir().expect("stats dir");
    let stats = stats_dir.path().join("stats.json");
    let stats_path = stats.to_string_lossy().to_string();

    let output = run_libra_command_with_stdin_and_env(
        &["--json", "merge", "feature"],
        p,
        "",
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_MERGE_TREE_STATS", &stats_path),
        ],
    );
    assert_cli_success(&output, "merge passes the nested gitlink through");
    // `ls-tree` prints the Git mode; (`cat-file -p` renders a gitlink item's
    // mode through the enum's display, which is not the octal form.)
    let vendor = run_libra_command(&["ls-tree", "HEAD", "deps/vendor/"], p);
    assert_cli_success(&vendor, "list the merged deps/vendor tree");
    let listing = String::from_utf8_lossy(&vendor.stdout).to_string();
    assert!(
        listing.contains("160000") && listing.contains(GITLINK_BASE) && listing.contains("lib"),
        "the pointer survives inside the pruned subtree verbatim: {listing}"
    );
    assert!(p.join("side.txt").exists(), "theirs' file merged");
    assert_eq!(
        std::fs::read_to_string(p.join("top.txt")).expect("top"),
        "ours\n"
    );

    let recorded: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&stats).expect("stats written")).expect("stats json");
    assert_eq!(recorded["walk"], "incremental");
    let reads = recorded["tree_reads"].as_u64().expect("tree_reads") as usize;
    // Three distinct roots per pass (base / ours / theirs all differ at the
    // root), two passes; `deps/` is identical everywhere and never opened.
    assert!(
        reads <= 2 * 3,
        "the subtree holding the gitlink is pruned, not opened: {reads} ({recorded})"
    );
}

/// MG-03: `--dry-run` reaches the same verdict as the real merge when a tree
/// the walk never opens is missing — the preview probes the carried trees
/// (read-only), so it fails exactly where the real merge's checkout would,
/// instead of reporting a clean preview for a merge that cannot complete.
#[test]
fn merge_tree_walk_dry_run_matches_the_real_verdict_on_a_missing_shared_tree() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("shared/a/b")).expect("dirs");
    std::fs::write(p.join("shared/a/b/leaf.txt"), "0\n").expect("shared leaf");
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "other.txt", "theirs\n", "theirs edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    let shared = run_libra_command(&["rev-parse", "HEAD:shared/a"], p);
    assert_cli_success(&shared, "resolve the shared nested tree");
    let shared_id = String::from_utf8_lossy(&shared.stdout).trim().to_string();
    let object = p
        .join(".libra")
        .join("objects")
        .join(&shared_id[..2])
        .join(&shared_id[2..]);
    std::fs::remove_file(&object).expect("simulate a missing shared tree");
    let head_before = head_commit(p);

    let preview = run_libra_command(&["merge", "--dry-run", "feature"], p);
    let stderr = String::from_utf8_lossy(&preview.stderr).to_string();
    assert!(
        !preview.status.success(),
        "the preview must not promise a merge that cannot complete: {stderr}"
    );
    assert!(
        stderr.contains(&shared_id),
        "the unreadable tree is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "a preview never moves HEAD");
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
}

/// Shared shape for the MG-03 G6–G8 CLI carriers. The base carries a plain
/// `tool.sh`, a `target.txt` and a symlink `link -> target.txt`; `ours` edits
/// `top.txt`; `theirs` is built by PLUMBING (`update-index --cacheinfo` +
/// `write-tree` + `commit-tree`) so that a mode-only change can be expressed —
/// Libra's porcelain `add` does not detect a bare `chmod`. Runs the merge under
/// the requested walk and returns `(repo, ls-tree -r HEAD, ls-files -s)`.
#[cfg(unix)]
fn merge_mode_scenario(
    flat: bool,
    theirs_entries: &[(&str, &str)],
) -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    std::fs::write(p.join("tool.sh"), "#!/bin/sh\necho hi\n").expect("tool");
    std::fs::write(p.join("target.txt"), "t\n").expect("target");
    std::os::unix::fs::symlink("target.txt", p.join("link")).expect("symlink");
    assert_cli_success(
        &run_libra_command(&["add", "top.txt", "tool.sh", "target.txt", "link"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    let base = head_commit(p);
    // theirs = base tree with the requested entries overridden.
    let mut stage: Vec<String> = vec!["update-index".to_string()];
    for (mode_and_path, content) in theirs_entries {
        let (mode, path) = mode_and_path.split_once(' ').expect("'<mode> <path>'");
        let blob = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, content);
        assert!(blob.status.success(), "hash-object");
        stage.push("--cacheinfo".to_string());
        stage.push(format!("{mode},{},{path}", stdout_trimmed(&blob)));
    }
    let stage: Vec<&str> = stage.iter().map(String::as_str).collect();
    assert_cli_success(&run_libra_command(&stage, p), "stage theirs' entries");
    let tree = {
        let out = run_libra_command(&["write-tree"], p);
        assert_cli_success(&out, "write-tree");
        stdout_trimmed(&out)
    };
    let feature = {
        let out = run_libra_command(&["commit-tree", &tree, "-p", &base, "-m", "theirs"], p);
        assert_cli_success(&out, "commit-tree");
        stdout_trimmed(&out)
    };
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/feature", &feature], p),
        "refs/heads/feature",
    );
    // Put main's index back to the base tree, then make ours' change.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD"], p),
        "reset main's index to the base",
    );
    commit_file(p, "top.txt", "ours\n", "ours edit");
    let mut env: Vec<(&str, &str)> = vec![("LIBRA_TEST", "1")];
    if flat {
        env.push(("LIBRA_TEST_MERGE_TREE_WALK", "flat"));
    }
    let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", &env);
    assert_cli_success(&output, "merge");
    let tree_listing = run_libra_command(&["ls-tree", "-r", "HEAD"], p);
    assert_cli_success(&tree_listing, "ls-tree");
    let index_listing = run_libra_command(&["ls-files", "-s"], p);
    assert_cli_success(&index_listing, "ls-files -s");
    (
        repo,
        String::from_utf8_lossy(&tree_listing.stdout).to_string(),
        String::from_utf8_lossy(&index_listing.stdout).to_string(),
    )
}

/// What the merge checkout left in the working tree for a path: the file's
/// mode bits, or the symlink target — compared between the two walks.
#[cfg(unix)]
fn worktree_shape(p: &Path, path: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let full = p.join(path);
    match std::fs::read_link(&full) {
        Ok(target) => format!("link->{}", target.to_string_lossy()),
        Err(_) => format!(
            "mode={:o}",
            std::fs::metadata(&full).expect("meta").permissions().mode() & 0o777
        ),
    }
}

/// MG-03 G6 at the CLI: a mode-only change on theirs (`tool.sh` becomes
/// executable, content untouched) merges to a `100755` tree entry and index
/// entry on both walks, and the two walks leave the working tree in the same
/// state. MG-04 R7 later made the shared merge writer apply entry type and
/// mode; `merge_preserves_symlinks_and_executable_bits_when_it_writes` pins
/// that current write behavior on both walks.
#[cfg(unix)]
#[test]
fn merge_tree_walk_preserves_a_mode_only_change_on_both_walks() {
    let mut shapes = Vec::new();
    for flat in [false, true] {
        let (repo, tree, index) =
            merge_mode_scenario(flat, &[("100755 tool.sh", "#!/bin/sh\necho hi\n")]);
        assert!(
            tree.lines()
                .any(|l| l.starts_with("100755") && l.ends_with("\ttool.sh")),
            "flat={flat}: the executable bit is in the merged tree: {tree}"
        );
        assert!(
            index
                .lines()
                .any(|l| l.starts_with("100755") && l.ends_with("tool.sh")),
            "flat={flat}: the executable bit is in the merged index: {index}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("top.txt")).expect("top"),
            "ours\n"
        );
        shapes.push(worktree_shape(repo.path(), "tool.sh"));
    }
    assert_eq!(
        shapes[0], shapes[1],
        "both walks leave the same working tree"
    );
}

/// MG-03 G7 at the CLI: theirs re-points `link`; the merged tree and index keep
/// a `120000` entry with the new target's blob on both walks, and both walks
/// leave the same working tree.
#[cfg(unix)]
#[test]
fn merge_tree_walk_preserves_a_symlink_change_on_both_walks() {
    let mut shapes = Vec::new();
    for flat in [false, true] {
        let (repo, tree, index) = merge_mode_scenario(flat, &[("120000 link", "top.txt")]);
        let new_target_blob = {
            let out =
                run_libra_command_with_stdin(&["hash-object", "--stdin"], repo.path(), "top.txt");
            assert!(out.status.success(), "hash-object");
            stdout_trimmed(&out)
        };
        assert!(
            tree.lines().any(|l| l.starts_with("120000")
                && l.contains(&new_target_blob)
                && l.ends_with("\tlink")),
            "flat={flat}: the re-pointed symlink is in the merged tree: {tree}"
        );
        assert!(
            index
                .lines()
                .any(|l| l.starts_with("120000") && l.ends_with("link")),
            "flat={flat}: the symlink entry is in the merged index: {index}"
        );
        shapes.push(worktree_shape(repo.path(), "link"));
    }
    assert_eq!(
        shapes[0], shapes[1],
        "both walks leave the same working tree"
    );
}

/// MG-03 G8 at the CLI: an executable file ADDED by theirs arrives as `100755`
/// in the merged tree and index on both walks, with the same working tree.
#[cfg(unix)]
#[test]
fn merge_tree_walk_preserves_an_added_executable_on_both_walks() {
    let mut shapes = Vec::new();
    for flat in [false, true] {
        let (repo, tree, index) =
            merge_mode_scenario(flat, &[("100755 run.sh", "#!/bin/sh\nexit 0\n")]);
        assert!(
            tree.lines()
                .any(|l| l.starts_with("100755") && l.ends_with("\trun.sh")),
            "flat={flat}: the added executable keeps its mode in the tree: {tree}"
        );
        assert!(
            index
                .lines()
                .any(|l| l.starts_with("100755") && l.ends_with("run.sh")),
            "flat={flat}: …and in the index: {index}"
        );
        assert!(
            repo.path().join("run.sh").exists(),
            "flat={flat}: the file is checked out"
        );
        shapes.push(worktree_shape(repo.path(), "run.sh"));
    }
    assert_eq!(
        shapes[0], shapes[1],
        "both walks leave the same working tree"
    );
}

/// MG-03: a nested `refs/replace` whose replacement is MISSING makes the
/// checkout fail (it resolves replacements); the preview probe sees the trees
/// the way the checkout does, so `--dry-run` fails too — same verdict — and
/// the real merge fails before HEAD moves.
#[test]
fn merge_tree_walk_dry_run_follows_nested_replacements_like_the_checkout() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("shared/a")).expect("dirs");
    std::fs::write(p.join("shared/a/leaf.txt"), "0\n").expect("leaf");
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["branch", "alt"], p), "branch alt");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "other.txt", "theirs\n", "theirs edit");
    // A replacement tree for `shared/a`, then its object goes missing.
    assert_cli_success(&run_libra_command(&["checkout", "alt"], p), "co alt");
    commit_file(p, "shared/a/leaf.txt", "alt\n", "alt edit");
    let alt_sub = run_libra_command(&["rev-parse", "alt:shared/a"], p);
    assert_cli_success(&alt_sub, "alt nested tree");
    let alt_id = String::from_utf8_lossy(&alt_sub.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    let shared = run_libra_command(&["rev-parse", "HEAD:shared/a"], p);
    assert_cli_success(&shared, "shared nested tree");
    let shared_id = String::from_utf8_lossy(&shared.stdout).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &shared_id, &alt_id], p),
        "replace the nested tree",
    );
    let object = p
        .join(".libra")
        .join("objects")
        .join(&alt_id[..2])
        .join(&alt_id[2..]);
    std::fs::remove_file(&object).expect("make the replacement dangle");
    let head_before = head_commit(p);

    let preview = run_libra_command(&["merge", "--dry-run", "feature"], p);
    assert!(
        !preview.status.success(),
        "the preview follows the replacement like the checkout and fails: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let real = run_libra_command(&["merge", "feature"], p);
    assert!(!real.status.success(), "the real merge fails at checkout");
    assert_eq!(head_commit(p), head_before, "HEAD never moved");
    assert!(
        !p.join(".libra").join("merge-state.json").exists(),
        "no merge state"
    );
}

/// MG-03: with a CONFLICT elsewhere, the real merge never checks out — it
/// writes conflict state through the raw tree view — so a dangling nested
/// `refs/replace` does not stop it. The preview mirrors that: it reports the
/// conflict (exit 1) instead of failing on the replacement the real merge
/// would never follow.
#[test]
fn merge_tree_walk_conflicted_dry_run_matches_the_real_conflict_path_under_a_dangling_replace() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("shared/a")).expect("dirs");
    std::fs::write(p.join("shared/a/leaf.txt"), "0\n").expect("leaf");
    std::fs::write(p.join("top.txt"), "0\n").expect("top");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["branch", "alt"], p), "branch alt");
    commit_file(p, "top.txt", "ours\n", "ours edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(p, "top.txt", "theirs\n", "theirs conflicting edit");
    assert_cli_success(&run_libra_command(&["checkout", "alt"], p), "co alt");
    commit_file(p, "shared/a/leaf.txt", "alt\n", "alt edit");
    let alt_sub = run_libra_command(&["rev-parse", "alt:shared/a"], p);
    assert_cli_success(&alt_sub, "alt nested tree");
    let alt_id = String::from_utf8_lossy(&alt_sub.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    let shared = run_libra_command(&["rev-parse", "HEAD:shared/a"], p);
    assert_cli_success(&shared, "shared nested tree");
    let shared_id = String::from_utf8_lossy(&shared.stdout).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &shared_id, &alt_id], p),
        "replace the nested tree",
    );
    let object = p
        .join(".libra")
        .join("objects")
        .join(&alt_id[..2])
        .join(&alt_id[2..]);
    std::fs::remove_file(&object).expect("make the replacement dangle");

    let preview = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_eq!(
        preview.status.code(),
        Some(1),
        "the preview reports the conflict, not the replacement: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let json = parse_json_stdout(&preview);
    assert_eq!(json["data"]["would_conflict"], true);

    let real = run_libra_command(&["merge", "feature"], p);
    assert_eq!(
        real.status.code(),
        Some(1),
        "the real merge writes conflict state: {}",
        String::from_utf8_lossy(&real.stderr)
    );
    assert!(
        p.join(".libra").join("merge-state.json").exists(),
        "conflict state written"
    );
    assert!(
        std::fs::read_to_string(p.join("top.txt"))
            .expect("top")
            .contains("<<<<<<<"),
        "the conflict is in the working tree"
    );
}

// ---------------------------------------------------------------------------
// MG-04: directory/file (D/F) collisions.
// ---------------------------------------------------------------------------

/// The D/F fixture: one side keeps (edits, or adds) a FILE `foo`, the other
/// side replaces it with a DIRECTORY `foo/` with content. `dir_on_theirs`
/// picks which side grows the directory; `file_in_base` says whether the
/// merge base already tracked the file (modify/delete + D/F, Git's stages 1+2)
/// or the file is a one-sided add (pure D/F, stage 2 only). Returns the repo
/// on `main` with `feature` ready to merge.
///
/// Libra's `checkout` cannot flip a path between file and directory yet
/// (pre-existing, registered in the dev doc), so every switch between the two
/// sides goes through the `root` branch, which tracks neither.
fn create_df_conflict_repo(dir_on_theirs: bool, file_in_base: bool) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "other.txt", "0\n", "root");
    assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
    if file_in_base {
        commit_file(p, "foo", "base file\n", "base with file foo");
    }
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    let make_dir = |p: &Path| {
        if file_in_base {
            assert_cli_success(&run_libra_command(&["rm", "foo"], p), "drop the file");
        }
        std::fs::create_dir_all(p.join("foo")).expect("mkdir foo");
        std::fs::write(p.join("foo/bar.txt"), "inside the directory\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add dir");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "foo becomes a directory", "--no-verify"],
                p,
            ),
            "dir commit",
        );
    };
    let edit_file = |p: &Path| commit_file(p, "foo", "edited file\n", "foo edited");
    let switch = |p: &Path, branch: &str| {
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", branch], p), "checkout");
    };
    if dir_on_theirs {
        edit_file(p);
        switch(p, "feature");
        make_dir(p);
    } else {
        make_dir(p);
        switch(p, "feature");
        edit_file(p);
    }
    switch(p, "main");
    repo
}

/// Run a merge and require Libra's CONFLICT exit — not the 128 an I/O failure
/// also carries — returning the output for further assertions.
fn merge_expecting_conflict(p: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let output = run_libra_command_with_stdin_and_env(args, p, "", env);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a D/F collision conflicts.\nstderr: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "{stderr}");
    output
}

fn index_stage_lines(p: &Path, path: &str) -> Vec<String> {
    let out = run_libra_command(&["ls-files", "-s"], p);
    assert_cli_success(&out, "ls-files -s");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.ends_with(&format!("\t{path}")))
        .map(|l| l.to_string())
        .collect()
}

/// G1 + G3 + G5 + G6: ours EDITED the file, theirs made the DIRECTORY. The
/// directory keeps `foo`; our file is moved to `foo~HEAD` and recorded there
/// as Git records it — the D/F relocation runs first, then the modify/delete
/// branch, so `foo~HEAD` carries the base on stage 1 and ours on stage 2
/// (git@3cb9185f6 merge-ort.c:4100-4198 then :4374; verified against
/// `git merge`: `100644 … 1 foo~HEAD` / `100644 … 2 foo~HEAD`), and the merge
/// prints Git's `CONFLICT (file/directory)` line.
#[test]
fn merge_df_conflict_file_on_ours_is_moved_to_head_suffix() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    let output = run_libra_command(&["merge", "feature"], p);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a D/F collision conflicts: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        stdout.contains(
            "CONFLICT (file/directory): directory in the way of foo from HEAD; moving it to foo~HEAD instead."
        ),
        "Git's message: {stdout}"
    );
    assert!(p.join("foo").is_dir(), "the directory keeps the path");
    assert_eq!(
        std::fs::read_to_string(p.join("foo/bar.txt")).expect("dir content"),
        "inside the directory\n"
    );
    assert!(
        stdout.contains(
            "CONFLICT (modify/delete): foo~HEAD deleted in feature and modified in HEAD.  Version HEAD of foo~HEAD left in tree."
        ),
        "Git's modify/delete line for the MOVED name: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD")).expect("moved file"),
        "edited file\n",
        "our version is left verbatim at the unique path, as Git's line says"
    );
    assert!(!p.join("foo").is_file() && index_stage_lines(p, "foo").is_empty());
    let stages = index_stage_lines(p, "foo~HEAD");
    assert!(
        stages.iter().any(|l| l.contains(" 2\t")) && stages.iter().any(|l| l.contains(" 1\t")),
        "stage 2 (ours) and stage 1 (the base's file), nothing at stage 0/3: {stages:?}"
    );
    assert!(
        !stages
            .iter()
            .any(|l| l.contains(" 0\t") || l.contains(" 3\t")),
        "no stage 0/3 for the moved file: {stages:?}"
    );
    let state = read_merge_state(p);
    assert_eq!(
        state["conflicted_paths"],
        serde_json::json!(["foo~HEAD"]),
        "the unmerged path is the moved file"
    );
}

/// G2 + G4: ours made the DIRECTORY, theirs edited the FILE — the file is moved
/// to `foo~<branch>` on stage 3.
#[test]
fn merge_df_conflict_file_on_theirs_is_moved_to_branch_suffix() {
    let repo = create_df_conflict_repo(false, true);
    let p = repo.path();
    let output = merge_expecting_conflict(p, &["merge", "feature"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        stdout.contains(
            "CONFLICT (file/directory): directory in the way of foo from feature; moving it to foo~feature instead."
        ),
        "{stdout}"
    );
    assert!(p.join("foo").is_dir());
    assert!(
        stdout.contains(
            "CONFLICT (modify/delete): foo~feature deleted in HEAD and modified in feature.  Version feature of foo~feature left in tree."
        ),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~feature")).expect("moved file"),
        "edited file\n"
    );
    let stages = index_stage_lines(p, "foo~feature");
    assert!(
        stages.iter().any(|l| l.contains(" 3\t")) && stages.iter().any(|l| l.contains(" 1\t")),
        "stage 3 (theirs) and stage 1 (base): {stages:?}"
    );
    assert_eq!(
        read_merge_state(p)["conflicted_paths"],
        serde_json::json!(["foo~feature"])
    );
}

/// G7 + G8: `--abort` restores the pre-merge file `foo`, removes the directory
/// the merge created and the moved `foo~HEAD`, and leaves no merge state.
#[test]
fn merge_df_conflict_abort_restores_the_file_and_removes_the_moved_copy() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    let head_before = head_commit(p);
    merge_expecting_conflict(p, &["merge", "feature"], &[]);
    assert!(p.join("foo~HEAD").exists() && p.join("foo").is_dir());

    assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "abort");
    assert_eq!(head_commit(p), head_before);
    assert!(p.join("foo").is_file(), "foo is a file again");
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).expect("foo"),
        "edited file\n"
    );
    assert!(!p.join("foo~HEAD").exists(), "the moved copy is cleaned up");
    assert!(!p.join(".libra").join("merge-state.json").exists());
    let status = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&status, "status");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "clean after abort: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// The moved file resolves like any unmerged path: staging it lets
/// `--continue` finish, and the merge commit carries BOTH the directory and
/// the moved file.
#[test]
fn merge_df_conflict_continue_after_staging_the_moved_file() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    merge_expecting_conflict(p, &["merge", "feature"], &[]);
    assert_cli_success(
        &run_libra_command(&["add", "foo~HEAD"], p),
        "stage the moved file",
    );
    assert_cli_success(&run_libra_command(&["merge", "--continue"], p), "continue");
    let listing = run_libra_command(&["ls-tree", "-r", "HEAD"], p);
    assert_cli_success(&listing, "ls-tree");
    let listing = String::from_utf8_lossy(&listing.stdout).to_string();
    assert!(
        listing.contains("\tfoo/bar.txt") && listing.contains("\tfoo~HEAD"),
        "{listing}"
    );
}

/// Both walks reach the same D/F verdict (the collision pass is shared).
#[test]
fn merge_df_conflict_is_identical_on_the_flat_walk() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    // The complete `--dry-run` summaries agree, `files_changed` included
    // (Codex R3: the incremental count is adjusted when the post-pass moves a
    // kept file out of the result).
    let summaries: Vec<serde_json::Value> = [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ]
    .iter()
    .map(|env| {
        let out = run_libra_command_with_stdin_and_env(
            &["--json", "merge", "--dry-run", "feature"],
            p,
            "",
            env,
        );
        assert_eq!(out.status.code(), Some(1));
        parse_json_stdout(&out)["data"].clone()
    })
    .collect();
    assert_eq!(
        summaries[0], summaries[1],
        "both walks preview the same summary"
    );
    assert_eq!(
        summaries[0]["files_changed"], 2,
        "foo gone from the result + foo/bar.txt"
    );
    let output = merge_expecting_conflict(
        p,
        &["merge", "feature"],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")],
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("moving it to foo~HEAD instead."),
        "the flat walk prints the same line"
    );
    assert!(p.join("foo").is_dir() && p.join("foo~HEAD").is_file());
    let stages = index_stage_lines(p, "foo~HEAD");
    assert!(stages.iter().any(|l| l.contains(" 1	")) && stages.iter().any(|l| l.contains(" 2	")));
    assert_eq!(
        read_merge_state(p)["conflicted_paths"],
        serde_json::json!(["foo~HEAD"])
    );
}

/// Pure D/F (no file in the base): ours ADDED `foo`, theirs added `foo/`. Git
/// records only our side at `foo~HEAD` (stage 2, no stage 1) and prints just
/// the file/directory line — verified against `git merge`: `AU foo~HEAD`.
#[test]
fn merge_df_conflict_added_file_is_moved_with_only_its_own_stage() {
    let repo = create_df_conflict_repo(true, false);
    let p = repo.path();
    let output = merge_expecting_conflict(p, &["merge", "feature"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        stdout.contains(
            "CONFLICT (file/directory): directory in the way of foo from HEAD; moving it to foo~HEAD instead."
        ),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD")).expect("moved file"),
        "edited file\n",
        "a one-sided add is written verbatim"
    );
    let stages = index_stage_lines(p, "foo~HEAD");
    assert_eq!(stages.len(), 1, "{stages:?}");
    assert!(stages[0].contains(" 2\t"), "stage 2 only: {stages:?}");
    assert!(p.join("foo").is_dir());
}

/// An UNCHANGED file replaced by a directory on the other side is a clean
/// deletion, with no D/F message — verified against `git merge` on a divergent
/// history (`Merge made by the 'ort' strategy`, `delete mode 100644 foo`).
#[test]
fn merge_df_unchanged_file_replaced_by_a_directory_merges_cleanly() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "other.txt", "0\n", "root");
    assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
    commit_file(p, "foo", "base file\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    commit_file(p, "other.txt", "ours\n", "unrelated");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    assert_cli_success(&run_libra_command(&["rm", "foo"], p), "rm");
    std::fs::create_dir_all(p.join("foo")).expect("dir");
    std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
    assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dir", "--no-verify"], p),
        "dir",
    );
    // `checkout` cannot flip foo/ back into a file: go through the hub.
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    let out = run_libra_command(&["merge", "feature"], p);
    assert_cli_success(&out, "clean");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("CONFLICT"),
        "no D/F message on a clean deletion"
    );
    assert!(p.join("foo").is_dir() && p.join("foo/bar.txt").is_file());
    assert!(index_stage_lines(p, "foo").is_empty());
}

/// A directory that merges to NOTHING is not in the way: the file stays put
/// (Git: "directory no longer in the way"). Ours deletes `foo/` entirely,
/// theirs adds file `foo` — a plain one-sided add, no conflict.
#[test]
fn merge_df_conflict_is_not_raised_when_the_directory_merges_to_nothing() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("foo")).expect("dir");
    std::fs::write(p.join("foo/bar.txt"), "x\n").expect("bar");
    assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base with dir", "--no-verify"], p),
        "base",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    // ours: delete the directory
    std::fs::remove_dir_all(p.join("foo")).expect("rm dir");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage removal");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "drop foo/", "--no-verify"], p),
        "ours",
    );
    // theirs: also delete the directory and add file foo
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    std::fs::remove_dir_all(p.join("foo")).expect("rm dir");
    std::fs::write(p.join("foo"), "now a file\n").expect("file");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "foo is a file", "--no-verify"], p),
        "theirs",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    assert_cli_success(&run_libra_command(&["merge", "feature"], p), "clean merge");
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).expect("foo"),
        "now a file\n"
    );
}

/// Codex MG-04 R1 (occupied name + nested directory), verified against
/// `git merge`: a tracked `foo~HEAD/` directory occupies the name, so the moved
/// file becomes `foo~HEAD_0`; the directory in the way is nested
/// (`foo/a/bar.txt`), and both `--restart` and `--abort` must put the file
/// `foo` back where `foo/a/` stood — the emptied directories are pruned rather
/// than left to block the write.
#[test]
fn merge_df_conflict_occupied_name_and_nested_directory_restart_and_abort() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "other.txt", "0\n", "root");
    assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
    std::fs::create_dir_all(p.join("foo~HEAD")).expect("dir");
    std::fs::write(p.join("foo~HEAD/bar.txt"), "taken\n").expect("taken");
    std::fs::write(p.join("foo"), "base file\n").expect("foo");
    assert_cli_success(
        &run_libra_command(&["add", "foo", "foo~HEAD/bar.txt"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "base",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    commit_file(p, "foo", "edited file\n", "ours edit");
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    assert_cli_success(&run_libra_command(&["rm", "foo"], p), "rm");
    std::fs::create_dir_all(p.join("foo/a")).expect("nested");
    std::fs::write(p.join("foo/a/bar.txt"), "nested\n").expect("nested file");
    assert_cli_success(
        &run_libra_command(&["add", "foo/a/bar.txt"], p),
        "add nested",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nested dir", "--no-verify"], p),
        "dir",
    );
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    let head_before = head_commit(p);

    let out = merge_expecting_conflict(p, &["merge", "feature"], &[]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains(
            "CONFLICT (file/directory): directory in the way of foo from HEAD; moving it to foo~HEAD_0 instead."
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "CONFLICT (modify/delete): foo~HEAD_0 deleted in feature and modified in HEAD.  Version HEAD of foo~HEAD_0 left in tree."
        ),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD_0")).expect("moved"),
        "edited file\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD/bar.txt")).expect("occupying dir"),
        "taken\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo/a/bar.txt")).expect("nested"),
        "nested\n"
    );
    let stages = index_stage_lines(p, "foo~HEAD_0");
    assert!(
        stages.iter().any(|l| l.contains(" 1\t")) && stages.iter().any(|l| l.contains(" 2\t")),
        "{stages:?}"
    );
    assert_eq!(
        read_merge_state(p)["conflicted_paths"],
        serde_json::json!(["foo~HEAD_0"])
    );

    // `--restart` re-runs from a restored tree and hits the same collision.
    let restart = merge_expecting_conflict(p, &["merge", "--restart"], &[]);
    assert!(String::from_utf8_lossy(&restart.stdout).contains("moving it to foo~HEAD_0 instead."));
    assert!(p.join("foo~HEAD_0").is_file() && p.join("foo/a/bar.txt").is_file());
    assert_eq!(
        read_merge_state(p)["conflicted_paths"],
        serde_json::json!(["foo~HEAD_0"])
    );

    assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "abort");
    assert_eq!(head_commit(p), head_before);
    assert!(
        p.join("foo").is_file(),
        "foo is the file again (foo/a/ was pruned)"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).expect("foo"),
        "edited file\n"
    );
    assert!(!p.join("foo~HEAD_0").exists());
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD/bar.txt")).expect("kept"),
        "taken\n"
    );
    let status = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&status, "status");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// Codex MG-04 R1: under `--json` the D/F announcement must not reach stdout —
/// the conflict travels in the error envelope on stderr, and the merge state is
/// still written.
#[test]
fn merge_df_conflict_json_keeps_stdout_machine_clean() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    let output = merge_expecting_conflict(p, &["--json", "merge", "feature"], &[]);
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "stdout must stay machine-clean: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(p.join("foo~HEAD").is_file() && p.join("foo").is_dir());
    assert_eq!(
        read_merge_state(p)["conflicted_paths"],
        serde_json::json!(["foo~HEAD"])
    );
}

/// MG-04, verified against real `git merge` (git@3cb9185f6 + `git mktree`):
/// a directory holding nothing but an EMPTY tree is "in the way" of the file
/// at the same path only when the merge base had nothing there.
///
/// * base has `foo` as a file and ours edits it → Git traverses the new
///   directory, finds no file, and reports a plain
///   `CONFLICT (modify/delete): foo` with stages 1 + 2 at `foo` itself;
/// * base has nothing at `foo` and ours adds it → Git defers the new
///   directory and adopts its tree verbatim, so the file moves to `foo~HEAD`.
///
/// Both walks must agree on both shapes.
#[test]
fn merge_df_conflict_empty_subtree_follows_gits_base_presence_rule() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        // (1) the base tracks the file: no relocation.
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        commit_file(p, "foo", "base file\n", "base with file foo");
        let theirs = craft_commit_with_empty_dir(p, &head_commit(p), true, Some("bar"));
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        commit_file(p, "foo", "edited file\n", "ours edits foo");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            !stdout.contains("file/directory"),
            "walk {env:?}: an empty-only subtree the base already had is not in the way: {stdout}"
        );
        assert!(
            !p.join("foo~HEAD").exists(),
            "walk {env:?}: nothing was moved"
        );
        let stages = index_stage_lines(p, "foo");
        assert!(
            stages.iter().any(|l| l.contains(" 1\t")) && stages.iter().any(|l| l.contains(" 2\t")),
            "walk {env:?}: the modify/delete stays at `foo`: {stages:?}"
        );
        assert_eq!(
            read_merge_state(p)["conflicted_paths"],
            serde_json::json!(["foo"])
        );

        // (2) the base has nothing at `foo`: Git relocates the added file.
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        let theirs = craft_commit_with_empty_dir(p, &head_commit(p), false, Some("bar"));
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        commit_file(p, "foo", "added file\n", "ours adds foo");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains(
                "CONFLICT (file/directory): directory in the way of foo from HEAD; moving it to foo~HEAD instead."
            ),
            "walk {env:?}: {stdout}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo~HEAD")).expect("moved file"),
            "added file\n"
        );
        let stages = index_stage_lines(p, "foo~HEAD");
        assert_eq!(stages.len(), 1, "walk {env:?}: stage 2 only: {stages:?}");
        assert!(stages[0].contains(" 2\t"), "walk {env:?}: {stages:?}");
        assert!(index_stage_lines(p, "foo").is_empty(), "walk {env:?}");
    }
}

/// Codex MG-04 R2, verified against `git merge`: a `foo~HEAD` only the merge
/// base had — deleted on both sides, absent from the result — still occupies
/// its name (Git's `unique_path` consults every input path), so the moved file
/// becomes `foo~HEAD_0`. Both walks.
#[test]
fn merge_df_conflict_deleted_input_path_still_occupies_its_name() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        std::fs::write(p.join("foo"), "base file\n").expect("foo");
        std::fs::write(p.join("foo~HEAD"), "gone\n").expect("foo~HEAD");
        assert_cli_success(&run_libra_command(&["add", "foo", "foo~HEAD"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "foo~HEAD"], p),
            "ours drops foo~HEAD",
        );
        commit_file(p, "foo", "edited file\n", "ours edit + drop");
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "foo", "foo~HEAD"], p),
            "theirs drops both",
        );
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "dir", "--no-verify"], p),
            "dir",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        // An UNTRACKED `foo~HEAD` recreated since is not the merge's to delete
        // (Codex R3): only paths tracked NOW and absent from the result go.
        std::fs::write(p.join("foo~HEAD"), "untracked\n").expect("untracked");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("moving it to foo~HEAD_0 instead."),
            "walk {env:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo~HEAD_0")).expect("moved"),
            "edited file\n"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo~HEAD")).expect("untracked survives"),
            "untracked\n",
            "walk {env:?}: a path the merge never tracked is left alone"
        );
        assert_eq!(
            read_merge_state(p)["conflicted_paths"],
            serde_json::json!(["foo~HEAD_0"])
        );
    }
}

/// Codex MG-04 R2, verified against `git merge -X theirs` / `-X ours`: a
/// strategy option settles content hunks, not a modify/delete under a
/// directory — the edited file still moves to `foo~HEAD` with stages 1 + 2
/// and both lines, whichever side `-X` favours.
#[test]
fn merge_df_conflict_strategy_option_keeps_the_modify_delete_conflict() {
    for favour in ["theirs", "ours"] {
        let repo = create_df_conflict_repo(true, true);
        let p = repo.path();
        let output = merge_expecting_conflict(p, &["merge", "-X", favour, "feature"], &[]);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains("moving it to foo~HEAD instead.")
                && stdout.contains(
                    "CONFLICT (modify/delete): foo~HEAD deleted in feature and modified in HEAD."
                ),
            "-X {favour}: {stdout}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo~HEAD")).expect("moved file"),
            "edited file\n",
            "-X {favour}: the edited version is kept, not discarded"
        );
        let stages = index_stage_lines(p, "foo~HEAD");
        assert!(
            stages.iter().any(|l| l.contains(" 1\t")) && stages.iter().any(|l| l.contains(" 2\t")),
            "-X {favour}: {stages:?}"
        );
        assert!(p.join("foo").is_dir());
    }
}

/// Codex MG-04 R2: an IGNORED symlink sitting where the moved file goes is
/// invisible to the untracked scan; the write must replace the link itself,
/// never follow it out of the working tree.
#[cfg(unix)]
#[test]
fn merge_df_conflict_replaces_an_ignored_symlink_at_the_moved_name() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    let outside = tempfile::tempdir().expect("outside");
    std::fs::write(outside.path().join("target.txt"), "outside\n").expect("target");
    // The ignore rule is committed on main (the fixture tracks `.libraignore`,
    // so a bare edit would count as a dirty worktree).
    std::fs::write(p.join(".libraignore"), "foo~HEAD\n").expect("ignore");
    assert_cli_success(
        &run_libra_command(&["add", ".libraignore"], p),
        "add ignore",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ignore foo~HEAD", "--no-verify"], p),
        "commit ignore",
    );
    std::os::unix::fs::symlink(outside.path().join("target.txt"), p.join("foo~HEAD"))
        .expect("symlink");

    merge_expecting_conflict(p, &["merge", "feature"], &[]);
    let meta = std::fs::symlink_metadata(p.join("foo~HEAD")).expect("moved file");
    assert!(
        meta.file_type().is_file(),
        "the link was replaced by the file"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD")).expect("moved file"),
        "edited file\n"
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("target.txt")).expect("outside"),
        "outside\n",
        "nothing was written through the link"
    );
}

/// Codex MG-04 R2: a merge never writes THROUGH a symlinked directory (Git:
/// "beyond a symbolic link"). An ignored `foo -> <outside>` would redirect
/// `foo/bar.txt`; the merge is refused before HEAD, index or the outside
/// directory change — on both walks.
#[cfg(unix)]
#[test]
fn merge_refuses_to_write_through_an_ignored_symlinked_directory() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "other.txt", "ours\n", "unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "dir", "--no-verify"], p),
            "dir",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(p.join(".libraignore"), "foo\n").expect("ignore");
        assert_cli_success(
            &run_libra_command(&["add", ".libraignore"], p),
            "add ignore",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ignore foo", "--no-verify"], p),
            "commit ignore",
        );
        std::os::unix::fs::symlink(outside.path(), p.join("foo")).expect("symlink");
        let head_before = head_commit(p);

        let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert!(
            !output.status.success(),
            "walk {env:?}: the merge must be refused"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("symbolic link"), "walk {env:?}: {stderr}");
        assert_eq!(head_commit(p), head_before, "walk {env:?}: HEAD untouched");
        assert!(
            !outside.path().join("bar.txt").exists(),
            "walk {env:?}: nothing was written outside the working tree"
        );
        assert!(
            index_stage_lines(p, "foo/bar.txt").is_empty(),
            "walk {env:?}: index untouched"
        );
        assert!(!p.join(".libra").join("merge-state.json").exists());
    }
}

/// Build a commit whose root tree holds an EMPTY directory `foo` next to the
/// blobs of `parent`'s tree — a shape no working tree can produce, crafted
/// through the plumbing. Returns the commit id.
fn craft_commit_with_empty_dir(
    p: &Path,
    parent: &str,
    drop_foo_blob: bool,
    nested: Option<&str>,
) -> String {
    let raw = |hex: &str| -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
            .collect()
    };
    let hash_tree = |bytes: &[u8], name: &str| -> String {
        let path = p.join(name);
        std::fs::write(&path, bytes).expect("tree bytes");
        let out = run_libra_command(&["hash-object", "-t", "tree", "-w", "--literally", name], p);
        assert_cli_success(&out, "hash-object tree");
        std::fs::remove_file(&path).expect("cleanup");
        stdout_trimmed(&out)
    };
    let empty = hash_tree(b"", ".empty-tree");
    // The parent's leaves (blobs at the root only in these fixtures).
    let listing = run_libra_command(&["ls-tree", parent], p);
    assert_cli_success(&listing, "ls-tree");
    let mode_of = |meta: &str| meta.split_whitespace().next().expect("mode").to_string();
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let (meta, name) = line.split_once('\t').expect("ls-tree line");
        if name == "foo" {
            // The crafted tree provides `foo` itself (as the directory below);
            // whatever the parent had there — a blob or a directory — is
            // replaced.
            assert!(
                drop_foo_blob || mode_of(meta) == "040000",
                "`foo` is replaced"
            );
            continue;
        }
        let mut parts = meta.split_whitespace();
        let mode = parts.next().expect("mode");
        let _kind = parts.next();
        let id = parts.next().expect("id");
        assert_ne!(mode, "040000", "fixture roots hold blobs beside `foo` only");
        let mut entry = format!("{} {name}\0", mode.trim_start_matches('0')).into_bytes();
        entry.extend(raw(id));
        entries.push((name.to_string(), entry));
    }
    // `nested`: `foo/` holds one EMPTY subtree under that name (a directory
    // that contributes no file); `None` makes `foo` itself the empty tree.
    let foo_tree = if let Some(name) = nested {
        let mut child = format!("40000 {name}\0").into_bytes();
        child.extend(raw(&empty));
        hash_tree(&child, ".foo-tree")
    } else {
        empty.clone()
    };
    let mut foo_entry = b"40000 foo\0".to_vec();
    foo_entry.extend(raw(&foo_tree));
    // Git orders tree entries by name, a directory as `name/`.
    entries.push(("foo/".to_string(), foo_entry));
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let root: Vec<u8> = entries.into_iter().flat_map(|(_, bytes)| bytes).collect();
    let root = hash_tree(&root, ".root-tree");
    let out = run_libra_command(
        &[
            "commit-tree",
            &root,
            "-p",
            parent,
            "-m",
            "crafted empty dir",
        ],
        p,
    );
    assert_cli_success(&out, "commit-tree");
    stdout_trimmed(&out)
}

/// Codex MG-04 R3: an empty `foo/` in the BASE next to two different files
/// `foo` added on either side is an add/add conflict — stages 2 and 3, no
/// stage 1 (the base's directory marker is not a file) — on both walks.
#[test]
fn merge_add_add_conflict_over_an_empty_base_directory_has_no_stage_1() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        let base = craft_commit_with_empty_dir(p, &head_commit(p), false, None);
        for branch in ["main", "feature"] {
            assert_cli_success(
                &run_libra_command(&["update-ref", &format!("refs/heads/{branch}"), &base], p),
                "branch at the crafted base",
            );
        }
        commit_file(p, "foo", "a\n", "ours adds foo");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(p, "foo", "b\n", "theirs adds foo");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        merge_expecting_conflict(p, &["merge", "feature"], env);
        let stages = index_stage_lines(p, "foo");
        assert!(
            stages.iter().any(|l| l.contains(" 2\t")) && stages.iter().any(|l| l.contains(" 3\t")),
            "walk {env:?}: {stages:?}"
        );
        assert!(
            !stages.iter().any(|l| l.contains(" 1\t")),
            "walk {env:?}: the base's empty directory is not a stage: {stages:?}"
        );
        assert_eq!(
            read_merge_state(p)["conflicted_paths"],
            serde_json::json!(["foo"])
        );
    }
}

/// Codex MG-04 R3 (P2): an empty base directory turning into a file on one
/// side is one added file — both walks count it, and the merge is clean.
#[test]
fn merge_empty_directory_turning_into_a_file_counts_one_change() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        let base = craft_commit_with_empty_dir(p, &head_commit(p), false, None);
        for branch in ["main", "feature"] {
            assert_cli_success(
                &run_libra_command(&["update-ref", &format!("refs/heads/{branch}"), &base], p),
                "branch at the crafted base",
            );
        }
        commit_file(p, "other.txt", "ours\n", "unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(p, "foo", "now a file\n", "theirs adds foo");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let preview = run_libra_command_with_stdin_and_env(
            &["--json", "merge", "--dry-run", "feature"],
            p,
            "",
            env,
        );
        assert_cli_success(&preview, "dry-run");
        let data = parse_json_stdout(&preview)["data"].clone();
        assert_eq!(data["files_changed"], 1, "walk {env:?}: {data}");
        assert!(data["would_conflict"].is_null());
        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("foo")).expect("foo"),
            "now a file\n"
        );
    }
}

/// Codex MG-04 R3: a TRACKED symlink `foo` on ours giving way to theirs'
/// directory `foo/` is a legitimate transition — the link is one of the paths
/// the merge removes, so the write of `foo/bar.txt` is allowed, and the link
/// moves to `foo~HEAD` (stage 2, mode 120000) like any D/F file. Both walks.
#[cfg(unix)]
#[test]
fn merge_df_conflict_tracked_symlink_gives_way_to_a_directory() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::os::unix::fs::symlink("other.txt", p.join("foo")).expect("symlink");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add link");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours: symlink foo", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs: dir foo", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("moving it to foo~HEAD instead."),
            "walk {env:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            p.join("foo").is_dir() && p.join("foo/bar.txt").is_file(),
            "walk {env:?}"
        );
        let stages = index_stage_lines(p, "foo~HEAD");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(
            stages[0].starts_with("120000") && stages[0].contains(" 2\t"),
            "walk {env:?}: the link itself is what moved: {stages:?}"
        );
        // Git checks out a real link at the moved name, not its target text.
        let moved = std::fs::symlink_metadata(p.join("foo~HEAD")).expect("moved link");
        assert!(
            moved.file_type().is_symlink(),
            "walk {env:?}: a symlink moved as a symlink"
        );
        assert_eq!(
            std::fs::read_link(p.join("foo~HEAD")).expect("link target"),
            std::path::PathBuf::from("other.txt"),
            "walk {env:?}"
        );
    }
}

/// Codex MG-04 R3: a tracked `gone/file` the merge removes, while the working
/// tree's `gone` is an IGNORED symlink to a directory outside the repository:
/// unlinking through the link would delete an external file, so the merge is
/// refused before anything changes — both walks.
#[cfg(unix)]
#[test]
fn merge_refuses_to_unlink_a_tracked_file_through_an_ignored_symlinked_directory() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::write(p.join("other.txt"), "0\n").expect("other");
        std::fs::create_dir_all(p.join("gone")).expect("dir");
        std::fs::write(p.join("gone/file"), "keep\n").expect("file");
        assert_cli_success(
            &run_libra_command(&["add", "other.txt", "gone/file"], p),
            "add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
            "root",
        );
        std::fs::write(p.join(".libraignore"), "gone\n").expect("ignore");
        assert_cli_success(
            &run_libra_command(&["add", ".libraignore"], p),
            "add ignore",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ignore gone", "--no-verify"], p),
            "ignore",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "other.txt", "ours\n", "unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "gone/file"], p),
            "theirs drops it",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "drop gone/file", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("file"), "keep\n").expect("external file");
        std::fs::remove_dir_all(p.join("gone")).expect("drop the real dir");
        std::os::unix::fs::symlink(outside.path(), p.join("gone")).expect("symlink");
        let head_before = head_commit(p);

        let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert!(!output.status.success(), "walk {env:?}: refused");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("symbolic link"), "walk {env:?}: {stderr}");
        assert_eq!(head_commit(p), head_before, "walk {env:?}: HEAD untouched");
        assert_eq!(
            std::fs::read_to_string(outside.path().join("file")).expect("external file"),
            "keep\n",
            "walk {env:?}: nothing outside the working tree was unlinked"
        );
        assert!(!p.join(".libra").join("merge-state.json").exists());
    }
}

/// Codex MG-04 R3: a hook that plants an IGNORED symlink where the merge will
/// write is caught by the post-hook traversal recheck — before HEAD moves on
/// the flat walk, and inherently before HEAD on the incremental walk. Both
/// hook checkpoints, both walks.
#[cfg(unix)]
#[test]
fn merge_refuses_a_hook_planted_ignored_symlink_before_head_moves() {
    use std::os::unix::fs::PermissionsExt;
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for hook_name in ["pre-merge-commit", "commit-msg"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            commit_file(p, "top.txt", "0\n", "root");
            assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
            // The ignore rule is ours only, so theirs can still stage the path.
            std::fs::write(p.join(".libraignore"), "newdir\n").expect("ignore");
            assert_cli_success(
                &run_libra_command(&["add", ".libraignore"], p),
                "add ignore",
            );
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "ignore newdir", "--no-verify"], p),
                "ignore",
            );
            commit_file(p, "top.txt", "ours\n", "ours edit");
            assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
            commit_file(
                p,
                "newdir/sub/leaf.txt",
                "theirs\n",
                "theirs adds a subtree",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
            let outside = tempfile::tempdir().expect("outside");
            let hooks = p.join(".libra").join("hooks");
            std::fs::create_dir_all(&hooks).expect("hooks dir");
            let hook = hooks.join(hook_name);
            std::fs::write(
                &hook,
                format!(
                    "#!/bin/sh\nln -s '{}' \"$LIBRA_WORK_TREE/newdir\"\n",
                    outside.path().display()
                ),
            )
            .expect("write hook");
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            let head_before = head_commit(p);

            let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
            assert!(
                !output.status.success(),
                "walk {env:?} hook {hook_name}: refused"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("symbolic link"),
                "walk {env:?} hook {hook_name}: {stderr}"
            );
            assert_eq!(
                head_commit(p),
                head_before,
                "walk {env:?} hook {hook_name}: HEAD"
            );
            assert!(
                !outside.path().join("sub").exists(),
                "walk {env:?} hook {hook_name}: nothing written outside"
            );
            assert!(!p.join(".libra").join("merge-state.json").exists());
        }
    }
}

/// Codex MG-04 pre-review: a tracked DANGLING symlink `foo` giving way to
/// theirs' directory `foo/` must merge cleanly — the removal test may not
/// follow the link (`exists()` does), or the write of `foo/bar.txt` fails
/// after the flat engine has already moved HEAD. Verified against
/// `git merge`: `delete mode 120000 foo` / `create mode 100644 foo/bar.txt`.
#[cfg(unix)]
#[test]
fn merge_dangling_tracked_symlink_gives_way_to_a_directory_cleanly() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        // The hub must predate both shapes: `checkout` cannot flip a path
        // between a directory and a file/symlink (registered residual).
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        std::os::unix::fs::symlink("does-not-exist", p.join("foo")).expect("dangling link");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add link");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base: dangling link", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "other.txt", "ours\n", "ours unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "foo"], p),
            "theirs drops the link",
        );
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs: dir foo", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("foo/bar.txt")).expect("dir content"),
            "bar\n",
            "walk {env:?}"
        );
        assert!(
            std::fs::symlink_metadata(p.join("foo"))
                .expect("foo")
                .is_dir(),
            "walk {env:?}: the dangling link gave way"
        );
        let status = run_libra_command(&["status", "--short"], p);
        assert_cli_success(&status, "status");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "walk {env:?}: HEAD, index and worktree agree: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

/// Codex MG-04 pre-review: when the merge is REFUSED at the moved name (an
/// untracked `foo~HEAD` would be overwritten) nothing was moved, so — as in
/// Git — no `CONFLICT (file/directory)` line is printed and no merge state is
/// left behind.
#[test]
fn merge_df_conflict_refused_at_the_moved_name_announces_nothing() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    let head_before = head_commit(p);
    std::fs::write(p.join("foo~HEAD"), "untracked\n").expect("untracked");

    let output = run_libra_command(&["merge", "feature"], p);
    assert!(!output.status.success(), "refused");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !stdout.contains("CONFLICT"),
        "nothing was moved, so nothing is announced: {stdout}"
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "{stderr}");
    assert!(
        stderr.contains("foo~HEAD"),
        "the collision is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before);
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD")).expect("untracked survives"),
        "untracked\n"
    );
    assert!(p.join("foo").is_file(), "our file is untouched");
    assert!(!p.join(".libra").join("merge-state.json").exists());
}

/// Codex MG-04 pre-review: a directory that must become a FILE while IGNORED
/// content lives inside it is refused BEFORE the merge mutates anything —
/// the takeover only ever removes this merge's own tracked files.
#[test]
fn merge_refuses_to_replace_a_directory_holding_ignored_content() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        std::fs::write(p.join(".libraignore"), "foo/keep.log\n").expect("ignore");
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(
            &run_libra_command(&["add", ".libraignore", "foo/bar.txt"], p),
            "add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base: dir foo", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "other.txt", "ours\n", "ours unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "foo/bar.txt"], p),
            "drop the dir",
        );
        std::fs::write(p.join("foo"), "now a file\n").expect("file");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add file");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs: foo is a file", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        // An ignored build artefact inside the directory the merge must replace.
        std::fs::write(p.join("foo/keep.log"), "ignored\n").expect("ignored file");
        let head_before = head_commit(p);

        let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert!(!output.status.success(), "walk {env:?}: refused");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("foo/keep.log"),
            "walk {env:?}: the blocker is named: {stderr}"
        );
        assert_eq!(head_commit(p), head_before, "walk {env:?}: HEAD untouched");
        assert_eq!(
            std::fs::read_to_string(p.join("foo/keep.log")).expect("ignored file survives"),
            "ignored\n",
            "walk {env:?}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo/bar.txt")).expect("tracked file survives"),
            "bar\n",
            "walk {env:?}: refused before any removal"
        );
    }
}

/// Codex MG-04 pre-review: with more than one conflict the unmerged paths,
/// the announcement and the `--dry-run` report follow path order, as Git's
/// sorted `process_entries` output does — the relocated path included.
#[test]
fn merge_df_conflict_paths_are_reported_in_path_order() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    // A second, ordinary content conflict on a path sorting BEFORE `foo`.
    // (Every switch goes through the `root` hub: `checkout` cannot flip `foo`
    // between a file and a directory.)
    commit_file(p, "a-shared.txt", "ours\n", "ours edits a-shared");
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "a-shared.txt", "theirs\n", "theirs edits a-shared");
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

    let preview = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_eq!(preview.status.code(), Some(1));
    let json = parse_json_stdout(&preview);
    assert_eq!(
        json["data"]["conflicted_paths"],
        serde_json::json!(["a-shared.txt", "foo~HEAD"]),
        "{json}"
    );
    merge_expecting_conflict(p, &["merge", "feature"], &[]);
    assert_eq!(
        read_merge_state(p)["conflicted_paths"],
        serde_json::json!(["a-shared.txt", "foo~HEAD"])
    );
}

/// Codex MG-04 R4: a tracked symlink whose target is not valid UTF-8 relocates
/// byte-for-byte (link targets are raw bytes), and an EMPTY directory standing
/// at the moved name is taken over rather than failing after the merge state
/// was written. Both walks.
#[cfg(unix)]
#[test]
fn merge_df_conflict_moves_a_non_utf8_symlink_over_an_empty_directory() {
    use std::os::unix::ffi::OsStrExt;
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        let target = std::ffi::OsStr::from_bytes(&[0xff, 0xfe, b'A']);
        std::os::unix::fs::symlink(target, p.join("foo")).expect("weird link");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add link");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base: non-utf8 link", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "other.txt", "ours\n", "ours unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "foo"], p),
            "theirs drops the link",
        );
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs: dir foo", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        // Ours also EDITED the link, so it must move instead of being deleted.
        std::fs::remove_file(p.join("foo")).expect("drop the link");
        let edited = std::ffi::OsStr::from_bytes(&[0xff, 0xfe, b'B']);
        std::os::unix::fs::symlink(edited, p.join("foo")).expect("edited link");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "stage the edit");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours: retarget the link", "--no-verify"],
                p,
            ),
            "ours",
        );
        // An EMPTY directory already sits where the link will move.
        std::fs::create_dir_all(p.join("foo~HEAD")).expect("empty dir at the moved name");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("moving it to foo~HEAD instead."),
            "walk {env:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let moved = std::fs::read_link(p.join("foo~HEAD")).expect("moved link");
        assert_eq!(
            moved.as_os_str().as_bytes(),
            &[0xff, 0xfe, b'B'],
            "walk {env:?}: the raw target survives"
        );
        let stages = index_stage_lines(p, "foo~HEAD");
        assert!(
            stages.iter().any(|line| line.starts_with("120000")),
            "walk {env:?}: {stages:?}"
        );
    }
}

/// Codex MG-04 R4, verified against `git merge`: an IGNORED file standing at
/// the moved name is expendable — Git replaces it (only *untracked,
/// non-ignored* files refuse the merge), and Libra follows.
#[test]
fn merge_df_conflict_replaces_an_ignored_file_at_the_moved_name_like_git() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    std::fs::write(p.join(".libraignore"), "foo~HEAD\n").expect("ignore");
    assert_cli_success(
        &run_libra_command(&["add", ".libraignore"], p),
        "add ignore",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ignore the moved name", "--no-verify"], p),
        "commit ignore",
    );
    std::fs::write(p.join("foo~HEAD"), "expendable\n").expect("ignored file");

    let output = merge_expecting_conflict(p, &["merge", "feature"], &[]);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("moving it to foo~HEAD instead."),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo~HEAD")).expect("moved file"),
        "edited file\n",
        "as in Git, an ignored file at the moved name is replaced"
    );
}

/// Codex MG-04 R5: `--abort` removes a moved DANGLING symlink. The restored
/// index does not track the moved name, so nothing else would ever clean it
/// up, and `is_file()` follows the link and reports false for a dangling one.
#[cfg(unix)]
#[test]
fn merge_df_conflict_abort_removes_a_moved_dangling_symlink() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        std::os::unix::fs::symlink("does-not-exist", p.join("foo")).expect("dangling link");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add link");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base: dangling link", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        // Ours retargets the link, so it must MOVE rather than be deleted.
        std::fs::remove_file(p.join("foo")).expect("drop");
        std::os::unix::fs::symlink("still-missing", p.join("foo")).expect("retarget");
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "stage retarget");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours: retarget", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "foo"], p),
            "theirs drops the link",
        );
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs: dir foo", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        let head_before = head_commit(p);

        merge_expecting_conflict(p, &["merge", "feature"], env);
        assert!(
            std::fs::symlink_metadata(p.join("foo~HEAD"))
                .expect("moved link")
                .file_type()
                .is_symlink(),
            "walk {env:?}"
        );
        assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "abort");
        assert_eq!(head_commit(p), head_before, "walk {env:?}");
        assert!(
            std::fs::symlink_metadata(p.join("foo~HEAD")).is_err(),
            "walk {env:?}: the moved dangling link is cleaned up"
        );
        let status = run_libra_command(&["status", "--short"], p);
        assert_cli_success(&status, "status");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "walk {env:?}: clean after abort: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

/// Codex MG-04 R5, verified against `git merge`: rewriting a tracked file
/// REPLACES the directory entry (a new inode), so a hard link to the old
/// content elsewhere keeps its own bytes instead of being truncated in place.
#[cfg(unix)]
#[test]
fn merge_replaces_the_directory_entry_of_a_rewritten_file() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "tracked.txt", "base\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    commit_file(p, "other.txt", "ours\n", "ours unrelated");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "tracked.txt", "theirs\n", "theirs rewrites it");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    let alias_dir = tempfile::tempdir().expect("alias dir");
    let alias = alias_dir.path().join("alias.txt");
    std::fs::hard_link(p.join("tracked.txt"), &alias).expect("hard link");

    assert_cli_success(&run_libra_command(&["merge", "feature"], p), "clean merge");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).expect("merged file"),
        "theirs\n"
    );
    assert_eq!(
        std::fs::read_to_string(&alias).expect("alias"),
        "base\n",
        "the merge replaced the entry instead of truncating the shared inode"
    );
}

/// Codex MG-04 R6: the flat engine's own flattener (which keeps empty
/// subtrees as markers) must report a missing nested tree as repository
/// corruption instead of panicking, and refuse before HEAD moves.
#[test]
fn merge_flat_walk_reports_a_missing_nested_tree_instead_of_panicking() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "top.txt", "0\n", "root");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    commit_file(p, "ours.txt", "ours\n", "ours edit");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(
        p,
        "newdir/sub/leaf.txt",
        "theirs\n",
        "theirs adds a subtree",
    );
    let nested = run_libra_command(&["rev-parse", "HEAD:newdir/sub"], p);
    assert_cli_success(&nested, "rev-parse the nested tree");
    let nested_id = stdout_trimmed(&nested);
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    let object = p
        .join(".libra")
        .join("objects")
        .join(&nested_id[..2])
        .join(&nested_id[2..]);
    assert!(object.exists(), "loose object: {}", object.display());
    std::fs::remove_file(&object).expect("simulate corruption");
    let head_before = head_commit(p);

    let output = run_libra_command_with_stdin_and_env(
        &["merge", "feature"],
        p,
        "",
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")],
    );
    assert!(!output.status.success(), "the merge is refused");
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(
        report.error_code, "LBR-REPO-002",
        "a missing tree is repository corruption, not a panic: {stderr}"
    );
    assert!(
        stderr.contains(&nested_id),
        "the unreadable tree is named: {stderr}"
    );
    assert_eq!(head_commit(p), head_before, "HEAD never moved");
    assert!(!p.join("newdir").exists());
}

/// Codex MG-04 R7: every merge write carries the entry's TYPE and MODE — a
/// tracked symlink stays a symlink and an executable keeps `0755` — on the
/// clean path, through `--abort`, and on both walks. (This also closes the
/// residual MG-03 registered: merge's checkout writer used to leave the
/// executable bit and symlink targets to whatever was already on disk.)
#[cfg(unix)]
#[test]
fn merge_preserves_symlinks_and_executable_bits_when_it_writes() {
    use std::os::unix::fs::PermissionsExt;
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "target.txt", "target\n", "root");
        std::fs::write(p.join("tool.sh"), "#!/bin/sh\necho ours\n").expect("tool");
        // The base script is NOT executable: `feature` adds both the new
        // content and the executable bit, so the merge write must set `0755`
        // from the merged entry rather than inherit the 0644 on disk.
        std::fs::set_permissions(p.join("tool.sh"), std::fs::Permissions::from_mode(0o644))
            .expect("chmod");
        std::os::unix::fs::symlink("target.txt", p.join("link")).expect("symlink");
        assert_cli_success(&run_libra_command(&["add", "tool.sh", "link"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base: link + script", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "ours.txt", "ours\n", "ours unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        // Theirs rewrites the script and adds the executable bit so the merge
        // must write it.
        std::fs::write(p.join("tool.sh"), "#!/bin/sh\necho theirs\n").expect("tool");
        std::fs::set_permissions(p.join("tool.sh"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        assert_cli_success(&run_libra_command(&["add", "tool.sh"], p), "add tool");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs rewrites the script", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        // ADR-FM-05 (FM-04): a mode-only worktree change is now a real
        // modification, so the merge refuses before writing anything — Git
        // reports "Your local changes ... would be overwritten by merge" for
        // the same setup.
        std::fs::set_permissions(p.join("tool.sh"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod up");
        let refused = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_ne!(
            refused.status.code(),
            Some(0),
            "walk {env:?}: merge must refuse on a mode-only change"
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(
                "Your local changes to the following files would be overwritten by merge:"
            ) && String::from_utf8_lossy(&refused.stderr).contains("tool.sh"),
            "walk {env:?}: refusal diagnostic: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert_eq!(
            std::fs::metadata(p.join("tool.sh"))
                .expect("script")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "walk {env:?}: a refused merge writes nothing"
        );

        // Restore the recorded mode and merge: the write must carry the merged
        // entry's executable bit even though the on-disk file was 0644.
        std::fs::set_permissions(p.join("tool.sh"), std::fs::Permissions::from_mode(0o644))
            .expect("chmod back");
        assert_cli_success(
            &run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env),
            "clean merge",
        );
        let script = std::fs::metadata(p.join("tool.sh")).expect("script");
        assert_eq!(
            script.permissions().mode() & 0o777,
            0o755,
            "walk {env:?}: the executable bit is written, not inherited"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("tool.sh")).expect("script"),
            "#!/bin/sh\necho theirs\n"
        );
        let link = std::fs::symlink_metadata(p.join("link")).expect("link");
        assert!(
            link.file_type().is_symlink(),
            "walk {env:?}: a tracked symlink is written as a symlink"
        );
        assert_eq!(
            std::fs::read_link(p.join("link")).expect("target"),
            std::path::PathBuf::from("target.txt"),
            "walk {env:?}"
        );
        let listing = run_libra_command(&["ls-files", "-s"], p);
        assert_cli_success(&listing, "ls-files");
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        assert!(
            listing.contains("100755") && listing.contains("120000"),
            "walk {env:?}: the index keeps both modes: {listing}"
        );
    }
}

/// Codex MG-04 R8: when the directory is NOT in the way (an empty-only
/// subtree the base already had) the surviving file must not end up beside a
/// leftover subtree entry — the result tree would carry a blob and a directory
/// under one name. Theirs REPLACES the base's empty `foo/bar` with an equally
/// empty `foo/baz`, so the incremental walk records a fresh subtree beneath
/// the file ours keeps. Both walks must produce the same tree: only `foo`.
#[test]
fn merge_keeps_only_the_file_when_an_empty_subtree_is_not_in_the_way() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        let root = head_commit(p);
        // base: `foo/` holding one empty subtree; ours: a file at `foo`.
        let base = craft_commit_with_empty_dir(p, &root, false, Some("bar"));
        for branch in ["main", "feature"] {
            assert_cli_success(
                &run_libra_command(&["update-ref", &format!("refs/heads/{branch}"), &base], p),
                "branch at the crafted base",
            );
        }
        commit_file(p, "foo", "ours file\n", "ours puts a file at foo");
        // theirs: the same shape with a DIFFERENT empty subtree name.
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        let theirs = craft_commit_with_empty_dir(p, &base, false, Some("baz"));
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        let listing = run_libra_command(&["ls-tree", "-r", "-t", "HEAD"], p);
        assert_cli_success(&listing, "ls-tree");
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        let foo_entries: Vec<&str> = listing
            .lines()
            .filter(|line| line.ends_with("\tfoo") || line.contains("\tfoo/"))
            .collect();
        assert_eq!(
            foo_entries.len(),
            1,
            "walk {env:?}: exactly one entry at `foo`, and it is the file: {foo_entries:?}"
        );
        assert!(
            foo_entries[0].starts_with("100644") && foo_entries[0].ends_with("\tfoo"),
            "walk {env:?}: {foo_entries:?}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo")).expect("foo"),
            "ours file\n",
            "walk {env:?}"
        );
    }
}

/// Codex MG-04 R9, verified against `git merge`: an IGNORED regular file
/// standing where a merged directory must go is replaced by that directory
/// (git: `create mode 100644 foo/bar.txt`, `foo` becomes a directory). Without
/// clearing it, `create_dir_all` fails mid-write — and on the flat engine that
/// happens after HEAD has already moved.
#[test]
fn merge_replaces_an_ignored_file_standing_where_a_directory_must_go() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        std::fs::write(p.join(".libraignore"), "foo\n").expect("ignore");
        assert_cli_success(
            &run_libra_command(&["add", ".libraignore"], p),
            "add ignore",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ignore foo", "--no-verify"], p),
            "ignore",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(p, "other.txt", "ours\n", "ours unrelated");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::create_dir_all(p.join("foo")).expect("dir");
        std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
        // A tracked SYMLINK beneath the same directory: its writer takes the
        // other branch and needs the same ancestor rule (Codex R10).
        #[cfg(unix)]
        std::os::unix::fs::symlink("bar.txt", p.join("foo/link")).expect("link");
        #[cfg(unix)]
        let staged = ["add", "-f", "foo/bar.txt", "foo/link"];
        #[cfg(not(unix))]
        let staged = ["add", "-f", "foo/bar.txt"];
        assert_cli_success(&run_libra_command(&staged, p), "add the ignored path");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs adds foo/bar.txt", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        // `main` never had `foo/`, so checkout already removed it; put an
        // IGNORED file exactly where the merge must create the directory.
        let _ = std::fs::remove_dir_all(p.join("foo"));
        std::fs::write(p.join("foo"), "expendable\n").expect("ignored file in the way");
        let head_before = head_commit(p);

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_ne!(
            head_commit(p),
            head_before,
            "walk {env:?}: the merge completed"
        );
        assert!(
            p.join("foo").is_dir(),
            "walk {env:?}: the ignored file gave way to the directory"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("foo/bar.txt")).expect("merged file"),
            "bar\n",
            "walk {env:?}"
        );
        let status = run_libra_command(&["status", "--short"], p);
        assert_cli_success(&status, "status");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "walk {env:?}: HEAD, index and worktree agree: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

/// MG-05 fixture: the base tracks `old.txt`; ours renames it to `new.txt`
/// (optionally editing it), theirs edits it in place. Returns the repo on
/// `main` with `feature` ready to merge.
fn create_rename_repo(our_edit: Option<&str>, their_edit: &str) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
    commit_file(p, "old.txt", base, "base tracks old.txt");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    std::fs::rename(p.join("old.txt"), p.join("new.txt")).expect("rename");
    if let Some(content) = our_edit {
        std::fs::write(p.join("new.txt"), content).expect("our edit");
    }
    assert_cli_success(
        &run_libra_command(&["add", "-A", "."], p),
        "stage the rename",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours renames old.txt", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "old.txt", their_edit, "theirs edits old.txt");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    repo
}

/// G1 + G2: one side renames, the other edits the same file — the merge is
/// clean and the result carries the other side's edit at the NEW path, on
/// both walks (Git: `detect_regular_renames` + `process_renames`).
#[test]
fn merge_rename_with_other_side_edit_merges_at_the_new_path() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let their = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let repo = create_rename_repo(None, their);
        let p = repo.path();
        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("new.txt")).expect("merged file"),
            their,
            "walk {env:?}: the other side's edit followed the rename"
        );
        assert!(
            !p.join("old.txt").exists(),
            "walk {env:?}: the source is gone"
        );
        let listing = run_libra_command(&["ls-files", "-s"], p);
        assert_cli_success(&listing, "ls-files");
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        assert!(
            listing.contains("\tnew.txt") && !listing.contains("\told.txt"),
            "walk {env:?}: {listing}"
        );
    }
}

/// G3 + G4 + G5: both sides changed the renamed file in conflicting ways —
/// the conflict is presented at the NEW path, with stage 1 holding the base's
/// content from the ORIGINAL path and stages 2/3 the two sides.
#[test]
fn merge_rename_conflict_is_presented_at_the_new_path() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let ours = "line1\nours\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let theirs = "line1\ntheirs\nline3\nline4\nline5\nline6\nline7\nline8\n";
        let repo = create_rename_repo(Some(ours), theirs);
        let p = repo.path();
        let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "walk {env:?}: {stderr}");
        assert_eq!(report.error_code, "LBR-CONFLICT-002");
        let markers = std::fs::read_to_string(p.join("new.txt")).expect("conflicted file");
        assert!(
            markers.contains("<<<<<<<") && markers.contains("ours") && markers.contains("theirs"),
            "walk {env:?}: markers at the new path: {markers}"
        );
        let stages = index_stage_lines(p, "new.txt");
        assert_eq!(stages.len(), 3, "walk {env:?}: {stages:?}");
        assert!(index_stage_lines(p, "old.txt").is_empty(), "walk {env:?}");
        // Stage 1 is the base blob — the content the ORIGINAL path had.
        let base_blob = {
            let out = run_libra_command(&["rev-parse", "main~1:old.txt"], p);
            assert_cli_success(&out, "rev-parse the base blob");
            stdout_trimmed(&out)
        };
        assert!(
            stages
                .iter()
                .any(|line| line.contains(&base_blob) && line.contains(" 1\t")),
            "walk {env:?}: stage 1 keeps the base content: {stages:?}"
        );
        assert_eq!(
            read_merge_state(p)["conflicted_paths"],
            serde_json::json!(["new.txt"]),
            "walk {env:?}"
        );
        // `--abort` puts the pre-merge state back.
        assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "abort");
        assert!(p.join("new.txt").is_file() && !p.join("old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(p.join("new.txt")).expect("restored"),
            ours,
            "walk {env:?}"
        );
    }
}

/// Both sides rename the same file to DIFFERENT paths. MG-05 left this
/// unarbitrated — a notice, then a merge that behaved as if neither rename had
/// been detected — and MG-06 turns it into Git's rename/rename conflict. The
/// fixture is kept as the regression for that transition; the shape's stages,
/// merged blob and markers are pinned by `merge_rename_conflict_1to2_*`.
#[test]
fn merge_divergent_renames_conflict_as_rename_rename() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
    commit_file(p, "old.txt", base, "base tracks old.txt");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    std::fs::rename(p.join("old.txt"), p.join("ours.txt")).expect("our rename");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    std::fs::rename(p.join("old.txt"), p.join("theirs.txt")).expect("their rename");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs renames", "--no-verify"], p),
        "theirs",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

    let out = merge_expecting_conflict(p, &["merge", "feature"], &[]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains(
            "CONFLICT (rename/rename): old.txt renamed to ours.txt in HEAD and to theirs.txt in feature."
        ),
        "the divergent renames are reported in Git's words: {stdout}"
    );
    // Both destinations are kept, and the source keeps neither a working-tree
    // file nor an index stage. What changed from MG-05 is that the destination
    // pair is now an explicit path-level conflict.
    assert!(p.join("ours.txt").is_file() && p.join("theirs.txt").is_file());
    assert!(!p.join("old.txt").exists());
    let old_stages = index_stage_lines(p, "old.txt");
    assert!(
        old_stages.len() == 1 && old_stages[0].contains(" 1\t"),
        "the source keeps stage 1: {old_stages:?}"
    );
}

/// The notices are human output only: `--json` keeps stdout machine-clean.
#[test]
fn merge_rename_notices_stay_out_of_json_output() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
    commit_file(p, "old.txt", base, "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    std::fs::rename(p.join("old.txt"), p.join("ours.txt")).expect("rename");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    std::fs::rename(p.join("old.txt"), p.join("theirs.txt")).expect("rename");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs renames", "--no-verify"], p),
        "theirs",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

    // MG-06: this shape is a rename/rename(1to2) conflict now, so the envelope
    // reports the failure — but stdout must still be EXACTLY that envelope,
    // with none of the human-readable CONFLICT prose leaking into it.
    let out = run_libra_command(&["--json", "merge", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "rename/rename(1to2) conflicts");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        !stdout.contains("CONFLICT (") && !stdout.contains("notice:"),
        "the human-readable rename lines stay out of machine output: {stdout}"
    );
    // A conflicted merge reports through the error envelope on stderr, so
    // stdout carries nothing at all here.
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "{stderr}");
    assert!(
        !stderr.contains("renamed to"),
        "the envelope carries the code, not the prose: {stderr}"
    );
}

/// `merge.renames=false` turns detection off: the rename becomes a delete
/// plus an add again, so the other side's edit conflicts as a modify/delete.
#[test]
fn merge_renames_config_false_disables_detection() {
    let their = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let repo = create_rename_repo(None, their);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "false"], p),
        "merge.renames=false",
    );
    let output = run_libra_command(&["merge", "feature"], p);
    assert_eq!(output.status.code(), Some(1), "modify/delete conflict");
    assert!(
        !index_stage_lines(p, "old.txt").is_empty(),
        "the conflict stays at the original path"
    );
}

/// A rename whose destination lands inside a subtree the pruned walk adopts
/// wholesale is still detected: the candidates come from the diffs the walk
/// already runs for `files_changed`, so both walks agree.
#[test]
fn merge_rename_into_an_adopted_subtree_is_detected_on_both_walks() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
        commit_file(p, "old.txt", base, "base tracks old.txt");
        commit_file(
            p,
            "shared/keep.txt",
            "keep\n",
            "a subtree ours never touches",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        // Ours only edits the file, so `shared/` stays identical to the base
        // and theirs' version of it is adopted verbatim by the pruned walk.
        commit_file(
            p,
            "old.txt",
            "alpha\nbeta edited\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n",
            "ours edits old.txt",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::create_dir_all(p.join("shared")).expect("dir");
        std::fs::rename(p.join("old.txt"), p.join("shared/moved.txt")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "theirs moves it into shared/",
                    "--no-verify",
                ],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("shared/moved.txt")).expect("moved file"),
            "alpha\nbeta edited\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n",
            "walk {env:?}: ours' edit followed the rename into the adopted subtree"
        );
        assert!(!p.join("old.txt").exists(), "walk {env:?}");
    }
}

/// G6 at the production entry: past `merge.renameLimit` the inexact stage is
/// skipped, the merge still completes, the notice says so in human output —
/// and `--json` stays machine-clean.
#[test]
fn merge_rename_limit_reports_a_notice_and_still_merges() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // One exact rename plus two inexact candidates per side, so that after the
    // exact stage each side is still over a limit of 1.
    commit_file(p, "exact.txt", "exactly the same\n", "base: exact source");
    for index in 0..2 {
        commit_file(
            p,
            &format!("similar-{index}.txt"),
            &format!("aaaa\nbbbb\ncccc\ndddd{index}\n"),
            "base: inexact source",
        );
    }
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    std::fs::rename(p.join("exact.txt"), p.join("exact-moved.txt")).expect("rename");
    for index in 0..2 {
        std::fs::rename(
            p.join(format!("similar-{index}.txt")),
            p.join(format!("similar-moved-{index}.txt")),
        )
        .expect("rename");
        std::fs::write(
            p.join(format!("similar-moved-{index}.txt")),
            format!("aaaa\nbbbb\ncccc\nchanged{index}\n"),
        )
        .expect("edit");
    }
    assert_cli_success(
        &run_libra_command(&["add", "-A", "."], p),
        "stage the renames",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "ours renames three files", "--no-verify"],
            p,
        ),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    // Theirs EDITS the exactly-renamed file (Codex R14 P2): if the exact pair
    // were dropped along with the inexact stage, this would be a modify/delete
    // conflict rather than a clean merge, so the assertions below actually
    // establish that the exact rename survived the limit.
    commit_file(
        p,
        "exact.txt",
        "exactly the same, edited\n",
        "theirs edits the exactly-renamed file",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renameLimit", "1"], p),
        "merge.renameLimit=1",
    );

    let out = run_libra_command(&["merge", "feature"], p);
    assert_cli_success(&out, "the merge completes despite the limit");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains("skipped inexact rename detection") && stdout.contains("merge.renameLimit"),
        "the degradation is reported: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("exact-moved.txt")).expect("the exactly-renamed file"),
        "exactly the same, edited\n",
        "the exact pair survived the limit and the edit followed it: {stdout}"
    );
    assert!(
        index_stage_lines(p, "exact.txt").is_empty(),
        "nothing is left at the old path"
    );

    // The same shape under `--json`: nothing but the envelope on stdout.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "exact.txt", "exactly the same\n", "base");
    for index in 0..2 {
        commit_file(
            p,
            &format!("similar-{index}.txt"),
            &format!("aaaa\nbbbb\ncccc\ndddd{index}\n"),
            "base",
        );
    }
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    std::fs::rename(p.join("exact.txt"), p.join("exact-moved.txt")).expect("rename");
    for index in 0..2 {
        std::fs::rename(
            p.join(format!("similar-{index}.txt")),
            p.join(format!("similar-moved-{index}.txt")),
        )
        .expect("rename");
    }
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "unrelated.txt", "theirs\n", "theirs");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renameLimit", "1"], p),
        "merge.renameLimit=1",
    );
    let out = run_libra_command(&["--json", "merge", "feature"], p);
    assert_cli_success(&out, "merge");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["ok"], true,
        "stdout is exactly the JSON envelope: {json}"
    );
}

/// A config value Git rejects is an error here too, before anything is merged.
#[test]
fn merge_rejects_an_invalid_rename_config() {
    let repo = create_rename_repo(
        None,
        "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n",
    );
    let p = repo.path();
    let head_before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "wat"], p),
        "merge.renames=wat",
    );
    let output = run_libra_command(&["merge", "feature"], p);
    assert!(
        !output.status.success(),
        "an unparseable value fails closed"
    );
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("merge.renames"), "{stderr}");
    assert_eq!(head_commit(p), head_before);

    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "true"], p),
        "merge.renames=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.renameLimit", "not-a-number"], p),
        "merge.renameLimit=not-a-number",
    );
    let output = run_libra_command(&["merge", "feature"], p);
    assert!(
        !output.status.success(),
        "a non-integer limit fails closed, as Git's `bad numeric config value` does"
    );
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("merge.renameLimit"), "{stderr}");
    assert_eq!(head_commit(p), head_before);

    // Git starts `merge.renameLimit` at -1 and maps every value <= 0 onto its
    // 7000 default (merge-ort.c:3452-3453, :5504), so a negative value is not
    // an error — measured: `git -c merge.renameLimit=0` still detects the
    // renames a 30-path merge needs.
    assert_cli_success(
        &run_libra_command(&["config", "merge.renameLimit", "--", "-3"], p),
        "merge.renameLimit=-3",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "a negative limit means Git's default, not a refusal",
    );
}

/// The two walks report the SAME `files_changed` for a rename, in both
/// directions (Codex MG-05 R1: the pruned walk used to add one unconditionally).
#[test]
fn merge_rename_files_changed_agrees_across_walks_in_both_directions() {
    let their_edit = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";
    for ours_renames in [true, false] {
        let mut summaries = Vec::new();
        for env in [
            &[][..],
            &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
        ] {
            let repo = if ours_renames {
                create_rename_repo(None, their_edit)
            } else {
                // Mirror image: theirs renames, ours edits in place.
                let repo = create_committed_repo_via_cli();
                let p = repo.path();
                let base = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
                commit_file(p, "old.txt", base, "base");
                assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
                commit_file(p, "old.txt", their_edit, "ours edits in place");
                assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
                std::fs::rename(p.join("old.txt"), p.join("new.txt")).expect("rename");
                assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
                assert_cli_success(
                    &run_libra_command(&["commit", "-m", "theirs renames", "--no-verify"], p),
                    "theirs",
                );
                assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
                repo
            };
            let p = repo.path();
            let out = run_libra_command_with_stdin_and_env(
                &["--json", "merge", "--dry-run", "feature"],
                p,
                "",
                env,
            );
            assert_cli_success(&out, "dry-run");
            let mut data = parse_json_stdout(&out)["data"].clone();
            // Each walk runs in its own fixture, so the commit ids differ by
            // construction; everything the merge DECIDED must not.
            if let Some(object) = data.as_object_mut() {
                object.remove("old_commit");
                object.remove("commit");
            }
            summaries.push(data);
        }
        assert_eq!(
            summaries[0], summaries[1],
            "ours_renames={ours_renames}: both walks preview the same summary"
        );
        assert_eq!(
            summaries[0]["files_changed"], 1,
            "ours_renames={ours_renames}: a rename is one changed path, as Git's diffstat renders it"
        );
    }
}

/// Codex MG-05 R2, verified against `git merge`: a rename plus a mode change
/// on one side and a content edit on the other merges cleanly and keeps
/// `100755` — Git resolves content and mode independently.
#[cfg(unix)]
#[test]
fn merge_rename_with_mode_change_merges_cleanly_and_keeps_the_mode() {
    use std::os::unix::fs::PermissionsExt;
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("new.txt")).expect("rename");
        std::fs::set_permissions(p.join("new.txt"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames and chmods", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(
            p,
            "old.txt",
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "theirs edits",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("new.txt")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the edit followed the rename"
        );
        let stages = index_stage_lines(p, "new.txt");
        assert!(
            stages.iter().any(|line| line.starts_with("100755")),
            "walk {env:?}: the executable bit survives: {stages:?}"
        );
    }
}

/// Codex MG-05 R2, verified against `git merge`: when the rename's
/// destination is a DIRECTORY on the other side, the rename is not used —
/// the file/directory collision takes over and the file moves to `new~HEAD`.
#[test]
fn merge_rename_into_a_directory_falls_back_to_the_df_collision() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("new")).expect("rename to `new`");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames old.txt to new", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/child.txt"), "child\n").expect("child");
        assert_cli_success(&run_libra_command(&["add", "new/child.txt"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs adds new/child.txt", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains(
                "CONFLICT (file/directory): directory in the way of new from HEAD; moving it to new~HEAD instead."
            ),
            "walk {env:?}: {stdout}"
        );
        assert!(p.join("new").is_dir(), "walk {env:?}");
        let stages = index_stage_lines(p, "new~HEAD");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(stages[0].contains(" 2\t"), "walk {env:?}: {stages:?}");
    }
}

/// Codex MG-05 R6 claimed that a rename whose destination nests *below* its own
/// former path must raise Git's file/directory conflict and leave the other
/// side's edit at `old~HEAD`. Measured against upstream Git — both
/// `git merge-tree --write-tree --messages` on plumbing-built commits and a real
/// `git merge` in a worktree — that shape merges cleanly, using the rename and
/// carrying the edit to `old/new`. The finding was recorded as not reproducible;
/// this test pins the measured parity on both walks.
#[test]
fn merge_rename_into_a_subdirectory_of_its_own_path_merges_cleanly() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "old"], p), "drop the file");
        std::fs::create_dir_all(p.join("old")).expect("dir");
        std::fs::write(p.join("old/new"), "a\nb\nc\nd\ne\nf\ng\nh\n").expect("write");
        assert_cli_success(&run_libra_command(&["add", "old/new"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames old to old/new", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(
            p,
            "old",
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "theirs edits old",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("old/new")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the edit followed the rename"
        );
        assert!(
            p.join("old").is_dir(),
            "walk {env:?}: the destination directory stands"
        );
        let stages = index_stage_lines(p, "old/new");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(stages[0].contains(" 0\t"), "walk {env:?}: {stages:?}");
        assert!(
            index_stage_lines(p, "old").is_empty(),
            "walk {env:?}: nothing is left at the old path"
        );
    }
}

/// Codex MG-05 R2: a rename whose destination the other side ALSO added (an
/// add/add conflict there) must not be used — the other side's content must
/// not vanish. Both walks.
#[test]
fn merge_rename_onto_a_path_the_other_side_added_keeps_both_sides() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("new.txt")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(p, "new.txt", "theirs own file\n", "theirs adds new.txt");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        // MG-06: Git prints NO rename line here — `merge-ort.c` has no
        // `CONFLICT (rename/add)` at all, and the collision branch only speaks
        // up when the rename's OWN merge was unclean (it is clean here: only
        // ours touched the file). Measured on git 2.50.1
        // (`/Volumes/Data/tmp/mg06-git/radd`): the sole message is
        // `CONFLICT (add/add): Merge conflict in new`.
        assert!(
            !stdout.contains("rename/") && !stdout.contains("notice:"),
            "walk {env:?}: no rename line is printed for a clean collision: {stdout}"
        );
        let markers = std::fs::read_to_string(p.join("new.txt")).expect("conflicted file");
        assert!(
            markers.contains("theirs own file"),
            "walk {env:?}: theirs' content is not discarded: {markers}"
        );
        let stages = index_stage_lines(p, "new.txt");
        assert!(
            stages.iter().any(|line| line.contains(" 2\t"))
                && stages.iter().any(|line| line.contains(" 3\t")),
            "walk {env:?}: an add/add conflict keeps both sides: {stages:?}"
        );
        // Git records NO merge base at the destination for a collision
        // (`merge-ort.c:3137-3179` never copies `base->stages[0]` there), so
        // the conflict is a genuine add/add. Measured: stages 2 and 3 only.
        assert!(
            !stages.iter().any(|line| line.contains(" 1\t")),
            "walk {env:?}: a collision records no base stage: {stages:?}"
        );
    }
}

/// Codex MG-05 R2: a rename INTO a subtree the pruned walk carries whole must
/// not leave that subtree's tree entry beside the new leaf — the written tree
/// has exactly one entry per name.
#[test]
fn merge_rename_into_a_carried_subtree_writes_one_tree_entry() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        commit_file(
            p,
            "shared/keep.txt",
            "keep\n",
            "a subtree ours never touches",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        commit_file(
            p,
            "old.txt",
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "ours edits the file",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("shared/moved.txt")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "theirs moves it into shared/",
                    "--no-verify",
                ],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        assert_cli_success(
            &run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env),
            "clean merge",
        );
        let listing = run_libra_command(&["ls-tree", "HEAD"], p);
        assert_cli_success(&listing, "ls-tree");
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        let shared_rows = listing
            .lines()
            .filter(|line| line.ends_with("\tshared"))
            .count();
        assert_eq!(
            shared_rows, 1,
            "walk {env:?}: one entry per name: {listing}"
        );
        let recursive = run_libra_command(&["ls-tree", "-r", "HEAD"], p);
        assert_cli_success(&recursive, "ls-tree -r");
        let recursive = String::from_utf8_lossy(&recursive.stdout).to_string();
        assert!(
            recursive.contains("\tshared/keep.txt") && recursive.contains("\tshared/moved.txt"),
            "walk {env:?}: {recursive}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("shared/moved.txt")).expect("moved file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: ours' edit followed the rename"
        );
    }
}

/// Codex MG-05 R3, verified against `git merge` on a crafted tree: an EMPTY
/// directory at the rename's destination is not in the way — Git uses the
/// rename and lands the other side's edit at the new path. Both walks.
#[test]
fn merge_rename_destination_with_an_empty_directory_still_uses_the_rename() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        let base = head_commit(p);
        // Theirs edits `old.txt` AND adds an empty tree at `new` — a shape only
        // the plumbing can build.
        let edited = {
            let out = run_libra_command_with_stdin(
                &["hash-object", "-w", "--stdin"],
                p,
                "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            );
            assert_cli_success(&out, "hash-object");
            stdout_trimmed(&out)
        };
        let theirs = {
            assert_cli_success(
                &run_libra_command(
                    &[
                        "update-index",
                        "--cacheinfo",
                        &format!("100644,{edited},old.txt"),
                    ],
                    p,
                ),
                "stage theirs' edit",
            );
            let tree = run_libra_command(&["write-tree"], p);
            assert_cli_success(&tree, "write-tree");
            let tree = stdout_trimmed(&tree);
            // Splice an empty `new` tree into that root.
            let empty = {
                std::fs::write(p.join(".empty"), b"").expect("empty");
                let out = run_libra_command(
                    &["hash-object", "-t", "tree", "-w", "--literally", ".empty"],
                    p,
                );
                assert_cli_success(&out, "empty tree");
                std::fs::remove_file(p.join(".empty")).expect("cleanup");
                stdout_trimmed(&out)
            };
            let listing = run_libra_command(&["ls-tree", &tree], p);
            assert_cli_success(&listing, "ls-tree");
            let mut bytes: Vec<(String, Vec<u8>)> = Vec::new();
            for line in String::from_utf8_lossy(&listing.stdout).lines() {
                let (meta, name) = line.split_once('\t').expect("ls-tree line");
                let mut parts = meta.split_whitespace();
                let mode = parts.next().expect("mode");
                let _kind = parts.next();
                let id = parts.next().expect("id");
                let mut entry = format!("{} {name}\0", mode.trim_start_matches('0')).into_bytes();
                entry.extend(
                    (0..id.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&id[i..i + 2], 16).expect("hex")),
                );
                bytes.push((name.to_string(), entry));
            }
            let mut new_entry = b"40000 new\0".to_vec();
            new_entry.extend(
                (0..empty.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&empty[i..i + 2], 16).expect("hex")),
            );
            bytes.push(("new/".to_string(), new_entry));
            bytes.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            let root: Vec<u8> = bytes.into_iter().flat_map(|(_, entry)| entry).collect();
            std::fs::write(p.join(".root"), &root).expect("root bytes");
            let out = run_libra_command(
                &["hash-object", "-t", "tree", "-w", "--literally", ".root"],
                p,
            );
            assert_cli_success(&out, "root tree");
            std::fs::remove_file(p.join(".root")).expect("cleanup");
            let root = stdout_trimmed(&out);
            let out = run_libra_command(
                &[
                    "commit-tree",
                    &root,
                    "-p",
                    &base,
                    "-m",
                    "theirs edits and adds an empty new/",
                ],
                p,
            );
            assert_cli_success(&out, "commit-tree");
            stdout_trimmed(&out)
        };
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        // Put the index back and make ours' rename.
        assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
        std::fs::rename(p.join("old.txt"), p.join("new")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames old.txt to new", "--no-verify"],
                p,
            ),
            "ours",
        );

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge — an empty directory is not in the way");
        assert_eq!(
            std::fs::read_to_string(p.join("new")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the rename was used and the edit followed it"
        );
        assert!(index_stage_lines(p, "old.txt").is_empty(), "walk {env:?}");
    }
}

/// Codex MG-05 R4, verified with `git merge-tree`: a rename whose destination
/// REPLACES an empty-tree marker inside a subtree is still detected — Git
/// merges cleanly and the other side's edit follows the file to its new path.
/// Both walks.
#[test]
fn merge_rename_onto_an_empty_marker_inside_a_subtree_is_detected() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        // The base also holds `shared/sub` as an EMPTY tree — plumbing only.
        let base_parent = head_commit(p);
        let raw = |hex: &str| -> Vec<u8> {
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let hash_tree = |bytes: &[u8], name: &str| -> String {
            std::fs::write(p.join(name), bytes).expect("tree bytes");
            let out =
                run_libra_command(&["hash-object", "-t", "tree", "-w", "--literally", name], p);
            assert_cli_success(&out, "hash-object tree");
            std::fs::remove_file(p.join(name)).expect("cleanup");
            stdout_trimmed(&out)
        };
        let empty = hash_tree(b"", ".empty");
        let mut shared_empty = b"40000 sub\0".to_vec();
        shared_empty.extend(raw(&empty));
        let shared_empty = hash_tree(&shared_empty, ".shared-empty");
        let listing = run_libra_command(&["ls-tree", &base_parent], p);
        assert_cli_success(&listing, "ls-tree");
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        let mut old_blob = String::new();
        for line in String::from_utf8_lossy(&listing.stdout).lines() {
            let (meta, name) = line.split_once('\t').expect("ls-tree line");
            let mut parts = meta.split_whitespace();
            let mode = parts.next().expect("mode");
            let _kind = parts.next();
            let id = parts.next().expect("id");
            if name == "old.txt" {
                old_blob = id.to_string();
            }
            let mut entry = format!("{} {name}\0", mode.trim_start_matches('0')).into_bytes();
            entry.extend(raw(id));
            entries.push((name.to_string(), entry));
        }
        let with_shared = |entries: &[(String, Vec<u8>)], shared: &str, drop_old: bool| -> String {
            let mut all: Vec<(String, Vec<u8>)> = entries
                .iter()
                .filter(|(name, _)| !(drop_old && name == "old.txt"))
                .cloned()
                .collect();
            let mut shared_entry = b"40000 shared\0".to_vec();
            shared_entry.extend(raw(shared));
            all.push(("shared/".to_string(), shared_entry));
            all.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            let bytes: Vec<u8> = all.into_iter().flat_map(|(_, entry)| entry).collect();
            hash_tree(&bytes, ".root")
        };
        let base_tree = with_shared(&entries, &shared_empty, false);
        let base = {
            let out = run_libra_command(
                &[
                    "commit-tree",
                    &base_tree,
                    "-m",
                    "base with empty shared/sub",
                ],
                p,
            );
            assert_cli_success(&out, "commit-tree");
            stdout_trimmed(&out)
        };
        // Theirs: `old.txt` becomes the FILE `shared/sub`.
        let mut shared_file = b"100644 sub\0".to_vec();
        shared_file.extend(raw(&old_blob));
        let shared_file = hash_tree(&shared_file, ".shared-file");
        let theirs_tree = with_shared(&entries, &shared_file, true);
        let theirs = {
            let out = run_libra_command(
                &[
                    "commit-tree",
                    &theirs_tree,
                    "-p",
                    &base,
                    "-m",
                    "theirs moves old.txt to shared/sub",
                ],
                p,
            );
            assert_cli_success(&out, "commit-tree");
            stdout_trimmed(&out)
        };
        for (branch, commit) in [("main", &base), ("feature", &theirs)] {
            assert_cli_success(
                &run_libra_command(&["update-ref", &format!("refs/heads/{branch}"), commit], p),
                "update-ref",
            );
        }
        assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
        // Ours edits the file in place.
        commit_file(
            p,
            "old.txt",
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "ours edits old.txt",
        );

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("shared/sub")).expect("moved file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the edit followed the rename onto the empty marker"
        );
        assert!(!p.join("old.txt").exists(), "walk {env:?}");
    }
}

/// Codex MG-05 R5: a rename whose destination has an UNMERGED path beneath it
/// must be declined — the conflicted file has to survive. Base has `new/child`
/// and `old.txt`; ours deletes the child and renames `old.txt` to `new`;
/// theirs edits the child. Both walks.
#[test]
fn merge_rename_onto_a_path_with_a_conflict_beneath_is_declined() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        commit_file(p, "new/child.txt", "child base\n", "base directory");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        // Ours: delete the child, then rename the file onto `new`.
        assert_cli_success(
            &run_libra_command(&["rm", "new/child.txt"], p),
            "drop the child",
        );
        std::fs::rename(p.join("old.txt"), p.join("new")).expect("rename onto new");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours renames onto new", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(
            p,
            "new/child.txt",
            "child edited\n",
            "theirs edits the child",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains("CONFLICT (file/directory)"),
            "walk {env:?}: the D/F pass takes over: {stdout}"
        );
        // The conflicted child must still be there — the rename must not have
        // been applied over it.
        assert!(
            p.join("new/child.txt").exists() || !index_stage_lines(p, "new/child.txt").is_empty(),
            "walk {env:?}: the unmerged child survives"
        );
        assert!(
            p.join("new~HEAD").exists(),
            "walk {env:?}: ours' file moved out of the directory's way"
        );
    }
}

/// Codex MG-05 R5: an unparseable rename config is rejected BEFORE a
/// criss-cross merge folds its virtual ancestor, so the refused command
/// leaves no objects behind.
#[test]
fn merge_rejects_rename_config_before_folding_a_virtual_ancestor() {
    let repo = create_crisscross_repo();
    let p = repo.path();
    let head_before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "wat"], p),
        "merge.renames=wat",
    );
    let operations_before = operation_count(p);
    let output = run_libra_command(&["merge", "y"], p);
    assert!(!output.status.success(), "the merge is refused");
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("merge.renames"), "{stderr}");
    assert_eq!(head_commit(p), head_before);
    assert_eq!(
        operation_count(p),
        operations_before + 1,
        "the refused mutation is recorded exactly once"
    );
    assert_eq!(latest_operation_status(p), "failed");
}

/// Codex R7 P1: the strict rename config must be refused before `--autostash`
/// writes a stash commit, a durable sidecar and resets the worktree — the
/// mutation Codex R5's virtual-ancestor fix did not cover. The refusal leaves
/// the merge-domain (HEAD, index, worktree, merge state, and autostash)
/// untouched while the failed Operation remains auditable.
#[test]
fn merge_rejects_rename_config_before_autostash_touches_the_repository() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f.txt", "a\nb\nc\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    commit_file(p, "f.txt", "a\nb\nc\nours\n", "ours");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "f.txt", "theirs\na\nb\nc\n", "theirs");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "not-a-bool"], p),
        "merge.renames=not-a-bool",
    );
    std::fs::write(p.join("f.txt"), "a\nb\nc\nours\ndirty\n").expect("dirty the tree");

    let head_before = head_commit(p);
    let output = run_libra_command(&["merge", "--autostash", "feature"], p);
    assert!(!output.status.success(), "the merge is refused");
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("merge.renames"), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !stdout.contains("Created autostash") && !stderr.contains("Created autostash"),
        "no autostash was created: {stdout} / {stderr}"
    );
    assert_eq!(head_commit(p), head_before);
    assert_eq!(latest_operation_status(p), "failed");
    assert!(
        !p.join(".libra/merge-autostash.json").exists(),
        "no held-autostash sidecar was left behind"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).expect("worktree"),
        "a\nb\nc\nours\ndirty\n",
        "the dirty worktree was not reset"
    );
}

/// Codex R8 P1: the refusal must also precede the STALE-sidecar recovery,
/// which promotes a leftover autostash into the shared stash list and deletes
/// its sidecar — a mutation that ran before the config was validated.
#[test]
fn merge_rejects_rename_config_before_recovering_a_stale_autostash() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f.txt", "a\nb\nc\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    commit_file(p, "f.txt", "a\nOURS\nc\n", "ours");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "f.txt", "a\nTHEIRS\nc\n", "theirs");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

    // A leftover held-autostash sidecar with no merge in progress: exactly what
    // the recovery promotes. Any commit object serves as the held commit; the
    // point is that nothing may touch it while the config is unusable.
    let held = head_commit(p);
    let sidecar = p.join(".libra/merge-autostash.json");
    std::fs::write(
        &sidecar,
        format!("{{\n  \"owner_scope\": \"\",\n  \"stash_commit\": \"{held}\"\n}}\n"),
    )
    .expect("write the stale sidecar");
    let before = std::fs::read_to_string(&sidecar).expect("sidecar");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "not-a-bool"], p),
        "merge.renames=not-a-bool",
    );

    let output = run_libra_command(&["merge", "feature"], p);
    assert!(!output.status.success(), "the merge is refused");
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("merge.renames"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&sidecar).expect("sidecar"),
        before,
        "the stale sidecar was neither promoted nor deleted"
    );
    let stash = run_libra_command(&["stash", "list"], p);
    assert!(
        String::from_utf8_lossy(&stash.stdout).trim().is_empty(),
        "nothing was promoted into the stash list: {:?}",
        String::from_utf8_lossy(&stash.stdout)
    );
}

/// Codex R8 P1: `--squash` and `--no-commit` over a FAST-FORWARDABLE history
/// only reach the three-way engine because they skip the fast-forward branch;
/// Git takes its own fast-forward path there and never parses the rename
/// config. Measured on git 2.50.1 with `merge.renames=not-a-bool`:
/// `git merge --squash` and `git merge --no-commit` print "Updating ..
/// Fast-forward" and succeed, while `git merge --no-ff` on the same history
/// fails with `fatal: bad boolean config value`.
#[test]
fn merge_squash_over_a_fast_forwardable_history_ignores_the_rename_config() {
    for flag in ["--squash", "--no-commit"] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "f.txt", "a\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(p, "f.txt", "a\nb\n", "ahead");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        assert_cli_success(
            &run_libra_command(&["config", "merge.renames", "not-a-bool"], p),
            "merge.renames=not-a-bool",
        );
        assert_cli_success(
            &run_libra_command(&["merge", flag, "feature"], p),
            &format!("{flag} over a fast-forwardable history is not refused"),
        );
    }

    // `--no-ff` on the same history IS a real merge, and Git fails there.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f.txt", "a\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "f.txt", "a\nb\n", "ahead");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "not-a-bool"], p),
        "merge.renames=not-a-bool",
    );
    let output = run_libra_command(&["merge", "--no-ff", "-m", "m", "feature"], p);
    assert!(
        !output.status.success(),
        "--no-ff is a real merge and is refused, as Git refuses it"
    );
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("merge.renames"), "{stderr}");
}

/// The same strict config must NOT be read where Git never parses it: measured
/// on git 2.50.1 with `merge.renames = not-a-bool`, a fast-forward merge
/// succeeds (as does an already-up-to-date one, and `-s ours`), because only a
/// real three-way merge reaches the rename machinery.
#[test]
fn merge_ignores_an_invalid_rename_config_on_a_fast_forward() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f.txt", "a\nb\nc\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "t.txt", "t\n", "theirs");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "not-a-bool"], p),
        "merge.renames=not-a-bool",
    );

    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "the fast-forward is not refused",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "already up to date is not refused",
    );
}

/// Codex R15: an empty tree beneath the destination is in the way only where
/// MG-04's base-presence rule puts it there. When the merge base HAD something
/// at that path, Git traverses the directory, finds no file, and merges
/// cleanly. Measured on git 2.50.1 with base holding `old` and `new/gone`, ours
/// deleting `new/gone` and renaming `old` to `new`, and theirs editing `old`
/// and replacing `new/gone` with an empty `new/sub`: `git merge-tree
/// --write-tree --messages` exits 0 with no messages. Contrast
/// `merge_rename_onto_a_nested_empty_directory_is_declined`, where the base had
/// nothing at `new` and Git raises the collision.
#[test]
fn merge_rename_onto_an_emptied_directory_the_base_had_is_used() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/gone"), "gone\n").expect("gone");
        assert_cli_success(&run_libra_command(&["add", "new/gone"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base adds new/gone", "--no-verify"], p),
            "base",
        );
        let base = head_commit(p);
        let hex_bytes = |id: &str| -> Vec<u8> {
            (0..id.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&id[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let write_tree_bytes = |bytes: &[u8], label: &str| -> String {
            std::fs::write(p.join(".tree"), bytes).expect("tree bytes");
            let out = run_libra_command(
                &["hash-object", "-t", "tree", "-w", "--literally", ".tree"],
                p,
            );
            assert_cli_success(&out, label);
            std::fs::remove_file(p.join(".tree")).expect("cleanup");
            stdout_trimmed(&out)
        };
        let edited = {
            let out = run_libra_command_with_stdin(
                &["hash-object", "-w", "--stdin"],
                p,
                "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            );
            assert_cli_success(&out, "hash-object");
            stdout_trimmed(&out)
        };
        // Theirs: `old` edited, and `new` now holds ONLY an empty `sub` tree.
        let empty = write_tree_bytes(&[], "empty tree");
        let mut sub = b"40000 sub\0".to_vec();
        sub.extend(hex_bytes(&empty));
        let nested = write_tree_bytes(&sub, "new/ tree");
        let other_id = {
            let out = run_libra_command(&["rev-parse", &format!("{base}:other.txt")], p);
            assert_cli_success(&out, "other.txt id");
            stdout_trimmed(&out)
        };
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        let push = |name: &str, mode: &str, id: &str, entries: &mut Vec<(String, Vec<u8>)>| {
            let mut entry = format!("{mode} {name}\0").into_bytes();
            entry.extend(hex_bytes(id));
            let key = if mode == "40000" {
                format!("{name}/")
            } else {
                name.to_string()
            };
            entries.push((key, entry));
        };
        push("new", "40000", &nested, &mut entries);
        push("old", "100644", &edited, &mut entries);
        push("other.txt", "100644", &other_id, &mut entries);
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let root: Vec<u8> = entries.into_iter().flat_map(|(_, entry)| entry).collect();
        let root = write_tree_bytes(&root, "root tree");
        let theirs = {
            let out = run_libra_command(
                &[
                    "commit-tree",
                    &root,
                    "-p",
                    &base,
                    "-m",
                    "theirs edits old and empties new/",
                ],
                p,
            );
            assert_cli_success(&out, "commit-tree");
            stdout_trimmed(&out)
        };
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
        assert_cli_success(&run_libra_command(&["rm", "new/gone"], p), "drop new/gone");
        std::fs::rename(p.join("old"), p.join("new")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours deletes new/gone and renames old to new",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge — the base had that directory");
        assert_eq!(
            std::fs::read_to_string(p.join("new")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the rename was used and the edit followed it"
        );
        assert!(index_stage_lines(p, "old").is_empty(), "walk {env:?}");
    }
}

/// Codex R16/R17: after the rename fix-up resolves a destination, a collision
/// candidate the WALK recorded for that same path is stale — settling it puts
/// the pre-rename blob back and drops the resolved content from every stage.
/// Base holds files `old` and `d`; ours replaces both with `d/new` (the rename);
/// theirs edits `old` and replaces `d` with an empty `d/new/sub`. Git merges
/// cleanly with the edit at `d/new`.
#[test]
fn merge_rename_destination_is_not_re_settled_as_a_collision() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base old");
        commit_file(p, "d", "a file at d\n", "base d");
        let base = head_commit(p);
        let hex_bytes = |id: &str| -> Vec<u8> {
            (0..id.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&id[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let write_tree_bytes = |bytes: &[u8], label: &str| -> String {
            std::fs::write(p.join(".tree"), bytes).expect("tree bytes");
            let out = run_libra_command(
                &["hash-object", "-t", "tree", "-w", "--literally", ".tree"],
                p,
            );
            assert_cli_success(&out, label);
            std::fs::remove_file(p.join(".tree")).expect("cleanup");
            stdout_trimmed(&out)
        };
        let edited = {
            let out = run_libra_command_with_stdin(
                &["hash-object", "-w", "--stdin"],
                p,
                "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            );
            assert_cli_success(&out, "hash-object");
            stdout_trimmed(&out)
        };
        // theirs: `d` becomes a directory holding only an empty `new/sub`.
        let empty = write_tree_bytes(&[], "empty tree");
        let mut sub = b"40000 sub\0".to_vec();
        sub.extend(hex_bytes(&empty));
        let new_tree = write_tree_bytes(&sub, "d/new tree");
        let mut new_entry = b"40000 new\0".to_vec();
        new_entry.extend(hex_bytes(&new_tree));
        let d_tree = write_tree_bytes(&new_entry, "d tree");
        let other_id = {
            let out = run_libra_command(&["rev-parse", &format!("{base}:other.txt")], p);
            assert_cli_success(&out, "other.txt id");
            stdout_trimmed(&out)
        };
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        for (name, mode, id) in [
            ("d", "40000", d_tree.as_str()),
            ("old", "100644", edited.as_str()),
            ("other.txt", "100644", other_id.as_str()),
        ] {
            let mut entry = format!("{mode} {name}\0").into_bytes();
            entry.extend(hex_bytes(id));
            let key = if mode == "40000" {
                format!("{name}/")
            } else {
                name.to_string()
            };
            entries.push((key, entry));
        }
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let root: Vec<u8> = entries.into_iter().flat_map(|(_, entry)| entry).collect();
        let root = write_tree_bytes(&root, "root tree");
        let theirs = {
            let out = run_libra_command(&["commit-tree", &root, "-p", &base, "-m", "theirs"], p);
            assert_cli_success(&out, "commit-tree");
            stdout_trimmed(&out)
        };
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
        assert_cli_success(&run_libra_command(&["rm", "d"], p), "drop the file d");
        std::fs::create_dir_all(p.join("d")).expect("dir");
        std::fs::rename(p.join("old"), p.join("d/new")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames old to d/new", "--no-verify"],
                p,
            ),
            "ours",
        );

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        // Git merges this cleanly with the edit at `d/new`, and both walks must
        // agree with it — a weaker "the blob is on SOME stage" assertion let the
        // two engines disagree here for a whole round (Codex R18).
        assert_cli_success(
            &out,
            &format!("walk {env:?}: clean merge, as git merges it: {stdout} / {stderr}"),
        );
        assert_eq!(
            std::fs::read_to_string(p.join("d/new")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the rename was used and the edit followed it"
        );
        let stages = index_stage_lines(p, "d/new");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(
            stages[0].contains(" 0\t") && stages[0].contains(&edited),
            "walk {env:?}: the edit is at stage 0: {stages:?}"
        );
        assert!(
            index_stage_lines(p, "old").is_empty(),
            "walk {env:?}: nothing is left at the old path"
        );
    }
}

/// Codex R20: `files_changed` for an INCOMING rename, counted the way Git's
/// diffstat counts it, and identical across preview, `--no-commit` and
/// `--continue` on both walks. Two shapes, both measured on git 2.50.1:
///
///  * theirs renames `old` to `new` AND edits a line while ours touches an
///    unrelated file — `1 file changed`, rendered `old => new`, because the pair
///    still reads as a rename;
///  * ours first deletes most of `old` so HEAD-to-result similarity drops below
///    the threshold — `2 files changed`, a delete and a create, because the pair
///    no longer reads as a rename at all.
///
/// The earlier carriers put the rename on OURS (already in HEAD) or made theirs
/// perform a pure move, so neither exercised this accounting.
#[test]
fn merge_incoming_rename_files_changed_matches_git_across_modes() {
    for (label, ours_truncates, expected) in [("edited", false, 1), ("low-similarity", true, 2)] {
        for env in [
            &[][..],
            &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
        ] {
            let full: String = (0..12).map(|n| format!("line {n}\n")).collect();
            let build = |p: &std::path::Path| {
                std::fs::write(p.join("old"), &full).expect("old");
                std::fs::write(p.join("unrelated.txt"), "u\n").expect("unrelated");
                assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
                assert_cli_success(
                    &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
                    "base",
                );
                assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
                if ours_truncates {
                    // Drop most of the file so the surviving pair is no longer
                    // similar enough to read as a rename.
                    let tail: String = (8..12).map(|n| format!("line {n}\n")).collect();
                    std::fs::write(p.join("old"), tail).expect("ours truncates");
                } else {
                    std::fs::write(p.join("unrelated.txt"), "ours change\n").expect("ours");
                }
                assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
                assert_cli_success(
                    &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
                    "ours",
                );
                assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
                std::fs::rename(p.join("old"), p.join("new")).expect("theirs renames");
                let edited: String = (0..12)
                    .map(|n| {
                        if (9..12).contains(&n) {
                            format!("EDITED {n}\n")
                        } else {
                            format!("line {n}\n")
                        }
                    })
                    .collect();
                std::fs::write(p.join("new"), edited).expect("theirs edits");
                assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
                assert_cli_success(
                    &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], p),
                    "theirs",
                );
                assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
            };

            // Preview.
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            build(p);
            let preview = run_libra_command_with_stdin_and_env(
                &["--json", "merge", "--dry-run", "feature"],
                p,
                "",
                env,
            );
            assert_cli_success(&preview, "dry-run");
            let json = parse_json_stdout(&preview);
            assert_eq!(
                json["data"]["files_changed"], expected,
                "{label} walk {env:?}: preview counts it as git does: {json}"
            );

            // `--no-commit`, then `--continue`: the same number, twice.
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            build(p);
            let staged = run_libra_command_with_stdin_and_env(
                &["--json", "merge", "--no-commit", "feature"],
                p,
                "",
                env,
            );
            assert_cli_success(&staged, "no-commit");
            let json = parse_json_stdout(&staged);
            assert_eq!(
                json["data"]["files_changed"], expected,
                "{label} walk {env:?}: --no-commit agrees: {json}"
            );
            let finished = run_libra_command_with_stdin_and_env(
                &["--json", "merge", "--continue"],
                p,
                "",
                env,
            );
            assert_cli_success(&finished, "continue");
            let json = parse_json_stdout(&finished);
            assert_eq!(
                json["data"]["files_changed"], expected,
                "{label} walk {env:?}: --continue agrees: {json}"
            );
        }
    }
}

/// Codex R21: the empty-blob exclusion belongs to DETECTION, not to reporting.
/// Git turns rename detection off for empty blobs while merging
/// (`rename_empty = 0`), but its diffstat is an ordinary diff and pairs them as
/// usual — so with ours emptying `old` and theirs purely renaming it to `new`,
/// `git merge` still reports `1 file changed`. Reusing the merge's snapshot at
/// finalize time made `--continue` report 2 where the preview reported 1.
#[test]
fn merge_files_changed_pairs_an_emptied_rename_when_reporting() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let build = |p: &std::path::Path| {
            commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
            commit_file(p, "unrelated.txt", "u\n", "base unrelated");
            assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
            std::fs::write(p.join("old"), "").expect("ours empties old");
            assert_cli_success(&run_libra_command(&["add", "old"], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "ours empties old", "--no-verify"], p),
                "ours",
            );
            assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
            std::fs::rename(p.join("old"), p.join("new")).expect("theirs renames");
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "theirs renames", "--no-verify"], p),
                "theirs",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        };

        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        build(p);
        let preview = run_libra_command_with_stdin_and_env(
            &["--json", "merge", "--dry-run", "feature"],
            p,
            "",
            env,
        );
        assert_cli_success(&preview, "dry-run");
        assert_eq!(
            parse_json_stdout(&preview)["data"]["files_changed"],
            1,
            "walk {env:?}: the preview counts the rename once, as git does"
        );

        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        build(p);
        assert_cli_success(
            &run_libra_command_with_stdin_and_env(&["merge", "--no-commit", "feature"], p, "", env),
            "no-commit",
        );
        let finished =
            run_libra_command_with_stdin_and_env(&["--json", "merge", "--continue"], p, "", env);
        assert_cli_success(&finished, "continue");
        assert_eq!(
            parse_json_stdout(&finished)["data"]["files_changed"],
            1,
            "walk {env:?}: --continue agrees with the preview"
        );
    }
}

/// Codex R20: finalizing a merge must never fail because of the rename
/// configuration. `merge -s ours` bypasses detection entirely, and Git's
/// `--continue` (a plain commit) never parses `merge.renames` at all — yet the
/// count added for R18 parsed it, so staging a move before `--continue` failed
/// the command with LBR-REPO-003. The count is a report: an unusable value now
/// falls back to the plain number.
#[test]
fn merge_continue_survives_an_unusable_rename_config() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "old", "a\nb\nc\n", "base");
    commit_file(p, "f.txt", "x\n", "base f");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    commit_file(p, "o.txt", "o\n", "ours");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "t.txt", "t\n", "theirs");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(
        &run_libra_command(&["config", "merge.renames", "not-a-bool"], p),
        "merge.renames=not-a-bool",
    );

    assert_cli_success(
        &run_libra_command(&["merge", "-s", "ours", "--no-commit", "feature"], p),
        "-s ours ignores the rename config, as git does",
    );
    // The user stages a move before finishing — the staged result no longer
    // equals HEAD, which is what defeated the first version of the guard.
    std::fs::rename(p.join("old"), p.join("moved")).expect("move a tracked file");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage the move");
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], p),
        "the merge finalizes; the count never fails the command",
    );
}

/// Codex R19: an empty-directory marker at a PREFIX of the destination does not
/// make the base "hold something" there. Base holds `old` and an EMPTY tree `d`;
/// ours renames `old` to `d/new`; theirs edits `old` and adds an empty
/// `d/new/sub`. Git 2.50.1 conflicts, and so must both walks — accepting
/// markers through the prefix test let the flattening walk commit a rename git
/// refuses. The companion case, where `d` is a FILE, is
/// `merge_rename_destination_is_not_re_settled_as_a_collision`.
#[test]
fn merge_rename_under_an_empty_base_directory_is_declined() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base old");
        let seed = head_commit(p);
        let hex_bytes = |id: &str| -> Vec<u8> {
            (0..id.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&id[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let write_tree_bytes = |bytes: &[u8], label: &str| -> String {
            std::fs::write(p.join(".tree"), bytes).expect("tree bytes");
            let out = run_libra_command(
                &["hash-object", "-t", "tree", "-w", "--literally", ".tree"],
                p,
            );
            assert_cli_success(&out, label);
            std::fs::remove_file(p.join(".tree")).expect("cleanup");
            stdout_trimmed(&out)
        };
        let id_of = |rev: &str| -> String {
            let out = run_libra_command(&["rev-parse", rev], p);
            assert_cli_success(&out, "rev-parse");
            stdout_trimmed(&out)
        };
        let empty = write_tree_bytes(&[], "empty tree");
        let old_id = id_of(&format!("{seed}:old"));
        let other_id = id_of(&format!("{seed}:other.txt"));
        let root_bytes = |entries: Vec<(&str, &str, String)>| -> Vec<u8> {
            let mut rows: Vec<(String, Vec<u8>)> = entries
                .into_iter()
                .map(|(name, mode, id)| {
                    let mut entry = format!("{mode} {name}\0").into_bytes();
                    entry.extend(hex_bytes(&id));
                    let key = if mode == "40000" {
                        format!("{name}/")
                    } else {
                        name.to_string()
                    };
                    (key, entry)
                })
                .collect();
            rows.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            rows.into_iter().flat_map(|(_, entry)| entry).collect()
        };
        // BASE: `old`, an EMPTY tree at `d`, and `other.txt`.
        let base_root = write_tree_bytes(
            &root_bytes(vec![
                ("d", "40000", empty.clone()),
                ("old", "100644", old_id.clone()),
                ("other.txt", "100644", other_id.clone()),
            ]),
            "base root",
        );
        let base = {
            let out = run_libra_command(&["commit-tree", &base_root, "-p", &seed, "-m", "base"], p);
            assert_cli_success(&out, "commit-tree base");
            stdout_trimmed(&out)
        };
        // THEIRS: `old` edited, and `d` holding only an empty `new/sub`.
        let edited = {
            let out = run_libra_command_with_stdin(
                &["hash-object", "-w", "--stdin"],
                p,
                "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            );
            assert_cli_success(&out, "hash-object");
            stdout_trimmed(&out)
        };
        let mut sub = b"40000 sub\0".to_vec();
        sub.extend(hex_bytes(&empty));
        let new_tree = write_tree_bytes(&sub, "d/new tree");
        let mut new_entry = b"40000 new\0".to_vec();
        new_entry.extend(hex_bytes(&new_tree));
        let d_tree = write_tree_bytes(&new_entry, "d tree");
        let theirs_root = write_tree_bytes(
            &root_bytes(vec![
                ("d", "40000", d_tree),
                ("old", "100644", edited),
                ("other.txt", "100644", other_id.clone()),
            ]),
            "theirs root",
        );
        let theirs = {
            let out = run_libra_command(
                &["commit-tree", &theirs_root, "-p", &base, "-m", "theirs"],
                p,
            );
            assert_cli_success(&out, "commit-tree theirs");
            stdout_trimmed(&out)
        };
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        // OURS: `old` renamed to `d/new`.
        let ours_d = write_tree_bytes(
            &{
                let mut bytes = b"100644 new\0".to_vec();
                bytes.extend(hex_bytes(&old_id));
                bytes
            },
            "ours d tree",
        );
        let ours_root = write_tree_bytes(
            &root_bytes(vec![
                ("d", "40000", ours_d),
                ("other.txt", "100644", other_id),
            ]),
            "ours root",
        );
        let ours = {
            let out = run_libra_command(&["commit-tree", &ours_root, "-p", &base, "-m", "ours"], p);
            assert_cli_success(&out, "commit-tree ours");
            stdout_trimmed(&out)
        };
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/main", &ours], p),
            "refs/heads/main",
        );
        assert_cli_success(&run_libra_command(&["reset", "--hard", &ours], p), "reset");

        // `merge_expecting_conflict` already pins exit 128 + LBR-CONFLICT-002.
        // What matters here is that the rename was NOT used: the edited content
        // must not have followed it to the destination.
        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stages = index_stage_lines(p, "d/new");
        assert!(
            !stages.iter().any(|line| line.contains(" 0\t")),
            "walk {env:?}: the rename was refused, as git refuses it: \
             {stages:?} / {stdout}"
        );
    }
}

/// Codex R16: SEVERAL departing siblings must empty their directory together.
/// With `new/child` and `new/second` both renamed away, neither one alone makes
/// `new` empty, so a "does any other entry remain" test answers yes for both
/// and neither release fires. Counting occupants fixes it. Git merges this
/// cleanly with all three edits; both walks must too.
#[test]
fn merge_three_renames_emptying_one_directory_all_apply() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        let old_body: String = (1..=8).map(|n| format!("a{n}\n")).collect();
        let child_body: String = (1..=8).map(|n| format!("p{n}\n")).collect();
        let second_body: String = (1..=8).map(|n| format!("q{n}\n")).collect();
        std::fs::write(p.join("old"), &old_body).expect("old");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/child"), &child_body).expect("child");
        std::fs::write(p.join("new/second"), &second_body).expect("second");
        assert_cli_success(
            &run_libra_command(&["add", "old", "new/child", "new/second"], p),
            "stage",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "old", "new/child", "new/second"], p),
            "drop",
        );
        let _ = std::fs::remove_dir(p.join("new"));
        std::fs::write(p.join("new"), &old_body).expect("new");
        std::fs::write(p.join("z"), &child_body).expect("z");
        std::fs::write(p.join("w"), &second_body).expect("w");
        assert_cli_success(&run_libra_command(&["add", "new", "z", "w"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames all three", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::write(p.join("old"), old_body.replace("a2\n", "a2 EDIT\n")).expect("edit old");
        std::fs::write(p.join("new/child"), child_body.replace("p2\n", "p2 EDIT\n"))
            .expect("edit child");
        std::fs::write(
            p.join("new/second"),
            second_body.replace("q2\n", "q2 EDIT\n"),
        )
        .expect("edit second");
        assert_cli_success(
            &run_libra_command(&["add", "old", "new/child", "new/second"], p),
            "stage",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs edits all three", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge — the three renames empty the directory");
        for (file, body, marker) in [
            ("new", &old_body, "a2 EDIT"),
            ("z", &child_body, "p2 EDIT"),
            ("w", &second_body, "q2 EDIT"),
        ] {
            let got = std::fs::read_to_string(p.join(file)).expect("merged file");
            assert!(
                got.contains(marker),
                "walk {env:?}: {file} carries theirs' edit: {got:?} (base {body:?})"
            );
        }
        assert!(index_stage_lines(p, "old").is_empty(), "walk {env:?}");
    }
}

/// Codex R16: a rename BLOCKED at its destination never happens, so its source
/// stays — and that can block a further rename that was counting on it moving.
/// Releasing every source once and deciding once accepted both, which left a
/// file and a directory sharing the name `new` in the index (`ls-files` failed
/// with EISDIR); the decision is a fixed point, and both walks still agree
/// exactly on it.
///
/// MG-06 then took the outcome to Git's: the first rename is used and merges
/// cleanly, the second collides with theirs' added `z` as a base-less add/add,
/// and both sources are resolved by removal — every blob id asserted below is
/// Git's own, measured on git 2.50.1.
#[test]
fn merge_a_blocked_rename_keeps_its_source_occupied() {
    let mut results = Vec::new();
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        let old_body: String = (1..=8).map(|n| format!("a{n}\n")).collect();
        let child_body: String = (1..=8).map(|n| format!("p{n}\n")).collect();
        std::fs::write(p.join("old"), &old_body).expect("old");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/child"), &child_body).expect("child");
        assert_cli_success(&run_libra_command(&["add", "old", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "old", "new/child"], p), "drop");
        let _ = std::fs::remove_dir(p.join("new"));
        std::fs::write(p.join("new"), &old_body).expect("new");
        std::fs::write(p.join("z"), &child_body).expect("z");
        assert_cli_success(&run_libra_command(&["add", "new", "z"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours renames old to new and new/child to z",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::write(p.join("old"), old_body.replace("a2\n", "a2 EDIT\n")).expect("edit old");
        std::fs::write(p.join("new/child"), child_body.replace("p2\n", "p2 EDIT\n"))
            .expect("edit child");
        // Theirs occupies `z`, so `new/child` cannot move — and `old` therefore
        // cannot move onto `new` either.
        std::fs::write(p.join("z"), "theirs own z\n").expect("z");
        assert_cli_success(
            &run_libra_command(&["add", "old", "new/child", "z"], p),
            "stage",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "theirs edits both and adds z",
                    "--no-verify",
                ],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let _ = merge_expecting_conflict(p, &["merge", "feature"], env);
        // The index is well formed: no file and directory share `new`.
        let listing = run_libra_command(&["ls-files", "-s"], p);
        assert_cli_success(&listing, "ls-files still works");
        let mut stages: Vec<String> = String::from_utf8_lossy(&listing.stdout)
            .lines()
            .filter(|line| !line.contains("libraignore"))
            .map(|line| line.to_string())
            .collect();
        stages.sort();
        // MG-06 brings this chain to Git's own answer. Measured on git 2.50.1
        // (`/Volumes/Data/tmp/mg06-git/blocked`, `git merge-tree --messages`):
        // `old` -> `new` is USED and merges cleanly, carrying theirs' edit
        // (blob `5a094330…`), while `new/child` -> `z` collides with theirs'
        // added `z` and comes out as a base-less add/add (stages `a8aa0f7b…`
        // and `b49573fd…`); the sole message is
        // `CONFLICT (add/add): Merge conflict in z`. Every blob id below is
        // Git's, byte for byte. Before MG-06 Libra declined BOTH renames and
        // left `new` absent — safe (Codex R16 fixed an index corruption that
        // way) but not what Git does.
        assert!(
            stages.iter().any(|line| line.contains(" 0\tnew")
                && line.contains("5a094330b268dbf633b76f4ebd1e61d2aad066e1")),
            "walk {env:?}: the rename is used and merges cleanly, as Git's does: {stages:?}"
        );
        let z_stages = index_stage_lines(p, "z");
        assert!(
            z_stages.iter().any(|line| line.contains(" 2\t")
                && line.contains("a8aa0f7b7e73a0c2b690f9fde090dad0985e1399"))
                && z_stages.iter().any(|line| line.contains(" 3\t")
                    && line.contains("b49573fdc4779b84118727665b110636da2463f0")),
            "walk {env:?}: the second rename collides as a base-less add/add: {z_stages:?}"
        );
        assert!(
            !z_stages.iter().any(|line| line.contains(" 1\t")),
            "walk {env:?}: a collision records no merge base: {z_stages:?}"
        );
        // Both rename sources are resolved by removal, as Git resolves them.
        assert!(
            index_stage_lines(p, "old").is_empty() && index_stage_lines(p, "new/child").is_empty(),
            "walk {env:?}: neither source survives: {stages:?}"
        );
        results.push(stages);
    }
    assert_eq!(
        results[0], results[1],
        "the two walks agree exactly on the blocked chain"
    );
}

/// MG-06 collision/structural-block split: the independent `x` is an exact
/// destination collision for `a -> x`, so that rename consumes source `a`
/// rather than reoccupying it. The now-valid `b -> a/child` must remain clean,
/// and stale pre-rename D/F bookkeeping must not resurrect `a` under a suffix.
#[test]
fn merge_collision_consumed_source_is_not_restored_as_a_df_conflict() {
    let mut results = Vec::new();
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        let a_body: String = (1..=8).map(|n| format!("a{n}\n")).collect();
        let b_body: String = (1..=8).map(|n| format!("b{n}\n")).collect();
        std::fs::write(p.join("a"), &a_body).expect("a");
        std::fs::write(p.join("b"), &b_body).expect("b");
        assert_cli_success(&run_libra_command(&["add", "a", "b"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");

        assert_cli_success(&run_libra_command(&["rm", "a", "b"], p), "drop");
        std::fs::create_dir(p.join("a")).expect("a directory");
        std::fs::write(p.join("a/child"), &b_body).expect("a/child");
        std::fs::write(p.join("x"), &a_body).expect("x");
        assert_cli_success(&run_libra_command(&["add", "a/child", "x"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours renames a to x and b to a/child",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );

        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        let edited_a = a_body.replace("a2\n", "a2 EDIT\n");
        let edited_b = b_body.replace("b2\n", "b2 EDIT\n");
        std::fs::write(p.join("a"), &edited_a).expect("edit a");
        std::fs::write(p.join("b"), &edited_b).expect("edit b");
        // `a -> x` collides with this independent add. Path-level rename
        // arbitration consumes source `a`; that makes room for `b -> a/child`.
        // Git 2.54.0 keeps the latter as a clean stage-0 path and does not
        // resurrect `a` as a stale file/directory conflict afterwards.
        std::fs::write(p.join("x"), "theirs own x\n").expect("x");
        assert_cli_success(&run_libra_command(&["add", "a", "b", "x"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "theirs edits both and adds x",
                    "--no-verify",
                ],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let _ = merge_expecting_conflict(p, &["merge", "feature"], env);
        let listing = run_libra_command(&["ls-files", "-s"], p);
        assert_cli_success(&listing, "ls-files still works");
        let mut stages: Vec<String> = String::from_utf8_lossy(&listing.stdout)
            .lines()
            .filter(|line| !line.contains("libraignore"))
            .map(|line| line.to_string())
            .collect();
        stages.sort();
        let child_stages = index_stage_lines(p, "a/child");
        assert_eq!(child_stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(
            child_stages[0].contains(" 0\ta/child"),
            "walk {env:?}: the moved `b` is resolved at stage 0: {stages:?}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("a/child")).expect("a/child result"),
            edited_b,
            "walk {env:?}: the moved path keeps the other side's source edit"
        );
        assert!(
            index_stage_lines(p, "b").is_empty() && !p.join("b").exists(),
            "walk {env:?}: the consumed source `b` stays absent: {stages:?}"
        );
        assert!(
            index_stage_lines(p, "a~feature").is_empty() && !p.join("a~feature").exists(),
            "walk {env:?}: the consumed source `a` must not return as a D/F conflict: {stages:?}"
        );
        results.push(stages);
    }
    assert_eq!(
        results[0], results[1],
        "the two walks agree after both colliding renames consume their sources"
    );
}

/// Codex R15: two renames can free each other's destination. Ours renames both
/// `old` to `new` and `new/child` to `z`, so nothing is left under `new` for
/// the first rename to collide with. Measured on git 2.50.1 with theirs editing
/// BOTH sources: a clean merge that keeps both edits. Treating a path a rename
/// moves away as occupancy left a spurious modify/delete conflict at `old`.
#[test]
fn merge_two_renames_that_free_each_other_both_apply() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        let old_body = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let child_body = "p1\np2\np3\np4\np5\np6\np7\np8\n";
        std::fs::write(p.join("old"), old_body).expect("old");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/child"), child_body).expect("child");
        assert_cli_success(&run_libra_command(&["add", "old", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "old", "new/child"], p), "drop");
        let _ = std::fs::remove_dir(p.join("new"));
        std::fs::write(p.join("new"), old_body).expect("new");
        std::fs::write(p.join("z"), child_body).expect("z");
        assert_cli_success(&run_libra_command(&["add", "new", "z"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours renames old to new and new/child to z",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::write(p.join("old"), old_body.replace("b\n", "b EDIT\n")).expect("edit old");
        std::fs::write(p.join("new/child"), child_body.replace("p2\n", "p2 EDIT\n"))
            .expect("edit child");
        assert_cli_success(&run_libra_command(&["add", "old", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs edits both", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge — each rename frees the other");
        assert_eq!(
            std::fs::read_to_string(p.join("new")).expect("new"),
            old_body.replace("b\n", "b EDIT\n"),
            "walk {env:?}: the first rename carried theirs' edit"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("z")).expect("z"),
            child_body.replace("p2\n", "p2 EDIT\n"),
            "walk {env:?}: the second rename carried theirs' edit"
        );
        assert!(index_stage_lines(p, "old").is_empty(), "walk {env:?}");
    }
}

/// Codex R14: an empty tree AT the rename destination is not in the way, but
/// one BENEATH it is — it makes the destination a real directory, and MG-04's
/// rule adopts a directory the base did not have verbatim. Measured on
/// git 2.50.1 with theirs editing `old` and adding `new/sub` as an empty tree:
/// `git merge-tree --messages` reports
/// `CONFLICT (file/directory): directory in the way of new` and relocates the
/// file to `new~<branch>`. The occupancy set had excluded every empty marker,
/// so the flattening walk used the rename and committed cleanly.
#[test]
fn merge_rename_onto_a_nested_empty_directory_is_declined() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        let base = head_commit(p);
        let hex_bytes = |id: &str| -> Vec<u8> {
            (0..id.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&id[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let write_tree_bytes = |bytes: &[u8], label: &str| -> String {
            std::fs::write(p.join(".tree"), bytes).expect("tree bytes");
            let out = run_libra_command(
                &["hash-object", "-t", "tree", "-w", "--literally", ".tree"],
                p,
            );
            assert_cli_success(&out, label);
            std::fs::remove_file(p.join(".tree")).expect("cleanup");
            stdout_trimmed(&out)
        };
        let edited = {
            let out = run_libra_command_with_stdin(
                &["hash-object", "-w", "--stdin"],
                p,
                "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            );
            assert_cli_success(&out, "hash-object");
            stdout_trimmed(&out)
        };
        // `new` is a tree holding one entry, `sub`, which is the EMPTY tree.
        let empty = write_tree_bytes(&[], "empty tree");
        let mut sub = b"40000 sub\0".to_vec();
        sub.extend(hex_bytes(&empty));
        let nested = write_tree_bytes(&sub, "new/ tree");

        assert_cli_success(
            &run_libra_command(
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("100644,{edited},old.txt"),
                ],
                p,
            ),
            "stage theirs' edit",
        );
        let tree = run_libra_command(&["write-tree"], p);
        assert_cli_success(&tree, "write-tree");
        let tree = stdout_trimmed(&tree);
        let listing = run_libra_command(&["ls-tree", &tree], p);
        assert_cli_success(&listing, "ls-tree");
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        for line in String::from_utf8_lossy(&listing.stdout).lines() {
            let (meta, name) = line.split_once('\t').expect("ls-tree line");
            let mut parts = meta.split_whitespace();
            let mode = parts.next().expect("mode");
            let _kind = parts.next();
            let id = parts.next().expect("id");
            let mut entry = format!("{} {name}\0", mode.trim_start_matches('0')).into_bytes();
            entry.extend(hex_bytes(id));
            entries.push((name.to_string(), entry));
        }
        let mut new_entry = b"40000 new\0".to_vec();
        new_entry.extend(hex_bytes(&nested));
        entries.push(("new/".to_string(), new_entry));
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let root: Vec<u8> = entries.into_iter().flat_map(|(_, entry)| entry).collect();
        let root = write_tree_bytes(&root, "root tree");
        let theirs = {
            let out = run_libra_command(
                &[
                    "commit-tree",
                    &root,
                    "-p",
                    &base,
                    "-m",
                    "theirs edits old.txt and adds an empty new/sub",
                ],
                p,
            );
            assert_cli_success(&out, "commit-tree");
            stdout_trimmed(&out)
        };
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/feature", &theirs], p),
            "refs/heads/feature",
        );
        assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
        std::fs::rename(p.join("old.txt"), p.join("new")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames old.txt to new", "--no-verify"],
                p,
            ),
            "ours",
        );

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains("CONFLICT (file/directory)"),
            "walk {env:?}: the nested empty directory is in the way: {stdout}"
        );
        assert!(
            !index_stage_lines(p, "new~HEAD").is_empty(),
            "walk {env:?}: the renamed file was relocated, as git relocates it"
        );
    }
}

/// FIX-MG05-02 (Codex R13, pre-existing — the released v0.22.15 reproduces it):
/// the criss-cross fold is a merge, so it has to detect renames like any other.
/// Without that the virtual ancestor keeps the OLD path while both sides carry
/// the new one, and the outer merge compares each side against a base that has
/// nothing at the renamed path — silently resurrecting content one side had
/// deliberately reverted. Measured on git 2.50.1: with bases `A` (renames `old`
/// to `new`) and `B` (edits line 2), ours merging both and reverting B's edit
/// and theirs merging both and editing line 7, Git keeps the revert.
#[test]
fn merge_criss_cross_fold_detects_renames_and_keeps_a_revert() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let original: String = (1..=8).map(|n| format!("line{n}\n")).collect();
    let b_edit = original.replace("line2", "B edit");
    let reverted = original.clone();
    let d_edit = b_edit.replace("line7", "D edit");

    std::fs::write(p.join("old"), &original).expect("write old");
    assert_cli_success(&run_libra_command(&["add", "old"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "root",
    );
    for branch in ["a", "b"] {
        assert_cli_success(&run_libra_command(&["branch", branch], p), "branch");
    }
    // A renames the file.
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "a");
    std::fs::rename(p.join("old"), p.join("new")).expect("rename");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A renames old to new", "--no-verify"], p),
        "A",
    );
    // B edits line 2 at the old path.
    assert_cli_success(&run_libra_command(&["checkout", "b"], p), "b");
    commit_file(p, "old", &b_edit, "B edits line 2");

    // C = merge(A, B), then revert B's edit.
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "a");
    assert_cli_success(&run_libra_command(&["branch", "c"], p), "branch c");
    assert_cli_success(&run_libra_command(&["checkout", "c"], p), "c");
    assert_cli_success(
        &run_libra_command(&["merge", "b", "-m", "C merges", "--no-verify"], p),
        "C merges",
    );
    commit_file(p, "new", &reverted, "C reverts B's edit");

    // D = merge(B, A), then edit line 7.
    assert_cli_success(&run_libra_command(&["checkout", "b"], p), "b");
    assert_cli_success(&run_libra_command(&["branch", "d"], p), "branch d");
    assert_cli_success(&run_libra_command(&["checkout", "d"], p), "d");
    assert_cli_success(
        &run_libra_command(&["merge", "a", "-m", "D merges", "--no-verify"], p),
        "D merges",
    );
    commit_file(p, "new", &d_edit, "D edits line 7");

    assert_cli_success(&run_libra_command(&["checkout", "c"], p), "c");
    assert_cli_success(
        &run_libra_command(&["merge", "d", "-m", "final", "--no-verify"], p),
        "the criss-cross merge is clean",
    );
    let merged = std::fs::read_to_string(p.join("new")).expect("merged file");
    assert!(
        merged.contains("line2") && !merged.contains("B edit"),
        "the revert survives the fold, as it does in git: {merged:?}"
    );
    assert!(
        merged.contains("D edit"),
        "the other side's edit is still applied: {merged:?}"
    );
}

/// Codex R13: Git turns rename detection OFF for EMPTY blobs when it merges
/// (`merge-ort.c:3449`, `rename_empty = 0`) — every empty file matches every
/// other, so an emptied placeholder would pair with anything. Measured on
/// git 2.50.1: base holds an empty `old`, ours moves it to an empty `new`,
/// theirs fills `old`; Git stops at `CONFLICT (modify/delete)` and keeps
/// theirs' content on `old`. Pairing them carried that content to `new`,
/// deleted `old` and exited 0. `diff` and `status` keep Git's own default.
#[test]
fn merge_does_not_pair_empty_blobs_as_renames() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "other");
        std::fs::write(p.join("old"), "").expect("empty old");
        assert_cli_success(&run_libra_command(&["add", "old"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "base adds an empty old", "--no-verify"],
                p,
            ),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old"), p.join("new")).expect("move the empty file");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours moves it to new", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(p, "old", "now it has content\n", "theirs fills old");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let _ = merge_expecting_conflict(p, &["merge", "feature"], env);
        let old_stages = index_stage_lines(p, "old");
        assert_eq!(old_stages.len(), 2, "walk {env:?}: {old_stages:?}");
        assert!(
            old_stages.iter().any(|line| line.contains(" 3\t")),
            "walk {env:?}: theirs' content survives at the old path: {old_stages:?}"
        );
        let new_stages = index_stage_lines(p, "new");
        assert_eq!(new_stages.len(), 1, "walk {env:?}: {new_stages:?}");
        assert!(
            new_stages[0].contains("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
            "walk {env:?}: the moved file is still empty: {new_stages:?}"
        );
    }
}

/// Codex R13 P2: holding the rename announcements until the write preflight
/// must not silence `--dry-run`, which writes nothing and so has no preflight
/// to wait for. A preview reports the same rename decisions the real merge
/// would make; `--json` stays machine-clean as always. MG-06 turned this
/// shape's notice into Git's rename/rename CONFLICT line, so the preview now
/// carries that line — and, like every would-conflict preview, exits 1.
#[test]
fn merge_dry_run_reports_rename_decisions() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "other");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("ours.txt")).expect("ours renames");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("theirs.txt")).expect("theirs renames");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs renames elsewhere", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let preview =
            run_libra_command_with_stdin_and_env(&["merge", "--dry-run", "feature"], p, "", env);
        assert_eq!(
            preview.status.code(),
            Some(1),
            "walk {env:?}: a would-conflict preview exits 1"
        );
        let stdout = String::from_utf8_lossy(&preview.stdout).to_string();
        assert!(
            stdout.contains("CONFLICT (rename/rename):"),
            "walk {env:?}: the preview reports the rename decision: {stdout}"
        );

        let json = run_libra_command_with_stdin_and_env(
            &["merge", "--dry-run", "--json", "feature"],
            p,
            "",
            env,
        );
        assert_eq!(json.status.code(), Some(1), "walk {env:?}: same verdict");
        let json_out = String::from_utf8_lossy(&json.stdout).to_string();
        assert!(
            !json_out.contains("notice:") && !json_out.contains("CONFLICT ("),
            "walk {env:?}: json stdout stays machine-clean: {json_out}"
        );
    }
}

/// Codex R12 P2: a merge the writer's preflight refuses prints NO rename
/// decision, exactly as it prints no file/directory line (MG-04 set that rule).
/// The notices are held until the preflight has passed.
#[test]
fn a_refused_merge_prints_no_rename_notice() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "other");
        commit_file(p, "old.txt", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("ours.txt")).expect("ours renames");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::rename(p.join("old.txt"), p.join("theirs.txt")).expect("theirs renames");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs renames elsewhere", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        // An untracked file the merge would overwrite: the preflight refuses.
        std::fs::write(p.join("theirs.txt"), "untracked precious\n").expect("untracked");

        let output = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert!(
            !output.status.success(),
            "walk {env:?}: the merge is refused"
        );
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            !stdout.contains("notice:") && !stderr.contains("was renamed to"),
            "walk {env:?}: a refused merge announces no rename decision: {stdout} / {stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("theirs.txt")).expect("untracked file"),
            "untracked precious\n",
            "walk {env:?}: the untracked file is untouched"
        );
    }
}

/// FIX-MG05-01 (Codex R12, pre-existing — reproduced on the released v0.22.15
/// binary): `-X ours` / `-X theirs` settle CONTENT hunks only. Applying them to
/// a modify/delete resolved the pair in favour of the DELETION, so the other
/// side's edit was destroyed by a merge that exited 0 and recorded nothing.
/// Measured on git 2.50.1 in both directions and with both options: the merge
/// stops at `CONFLICT (modify/delete)` and keeps the modified content on its
/// stage. Both walks, both options, both directions.
#[test]
fn strategy_option_never_resolves_a_modify_delete() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for option in ["ours", "theirs"] {
            // Both directions: whichever side holds the edit, that edit must
            // survive — as content, not merely as a stage number.
            for ours_deletes in [true, false] {
                let repo = create_committed_repo_via_cli();
                let p = repo.path();
                commit_file(p, "other.txt", "o\n", "other");
                commit_file(p, "f.txt", "a\nb\nc\n", "base");
                assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
                if ours_deletes {
                    assert_cli_success(&run_libra_command(&["rm", "f.txt"], p), "ours deletes");
                    assert_cli_success(
                        &run_libra_command(&["commit", "-m", "ours deletes", "--no-verify"], p),
                        "ours",
                    );
                    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
                    commit_file(p, "f.txt", "a\nEDITED\nc\n", "theirs edits");
                } else {
                    commit_file(p, "f.txt", "a\nEDITED\nc\n", "ours edits");
                    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
                    assert_cli_success(&run_libra_command(&["rm", "f.txt"], p), "theirs deletes");
                    assert_cli_success(
                        &run_libra_command(&["commit", "-m", "theirs deletes", "--no-verify"], p),
                        "theirs",
                    );
                }
                assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

                let args = ["merge", "-X", option, "feature"];
                let _ = merge_expecting_conflict(p, &args, env);
                let stages = index_stage_lines(p, "f.txt");
                let where_edit = if ours_deletes { " 3\t" } else { " 2\t" };
                assert_eq!(
                    stages.len(),
                    2,
                    "walk {env:?} -X {option} ours_deletes={ours_deletes}: {stages:?}"
                );
                assert!(
                    stages.iter().any(|line| line.contains(" 1\t")),
                    "walk {env:?} -X {option} ours_deletes={ours_deletes}: base stage: {stages:?}"
                );
                let edit = stages
                    .iter()
                    .find(|line| line.contains(where_edit))
                    .unwrap_or_else(|| {
                        panic!(
                            "walk {env:?} -X {option} ours_deletes={ours_deletes}: \
                             the modified side survives: {stages:?}"
                        )
                    });
                // The surviving stage really carries the EDIT, and the worktree
                // keeps it too — a stage number alone would not have caught the
                // deletion this test exists for.
                assert!(
                    !edit.contains("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
                    "walk {env:?} -X {option}: the surviving stage is not empty: {edit}"
                );
                // The edit survives in the worktree too. Libra frames a
                // modify/delete with conflict markers where Git leaves the
                // modified file verbatim ("Version <side> of f.txt left in
                // tree"); that framing predates this card — the released
                // v0.22.15 does the same — and belongs to the conflict
                // presentation axis, so the assertion is on the content being
                // RETAINED, which is what the data-loss fix is about.
                let worktree = std::fs::read_to_string(p.join("f.txt")).expect("worktree file");
                assert!(
                    worktree.contains("EDITED"),
                    "walk {env:?} -X {option} ours_deletes={ours_deletes}: \
                     the edited content is retained in the worktree: {worktree:?}"
                );
            }
        }
    }
}

/// The same rule under MG-04's directory/file relocation, which is the shape
/// Codex R12 reported: base `old` + `new/child`, ours renaming `old` to `new`
/// and deleting `new/child`, theirs modifying `new/child`. With `-X ours` the
/// modify/delete used to be resolved away, which also emptied the directory and
/// so removed the collision — the merge committed only `new` and both the
/// other side's edit and the conflict vanished. Git keeps `new/child` on
/// stages 1 and 3 and relocates the file to `new~HEAD`.
#[test]
fn strategy_option_keeps_a_modify_delete_under_a_relocated_directory() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/child"), "payload\n").expect("child");
        assert_cli_success(&run_libra_command(&["add", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base adds new/child", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "old", "new/child"], p), "drop");
        std::fs::write(p.join("new"), "a\nb\nc\nd\ne\nf\ng\nh\n").expect("write new");
        assert_cli_success(&run_libra_command(&["add", "new"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours renames old to new and deletes new/child",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::write(p.join("new/child"), "payload edited\n").expect("edit child");
        assert_cli_success(&run_libra_command(&["add", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs edits new/child", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let output = merge_expecting_conflict(p, &["merge", "-X", "ours", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            stdout.contains("CONFLICT (file/directory)"),
            "walk {env:?}: the collision is still reported: {stdout}"
        );
        let child = index_stage_lines(p, "new/child");
        assert_eq!(child.len(), 2, "walk {env:?}: {child:?}");
        assert!(
            child.iter().any(|line| line.contains(" 3\t")),
            "walk {env:?}: theirs' edit survives: {child:?}"
        );
        let moved = index_stage_lines(p, "new~HEAD");
        assert_eq!(moved.len(), 1, "walk {env:?}: {moved:?}");
        assert!(moved[0].contains(" 2\t"), "walk {env:?}: {moved:?}");
    }
}

/// Adversarial pre-review: inside a subtree BOTH sides changed identically,
/// the walk recorded the BASE entry as "the other side's entry", so a rename
/// whose source the other side ALSO deleted escaped the rename/delete check and
/// the pruned walk accepted it silently while the flattening engine declined it
/// with a notice. Git reports `CONFLICT (rename/delete)` for this shape, which
/// MG-06 owns; MG-05 must at least decline it the same way on both walks.
#[test]
fn merge_rename_whose_source_both_sides_deleted_conflicts_as_rename_delete() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let body: String = (0..40).map(|n| format!("src line {n}\n")).collect();
        std::fs::create_dir_all(p.join("sub")).expect("sub");
        std::fs::write(p.join("sub/src"), &body).expect("sub/src");
        std::fs::write(p.join("sub/keep"), "keep\n").expect("sub/keep");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "sub/src"], p), "ours drops it");
        std::fs::write(p.join("dest"), &body).expect("dest");
        assert_cli_success(&run_libra_command(&["add", "dest"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours renames sub/src to dest",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "sub/src"], p), "theirs drops it");
        std::fs::write(p.join("unrelated.txt"), "u\n").expect("unrelated");
        assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "theirs deletes sub/src too", "--no-verify"],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        // MG-06: this IS Git's rename/delete — ours renamed the file, theirs
        // deleted it, and both having dropped the source path changes nothing.
        // Measured on git 2.50.1 (`/Volumes/Data/tmp/mg06-git/jboth`):
        // `CONFLICT (rename/delete): sub/src renamed to dest in main, but
        // deleted in theirs.`, exit 1, stages 1 and 2 at `dest`.
        assert!(
            stdout.contains(
                "CONFLICT (rename/delete): sub/src renamed to dest in HEAD, but deleted in feature."
            ),
            "walk {env:?}: Git's rename/delete wording, verbatim: {stdout}"
        );
        let stages = index_stage_lines(p, "dest");
        assert!(
            stages.iter().any(|line| line.contains(" 1\t"))
                && stages.iter().any(|line| line.contains(" 2\t"))
                && !stages.iter().any(|line| line.contains(" 3\t")),
            "walk {env:?}: the base follows the rename, the deleting side has no stage: {stages:?}"
        );
    }
}

/// Adversarial pre-review, shape A: a destination directory the OTHER side
/// merely carries UNCHANGED from the base is not in the way — the renaming
/// side necessarily deleted everything under it, so the merge deletes it.
/// Measured on git 2.50.1 (`git merge-tree --write-tree --messages` and a real
/// `git merge`) with base `old` + `new/child`, ours renaming `old` to `new`
/// and deleting `new/child`, theirs editing `old`: a clean merge holding only
/// `new` with the edit. The flattening engine used to decline the rename here
/// and conflict at `old` while the pruned walk merged.
#[test]
fn merge_rename_onto_a_directory_the_merge_deletes_is_used() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        std::fs::create_dir_all(p.join("new")).expect("dir");
        std::fs::write(p.join("new/child"), "payload\n").expect("child");
        assert_cli_success(&run_libra_command(&["add", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base adds new/child", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "old", "new/child"], p), "drop");
        std::fs::write(p.join("new"), "a\nb\nc\nd\ne\nf\ng\nh\n").expect("write new");
        assert_cli_success(&run_libra_command(&["add", "new"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours renames old to new and deletes new/child",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        commit_file(
            p,
            "old",
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "theirs edits old and leaves new/child alone",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("new")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the edit followed the rename"
        );
        let stages = index_stage_lines(p, "new");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(stages[0].contains(" 0\t"), "walk {env:?}: {stages:?}");
        assert!(
            index_stage_lines(p, "old").is_empty(),
            "walk {env:?}: nothing is left at the old path"
        );
    }
}

/// Adversarial pre-review: a rename whose source the other side replaced with a
/// SYMLINK is a type change, which Git treats as a delete — it reports
/// `CONFLICT (modify/delete)` and keeps the renamed file's content. Accepting
/// the pair instead let the symlink be remapped onto the new path, where the
/// three-way match took it as the only change and the file's content vanished
/// from a merge that exited 0. Both walks lost it; both must now keep it.
#[cfg(unix)]
#[test]
fn merge_rename_whose_source_became_a_symlink_keeps_the_content() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "o\n", "other");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old"), p.join("new")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames old to new", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::remove_file(p.join("old")).expect("remove old");
        std::os::unix::fs::symlink("other.txt", p.join("old")).expect("symlink");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "theirs replaces old with a symlink",
                    "--no-verify",
                ],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let output = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        // MG-06: Git takes its `type_changed` branch (`merge-ort.c:3205-3212`)
        // and never says rename/delete — the destination's own modify/delete
        // is the whole report. Measured on git 2.50.1
        // (`/Volumes/Data/tmp/mg06-git/ktype`).
        assert!(
            !stdout.contains("rename/delete"),
            "walk {env:?}: a type change is not a rename/delete: {stdout}"
        );
        // ... and the type-changed entry SURVIVES under the old name: git's
        // result tree holds `120000 old` beside the conflicted `new`.
        assert!(
            std::fs::symlink_metadata(p.join("old"))
                .expect("the type-changed entry survives")
                .file_type()
                .is_symlink(),
            "walk {env:?}: the symlink the other side put at the old name survives"
        );
        // MG-06: the merge base still follows the rename, so the new path is
        // an unmerged modify/delete with stages 1 and 2 — exactly the shape
        // measured on git 2.50.1 (`/Volumes/Data/tmp/mg06-git/ktype`), where
        // the only message is `CONFLICT (modify/delete)`. Before MG-06 the
        // rename was declined outright and `new` was a clean one-sided add.
        let stages = index_stage_lines(p, "new");
        assert!(
            stages.iter().any(|line| line.contains(" 1\t"))
                && stages.iter().any(|line| line.contains(" 2\t"))
                && !stages.iter().any(|line| line.contains(" 3\t")),
            "walk {env:?}: base and ours only: {stages:?}"
        );
        assert!(
            stages.iter().all(|line| line.contains("100644")),
            "walk {env:?}: it is still a regular file: {stages:?}"
        );
        // The renamed content survives. Git leaves the surviving version
        // VERBATIM here ("Version HEAD of new left in tree") while Libra marks
        // every modify/delete up — a presentation difference on the conflict
        // axis that predates this card (MG-05 Codex R13 recorded it), not a
        // loss of content.
        let body = std::fs::read_to_string(p.join("new")).expect("the renamed file");
        assert!(
            body.contains("a\nb\nc\nd\ne\nf\ng\nh\n"),
            "walk {env:?}: the renamed file's content survives: {body}"
        );
    }
}

/// Adversarial pre-review: an accepted rename can move the last file out of a
/// directory the other side replaced with a file, and the collision then does
/// not exist. Measured on git 2.50.1: base `dir/y` + `new/child`, ours editing
/// `new/child`, theirs renaming `dir/y` to `new` and `new/child` to `a` — a
/// clean merge holding `a` and a plain file `new`. The pruned walk settled its
/// D/F collisions at the end of the walk, before the rename fix-up, and
/// reported `new~theirs`; the flattening engine and Git did not.
#[test]
fn merge_rename_that_empties_a_directory_leaves_no_df_conflict() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "z\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        std::fs::create_dir_all(p.join("dir")).expect("dir");
        std::fs::create_dir_all(p.join("new")).expect("new");
        let long: String = (0..14).map(|n| format!("y line {n}\n")).collect();
        let child: String = (0..8).map(|n| format!("child line {n}\n")).collect();
        std::fs::write(p.join("dir/y"), &long).expect("dir/y");
        std::fs::write(p.join("new/child"), &child).expect("new/child");
        assert_cli_success(
            &run_libra_command(&["add", "dir/y", "new/child"], p),
            "stage",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::write(p.join("new/child"), child.replace("child line 5", "OURS")).expect("edit");
        assert_cli_success(&run_libra_command(&["add", "new/child"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours edits new/child", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "dir/y", "new/child"], p), "drop");
        std::fs::write(p.join("new"), long.replace("y line 5", "THEIRS")).expect("new file");
        std::fs::write(p.join("a"), &child).expect("a");
        assert_cli_success(&run_libra_command(&["add", "new", "a"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "theirs renames dir/y to new and new/child to a",
                    "--no-verify",
                ],
                p,
            ),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            !stdout.contains("file/directory"),
            "walk {env:?}: the emptied directory is not in the way: {stdout}"
        );
        assert!(
            p.join("new").is_file(),
            "walk {env:?}: the plain file stands at new"
        );
        let stages = index_stage_lines(p, "new");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(stages[0].contains(" 0\t"), "walk {env:?}: {stages:?}");
        assert!(
            index_stage_lines(p, "a").len() == 1,
            "walk {env:?}: the other rename landed too"
        );
    }
}

/// Codex R7 P1: a destination the merge BASE occupied but that neither side
/// kept is not in the way — only what SURVIVES the merge is. Measured on
/// git 2.50.1 (`git merge-tree --write-tree --messages` and a real `git merge`)
/// with base `old` + `dir/other`, both sides deleting `dir/other`, ours
/// renaming `old` to `dir` and theirs editing `old`: a clean merge holding only
/// `dir` with the edit. The flattening engine consulted the base as well and
/// conflicted here while the pruned walk merged; both walks now agree with Git.
#[test]
fn merge_rename_onto_a_path_only_the_base_occupied_is_used() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        commit_file(p, "old", "a\nb\nc\nd\ne\nf\ng\nh\n", "base file");
        std::fs::create_dir_all(p.join("dir")).expect("dir");
        std::fs::write(p.join("dir/other"), "other\n").expect("dir/other");
        assert_cli_success(&run_libra_command(&["add", "dir/other"], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base adds dir/other", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        assert_cli_success(&run_libra_command(&["rm", "old", "dir/other"], p), "drop");
        std::fs::write(p.join("dir"), "a\nb\nc\nd\ne\nf\ng\nh\n").expect("write dir");
        assert_cli_success(&run_libra_command(&["add", "dir"], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "ours deletes dir/other and renames old to dir",
                    "--no-verify",
                ],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        assert_cli_success(
            &run_libra_command(&["rm", "dir/other"], p),
            "drop dir/other",
        );
        commit_file(
            p,
            "old",
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "theirs deletes dir/other and edits old",
        );
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
        assert_cli_success(&out, "clean merge");
        assert_eq!(
            std::fs::read_to_string(p.join("dir")).expect("merged file"),
            "a\nb edited\nc\nd\ne\nf\ng\nh\n",
            "walk {env:?}: the edit followed the rename"
        );
        let stages = index_stage_lines(p, "dir");
        assert_eq!(stages.len(), 1, "walk {env:?}: {stages:?}");
        assert!(stages[0].contains(" 0\t"), "walk {env:?}: {stages:?}");
        assert!(
            index_stage_lines(p, "old").is_empty(),
            "walk {env:?}: nothing is left at the old path"
        );
    }
}

/// The rename result is the same through every merge mode: the preview says
/// what the real merge does, `--squash` and `--no-commit` stage it, and
/// `--abort` after a conflicting rename restores the pre-merge state.
#[test]
fn merge_rename_is_consistent_across_dry_run_squash_and_no_commit() {
    let their = "line1\nline2 edited\nline3\nline4\nline5\nline6\nline7\nline8\n";

    // --dry-run: clean preview, nothing written.
    let repo = create_rename_repo(None, their);
    let p = repo.path();
    let head_before = head_commit(p);
    let preview = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_cli_success(&preview, "dry-run");
    let json = parse_json_stdout(&preview);
    assert_eq!(json["data"]["dry_run"], true);
    assert!(json["data"]["would_conflict"].is_null(), "{json}");
    assert_eq!(json["data"]["files_changed"], 1, "one path changed: {json}");
    assert_eq!(head_commit(p), head_before);
    assert!(!p.join(".libra").join("merge-state.json").exists());

    // --squash: the renamed result is staged, HEAD stays put.
    let repo = create_rename_repo(None, their);
    let p = repo.path();
    let head_before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["merge", "--squash", "feature"], p),
        "squash",
    );
    assert_eq!(head_commit(p), head_before, "squash never moves HEAD");
    assert_eq!(
        std::fs::read_to_string(p.join("new.txt")).expect("merged file"),
        their
    );

    // --no-commit: same result staged, finished with `--continue`.
    let repo = create_rename_repo(None, their);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-commit", "feature"], p),
        "no-commit",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("new.txt")).expect("merged file"),
        their
    );
    // `--continue` reports the SAME `files_changed` the preview did: it compares
    // the pre-merge tree with the index, where a rename looks like a delete plus
    // an add, so without rename-aware counting it said 2 where the preview said
    // 1 (Codex R18).
    let finish = run_libra_command(&["--json", "merge", "--continue"], p);
    assert_cli_success(&finish, "continue");
    let json = parse_json_stdout(&finish);
    assert_eq!(
        json["data"]["files_changed"], 1,
        "the finalized merge counts the rename once, as the preview did: {json}"
    );
    let listing = run_libra_command(&["ls-tree", "-r", "HEAD"], p);
    assert_cli_success(&listing, "ls-tree");
    let listing = String::from_utf8_lossy(&listing.stdout).to_string();
    assert!(
        listing.contains("\tnew.txt") && !listing.contains("\told.txt"),
        "{listing}"
    );
}

/// G9 + G10: `--dry-run` reports a D/F collision as a conflict (exit 1) and the
/// JSON names its category, the path the file would move to, and the original.
#[test]
fn merge_dry_run_reports_a_df_conflict_with_its_kind() {
    let repo = create_df_conflict_repo(true, true);
    let p = repo.path();
    let head_before = head_commit(p);
    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_eq!(out.status.code(), Some(1), "would-conflict preview exits 1");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["dry_run"], true);
    assert_eq!(json["data"]["would_conflict"], true);
    assert_eq!(
        json["data"]["conflicted_paths"],
        serde_json::json!(["foo~HEAD"])
    );
    assert_eq!(
        json["data"]["conflict_kinds"],
        serde_json::json!([{"path": "foo~HEAD", "kind": "modify-delete", "original_path": "foo"}]),
        "an edited file under a directory is Git's modify/delete at the moved path: {json}"
    );
    assert_eq!(head_commit(p), head_before);
    assert!(!p.join("foo~HEAD").exists(), "a preview writes nothing");
    assert!(p.join("foo").is_file(), "the working tree is untouched");
    assert!(!p.join(".libra").join("merge-state.json").exists());

    // A one-sided add under a directory is the pure file/directory kind.
    let repo = create_df_conflict_repo(true, false);
    let p = repo.path();
    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_eq!(out.status.code(), Some(1));
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["conflict_kinds"],
        serde_json::json!([{"path": "foo~HEAD", "kind": "file-directory", "original_path": "foo"}]),
        "{json}"
    );
    assert!(!p.join("foo~HEAD").exists() && p.join("foo").is_file());
}

/// The category field also distinguishes ordinary conflicts.
#[test]
fn merge_dry_run_reports_content_conflict_kind() {
    let temp_repo = create_diverged_repo_for_conflict();
    let p = temp_repo.path();
    let out = run_libra_command(&["--json", "merge", "--dry-run", "feature"], p);
    assert_eq!(out.status.code(), Some(1));
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["conflict_kinds"],
        serde_json::json!([{"path": "shared.txt", "kind": "content"}]),
        "{json}"
    );
}

/// A D/F collision INSIDE the recursive fold (criss-cross whose two bases
/// disagree about `foo` being a file or a directory) is settled the way Git
/// settles it at `call_depth > 0`: the file moves to
/// `foo~Temporary merge branch N` in the virtual ancestor, so the outer merge
/// sees an ancestor that never had a file at `foo` — our re-created `foo`
/// survives as a one-sided add instead of being "deleted by theirs".
#[test]
fn merge_crisscross_df_collision_inside_the_fold_moves_the_file_like_git() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "base.txt", "root\n", "root");
    // Codex R3: names only the ROOT had — deleted by both folded sides — still
    // occupy the fold's temporary-branch names (Git's `unique_path` consults
    // every input), so the relocated file must take `…_0` in the ancestor.
    // Both labels are planted because the fold's ours/theirs order follows the
    // bases' ids.
    for label in ["1", "2"] {
        std::fs::write(
            p.join(format!("foo~Temporary merge branch {label}")),
            "gone\n",
        )
        .expect("planted name");
    }
    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "foo~Temporary merge branch 1",
                "foo~Temporary merge branch 2",
            ],
            p,
        ),
        "add planted",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "plant temporary names", "--no-verify"], p),
        "plant",
    );
    assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
    // a: file `foo`; b: directory `foo/`. (Switching between them goes through
    // `root`: `checkout` cannot flip a path between file and directory yet.)
    assert_cli_success(&run_libra_command(&["checkout", "-b", "a"], p), "a");
    assert_cli_success(
        &run_libra_command(
            &[
                "rm",
                "foo~Temporary merge branch 1",
                "foo~Temporary merge branch 2",
            ],
            p,
        ),
        "a drops the planted names",
    );
    commit_file(p, "foo", "file\n", "a: file foo");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(&run_libra_command(&["checkout", "-b", "b"], p), "b");
    assert_cli_success(
        &run_libra_command(
            &[
                "rm",
                "foo~Temporary merge branch 1",
                "foo~Temporary merge branch 2",
            ],
            p,
        ),
        "b drops the planted names",
    );
    std::fs::create_dir_all(p.join("foo")).expect("dir");
    std::fs::write(p.join("foo/bar.txt"), "bar\n").expect("bar");
    assert_cli_success(&run_libra_command(&["add", "foo/bar.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "b: dir foo", "--no-verify"], p),
        "b commit",
    );
    // Criss-cross: x = a + b (D/F resolved by keeping foo~HEAD), y = b + a.
    for (from, tip, other, moved) in [("a", "x", "b", "foo~HEAD"), ("b", "y", "a", "foo~a")] {
        assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
        assert_cli_success(&run_libra_command(&["checkout", from], p), "from");
        assert_cli_success(&run_libra_command(&["checkout", "-b", tip], p), "tip");
        // The criss-cross merges themselves hit the D/F collision.
        merge_expecting_conflict(p, &["merge", other], &[]);
        assert_cli_success(&run_libra_command(&["add", moved], p), "stage moved");
        assert_cli_success(&run_libra_command(&["merge", "--continue"], p), "continue");
    }
    // x': drop the directory and put the file back at `foo`.
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "x");
    assert_cli_success(&run_libra_command(&["rm", "foo/bar.txt"], p), "rm dir file");
    assert_cli_success(&run_libra_command(&["rm", "foo~HEAD"], p), "rm moved");
    let _ = std::fs::remove_dir(p.join("foo"));
    std::fs::write(p.join("foo"), "file\n").expect("file again");
    // x' also re-adds the planted names: against a correct ancestor (which
    // holds `…_0`, not these names) they are one-sided adds; against a wrong
    // one they would be modify/delete conflicts.
    for label in ["1", "2"] {
        std::fs::write(p.join(format!("foo~Temporary merge branch {label}")), "x\n")
            .expect("re-add");
    }
    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "foo",
                "foo~Temporary merge branch 1",
                "foo~Temporary merge branch 2",
            ],
            p,
        ),
        "stage",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "x: file foo again", "--no-verify"], p),
        "x commit",
    );
    // y': an unrelated edit so y is not an ancestor of x.
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "y");
    commit_file(p, "base.txt", "y\n", "y edit");
    assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "x");

    // MG-06: the ancestor holds the relocated file at `…_0` and BOTH sides
    // renamed it — ours back to `foo`, theirs to `foo~a` — which is Git's
    // rename/rename(1to2). MG-05 degraded that shape to "no rename detected"
    // and the outer merge came out clean; MG-06 raises the conflict Git raises
    // for it (measured on git 2.50.1, `/Volumes/Data/tmp/mg06-git/r1to2`).
    //
    // The conflict line NAMES the ancestor's path, so it is now the most
    // direct evidence of what this case has always guarded: that the fold took
    // `…_0` for its relocation rather than one of the planted names.
    let out = merge_expecting_conflict(p, &["merge", "y"], &[]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    // Which of the two planted labels the fold relocates from follows the
    // bases' ids, so only the `…_0` SUFFIX is deterministic — that suffix is
    // the whole point: the ancestor took a name neither planted path holds.
    assert!(
        stdout.contains("CONFLICT (rename/rename): foo~Temporary merge branch ")
            && stdout.contains("_0 renamed to foo in HEAD and to foo~a in y."),
        "the fold relocated to `…_0`, and both sides renamed it: {stdout}"
    );
    // Resolve it the way the pre-MG-06 result already looked — ours' `foo`,
    // theirs' `foo~a` — so the rest of the case still checks the merge the
    // fold produced.
    assert_cli_success(
        &run_libra_command(&["add", "foo", "foo~a"], p),
        "stage the rename/rename resolution",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], p),
        "the merge concludes",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).expect("foo"),
        "file\n",
        "the file we re-created is a one-sided add against the virtual ancestor"
    );
    assert!(!p.join("foo").is_dir());
    assert_eq!(
        std::fs::read_to_string(p.join("foo~a")).expect("foo~a"),
        "file\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).expect("base"),
        "y\n"
    );
    for label in ["1", "2"] {
        assert_eq!(
            std::fs::read_to_string(p.join(format!("foo~Temporary merge branch {label}")))
                .expect("re-added name"),
            "x\n",
            "the fold took `…_0` for its relocation, leaving this name to x'"
        );
    }
    let parents = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    assert_cli_success(&parents, "cat-file");
    assert_eq!(
        String::from_utf8_lossy(&parents.stdout)
            .lines()
            .filter(|l| l.starts_with("parent "))
            .count(),
        2
    );
}

// ---------------------------------------------------------------------------
// MG-06: path-level rename conflicts (git@3cb9185f6 `process_renames`,
// `merge-ort.c:2913-3232`). Every gate below is anchored to a measurement on
// git 2.50.1; the fixtures live under `/Volumes/Data/tmp/mg06-git/`.
// ---------------------------------------------------------------------------

/// Build the 1to2 fixture: `old` on the base, renamed to `a` by ours and to
/// `b` by theirs, each side editing the line it is given.
fn rename_1to2_repo(ours_line: usize, theirs_line: usize) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
    commit_file(p, "old", &base, "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    let edited = |line: usize, text: &str| -> String {
        (1..=8)
            .map(|n| {
                if n == line {
                    format!("{text}\n")
                } else {
                    format!("l{n}\n")
                }
            })
            .collect()
    };
    std::fs::remove_file(p.join("old")).expect("drop old");
    std::fs::write(p.join("a"), edited(ours_line, "OURS")).expect("a");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours renames to a", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    std::fs::remove_file(p.join("old")).expect("drop old");
    std::fs::write(p.join("b"), edited(theirs_line, "THEIRS")).expect("b");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs renames to b", "--no-verify"], p),
        "theirs",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    repo
}

/// The blob id `ls-files -s` printed for one stage line.
fn stage_blob(line: &str) -> String {
    line.split_whitespace().nth(1).expect("blob id").to_string()
}

/// G1/G2/G10: rename/rename(1to2). Git runs ONE content merge and copies the
/// result into BOTH destinations, leaves the merge base unmerged under the
/// ORIGINAL name — `merge-ort.c:3057-3068` spells out that keeping it there is
/// deliberate — and reports its own wording. Measured on git 2.50.1
/// (`/Volumes/Data/tmp/mg06-git/r1to2b`): `1 old`, `2 a`, `3 b` with `a` and
/// `b` holding the SAME blob, and a working tree holding only `a` and `b`.
#[test]
fn merge_rename_conflict_1to2_keeps_both_destinations_and_drops_the_source() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = rename_1to2_repo(2, 3);
        let p = repo.path();
        let out = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            stdout.contains(
                "CONFLICT (rename/rename): old renamed to a in HEAD and to b in feature."
            ),
            "walk {env:?}: Git's rename/rename wording, verbatim: {stdout}"
        );

        // INTENTIONAL DEVIATION from Git, documented in `apply_renames`: the
        // source is resolved by REMOVAL. Git leaves it unmerged at stage 1 and
        // its own comment (`merge-ort.c:3057-3068`) calls that legacy; keeping
        // it in Libra would put the source outside the ordinary documented
        // `libra add <path>` / `libra rm <path>` flow because those commands
        // match through stage 0. Plumbing or an index rebuild can resolve the
        // shape, but would discard or bypass ordinary staged resolutions.
        let old_stages = index_stage_lines(p, "old");
        assert!(
            old_stages.len() == 1 && old_stages[0].contains(" 1\t"),
            "walk {env:?}: the source keeps stage 1: {old_stages:?}"
        );
        assert!(
            !p.join("old").exists(),
            "walk {env:?}: and no working-tree file is left at the source"
        );

        let a_stages = index_stage_lines(p, "a");
        let b_stages = index_stage_lines(p, "b");
        assert!(
            a_stages.len() == 1 && a_stages[0].contains(" 2\t"),
            "walk {env:?}: ours' destination is stage 2 alone: {a_stages:?}"
        );
        assert!(
            b_stages.len() == 1 && b_stages[0].contains(" 3\t"),
            "walk {env:?}: theirs' destination is stage 3 alone: {b_stages:?}"
        );
        assert_eq!(
            stage_blob(&a_stages[0]),
            stage_blob(&b_stages[0]),
            "walk {env:?}: ONE merge result is recorded at both destinations"
        );

        let merged = std::fs::read_to_string(p.join("a")).expect("a");
        assert_eq!(
            merged,
            std::fs::read_to_string(p.join("b")).expect("b"),
            "walk {env:?}: both working-tree files hold that same result"
        );
        assert!(
            merged.contains("OURS") && merged.contains("THEIRS"),
            "walk {env:?}: edits on different lines merge into it: {merged}"
        );
    }
}

/// G16: a rename-involved content merge widens Git's conflict markers by one
/// (`handle_content_merge` is called with `extra_marker_size = 1 + 2 *
/// call_depth`, `merge-ort.c:3027`) and labels them `<branch>:<path>` rather
/// than by branch alone. Measured on git 2.50.1
/// (`/Volumes/Data/tmp/mg06-git/r1to2c`, both sides editing line 2):
/// `<<<<<<<< HEAD:a` / `========` / `>>>>>>>> theirs:b`.
#[test]
fn merge_rename_conflict_1to2_marks_up_with_wide_labelled_markers() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = rename_1to2_repo(2, 2);
        let p = repo.path();
        merge_expecting_conflict(p, &["merge", "feature"], env);
        let merged = std::fs::read_to_string(p.join("a")).expect("a");
        // Compared as WHOLE LINES: an eight-character run contains a
        // seven-character one, so `contains` cannot tell the widened marker
        // from the ordinary one.
        let marker_line = |lead: char| -> String {
            merged
                .lines()
                .find(|line| line.starts_with(lead))
                .unwrap_or_else(|| panic!("walk {env:?}: no {lead} marker in {merged}"))
                .to_string()
        };
        assert_eq!(
            marker_line('<'),
            "<<<<<<<< HEAD:a",
            "walk {env:?}: eight characters, labelled <branch>:<path>: {merged}"
        );
        assert_eq!(
            marker_line('='),
            "========",
            "walk {env:?}: the separator is widened too: {merged}"
        );
        assert_eq!(
            marker_line('>'),
            ">>>>>>>> feature:b",
            "walk {env:?}: the other side is labelled by its own path: {merged}"
        );
        assert_eq!(
            merged,
            std::fs::read_to_string(p.join("b")).expect("b"),
            "walk {env:?}: the conflicted result is copied to both destinations"
        );
    }
}

/// G7/G8: rename/delete, in BOTH directions, for a PURE rename — Git keeps it
/// a conflict even though the content never changed, moving the merge base to
/// the NEW path's stage 1 and leaving the renaming side's content beside it
/// while the deleting side contributes no stage (`merge-ort.c:3202-3221`).
/// Measured on git 2.50.1: `/Volumes/Data/tmp/mg06-git/rdel2` gives `1 new` +
/// `2 new`, `rdel3` gives `1 new` + `3 new`, with the wording flipped.
#[test]
fn merge_rename_conflict_rename_delete_reports_git_wording_both_directions() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for ours_renames in [true, false] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
            commit_file(p, "old", &base, "base");
            assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
            let rename_here = |p: &Path| {
                std::fs::rename(p.join("old"), p.join("new")).expect("rename");
            };
            let delete_here = |p: &Path| {
                std::fs::remove_file(p.join("old")).expect("delete");
            };
            if ours_renames {
                rename_here(p);
            } else {
                delete_here(p);
            }
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
                "ours",
            );
            assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
            if ours_renames {
                delete_here(p);
            } else {
                rename_here(p);
            }
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], p),
                "theirs",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

            let out = merge_expecting_conflict(p, &["merge", "feature"], env);
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let (renamer, deleter) = if ours_renames {
                ("HEAD", "feature")
            } else {
                ("feature", "HEAD")
            };
            assert!(
                stdout.contains(&format!(
                    "CONFLICT (rename/delete): old renamed to new in {renamer}, but deleted in {deleter}."
                )),
                "walk {env:?} ours_renames={ours_renames}: Git's wording, verbatim: {stdout}"
            );
            let stages = index_stage_lines(p, "new");
            let side_stage = if ours_renames { " 2\t" } else { " 3\t" };
            let absent_stage = if ours_renames { " 3\t" } else { " 2\t" };
            assert!(
                stages.iter().any(|line| line.contains(" 1\t")),
                "walk {env:?} ours_renames={ours_renames}: the base follows the rename: {stages:?}"
            );
            assert!(
                stages.iter().any(|line| line.contains(side_stage)),
                "walk {env:?} ours_renames={ours_renames}: the renaming side keeps its content: {stages:?}"
            );
            assert!(
                !stages.iter().any(|line| line.contains(absent_stage)),
                "walk {env:?} ours_renames={ours_renames}: the deleting side has no stage: {stages:?}"
            );
            assert!(
                index_stage_lines(p, "old").is_empty(),
                "walk {env:?} ours_renames={ours_renames}: the source is resolved by removal"
            );
        }
    }
}

/// G5/G6: rename/add. `merge-ort.c` has NO `CONFLICT (rename/add)` string at
/// all — the collision branch (`:3137-3179`) merges the rename itself first,
/// parks that result at the renaming side's stage of the destination, leaves
/// the other side's add at its own stage, and records NO base there, so the
/// destination lands as a base-less add/add. Measured on git 2.50.1
/// (`/Volumes/Data/tmp/mg06-git/radd2`, where theirs ALSO edits the source):
/// stage 2 carries that edit, stage 3 is theirs' independent add.
#[test]
fn merge_rename_conflict_rename_add_carries_the_rename_merge_into_its_stage() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
        commit_file(p, "old", &base, "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        std::fs::rename(p.join("old"), p.join("new")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        // theirs edits the SOURCE and independently adds the destination.
        let edited: String = (1..=8)
            .map(|n| {
                if n == 4 {
                    "THEIRS\n".to_string()
                } else {
                    format!("l{n}\n")
                }
            })
            .collect();
        std::fs::write(p.join("old"), &edited).expect("old");
        std::fs::write(p.join("new"), "theirs own file\n").expect("new");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs edits and adds", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            !stdout.contains("rename/add"),
            "walk {env:?}: Git has no such conflict name: {stdout}"
        );
        let stages = index_stage_lines(p, "new");
        assert!(
            !stages.iter().any(|line| line.contains(" 1\t")),
            "walk {env:?}: a collision records no merge base: {stages:?}"
        );
        assert!(
            stages.iter().any(|line| line.contains(" 2\t"))
                && stages.iter().any(|line| line.contains(" 3\t")),
            "walk {env:?}: both sides are kept: {stages:?}"
        );
        // Stage 2 is the rename's own merge, so it carries THEIRS' edit of the
        // source even though ours only moved the file.
        let stage2 = stages
            .iter()
            .find(|line| line.contains(" 2\t"))
            .expect("stage 2");
        let out = run_libra_command(&["cat-file", "-p", &stage_blob(stage2)], p);
        assert_cli_success(&out, "cat-file");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("THEIRS"),
            "walk {env:?}: the rename carried the other side's edit to the new path"
        );
        assert!(
            index_stage_lines(p, "old").is_empty() && !p.join("old").exists(),
            "walk {env:?}: Git resolves the rename source by removal"
        );
    }
}

/// G15: the collision branch speaks up ONLY when the rename's OWN content
/// merge came out unclean — `merge-ort.c:3169-3178`. Measured on git 2.50.1
/// (`/Volumes/Data/tmp/mg06-git/rcoll`): both the collision line and the
/// destination's add/add are printed.
#[test]
fn merge_rename_conflict_collision_announces_when_the_rename_merge_is_dirty() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
        commit_file(p, "old", &base, "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        let edited = |text: &str| -> String {
            (1..=8)
                .map(|n| {
                    if n == 2 {
                        format!("{text}\n")
                    } else {
                        format!("l{n}\n")
                    }
                })
                .collect()
        };
        std::fs::remove_file(p.join("old")).expect("drop");
        std::fs::write(p.join("new"), edited("OURS")).expect("new");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames and edits", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::write(p.join("old"), edited("THEIRS")).expect("old");
        std::fs::write(p.join("new"), "theirs own file\n").expect("new");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs edits and adds", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            stdout.contains(
                "CONFLICT (rename involved in collision): rename of old -> new has content conflicts AND collides with another path; this may result in nested conflict markers."
            ),
            "walk {env:?}: Git's collision wording, verbatim: {stdout}"
        );
    }
}

/// G3/G4: rename/rename(2to1) — two DIFFERENT sources renamed onto one name.
/// Git treats each rename as its own collision (`merge-ort.c:3137-3179`), so
/// each side's stage at the destination holds that side's rename merged
/// against the other side's copy of ITS source, and no merge base is recorded.
/// Measured on git 2.50.1 (`/Volumes/Data/tmp/mg06-git/r2to1b`): stages 2 and
/// 3 only, each carrying the other side's edit of the matching source.
#[test]
fn merge_rename_conflict_2to1_merges_each_source_into_its_own_stage() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let body = |tag: &str| -> String { (1..=8).map(|n| format!("{tag}{n}\n")).collect() };
        let edited = |tag: &str, text: &str| -> String {
            (1..=8)
                .map(|n| {
                    if n == 3 {
                        format!("{text}\n")
                    } else {
                        format!("{tag}{n}\n")
                    }
                })
                .collect()
        };
        std::fs::write(p.join("o1"), body("a")).expect("o1");
        std::fs::write(p.join("o2"), body("b")).expect("o2");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "base",
        );
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        // ours: o1 -> new, and an edit to o2 (the source theirs will move).
        std::fs::rename(p.join("o1"), p.join("new")).expect("rename o1");
        std::fs::write(p.join("o2"), edited("b", "OURS")).expect("o2");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours moves o1", "--no-verify"], p),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        // theirs: o2 -> new, and an edit to o1 (the source ours moved).
        std::fs::rename(p.join("o2"), p.join("new")).expect("rename o2");
        std::fs::write(p.join("o1"), edited("a", "THEIRS")).expect("o1");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs moves o2", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

        let out = merge_expecting_conflict(p, &["merge", "feature"], env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            !stdout.contains("rename/rename"),
            "walk {env:?}: 2to1 is a collision, not Git's rename/rename line: {stdout}"
        );
        let stages = index_stage_lines(p, "new");
        assert!(
            !stages.iter().any(|line| line.contains(" 1\t")),
            "walk {env:?}: a collision records no merge base: {stages:?}"
        );
        let read_stage = |needle: &str| -> String {
            let line = stages
                .iter()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("walk {env:?}: stage {needle} missing: {stages:?}"));
            let out = run_libra_command(&["cat-file", "-p", &stage_blob(line)], p);
            assert_cli_success(&out, "cat-file");
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        assert!(
            read_stage(" 2\t").contains("THEIRS"),
            "walk {env:?}: ours' stage merged theirs' edit of o1 into the destination"
        );
        assert!(
            read_stage(" 3\t").contains("OURS"),
            "walk {env:?}: theirs' stage merged ours' edit of o2 into the destination"
        );
        assert!(
            index_stage_lines(p, "o1").is_empty() && index_stage_lines(p, "o2").is_empty(),
            "walk {env:?}: both sources are resolved by removal"
        );
    }
}

/// G14: rename/rename(1to1) is NOT a conflict. Both sides moving the same file
/// to the same name lets Git carry the merge base to that name
/// (`merge-ort.c:2991-3018`) and merge the two contents there normally — so
/// edits on different lines come out CLEAN. Before MG-06 Libra declined the
/// pair and the destination degraded to a base-less add/add, which turned a
/// clean merge into a conflict and lost the base. Measured on git 2.50.1
/// (`/Volumes/Data/tmp/mg06-git/r1to1`).
#[test]
fn merge_rename_conflict_1to1_merges_cleanly_with_the_base_carried_over() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for same_line in [false, true] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
            commit_file(p, "old", &base, "base");
            assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
            let edited = |line: usize, text: &str| -> String {
                (1..=8)
                    .map(|n| {
                        if n == line {
                            format!("{text}\n")
                        } else {
                            format!("l{n}\n")
                        }
                    })
                    .collect()
            };
            std::fs::remove_file(p.join("old")).expect("drop");
            std::fs::write(p.join("new"), edited(2, "OURS")).expect("new");
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "ours moves and edits", "--no-verify"], p),
                "ours",
            );
            assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
            std::fs::remove_file(p.join("old")).expect("drop");
            let their_line = if same_line { 2 } else { 6 };
            std::fs::write(p.join("new"), edited(their_line, "THEIRS")).expect("new");
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(
                    &["commit", "-m", "theirs moves and edits", "--no-verify"],
                    p,
                ),
                "theirs",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

            if same_line {
                // The base IS carried over, so this is an ordinary content
                // conflict at the new path — stage 1 proves the base arrived.
                merge_expecting_conflict(p, &["merge", "feature"], env);
                let stages = index_stage_lines(p, "new");
                assert!(
                    stages.iter().any(|line| line.contains(" 1\t")),
                    "walk {env:?}: the base followed the agreed rename: {stages:?}"
                );
                assert!(
                    stages.iter().any(|line| line.contains(" 2\t"))
                        && stages.iter().any(|line| line.contains(" 3\t")),
                    "walk {env:?}: both sides are staged: {stages:?}"
                );
            } else {
                let out = run_libra_command_with_stdin_and_env(&["merge", "feature"], p, "", env);
                assert_cli_success(&out, "walk {env:?}: an agreed rename merges cleanly");
                let merged = std::fs::read_to_string(p.join("new")).expect("new");
                assert!(
                    merged.contains("OURS") && merged.contains("THEIRS"),
                    "walk {env:?}: both edits survive on the shared destination: {merged}"
                );
                assert!(!p.join("old").exists(), "walk {env:?}: the source is gone");
            }
        }
    }
}

/// G12: `--abort` restores the pre-merge state for every rename shape — the
/// two destinations of a 1to2 go back to what each side had, the source
/// reappears where HEAD had it (nowhere: ours renamed it away), and no merge
/// state survives.
#[test]
fn merge_rename_conflict_abort_restores_the_pre_merge_state() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        // Codex R1 P2-4: every conflicting shape, not just 1to2.
        for (label, build, conflicts) in rename_shape_table() {
            if !conflicts {
                continue;
            }
            let repo = build();
            let p = repo.path();
            let head_before = run_libra_command(&["rev-parse", "HEAD"], p);
            assert_cli_success(&head_before, "rev-parse");
            merge_expecting_conflict(p, &["merge", "feature"], env);
            assert_cli_success(
                &run_libra_command_with_stdin_and_env(&["merge", "--abort"], p, "", env),
                "abort",
            );
            let left = unmerged_stage_lines(p);
            assert!(
                left.is_empty(),
                "walk {env:?} / {label}: no unmerged entry survives the abort: {left:?}"
            );
            let head_after = run_libra_command(&["rev-parse", "HEAD"], p);
            assert_cli_success(&head_after, "rev-parse");
            assert_eq!(
                head_before.stdout, head_after.stdout,
                "walk {env:?} / {label}: HEAD is back where it was"
            );
        }
        let repo = rename_1to2_repo(2, 3);
        let p = repo.path();
        let before = std::fs::read_to_string(p.join("a")).expect("a before");
        merge_expecting_conflict(p, &["merge", "feature"], env);
        assert_cli_success(
            &run_libra_command_with_stdin_and_env(&["merge", "--abort"], p, "", env),
            "abort",
        );
        assert_eq!(
            std::fs::read_to_string(p.join("a")).expect("a after"),
            before,
            "walk {env:?}: ours' destination is back to HEAD's content"
        );
        assert!(
            !p.join("b").exists(),
            "walk {env:?}: theirs' destination is gone again"
        );
        assert!(
            !p.join("old").exists(),
            "walk {env:?}: the source stays where HEAD had it — nowhere"
        );
        // `index_stage_lines` returns EVERY stage line for the path, stage 0
        // included — ours' own entry legitimately survives the abort.
        let a_stages = index_stage_lines(p, "a");
        assert!(
            a_stages.len() == 1 && a_stages[0].contains(" 0\t"),
            "walk {env:?}: ours' file is back as an ordinary entry: {a_stages:?}"
        );
        assert!(
            index_stage_lines(p, "b").is_empty() && index_stage_lines(p, "old").is_empty(),
            "walk {env:?}: nothing the merge introduced survives the abort"
        );
    }
}

/// G11: `--continue` finishes a rename conflict once the paths are staged —
/// including the source Git leaves unmerged under its old name, which has to
/// stop being unmerged before the merge can conclude.
#[test]
fn merge_rename_conflict_continue_finishes_the_1to2() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        // Codex R1 P2-4: every conflicting shape, not just 1to2.
        for (label, build, conflicts) in rename_shape_table() {
            if !conflicts {
                continue;
            }
            let repo = build();
            let p = repo.path();
            merge_expecting_conflict(p, &["merge", "feature"], env);
            // Every conflicted path of every shape exists on disk, so `add -A`
            // is the whole resolution — which is exactly why no shape may leave
            // an unmerged entry at a path that exists nowhere.
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            let out = run_libra_command_with_stdin_and_env(&["merge", "--continue"], p, "", env);
            assert_cli_success(&out, "walk {env:?} / {label}: the merge concludes");
            let left = unmerged_stage_lines(p);
            assert!(
                left.is_empty(),
                "walk {env:?} / {label}: nothing is left unmerged: {left:?}"
            );
            let parents = run_libra_command(&["cat-file", "-p", "HEAD"], p);
            assert_cli_success(&parents, "cat-file");
            assert_eq!(
                String::from_utf8_lossy(&parents.stdout)
                    .lines()
                    .filter(|line| line.starts_with("parent "))
                    .count(),
                2,
                "walk {env:?} / {label}: a two-parent merge commit was recorded"
            );
        }
        let repo = rename_1to2_repo(2, 3);
        let p = repo.path();
        merge_expecting_conflict(p, &["merge", "feature"], env);
        // Both destinations exist on disk, so staging them is the whole
        // resolution — which is exactly why the source must not be left
        // unmerged: nothing could stage a path that exists nowhere.
        assert_cli_success(
            &run_libra_command(&["add", "-A", "."], p),
            "stage the resolution",
        );
        let out = run_libra_command_with_stdin_and_env(&["merge", "--continue"], p, "", env);
        assert_cli_success(&out, "walk {env:?}: the merge concludes");
        assert!(
            index_stage_lines(p, "a")
                .iter()
                .all(|line| line.contains(" 0\t")),
            "walk {env:?}: nothing is left unmerged"
        );
        let log = run_libra_command(&["log", "--oneline", "-1"], p);
        assert_cli_success(&log, "log");
        assert!(
            !String::from_utf8_lossy(&log.stdout).is_empty(),
            "walk {env:?}: a merge commit was recorded"
        );
    }
}

/// G13: `--dry-run` names the conflict kinds without writing, and `--json`
/// keeps stdout machine-clean while doing so.
#[test]
fn merge_rename_conflict_dry_run_reports_the_kind_without_writing() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        // Every shape previews the verdict it would really reach, and writes
        // nothing doing it (Codex R1 P2-4: these gates used to test 1to2 only).
        for (label, build, conflicts) in rename_shape_table() {
            let repo = build();
            let p = repo.path();
            let head_before = run_libra_command(&["rev-parse", "HEAD"], p);
            assert_cli_success(&head_before, "rev-parse");
            let preview = run_libra_command_with_stdin_and_env(
                &["merge", "--dry-run", "--json", "feature"],
                p,
                "",
                env,
            );
            assert_eq!(
                preview.status.code(),
                Some(if conflicts { 1 } else { 0 }),
                "walk {env:?} / {label}: the preview reaches the real verdict"
            );
            let parsed = parse_json_stdout(&preview);
            assert_eq!(parsed["data"]["dry_run"], true, "{label}: {parsed}");
            if conflicts {
                assert_eq!(parsed["data"]["would_conflict"], true, "{label}: {parsed}");
                assert_eq!(
                    parsed["data"]["conflict_kinds"],
                    rename_matrix::expected_conflict_kinds(label),
                    "walk {env:?} / {label}: exact conflicted paths and kinds: {parsed}"
                );
            } else {
                // A clean preview carries NEITHER key — the documented frozen
                // schema, which this now pins for a shape that merges.
                assert!(
                    parsed["data"]["would_conflict"].is_null()
                        && parsed["data"]["conflict_kinds"].is_null(),
                    "{label}: a clean preview omits the conflict keys: {parsed}"
                );
            }
            // A preview writes nothing: HEAD, the index and the merge state
            // are all untouched.
            let head_after = run_libra_command(&["rev-parse", "HEAD"], p);
            assert_cli_success(&head_after, "rev-parse");
            assert_eq!(
                head_before.stdout, head_after.stdout,
                "{label}: a preview does not move HEAD"
            );
            assert!(
                unmerged_stage_lines(p).is_empty(),
                "{label}: a preview leaves no unmerged entry"
            );
        }
        let repo = rename_1to2_repo(2, 3);
        let p = repo.path();
        let before = std::fs::read_to_string(p.join("a")).expect("a before");
        let preview =
            run_libra_command_with_stdin_and_env(&["merge", "--dry-run", "feature"], p, "", env);
        assert_eq!(
            preview.status.code(),
            Some(1),
            "walk {env:?}: a would-conflict preview exits 1"
        );
        let stdout = String::from_utf8_lossy(&preview.stdout).to_string();
        assert!(
            stdout.contains(
                "CONFLICT (rename/rename): old renamed to a in HEAD and to b in feature."
            ),
            "walk {env:?}: the preview says what the merge would say: {stdout}"
        );
        assert!(
            stdout.contains("Would conflict in: a, b"),
            "walk {env:?}: both destinations are previewed: {stdout}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("a")).expect("a after"),
            before,
            "walk {env:?}: a preview writes nothing"
        );
        assert!(
            !p.join("b").exists(),
            "walk {env:?}: a preview creates no destination"
        );

        let json = run_libra_command_with_stdin_and_env(
            &["merge", "--dry-run", "--json", "feature"],
            p,
            "",
            env,
        );
        assert_eq!(json.status.code(), Some(1), "walk {env:?}: same verdict");
        let json_out = String::from_utf8_lossy(&json.stdout).to_string();
        assert!(
            !json_out.contains("CONFLICT (") && !json_out.contains("notice:"),
            "walk {env:?}: json stdout stays machine-clean: {json_out}"
        );
        let parsed = parse_json_stdout(&json);
        assert_eq!(parsed["data"]["dry_run"], true, "walk {env:?}: {parsed}");
        assert_eq!(
            parsed["data"]["would_conflict"], true,
            "walk {env:?}: {parsed}"
        );
        // The machine surface carries the kind too, not just the human line —
        // `rename-rename` is a NEW enum value and has to be pinned where
        // clients actually read it (Codex R1 P1-5).
        assert_eq!(
            parsed["data"]["conflict_kinds"],
            serde_json::json!([
                {"path": "a", "kind": "rename-rename"},
                {"path": "b", "kind": "rename-rename"},
            ]),
            "walk {env:?}: {parsed}"
        );
    }
}

/// G18: a collision whose rename merge is ALSO unclean produces NESTED markers
/// — the rename's own conflicted result becomes one side of the destination's
/// add/add, so the file carries an 8-character region inside a 7-character one.
/// That is the literal meaning of Git's warning "this may result in nested
/// conflict markers", which MG-06 quotes verbatim; measured on git 2.50.1 under
/// `merge.conflictStyle=diff3` (`/Volumes/Data/tmp/mg06-sweep.sh`):
///
/// ```text
/// <<<<<<< HEAD              (7, the outer add/add)
/// <<<<<<<< HEAD:new         (8, the rename's own merge)
/// |||||||| <ancestor>:old
/// ========
/// >>>>>>>> feature:old
/// ||||||| <ancestor>
/// =======
/// >>>>>>> feature
/// ```
///
/// Libra nests the same way, with two documented differences: it writes the
/// ancestor label as `base:<path>` (its own diff3 convention, where Git names
/// the ancestor commit), and the OUTER markers come out longer than Git's seven
/// — Libra additionally requires a marker to be longer than any marker-like run
/// in its inputs (`unambiguous_conflict_marker_length`, an extension MG-02
/// registered), and the nested eight-character run is such an input. Measured:
/// Git 7 outside / 8 inside, Libra 9 outside / 8 inside. The STRUCTURE — which
/// side carries which path, and the inner region sitting wholly inside the
/// outer one — is identical, and that is what this gate asserts.
#[test]
fn merge_rename_conflict_collision_nests_the_rename_merge_markers() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
        commit_file(p, "old", &base, "base");
        assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
        let edited = |text: &str| -> String {
            (1..=8)
                .map(|n| {
                    if n == 2 {
                        format!("{text}\n")
                    } else {
                        format!("l{n}\n")
                    }
                })
                .collect()
        };
        // ours renames AND edits; theirs edits the source differently AND adds
        // the destination — so the rename's own merge conflicts and then
        // collides.
        std::fs::remove_file(p.join("old")).expect("drop");
        std::fs::write(p.join("new"), edited("OURS")).expect("new");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "ours renames and edits", "--no-verify"],
                p,
            ),
            "ours",
        );
        assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        std::fs::write(p.join("old"), edited("THEIRS")).expect("edit source");
        std::fs::write(p.join("new"), "theirs own file\n").expect("add destination");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs edits and adds", "--no-verify"], p),
            "theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        let merge_base = merge_base_abbrev7(p, "main", "feature");
        assert_cli_success(
            &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
            "diff3",
        );

        merge_expecting_conflict(p, &["merge", "feature"], env);
        let body = std::fs::read_to_string(p.join("new")).expect("the conflicted destination");
        // The whole rename result, including every context line, belongs to
        // the outer ours arm. Exact bytes pin both complete diff3 regions:
        // matching open/base/separator/close widths, labels, and one outer
        // block. Git uses seven outside while the nested rename conflict stays
        // eight; the outer writer uses the user's target spelling (HF-04).
        let renamed = concat!(
            "l1\n",
            "<<<<<<<< HEAD:new\n",
            "OURS\n",
            "|||||||| base:old\n",
            "l2\n",
            "========\n",
            "THEIRS\n",
            ">>>>>>>> feature:old\n",
            "l3\nl4\nl5\nl6\nl7\nl8\n",
        );
        assert_eq!(
            body,
            format!(
                "<<<<<<< HEAD\n{renamed}||||||| {merge_base}\n=======\ntheirs own file\n>>>>>>> feature\n"
            ),
            "walk {env:?}: one complete outer add/add contains the complete rename conflict"
        );
    }
}

/// G17 (Codex R2 P2-1): `-X ours` / `-X theirs` reach the rename's OWN content
/// merge. Git maps the variant onto `ll_opts.variant` (`merge-ort.c:2129-2143`)
/// so the favoured side settles every hunk — while the PATH-level rename
/// conflict itself survives, because `-X` only settles content. Measured on
/// git 2.50.1: `git merge -X ours` on this shape prints
/// `CONFLICT (rename/rename)` and leaves the OURS line at both destinations.
///
/// This gate exists because the first attempt at the `-X` support passed the
/// user's configured (two-marker) conflict style to the favoured resolver,
/// which looks for `|||||||` — so `-X` on any text rename conflict died with
/// `LBR-IO-002 ... malformed conflict markers`, and no gate noticed.
#[test]
fn merge_rename_conflict_strategy_option_settles_the_rename_content_merge() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for (favor, expected) in [("ours", "OURS"), ("theirs", "THEIRS")] {
            // rename/rename(1to2) with BOTH sides editing the same line, so the
            // rename's own content merge really does conflict.
            let repo = rename_1to2_repo(2, 2);
            let p = repo.path();
            let out = merge_expecting_conflict(p, &["merge", "-X", favor, "feature"], env);
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            assert!(
                stdout.contains("CONFLICT (rename/rename):"),
                "walk {env:?} / -X {favor}: the path-level conflict survives `-X`: {stdout}"
            );
            for destination in ["a", "b"] {
                let body = std::fs::read_to_string(p.join(destination))
                    .unwrap_or_else(|_| panic!("walk {env:?} / -X {favor}: {destination}"));
                assert!(
                    body.contains(expected),
                    "walk {env:?} / -X {favor}: {destination} takes the favoured side: {body}"
                );
                assert!(
                    !body.contains("<<<<<<<") && !body.contains("|||||||"),
                    "walk {env:?} / -X {favor}: {destination} keeps no marker of any style: {body}"
                );
            }
        }

        // The collision branch runs the same content merge, so `-X` reaches it
        // too — and there `-X` settles the destination's add/add as well, so
        // the whole merge comes out CLEAN. Measured on git 2.50.1
        // (`/Volumes/Data/tmp/mg06-xc.sh`): `Merge made by the 'ort' strategy`,
        // no unmerged entries, and the blob ids asserted below are Git's own.
        for (favor, expected_blob) in [
            ("ours", "5088f08d9902bc42a1cbf78a7a40e4362f8c4e5f"),
            ("theirs", "0deff81a0a4001538d3f973b2cf8cf012b591f1c"),
        ] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
            commit_file(p, "old", &base, "base");
            assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
            std::fs::rename(p.join("old"), p.join("new")).expect("rename");
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
                "ours",
            );
            assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
            let edited: String = (1..=8)
                .map(|n| {
                    if n == 2 {
                        "THEIRS\n".to_string()
                    } else {
                        format!("l{n}\n")
                    }
                })
                .collect();
            std::fs::write(p.join("old"), &edited).expect("edit source");
            std::fs::write(p.join("new"), "theirs own file\n").expect("add destination");
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "theirs edits and adds", "--no-verify"], p),
                "theirs",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");

            let out = run_libra_command_with_stdin_and_env(
                &["merge", "-X", favor, "feature"],
                p,
                "",
                env,
            );
            assert_cli_success(
                &out,
                "walk {env:?} / -X {favor}: `-X` settles the collision outright, as Git's does",
            );
            let stages = index_stage_lines(p, "new");
            assert_eq!(
                stages.len(),
                1,
                "walk {env:?} / -X {favor}: nothing is left unmerged: {stages:?}"
            );
            assert!(
                stages[0].contains(" 0\t") && stages[0].contains(expected_blob),
                "walk {env:?} / -X {favor}: the result is Git's own blob: {stages:?}"
            );
        }
    }
}

/// Codex R1 P2-5: the virtual-ancestor fold runs MG-06's shapes too, and the
/// fold has no conflicts of its own — every shape has to settle as CONTENT
/// there. A criss-cross whose two merge bases disagree about a renamed file is
/// the case that exercises it: the fold must produce ONE ancestor both walks
/// then merge against identically, on the default (pruned) walk and the
/// flattening one alike.
#[test]
fn merge_rename_conflict_inside_the_fold_agrees_across_both_walks() {
    let mut results = Vec::new();
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "other.txt", "0\n", "root");
        assert_cli_success(&run_libra_command(&["branch", "root"], p), "root hub");
        let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
        commit_file(p, "old", &base, "base file");
        assert_cli_success(&run_libra_command(&["branch", "a"], p), "a");
        assert_cli_success(&run_libra_command(&["branch", "b"], p), "b");
        // a renames the file; b edits it in place — the two merge bases of the
        // criss-cross below therefore disagree about where it lives.
        assert_cli_success(&run_libra_command(&["checkout", "a"], p), "a");
        std::fs::rename(p.join("old"), p.join("moved")).expect("rename");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "a renames", "--no-verify"], p),
            "a",
        );
        assert_cli_success(&run_libra_command(&["checkout", "b"], p), "b");
        let edited: String = (1..=8)
            .map(|n| {
                if n == 7 {
                    "b edit\n".to_string()
                } else {
                    format!("l{n}\n")
                }
            })
            .collect();
        std::fs::write(p.join("old"), &edited).expect("edit");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "b edits", "--no-verify"], p),
            "b",
        );
        // Two tips, each merging both bases — the fold has two bases to settle.
        for (from, other, tip) in [("a", "b", "x"), ("b", "a", "y")] {
            assert_cli_success(&run_libra_command(&["checkout", "root"], p), "via root");
            assert_cli_success(&run_libra_command(&["checkout", from], p), "from");
            assert_cli_success(&run_libra_command(&["checkout", "-b", tip], p), "tip");
            let merged = run_libra_command_with_stdin_and_env(&["merge", other], p, "", env);
            assert_cli_success(&merged, "the criss-cross arm merges");
        }
        assert_cli_success(&run_libra_command(&["checkout", "x"], p), "x");
        let out = run_libra_command_with_stdin_and_env(
            &["merge", "--dry-run", "--json", "y"],
            p,
            "",
            env,
        );
        let mut parsed = parse_json_stdout(&out);
        let data = parsed["data"]
            .as_object_mut()
            .expect("the envelope carries a data object");
        data.remove("old_commit");
        data.remove("commit");
        results.push(parsed);
    }
    assert_eq!(
        results[0], results[1],
        "the fold's ancestor makes both walks reach the same verdict"
    );
}

/// Every shape, with whether the merge it produces CONFLICTS. `1to1 clean` is
/// the one that does not — MG-06 turned it from a degraded add/add into a real
/// three-way that merges. Drives the lifecycle gates (Codex R1 P2-4).
#[allow(clippy::type_complexity)]
fn rename_shape_table() -> Vec<(&'static str, Box<dyn Fn() -> tempfile::TempDir>, bool)> {
    vec![
        (
            "1to2 clean content",
            Box::new(|| rename_1to2_repo(2, 3)) as Box<dyn Fn() -> tempfile::TempDir>,
            true,
        ),
        (
            "1to2 conflicting content",
            Box::new(|| rename_1to2_repo(2, 2)),
            true,
        ),
        (
            "rename/delete, ours renames",
            Box::new(|| rename_delete_repo(true)),
            true,
        ),
        (
            "rename/delete, theirs renames",
            Box::new(|| rename_delete_repo(false)),
            true,
        ),
        ("rename/add", Box::new(rename_add_repo), true),
        ("2to1", Box::new(rename_matrix::rename_2to1_repo), true),
        ("1to1 clean", Box::new(|| rename_1to1_repo(2, 6)), false),
        (
            "1to1 conflicting",
            Box::new(|| rename_1to1_repo(2, 2)),
            true,
        ),
    ]
}

mod dir_rename;
mod rename_binary;
mod rename_fold;
mod rename_fold_binary;
mod rename_interactions;
mod rename_matrix;
mod rename_path_collisions;
mod squash;

/// Every unmerged stage line in the index, for the "nothing is left unmerged"
/// assertions the lifecycle gates share.
fn unmerged_stage_lines(p: &Path) -> Vec<String> {
    let out = run_libra_command(&["ls-files", "-s"], p);
    assert_cli_success(&out, "ls-files -s");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.contains(" 0\t"))
        .map(|line| line.to_string())
        .collect()
}

/// Every path-level rename shape MG-06 settles, as `(label, builder)`. Used by
/// the cross-engine parity case so each shape is compared field by field.
#[allow(clippy::type_complexity)]
fn rename_conflict_shapes() -> Vec<(&'static str, Box<dyn Fn() -> tempfile::TempDir>)> {
    vec![
        (
            "1to2 clean content",
            Box::new(|| rename_1to2_repo(2, 3)) as Box<dyn Fn() -> tempfile::TempDir>,
        ),
        (
            "1to2 conflicting content",
            Box::new(|| rename_1to2_repo(2, 2)),
        ),
        (
            "rename/delete, ours renames",
            Box::new(|| rename_delete_repo(true)),
        ),
        (
            "rename/delete, theirs renames",
            Box::new(|| rename_delete_repo(false)),
        ),
        ("rename/add", Box::new(rename_add_repo)),
        ("2to1", Box::new(rename_matrix::rename_2to1_repo)),
        ("1to1 clean", Box::new(|| rename_1to1_repo(2, 6))),
        ("1to1 conflicting", Box::new(|| rename_1to1_repo(2, 2))),
    ]
}

/// base `old`; one side renames it to `new` (pure rename), the other deletes it.
fn rename_delete_repo(ours_renames: bool) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
    commit_file(p, "old", &base, "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    let act = |p: &Path, rename: bool| {
        if rename {
            std::fs::rename(p.join("old"), p.join("new")).expect("rename");
        } else {
            std::fs::remove_file(p.join("old")).expect("delete");
        }
    };
    act(p, ours_renames);
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    act(p, !ours_renames);
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], p),
        "theirs",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    repo
}

/// base `old`; ours renames it to `new`, theirs independently ADDS `new`.
fn rename_add_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
    commit_file(p, "old", &base, "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    std::fs::rename(p.join("old"), p.join("new")).expect("rename");
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours renames", "--no-verify"], p),
        "ours",
    );
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
    commit_file(p, "new", "theirs own file\n", "theirs adds new");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    repo
}

/// base `old`; BOTH sides rename it to `new`, each editing the given line.
fn rename_1to1_repo(ours_line: usize, theirs_line: usize) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base: String = (1..=8).map(|n| format!("l{n}\n")).collect();
    commit_file(p, "old", &base, "base");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "feature");
    let edited = |line: usize, text: &str| -> String {
        (1..=8)
            .map(|n| {
                if n == line {
                    format!("{text}\n")
                } else {
                    format!("l{n}\n")
                }
            })
            .collect()
    };
    for (branch, line, text, message) in [
        ("main", ours_line, "OURS", "ours moves and edits"),
        ("feature", theirs_line, "THEIRS", "theirs moves and edits"),
    ] {
        if branch == "feature" {
            assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "feature");
        }
        std::fs::remove_file(p.join("old")).expect("drop");
        std::fs::write(p.join("new"), edited(line, text)).expect("new");
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", message, "--no-verify"], p),
            message,
        );
    }
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    repo
}

/// Both engines must reach the SAME verdict for every MG-06 shape — MG-04 set
/// this rule with `merge_df_conflict_is_identical_on_the_flat_walk`, and the
/// rename shapes need it more: the pruned walk decides each path on its own
/// and the rename pass then overrides those decisions, while the flattening
/// engine rewrites its maps before deciding anything. The `--dry-run` summary
/// is compared field by field, `files_changed` included.
#[test]
fn merge_rename_conflict_summaries_match_across_both_walks() {
    // Every MG-06 shape, not just 1to2 — Codex R1 P1-6 found the two engines
    // disagreeing on `files_changed` for rename/delete, which this had not
    // been wide enough to catch.
    for (label, build) in rename_conflict_shapes() {
        let mut summaries = Vec::new();
        for env in [
            &[][..],
            &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
        ] {
            let repo = build();
            let p = repo.path();
            let out = run_libra_command_with_stdin_and_env(
                &["merge", "--dry-run", "--json", "feature"],
                p,
                "",
                env,
            );
            // A would-conflict preview exits 1 and still prints its envelope.
            // Each iteration builds its OWN repository, so the commit ids
            // differ by construction — only the merge OUTCOME is comparable.
            let mut parsed = parse_json_stdout(&out);
            let data = parsed["data"]
                .as_object_mut()
                .expect("the envelope carries a data object");
            data.remove("old_commit");
            data.remove("commit");
            summaries.push(parsed);
        }
        assert_eq!(
            summaries[0], summaries[1],
            "{label}: the pruned walk and the flattening engine must agree"
        );
    }
}

/// M-LABEL L1–L4b, L7, L8a, L9a, L9b (#477 HF-04).
#[test]
fn test_merge_conflict_label_uses_target_spelling_matrix() {
    // L1 + L9a: branch spelling, then continue after resolve.
    {
        let repo = create_diverged_repo_for_conflict();
        let p = repo.path();
        let out = run_libra_command(&["merge", "feature"], p);
        assert_eq!(out.status.code(), Some(1), "L1 conflict");
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L1 read");
        assert!(
            body.contains("<<<<<<< HEAD\n") && body.contains(">>>>>>> feature\n"),
            "L1 user spelling: {body}"
        );
        std::fs::write(p.join("shared.txt"), "resolved\n").expect("L9a resolve");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "L9a add");
        assert_cli_success(
            &run_libra_command(&["merge", "--continue", "-m", "merged"], p),
            "L9a continue",
        );
        assert!(
            !p.join(".libra/merge-state.json").exists(),
            "L9a cleared merge state"
        );
    }

    // L2: refs/heads/feature
    {
        let repo = create_diverged_repo_for_conflict();
        let p = repo.path();
        let out = run_libra_command(&["merge", "refs/heads/feature"], p);
        assert_eq!(out.status.code(), Some(1), "L2 conflict");
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L2 read");
        assert!(
            body.contains(">>>>>>> refs/heads/feature\n"),
            "L2 refs spelling: {body}"
        );
    }

    // L3 / L4a / L4b: full hash and user-supplied prefixes.
    {
        let repo = create_diverged_repo_for_conflict();
        let p = repo.path();
        let full = rev_full(p, "feature");
        let short7: String = full.chars().take(7).collect();
        let short10: String = full.chars().take(10).collect();

        let out = run_libra_command(&["merge", &full], p);
        assert_eq!(out.status.code(), Some(1), "L3 conflict");
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L3 read");
        assert!(
            body.contains(&format!(">>>>>>> {full}\n")),
            "L3 full hash: {body}"
        );
        assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "L3 abort");

        let out = run_libra_command(&["merge", &short7], p);
        assert_eq!(out.status.code(), Some(1), "L4a conflict");
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L4a read");
        assert!(
            body.contains(&format!(">>>>>>> {short7}\n")),
            "L4a 7-char spelling: {body}"
        );
        assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "L4a abort");

        let out = run_libra_command(&["merge", &short10], p);
        assert_eq!(out.status.code(), Some(1), "L4b conflict");
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L4b read");
        assert!(
            body.contains(&format!(">>>>>>> {short10}\n")),
            "L4b 10-char spelling: {body}"
        );
    }

    // L7: add/add uses the same user spelling.
    {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(&run_libra_command(&["branch", "side"], p), "L7 branch");
        assert_cli_success(&run_libra_command(&["checkout", "side"], p), "L7 side");
        commit_file(p, "both.txt", "theirs\n", "side add");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "L7 main");
        commit_file(p, "both.txt", "ours\n", "main add");
        let out = run_libra_command(&["merge", "side"], p);
        assert_eq!(out.status.code(), Some(1), "L7 conflict");
        let body = std::fs::read_to_string(p.join("both.txt")).expect("L7 read");
        assert!(
            body.contains("<<<<<<< HEAD\n") && body.contains(">>>>>>> side\n"),
            "L7 add/add spelling: {body}"
        );
    }

    // L8a: diff3 ancestor is the merge-base abbrev7.
    {
        let repo = create_diverged_repo_for_conflict();
        let p = repo.path();
        let merge_base = merge_base_abbrev7(p, "main", "feature");
        assert_cli_success(
            &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
            "L8a style",
        );
        let out = run_libra_command(&["merge", "feature"], p);
        assert_eq!(out.status.code(), Some(1), "L8a conflict");
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L8a read");
        assert!(
            body.contains(&format!("||||||| {merge_base}\n")) && body.contains(">>>>>>> feature\n"),
            "L8a merge-base abbrev: {body}"
        );
    }

    // L9b: rerere records and replays regardless of the label form.
    {
        let repo = create_diverged_repo_for_conflict();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "rerere.enabled", "true"], p),
            "L9b enable rerere",
        );
        assert_eq!(
            run_libra_command(&["merge", "feature"], p).status.code(),
            Some(1),
            "L9b first conflict"
        );
        std::fs::write(p.join("shared.txt"), "resolved-rerere\n").expect("L9b resolve");
        assert_cli_success(&run_libra_command(&["rerere"], p), "L9b record");
        assert_cli_success(&run_libra_command(&["merge", "--abort"], p), "L9b abort");
        assert_eq!(
            run_libra_command(&["merge", "feature"], p).status.code(),
            Some(1),
            "L9b replay still reports conflict"
        );
        let body = std::fs::read_to_string(p.join("shared.txt")).expect("L9b replay");
        assert_eq!(body, "resolved-rerere\n", "L9b replayed resolution");
    }
}

/// FM-01 (M-MAT T7): a fast-forward merge materializes the incoming
/// executable entry with its execute bit.
#[cfg(unix)]
#[test]
fn test_merge_fast_forward_preserves_executable_bit() {
    use tempfile::tempdir;

    let repo = tempdir().expect("failed to create repository root");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    std::fs::write(repo_path.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command(&["add", "base.txt"], repo_path),
        "stage base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo_path),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], repo_path),
        "create feature branch",
    );
    let script = repo_path.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho run\n").expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_path),
        "stage script",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature", "--no-verify"], repo_path),
        "commit feature",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo_path),
        "switch to main",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], repo_path),
        "fast-forward merge",
    );
    assert_eq!(
        std::fs::symlink_metadata(&script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "fast-forward merge must materialize the execute bit"
    );
}

// ---------------------------------------------------------------------------
// issue #527: `-v` / `--verbose`.
// ---------------------------------------------------------------------------

/// `-v` / `--verbose` prints the merge diffstat (Git's strategy verbosity
/// renders the merge result), while `--no-stat` still suppresses it.
#[test]
fn merge_verbose_prints_the_diffstat() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    // A fast-forwardable side branch adding one file.
    super::assert_cli_success(
        &run_libra_command(&["branch", "side", "HEAD"], root),
        "create side",
    );
    super::assert_cli_success(
        &run_libra_command(&["checkout", "side"], root),
        "switch to side",
    );
    fs::write(root.join("side.txt"), "s\n").expect("write side.txt");
    super::assert_cli_success(&run_libra_command(&["add", "side.txt"], root), "stage side");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], root),
        "commit side",
    );
    super::assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "back to main",
    );

    // `-v` prints the diffstat.
    let short = run_libra_command(&["merge", "-v", "side"], root);
    super::assert_cli_success(&short, "merge -v");
    assert!(
        String::from_utf8_lossy(&short.stdout).contains("side.txt | 1 +"),
        "-v must print the diffstat: {}",
        String::from_utf8_lossy(&short.stdout)
    );

    // A second merge with `--verbose --no-stat` must suppress it again.
    super::assert_cli_success(
        &run_libra_command(&["branch", "side2", "HEAD"], root),
        "create side2",
    );
    super::assert_cli_success(
        &run_libra_command(&["checkout", "side2"], root),
        "switch to side2",
    );
    fs::write(root.join("side2.txt"), "s2\n").expect("write side2.txt");
    super::assert_cli_success(
        &run_libra_command(&["add", "side2.txt"], root),
        "stage side2",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "side2", "--no-verify"], root),
        "commit side2",
    );
    super::assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "back to main",
    );
    let suppressed = run_libra_command(&["merge", "--verbose", "--no-stat", "side2"], root);
    super::assert_cli_success(&suppressed, "merge --verbose --no-stat");
    assert!(
        !String::from_utf8_lossy(&suppressed.stdout).contains("side2.txt | 1 +"),
        "--no-stat must win over -v: {}",
        String::from_utf8_lossy(&suppressed.stdout)
    );
}

#[test]
fn i1062_merge_fast_forward_accepts_clean_representation_and_rejects_edits() {
    eol_merge_fast_forward_accepts_clean_representation_and_rejects_edits(false);
}

#[test]
fn i861_merge_fast_forward_accepts_clean_representation_and_rejects_edits() {
    eol_merge_fast_forward_accepts_clean_representation_and_rejects_edits(true);
}

fn eol_merge_fast_forward_accepts_clean_representation_and_rejects_edits(auto: bool) {
    use super::{
        add_test::{i1062_ok, i1062_run},
        status_test::i1062_fast_forward_scripts,
    };
    for dirty in [false, true] {
        let (temp, _tip) = if auto {
            super::status_test::i861_fast_forward_scripts()
        } else {
            i1062_fast_forward_scripts()
        };
        let repo = temp.path().join("repo");
        // Have `upstream` also modify `probe.ps1` so clean CRLF representation
        // permits fast-forward while a real local edit overlaps and blocks it.
        i1062_ok(&repo, &["switch", "upstream"]);
        std::fs::write(repo.join("probe.ps1"), b"one\ntwo\nthree\n").unwrap();
        i1062_ok(&repo, &["add", "probe.ps1"]);
        i1062_ok(&repo, &["commit", "--no-verify", "-m", "upstream probe"]);
        let tip = i1062_ok(&repo, &["rev-parse", "HEAD"]);
        i1062_ok(&repo, &["switch", "main"]);
        for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
            std::fs::write(repo.join(name), b"one\r\ntwo\r\n").unwrap();
        }
        if dirty {
            std::fs::write(repo.join("probe.ps1"), b"real change\r\n").unwrap();
        }
        let before = i1062_ok(&repo, &["rev-parse", "HEAD"]);
        let index = std::fs::read(repo.join(".libra/index")).unwrap();
        let bytes = std::fs::read(repo.join("probe.ps1")).unwrap();
        let output = i1062_run(&repo, &["merge", "--ff-only", "upstream"]);
        assert_eq!(output.status.success(), !dirty, "{output:?}");
        if dirty {
            assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), before);
            assert_eq!(std::fs::read(repo.join(".libra/index")).unwrap(), index);
            assert_eq!(std::fs::read(repo.join("probe.ps1")).unwrap(), bytes);
        } else {
            assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), tip);
            assert_eq!(
                std::fs::read(repo.join("upstream.txt")).unwrap(),
                b"upstream\n"
            );
        }
    }
}

/// MP-01 (#996): `--ff`, `--no-ff` and `--ff-only` are last-one-wins and a
/// command-line FF flag overrides `merge.ff`.
#[test]
fn ff_flags_last_one_wins() {
    struct Fixture {
        repo: tempfile::TempDir,
        /// First parent of the merge result: `B` on F-FF, `M` on F-DIV.
        ours: String,
        topic: String,
    }

    fn head(repo: &Path) -> String {
        let out = run_libra_command(&["rev-parse", "HEAD"], repo);
        assert_cli_success(&out, "rev-parse HEAD");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn current_branch(repo: &Path) -> String {
        let out = run_libra_command(&["branch", "--show-current"], repo);
        assert_cli_success(&out, "branch --show-current");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup() -> Fixture {
        let repo = tempfile::tempdir().expect("create repo root");
        let p = repo.path();
        init_repo_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "A U Thor"], p),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "author@example.com"], p),
            "config user.email",
        );
        assert_cli_success(
            &run_libra_command(&["config", "vault.signing", "false"], p),
            "disable vault signing",
        );
        fs::write(p.join("f"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "--no-gpg-sign", "-m", "B"], p),
            "commit B",
        );
        let base = head(p);
        assert_cli_success(&run_libra_command(&["tag", "B"], p), "tag B");
        let main = current_branch(p);
        assert_cli_success(&run_libra_command(&["branch", "topic"], p), "branch topic");
        assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
        fs::write(p.join("g"), "t1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "g"], p), "add g");
        assert_cli_success(
            &run_libra_command(&["commit", "--no-gpg-sign", "-m", "T"], p),
            "commit T",
        );
        let topic = head(p);
        assert_cli_success(&run_libra_command(&["tag", "T"], p), "tag T");
        assert_cli_success(&run_libra_command(&["switch", &main], p), "switch main");
        Fixture {
            repo,
            ours: base,
            topic,
        }
    }

    fn diverge(fixture: Fixture) -> Fixture {
        let p = fixture.repo.path();
        fs::write(p.join("h"), "m1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "h"], p), "add h");
        assert_cli_success(
            &run_libra_command(&["commit", "--no-gpg-sign", "-m", "M"], p),
            "commit M",
        );
        assert_cli_success(&run_libra_command(&["tag", "M"], p), "tag M");
        let m = head(p);
        let mut fixture = fixture;
        fixture.ours = m;
        fixture
    }

    fn assert_merge_commit(fixture: &Fixture, context: &str) {
        let p = fixture.repo.path();
        let out = run_libra_command(&["log", "-1", "--format=%P"], p);
        assert_cli_success(&out, context);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parents: Vec<&str> = stdout.split_whitespace().collect();
        assert_eq!(
            parents,
            vec![fixture.ours.as_str(), fixture.topic.as_str()],
            "{context}: parents"
        );
    }

    fn assert_fast_forward(fixture: &Fixture, context: &str) {
        assert_eq!(head(fixture.repo.path()), fixture.topic, "{context}: HEAD");
    }

    // AC1: last --no-ff creates a merge commit.
    let fixture = setup();
    let p = fixture.repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--ff-only", "--no-ff", "topic", "-m", "m"], p),
        "AC1 merge",
    );
    assert_merge_commit(&fixture, "AC1");

    // AC2: last --ff fast-forwards.
    let fixture = setup();
    let p = fixture.repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--ff", "topic"], p),
        "AC2 merge",
    );
    assert_fast_forward(&fixture, "AC2");

    // AC3: last --ff-only rejects a divergent merge.
    let fixture = diverge(setup());
    let p = fixture.repo.path();
    let out = run_libra_command(&["merge", "--no-ff", "--ff-only", "topic"], p);
    assert_eq!(out.status.code(), Some(128), "AC3 merge must fail");
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-002",
        "AC3 stderr: {stderr}"
    );

    // AC4: last --ff overrides the earlier flag and merge.ff=only.
    let fixture = diverge(setup());
    let p = fixture.repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.ff", "only"], p),
        "config merge.ff only",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--ff-only", "--ff", "topic", "-m", "m"], p),
        "AC4 merge",
    );
    assert_merge_commit(&fixture, "AC4");

    // AC5: last --ff-only fast-forwards.
    let fixture = setup();
    let p = fixture.repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--ff-only", "topic"], p),
        "AC5 merge",
    );
    assert_fast_forward(&fixture, "AC5");

    // AC6: last --no-ff creates a merge commit.
    let fixture = setup();
    let p = fixture.repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--ff", "--no-ff", "topic", "-m", "m"], p),
        "AC6 merge",
    );
    assert_merge_commit(&fixture, "AC6");

    // AC7: a single --no-ff overrides merge.ff=only.
    let fixture = setup();
    let p = fixture.repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.ff", "only"], p),
        "config merge.ff only",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "topic", "-m", "m"], p),
        "AC7 merge",
    );
    assert_merge_commit(&fixture, "AC7");
}

#[test]
fn no_commit_fast_forwards() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    create_branch_commit(root, "feature", "feature.txt", "feature\n");
    let feature = run_libra_command(&["rev-parse", "feature"], root);
    let feature = String::from_utf8_lossy(&feature.stdout).trim().to_string();
    let output = run_libra_command(&["merge", "--no-commit", "feature"], root);
    assert_cli_success(&output, "merge --no-commit fast-forward");
    assert_eq!(head_commit(root), feature);
    assert!(root.join("feature.txt").exists());
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert!(!String::from_utf8_lossy(&status.stdout).contains("UU"));
}

#[test]
fn strategy_with_strategy_option() {
    let cases: &[(&[&str], &str)] = &[
        (&["-s", "recursive", "-Xtheirs", "feature"], "FEATURE"),
        (&["-s", "ort", "-Xours", "feature"], "MAIN"),
        (
            &["--strategy=recursive", "-X", "theirs", "feature"],
            "FEATURE",
        ),
        (&["-s", "recursive", "-X", "ours", "feature"], "MAIN"),
    ];
    for (args, expected) in cases {
        let repo = create_diverged_repo_for_conflict();
        let root = repo.path();
        let mut full = vec!["merge"];
        full.extend_from_slice(args);
        full.extend_from_slice(&["-m", "merge"]);
        let output = run_libra_command(&full, root);
        assert_cli_success(&output, &format!("{args:?}"));
        let content = std::fs::read_to_string(root.join("shared.txt")).expect("shared.txt");
        assert!(content.contains(expected), "{args:?}: {content}");
        let parents = run_libra_command(&["log", "-1", "--format=%P"], root);
        assert_eq!(
            String::from_utf8_lossy(&parents.stdout)
                .split_whitespace()
                .count(),
            2,
            "{args:?} should create a merge commit"
        );
    }
}

#[test]
fn squash_no_ff_rejected_and_ff_only_allowed() {
    for args in [
        vec!["merge", "--squash", "--no-ff", "feature"],
        vec!["merge", "--no-ff", "--squash", "feature"],
    ] {
        let repo = create_committed_repo_via_cli();
        let root = repo.path();
        create_branch_commit(root, "feature", "feature.txt", "feature\n");
        let before = head_commit(root);
        let out = run_libra_command(&args, root);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("options '--squash' and '--no-ff.' cannot be used together"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(head_commit(root), before);
    }

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    create_branch_commit(root, "feature", "feature.txt", "feature\n");
    assert_cli_success(
        &run_libra_command(&["config", "merge.ff", "false"], root),
        "merge.ff=false",
    );
    let before = head_commit(root);
    let rejected = run_libra_command(&["merge", "--squash", "feature"], root);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("options '--squash' and '--no-ff.' cannot be used together")
    );
    assert_eq!(head_commit(root), before);

    let squash_repo = create_committed_repo_via_cli();
    let root = squash_repo.path();
    create_branch_commit(root, "feature", "feature.txt", "feature\n");
    let before = head_commit(root);
    let squash = run_libra_command(&["merge", "--squash", "--ff-only", "feature"], root);
    assert_cli_success(&squash, "squash ff-only");
    assert_eq!(head_commit(root), before);
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert!(String::from_utf8_lossy(&status.stdout).contains("feature.txt"));
}

#[test]
fn merge_autostash_rev_parse_pseudo_ref() {
    use std::fs;
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head = run_libra_command(&["rev-parse", "HEAD"], root);
    let oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let sidecar = root.join(".libra/merge-autostash.json");
    fs::write(&sidecar, format!("{{\"stash_commit\":\"{oid}\"}}")).unwrap();
    let out = run_libra_command(&["rev-parse", "MERGE_AUTOSTASH"], root);
    assert_cli_success(&out, "rev-parse MERGE_AUTOSTASH");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), oid);
    fs::remove_file(&sidecar).unwrap();
    let missing = run_libra_command(&["rev-parse", "MERGE_AUTOSTASH"], root);
    assert!(!missing.status.success());
}

#[test]
fn merge_autostash_applied_by_continue() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    std::fs::write(p.join("base.txt"), "local dirty\n").unwrap();
    let started = run_libra_command(&["merge", "--no-commit", "--autostash", "feature"], p);
    assert_cli_success(&started, "no-commit merge");
    assert!(p.join(".libra/merge-autostash.json").exists());
    let continued = run_libra_command(&["merge", "--continue", "-m", "done"], p);
    assert_cli_success(&continued, "merge --continue");
    assert!(String::from_utf8_lossy(&continued.stderr).contains("Applied autostash."));
    assert_eq!(commit_parents(p).len(), 2);
    let tree = run_libra_command(&["show", "--format=", "HEAD:base.txt"], p);
    assert_eq!(String::from_utf8_lossy(&tree.stdout), "base\n");
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "local dirty\n"
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
}

#[test]
fn merge_autostash_applied_by_commit() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    std::fs::write(p.join("base.txt"), "local dirty\n").unwrap();
    let diff_before = run_libra_command(&["diff"], p);
    assert_cli_success(&diff_before, "diff before");
    let started = run_libra_command(&["merge", "--no-commit", "--autostash", "feature"], p);
    assert_cli_success(&started, "no-commit merge");
    assert!(run_libra_command(&["stash", "list"], p).stdout.is_empty());
    let sidecar = std::fs::read_to_string(p.join(".libra/merge-autostash.json")).unwrap();
    assert!(sidecar.contains("stash_commit"));
    let continued = run_libra_command(&["commit", "-m", "done"], p);
    assert_cli_success(&continued, "commit merge");
    assert!(String::from_utf8_lossy(&continued.stderr).contains("Applied autostash."));
    assert_eq!(commit_parents(p).len(), 2);
    let tree = run_libra_command(&["show", "--format=", "HEAD:base.txt"], p);
    assert_eq!(String::from_utf8_lossy(&tree.stdout), "base\n");
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "local dirty\n"
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
}

#[test]
fn merge_autostash_abort_and_ff_squash() {
    let repo = create_diverged_repo_for_conflict();
    let p = repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    let conflicted = run_libra_command(&["merge", "--autostash", "feature"], p);
    assert_eq!(conflicted.status.code(), Some(1));
    assert!(
        !std::fs::read_to_string(p.join("shared.txt"))
            .unwrap()
            .contains("precious")
    );
    let aborted = run_libra_command(&["merge", "--abort"], p);
    assert_cli_success(&aborted, "abort");
    assert_eq!(
        std::fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "precious\n"
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
    assert_eq!(stash_list_len(p), 0);

    let ff_repo = create_committed_repo_via_cli();
    let p = ff_repo.path();
    std::fs::write(p.join("base.txt"), "local dirty\n").unwrap();
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "checkout");
    commit_file(p, "feature.txt", "feature\n", "feature");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back");
    let squashed = run_libra_command(&["merge", "--squash", "--autostash", "feature"], p);
    assert_cli_success(&squashed, "ff squash");
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "local dirty\n"
    );
    let files = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_eq!(String::from_utf8_lossy(&files.stdout).trim(), "feature.txt");
    assert!(!p.join(".libra/merge-autostash.json").exists());
}

fn create_overlap_autostash_conflict_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(
        p,
        "shared.txt",
        "top\nl1\nORIG\nl3\nbottom\n",
        "base shared",
    );
    commit_file(p, "overlap.txt", "orig\n", "base overlap");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    commit_file(
        p,
        "shared.txt",
        "top\nl1\nFEATURE\nl3\nbottom\n",
        "feature shared",
    );
    commit_file(p, "overlap.txt", "FEATURE\n", "feature overlap");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(
        p,
        "shared.txt",
        "top\nl1\nMAIN\nl3\nbottom\n",
        "main shared",
    );
    std::fs::write(p.join("overlap.txt"), "LOCAL\n").unwrap();
    repo
}

#[test]
fn merge_autostash_apply_conflict_stored() {
    let repo = create_overlap_autostash_conflict_repo();
    let p = repo.path();
    let started = run_libra_command(&["merge", "--no-commit", "--autostash", "feature"], p);
    assert_eq!(started.status.code(), Some(1));
    std::fs::write(p.join("shared.txt"), "top\nl1\nFEATURE\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
    let committed = run_libra_command(&["commit", "-m", "done"], p);
    assert_cli_success(&committed, "commit");
    assert!(
        String::from_utf8_lossy(&committed.stderr)
            .contains("Your local changes are stashed, however applying them")
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
    let stash = run_libra_command(&["stash", "show", "-p", "stash@{0}"], p);
    assert_cli_success(&stash, "stash show");
    assert!(String::from_utf8_lossy(&stash.stdout).contains("LOCAL"));

    let repo = create_overlap_autostash_conflict_repo();
    let p = repo.path();
    let started = run_libra_command(&["merge", "--no-commit", "--autostash", "feature"], p);
    assert_eq!(started.status.code(), Some(1));
    std::fs::write(p.join("shared.txt"), "top\nl1\nFEATURE\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
    let continued = run_libra_command(&["merge", "--continue", "-m", "done"], p);
    assert_cli_success(&continued, "continue");
    assert!(
        String::from_utf8_lossy(&continued.stderr)
            .contains("Your local changes are stashed, however applying them")
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
    let stash = run_libra_command(&["stash", "show", "-p", "stash@{0}"], p);
    assert_cli_success(&stash, "stash show");
    assert!(String::from_utf8_lossy(&stash.stdout).contains("LOCAL"));
}

fn create_signed_tip_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], p),
        "enable signing",
    );
    assert_cli_success(&run_libra_command(&["branch", "dev"], p), "branch dev");
    assert_cli_success(&run_libra_command(&["checkout", "dev"], p), "checkout dev");
    commit_file(p, "dev.txt", "dev\n", "signed dev");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    repo
}

#[test]
fn verify_signatures_good_line() {
    let repo = create_signed_tip_repo();
    let p = repo.path();
    let target = run_libra_command(&["rev-parse", "dev"], p);
    let oid = String::from_utf8_lossy(&target.stdout).trim().to_string();
    let merged = run_libra_command(&["merge", "--verify-signatures", "dev"], p);
    assert_cli_success(&merged, "verify merge");
    let line = format!("Commit {} has a good GPG signature by ", &oid[..7]);
    assert!(String::from_utf8_lossy(&merged.stdout).contains(&line));

    let quiet = create_signed_tip_repo();
    let out = run_libra_command(&["merge", "-q", "--verify-signatures", "dev"], quiet.path());
    assert_cli_success(&out, "quiet verify merge");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("good GPG signature"));

    let json = create_signed_tip_repo();
    let out = run_libra_command(
        &["--json", "merge", "--verify-signatures", "dev"],
        json.path(),
    );
    assert_cli_success(&out, "json verify merge");
    serde_json::from_str::<serde_json::Value>(String::from_utf8_lossy(&out.stdout).trim()).unwrap();

    let configured = create_signed_tip_repo();
    assert_cli_success(
        &run_libra_command(
            &["config", "merge.verifySignatures", "true"],
            configured.path(),
        ),
        "config verify",
    );
    let out = run_libra_command(&["merge", "dev"], configured.path());
    assert_cli_success(&out, "configured verify");
    assert!(String::from_utf8_lossy(&out.stdout).contains("has a good GPG signature by "));
}

#[test]
fn verify_signatures_min_trust_level() {
    for value in ["undefined", "never", "marginal", "fully", "ultimate"] {
        let repo = create_signed_tip_repo();
        assert_cli_success(
            &run_libra_command(&["config", "gpg.minTrustLevel", value], repo.path()),
            "config trust",
        );
        let merged = run_libra_command(&["merge", "--verify-signatures", "dev"], repo.path());
        assert_cli_success(&merged, value);
    }
    for value in ["UNDEFINED", "Never", "MARGINAL", "Fully", "ULTIMATE"] {
        let repo = create_signed_tip_repo();
        assert_cli_success(
            &run_libra_command(&["config", "gpg.minTrustLevel", value], repo.path()),
            "config trust case",
        );
        let merged = run_libra_command(&["merge", "--verify-signatures", "dev"], repo.path());
        assert_cli_success(&merged, value);
    }

    let repo = create_signed_tip_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "gpg.minTrustLevel", "bogus"], p),
        "config bogus",
    );
    let before = run_libra_command(&["rev-parse", "HEAD"], p);
    let rejected = run_libra_command(&["merge", "--verify-signatures", "dev"], p);
    assert_ne!(rejected.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("LBR-CLI-002"));
    let after = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_eq!(before.stdout, after.stdout);
}

#[test]
fn edit_failure_keeps_resumable_merge() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let failed = run_libra_command_with_env(
        &["merge", "--edit", "feature"],
        p,
        &[("GIT_EDITOR", "false")],
    );
    assert_ne!(failed.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&failed.stderr)
            .contains("Not committing merge; use 'libra commit' to complete the merge.")
    );
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        head.stdout
    );
    assert!(p.join(".libra/merge-state.json").exists());
    let index = run_libra_command(&["ls-files", "--stage"], p);
    assert!(String::from_utf8_lossy(&index.stdout).contains("feature.txt"));

    let committed = run_libra_command(&["commit", "--no-edit"], p);
    assert_cli_success(&committed, "commit after edit failure");
    assert_eq!(commit_parents(p).len(), 2);
    let tree = run_libra_command(&["ls-tree", "-r", "--name-only", "HEAD"], p);
    assert!(String::from_utf8_lossy(&tree.stdout).contains("feature.txt"));

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    let failed = run_libra_command_with_env(
        &["merge", "--edit", "feature"],
        p,
        &[("GIT_EDITOR", "false")],
    );
    assert_ne!(failed.status.code(), Some(0));
    let continued = run_libra_command(&["merge", "--continue", "-m", "done"], p);
    assert_cli_success(&continued, "continue after edit failure");
    assert_eq!(commit_parents(p).len(), 2);

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let failed = run_libra_command_with_env(
        &["merge", "--edit", "feature"],
        p,
        &[("GIT_EDITOR", "false")],
    );
    assert_ne!(failed.status.code(), Some(0));
    let aborted = run_libra_command(&["merge", "--abort"], p);
    assert_cli_success(&aborted, "abort after edit failure");
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        head.stdout
    );
    assert!(!p.join(".libra/merge-state.json").exists());
}

#[cfg(unix)]
#[test]
fn edit_spawn_failure_keeps_resumable_merge() {
    for env in [
        vec![("GIT_EDITOR", "/nonexistent/editor")],
        vec![("GIT_EDITOR", "true"), ("PATH", "")],
    ] {
        let repo = create_diverged_repo_clean();
        let p = repo.path();
        let head = run_libra_command(&["rev-parse", "HEAD"], p);
        let failed = run_libra_command_with_env(&["merge", "--edit", "feature"], p, &env);
        assert_ne!(failed.status.code(), Some(0), "{env:?}");
        assert!(
            String::from_utf8_lossy(&failed.stderr)
                .contains("Not committing merge; use 'libra commit' to complete the merge.")
        );
        assert_eq!(
            run_libra_command(&["rev-parse", "HEAD"], p).stdout,
            head.stdout
        );
        assert!(p.join(".libra/merge-state.json").exists());
        let committed = run_libra_command(&["commit", "--no-edit"], p);
        assert_cli_success(&committed, "commit after spawn failure");
        assert_eq!(commit_parents(p).len(), 2);
        let tree = run_libra_command(&["ls-tree", "-r", "--name-only", "HEAD"], p);
        assert!(String::from_utf8_lossy(&tree.stdout).contains("feature.txt"));
    }
}

#[test]
fn conflict_and_autostash_progress_on_stdout() {
    let repo = create_diverged_repo_for_conflict();
    let p = repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "unrelated.txt"], p), "add");
    let out = run_libra_command(&["merge", "--squash", "--autostash", "feature"], p);
    assert_ne!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .lines()
            .next()
            .unwrap()
            .starts_with("Created autostash: "),
        "{stdout}"
    );
    assert!(stdout.contains("Auto-merging shared.txt"), "{stdout}");
    assert!(
        stdout.contains("CONFLICT (content): Merge conflict in shared.txt"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "Squash commit -- not updating HEAD\nAutomatic merge failed; fix conflicts and then commit the result."
        ),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("Created autostash:"));
    assert!(!stderr.contains("CONFLICT (content):"));
    assert!(!stderr.contains("Applying autostash resulted in conflicts."));

    let repo = create_diverged_repo_for_conflict();
    let p = repo.path();
    let out = run_libra_command(&["--json", "merge", "feature"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// MP2-04 (#981 / t6422#10 / TC-1946): rename/add collision emits
/// `Auto-merging a`, `Auto-merging b`, `CONFLICT (add/add): Merge conflict in b`,
/// and `Automatic merge failed; ...` on stdout, plus clean `Auto-merging <path>`
/// on clean three-way merges across both incremental and flat tree walks.
#[test]
fn merge_rename_add_collision_emits_add_add_and_auto_merging() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base_a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        commit_file(p, "a", base_a, "O");
        assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");

        // HEAD (A): rename a -> b and prepend 0.
        std::fs::remove_file(p.join("a")).unwrap();
        std::fs::write(p.join("b"), format!("0\n{base_a}")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage A");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "A", "--no-verify"], p),
            "commit A",
        );

        // B: edit a (append 11) and add unrelated b.
        assert_cli_success(&run_libra_command(&["checkout", "B"], p), "checkout B");
        std::fs::write(p.join("a"), format!("{base_a}11\n")).unwrap();
        std::fs::write(p.join("b"), "different\ncontent\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage B");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "B", "--no-verify"], p),
            "commit B",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        let out =
            run_libra_command_with_stdin_and_env(&["merge", "-s", "recursive", "B^0"], p, "", env);
        assert_eq!(out.status.code(), Some(1), "walk {env:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Auto-merging a\nAuto-merging b\nCONFLICT (add/add): Merge conflict in b\nAutomatic merge failed; fix conflicts and then commit the result."),
            "walk {env:?}: unexpected stdout:\n{stdout}"
        );
        let ls_u = run_libra_command(&["ls-files", "-u"], p);
        assert_cli_success(&ls_u, "ls-files -u");
        let unmerged: Vec<&str> = String::from_utf8_lossy(&ls_u.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|_| "")
            .collect();
        assert_eq!(unmerged.len(), 2, "walk {env:?}: stages 2 and 3 for b only");
        assert!(!p.join("a").exists(), "walk {env:?}: a must be consumed");

        // Also verify clean three-way merge emits `Auto-merging <path>` on stdout,
        // while `--quiet` and `--json` stay clean.
        let clean_repo = create_committed_repo_via_cli();
        let cp = clean_repo.path();
        commit_file(cp, "shared.txt", base_a, "base");
        assert_cli_success(&run_libra_command(&["branch", "side"], cp), "branch side");
        commit_file(cp, "shared.txt", &format!("0\n{base_a}"), "main edit");
        assert_cli_success(&run_libra_command(&["checkout", "side"], cp), "co side");
        commit_file(cp, "shared.txt", &format!("{base_a}11\n"), "side edit");
        assert_cli_success(&run_libra_command(&["checkout", "main"], cp), "co main");
        let clean_out =
            run_libra_command_with_stdin_and_env(&["merge", "side", "--no-verify"], cp, "", env);
        assert_cli_success(&clean_out, "clean three-way merge");
        let clean_stdout = String::from_utf8_lossy(&clean_out.stdout);
        assert!(
            clean_stdout.contains("Auto-merging shared.txt\nMerge made by the 'ort' strategy."),
            "walk {env:?}: expected clean Auto-merging before strategy line:\n{clean_stdout}"
        );

        let json_repo = create_committed_repo_via_cli();
        let jp = json_repo.path();
        commit_file(jp, "shared.txt", base_a, "base");
        assert_cli_success(&run_libra_command(&["branch", "side"], jp), "branch side");
        commit_file(jp, "shared.txt", &format!("0\n{base_a}"), "main edit");
        assert_cli_success(&run_libra_command(&["checkout", "side"], jp), "co side");
        commit_file(jp, "shared.txt", &format!("{base_a}11\n"), "side edit");
        assert_cli_success(&run_libra_command(&["checkout", "main"], jp), "co main");
        let json_out = run_libra_command_with_stdin_and_env(
            &["--json", "merge", "side", "--no-verify"],
            jp,
            "",
            env,
        );
        assert_cli_success(&json_out, "json clean merge");
        let parsed = parse_json_stdout(&json_out);
        assert_eq!(parsed["ok"], true);
        assert!(
            !String::from_utf8_lossy(&json_out.stdout).contains("Auto-merging"),
            "json stdout must stay clean"
        );
    }
}

#[test]
fn merge_preserves_mtime_for_unchanged_paths() {
    for strategy in [&["-s", "recursive"][..], &[][..]] {
        let repo = build_diverged_repo_clean();
        let p = repo.path();
        let stamp =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::options()
            .write(true)
            .open(p.join("base.txt"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
        let mut args = vec!["merge"];
        args.extend_from_slice(strategy);
        args.push("feature");
        assert_cli_success(&run_libra_command(&args, p), "merge");
        assert_eq!(
            fs::metadata(p.join("base.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            stamp
        );
        assert!(p.join("feature.txt").exists());
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert!(
            status.stdout.is_empty(),
            "{}",
            String::from_utf8_lossy(&status.stdout)
        );
    }

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    fs::write(p.join("base.txt"), "local dirty\n").unwrap();
    let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_001);
    fs::File::options()
        .write(true)
        .open(p.join("base.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(stamp))
        .unwrap();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-commit", "feature"], p),
        "dirty merge",
    );
    assert_eq!(
        fs::read_to_string(p.join("base.txt")).unwrap(),
        "local dirty\n"
    );
    assert_eq!(
        fs::metadata(p.join("base.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        stamp
    );
}

#[test]
fn dirty_worktree_overlap_only() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    fs::write(p.join("base.txt"), "foo\nxyzzy\n").unwrap();
    let merged = run_libra_command(&["merge", "--no-commit", "feature"], p);
    assert_cli_success(&merged, "unrelated dirty merge");
    assert!(p.join(".libra/merge-state.json").exists());
    let staged = run_libra_command(&["show", ":feature.txt"], p);
    assert_eq!(String::from_utf8_lossy(&staged.stdout), "feature\n");
    assert_eq!(
        fs::read_to_string(p.join("base.txt")).unwrap(),
        "foo\nxyzzy\n"
    );
    let aborted = run_libra_command(&["merge", "--abort"], p);
    assert_cli_success(&aborted, "abort");
    assert_eq!(
        fs::read_to_string(p.join("base.txt")).unwrap(),
        "foo\nxyzzy\n"
    );
    assert_eq!(
        run_libra_command(&["status", "--porcelain"], p).stdout,
        b" M base.txt\n"
    );

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    fs::write(p.join("feature.txt"), "local\n").unwrap();
    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let rejected = run_libra_command(&["merge", "--no-commit", "feature"], p);
    assert_ne!(rejected.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("feature.txt"));
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        head.stdout
    );
    assert!(!p.join(".libra/merge-state.json").exists());
    assert_eq!(
        fs::read_to_string(p.join("feature.txt")).unwrap(),
        "local\n"
    );
}

fn create_resolve_fixture() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "a", "a0\n", "base a");
    commit_file(p, "f", "f0\n", "base f");
    assert_cli_success(&run_libra_command(&["branch", "C"], p), "branch C");
    assert_cli_success(&run_libra_command(&["branch", "D"], p), "branch D");
    assert_cli_success(&run_libra_command(&["checkout", "C"], p), "checkout C");
    commit_file(p, "f", "fC\n", "C");
    assert_cli_success(&run_libra_command(&["checkout", "D"], p), "checkout D");
    commit_file(p, "f", "fD\n", "D");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file(p, "m", "m\n", "M");
    repo
}

#[test]
fn resolve_trivial_in_index_diagnostics() {
    let repo = create_resolve_fixture();
    let p = repo.path();
    let out = run_libra_command(&["merge", "-s", "resolve", "C"], p);
    assert_cli_success(&out, "resolve trivial");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("Trying really trivial in-index merge...\nWonderful.\nIn-index merge\n"),
        "{stdout}"
    );
    assert_eq!(commit_parents(p).len(), 2);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["show", ":f"], p).stdout),
        "fC\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["show", ":m"], p).stdout),
        "m\n"
    );

    let repo = create_resolve_fixture();
    let p = repo.path();
    let quiet = run_libra_command(&["-q", "merge", "-s", "resolve", "C"], p);
    assert_cli_success(&quiet, "quiet resolve");
    assert!(quiet.stdout.is_empty());

    let repo = create_resolve_fixture();
    let p = repo.path();
    let json = run_libra_command(&["--json", "merge", "-s", "resolve", "C"], p);
    assert_cli_success(&json, "json resolve");
    serde_json::from_str::<serde_json::Value>(String::from_utf8_lossy(&json.stdout).trim())
        .unwrap();

    let repo = create_resolve_fixture();
    let p = repo.path();
    let default = run_libra_command(&["merge", "C"], p);
    assert_cli_success(&default, "default merge");
    assert!(!String::from_utf8_lossy(&default.stdout).contains("Trying really trivial"));

    let repo = create_resolve_fixture();
    let p = repo.path();
    commit_file(p, "f", "fM\n", "M2");
    let out = run_libra_command(&["merge", "-s", "resolve", "D"], p);
    assert_ne!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("Trying really trivial in-index merge...\nNope.\n"),
        "{stdout}"
    );
}

#[test]
fn octopus_explicit_strategy_selection() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "a", "a0\n", "base a");
    commit_file(p, "f", "f0\n", "base f");
    assert_cli_success(&run_libra_command(&["branch", "b1"], p), "b1");
    assert_cli_success(&run_libra_command(&["branch", "b2"], p), "b2");
    assert_cli_success(&run_libra_command(&["branch", "bad"], p), "bad");
    assert_cli_success(&run_libra_command(&["checkout", "b1"], p), "co b1");
    commit_file(p, "b1", "b1\n", "b1");
    assert_cli_success(&run_libra_command(&["checkout", "b2"], p), "co b2");
    commit_file(p, "b2", "b2\n", "b2");
    assert_cli_success(&run_libra_command(&["checkout", "bad"], p), "co bad");
    commit_file(p, "f", "fBAD\n", "bad");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "m", "m\n", "M");

    let multi = run_libra_command(&["merge", "-s", "octopus", "b1", "b2", "-m", "oct"], p);
    assert_cli_success(&multi, "multi octopus");
    assert_eq!(commit_parents(p).len(), 3);
    assert!(p.join("b1").exists() && p.join("b2").exists());

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "a", "a0\n", "base a");
    commit_file(p, "f", "f0\n", "base f");
    assert_cli_success(&run_libra_command(&["branch", "b1"], p), "b1");
    assert_cli_success(&run_libra_command(&["branch", "bad"], p), "bad");
    assert_cli_success(&run_libra_command(&["checkout", "b1"], p), "co b1");
    commit_file(p, "b1", "b1\n", "b1");
    assert_cli_success(&run_libra_command(&["checkout", "bad"], p), "co bad");
    commit_file(p, "f", "fBAD\n", "bad");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "m", "m\n", "M");
    let single = run_libra_command(&["merge", "-s", "octopus", "b1", "-m", "oct"], p);
    assert_cli_success(&single, "single octopus");
    assert_eq!(commit_parents(p).len(), 2);
    assert!(p.join("b1").exists());

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f", "f0\n", "base f");
    assert_cli_success(&run_libra_command(&["branch", "bad"], p), "branch bad");
    assert_cli_success(&run_libra_command(&["checkout", "bad"], p), "co bad");
    commit_file(p, "f", "fBAD\n", "bad");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    commit_file(p, "f", "fMAIN\n", "main edit");
    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let rejected = run_libra_command(&["merge", "-s", "octopus", "bad"], p);
    assert_ne!(rejected.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("Merge with strategy octopus failed.")
    );
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        head.stdout
    );
    assert!(!p.join(".libra/merge-state.json").exists());

    let no_commit = run_libra_command(&["merge", "--no-commit", "-s", "octopus", "bad"], p);
    assert_ne!(no_commit.status.code(), Some(0));
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        head.stdout
    );
    assert!(!p.join(".libra/merge-state.json").exists());

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "ff"], p), "branch ff");
    assert_cli_success(&run_libra_command(&["checkout", "ff"], p), "co ff");
    commit_file(p, "ff", "ff\n", "ff");
    let ff_oid = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    let fast = run_libra_command(&["merge", "--no-commit", "-s", "octopus", "ff"], p);
    assert_cli_success(&fast, "octopus ff");
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        ff_oid.stdout
    );
}

#[test]
fn dirty_staged_refusal_and_conflict_abort() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "foo", "foo\n", "initial foo");
    commit_file(p, "bar", "bar\n", "initial bar");
    commit_file(p, "baz", "baz\n", "initial baz");
    assert_cli_success(
        &run_libra_command(&["branch", "clean_branch"], p),
        "clean branch",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "conflict_branch"], p),
        "conflict branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "clean_branch"], p),
        "co clean",
    );
    commit_file(p, "bar", "bart\n", "clean edit");
    assert_cli_success(
        &run_libra_command(&["checkout", "conflict_branch"], p),
        "co conflict",
    );
    commit_file(p, "baz", "bazf\n", "conflict edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "baz", "bazz\n", "second baz");
    std::fs::write(p.join("foo"), "foo\nxyzzy\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "foo"], p), "stage unrelated");
    let before = run_libra_command(&["status", "--porcelain"], p);
    let out = run_libra_command(&["merge", "--no-commit", "clean_branch"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("Your local changes to the following files would be overwritten by merge:")
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("foo"));
    assert_eq!(
        run_libra_command(&["status", "--porcelain"], p).stdout,
        before.stdout
    );
}

#[test]
fn rename_1to2_binary_side_blobs() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join(".gitattributes"), "* binary\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", ".gitattributes"], p), "attr");
    let base: String = (1..=10).map(|n| format!("{n}\n")).collect();
    std::fs::write(p.join("orig"), &base).unwrap();
    assert_cli_success(&run_libra_command(&["add", "orig"], p), "orig");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "O", "--no-gpg-sign"], p),
        "commit O",
    );
    assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");
    assert_cli_success(&run_libra_command(&["checkout", "-b", "A"], p), "branch A");
    std::fs::remove_file(p.join("orig")).unwrap();
    let a: String = (1..=11).map(|n| format!("{n}\n")).collect();
    std::fs::write(p.join("orig-A"), &a).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-gpg-sign"], p),
        "commit A",
    );
    let a_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:orig-A"], p).stdout)
            .trim()
            .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "B"], p), "co B");
    std::fs::remove_file(p.join("orig")).unwrap();
    let b: String = std::iter::once(0)
        .chain(1..=10)
        .map(|n| format!("{n}\n"))
        .collect();
    std::fs::write(p.join("orig-B"), &b).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add B");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-gpg-sign"], p),
        "commit B",
    );
    let b_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:orig-B"], p).stdout)
            .trim()
            .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "A"], p), "back A");
    let out = run_libra_command(&["merge", "-s", "recursive", "B"], p);
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning: Cannot merge binary files: orig"),
        "{stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "orig-A"], p).stdout).trim(),
        a_oid
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "orig-B"], p).stdout).trim(),
        b_oid
    );
}

#[test]
fn rename_delete_keeps_plain_content() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (dir, content) in [("one", "stuff\n"), ("two", "other\n")] {
        std::fs::create_dir_all(p.join(dir)).unwrap();
        std::fs::write(p.join(dir).join("file"), content).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-gpg-sign"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "rename-one"], p),
        "branch one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "rename-two"], p),
        "branch two",
    );
    assert_cli_success(&run_libra_command(&["checkout", "rename-one"], p), "co one");
    std::fs::remove_dir_all(p.join("two")).unwrap();
    std::fs::create_dir_all(p.join("two")).unwrap();
    std::fs::rename(p.join("one/file"), p.join("two/file")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add one");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename one", "--no-gpg-sign"], p),
        "commit one",
    );
    assert_cli_success(&run_libra_command(&["checkout", "rename-two"], p), "co two");
    std::fs::remove_dir_all(p.join("one")).unwrap();
    std::fs::create_dir_all(p.join("one")).unwrap();
    std::fs::rename(p.join("two/file"), p.join("one/file")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename two", "--no-gpg-sign"], p),
        "commit two",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "rename-one"], p),
        "back one",
    );
    let out = run_libra_command(&["merge", "--strategy=recursive", "rename-two"], p);
    assert_ne!(out.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(p.join("one/file")).unwrap(),
        "other\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("two/file")).unwrap(),
        "stuff\n"
    );
    assert!(
        !std::fs::read_to_string(p.join("one/file"))
            .unwrap()
            .contains("<<<<<<<")
    );
    assert!(
        !std::fs::read_to_string(p.join("two/file"))
            .unwrap()
            .contains("<<<<<<<")
    );
}

#[test]
fn commit_flag_and_merge_options_commit() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-commit", "--commit", "feature", "-m", "m"],
            p,
        ),
        "last --commit wins",
    );
    assert_eq!(commit_parents(p).len(), 2);

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--commit", "--no-commit", "feature"], p),
        "last --no-commit wins",
    );
    assert!(p.join(".libra/merge-state.json").exists());
    assert_cli_success(
        &run_libra_command(&["commit", "--no-edit"], p),
        "commit pending",
    );
    assert_eq!(commit_parents(p).len(), 2);

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.mergeOptions",
                "--",
                "--no-commit",
            ],
            p,
        ),
        "config no-commit",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--commit", "feature", "-m", "m"], p),
        "cli commit overrides config",
    );
    assert_eq!(commit_parents(p).len(), 2);

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.mergeOptions",
                "--",
                "--no-commit --commit",
            ],
            p,
        ),
        "config last commit",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature", "-m", "m"], p),
        "config commit",
    );
    assert_eq!(commit_parents(p).len(), 2);

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.mergeOptions",
                "--",
                "--no-commit",
            ],
            p,
        ),
        "config no-commit only",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature", "-m", "m"], p),
        "config stop",
    );
    assert!(p.join(".libra/merge-state.json").exists());

    for args in [
        vec!["merge", "--squash", "--commit", "feature"],
        vec!["merge", "--commit", "--squash", "feature"],
    ] {
        let repo = create_diverged_repo_clean();
        let p = repo.path();
        let out = run_libra_command(&args, p);
        assert_ne!(out.status.code(), Some(0));
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("options '--squash' and '--commit.' cannot be used together")
        );
        assert!(!p.join(".libra/merge-state.json").exists());
    }

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.mergeOptions",
                "--",
                "--squash",
            ],
            p,
        ),
        "config squash",
    );
    let out = run_libra_command(&["merge", "--commit", "feature"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("options '--squash' and '--commit.' cannot be used together")
    );
}

#[test]
fn into_name_and_suppress_dest() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--into-name=other", "feature"], p),
        "into-name",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert!(String::from_utf8_lossy(&subject.stdout).contains("into other"));

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.suppressDest", "other"], p),
        "suppress other",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--into-name=other", "feature"], p),
        "suppressed",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert!(!String::from_utf8_lossy(&subject.stdout).contains("into other"));

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.suppressDest", "oth*"], p),
        "glob",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--into-name=other", "feature"], p),
        "glob suppressed",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert!(!String::from_utf8_lossy(&subject.stdout).contains("into other"));

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.suppressDest", "first"], p),
        "first",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "--add", "merge.suppressDest", "other"],
            p,
        ),
        "add other",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--into-name=other", "feature"], p),
        "multi suppressed",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert!(!String::from_utf8_lossy(&subject.stdout).contains("into other"));

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.suppressDest", "other"], p),
        "set then clear",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "--add", "merge.suppressDest", ""], p),
        "clear",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--into-name=other", "feature"], p),
        "cleared",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert!(String::from_utf8_lossy(&subject.stdout).contains("into other"));

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "merge",
                "--no-ff",
                "--into-name=other",
                "-m",
                "explicit",
                "feature",
            ],
            p,
        ),
        "explicit message",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert_eq!(String::from_utf8_lossy(&subject.stdout).trim(), "explicit");

    let repo = create_diverged_repo_clean();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["checkout", "--detach"], p), "detach");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--into-name=main", "feature"], p),
        "detached main suppressed",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert!(!String::from_utf8_lossy(&subject.stdout).contains("into main"));

    // MP-04 AC6 / MP2-09 AC3: multi-valued append-after-empty-clear
    // (foo, "", bar -> foo & main NOT suppressed, bar IS suppressed).
    for (dest, should_include_into) in [("foo", true), ("main", true), ("bar", false)] {
        let repo = create_diverged_repo_clean();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "set", "merge.suppressDest", "foo"], p),
            "set foo",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "--add", "merge.suppressDest", ""], p),
            "clear",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "--add", "merge.suppressDest", "bar"], p),
            "append bar",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "merge",
                    "--no-ff",
                    &format!("--into-name={dest}"),
                    "feature",
                ],
                p,
            ),
            "merge append-after-clear",
        );
        let subject = stdout_trimmed(&run_libra_command(&["log", "-1", "--format=%s"], p));
        let expected_suffix = format!("into {dest}");
        assert_eq!(
            subject.contains(&expected_suffix),
            should_include_into,
            "dest={dest} subject={subject:?}"
        );
    }

    // MP2-09 AC2: invalid --into-name fails closed with exit 129 & LBR-CLI-002 before mutation.
    for bad in ["", "   ", "bad\nname"] {
        let repo = create_diverged_repo_clean();
        let p = repo.path();
        let before = head_commit(p);
        let out = run_libra_command(
            &["merge", "--no-ff", &format!("--into-name={bad}"), "feature"],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "merge --into-name={bad:?} must exit 129: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
            "must report LBR-CLI-002: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            head_commit(p),
            before,
            "HEAD must not change on invalid --into-name"
        );
    }
}

#[test]
fn octopus_message_matches_fmt_merge_msg() {
    for (branches, expected) in [
        (vec!["b1", "b2"], "Merge branches 'b1' and 'b2'"),
        (vec!["b1", "b2", "b3"], "Merge branches 'b1', 'b2' and 'b3'"),
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "a", "a0\n", "base");
        for branch in ["b1", "b2", "b3"] {
            assert_cli_success(&run_libra_command(&["branch", branch], p), "branch");
        }
        for branch in ["b1", "b2", "b3"] {
            assert_cli_success(&run_libra_command(&["checkout", branch], p), "co");
            commit_file(p, &format!("{branch}.txt"), &format!("{branch}\n"), branch);
        }
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        commit_file(p, "m", "m\n", "M");
        let mut args = vec!["merge"];
        args.extend(branches.iter().copied());
        assert_cli_success(&run_libra_command(&args, p), "octopus");
        let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
        assert_eq!(String::from_utf8_lossy(&subject.stdout).trim(), expected);
    }

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "a", "a0\n", "base");
    for branch in ["b1", "b2"] {
        assert_cli_success(&run_libra_command(&["branch", branch], p), "branch");
    }
    for branch in ["b1", "b2"] {
        assert_cli_success(&run_libra_command(&["checkout", branch], p), "co");
        commit_file(p, &format!("{branch}.txt"), &format!("{branch}\n"), branch);
    }
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "m", "m\n", "M");
    assert_cli_success(
        &run_libra_command(&["merge", "--into-name=other", "b1", "b2"], p),
        "into-name octopus",
    );
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert_eq!(
        String::from_utf8_lossy(&subject.stdout).trim(),
        "Merge branches 'b1' and 'b2' into other"
    );

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "a", "a0\n", "base");
    for branch in ["b1", "b2"] {
        assert_cli_success(&run_libra_command(&["branch", branch], p), "branch");
    }
    for branch in ["b1", "b2"] {
        assert_cli_success(&run_libra_command(&["checkout", branch], p), "co");
        commit_file(p, &format!("{branch}.txt"), &format!("{branch}\n"), branch);
    }
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main for dev");
    assert_cli_success(&run_libra_command(&["checkout", "-b", "dev"], p), "dev");
    commit_file(p, "m", "m\n", "M");
    assert_cli_success(&run_libra_command(&["merge", "b1", "b2"], p), "dev octopus");
    let subject = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert_eq!(
        String::from_utf8_lossy(&subject.stdout).trim(),
        "Merge branches 'b1' and 'b2' into dev"
    );
}

#[test]
fn merge_autostash_clean_three_way_squash() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    std::fs::write(p.join("base.txt"), "local dirty\n").unwrap();
    let out = run_libra_command(&["merge", "--squash", "--autostash", "feature"], p);
    assert_cli_success(&out, "clean squash");
    assert!(p.join(".libra/merge-autostash.json").exists());
    assert!(run_libra_command(&["stash", "list"], p).stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "base\n"
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-edit", "--cleanup=whitespace"], p),
        "commit squash",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("base.txt")).unwrap(),
        "local dirty\n"
    );
    assert!(!p.join(".libra/merge-autostash.json").exists());
}

#[cfg(unix)]
#[test]
fn strategy_name_whitelist_and_not_found() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for bad in ["a/b", "a\\b", ".", "..", "", "é", "a b", "a@b"] {
        let out = run_libra_command(&["merge", "-s", bad, "HEAD"], p);
        assert_ne!(out.status.code(), Some(0), "{bad:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
            "{bad:?}"
        );
    }
    let missing = run_libra_command(&["merge", "-s", "nosuch", "HEAD"], p);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("Could not find merge strategy 'nosuch'.")
    );
    assert!(String::from_utf8_lossy(&missing.stderr).contains("LBR-CLI-002"));

    let bin = tempfile::tempdir().unwrap();
    let script = bin.path().join("git-merge-present");
    std::fs::write(&script, "#!/bin/sh\n").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let found = run_libra_command_with_env(
        &["merge", "-s", "present", "HEAD"],
        p,
        &[("PATH", bin.path().to_str().unwrap())],
    );
    assert_cli_success(&found, "external strategy executes");
}

#[cfg(unix)]
#[test]
fn external_strategy_chain_fallback() {
    use std::os::unix::fs::PermissionsExt as _;

    let make_diverged = || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "c0.c", "c0\n", "c0");
        assert_cli_success(&run_libra_command(&["branch", "c2"], p), "c2");
        commit_file(p, "c1.c", "c1\n", "c1");
        assert_cli_success(&run_libra_command(&["checkout", "c2"], p), "co c2");
        commit_file(p, "c1.c", "c1c1\n", "c2 edit c1");
        commit_file(p, "c2.c", "c2\n", "c2 add c2");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back main");
        repo
    };

    let bin = tempfile::tempdir().unwrap();
    let libra = env!("CARGO_BIN_EXE_libra");
    let fail2 = bin.path().join("git-merge-fail2");
    std::fs::write(&fail2, "#!/bin/sh\necho broken > c1.c\nexit 2\n").unwrap();
    std::fs::set_permissions(&fail2, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fail2b = bin.path().join("git-merge-fail2b");
    std::fs::write(&fail2b, "#!/bin/sh\nexit 2\n").unwrap();
    std::fs::set_permissions(&fail2b, std::fs::Permissions::from_mode(0o755)).unwrap();

    let custom = bin.path().join("git-merge-custom");
    std::fs::write(
        &custom,
        format!(
            "#!/bin/sh\nset -e\nhead=''\nfor a in \"$@\"; do head=\"$a\"; done\n{libra} read-tree --reset -u \"$head\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&custom, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. `-s fail2 -s ours`: external strategy returns exit 2 -> rewinds -> falls back to `ours`.
    let repo1 = make_diverged();
    let p1 = repo1.path();
    let out1 = run_libra_command_with_env(
        &["merge", "-s", "fail2", "-s", "ours", "c2"],
        p1,
        &[("PATH", &path)],
    );
    assert_cli_success(&out1, "-s fail2 -s ours fallback");
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        stdout1.contains("Trying merge strategy fail2...")
            && stdout1.contains("Rewinding the tree to pristine...")
            && stdout1.contains("Trying merge strategy ours..."),
        "expected fallback progress banner:\n{stdout1}"
    );
    assert_eq!(std::fs::read_to_string(p1.join("c1.c")).unwrap(), "c1\n");
    assert!(!p1.join("c2.c").exists());
    assert_eq!(commit_parents(p1).len(), 2);

    // 2. `-s recursive -s custom`: recursive conflicts on c1.c -> rewinds -> `custom` succeeds.
    let repo2 = make_diverged();
    let p2 = repo2.path();
    let out2 = run_libra_command_with_env(
        &["merge", "-s", "recursive", "-s", "custom", "c2"],
        p2,
        &[("PATH", &path)],
    );
    assert_cli_success(&out2, "-s recursive -s custom fallback");
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("Trying merge strategy recursive...")
            && stdout2.contains("Trying merge strategy custom..."),
        "stdout:\n{stdout2}"
    );
    assert_eq!(std::fs::read_to_string(p2.join("c1.c")).unwrap(), "c1c1\n");
    assert_eq!(std::fs::read_to_string(p2.join("c2.c")).unwrap(), "c2\n");
    assert_eq!(commit_parents(p2).len(), 2);

    // 3. `-s fail2 -s fail2b`: all strategies unhandled -> exit 2 + "No merge strategy handled the merge.".
    let repo3 = make_diverged();
    let p3 = repo3.path();
    let before3 = head_commit(p3);
    let out3 = run_libra_command_with_env(
        &["merge", "-s", "fail2", "-s", "fail2b", "c2"],
        p3,
        &[("PATH", &path)],
    );
    assert_eq!(out3.status.code(), Some(2), "{out3:?}");
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert!(
        stderr3.contains("No merge strategy handled the merge."),
        "stderr:\n{stderr3}"
    );
    assert_eq!(head_commit(p3), before3);
    assert_eq!(std::fs::read_to_string(p3.join("c1.c")).unwrap(), "c1\n");

    // 4. Missing strategy in chain still reports "Could not find merge strategy 'missing'.".
    let missing = run_libra_command_with_env(
        &["merge", "-s", "missing", "-s", "ours", "c2"],
        p3,
        &[("PATH", &path)],
    );
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("Could not find merge strategy 'missing'.")
    );
}

fn refusal_fixture(diverged: bool) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f", "base\n", "B f");
    commit_file(p, "a", "a0\n", "B a");
    assert_cli_success(&run_libra_command(&["branch", "topic"], p), "topic");
    assert_cli_success(&run_libra_command(&["checkout", "topic"], p), "co topic");
    commit_file(p, "f", "t1\n", "T f");
    commit_file(p, "n", "new\n", "T n");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    if diverged {
        commit_file(p, "m", "m\n", "M");
    }
    repo
}

#[test]
fn refusal_exit_codes_ff_1_three_way_2() {
    for (diverged, expected, args) in [
        (false, 1, vec!["merge", "topic"]),
        (true, 2, vec!["merge", "topic", "-m", "m"]),
    ] {
        let repo = refusal_fixture(diverged);
        let p = repo.path();
        std::fs::write(p.join("f"), "dirty\n").unwrap();
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"));
        std::fs::write(p.join("f"), "base\n").unwrap();
        std::fs::write(p.join("n"), "untracked\n").unwrap();
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"));
    }
}

#[test]
fn strategy_chain_fallback() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "a", "a0\n", "B a");
    commit_file(p, "f", "f0\n", "B f");
    assert_cli_success(&run_libra_command(&["branch", "C"], p), "C");
    assert_cli_success(&run_libra_command(&["checkout", "C"], p), "co C");
    commit_file(p, "f", "fC\n", "C f");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "m", "m\n", "M");
    std::fs::write(p.join("a"), "staged\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a"], p), "stage dirty");
    let out = run_libra_command(&["merge", "-s", "ort", "-s", "octopus", "C"], p);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Trying merge strategy ort...\nRewinding the tree to pristine...\nTrying merge strategy octopus...\n"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("No merge strategy handled the merge."));

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "base", "base\n", "B");
    assert_cli_success(&run_libra_command(&["branch", "b1"], p), "b1");
    assert_cli_success(&run_libra_command(&["checkout", "b1"], p), "co b1");
    commit_file(p, "x", "from b1\n", "b1 x");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "m", "m\n", "M");
    std::fs::write(p.join("x"), "untracked\n").unwrap();
    let out = run_libra_command(&["merge", "-s", "ort", "-s", "ours", "b1", "-m", "m"], p);
    assert_cli_success(&out, "ours handles after ort");
    assert_eq!(commit_parents(p).len(), 2);
}

#[test]
fn conflict_markers_carry_path_labels() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base: String = (1..=8).map(|n| format!("{n}\n")).collect();
    commit_file(p, "original_file", &base, "base");
    assert_cli_success(&run_libra_command(&["branch", "rename"], p), "branch");
    assert_cli_success(&run_libra_command(&["checkout", "rename"], p), "co");
    std::fs::write(p.join("original_file"), format!("{base}9\n")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "original_file"], p),
        "stage pre-rename edit",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "original_file", "renamed_file"], p),
        "mv",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename", "--no-gpg-sign"], p),
        "commit",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "original_file", &format!("{base}8.5\n"), "main");
    assert_cli_success(
        &run_libra_command(&["checkout", "rename"], p),
        "back rename",
    );
    let out = run_libra_command(&["merge", "-s", "recursive", "main^0"], p);
    assert_ne!(out.status.code(), Some(0));
    let body = std::fs::read_to_string(p.join("renamed_file")).unwrap();
    assert!(
        body.lines().any(|line| line == "<<<<<<< HEAD:renamed_file"),
        "{body}"
    );
    assert!(
        body.lines()
            .any(|line| line == ">>>>>>> main^0:original_file"),
        "{body}"
    );

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "p", "x\n", "p base");
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "side");
    commit_file(p, "p", "l\n", "main p");
    assert_cli_success(&run_libra_command(&["checkout", "side"], p), "co side");
    commit_file(p, "p", "r\n", "side p");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back main");
    let out = run_libra_command(&["merge", "side"], p);
    assert_ne!(out.status.code(), Some(0));
    let body = std::fs::read_to_string(p.join("p")).unwrap();
    assert!(body.lines().any(|line| line == "<<<<<<< HEAD"), "{body}");
    assert!(body.lines().any(|line| line == ">>>>>>> side"), "{body}");
}

#[test]
fn squash_msg_body_and_conflicts() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f", "base\n", "B");
    assert_cli_success(&run_libra_command(&["branch", "topic"], p), "topic");
    assert_cli_success(&run_libra_command(&["checkout", "topic"], p), "co topic");
    commit_file(p, "g", "t1\n", "topic one");
    commit_file(p, "f", "t2\n", "topic two");
    let t1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^"], p).stdout)
        .trim()
        .to_string();
    let t2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "h", "m\n", "M");
    assert_cli_success(
        &run_libra_command(&["merge", "--squash", "topic"], p),
        "clean squash",
    );
    let body = std::fs::read_to_string(p.join(".libra/SQUASH_MSG")).unwrap();
    assert!(
        body.starts_with("Squashed commit of the following:\n\n"),
        "{body}"
    );
    assert!(body.contains(&format!("commit {t2}")), "{body}");
    assert!(body.contains("Author: "), "{body}");
    assert!(body.contains("Date:   "), "{body}");
    assert!(body.contains("topic two"), "{body}");
    assert!(body.contains("topic one"), "{body}");
    assert!(body.find(&t2).unwrap() < body.find(&t1).unwrap(), "{body}");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-edit", "--cleanup=whitespace"], p),
        "commit",
    );
    assert!(!p.join(".libra/SQUASH_MSG").exists());

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "f", "base\n", "B");
    assert_cli_success(&run_libra_command(&["branch", "topic"], p), "topic2");
    assert_cli_success(&run_libra_command(&["checkout", "topic"], p), "co topic2");
    commit_file(p, "f", "topic\n", "topic edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main2");
    commit_file(p, "f", "main\n", "main edit");
    assert_cli_success(
        &run_libra_command(&["config", "core.commentChar", ";"], p),
        "comment char",
    );
    let out = run_libra_command(&["merge", "--squash", "topic"], p);
    assert_ne!(out.status.code(), Some(0));
    let body = std::fs::read_to_string(p.join(".libra/SQUASH_MSG")).unwrap();
    assert!(
        body.starts_with("Squashed commit of the following:\n\n"),
        "{body}"
    );
    assert!(body.contains("; Conflicts:"), "{body}");
    assert!(!body.contains("# Conflicts:"), "{body}");
    assert!(body.contains("f"), "{body}");
}

#[cfg(unix)]
#[test]
fn external_strategy_execution_contract() {
    use std::os::unix::fs::PermissionsExt as _;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "c0.c", "c0\n", "c0");
    assert_cli_success(&run_libra_command(&["branch", "c2"], p), "c2");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "c1.c", "c1\n", "c1");
    assert_cli_success(&run_libra_command(&["checkout", "c2"], p), "co c2");
    commit_file(p, "c2.c", "c2\n", "c2");
    let target = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back main");
    let bin = tempfile::tempdir().unwrap();
    let script = bin.path().join("git-merge-theirs");
    let libra = env!("CARGO_BIN_EXE_libra");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -e\nprintf '%s\\n' \"$@\" > '{}/args'\npwd > '{}/cwd'\n{libra} read-tree \"$4\"\necho ext > ext.txt\n{libra} add ext.txt\n{libra} write-tree > '{}/tree'\n",
            bin.path().display(),
            bin.path().display(),
            bin.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = run_libra_command_with_env(
        &["merge", "-s", "theirs", &target, "-m", "m"],
        p,
        &[("PATH", &path)],
    );
    assert_cli_success(&out, "external merge");
    let tree = std::fs::read_to_string(bin.path().join("tree")).unwrap();
    let head_tree = run_libra_command(&["rev-parse", "HEAD^{tree}"], p);
    assert_eq!(
        String::from_utf8_lossy(&head_tree.stdout).trim(),
        tree.trim()
    );
    assert_eq!(commit_parents(p).len(), 2);
    assert_eq!(
        std::fs::read_to_string(bin.path().join("cwd"))
            .unwrap()
            .trim(),
        p.canonicalize().unwrap().to_string_lossy()
    );
    let args = std::fs::read_to_string(bin.path().join("args")).unwrap();
    assert!(args.lines().any(|line| line == "HEAD"), "{args}");
    assert!(args.contains(&target), "{args}");
}

#[cfg(unix)]
#[test]
fn external_strategy_json_output_isolated() {
    use std::os::unix::fs::PermissionsExt as _;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "c0.c", "c0\n", "c0");
    assert_cli_success(&run_libra_command(&["branch", "c2"], p), "c2");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    commit_file(p, "c1.c", "c1\n", "c1");
    assert_cli_success(&run_libra_command(&["checkout", "c2"], p), "co c2");
    commit_file(p, "c2.c", "c2\n", "c2");
    let target = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back main");
    let bin = tempfile::tempdir().unwrap();
    let libra = env!("CARGO_BIN_EXE_libra");
    let script = bin.path().join("git-merge-noisy");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nset -e\necho NOISY-OUT\n>&2 echo NOISY-ERR\n{libra} read-tree \"$4\"\necho ext > ext.txt\n{libra} add ext.txt\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = run_libra_command_with_env(
        &["--json", "merge", "-s", "noisy", &target, "-m", "m"],
        p,
        &[("PATH", &path)],
    );
    assert_cli_success(&out, "json external merge");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("single JSON stdout");
    assert_eq!(value["command"], "merge");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("NOISY"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("NOISY"));
}

#[cfg(unix)]
#[test]
fn external_strategy_exit_codes() {
    use std::os::unix::fs::PermissionsExt as _;
    let make_repo = || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "c0.c", "c0\n", "c0");
        assert_cli_success(&run_libra_command(&["branch", "c2"], p), "c2");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
        commit_file(p, "c1.c", "c1\n", "c1");
        assert_cli_success(&run_libra_command(&["checkout", "c2"], p), "co c2");
        commit_file(p, "c2.c", "c2\n", "c2");
        let target = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back main");
        (repo, target)
    };
    let bin = tempfile::tempdir().unwrap();
    let libra = env!("CARGO_BIN_EXE_libra");
    for (name, code) in [("fail1", 1), ("fail2", 2)] {
        let script = bin.path().join(format!("git-merge-{name}"));
        std::fs::write(
            &script,
            format!("#!/bin/sh\nset -e\n{libra} read-tree \"$4\"\necho broken > c1.c\nrm c0.c\nexit {code}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let (repo, target) = make_repo();
    let p = repo.path();
    let out = run_libra_command_with_env(&["merge", "-s", "fail1", &target], p, &[("PATH", &path)]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(p.join(".libra/merge-state.json").exists());
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(p.join(".libra/merge-state.json")).unwrap())
            .unwrap();
    assert_eq!(state["external_strategy"], "fail1");
    assert!(state.get("strategy").is_none() || state["strategy"].is_null());
    let c2 = run_libra_command(&["show", ":c2.c"], p);
    assert_cli_success(&c2, "strategy result index kept");

    let (repo, target) = make_repo();
    let p = repo.path();
    let out = run_libra_command_with_env(&["merge", "-s", "fail2", &target], p, &[("PATH", &path)]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!p.join(".libra/merge-state.json").exists());
    assert_eq!(std::fs::read_to_string(p.join("c1.c")).unwrap(), "c1\n");
    assert!(p.join("c0.c").exists());
}

#[test]
fn rename_rename_df_conflict_materializes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "original", "stuff\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "first-rename"], p), "first");
    assert_cli_success(
        &run_libra_command(&["branch", "second-rename"], p),
        "second",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "first-rename"], p),
        "co first",
    );
    std::fs::create_dir_all(p.join("two")).unwrap();
    std::fs::write(p.join("two/file"), "").unwrap();
    std::fs::rename(p.join("original"), p.join("one")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add first");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "first", "--no-gpg-sign"], p),
        "commit first",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "second-rename"], p),
        "co second",
    );
    std::fs::create_dir_all(p.join("one")).unwrap();
    std::fs::write(p.join("one/file"), "").unwrap();
    std::fs::rename(p.join("original"), p.join("two")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add second");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-gpg-sign"], p),
        "commit second",
    );
    let second = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "first-rename"], p),
        "reset first",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "first-rename"], p),
        "back first",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "second-rename", &second], p),
        "restore second branch",
    );
    let out = run_libra_command(&["merge", "--strategy=recursive", "second-rename"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("LBR-IO-"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.lines().any(|line| line == "CONFLICT (file/directory): directory in the way of one from HEAD; moving it to one~HEAD instead."), "{stdout}");
    assert!(stdout.lines().any(|line| line == "CONFLICT (rename/rename): original renamed to one in HEAD and to two in second-rename."), "{stdout}");
    assert!(stdout.lines().any(|line| line == "CONFLICT (file/directory): directory in the way of two from second-rename; moving it to two~second-rename instead."), "{stdout}");
    let stages =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-u"], p).stdout).to_string();
    assert!(stages.contains("one~HEAD"), "{stages}");
    assert!(stages.contains("two~"), "{stages}");
    assert!(p.join("one/file").exists());
    assert!(p.join("two/file").exists());
    assert!(!p.join("original").exists());
}

// ============================================================================
// Issue #631 (I631-02): Vault signing decisions in `libra merge`
// ============================================================================

fn run_merge_vault_iso(
    args: &[&str],
    cwd: &Path,
    env_root: &Path,
    extra: &[(&str, &str)],
) -> std::process::Output {
    let home = env_root.join("home");
    let xdg = home.join(".config");
    let global_db = home.join("global.db");
    let system_db = home.join("system.db");
    let _ = std::fs::create_dir_all(&xdg);
    let home_s = home.to_string_lossy().into_owned();
    let xdg_s = xdg.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let mut env: Vec<(&str, &str)> = vec![
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &xdg_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
    ];
    env.extend_from_slice(extra);
    run_libra_command_with_env(args, cwd, &env)
}

fn init_merge_vault_repo(env_root: &Path) -> std::path::PathBuf {
    let repo = env_root.join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(
        &run_merge_vault_iso(&["init"], &repo, env_root, &[]),
        "init",
    );
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "user.name", "Vault Tester"],
            &repo,
            env_root,
            &[],
        ),
        "user.name",
    );
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "user.email", "vault@example.com"],
            &repo,
            env_root,
            &[],
        ),
        "user.email",
    );
    std::fs::write(repo.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_merge_vault_iso(&["add", "base.txt"], &repo, env_root, &[]),
        "add base",
    );
    assert_cli_success(
        &run_merge_vault_iso(&["commit", "-m", "base"], &repo, env_root, &[]),
        "commit base",
    );
    repo
}

fn create_side_branch_commit(repo: &Path, env_root: &Path, branch: &str, file: &str) {
    assert_cli_success(
        &run_merge_vault_iso(&["switch", "-c", branch, "main"], repo, env_root, &[]),
        "switch -c",
    );
    std::fs::write(repo.join(file), format!("{branch}\n")).expect("write side");
    assert_cli_success(
        &run_merge_vault_iso(&["add", file], repo, env_root, &[]),
        "add side",
    );
    assert_cli_success(
        &run_merge_vault_iso(
            &["commit", "--no-gpg-sign", "-m", branch],
            repo,
            env_root,
            &[],
        ),
        "commit side",
    );
    assert_cli_success(
        &run_merge_vault_iso(&["switch", "main"], repo, env_root, &[]),
        "switch main",
    );
}

fn merge_gpgsig_count(repo: &Path, env_root: &Path) -> usize {
    let out = run_merge_vault_iso(&["cat-file", "-p", "HEAD"], repo, env_root, &[]);
    assert_cli_success(&out, "cat-file -p HEAD");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("gpgsig "))
        .count()
}

fn merge_rev_list_count(repo: &Path, env_root: &Path) -> usize {
    let out = run_merge_vault_iso(&["rev-list", "--count", "HEAD"], repo, env_root, &[]);
    assert_cli_success(&out, "rev-list --count HEAD");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("parse count")
}

#[test]
fn vault_signing_precedence_and_signing() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_merge_vault_repo(env_root.path());

    // AC24-AC25: vault.signing=true + key => gpgsig=1
    create_side_branch_commit(&repo, env_root.path(), "b1", "b1.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    assert_cli_success(
        &run_merge_vault_iso(&["merge", "--no-ff", "b1"], &repo, env_root.path(), &[]),
        "merge b1",
    );
    assert_eq!(merge_gpgsig_count(&repo, env_root.path()), 1);

    // AC58: commit.gpgSign=false suppresses vault.signing=true
    create_side_branch_commit(&repo, env_root.path(), "b2", "b2.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "commit.gpgSign", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set commit.gpgSign false",
    );
    assert_cli_success(
        &run_merge_vault_iso(&["merge", "--no-ff", "b2"], &repo, env_root.path(), &[]),
        "merge b2",
    );
    assert_eq!(merge_gpgsig_count(&repo, env_root.path()), 0);

    // AC59: --no-gpg-sign suppresses vault.signing=true
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "unset", "commit.gpgSign"],
            &repo,
            env_root.path(),
            &[],
        ),
        "unset commit.gpgSign",
    );
    create_side_branch_commit(&repo, env_root.path(), "b3", "b3.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["merge", "--no-ff", "--no-gpg-sign", "b3"],
            &repo,
            env_root.path(),
            &[],
        ),
        "merge b3 --no-gpg-sign",
    );
    assert_eq!(merge_gpgsig_count(&repo, env_root.path()), 0);

    // AC60: -S overrides vault.signing=false
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "vault.signing", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing false",
    );
    create_side_branch_commit(&repo, env_root.path(), "b4", "b4.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["merge", "--no-ff", "-S", "b4"],
            &repo,
            env_root.path(),
            &[],
        ),
        "merge b4 -S",
    );
    assert_eq!(merge_gpgsig_count(&repo, env_root.path()), 1);

    // AC64: commit.gpgSign=true overrides vault.signing=false
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "commit.gpgSign", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set commit.gpgSign true",
    );
    create_side_branch_commit(&repo, env_root.path(), "b5", "b5.txt");
    assert_cli_success(
        &run_merge_vault_iso(&["merge", "--no-ff", "b5"], &repo, env_root.path(), &[]),
        "merge b5",
    );
    assert_eq!(merge_gpgsig_count(&repo, env_root.path()), 1);
}

#[test]
fn vault_signing_invalid_bool_reports_cli_code() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_merge_vault_repo(env_root.path());
    create_side_branch_commit(&repo, env_root.path(), "feat", "feat.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "vault.signing", "maybe"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing maybe",
    );
    let out = run_merge_vault_iso(&["merge", "--no-ff", "feat"], &repo, env_root.path(), &[]);
    assert!(!out.status.success(), "AC69 invalid bool must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "AC69 expected LBR-CLI-002:\n{stderr}"
    );
}

#[test]
fn vault_signing_missing_key_reports_auth_code() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_merge_vault_repo(env_root.path());
    create_side_branch_commit(&repo, env_root.path(), "feat", "feat.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    let keys_dir = env_root.path().join("home/.libra/vault-keys");
    let keys_off = env_root.path().join("home/.libra/vault-keys.off");
    std::fs::rename(&keys_dir, &keys_off).expect("move keys aside");

    let out = run_merge_vault_iso(&["merge", "--no-ff", "feat"], &repo, env_root.path(), &[]);
    assert!(!out.status.success(), "AC26/AC66 missing key must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("unseal"),
        "AC27: {stderr}"
    );
    assert!(
        stderr.contains("Error-Code: LBR-AUTH-001"),
        "AC66 expected LBR-AUTH-001:\n{stderr}"
    );
    std::fs::rename(&keys_off, &keys_dir).expect("restore keys");
}

#[test]
fn vault_signing_failure_leaves_commit_count_unchanged() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_merge_vault_repo(env_root.path());
    create_side_branch_commit(&repo, env_root.path(), "feat", "feat.txt");
    assert_cli_success(
        &run_merge_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    let head_before = String::from_utf8_lossy(
        &run_merge_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout,
    )
    .trim()
    .to_string();
    let count_before = merge_rev_list_count(&repo, env_root.path());
    let keys_dir = env_root.path().join("home/.libra/vault-keys");
    let keys_off = env_root.path().join("home/.libra/vault-keys.off");
    std::fs::rename(&keys_dir, &keys_off).expect("move keys aside");

    let out = run_merge_vault_iso(&["merge", "--no-ff", "feat"], &repo, env_root.path(), &[]);
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8_lossy(
            &run_merge_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout
        )
        .trim(),
        head_before,
        "AC28 HEAD must remain unchanged"
    );
    assert_eq!(
        merge_rev_list_count(&repo, env_root.path()),
        count_before,
        "AC78 commit count must remain unchanged"
    );
    std::fs::rename(&keys_off, &keys_dir).expect("restore keys");
}

// ============================================================================
// Issue #978 (I978-01): `branch.<name>.mergeOptions`
// Issue #984 (I984-01): `merge --no-squash` last-wins
// ============================================================================

fn init_ff_able_merge_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], p),
        "switch -c left",
    );
    std::fs::write(p.join("l.txt"), "left\n").expect("write l.txt");
    assert_cli_success(&run_libra_command(&["add", "l.txt"], p), "add l.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Left #1", "--no-verify"], p),
        "commit Left #1",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    repo
}

fn init_diverged_merge_repo() -> tempfile::TempDir {
    let repo = init_ff_able_merge_repo();
    let p = repo.path();
    std::fs::write(p.join("m.txt"), "main\n").expect("write m.txt");
    assert_cli_success(&run_libra_command(&["add", "m.txt"], p), "add m.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Main change", "--no-verify"], p),
        "commit Main change",
    );
    repo
}

fn head_parent_count(repo: &Path) -> usize {
    let out = run_libra_command(&["cat-file", "-p", "HEAD"], repo);
    assert_cli_success(&out, "cat-file -p HEAD");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("parent "))
        .count()
}

#[test]
fn merge_options_no_ff_creates_merge_commit() {
    let repo = init_ff_able_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--no-ff"], p),
        "set mergeOptions --no-ff",
    );
    assert_cli_success(&run_libra_command(&["merge", "left"], p), "merge left");
    assert_eq!(
        head_parent_count(p),
        2,
        "AC7 must create a 2-parent merge commit"
    );
}

#[test]
fn explicit_ff_overrides_merge_options() {
    let repo = init_ff_able_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--no-ff"], p),
        "set mergeOptions --no-ff",
    );
    let left = stdout_trimmed(&run_libra_command(&["rev-parse", "left"], p));
    assert_cli_success(
        &run_libra_command(&["merge", "--ff", "left"], p),
        "merge --ff left",
    );
    assert_eq!(head_commit(p), left, "AC8 explicit --ff must fast-forward");
}

#[test]
fn merge_options_squash_stages_only() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--squash"], p),
        "set mergeOptions --squash",
    );
    assert_cli_success(&run_libra_command(&["merge", "left"], p), "merge left");
    assert!(
        p.join(".libra/SQUASH_MSG").exists(),
        "AC9 SQUASH_MSG must exist"
    );
    let staged = stdout_trimmed(&run_libra_command(&["diff", "--staged", "--name-only"], p));
    assert_eq!(staged, "l.txt", "AC9 l.txt must be staged");
}

#[test]
fn merge_options_squash_keeps_head() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--squash"], p),
        "set mergeOptions --squash",
    );
    assert_cli_success(&run_libra_command(&["merge", "left"], p), "merge left");
    assert_eq!(
        head_commit(p),
        before,
        "AC10 HEAD must not advance on squash"
    );
}

#[test]
fn merge_options_log_limits_shortlog() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], p),
        "switch -c left",
    );
    for i in 1..=5 {
        let name = format!("f{i}.txt");
        std::fs::write(p.join(&name), format!("v{i}\n")).expect("write");
        assert_cli_success(&run_libra_command(&["add", &name], p), "add");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", &format!("Side commit {i}"), "--no-verify"],
                p,
            ),
            "commit",
        );
    }
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("m.txt"), "main\n").expect("write m");
    assert_cli_success(&run_libra_command(&["add", "m.txt"], p), "add m");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Main change", "--no-verify"], p),
        "commit main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--log=3"], p),
        "set mergeOptions --log=3",
    );
    assert_cli_success(&run_libra_command(&["merge", "left"], p), "merge left");
    let body = String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
        .to_string();
    let subject_hits = body.lines().filter(|l| l.contains("Side commit ")).count();
    assert_eq!(
        subject_hits, 3,
        "AC11 --log=3 must limit shortlog to 3 entries:\n{body}"
    );
}

#[test]
fn absent_merge_options_is_unchanged() {
    let repo = init_ff_able_merge_repo();
    let p = repo.path();
    let left = stdout_trimmed(&run_libra_command(&["rev-parse", "left"], p));
    assert_cli_success(&run_libra_command(&["merge", "left"], p), "merge left");
    assert_eq!(
        head_commit(p),
        left,
        "AC12 absent mergeOptions fast-forwards as before"
    );
}

#[test]
fn merge_options_unknown_token_fails_closed() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(
            &["config", "branch.main.mergeOptions", "--", "--bogus-flag"],
            p,
        ),
        "set bogus mergeOptions",
    );
    let out = run_libra_command(&["merge", "left"], p);
    assert!(
        !out.status.success(),
        "AC13 unknown mergeOptions token must fail closed"
    );
    assert_eq!(head_commit(p), before, "AC13 HEAD must remain unchanged");
}

#[test]
fn merge_options_unknown_token_names_key() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["config", "branch.main.mergeOptions", "--", "--bogus-flag"],
            p,
        ),
        "set bogus mergeOptions",
    );
    let out = run_libra_command(&["merge", "left"], p);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("branch.main.mergeOptions"),
        "AC14 stderr must name branch.main.mergeOptions:\n{stderr}"
    );
    assert!(
        stderr.contains("--bogus-flag"),
        "AC14 stderr must name offending token:\n{stderr}"
    );
}

#[test]
fn merge_ff_config_precedence_unchanged() {
    let repo = init_ff_able_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.ff", "false"], p),
        "set merge.ff false",
    );
    assert_cli_success(&run_libra_command(&["merge", "left"], p), "merge left");
    assert_eq!(
        head_parent_count(p),
        2,
        "AC15 merge.ff=false still creates a merge commit when mergeOptions is absent"
    );
}

#[test]
fn merge_options_conflicting_effective_args_fail_closed() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    let index_before = std::fs::read(p.join(".libra/index")).expect("index bytes");
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--squash"], p),
        "set mergeOptions --squash",
    );
    let out = run_libra_command(&["merge", "--no-commit", "left"], p);
    assert!(
        !out.status.success(),
        "AC18 configured --squash + explicit --no-commit must fail closed"
    );
    assert_eq!(head_commit(p), before, "AC18 HEAD must remain unchanged");
    assert_eq!(
        std::fs::read(p.join(".libra/index")).expect("index bytes"),
        index_before,
        "AC18 index must remain unchanged"
    );
}

#[test]
fn merge_options_stat_prints_diffstat_for_three_way_and_ff() {
    // TC-1795 / t7600#34: branch.main.mergeOptions=--stat must print diffstat
    // on both 3-way merges and fast-forward merges, matching `merge --stat`.
    let ref_repo = init_diverged_merge_repo();
    let ref_out = run_libra_command(&["merge", "--stat", "left"], ref_repo.path());
    assert_cli_success(&ref_out, "reference merge --stat");
    let ref_stdout = String::from_utf8_lossy(&ref_out.stdout);
    assert!(
        ref_stdout.contains("l.txt") && ref_stdout.contains("1 file changed"),
        "reference merge --stat must show diffstat:\n{ref_stdout}"
    );

    let cfg_repo = init_diverged_merge_repo();
    let p = cfg_repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--stat"], p),
        "set branch.main.mergeOptions --stat",
    );
    let out = run_libra_command(&["merge", "left"], p);
    assert_cli_success(&out, "3-way merge with mergeOptions=--stat");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("l.txt") && stdout.contains("1 file changed"),
        "TC-1795 3-way merge with mergeOptions=--stat must print diffstat:\n{stdout}"
    );

    let ff_repo = init_ff_able_merge_repo();
    let fp = ff_repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--stat"], fp),
        "set branch.main.mergeOptions --stat on FF repo",
    );
    let ff_out = run_libra_command(&["merge", "left"], fp);
    assert_cli_success(&ff_out, "FF merge with mergeOptions=--stat");
    let ff_stdout = String::from_utf8_lossy(&ff_out.stdout);
    assert!(
        ff_stdout.contains("l.txt") && ff_stdout.contains("1 file changed"),
        "TC-1795 fast-forward merge with mergeOptions=--stat must print diffstat:\n{ff_stdout}"
    );
}

#[test]
fn merge_options_no_stat_suppresses_diffstat_and_cli_overrides() {
    // TC-1796 / t7600#35: branch.main.mergeOptions=-n suppresses diffstat
    // (including when merge.stat=true); CLI --stat overrides config -n; CLI -n
    // overrides config --stat and config -v.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.stat", "true"], p),
        "set merge.stat true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "-n"], p),
        "set branch.main.mergeOptions -n",
    );
    let out = run_libra_command(&["merge", "left"], p);
    assert_cli_success(&out, "merge with merge.stat=true + mergeOptions=-n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("1 file changed") && !stdout.contains("l.txt |"),
        "mergeOptions=-n must suppress merge.stat=true diffstat:\n{stdout}"
    );

    // Explicit CLI --stat overrides branch.main.mergeOptions=-n.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "-n"], p),
        "set branch.main.mergeOptions -n",
    );
    let out = run_libra_command(&["merge", "--stat", "left"], p);
    assert_cli_success(&out, "merge --stat overrides mergeOptions=-n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("l.txt") && stdout.contains("1 file changed"),
        "CLI --stat must override mergeOptions=-n:\n{stdout}"
    );

    // Explicit CLI -n overrides branch.main.mergeOptions=--stat.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--stat"], p),
        "set branch.main.mergeOptions --stat",
    );
    let out = run_libra_command(&["merge", "-n", "left"], p);
    assert_cli_success(&out, "merge -n overrides mergeOptions=--stat");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("1 file changed") && !stdout.contains("l.txt |"),
        "CLI -n must override mergeOptions=--stat:\n{stdout}"
    );

    // Explicit CLI --no-stat overrides branch.main.mergeOptions=-v.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "-v"], p),
        "set branch.main.mergeOptions -v",
    );
    let out = run_libra_command(&["merge", "--no-stat", "left"], p);
    assert_cli_success(&out, "merge --no-stat overrides mergeOptions=-v");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("1 file changed") && !stdout.contains("l.txt |"),
        "CLI --no-stat must override mergeOptions=-v:\n{stdout}"
    );

    // branch.main.mergeOptions=-v alone prints diffstat.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "-v"], p),
        "set branch.main.mergeOptions -v",
    );
    let out = run_libra_command(&["merge", "left"], p);
    assert_cli_success(&out, "merge with mergeOptions=-v");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("l.txt") && stdout.contains("1 file changed"),
        "mergeOptions=-v must print diffstat:\n{stdout}"
    );
}

#[test]
fn merge_options_merge_stat_config_precedence() {
    // merge.stat=true prints diffstat when neither CLI nor mergeOptions sets stat.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.stat", "true"], p),
        "set merge.stat true",
    );
    let out = run_libra_command(&["merge", "left"], p);
    assert_cli_success(&out, "merge with merge.stat=true");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("l.txt") && stdout.contains("1 file changed"),
        "merge.stat=true must print diffstat:\n{stdout}"
    );

    // -c merge.stat=true works via cascaded config and CLI -n overrides it.
    let repo = init_ff_able_merge_repo();
    let p = repo.path();
    let out = run_libra_command(&["-c", "merge.stat=true", "merge", "left"], p);
    assert_cli_success(&out, "-c merge.stat=true FF merge");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("l.txt") && stdout.contains("1 file changed"),
        "-c merge.stat=true must print diffstat on FF merge:\n{stdout}"
    );

    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let out = run_libra_command(&["-c", "merge.stat=true", "merge", "-n", "left"], p);
    assert_cli_success(&out, "-c merge.stat=true merge -n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("1 file changed") && !stdout.contains("l.txt |"),
        "CLI -n must override -c merge.stat=true:\n{stdout}"
    );

    // Invalid merge.stat boolean fails closed.
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    let out = run_libra_command(&["-c", "merge.stat=sometimes", "merge", "left"], p);
    assert!(!out.status.success(), "invalid merge.stat must fail closed");
    assert_eq!(head_commit(p), before, "HEAD must remain unchanged");
}

#[test]
fn no_squash_creates_merge_commit() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["merge", "--no-squash", "-m", "merged", "left"], p),
        "merge --no-squash",
    );
    assert_ne!(head_commit(p), before, "I984 AC9 HEAD must advance");
    assert_eq!(
        head_parent_count(p),
        2,
        "I984 AC9 must create 2-parent merge commit"
    );
}

#[test]
fn no_squash_leaves_no_squash_msg() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-squash", "-m", "merged", "left"], p),
        "merge --no-squash",
    );
    assert!(
        !p.join(".libra/SQUASH_MSG").exists(),
        "I984 AC10 SQUASH_MSG must not exist"
    );
}

#[test]
fn squash_then_no_squash_commits() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(
            &["merge", "--squash", "--no-squash", "-m", "merged", "left"],
            p,
        ),
        "merge --squash --no-squash",
    );
    assert_ne!(head_commit(p), before);
    assert_eq!(
        head_parent_count(p),
        2,
        "I984 AC11 last-wins must create merge commit"
    );
}

#[test]
fn no_squash_then_squash_stages_only() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["merge", "--no-squash", "--squash", "left"], p),
        "merge --no-squash --squash",
    );
    assert_eq!(head_commit(p), before, "I984 AC12 HEAD must stay unchanged");
    assert!(
        p.join(".libra/SQUASH_MSG").exists(),
        "I984 AC12 SQUASH_MSG must exist"
    );
}

#[test]
fn squash_flag_behavior_unchanged() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["merge", "--squash", "left"], p),
        "merge --squash",
    );
    assert_eq!(head_commit(p), before, "I984 AC13 HEAD must stay unchanged");
    assert!(p.join(".libra/SQUASH_MSG").exists());
    let staged = stdout_trimmed(&run_libra_command(&["diff", "--staged", "--name-only"], p));
    assert_eq!(staged, "l.txt");
}

#[test]
fn no_squash_overrides_merge_options_squash() {
    let repo = init_diverged_merge_repo();
    let p = repo.path();
    let before = head_commit(p);
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.mergeOptions", "--", "--squash"], p),
        "set mergeOptions --squash",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-squash", "-m", "merged", "left"], p),
        "merge --no-squash overrides mergeOptions",
    );
    assert_ne!(head_commit(p), before, "I984 AC17 HEAD must advance");
    assert_eq!(
        head_parent_count(p),
        2,
        "I984 AC17 must create merge commit"
    );
    assert!(!p.join(".libra/SQUASH_MSG").exists());
}

// ── Issue #975 (I975-01): `libra fmt-merge-msg` integration tests ───────────

mod fmt_merge_msg_test {
    use tempfile::tempdir;

    use super::*;

    fn run_libra_env_stdin(
        args: &[&str],
        cwd: &std::path::Path,
        envs: &[(&str, &str)],
        stdin: Option<&str>,
    ) -> std::process::Output {
        match stdin {
            Some(body) => run_libra_command_with_stdin_and_env(args, cwd, body, envs),
            None => run_libra_command_with_env(args, cwd, envs),
        }
    }

    fn setup_left_branch_repo(commit_count: usize) -> (tempfile::TempDir, String) {
        let repo = tempfile::tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "A U Thor"], p),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "a@x"], p),
            "config user.email",
        );
        fs::write(p.join("f"), "base\n").expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "commit init",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "left"], p),
            "switch left",
        );
        for i in 1..=commit_count {
            fs::write(p.join("f"), format!("l{i}\n")).expect("write f");
            assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", &format!("Left #{i}"), "--no-verify"], p),
                "commit left",
            );
        }
        let tip = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        (repo, tip)
    }

    fn setup_multi_author_repo() -> (tempfile::TempDir, String) {
        let repo = tempfile::tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "A U Thor"], p),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "a@x"], p),
            "config user.email",
        );
        fs::write(p.join("f"), "base\n").expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "commit init",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "left"], p),
            "switch left",
        );
        for i in 1..=2 {
            fs::write(p.join("f"), format!("l{i}\n")).expect("write f");
            assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", &format!("Left #{i}"), "--no-verify"], p),
                "commit default author",
            );
        }
        let other_env = [
            ("GIT_AUTHOR_NAME", "Another Author"),
            ("GIT_AUTHOR_EMAIL", "b@x"),
            ("GIT_COMMITTER_NAME", "Another Committer"),
            ("GIT_COMMITTER_EMAIL", "c@x"),
        ];
        for i in 3..=5 {
            fs::write(p.join("f"), format!("l{i}\n")).expect("write f");
            assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
            let c = run_libra_env_stdin(
                &["commit", "-m", &format!("Left #{i}"), "--no-verify"],
                p,
                &other_env,
                None,
            );
            assert_cli_success(&c, "commit other author/committer");
        }
        let tip = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        (repo, tip)
    }

    #[test]
    fn help_describes_merge_message_and_examples() {
        let dir = tempdir().expect("tempdir");
        let out = run_libra_command(&["fmt-merge-msg", "--help"], dir.path());
        assert_cli_success(&out, "fmt-merge-msg --help");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.to_ascii_lowercase().contains("merge message"),
            "{text}"
        );
        assert!(text.contains("--into-name"), "{text}");
        assert!(text.contains("EXAMPLES:"), "{text}");
    }

    #[test]
    fn accepts_minimal_fetch_head() {
        let (repo, tip) = setup_left_branch_repo(1);
        let input = format!("{tip}\t\tbranch 'left' of .\n");
        let out = run_libra_command_with_stdin(&["fmt-merge-msg"], repo.path(), &input);
        assert_cli_success(&out, "fmt-merge-msg minimal");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "Merge branch 'left'\n"
        );
    }

    #[test]
    fn explicit_log_and_truncation_modes() {
        // 5 commits: --log=1, --log=3 (truncated), --log=5 (untruncated)
        let (repo, tip) = setup_left_branch_repo(5);
        let input = format!("{tip}\t\tbranch 'left' of .\n");

        let log1 = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=1"], repo.path(), &input);
        assert_cli_success(&log1, "--log=1");
        assert_eq!(
            String::from_utf8_lossy(&log1.stdout),
            "Merge branch 'left'\n\n* left: (5 commits)\n  Left #5\n  ...\n"
        );

        let log3 = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=3"], repo.path(), &input);
        assert_cli_success(&log3, "--log=3");
        assert_eq!(
            String::from_utf8_lossy(&log3.stdout),
            "Merge branch 'left'\n\n* left: (5 commits)\n  Left #5\n  Left #4\n  Left #3\n  ...\n"
        );

        let log5 = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], repo.path(), &input);
        assert_cli_success(&log5, "--log=5");
        assert_eq!(
            String::from_utf8_lossy(&log5.stdout),
            "Merge branch 'left'\n\n* left:\n  Left #5\n  Left #4\n  Left #3\n  Left #2\n  Left #1\n"
        );
    }

    #[test]
    fn bare_log_defaults_to_twenty_subjects() {
        let (repo, tip) = setup_left_branch_repo(25);
        let input = format!("{tip}\t\tbranch 'left' of .\n");
        let out = run_libra_command_with_stdin(&["fmt-merge-msg", "--log"], repo.path(), &input);
        assert_cli_success(&out, "fmt-merge-msg --log (25 commits)");
        let text = String::from_utf8_lossy(&out.stdout);
        let subject_lines = text.lines().filter(|l| l.starts_with("  Left #")).count();
        assert_eq!(subject_lines, 20, "{text}");
        assert!(text.lines().any(|l| l == "* left: (25 commits)"), "{text}");
        assert_eq!(text.lines().last(), Some("  ..."), "{text}");
    }

    #[test]
    fn no_log_and_log_zero_suppress_shortlog_and_statistics() {
        let (repo, tip) = setup_multi_author_repo();
        let input = format!("{tip}\t\tbranch 'left' of .\n");

        let no_log =
            run_libra_command_with_stdin(&["fmt-merge-msg", "--no-log"], repo.path(), &input);
        let log0 = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=0"], repo.path(), &input);
        assert_cli_success(&no_log, "--no-log");
        assert_cli_success(&log0, "--log=0");
        assert_eq!(no_log.stdout, log0.stdout);
        assert_eq!(
            String::from_utf8_lossy(&no_log.stdout),
            "Merge branch 'left'\n"
        );
    }

    #[test]
    fn into_name_and_file_options() {
        let (repo, tip) = setup_left_branch_repo(1);
        let input = format!("{tip}\t\tbranch 'left' of .\n");
        let fh_path = repo.path().join("FH");
        fs::write(&fh_path, &input).expect("write FH");

        let into = run_libra_command_with_stdin(
            &["fmt-merge-msg", "--into-name=topic"],
            repo.path(),
            &input,
        );
        assert_cli_success(&into, "--into-name=topic");
        assert_eq!(
            String::from_utf8_lossy(&into.stdout),
            "Merge branch 'left' into topic\n"
        );

        let stdin_out =
            run_libra_command_with_stdin(&["fmt-merge-msg", "--log"], repo.path(), &input);
        let short_f = run_libra_command(&["fmt-merge-msg", "--log", "-F", "FH"], repo.path());
        let long_f = run_libra_command(&["fmt-merge-msg", "--log", "--file=FH"], repo.path());
        assert_cli_success(&stdin_out, "stdin");
        assert_cli_success(&short_f, "-F");
        assert_cli_success(&long_f, "--file=");
        assert_eq!(short_f.stdout, stdin_out.stdout);
        assert_eq!(long_f.stdout, short_f.stdout);
    }

    #[test]
    fn multi_author_statistics_and_comment_char() {
        let (repo, tip) = setup_multi_author_repo();
        let input = format!("{tip}\t\tbranch 'left' of .\n");

        // Exact byte-for-byte match with V11 / TC-1800.
        let out = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], repo.path(), &input);
        assert_cli_success(&out, "multi-author --log=5");
        let expected = "\
Merge branch 'left'

# By Another Author (3) and A U Thor (2)
# Via Another Committer
* left:
  Left #5
  Left #4
  Left #3
  Left #2
  Left #1
";
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

        // core.commentChar='x' replaces By/Via prefix while preserving `* left:` (TC-1798).
        assert_cli_success(
            &run_libra_command(&["config", "core.commentChar", "x"], repo.path()),
            "set core.commentChar",
        );
        let custom =
            run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], repo.path(), &input);
        assert_cli_success(&custom, "commentChar=x");
        let custom_text = String::from_utf8_lossy(&custom.stdout);
        assert!(
            custom_text.contains("\nx By Another Author (3) and A U Thor (2)\n"),
            "{custom_text}"
        );
        assert!(
            custom_text.contains("\nx Via Another Committer\n"),
            "{custom_text}"
        );
        assert!(custom_text.contains("\n* left:\n"), "{custom_text}");
    }

    #[test]
    fn author_grouping_sorted_by_commit_count_desc_even_when_latest_has_fewer() {
        let repo = tempfile::tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "A U Thor"], p),
            "name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "a@x"], p),
            "email",
        );
        fs::write(p.join("f"), "base\n").expect("write");
        assert_cli_success(&run_libra_command(&["add", "f"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "init",
        );
        assert_cli_success(&run_libra_command(&["switch", "-c", "left"], p), "switch");
        let author_b = [
            ("GIT_AUTHOR_NAME", "Another Author"),
            ("GIT_AUTHOR_EMAIL", "b@x"),
        ];
        for i in 1..=2 {
            fs::write(p.join("f"), format!("b{i}\n")).expect("write");
            assert_cli_success(&run_libra_command(&["add", "f"], p), "add");
            assert_cli_success(
                &run_libra_env_stdin(
                    &["commit", "-m", &format!("Left #{i}"), "--no-verify"],
                    p,
                    &author_b,
                    None,
                ),
                "commit B",
            );
        }
        // Latest commit is by A U Thor (only 1 commit), while Another Author has 2.
        fs::write(p.join("f"), "a3\n").expect("write");
        assert_cli_success(&run_libra_command(&["add", "f"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "Left #3", "--no-verify"], p),
            "commit A",
        );
        let tip = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

        let input = format!("{tip}\t\tbranch 'left' of .\n");
        let out = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], p, &input);
        assert_cli_success(&out, "author count sort");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("# By Another Author (2) and A U Thor (1)\n"),
            "expected count-desc ordering, got:\n{text}"
        );
    }

    #[test]
    fn mixed_and_all_not_for_merge_and_empty_inputs() {
        let (repo, tip_left) = setup_left_branch_repo(1);
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "right", "main"], p),
            "right",
        );
        fs::write(p.join("r"), "r\n").expect("write r");
        assert_cli_success(&run_libra_command(&["add", "r"], p), "add r");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "Right #1", "--no-verify"], p),
            "commit r",
        );
        let tip_right = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "main");

        // Mixed entries: omits not-for-merge right, includes active left.
        let mixed = format!(
            "{tip_left}\t\tbranch 'left' of .\n{tip_right}\tnot-for-merge\tbranch 'right' of .\n"
        );
        let out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &mixed);
        assert_cli_success(&out, "mixed entries");
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(text, "Merge branch 'left'\n");
        assert!(!text.contains("right"));

        // All not-for-merge: exits 0, empty stdout.
        let all_nfm = format!("{tip_left}\tnot-for-merge\tbranch 'left' of .\n");
        let out_nfm = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &all_nfm);
        assert_cli_success(&out_nfm, "all not-for-merge");
        assert!(out_nfm.stdout.is_empty());

        // Empty input: exits 0, empty stdout.
        let empty = run_libra_command_with_stdin(&["fmt-merge-msg"], p, "");
        assert_cli_success(&empty, "empty input");
        assert!(empty.stdout.is_empty());
    }

    #[test]
    fn invalid_inputs_and_synthesizer_errors_fail_closed() {
        let (repo, _tip) = setup_left_branch_repo(1);
        let p = repo.path();

        // Missing ref label (raw OID only) -> exit 129, empty stdout, LBR-CLI-002.
        let missing_ref = run_libra_command_with_stdin(
            &["fmt-merge-msg"],
            p,
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
        );
        assert!(!missing_ref.status.success());
        assert!(missing_ref.stdout.is_empty());
        assert!(String::from_utf8_lossy(&missing_ref.stderr).contains("LBR-CLI-002"));

        // Invalid 40-char hex OID -> exit 129, empty stdout, LBR-CLI-002.
        let bad_oid = run_libra_command_with_stdin(
            &["fmt-merge-msg"],
            p,
            "000000000000000000000000000000000000000g\t\tbranch 'left' of .\n",
        );
        assert!(!bad_oid.status.success());
        assert!(bad_oid.stdout.is_empty());
        assert!(String::from_utf8_lossy(&bad_oid.stderr).contains("LBR-CLI-002"));

        // Missing -F file -> non-zero exit, empty stdout, path reported in stderr.
        let missing_file = run_libra_command(&["fmt-merge-msg", "-F", "/nonexistent/FH"], p);
        assert!(!missing_file.status.success());
        assert!(missing_file.stdout.is_empty());
        assert!(String::from_utf8_lossy(&missing_file.stderr).contains("/nonexistent/FH"));

        // Synthesizer error (valid 40-hex OID missing from object store) -> fail closed with LBR-CLI-002.
        let missing_obj = run_libra_command_with_stdin(
            &["fmt-merge-msg", "--log"],
            p,
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\t\tbranch 'left' of .\n",
        );
        assert!(!missing_obj.status.success());
        assert!(missing_obj.stdout.is_empty());
        assert!(String::from_utf8_lossy(&missing_obj.stderr).contains("LBR-CLI-002"));
    }

    #[test]
    fn shortlog_matches_merge_log_output() {
        let (repo, tip) = setup_left_branch_repo(3);
        let p = repo.path();
        // Advance main so merge is non-FF.
        fs::write(p.join("m"), "main\n").expect("write m");
        assert_cli_success(&run_libra_command(&["add", "m"], p), "add m");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main change", "--no-verify"], p),
            "commit m",
        );

        let input = format!("{tip}\t\tbranch 'left' of .\n");
        let fmt_out = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=2"], p, &input);
        assert_cli_success(&fmt_out, "fmt-merge-msg --log=2");

        assert_cli_success(
            &run_libra_command(&["merge", "--log=2", "left"], p),
            "merge --log=2",
        );
        let commit_msg = stdout_trimmed(&run_libra_command(&["log", "-1", "--format=%B"], p));
        assert_eq!(
            commit_msg,
            String::from_utf8_lossy(&fmt_out.stdout).trim_end()
        );
    }

    #[test]
    fn tc1828_annotated_tag_peeling_and_message_folding() {
        let (repo, _tip) = setup_multi_author_repo();
        let p = repo.path();

        assert_cli_success(
            &run_libra_command(
                &[
                    "tag",
                    "-a",
                    "atag",
                    "-m",
                    "Tag subject\n\nTag body line.\n\n",
                    "left",
                ],
                p,
            ),
            "create annotated tag atag",
        );
        let atag_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "atag"], p));
        let commit_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "left"], p));
        assert_ne!(
            atag_oid, commit_oid,
            "annotated tag OID must point to Tag object, not Commit"
        );

        let input = format!("{atag_oid}\t\ttag 'atag' of .\n");

        // Default and --no-log: subject + normalized tag body, byte-for-byte with Git.
        let default_out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &input);
        assert_cli_success(&default_out, "fmt-merge-msg annotated tag default");
        let no_log_out = run_libra_command_with_stdin(&["fmt-merge-msg", "--no-log"], p, &input);
        assert_cli_success(&no_log_out, "fmt-merge-msg annotated tag --no-log");
        assert_eq!(default_out.stdout, no_log_out.stdout);
        assert_eq!(
            String::from_utf8_lossy(&default_out.stdout),
            "Merge tag 'atag'\n\nTag subject\n\nTag body line.\n"
        );

        // --log=5: tag body appears BEFORE # By / # Via stats and `* tag 'atag':`.
        let log_out = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], p, &input);
        assert_cli_success(&log_out, "fmt-merge-msg annotated tag --log=5");
        let expected_log = "\
Merge tag 'atag'

Tag subject

Tag body line.

# By Another Author (3) and A U Thor (2)
# Via Another Committer
* tag 'atag':
  Left #5
  Left #4
  Left #3
  Left #2
  Left #1
";
        assert_eq!(String::from_utf8_lossy(&log_out.stdout), expected_log);

        // Respects core.commentChar on stats lines while preserving tag body and `* tag 'atag':`.
        let custom_char = run_libra_command_with_stdin(
            &["-c", "core.commentChar=x", "fmt-merge-msg", "--log=5"],
            p,
            &input,
        );
        assert_cli_success(&custom_char, "fmt-merge-msg annotated tag commentChar=x");
        assert_eq!(
            String::from_utf8_lossy(&custom_char.stdout),
            expected_log
                .replace("# By ", "x By ")
                .replace("# Via ", "x Via ")
        );

        // Remote origin preserves `of <origin>` in subject.
        let remote_input = format!("{atag_oid}\t\ttag 'atag' of https://example.com/repo.git\n");
        let remote_out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &remote_input);
        assert_cli_success(&remote_out, "fmt-merge-msg annotated tag remote origin");
        assert_eq!(
            String::from_utf8_lossy(&remote_out.stdout),
            "Merge tag 'atag' of https://example.com/repo.git\n\nTag subject\n\nTag body line.\n"
        );
    }

    #[test]
    fn nested_signed_lightweight_and_non_commit_tags() {
        let (repo, _tip) = setup_left_branch_repo(2);
        let p = repo.path();

        assert_cli_success(
            &run_libra_command(&["tag", "-a", "inner", "-m", "Inner tag note", "left"], p),
            "create inner annotated tag",
        );
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "outer", "-m", "Outer tag note", "inner"], p),
            "create nested annotated tag",
        );
        let outer_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "outer"], p));
        let nested_in = format!("{outer_oid}\t\ttag 'outer' of .\n");
        let nested_out = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], p, &nested_in);
        assert_cli_success(&nested_out, "nested annotated tag");
        assert_eq!(
            String::from_utf8_lossy(&nested_out.stdout),
            "Merge tag 'outer'\n\nOuter tag note\n\n* tag 'outer':\n  Left #2\n  Left #1\n"
        );

        // Annotated tag containing an appended PGP signature block strips the signature.
        let signed_msg = "Signed release note\n\nDetails.\n-----BEGIN PGP SIGNATURE-----\nAAAA\n-----END PGP SIGNATURE-----\n";
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "signed", "-m", signed_msg, "left"], p),
            "create signed-body annotated tag",
        );
        let signed_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "signed"], p));
        let signed_in = format!("{signed_oid}\t\ttag 'signed' of .\n");
        let signed_out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &signed_in);
        assert_cli_success(&signed_out, "signed annotated tag");
        assert_eq!(
            String::from_utf8_lossy(&signed_out.stdout),
            "Merge tag 'signed'\n\nSigned release note\n\nDetails.\n"
        );

        // Lightweight tag pointing directly to commit produces subject only (no extra body).
        assert_cli_success(
            &run_libra_command(&["tag", "ltag", "left"], p),
            "create lightweight tag",
        );
        let ltag_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "ltag"], p));
        let ltag_in = format!("{ltag_oid}\t\ttag 'ltag' of .\n");
        let ltag_out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &ltag_in);
        assert_cli_success(&ltag_out, "lightweight tag");
        assert_eq!(
            String::from_utf8_lossy(&ltag_out.stdout),
            "Merge tag 'ltag'\n"
        );

        // Non-commit annotated tag (pointing to a blob or tree) fails closed with exit 129,
        // LBR-CLI-002, and zero stdout bytes.
        let blob_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD:f"], p));
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "blobtag", "-m", "blob note", &blob_oid], p),
            "create blob annotated tag",
        );
        let blobtag_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "blobtag"], p));
        let blob_in = format!("{blobtag_oid}\t\ttag 'blobtag' of .\n");
        let blob_out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &blob_in);
        assert_eq!(
            blob_out.status.code(),
            Some(129),
            "non-commit tag must exit 129: {}",
            String::from_utf8_lossy(&blob_out.stderr)
        );
        assert!(
            blob_out.stdout.is_empty(),
            "non-commit tag must produce zero stdout bytes"
        );
        assert!(
            String::from_utf8_lossy(&blob_out.stderr).contains("LBR-CLI-002"),
            "non-commit tag must report LBR-CLI-002: {}",
            String::from_utf8_lossy(&blob_out.stderr)
        );

        let tree_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p));
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "treetag", "-m", "tree note", &tree_oid], p),
            "create tree annotated tag",
        );
        let treetag_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "treetag"], p));
        let tree_in = format!("{treetag_oid}\t\ttag 'treetag' of .\n");
        let tree_out = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &tree_in);
        assert_eq!(tree_out.status.code(), Some(129));
        assert!(tree_out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&tree_out.stderr).contains("LBR-CLI-002"));
    }

    #[test]
    fn multi_tag_and_mixed_target_annotated_tags() {
        let (repo, tip_left) = setup_left_branch_repo(1);
        let p = repo.path();

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "right", "main"], p),
            "switch right",
        );
        fs::write(p.join("r"), "r1\n").expect("write r");
        assert_cli_success(&run_libra_command(&["add", "r"], p), "add r");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "Right #1", "--no-verify"], p),
            "commit right",
        );
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "t1", "-m", "Note one", "left"], p),
            "tag t1",
        );
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "t2", "-m", "Note two", "right"], p),
            "tag t2",
        );
        let t1_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "t1"], p));
        let t2_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "t2"], p));
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

        let multi_tag = format!("{t1_oid}\t\ttag 't1' of .\n{t2_oid}\t\ttag 't2' of .\n");
        let out_nolog = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &multi_tag);
        assert_cli_success(&out_nolog, "multi-tag --no-log");
        assert_eq!(
            String::from_utf8_lossy(&out_nolog.stdout),
            "Merge tags 't1' and 't2'\n\n# tag 't1'\nNote one\n\n# tag 't2'\nNote two\n"
        );

        let out_log = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], p, &multi_tag);
        assert_cli_success(&out_log, "multi-tag --log=5");
        assert_eq!(
            String::from_utf8_lossy(&out_log.stdout),
            "Merge tags 't1' and 't2'\n\n# tag 't1'\nNote one\n\n# tag 't2'\nNote two\n\n* tag 't1':\n  Left #1\n\n* tag 't2':\n  Right #1\n"
        );

        // Mixed branch + annotated tag.
        let mixed = format!("{tip_left}\t\tbranch 'left' of .\n{t2_oid}\t\ttag 't2' of .\n");
        let out_mixed = run_libra_command_with_stdin(&["fmt-merge-msg", "--log=5"], p, &mixed);
        assert_cli_success(&out_mixed, "mixed branch + tag");
        let text = String::from_utf8_lossy(&out_mixed.stdout);
        assert!(
            text.starts_with("Merge branch 'left' and tag 't2'\n\nNote two\n\n"),
            "{text}"
        );
        assert!(text.contains("* left:\n  Left #1"), "{text}");
        assert!(text.contains("* tag 't2':\n  Right #1"), "{text}");
    }

    #[test]
    fn t6200_36_detached_head_into_name_and_t6200_37_suppress_dest() {
        let (repo, tip) = setup_left_branch_repo(1);
        let p = repo.path();
        let input = format!("{tip}\t\tbranch 'left' of .\n");

        // t6200#36 (TC-1862): detached HEAD with --into-name=main vs --into-name=other.
        assert_cli_success(
            &run_libra_command(&["checkout", "--detach"], p),
            "detach HEAD",
        );
        let detached_default = run_libra_command_with_stdin(&["fmt-merge-msg"], p, &input);
        assert_cli_success(&detached_default, "detached default");
        assert_eq!(
            String::from_utf8_lossy(&detached_default.stdout),
            "Merge branch 'left' into HEAD\n"
        );
        let detached_main =
            run_libra_command_with_stdin(&["fmt-merge-msg", "--into-name=main"], p, &input);
        assert_cli_success(&detached_main, "detached --into-name=main");
        assert_eq!(
            String::from_utf8_lossy(&detached_main.stdout),
            "Merge branch 'left'\n"
        );
        let detached_other =
            run_libra_command_with_stdin(&["fmt-merge-msg", "--into-name=other"], p, &input);
        assert_cli_success(&detached_other, "detached --into-name=other");
        assert_eq!(
            String::from_utf8_lossy(&detached_other.stdout),
            "Merge branch 'left' into other\n"
        );

        // t6200#37: merge.suppressDest empty clears default main/master suppression.
        let cleared = run_libra_command_with_stdin(
            &[
                "-c",
                "merge.suppressDest=",
                "fmt-merge-msg",
                "--into-name=main",
            ],
            p,
            &input,
        );
        assert_cli_success(&cleared, "suppressDest empty clears main");
        assert_eq!(
            String::from_utf8_lossy(&cleared.stdout),
            "Merge branch 'left' into main\n"
        );

        // Glob pattern release/* suppresses release/1.0, not release/1/2 or main.
        let rel_match = run_libra_command_with_stdin(
            &[
                "-c",
                "merge.suppressDest=release/*",
                "fmt-merge-msg",
                "--into-name=release/1.0",
            ],
            p,
            &input,
        );
        assert_cli_success(&rel_match, "suppressDest release/* match");
        assert_eq!(
            String::from_utf8_lossy(&rel_match.stdout),
            "Merge branch 'left'\n"
        );
        let rel_deep = run_libra_command_with_stdin(
            &[
                "-c",
                "merge.suppressDest=release/*",
                "fmt-merge-msg",
                "--into-name=release/1/2",
            ],
            p,
            &input,
        );
        assert_cli_success(&rel_deep, "suppressDest release/* does not cross /");
        assert_eq!(
            String::from_utf8_lossy(&rel_deep.stdout),
            "Merge branch 'left' into release/1/2\n"
        );
        let rel_main = run_libra_command_with_stdin(
            &[
                "-c",
                "merge.suppressDest=release/*",
                "fmt-merge-msg",
                "--into-name=main",
            ],
            p,
            &input,
        );
        assert_cli_success(&rel_main, "suppressDest release/* does not suppress main");
        assert_eq!(
            String::from_utf8_lossy(&rel_main.stdout),
            "Merge branch 'left' into main\n"
        );

        // Multi-valued append-after-empty-clear via persisted config:
        // foo, "", bar -> foo & main NOT suppressed, bar IS suppressed.
        assert_cli_success(
            &run_libra_command(&["config", "set", "merge.suppressDest", "foo"], p),
            "set suppressDest foo",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "--add", "merge.suppressDest", ""], p),
            "clear suppressDest",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "--add", "merge.suppressDest", "bar"], p),
            "append suppressDest bar",
        );
        for (dest, expected) in [
            ("foo", "Merge branch 'left' into foo\n"),
            ("main", "Merge branch 'left' into main\n"),
            ("bar", "Merge branch 'left'\n"),
        ] {
            let out = run_libra_command_with_stdin(
                &["fmt-merge-msg", &format!("--into-name={dest}")],
                p,
                &input,
            );
            assert_cli_success(&out, dest);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "append-after-clear for {dest}"
            );
        }
    }

    #[test]
    fn invalid_into_name_fails_closed() {
        let (repo, tip) = setup_left_branch_repo(1);
        let p = repo.path();
        let input = format!("{tip}\t\tbranch 'left' of .\n");

        for bad in ["", "   ", "bad\nname", "bad\rname"] {
            let out = run_libra_command_with_stdin(
                &["fmt-merge-msg", &format!("--into-name={bad}")],
                p,
                &input,
            );
            assert_eq!(
                out.status.code(),
                Some(129),
                "invalid --into-name={bad:?} must exit 129: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stdout.is_empty(), "must produce zero stdout bytes");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
                "must report LBR-CLI-002: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// I1041-06: `src/command/merge.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn merge_routes_index_publish() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], p),
        "email",
    );

    std::fs::write(p.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch side",
    );
    std::fs::write(p.join("side.txt"), "side\n").expect("write side");
    assert_cli_success(&run_libra_command(&["add", "side.txt"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], p),
        "commit side",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("main.txt"), "main\n").expect("write main");
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };
    let before = read_epoch();

    assert_cli_success(
        &run_libra_command(&["merge", "side", "-m", "merge side"], p),
        "merge side",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "merge must bump index-tx epoch (before={before}, after={after})"
    );
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-12): `merge` custom driver `-c` subsection override gate
// ---------------------------------------------------------------------------

#[test]
fn cfg12_override_driver() {
    #[cfg(unix)]
    {
        let repo = merge_driver_repo(Some("merge=custom"), None);
        let root = repo.path();

        // Seed a persisted driver that would fail if not shadowed by `-c`.
        assert_cli_success(
            &run_libra_command(&["config", "merge.custom.driver", "exit 42"], root),
            "seed failing persisted merge.custom.driver",
        );

        let (override_cmd, log_path) = external_driver_fixture_command(root, "clean");
        let override_arg = format!("MERGE.custom.DRIVER={override_cmd}");
        let output = run_libra_command(
            &[
                "-c",
                "merge.custom.driver=exit 99",
                "-c",
                &override_arg,
                "merge",
                "driver-side",
                "-m",
                "merge with override driver",
            ],
            root,
        );
        assert_cli_success(&output, "merge with -c merge.custom.driver override");

        assert!(
            log_path.exists(),
            "overridden external merge driver must have executed and written its log"
        );
        let merged = std::fs::read_to_string(root.join("driver.txt")).expect("read merged file");
        assert!(
            !merged.contains("<<<<<<<"),
            "override merge driver must resolve conflicts cleanly; got:\n{merged}"
        );

        // Persisted driver must remain untouched.
        let persisted =
            run_libra_command(&["config", "--local", "get", "merge.custom.driver"], root);
        assert_cli_success(&persisted, "read persisted merge.custom.driver");
        assert_eq!(
            String::from_utf8_lossy(&persisted.stdout).trim(),
            "exit 42",
            "merge.custom.driver override must not persist"
        );
    }
}

// ---------------------------------------------------------------------------
// CSR-21 (#1008): D/F merge records stage 1 & 2 on `destdir~HEAD` without
// redundant `modify/delete`, while ordinary modify/delete stays reported.
// ---------------------------------------------------------------------------

fn csr21_run_git(root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("spawn git")
}

fn csr21_init_git(root: &Path) {
    for args in [
        &["init", "-q", "-b", "main", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        let out = csr21_run_git(root, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn csr21_worktree_snapshot(root: &Path) -> Vec<(String, String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".libra" || name_str == ".git" || name_str == ".libra-test-home" {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            let rel = path
                .strip_prefix(base)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path)
                    .expect("read_link")
                    .to_string_lossy()
                    .into_owned()
                    .into_bytes();
                out.push((rel, "symlink".to_string(), target));
            } else if meta.is_dir() {
                out.push((rel, "dir".to_string(), Vec::new()));
                walk(base, &path, out);
            } else {
                #[cfg(unix)]
                let exec = (meta.permissions().mode() & 0o111) != 0;
                #[cfg(not(unix))]
                let exec = false;
                let kind = if exec { "file+x" } else { "file" };
                out.push((rel, kind.to_string(), fs::read(&path).expect("read file")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// CSR-21 (V1 / AC1–AC3, AC5): `#1008` rename/delete + D/F conflict records
/// stage 1 and stage 2 for `destdir~HEAD` in `ls-files -u`, matches Git's
/// `CONFLICT (` line set without redundant `modify/delete` on `destdir~HEAD`,
/// and matches Git's worktree on both incremental and flat merge engines.
#[test]
fn df_merge_records_stage_1_and_2() {
    use std::collections::BTreeSet;

    // Build Git golden oracle once.
    let git_repo = tempfile::tempdir().expect("csr21 git tempdir");
    let gp = git_repo.path();
    csr21_init_git(gp);
    fs::write(gp.join("base"), "base\n").expect("git write base");
    assert!(csr21_run_git(gp, &["add", "base"]).status.success());
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["checkout", "-q", "--orphan", "rd"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["rm", "-rf", "-q", "."])
            .status
            .success()
    );
    fs::create_dir_all(gp.join("one")).expect("git mkdir one");
    fs::write(gp.join("one/file"), "stuff\n").expect("git write one/file");
    fs::write(gp.join("keep.txt"), "K\n").expect("git write keep.txt");
    assert!(
        csr21_run_git(gp, &["add", "one/file", "keep.txt"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "Common"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["mv", "one/file", "destdir"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "rd"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["checkout", "-q", "-b", "source-conflict", "HEAD~1"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["rm", "-rf", "-q", "one"])
            .status
            .success()
    );
    fs::write(gp.join("one"), "").expect("git write one");
    fs::create_dir_all(gp.join("destdir")).expect("git mkdir destdir");
    fs::write(gp.join("destdir/foo"), "").expect("git write destdir/foo");
    assert!(csr21_run_git(gp, &["add", "-A"]).status.success());
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "source-conflict"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["checkout", "-q", "--detach", "source-conflict"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["reset", "--hard", "-q", "rd^0"])
            .status
            .success()
    );
    let git_merge = csr21_run_git(gp, &["merge", "--strategy=recursive", "source-conflict"]);
    assert!(
        !git_merge.status.success(),
        "git merge must exit non-zero on conflict"
    );
    let git_conflicts: BTreeSet<String> = String::from_utf8_lossy(&git_merge.stdout)
        .lines()
        .filter(|l| l.starts_with("CONFLICT ("))
        .map(str::to_string)
        .collect();
    let git_unmerged = csr21_run_git(gp, &["ls-files", "-u"]);
    assert!(git_unmerged.status.success(), "git ls-files -u");
    let git_unmerged_stdout = String::from_utf8_lossy(&git_unmerged.stdout).into_owned();
    assert_eq!(
        git_unmerged_stdout.lines().count(),
        2,
        "git oracle must have 2 unmerged lines, got:\n{git_unmerged_stdout}"
    );
    let git_wt = csr21_worktree_snapshot(gp);

    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let libra_repo = tempfile::tempdir().expect("csr21 libra tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("base"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "base"], lp), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
            "commit base",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "--orphan", "rd"], lp),
            "orphan rd",
        );
        assert_cli_success(&run_libra_command(&["rm", "-rf", "."], lp), "rm -rf .");
        fs::create_dir_all(lp.join("one")).expect("mkdir one");
        fs::write(lp.join("one/file"), "stuff\n").expect("write one/file");
        fs::write(lp.join("keep.txt"), "K\n").expect("write keep.txt");
        assert_cli_success(
            &run_libra_command(&["add", "one/file", "keep.txt"], lp),
            "add Common",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "Common", "--no-verify"], lp),
            "commit Common",
        );
        assert_cli_success(
            &run_libra_command(&["mv", "one/file", "destdir"], lp),
            "mv one/file destdir",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "rd", "--no-verify"], lp),
            "commit rd",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "source-conflict", "HEAD~1"], lp),
            "checkout -b source-conflict",
        );
        assert_cli_success(&run_libra_command(&["rm", "-rf", "one"], lp), "rm -rf one");
        fs::write(lp.join("one"), "").expect("write one");
        fs::create_dir_all(lp.join("destdir")).expect("mkdir destdir");
        fs::write(lp.join("destdir/foo"), "").expect("write destdir/foo");
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "add -A");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "source-conflict", "--no-verify"], lp),
            "commit source-conflict",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "--detach", "source-conflict"], lp),
            "checkout --detach source-conflict",
        );
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "rd^0"], lp),
            "reset --hard rd^0",
        );

        // AC1: exits non-zero with LBR-CONFLICT-002
        let libra_merge = run_libra_command_with_env(
            &["merge", "--strategy=recursive", "source-conflict"],
            lp,
            env,
        );
        assert!(
            !libra_merge.status.success(),
            "AC1 walk {env:?}: merge must conflict"
        );
        let stderr = String::from_utf8_lossy(&libra_merge.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC1 walk {env:?}: expected LBR-CONFLICT-002, got stderr:\n{stderr}"
        );

        // AC2: `libra ls-files -u` matches Git verbatim (2 lines: stage 1 & stage 2 for destdir~HEAD)
        let libra_unmerged = run_libra_command(&["ls-files", "-u"], lp);
        assert_cli_success(&libra_unmerged, "libra ls-files -u");
        let libra_unmerged_stdout = String::from_utf8_lossy(&libra_unmerged.stdout).into_owned();
        assert_eq!(
            libra_unmerged_stdout, git_unmerged_stdout,
            "AC2 walk {env:?}: ls-files -u must match Git verbatim"
        );

        // AC3: CONFLICT ( line set matches Git (no modify/delete on destdir~HEAD)
        let libra_conflicts: BTreeSet<String> = String::from_utf8_lossy(&libra_merge.stdout)
            .lines()
            .filter(|l| l.starts_with("CONFLICT ("))
            .map(str::to_string)
            .collect();
        assert_eq!(
            libra_conflicts, git_conflicts,
            "AC3 walk {env:?}: CONFLICT lines must match Git"
        );

        // AC5: worktree matches Git
        assert_eq!(
            csr21_worktree_snapshot(lp),
            git_wt,
            "AC5 walk {env:?}: worktree must match Git"
        );
    }
}

/// CSR-21 (V2 / AC4): ordinary modify/delete conflict still prints Git's
/// `CONFLICT (modify/delete)` line verbatim.
#[test]
fn modify_delete_conflict_still_reported() {
    let git_repo = tempfile::tempdir().expect("csr21 md git tempdir");
    let gp = git_repo.path();
    csr21_init_git(gp);
    fs::write(gp.join("f.txt"), "f\n").expect("git write f.txt");
    assert!(csr21_run_git(gp, &["add", "f.txt"]).status.success());
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["checkout", "-q", "-b", "theirs"])
            .status
            .success()
    );
    assert!(csr21_run_git(gp, &["rm", "-q", "f.txt"]).status.success());
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "theirs deletes f.txt"])
            .status
            .success()
    );
    assert!(
        csr21_run_git(gp, &["checkout", "-q", "main"])
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), "f2\n").expect("git edit f.txt");
    assert!(csr21_run_git(gp, &["add", "f.txt"]).status.success());
    assert!(
        csr21_run_git(gp, &["commit", "-q", "-m", "ours edits f.txt"])
            .status
            .success()
    );
    let git_merge = csr21_run_git(gp, &["merge", "theirs"]);
    assert!(!git_merge.status.success(), "git merge must conflict");
    let git_md_lines: Vec<String> = String::from_utf8_lossy(&git_merge.stdout)
        .lines()
        .filter(|l| l.starts_with("CONFLICT (modify/delete)"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        git_md_lines.len(),
        1,
        "git oracle must emit 1 modify/delete line, got: {git_md_lines:?}"
    );

    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let libra_repo = tempfile::tempdir().expect("csr21 md libra tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("f.txt"), "f\n").expect("write f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
            "commit base",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "theirs"], lp),
            "checkout -b theirs",
        );
        assert_cli_success(&run_libra_command(&["rm", "f.txt"], lp), "rm f.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs deletes f.txt", "--no-verify"], lp),
            "commit theirs",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], lp),
            "back to main",
        );
        fs::write(lp.join("f.txt"), "f2\n").expect("edit f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add ours");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours edits f.txt", "--no-verify"], lp),
            "commit ours",
        );

        let libra_merge = run_libra_command_with_env(&["merge", "theirs"], lp, env);
        assert!(
            !libra_merge.status.success(),
            "AC4 walk {env:?}: merge must conflict"
        );
        let libra_md_lines: Vec<String> = String::from_utf8_lossy(&libra_merge.stdout)
            .lines()
            .filter(|l| l.starts_with("CONFLICT (modify/delete)"))
            .map(str::to_string)
            .collect();
        assert_eq!(
            libra_md_lines, git_md_lines,
            "AC4 walk {env:?}: CONFLICT (modify/delete) line must match Git verbatim"
        );
    }
}

/// Wave-V Finding #15: conflicted merge with hundreds of merged paths plus a
/// file/directory collision completes cleanly on both incremental and flat
/// walks while preserving exact D/F relocation and non-prefix siblings.
#[test]
fn merge_conflict_df_cleanup_with_many_paths() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = tempfile::tempdir().expect("df cleanup many paths tempdir");
        let lp = repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);

        fs::create_dir_all(lp.join("bulk")).expect("mkdir bulk");
        for i in 0..200 {
            fs::write(
                lp.join(format!("bulk/item_{i:03}.txt")),
                format!("base-{i}\n"),
            )
            .expect("write bulk file");
        }
        fs::write(lp.join("dir_extra.txt"), "sibling\n").expect("write sibling");
        assert_cli_success(&run_libra_command(&["add", "."], lp), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "theirs"], lp),
            "checkout -b theirs",
        );
        fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
        fs::write(lp.join("dir/child.txt"), "from-theirs\n").expect("write dir/child.txt");
        fs::write(lp.join("bulk/item_000.txt"), "theirs-0\n").expect("edit item_000 theirs");
        assert_cli_success(&run_libra_command(&["add", "."], lp), "add theirs");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], lp),
            "commit theirs",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "main"], lp),
            "back to main",
        );
        fs::write(lp.join("dir"), "ours-file\n").expect("write file dir");
        fs::write(lp.join("bulk/item_000.txt"), "ours-0\n").expect("edit item_000 ours");
        assert_cli_success(&run_libra_command(&["add", "."], lp), "add ours");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours", "--no-verify"], lp),
            "commit ours",
        );

        let merge_out = run_libra_command_with_env(&["merge", "theirs"], lp, env);
        assert!(
            !merge_out.status.success(),
            "walk {env:?}: merge with D/F + content conflict must fail"
        );
        assert_eq!(
            fs::read_to_string(lp.join("dir/child.txt")).expect("read dir/child.txt"),
            "from-theirs\n",
            "walk {env:?}: directory child must survive"
        );
        assert_eq!(
            fs::read_to_string(lp.join("dir~HEAD")).expect("read dir~HEAD"),
            "ours-file\n",
            "walk {env:?}: colliding file must relocate to dir~HEAD"
        );
        assert_eq!(
            fs::read_to_string(lp.join("dir_extra.txt")).expect("read dir_extra.txt"),
            "sibling\n",
            "walk {env:?}: non-prefix sibling must remain intact"
        );
        let unmerged = run_libra_command(&["ls-files", "-u"], lp);
        assert_cli_success(&unmerged, "ls-files -u");
        let unmerged_str = String::from_utf8_lossy(&unmerged.stdout);
        assert!(
            unmerged_str.contains("\tdir~HEAD\n"),
            "walk {env:?}: expected unmerged dir~HEAD stage, got:\n{unmerged_str}"
        );
        assert!(
            unmerged_str.contains("\tbulk/item_000.txt\n"),
            "walk {env:?}: expected unmerged bulk/item_000.txt stages, got:\n{unmerged_str}"
        );
    }
}

fn pl12_setup_f1_from_c0() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let root = tempfile::tempdir().expect("create pl12 tempdir");
    let home = root.path().join("_home");
    let xdg = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system.db");
    let repo = root.path().join("f1");
    fs::create_dir_all(&xdg).expect("create xdg dir");
    fs::create_dir_all(&repo).expect("create f1 repo dir");

    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(&repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        if let Some(backend) = std::env::var_os("LIBRA_STORAGE_BACKEND") {
            cmd.env("LIBRA_STORAGE_BACKEND", backend);
        }
        let out = cmd.output().expect("spawn isolated libra");
        assert!(
            out.status.success(),
            "libra {:?} failed: stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run(&["init", "--vault", "false"]);
    run(&["config", "user.name", "PL12 Tester"]);
    run(&["config", "user.email", "pl12@example.test"]);
    fs::write(repo.join("c0.c"), "c0\n").expect("write c0.c");
    run(&["add", "c0.c"]);
    run(&["commit", "-m", "c0", "--no-verify"]);
    let c0 = run(&["rev-parse", "HEAD"]);
    run(&["branch", "side"]);
    run(&["switch", "side"]);
    fs::write(repo.join("c1.c"), "c1\n").expect("write c1.c");
    run(&["add", "c1.c"]);
    run(&["commit", "-m", "c1", "--no-verify"]);
    run(&["switch", "main"]);
    fs::write(repo.join("c2.c"), "c2\n").expect("write c2.c");
    run(&["add", "c2.c"]);
    run(&["commit", "-m", "c2", "--no-verify"]);
    run(&["reset", "--hard", &c0]);
    (root, home, repo)
}

fn pl12_run_merge_side(home: &std::path::Path, repo: &std::path::Path) -> std::process::Output {
    let xdg = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system.db");
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(["merge", "side"])
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    if let Some(backend) = std::env::var_os("LIBRA_STORAGE_BACKEND") {
        cmd.env("LIBRA_STORAGE_BACKEND", backend);
    }
    cmd.output().expect("spawn libra merge side")
}

#[test]
fn pl12_ff_merge_has_no_restore_report() {
    let (_root, home, repo) = pl12_setup_f1_from_c0();
    let out = pl12_run_merge_side(&home, &repo);
    assert!(
        out.status.success(),
        "merge side failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let has_restore_line = stdout.lines().any(|line| {
        let Some(rest) = line.strip_prefix("Updated ") else {
            return false;
        };
        let Some(digits) = rest.strip_suffix(" path(s) from HEAD") else {
            return false;
        };
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    });
    assert!(
        !has_restore_line,
        "fast-forward merge must not print restore report to stdout:\n{stdout}"
    );
}

#[test]
fn pl12_ff_merge_still_restores_worktree() {
    let (_root, home, repo) = pl12_setup_f1_from_c0();
    let out = pl12_run_merge_side(&home, &repo);
    assert!(
        out.status.success(),
        "merge side failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let content = fs::read_to_string(repo.join("c1.c")).expect("read c1.c after ff merge");
    assert_eq!(content, "c1\n");
}

// ============================================================================
// Wave AA-2: MP2-07 (#993), MP2-10 (#1002), MP2-13 (#1007), MP2-14 (#1011),
// MP2-16 (#1019)
// ============================================================================

/// MP2-07 (#993): normal committing 3-way (ort/recursive/resolve), fast-forward,
/// `-s ours`, and octopus merges preserve unrelated unstaged worktree edits and
/// refuse only overlapping unstaged edits or staged index changes with empty
/// stdout and Git's `Merge with strategy <name> failed.` diagnostic.
#[test]
fn dirty_worktree_overlap_only_across_merge_paths() {
    // 1. Three-way committing merges (ort, recursive, resolve) on incremental & flat walks.
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for strategy in ["ort", "recursive", "resolve"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            commit_file(p, "keep.txt", "keep\n", "base keep");
            commit_file(p, "sub/keep.txt", "sub-keep\n", "base sub keep");
            commit_file(p, "touched.txt", "base\n", "base touched");
            assert_cli_success(&run_libra_command(&["branch", "topic"], p), "branch topic");
            assert_cli_success(&run_libra_command(&["checkout", "topic"], p), "co topic");
            commit_file(p, "touched.txt", "topic\n", "topic edit");
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
            commit_file(p, "main_only.txt", "main\n", "main edit");

            // Unrelated dirty files (root + subdirectory) survive a normal committing merge.
            fs::write(p.join("keep.txt"), "local keep\n").unwrap();
            fs::write(p.join("sub/keep.txt"), "local sub-keep\n").unwrap();
            let stamp =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_010);
            fs::File::options()
                .write(true)
                .open(p.join("keep.txt"))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();
            let out = run_libra_command_with_stdin_and_env(
                &["merge", "-s", strategy, "topic", "-m", "merge topic"],
                p,
                "",
                env,
            );
            assert_cli_success(&out, &format!("unrelated dirty {strategy} {env:?}"));
            assert_eq!(
                fs::read_to_string(p.join("keep.txt")).unwrap(),
                "local keep\n"
            );
            assert_eq!(
                fs::read_to_string(p.join("sub/keep.txt")).unwrap(),
                "local sub-keep\n"
            );
            assert_eq!(
                fs::read_to_string(p.join("touched.txt")).unwrap(),
                "topic\n"
            );
            assert_eq!(
                fs::metadata(p.join("keep.txt"))
                    .unwrap()
                    .modified()
                    .unwrap(),
                stamp
            );

            // Overlapping dirty file refuses with exit 2, empty stdout, and strategy line.
            let repo2 = create_committed_repo_via_cli();
            let p2 = repo2.path();
            commit_file(p2, "sub/touched.txt", "base\n", "base");
            assert_cli_success(&run_libra_command(&["branch", "topic"], p2), "topic");
            assert_cli_success(&run_libra_command(&["checkout", "topic"], p2), "co topic");
            commit_file(p2, "sub/touched.txt", "topic\n", "topic edit");
            assert_cli_success(&run_libra_command(&["checkout", "main"], p2), "co main");
            commit_file(p2, "main_only.txt", "main\n", "main edit");
            let head_before = head_commit(p2);
            fs::write(p2.join("sub/touched.txt"), "local dirty\n").unwrap();

            let refused = run_libra_command_with_stdin_and_env(
                &["merge", "-s", strategy, "topic", "-m", "merge topic"],
                p2,
                "",
                env,
            );
            assert_eq!(
                refused.status.code(),
                Some(2),
                "{strategy} {env:?}: {refused:?}"
            );
            let refused_stdout = String::from_utf8_lossy(&refused.stdout);
            if strategy == "resolve" {
                assert!(
                    !refused_stdout.contains("Changes not staged")
                        && !refused_stdout.contains("modified:"),
                    "refused resolve merge must not dump status to stdout: {refused_stdout}"
                );
            } else {
                assert!(
                    refused.stdout.is_empty(),
                    "refused {strategy} merge must keep stdout empty: {refused_stdout}"
                );
            }
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert!(
                stderr.contains(
                    "Your local changes to the following files would be overwritten by merge:\n  sub/touched.txt"
                ),
                "{strategy} {env:?}: {stderr}"
            );
            assert!(
                stderr.contains(&format!("Merge with strategy {strategy} failed.")),
                "{strategy} {env:?}: {stderr}"
            );
            assert!(
                !stderr.contains("--continue") && !stderr.contains("--abort"),
                "{strategy} {env:?}: must omit conflict hints: {stderr}"
            );
            assert_eq!(head_commit(p2), head_before);
            assert_eq!(
                fs::read_to_string(p2.join("sub/touched.txt")).unwrap(),
                "local dirty\n"
            );
        }
    }

    // 2. Fast-forward merge: unrelated dirty survives, overlapping dirty refuses with exit 1.
    {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "keep.txt", "keep\n", "base keep");
        commit_file(p, "ff.txt", "base\n", "base ff");
        assert_cli_success(&run_libra_command(&["branch", "ff"], p), "branch ff");
        assert_cli_success(&run_libra_command(&["checkout", "ff"], p), "co ff");
        commit_file(p, "ff.txt", "advanced\n", "ff advance");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");

        fs::write(p.join("keep.txt"), "local keep\n").unwrap();
        let out = run_libra_command(&["merge", "ff"], p);
        assert_cli_success(&out, "ff with unrelated dirty");
        assert_eq!(
            fs::read_to_string(p.join("keep.txt")).unwrap(),
            "local keep\n"
        );
        assert_eq!(fs::read_to_string(p.join("ff.txt")).unwrap(), "advanced\n");

        // Overlapping dirty on fast-forward refuses with exit 1 and empty stdout.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "HEAD~1"], p),
            "reset",
        );
        let head_before = head_commit(p);
        fs::write(p.join("ff.txt"), "local ff\n").unwrap();
        let refused = run_libra_command(&["merge", "ff"], p);
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        assert!(refused.stdout.is_empty(), "{refused:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains(
                "Your local changes to the following files would be overwritten by merge:\n  ff.txt"
            ),
            "{stderr}"
        );
        assert_eq!(head_commit(p), head_before);
        assert_eq!(fs::read_to_string(p.join("ff.txt")).unwrap(), "local ff\n");
    }

    // 3. `-s ours`: unrelated unstaged edit survives, staged change refuses with exit 2.
    {
        let repo = create_diverged_repo_clean();
        let p = repo.path();
        fs::write(p.join("base.txt"), "ours dirty\n").unwrap();
        let out = run_libra_command(&["merge", "-s", "ours", "feature", "-m", "ours"], p);
        assert_cli_success(&out, "ours with unstaged dirty");
        assert_eq!(
            fs::read_to_string(p.join("base.txt")).unwrap(),
            "ours dirty\n"
        );
        assert_eq!(commit_parents(p).len(), 2);

        let repo2 = create_diverged_repo_clean();
        let p2 = repo2.path();
        fs::write(p2.join("base.txt"), "staged\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "base.txt"], p2), "stage");
        let refused = run_libra_command(&["merge", "-s", "ours", "feature", "-m", "ours"], p2);
        assert_eq!(refused.status.code(), Some(2), "{refused:?}");
        assert!(refused.stdout.is_empty(), "{refused:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("Merge with strategy ours failed."),
            "{stderr}"
        );
    }

    // 4. Octopus multi-head merge: unrelated dirty survives, overlapping dirty refuses exit 2.
    {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "keep.txt", "keep\n", "base keep");
        commit_file(p, "overlap.txt", "base\n", "base overlap");
        create_branch_commit(p, "alpha", "alpha.txt", "alpha\n");
        create_branch_commit(p, "beta", "overlap.txt", "beta\n");

        fs::write(p.join("keep.txt"), "local keep\n").unwrap();
        let out = run_libra_command(&["merge", "alpha", "beta", "--no-verify"], p);
        assert_cli_success(&out, "octopus with unrelated dirty");
        assert_eq!(
            fs::read_to_string(p.join("keep.txt")).unwrap(),
            "local keep\n"
        );
        assert_eq!(fs::read_to_string(p.join("overlap.txt")).unwrap(), "beta\n");

        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "HEAD~1"], p),
            "reset",
        );
        fs::write(p.join("overlap.txt"), "local overlap\n").unwrap();
        let refused = run_libra_command(&["merge", "alpha", "beta", "--no-verify"], p);
        assert_eq!(refused.status.code(), Some(2), "{refused:?}");
        assert!(refused.stdout.is_empty(), "{refused:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("overlap.txt")
                && stderr.contains("Merge with strategy octopus failed."),
            "{stderr}"
        );
        assert_eq!(
            fs::read_to_string(p.join("overlap.txt")).unwrap(),
            "local overlap\n"
        );
    }
}

/// MP2-07 (#993 / t7611#13): conflicting merge with an unrelated dirty file
/// preserves the file's content and mtime, refuses when the dirty file overlaps
/// a conflicted path, and `merge --abort` restores HEAD/index while keeping the
/// unrelated dirty diff intact.
#[test]
fn merge_abort_conflicting_dirty_worktree_preserves_unrelated_diff() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "foo", "foo\n", "base foo");
        commit_file(p, "baz", "baz\n", "base baz");
        assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
        assert_cli_success(&run_libra_command(&["checkout", "side"], p), "co side");
        commit_file(p, "baz", "baz-side\n", "side baz");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
        commit_file(p, "baz", "baz-main\n", "main baz");

        // Dirtying the conflicted path itself must refuse BEFORE writing merge state.
        let head_before = head_commit(p);
        fs::write(p.join("baz"), "local-dirty-baz\n").unwrap();
        let refused = run_libra_command_with_stdin_and_env(&["merge", "side"], p, "", env);
        assert_eq!(refused.status.code(), Some(2), "walk {env:?}: {refused:?}");
        assert!(refused.stdout.is_empty(), "walk {env:?}: {refused:?}");
        assert!(!p.join(".libra/merge-state.json").exists());
        assert_eq!(head_commit(p), head_before);
        assert_eq!(
            fs::read_to_string(p.join("baz")).unwrap(),
            "local-dirty-baz\n"
        );

        // Restore `baz`, dirty unrelated `foo` with pinned mtime, then run conflicting merge.
        fs::write(p.join("baz"), "baz-main\n").unwrap();
        fs::write(p.join("foo"), "foo\nxyzzy\n").unwrap();
        let stamp =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_020);
        fs::File::options()
            .write(true)
            .open(p.join("foo"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();

        let conflicted = run_libra_command_with_stdin_and_env(&["merge", "side"], p, "", env);
        assert_eq!(
            conflicted.status.code(),
            Some(1),
            "walk {env:?}: {conflicted:?}"
        );
        assert!(p.join(".libra/merge-state.json").exists());
        assert_eq!(fs::read_to_string(p.join("foo")).unwrap(), "foo\nxyzzy\n");
        assert_eq!(
            fs::metadata(p.join("foo")).unwrap().modified().unwrap(),
            stamp,
            "walk {env:?}: unrelated dirty file mtime must stay untouched"
        );
        assert!(
            fs::read_to_string(p.join("baz"))
                .unwrap()
                .contains("<<<<<<< HEAD")
        );

        let aborted = run_libra_command(&["merge", "--abort"], p);
        assert_cli_success(&aborted, "merge --abort");
        assert!(!p.join(".libra/merge-state.json").exists());
        assert_eq!(head_commit(p), head_before);
        assert_eq!(fs::read_to_string(p.join("baz")).unwrap(), "baz-main\n");
        assert_eq!(fs::read_to_string(p.join("foo")).unwrap(), "foo\nxyzzy\n");
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status, "status --porcelain");
        assert_eq!(String::from_utf8_lossy(&status.stdout), " M foo\n");
    }
}

/// MP2-07 (#993 / t6424#11 TC-1969 & t6424#12 TC-1970): non-`--no-commit`
/// `merge -s recursive E^0` with staged `subdir/a` (both different from and
/// identical to the merge result) refuses with exit 2, empty stdout, exact Git
/// stderr lines, no `--continue`/`--abort` hints, and unchanged `:subdir/a`.
#[test]
fn unrelated_index_changes_staged_refusal_t6424_11_and_12() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        for staged_body in ["staged unrelated\n", "e-version\n"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            commit_file(p, "subdir/a", "base-a\n", "base a");
            commit_file(p, "b", "base-b\n", "base b");
            assert_cli_success(&run_libra_command(&["branch", "E"], p), "branch E");
            assert_cli_success(&run_libra_command(&["checkout", "E"], p), "co E");
            commit_file(p, "subdir/a", "e-version\n", "E a");
            commit_file(p, "c", "e-c\n", "E c");
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
            commit_file(p, "b", "main-b\n", "M b");

            let head_before = head_commit(p);
            fs::write(p.join("subdir/a"), staged_body).unwrap();
            assert_cli_success(
                &run_libra_command(&["add", "subdir/a"], p),
                "stage subdir/a",
            );

            let out = run_libra_command_with_stdin_and_env(
                &["merge", "-s", "recursive", "E^0"],
                p,
                "",
                env,
            );
            assert_eq!(
                out.status.code(),
                Some(2),
                "walk {env:?} body {staged_body:?}: {out:?}"
            );
            assert!(
                out.stdout.is_empty(),
                "walk {env:?}: stdout must be empty, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(
                    "Your local changes to the following files would be overwritten by merge:\n  subdir/a\nMerge with strategy recursive failed."
                ),
                "walk {env:?}: unexpected stderr:\n{stderr}"
            );
            assert!(
                !stderr.contains("--continue") && !stderr.contains("--abort"),
                "walk {env:?}: must not emit conflict hints:\n{stderr}"
            );
            assert_eq!(head_commit(p), head_before);
            assert!(!p.join(".libra/merge-state.json").exists());
            let staged = run_libra_command(&["show", ":subdir/a"], p);
            assert_cli_success(&staged, "show :subdir/a");
            assert_eq!(String::from_utf8_lossy(&staged.stdout), staged_body);
        }
    }
}

/// MP2-10 (#1002): `advice.diverging=false` suppresses the diverging-branches
/// guidance block on `merge --ff-only` and `merge.ff=only` refusals while
/// keeping `fatal: Not possible to fast-forward, aborting.` and exit code 128.
#[test]
fn merge_ff_only_advice_diverging_suppression() {
    let repo = create_diverged_repo_clean();
    let p = repo.path();
    let head_before = head_commit(p);

    // Default (unset) and `advice.diverging=true`: emit fatal line + diverging advice block.
    for args in [
        &["merge", "--ff-only", "feature"][..],
        &["-c", "merge.ff=only", "merge", "feature"][..],
        &[
            "-c",
            "advice.diverging=true",
            "merge",
            "--ff-only",
            "feature",
        ][..],
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(out.status.code(), Some(128), "args={args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "args={args:?}: {stderr}"
        );
        assert!(
            stderr.contains("Diverging branches can't be fast-forwarded"),
            "args={args:?}: {stderr}"
        );
        assert_eq!(head_commit(p), head_before);
    }

    // `-c advice.diverging=false`: keep fatal line, suppress diverging advice block.
    for args in [
        &[
            "-c",
            "advice.diverging=false",
            "merge",
            "--ff-only",
            "feature",
        ][..],
        &[
            "-c",
            "advice.diverging=false",
            "-c",
            "merge.ff=only",
            "merge",
            "feature",
        ][..],
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(out.status.code(), Some(128), "args={args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "args={args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("Diverging branches can't be fast-forwarded"),
            "advice.diverging=false must omit diverging block for {args:?}: {stderr}"
        );
        assert_eq!(head_commit(p), head_before);
    }

    // Repo config `advice.diverging=false` + `merge.ff=only`.
    assert_cli_success(
        &run_libra_command(&["config", "advice.diverging", "false"], p),
        "set advice.diverging=false",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.ff", "only"], p),
        "set merge.ff=only",
    );
    for args in [
        &["merge", "--ff-only", "feature"][..],
        &["merge", "feature"][..],
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(out.status.code(), Some(128), "args={args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "args={args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("Diverging branches can't be fast-forwarded"),
            "repo advice.diverging=false must omit diverging block for {args:?}: {stderr}"
        );
    }

    // Multi-head `--ff-only` also respects `advice.diverging=false`.
    assert_cli_success(&run_libra_command(&["branch", "other"], p), "branch other");
    let multi = run_libra_command(&["merge", "--ff-only", "feature", "other"], p);
    assert_eq!(multi.status.code(), Some(128), "{multi:?}");
    let multi_stderr = String::from_utf8_lossy(&multi.stderr);
    assert!(multi_stderr.contains("Not possible to fast-forward, aborting."));
    assert!(!multi_stderr.contains("Diverging branches can't be fast-forwarded"));

    // Invalid `advice.diverging` fails closed without panicking.
    let invalid = run_libra_command(
        &[
            "-c",
            "advice.diverging=notabool",
            "merge",
            "--ff-only",
            "feature",
        ],
        p,
    );
    assert_eq!(invalid.status.code(), Some(129), "{invalid:?}");
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("advice.diverging"),
        "{}",
        String::from_utf8_lossy(&invalid.stderr)
    );
}

/// MP2-13 (#1007 / t6402#15 TC-1900): rename/directory `DestinationBlocked`
/// consumes `sub/file`, three-way merges `dir~HEAD`, emits exact stdout lines
/// including `Auto-merging dir~HEAD`, and produces clean `status --short`
/// (`D  dir`, `DU dir/file-in-the-way`, `AU dir~HEAD`, no `?? dir`).
#[test]
fn recursive_df_conflict_and_modify_delete() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base_lines: String = (1..=10).map(|n| format!("{n}\n")).collect();
        commit_file(p, "sub/file", &base_lines, "base sub/file");
        commit_file(p, "dir/file-in-the-way", "base dir file\n", "base dir file");

        assert_cli_success(
            &run_libra_command(&["branch", "dir-in-way"], p),
            "branch dir-in-way",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "dir-in-way"], p),
            "checkout dir-in-way",
        );
        commit_file(
            p,
            "dir/file-in-the-way",
            "modified dir file\n",
            "dir-in-way modifies file-in-the-way",
        );
        commit_file(
            p,
            "sub/file",
            &format!("{base_lines}11\n"),
            "dir-in-way appends 11",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        assert_cli_success(
            &run_libra_command(&["rm", "dir/file-in-the-way"], p),
            "rm dir/file-in-the-way",
        );
        let head_lines = base_lines.replace("\n5\n", "\n5555\n");
        fs::remove_file(p.join("sub/file")).unwrap();
        let _ = fs::remove_dir(p.join("sub"));
        let _ = fs::remove_dir(p.join("dir"));
        fs::write(p.join("dir"), &head_lines).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage rename");
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "HEAD renames sub/file to dir",
                    "--no-verify",
                ],
                p,
            ),
            "commit head rename",
        );

        let out = run_libra_command_with_stdin_and_env(
            &["merge", "-s", "recursive", "dir-in-way"],
            p,
            "",
            env,
        );
        assert_eq!(out.status.code(), Some(1), "walk {env:?}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let expected_lines = [
            "CONFLICT (modify/delete): dir/file-in-the-way deleted in HEAD and modified in dir-in-way.  Version dir-in-way of dir/file-in-the-way left in tree.",
            "CONFLICT (file/directory): directory in the way of dir from HEAD; moving it to dir~HEAD instead.",
            "Auto-merging dir~HEAD",
            "Automatic merge failed; fix conflicts and then commit the result.",
        ];
        let actual_lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            actual_lines, expected_lines,
            "walk {env:?}: unexpected stdout:\n{stdout}"
        );

        // AC1: exactly 3 unmerged entries, zero `sub/file` entries, no `sub/file` on disk.
        let unmerged_out = run_libra_command(&["ls-files", "-u"], p);
        assert_cli_success(&unmerged_out, "ls-files -u");
        let unmerged_text = String::from_utf8_lossy(&unmerged_out.stdout);
        let unmerged_lines: Vec<&str> = unmerged_text.lines().collect();
        assert_eq!(
            unmerged_lines.len(),
            3,
            "walk {env:?}: expected 3 unmerged entries:\n{unmerged_text}"
        );
        assert!(
            unmerged_lines
                .iter()
                .any(|l| l.contains(" 1\tdir/file-in-the-way")),
            "walk {env:?}: missing stage 1 dir/file-in-the-way:\n{unmerged_text}"
        );
        assert!(
            unmerged_lines
                .iter()
                .any(|l| l.contains(" 3\tdir/file-in-the-way")),
            "walk {env:?}: missing stage 3 dir/file-in-the-way:\n{unmerged_text}"
        );
        assert!(
            unmerged_lines.iter().any(|l| l.contains(" 2\tdir~HEAD")),
            "walk {env:?}: missing stage 2 dir~HEAD:\n{unmerged_text}"
        );
        assert!(
            !unmerged_text.contains("sub/file"),
            "walk {env:?}: spurious sub/file stage:\n{unmerged_text}"
        );
        assert!(
            !p.join("sub/file").exists(),
            "walk {env:?}: sub/file must not exist on disk"
        );

        // AC2: complete three-way merged `dir~HEAD` (1..4, 5555, 6..11) + modified `dir/file-in-the-way`.
        let expected_merged = format!("{head_lines}11\n");
        assert_eq!(
            fs::read_to_string(p.join("dir~HEAD")).unwrap(),
            expected_merged,
            "walk {env:?}: dir~HEAD content truncated or wrong"
        );
        assert_eq!(
            fs::read_to_string(p.join("dir/file-in-the-way")).unwrap(),
            "modified dir file\n",
            "walk {env:?}: dir/file-in-the-way content wrong"
        );

        // AC4: `status --short` reports `D  dir`, `DU dir/file-in-the-way`, `AU dir~HEAD`.
        let status = run_libra_command(&["status", "--short"], p);
        assert_cli_success(&status, "status --short");
        let status_stdout = String::from_utf8_lossy(&status.stdout);
        let status_lines: Vec<&str> = status_stdout.lines().collect();
        assert_eq!(
            status_lines,
            vec!["D  dir", "DU dir/file-in-the-way", "AU dir~HEAD"],
            "walk {env:?}: unexpected status --short:\n{status_stdout}"
        );
    }
}

/// MP2-14 (#1011 / DEFER-MP-05): extended path labels on `diff3` and `zdiff3`
/// (including `||||||| <ancestor>:<old_path>`), `rename/rename(1to1)`
/// (`SameDestination`), bare same-path markers, and byte-identical `AUTO_MERGE`
/// tree entries on both incremental and flat walks.
#[test]
fn extended_marker_labels_diff3_zdiff3_and_auto_merge() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        // 1. Forward rename (TC-1908) & reverse rename (TC-1909) under merge, diff3, zdiff3.
        for style in ["merge", "diff3", "zdiff3"] {
            for reverse in [false, true] {
                let repo = create_committed_repo_via_cli();
                let p = repo.path();
                let base: String = (1..=8).map(|n| format!("{n}\n")).collect();
                commit_file(p, "original_file", &base, "base");
                let base_abbrev = merge_base_abbrev7(p, "HEAD", "HEAD");
                assert_cli_success(&run_libra_command(&["branch", "rename"], p), "branch");
                assert_cli_success(&run_libra_command(&["checkout", "rename"], p), "co rename");
                fs::write(p.join("original_file"), format!("{base}9\n")).unwrap();
                assert_cli_success(
                    &run_libra_command(&["add", "original_file"], p),
                    "stage pre-rename edit",
                );
                assert_cli_success(
                    &run_libra_command(&["mv", "original_file", "renamed_file"], p),
                    "mv",
                );
                assert_cli_success(
                    &run_libra_command(&["commit", "-m", "rename", "--no-verify"], p),
                    "commit rename",
                );
                assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
                commit_file(p, "original_file", &format!("{base}8.5\n"), "main");
                if !reverse {
                    assert_cli_success(
                        &run_libra_command(&["checkout", "rename"], p),
                        "back rename",
                    );
                }
                assert_cli_success(
                    &run_libra_command(&["config", "merge.conflictStyle", style], p),
                    "set style",
                );

                let target = if reverse { "rename^0" } else { "main^0" };
                let out = run_libra_command_with_stdin_and_env(
                    &["merge", "-s", "recursive", target],
                    p,
                    "",
                    env,
                );
                assert_eq!(out.status.code(), Some(1), "{style} rev={reverse} {env:?}");

                let body = fs::read_to_string(p.join("renamed_file")).unwrap();
                let expected_ours = if reverse {
                    "<<<<<<< HEAD:original_file"
                } else {
                    "<<<<<<< HEAD:renamed_file"
                };
                let expected_theirs = if reverse {
                    ">>>>>>> rename^0:renamed_file"
                } else {
                    ">>>>>>> main^0:original_file"
                };
                assert!(
                    body.lines().any(|l| l == expected_ours),
                    "{style} rev={reverse} {env:?}:\n{body}"
                );
                assert!(
                    body.lines().any(|l| l == expected_theirs),
                    "{style} rev={reverse} {env:?}:\n{body}"
                );
                if style != "merge" {
                    let expected_base = format!("||||||| {base_abbrev}:original_file");
                    assert!(
                        body.lines().any(|l| l == expected_base),
                        "{style} rev={reverse} {env:?} expected {expected_base}:\n{body}"
                    );
                }
                let auto_merge =
                    run_libra_command(&["cat-file", "-p", "AUTO_MERGE:renamed_file"], p);
                assert_cli_success(&auto_merge, "AUTO_MERGE:renamed_file");
                assert_eq!(
                    String::from_utf8_lossy(&auto_merge.stdout),
                    body,
                    "{style} rev={reverse} {env:?}: AUTO_MERGE must match worktree byte-for-byte"
                );
            }
        }

        // 2. rename/rename(1to1) (`SameDestination`) under diff3 & zdiff3.
        for style in ["diff3", "zdiff3"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            let base: String = (1..=8).map(|n| format!("{n}\n")).collect();
            commit_file(p, "old", &base, "base");
            let base_abbrev = merge_base_abbrev7(p, "HEAD", "HEAD");
            assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
            assert_cli_success(&run_libra_command(&["checkout", "side"], p), "co side");
            fs::write(p.join("old"), format!("{base}side\n")).unwrap();
            assert_cli_success(
                &run_libra_command(&["add", "old"], p),
                "stage side pre-rename edit",
            );
            assert_cli_success(&run_libra_command(&["mv", "old", "new"], p), "mv side");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "side 1to1", "--no-verify"], p),
                "commit side",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
            fs::write(p.join("old"), format!("{base}main\n")).unwrap();
            assert_cli_success(
                &run_libra_command(&["add", "old"], p),
                "stage main pre-rename edit",
            );
            assert_cli_success(&run_libra_command(&["mv", "old", "new"], p), "mv main");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "main 1to1", "--no-verify"], p),
                "commit main",
            );
            assert_cli_success(
                &run_libra_command(&["config", "merge.conflictStyle", style], p),
                "set style",
            );

            let out = run_libra_command_with_stdin_and_env(&["merge", "side"], p, "", env);
            assert_eq!(out.status.code(), Some(1), "1to1 {style} {env:?}");
            let body = fs::read_to_string(p.join("new")).unwrap();
            assert!(body.lines().any(|l| l == "<<<<<<< HEAD:new"), "{body}");
            assert!(
                body.lines()
                    .any(|l| l == format!("||||||| {base_abbrev}:old")),
                "{body}"
            );
            assert!(body.lines().any(|l| l == ">>>>>>> side:new"), "{body}");
            let auto_merge = run_libra_command(&["cat-file", "-p", "AUTO_MERGE:new"], p);
            assert_cli_success(&auto_merge, "AUTO_MERGE:new");
            assert_eq!(String::from_utf8_lossy(&auto_merge.stdout), body);
        }

        // 3. Same-path conflicts remain bare under merge, diff3, zdiff3.
        for style in ["merge", "diff3", "zdiff3"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            commit_file(p, "same", "1\n2\n3\n", "base");
            let base_abbrev = merge_base_abbrev7(p, "HEAD", "HEAD");
            assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
            commit_file(p, "same", "1\nmain\n3\n", "main");
            assert_cli_success(&run_libra_command(&["checkout", "side"], p), "co side");
            commit_file(p, "same", "1\nside\n3\n", "side");
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
            assert_cli_success(
                &run_libra_command(&["config", "merge.conflictStyle", style], p),
                "set style",
            );
            let out = run_libra_command_with_stdin_and_env(&["merge", "side"], p, "", env);
            assert_eq!(out.status.code(), Some(1));
            let body = fs::read_to_string(p.join("same")).unwrap();
            assert!(body.lines().any(|l| l == "<<<<<<< HEAD"), "{body}");
            assert!(body.lines().any(|l| l == ">>>>>>> side"), "{body}");
            if style != "merge" {
                assert!(
                    body.lines().any(|l| l == format!("||||||| {base_abbrev}")),
                    "{body}"
                );
            }
            let auto_merge = run_libra_command(&["cat-file", "-p", "AUTO_MERGE:same"], p);
            assert_cli_success(&auto_merge, "AUTO_MERGE:same");
            assert_eq!(String::from_utf8_lossy(&auto_merge.stdout), body);
        }
    }
}

/// MP2-16 (#1019 / t6422#19 TC-1955 `mod6`): chained `DivergentRenames`
/// (`one->{two,six}`, `three->{four,two}`, `five->{six,four}`) preserves every
/// ours-region line (specifically `20` in `two`), emits 7-char outer and 8-char
/// nested markers, and matches `:2:`/`:3:` stage blobs on both incremental and
/// flat walks.
#[test]
fn nested_multiway_conflict_preserves_ours_and_markers() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let seq_lines = |start: usize, end: usize| -> String {
            (start..=end).map(|n| format!("{n}\n")).collect()
        };
        commit_file(p, "one", &seq_lines(11, 19), "O one");
        commit_file(p, "three", &seq_lines(31, 39), "O three");
        commit_file(p, "five", &seq_lines(51, 59), "O five");

        assert_cli_success(&run_libra_command(&["branch", "A"], p), "branch A");
        assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");

        // Branch A: one->two (+10), three->four (+40), five->six (+50).
        assert_cli_success(&run_libra_command(&["checkout", "A"], p), "co A");
        fs::remove_file(p.join("one")).unwrap();
        fs::remove_file(p.join("three")).unwrap();
        fs::remove_file(p.join("five")).unwrap();
        fs::write(p.join("two"), format!("10\n{}", seq_lines(11, 19))).unwrap();
        fs::write(p.join("four"), format!("{}40\n", seq_lines(31, 39))).unwrap();
        fs::write(p.join("six"), format!("50\n{}", seq_lines(51, 59))).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "add A");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "A", "--no-verify"], p),
            "commit A",
        );

        // Branch B: one->six (+20), three->two (+40.5), five->four (+60).
        assert_cli_success(&run_libra_command(&["checkout", "B"], p), "co B");
        fs::remove_file(p.join("one")).unwrap();
        fs::remove_file(p.join("three")).unwrap();
        fs::remove_file(p.join("five")).unwrap();
        fs::write(p.join("six"), format!("{}20\n", seq_lines(11, 19))).unwrap();
        fs::write(p.join("two"), format!("{}40.5\n", seq_lines(31, 39))).unwrap();
        fs::write(p.join("four"), format!("{}60\n", seq_lines(51, 59))).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "add B");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "B", "--no-verify"], p),
            "commit B",
        );

        assert_cli_success(&run_libra_command(&["checkout", "A"], p), "co A");
        let out =
            run_libra_command_with_stdin_and_env(&["merge", "-s", "recursive", "B^0"], p, "", env);
        assert_eq!(out.status.code(), Some(1), "walk {env:?}: {out:?}");

        let merged_one = format!("10\n{}20\n", seq_lines(11, 19));
        let merged_three = format!(
            "{}<<<<<<<< HEAD:four\n40\n========\n40.5\n>>>>>>>> B^0:two\n",
            seq_lines(31, 39)
        );
        let merged_five = format!("50\n{}60\n", seq_lines(51, 59));

        let show_stage = |spec: &str| -> String {
            let out = run_libra_command(&["show", spec], p);
            assert_cli_success(&out, &format!("show {spec}"));
            String::from_utf8(out.stdout).unwrap()
        };

        assert_eq!(show_stage(":2:two"), merged_one, "walk {env:?}: :2:two");
        assert_eq!(show_stage(":3:two"), merged_three, "walk {env:?}: :3:two");
        assert_eq!(show_stage(":2:four"), merged_three, "walk {env:?}: :2:four");
        assert_eq!(show_stage(":3:four"), merged_five, "walk {env:?}: :3:four");
        assert_eq!(show_stage(":2:six"), merged_five, "walk {env:?}: :2:six");
        assert_eq!(show_stage(":3:six"), merged_one, "walk {env:?}: :3:six");

        let expected_two =
            format!("<<<<<<< HEAD\n{merged_one}=======\n{merged_three}>>>>>>> B^0\n");
        let expected_four =
            format!("<<<<<<< HEAD\n{merged_three}=======\n{merged_five}>>>>>>> B^0\n");
        let expected_six = format!("<<<<<<< HEAD\n{merged_five}=======\n{merged_one}>>>>>>> B^0\n");

        assert_eq!(
            fs::read_to_string(p.join("two")).unwrap(),
            expected_two,
            "walk {env:?}: worktree `two` must preserve line 20 and 7/8-char markers"
        );
        assert_eq!(
            fs::read_to_string(p.join("four")).unwrap(),
            expected_four,
            "walk {env:?}: worktree `four`"
        );
        assert_eq!(
            fs::read_to_string(p.join("six")).unwrap(),
            expected_six,
            "walk {env:?}: worktree `six`"
        );
    }
}

/// MP2-16 (#1019 / t6422#24 TC-1957): nested rename/rename(2to1) conflict on
/// `three` (`L^0` / `R^0`, Spanish/German edits) produces 7-char outer markers,
/// 8-char nested markers, shared lines `2..9` outside markers, and byte-exact
/// `:2:three` / `:3:three` stage blobs on both incremental and flat walks.
#[test]
fn nested_rename_2to1_conflict_outer_marker_width() {
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let base = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        commit_file(p, "one", base, "O one");
        commit_file(p, "two", base, "O two");

        assert_cli_success(&run_libra_command(&["branch", "L"], p), "branch L");
        assert_cli_success(&run_libra_command(&["branch", "R"], p), "branch R");

        assert_cli_success(&run_libra_command(&["checkout", "L"], p), "co L");
        assert_cli_success(&run_libra_command(&["mv", "one", "three"], p), "mv L");
        fs::write(p.join("three"), "uno\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
        fs::write(p.join("two"), "1\n2\n3\n4\n5\n6\n7\n8\n9\ndiez\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "add L");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "L", "--no-verify"], p),
            "commit L",
        );

        assert_cli_success(&run_libra_command(&["checkout", "R"], p), "co R");
        assert_cli_success(&run_libra_command(&["mv", "two", "three"], p), "mv R");
        fs::write(p.join("three"), "1\n2\n3\n4\n5\n6\n7\n8\n9\nzehn\n").unwrap();
        fs::write(p.join("one"), "eins\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "add R");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "R", "--no-verify"], p),
            "commit R",
        );

        assert_cli_success(&run_libra_command(&["checkout", "L"], p), "co L");
        let out =
            run_libra_command_with_stdin_and_env(&["merge", "-s", "recursive", "R^0"], p, "", env);
        assert_eq!(out.status.code(), Some(1), "walk {env:?}: {out:?}");

        let expected_s2 = concat!(
            "<<<<<<<< HEAD:three\n",
            "uno\n",
            "========\n",
            "eins\n",
            ">>>>>>>> R^0:one\n",
            "2\n3\n4\n5\n6\n7\n8\n9\n10\n",
        );
        let expected_s3 = concat!(
            "1\n2\n3\n4\n5\n6\n7\n8\n9\n",
            "<<<<<<<< HEAD:two\n",
            "diez\n",
            "========\n",
            "zehn\n",
            ">>>>>>>> R^0:three\n",
        );
        let expected_three = concat!(
            "<<<<<<< HEAD\n",
            "<<<<<<<< HEAD:three\n",
            "uno\n",
            "========\n",
            "eins\n",
            ">>>>>>>> R^0:one\n",
            "=======\n",
            "1\n",
            ">>>>>>> R^0\n",
            "2\n3\n4\n5\n6\n7\n8\n9\n",
            "<<<<<<< HEAD\n",
            "10\n",
            "=======\n",
            "<<<<<<<< HEAD:two\n",
            "diez\n",
            "========\n",
            "zehn\n",
            ">>>>>>>> R^0:three\n",
            ">>>>>>> R^0\n",
        );

        let s2 = run_libra_command(&["show", ":2:three"], p);
        assert_cli_success(&s2, "show :2:three");
        assert_eq!(
            String::from_utf8(s2.stdout).unwrap(),
            expected_s2,
            "walk {env:?}: :2:three"
        );
        let s3 = run_libra_command(&["show", ":3:three"], p);
        assert_cli_success(&s3, "show :3:three");
        assert_eq!(
            String::from_utf8(s3.stdout).unwrap(),
            expected_s3,
            "walk {env:?}: :3:three"
        );
        assert_eq!(
            fs::read_to_string(p.join("three")).unwrap(),
            expected_three,
            "walk {env:?}: worktree `three`"
        );
    }
}

/// GII-21 AC5/AC6 & GIC-18 AC2 (`TC-1931` / `t/t6415-merge-dir-to-symlink.sh#23`):
/// merging `baseline^0` into `test2` (where `a/b-2` became a symlink `-> b`)
/// succeeds without F/D conflicts or ELOOP, leaving `a/b/c/d` as a regular file
/// and `a/b-2` as a symlink.
#[cfg(unix)]
#[test]
fn dir_to_symlink_merge_keeps_nested_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let p = temp.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // t6415#1: commit a/b/c/d, a/b-2/c/d, a/x and tag `start`.
    for (rel, content) in [("a/b/c/d", ""), ("a/b-2/c/d", ""), ("a/x", "")] {
        let full = p.join(rel);
        fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        fs::write(&full, content).expect("write initial file");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add start");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "start", "--no-verify"], p),
        "commit start",
    );
    assert_cli_success(&run_libra_command(&["tag", "start"], p), "tag start");

    // Replace a/b with symlink -> b-2 and commit on main.
    fs::remove_dir_all(p.join("a/b")).expect("rm -rf a/b");
    std::os::unix::fs::symlink("b-2", p.join("a/b")).expect("ln -s b-2 a/b");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add a/b symlink");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "a/b symlink", "--no-verify"], p),
        "commit a/b symlink",
    );

    // t6415#5: from start^0, reset --hard, update a/x, commit and tag `baseline`.
    assert_cli_success(
        &run_libra_command(&["checkout", "start^0"], p),
        "checkout start^0 for baseline",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], p),
        "reset --hard before baseline",
    );
    fs::write(p.join("a/x"), "x\n").expect("write a/x");
    assert_cli_success(&run_libra_command(&["add", "a/x"], p), "add a/x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "baseline", "--no-verify"], p),
        "commit baseline",
    );
    assert_cli_success(&run_libra_command(&["tag", "baseline"], p), "tag baseline");

    // t6415#18: from start^0, replace a/b-2 with symlink -> b, commit and tag `test2`.
    assert_cli_success(
        &run_libra_command(&["checkout", "start^0"], p),
        "checkout start^0 for test2",
    );
    fs::remove_dir_all(p.join("a/b-2")).expect("rm -rf a/b-2");
    std::os::unix::fs::symlink("b", p.join("a/b-2")).expect("ln -s b a/b-2");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add a/b-2 symlink");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "test2", "--no-verify"], p),
        "commit test2",
    );
    assert_cli_success(&run_libra_command(&["tag", "test2"], p), "tag test2");

    // t6415#23/#24: checkout -b foo test2 && merge -s recursive baseline^0.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "foo", "test2"], p),
        "checkout -b foo test2",
    );
    let merge_out = run_libra_command(&["merge", "-s", "recursive", "baseline^0"], p);
    assert_cli_success(&merge_out, "merge -s recursive baseline^0");

    // AC5: a/b/c/d is a regular file.
    let nested_meta = fs::symlink_metadata(p.join("a/b/c/d")).expect("lstat a/b/c/d");
    assert!(
        nested_meta.file_type().is_file(),
        "a/b/c/d must be a regular file after merge, got {:?}",
        nested_meta.file_type()
    );

    // AC6: a/b-2 is a symlink pointing to `b`.
    let link_meta = fs::symlink_metadata(p.join("a/b-2")).expect("lstat a/b-2");
    assert!(
        link_meta.file_type().is_symlink(),
        "a/b-2 must be a symlink after merge, got {:?}",
        link_meta.file_type()
    );
    assert_eq!(
        fs::read_link(p.join("a/b-2")).expect("readlink a/b-2"),
        Path::new("b")
    );
    assert_eq!(fs::read_to_string(p.join("a/x")).expect("read a/x"), "x\n");
}

/// Wave AB Codex Round 1 P2: `branch.<name>.mergeOptions` stat choices
/// (`--stat` / `-n`) must survive conflict resolution into `merge --continue`,
/// while explicit `merge --continue --stat` still overrides them.
#[test]
fn merge_continue_preserves_branch_merge_options_stat_and_no_stat() {
    let make_conflict_repo = || {
        let repo = tempfile::tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Merge Stat"], p),
            "user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "stat@example.com"], p),
            "user.email",
        );
        fs::write(p.join("shared.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "topic"], p),
            "checkout -b topic",
        );
        fs::write(p.join("shared.txt"), "topic\n").expect("write topic");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add topic");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p),
            "commit topic",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        fs::write(p.join("shared.txt"), "main\n").expect("write main");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
            "commit main",
        );
        repo
    };

    // 1. branch.main.mergeOptions=--stat persists across conflict into `merge --continue`.
    let repo1 = make_conflict_repo();
    let p1 = repo1.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "--stat"], p1),
        "set branch.main.mergeOptions=--stat",
    );
    let m1 = run_libra_command(&["merge", "topic"], p1);
    assert!(!m1.status.success(), "expected conflict in repo1");
    fs::write(p1.join("shared.txt"), "resolved\n").expect("resolve repo1");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p1),
        "stage repo1",
    );
    let c1 = run_libra_command(&["merge", "--continue"], p1);
    assert_cli_success(&c1, "merge --continue with persisted --stat");
    let out1 = String::from_utf8_lossy(&c1.stdout);
    assert!(
        out1.contains("shared.txt |") && out1.contains("1 file changed"),
        "merge --continue must emit persisted branch.main.mergeOptions=--stat diffstat:\n{out1}"
    );

    // 2. branch.main.mergeOptions=-n suppresses merge.stat=true on `merge --continue`.
    let repo2 = make_conflict_repo();
    let p2 = repo2.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.stat", "true"], p2),
        "set merge.stat=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "-n"], p2),
        "set branch.main.mergeOptions=-n",
    );
    let m2 = run_libra_command(&["merge", "topic"], p2);
    assert!(!m2.status.success(), "expected conflict in repo2");
    fs::write(p2.join("shared.txt"), "resolved\n").expect("resolve repo2");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p2),
        "stage repo2",
    );
    let c2 = run_libra_command(&["merge", "--continue"], p2);
    assert_cli_success(&c2, "merge --continue with persisted -n");
    let out2 = String::from_utf8_lossy(&c2.stdout);
    assert!(
        !out2.contains("file changed") && !out2.contains("shared.txt |"),
        "merge --continue must preserve branch.main.mergeOptions=-n over merge.stat=true:\n{out2}"
    );

    // 3. Explicit `merge --continue --stat` overrides persisted `-n`.
    let repo3 = make_conflict_repo();
    let p3 = repo3.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "-n"], p3),
        "set branch.main.mergeOptions=-n repo3",
    );
    let m3 = run_libra_command(&["merge", "topic"], p3);
    assert!(!m3.status.success(), "expected conflict in repo3");
    fs::write(p3.join("shared.txt"), "resolved\n").expect("resolve repo3");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p3),
        "stage repo3",
    );
    let c3 = run_libra_command(&["merge", "--continue", "--stat"], p3);
    assert_cli_success(&c3, "merge --continue --stat");
    let out3 = String::from_utf8_lossy(&c3.stdout);
    assert!(
        out3.contains("shared.txt |") && out3.contains("1 file changed"),
        "explicit merge --continue --stat must emit diffstat:\n{out3}"
    );
}

/// Wave AB Codex Round 1 P2: `peel_to_commit_with_tag_message` must accept a
/// chain of exactly 16 nested annotated tags and reject a chain of 17.
#[test]
fn fmt_merge_msg_annotated_tag_peel_depth_boundary_16_vs_17() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tag Chain"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tag@example.com"], p),
        "user.email",
    );
    fs::write(p.join("a.txt"), "a\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], p),
        "checkout topic",
    );
    fs::write(p.join("b.txt"), "b\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic commit", "--no-verify"], p),
        "commit topic",
    );

    let mut target = "HEAD".to_string();
    for i in 1..=17 {
        let name = format!("t{i}");
        assert_cli_success(
            &run_libra_command(
                &["tag", "-a", &name, "-m", &format!("tag msg {i}"), &target],
                p,
            ),
            &format!("create annotated tag {name}"),
        );
        target = name;
    }
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );

    let t16_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/t16"], p).stdout)
            .trim()
            .to_string();
    let t17_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/t17"], p).stdout)
            .trim()
            .to_string();

    // Depth 16 succeeds and folds outermost tag message `tag msg 16`.
    let ok16 = run_libra_command_with_stdin(
        &["fmt-merge-msg"],
        p,
        &format!("{t16_oid}\t\ttag 't16' of .\n"),
    );
    assert_cli_success(&ok16, "fmt-merge-msg on depth-16 annotated tag chain");
    let out16 = String::from_utf8_lossy(&ok16.stdout);
    assert!(
        out16.contains("Merge tag 't16'") && out16.contains("tag msg 16"),
        "expected depth-16 peeled merge message:\n{out16}"
    );

    // Depth 17 exceeds the 16-tag limit and fails cleanly.
    let err17 = run_libra_command_with_stdin(
        &["fmt-merge-msg"],
        p,
        &format!("{t17_oid}\t\ttag 't17' of .\n"),
    );
    assert!(
        !err17.status.success(),
        "depth-17 annotated tag chain must be rejected"
    );
    let stderr17 = String::from_utf8_lossy(&err17.stderr);
    assert!(
        stderr17.contains("annotated tag nesting exceeded depth limit"),
        "expected depth-limit diagnostic on t17:\n{stderr17}"
    );
}

/// Wave AB Codex Round 2 P2: `merge --restart` must honor the restored
/// `show_stat` setting both when a replayed merge completes cleanly and when
/// it re-conflicts before a subsequent `merge --continue`.
#[test]
fn merge_restart_preserves_show_stat_for_clean_replay_and_reconflict() {
    let setup_repo = || {
        let repo = tempfile::tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Restart Stat"], p),
            "user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "restart@example.com"], p),
            "user.email",
        );
        fs::write(p.join("shared.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );
        // Clean non-conflicting branch commit.
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "clean-branch"], p),
            "checkout -b clean-branch",
        );
        fs::write(p.join("clean.txt"), "clean line\n").expect("write clean.txt");
        assert_cli_success(&run_libra_command(&["add", "clean.txt"], p), "add clean");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "clean", "--no-verify"], p),
            "commit clean",
        );
        let clean_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
        // Conflicting branch commit.
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "topic"], p),
            "checkout -b topic",
        );
        fs::write(p.join("shared.txt"), "topic\n").expect("write topic");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add topic");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p),
            "commit topic",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );
        fs::write(p.join("shared.txt"), "main\n").expect("write main");
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
            "commit main",
        );
        (repo, clean_oid)
    };

    // 1. Clean restart with persisted `show_stat: true` emits diffstat.
    let (repo1, clean_oid1) = setup_repo();
    let p1 = repo1.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "--stat"], p1),
        "set branch.main.mergeOptions=--stat",
    );
    let m1 = run_libra_command(&["merge", "topic"], p1);
    assert!(!m1.status.success(), "expected initial conflict in repo1");
    let state_path1 = p1.join(".libra/merge-state.json");
    let mut state1: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path1).expect("read state1"))
            .expect("parse state1");
    assert_eq!(state1["show_stat"], serde_json::json!(true));
    state1["target"] = serde_json::json!(clean_oid1);
    state1["target_ref"] = serde_json::json!("clean-branch");
    fs::write(
        &state_path1,
        serde_json::to_string_pretty(&state1).expect("serialize state1"),
    )
    .expect("write state1");
    let r1 = run_libra_command(&["merge", "--restart"], p1);
    assert_cli_success(&r1, "clean merge --restart with show_stat=true");
    let out1 = String::from_utf8_lossy(&r1.stdout);
    assert!(
        out1.contains("clean.txt |") && out1.contains("1 file changed"),
        "clean merge --restart must emit restored show_stat diffstat:\n{out1}"
    );

    // 2. Clean restart with persisted `show_stat: false` suppresses `merge.stat=true`.
    let (repo2, clean_oid2) = setup_repo();
    let p2 = repo2.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.stat", "true"], p2),
        "set merge.stat=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "-n"], p2),
        "set branch.main.mergeOptions=-n",
    );
    let m2 = run_libra_command(&["merge", "topic"], p2);
    assert!(!m2.status.success(), "expected initial conflict in repo2");
    let state_path2 = p2.join(".libra/merge-state.json");
    let mut state2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path2).expect("read state2"))
            .expect("parse state2");
    assert_eq!(state2["show_stat"], serde_json::json!(false));
    state2["target"] = serde_json::json!(clean_oid2);
    state2["target_ref"] = serde_json::json!("clean-branch");
    fs::write(
        &state_path2,
        serde_json::to_string_pretty(&state2).expect("serialize state2"),
    )
    .expect("write state2");
    let r2 = run_libra_command(&["merge", "--restart"], p2);
    assert_cli_success(&r2, "clean merge --restart with show_stat=false");
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        !out2.contains("clean.txt |") && !out2.contains("file changed"),
        "clean merge --restart must honor persisted show_stat=false:\n{out2}"
    );

    // 3. Re-conflicting restart with `show_stat: true` retains `show_stat: true`
    //    in the freshly written `merge-state.json` and emits diffstat on `--continue`.
    let (repo3, _) = setup_repo();
    let p3 = repo3.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "--stat"], p3),
        "set branch.main.mergeOptions=--stat repo3",
    );
    let m3 = run_libra_command(&["merge", "topic"], p3);
    assert!(!m3.status.success(), "expected initial conflict in repo3");
    let r3 = run_libra_command(&["merge", "--restart"], p3);
    assert_eq!(
        r3.status.code(),
        Some(1),
        "re-conflicting restart in repo3 must exit 1"
    );
    let state3: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(p3.join(".libra/merge-state.json")).expect("read state3 after restart"),
    )
    .expect("parse state3 after restart");
    assert_eq!(
        state3["show_stat"],
        serde_json::json!(true),
        "re-conflicting merge --restart must persist show_stat: true"
    );
    fs::write(p3.join("shared.txt"), "resolved after restart\n").expect("resolve repo3");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p3),
        "stage repo3",
    );
    let c3 = run_libra_command(&["merge", "--continue"], p3);
    assert_cli_success(&c3, "merge --continue after re-conflicting restart");
    let out3 = String::from_utf8_lossy(&c3.stdout);
    assert!(
        out3.contains("shared.txt |") && out3.contains("1 file changed"),
        "merge --continue after re-conflicting restart must emit persisted diffstat:\n{out3}"
    );

    // 4. Re-conflicting restart with `show_stat: false` retains `show_stat: false`
    //    and suppresses `merge.stat=true` on the subsequent `merge --continue`.
    let (repo4, _) = setup_repo();
    let p4 = repo4.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.stat", "true"], p4),
        "set merge.stat=true repo4",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.mergeOptions", "-n"], p4),
        "set branch.main.mergeOptions=-n repo4",
    );
    let m4 = run_libra_command(&["merge", "topic"], p4);
    assert!(!m4.status.success(), "expected initial conflict in repo4");
    let r4 = run_libra_command(&["merge", "--restart"], p4);
    assert_eq!(
        r4.status.code(),
        Some(1),
        "re-conflicting restart in repo4 must exit 1"
    );
    let state4: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(p4.join(".libra/merge-state.json")).expect("read state4 after restart"),
    )
    .expect("parse state4 after restart");
    assert_eq!(
        state4["show_stat"],
        serde_json::json!(false),
        "re-conflicting merge --restart must persist show_stat: false"
    );
    fs::write(p4.join("shared.txt"), "resolved after restart\n").expect("resolve repo4");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p4),
        "stage repo4",
    );
    let c4 = run_libra_command(&["merge", "--continue"], p4);
    assert_cli_success(&c4, "merge --continue after re-conflicting restart (-n)");
    let out4 = String::from_utf8_lossy(&c4.stdout);
    assert!(
        !out4.contains("shared.txt |") && !out4.contains("file changed"),
        "merge --continue after re-conflicting restart must suppress diffstat:\n{out4}"
    );
}

/// Wave AB Codex Round 2 P2: oversized `merge.suppressDest` pattern must fail
/// cleanly with exit 128 and an actionable diagnostic instead of exhausting
/// memory or overflowing the stack.
#[test]
fn fmt_merge_msg_rejects_oversized_suppress_dest_pattern_cleanly() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Glob Guard"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "glob@example.com"], p),
        "user.email",
    );
    fs::write(p.join("a.txt"), "a\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let head_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
    let huge_pattern = "*/".repeat(2500);
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.suppressDest", &huge_pattern], p),
        "set oversized merge.suppressDest",
    );
    let out = run_libra_command_with_stdin(
        &["fmt-merge-msg"],
        p,
        &format!("{head_oid}\t\tbranch 'topic' of .\n"),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "oversized merge.suppressDest must fail with exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exceeds maximum supported length"),
        "expected actionable length diagnostic: {stderr}"
    );
}

/// CSN-06 AC3/AC5 (#767 / `t7505#14` `TC-0903` & `t7505#15` `TC-0904`):
/// `merge --no-ff` and `merge --no-ff -e` run `prepare-commit-msg <MERGE_MSG> merge`
/// BEFORE opening the editor (with `GIT_EDITOR=:` when `!edit` and the resolved editor
/// when `-e`), support `.git/hooks` + atomic `mv "$1.tmp" "$1"`, and run `commit-msg`
/// AFTER editing.
#[cfg(unix)]
#[test]
fn merge_prepare_commit_msg_runs_before_editor_and_supports_git_hooks_t7505() {
    use std::os::unix::fs::PermissionsExt;

    let setup_diverged = || {
        let repo = create_diverged_repo_clean();
        let p = repo.path();
        let git_hooks = p.join(".git/hooks");
        fs::create_dir_all(&git_hooks).expect("mkdir .git/hooks");
        (repo, git_hooks)
    };

    // 1. `merge --no-ff` (`TC-0903`): `.git/hooks/prepare-commit-msg` gets `$2=merge`,
    //    `GIT_EDITOR=:`, and atomic `mv "$1.tmp" "$1"` persists into the merge commit.
    let (repo1, git_hooks1) = setup_diverged();
    let p1 = repo1.path();
    let hook1 = git_hooks1.join("prepare-commit-msg");
    fs::write(
        &hook1,
        "#!/bin/sh\n\
         printf 'MERGE_PREP:%s:%s\\n' \"$2\" \"$GIT_EDITOR\" > \"$1.tmp\"\n\
         cat \"$1\" >> \"$1.tmp\"\n\
         mv \"$1.tmp\" \"$1\"\n",
    )
    .expect("write prepare hook");
    fs::set_permissions(&hook1, fs::Permissions::from_mode(0o755)).expect("chmod prepare hook");

    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "feature"], p1),
        "merge --no-ff with .git/hooks/prepare-commit-msg",
    );
    let msg1 = stdout_trimmed(&run_libra_command(&["log", "-1", "--format=%B"], p1));
    assert!(
        msg1.starts_with("MERGE_PREP:merge::\n"),
        "TC-0903: prepare-commit-msg must receive source=merge and GIT_EDITOR=:, got:\n{msg1}"
    );

    // 2. `merge --no-ff -e` (`TC-0904`): `prepare-commit-msg` runs BEFORE editor, receives
    //    resolved `GIT_EDITOR`, editor sees hook-prepared text, and `commit-msg` runs AFTER editor.
    let (repo2, git_hooks2) = setup_diverged();
    let p2 = repo2.path();
    let prep2 = git_hooks2.join("prepare-commit-msg");
    fs::write(
        &prep2,
        "#!/bin/sh\n\
         printf '1-prepare:%s:%s\\n' \"$2\" \"$GIT_EDITOR\" >> \"$LIBRA_WORK_TREE/order.log\"\n\
         printf 'PREPARED_BY_HOOK\\n' > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .expect("write prepare hook");
    fs::set_permissions(&prep2, fs::Permissions::from_mode(0o755)).expect("chmod prepare hook");

    let cmsg2 = git_hooks2.join("commit-msg");
    fs::write(
        &cmsg2,
        "#!/bin/sh\n\
         printf '3-commit-msg:%s\\n' \"$(tr '\\n' '|' < \"$1\")\" >> \"$LIBRA_WORK_TREE/order.log\"\n\
         printf 'VERIFIED_BY_COMMIT_MSG\\n' >> \"$1\"\n",
    )
    .expect("write commit-msg hook");
    fs::set_permissions(&cmsg2, fs::Permissions::from_mode(0o755)).expect("chmod commit-msg hook");

    let editor2 = p2.join("merge-ed.sh");
    fs::write(
        &editor2,
        "#!/bin/sh\n\
         printf '2-editor:%s\\n' \"$(tr '\\n' '|' < \"$1\")\" >> \"$PWD/order.log\"\n\
         printf 'EDITED_AFTER_PREPARE\\n' >> \"$1\"\n",
    )
    .expect("write editor");
    fs::set_permissions(&editor2, fs::Permissions::from_mode(0o755)).expect("chmod editor");
    let editor2_str = editor2.to_str().expect("utf8 editor").to_string();

    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "--no-ff", "-e", "feature"],
            p2,
            &[("GIT_EDITOR", &editor2_str)],
        ),
        "merge --no-ff -e",
    );
    let order = fs::read_to_string(p2.join("order.log")).expect("read order.log");
    let order_lines: Vec<&str> = order.lines().collect();
    assert_eq!(order_lines.len(), 3, "unexpected order log:\n{order}");
    assert_eq!(
        order_lines[0],
        format!("1-prepare:merge:{editor2_str}"),
        "prepare-commit-msg must run first with resolved GIT_EDITOR"
    );
    assert_eq!(
        order_lines[1], "2-editor:PREPARED_BY_HOOK|",
        "editor must receive the hook-prepared MERGE_MSG"
    );
    assert!(
        order_lines[2].starts_with("3-commit-msg:PREPARED_BY_HOOK|EDITED_AFTER_PREPARE"),
        "commit-msg must run after editor: {}",
        order_lines[2]
    );
    let msg2 = stdout_trimmed(&run_libra_command(&["log", "-1", "--format=%B"], p2));
    assert!(
        msg2.contains("PREPARED_BY_HOOK")
            && msg2.contains("EDITED_AFTER_PREPARE")
            && msg2.contains("VERIFIED_BY_COMMIT_MSG"),
        "final merge commit message must reflect prepare -> editor -> commit-msg:\n{msg2}"
    );

    // 3. Failing `prepare-commit-msg` aborts merge BEFORE mutating HEAD (even with `--no-verify`).
    let (repo3, git_hooks3) = setup_diverged();
    let p3 = repo3.path();
    let head3_before = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p3));
    let prep3 = git_hooks3.join("prepare-commit-msg");
    fs::write(&prep3, "#!/bin/sh\nexit 19\n").expect("write failing prepare hook");
    fs::set_permissions(&prep3, fs::Permissions::from_mode(0o755)).expect("chmod failing hook");
    let failed = run_libra_command(&["merge", "--no-ff", "--no-verify", "feature"], p3);
    assert!(
        !failed.status.success(),
        "failing prepare-commit-msg must abort merge even with --no-verify"
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p3)),
        head3_before,
        "HEAD must be untouched when prepare-commit-msg fails"
    );
}

/// MP2-11 (#1003 / DEFER-MP-06 / TC-1880): argumentless `libra merge` and
/// `libra merge --ff-only` default to the branch's configured upstream on both
/// unborn and born branches, recording `initial pull` for unborn branches and
/// failing cleanly with `LBR-CLI-002` when no upstream is configured.
#[test]
fn merge_default_upstream_unborn_and_born_branches_initial_pull() {
    // 1. Unborn orphan branch tracking local upstream (`.`, `refs/heads/main`).
    for extra in [&[][..], &["--ff-only"][..]] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "hello.txt", "hello world\n", "init");
        let main_oid = head_commit(p);

        assert_cli_success(
            &run_libra_command(&["switch", "--orphan", "unborn"], p),
            "switch --orphan unborn",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.unborn.remote", "."], p),
            "set remote .",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.unborn.merge", "refs/heads/main"], p),
            "set merge refs/heads/main",
        );

        let mut args = vec!["merge"];
        args.extend_from_slice(extra);
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, "argumentless merge on unborn branch");
        assert_eq!(head_commit(p), main_oid);
        assert_eq!(
            fs::read_to_string(p.join("hello.txt")).unwrap(),
            "hello world\n"
        );

        let reflog = run_libra_command(&["reflog", "-1"], p);
        assert_cli_success(&reflog, "reflog -1");
        let reflog_out = String::from_utf8_lossy(&reflog.stdout);
        let reflog_lines: Vec<&str> = reflog_out.lines().collect();
        assert_eq!(
            reflog_lines.len(),
            1,
            "reflog -1 must emit exactly one line with no trailing blank line:\n{reflog_out:?}"
        );
        assert!(
            reflog_lines[0].ends_with("initial pull"),
            "expected 'initial pull' reflog entry, got: {}",
            reflog_lines[0]
        );
        assert!(
            !reflog_out.ends_with("\n\n"),
            "reflog -1 must not emit an extra trailing blank line: {reflog_out:?}"
        );
    }

    // 2. Unborn orphan branch tracking remote-tracking `origin/main` + born branch merge.
    let remote_repo = create_committed_repo_via_cli();
    let rp = remote_repo.path();
    commit_file(rp, "remote.txt", "v1\n", "remote v1");
    let remote_v1 = head_commit(rp);

    let local_repo = create_committed_repo_via_cli();
    let lp = local_repo.path();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", rp.to_str().expect("utf8 path")],
            lp,
        ),
        "remote add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], lp), "fetch origin");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "track"], lp),
        "switch --orphan track",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.track.remote", "origin"], lp),
        "set branch.track.remote=origin",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.track.merge", "refs/heads/main"], lp),
        "set branch.track.merge=refs/heads/main",
    );
    assert_cli_success(
        &run_libra_command(&["merge"], lp),
        "argumentless merge from remote-tracking upstream on unborn branch",
    );
    assert_eq!(head_commit(lp), remote_v1);
    let reflog = run_libra_command(&["reflog", "-1"], lp);
    assert_cli_success(&reflog, "reflog -1 remote tracking");
    let reflog_out = String::from_utf8_lossy(&reflog.stdout);
    assert_eq!(reflog_out.lines().count(), 1, "{reflog_out:?}");
    assert!(
        reflog_out.trim_end().ends_with("initial pull"),
        "{reflog_out:?}"
    );

    // Advance remote and fetch, then run argumentless merge on born branch (fast-forward).
    commit_file(rp, "remote.txt", "v2\n", "remote v2");
    let remote_v2 = head_commit(rp);
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], lp),
        "fetch origin v2",
    );
    assert_cli_success(
        &run_libra_command(&["merge"], lp),
        "argumentless fast-forward merge on born branch",
    );
    assert_eq!(head_commit(lp), remote_v2);
    assert_eq!(fs::read_to_string(lp.join("remote.txt")).unwrap(), "v2\n");

    // Diverge locally and remotely, then run argumentless 3-way merge on born branch.
    commit_file(lp, "local.txt", "local\n", "local change");
    commit_file(rp, "remote2.txt", "remote2\n", "remote v3");
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], lp),
        "fetch origin v3",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-verify"], lp),
        "argumentless 3-way merge on born branch",
    );
    assert_eq!(commit_parents(lp).len(), 2);
    assert_eq!(
        fs::read_to_string(lp.join("remote2.txt")).unwrap(),
        "remote2\n"
    );

    // 3. Branch without upstream (born and unborn) and detached HEAD still fail cleanly.
    let no_up = create_committed_repo_via_cli();
    let np = no_up.path();
    let before = head_commit(np);
    let fail_born = run_libra_command(&["merge"], np);
    assert!(
        !fail_born.status.success(),
        "bare merge without upstream must fail"
    );
    let (_, report_born) = parse_cli_error_stderr(&fail_born.stderr);
    assert_eq!(report_born.error_code, "LBR-CLI-002");
    assert_eq!(head_commit(np), before);

    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", "HEAD"], np),
        "detach HEAD",
    );
    let fail_detached = run_libra_command(&["merge"], np);
    assert!(
        !fail_detached.status.success(),
        "bare merge on detached HEAD must fail"
    );
    let (_, report_det) = parse_cli_error_stderr(&fail_detached.stderr);
    assert_eq!(report_det.error_code, "LBR-CLI-002");
    assert_eq!(head_commit(np), before);

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "lonely"], np),
        "switch --orphan lonely",
    );
    let fail_unborn = run_libra_command(&["merge"], np);
    assert!(
        !fail_unborn.status.success(),
        "bare merge on unborn branch without upstream must fail"
    );
    let (_, report_unborn) = parse_cli_error_stderr(&fail_unborn.stderr);
    assert_eq!(report_unborn.error_code, "LBR-CLI-002");
}

/// MP2-15 (#1016 / t6422#7 TC-1943 Variant 1a, t6422#8 TC-1944 Variant 1b, and
/// reverse direction): rename/directory conflicts consume `file`, 3-way merge
/// into `newfile~HEAD` (clean -> stage 2 only; conflicted -> stages 1/2/3 +
/// extended markers + `CONFLICT (content)`), across incremental and flat walks.
#[test]
fn rename_directory_conflict_newfile_head() {
    let init_empty_repo = || {
        let repo = tempfile::tempdir().expect("tempdir");
        let p = repo.path();
        assert_cli_success(&run_libra_command(&["init", "-b", "main"], p), "init");
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Tester"], p),
            "user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "tester@example.com"], p),
            "user.email",
        );
        repo
    };
    for env in [
        &[][..],
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_MERGE_TREE_WALK", "flat")][..],
    ] {
        // --- Variant 1a (TC-1943 / t6422#7): clean three-way content merge into `newfile~HEAD`.
        let repo_a = init_empty_repo();
        let pa = repo_a.path();
        let base_text = "1\n2\n3\n4\n5\n6\n";
        commit_file(pa, "file", base_text, "base");
        assert_cli_success(&run_libra_command(&["branch", "right"], pa), "branch right");

        // HEAD: rename `file` -> `newfile`, prepend `0`.
        fs::remove_file(pa.join("file")).unwrap();
        fs::write(pa.join("newfile"), format!("0\n{base_text}")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], pa), "stage left");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "left", "--no-verify"], pa),
            "commit left",
        );

        // right: append `7` to `file` and add `newfile/realfile`.
        assert_cli_success(&run_libra_command(&["checkout", "right"], pa), "co right");
        fs::write(pa.join("file"), format!("{base_text}7\n")).unwrap();
        fs::create_dir_all(pa.join("newfile")).unwrap();
        fs::write(pa.join("newfile/realfile"), "real\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A", "."], pa), "stage right");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "right", "--no-verify"], pa),
            "commit right",
        );

        assert_cli_success(&run_libra_command(&["checkout", "main"], pa), "co main");
        let out_a = run_libra_command_with_stdin_and_env(
            &["merge", "-s", "recursive", "right^0"],
            pa,
            "",
            env,
        );
        assert_eq!(out_a.status.code(), Some(1), "1a walk {env:?}: {out_a:?}");
        let stdout_a = String::from_utf8_lossy(&out_a.stdout);
        assert!(
            stdout_a.contains(
                "CONFLICT (file/directory): directory in the way of newfile from HEAD; moving it to newfile~HEAD instead.\nAuto-merging newfile~HEAD\nAutomatic merge failed; fix conflicts and then commit the result."
            ),
            "1a walk {env:?} stdout:\n{stdout_a}"
        );
        assert!(
            !pa.join("file").exists(),
            "1a walk {env:?}: phantom file must not exist"
        );
        assert!(pa.join("newfile/realfile").is_file());
        assert_eq!(
            fs::read_to_string(pa.join("newfile~HEAD")).unwrap(),
            "0\n1\n2\n3\n4\n5\n6\n7\n"
        );
        let ls_s_a = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], pa));
        let ls_s_lines_a: Vec<&str> = ls_s_a.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(ls_s_lines_a.len(), 2, "1a ls-files -s:\n{ls_s_a}");
        assert!(ls_s_a.contains(" 0\tnewfile/realfile"), "{ls_s_a}");
        assert!(ls_s_a.contains(" 2\tnewfile~HEAD"), "{ls_s_a}");
        let ls_u_a = stdout_trimmed(&run_libra_command(&["ls-files", "-u"], pa));
        let ls_u_lines_a: Vec<&str> = ls_u_a.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(ls_u_lines_a.len(), 1, "1a ls-files -u:\n{ls_u_a}");
        assert!(ls_u_a.contains(" 2\tnewfile~HEAD"), "{ls_u_a}");
        let ls_o_a = stdout_trimmed(&run_libra_command(&["ls-files", "-o"], pa));
        assert!(
            !ls_o_a.lines().any(|l| l == "file"),
            "1a ls-files -o must not list file:\n{ls_o_a}"
        );

        // --- Variant 1b (TC-1944 / t6422#8): conflicting hunk into `newfile~HEAD` + diff3 + reverse.
        let setup_1b = || {
            let repo = init_empty_repo();
            let p = repo.path();
            commit_file(p, "file", base_text, "base");
            let base_oid = head_commit(p);
            assert_cli_success(&run_libra_command(&["branch", "right"], p), "branch right");

            // HEAD: rename `file` -> `newfile`, append `8`.
            fs::remove_file(p.join("file")).unwrap();
            fs::write(p.join("newfile"), format!("{base_text}8\n")).unwrap();
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage left");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "left", "--no-verify"], p),
                "commit left",
            );

            // right: append `7` to `file` and add `newfile/realfile`.
            assert_cli_success(&run_libra_command(&["checkout", "right"], p), "co right");
            fs::write(p.join("file"), format!("{base_text}7\n")).unwrap();
            fs::create_dir_all(p.join("newfile")).unwrap();
            fs::write(p.join("newfile/realfile"), "real\n").unwrap();
            assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "stage right");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "right", "--no-verify"], p),
                "commit right",
            );
            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
            (repo, base_oid)
        };

        let (repo_b, _) = setup_1b();
        let pb = repo_b.path();
        let out_b = run_libra_command_with_stdin_and_env(
            &["merge", "-s", "recursive", "right^0"],
            pb,
            "",
            env,
        );
        assert_eq!(out_b.status.code(), Some(1), "1b walk {env:?}: {out_b:?}");
        let stdout_b = String::from_utf8_lossy(&out_b.stdout);
        assert!(
            stdout_b.contains(
                "CONFLICT (file/directory): directory in the way of newfile from HEAD; moving it to newfile~HEAD instead.\nAuto-merging newfile~HEAD\nCONFLICT (content): Merge conflict in newfile~HEAD\nAutomatic merge failed; fix conflicts and then commit the result."
            ),
            "1b walk {env:?} stdout:\n{stdout_b}"
        );
        assert!(
            !pb.join("file").exists(),
            "1b walk {env:?}: phantom file must not exist"
        );
        assert!(pb.join("newfile/realfile").is_file());
        assert_eq!(
            fs::read_to_string(pb.join("newfile~HEAD")).unwrap(),
            "1\n2\n3\n4\n5\n6\n<<<<<<< HEAD:newfile\n8\n=======\n7\n>>>>>>> right^0:file\n"
        );
        let ls_s_b = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], pb));
        let ls_s_lines_b: Vec<&str> = ls_s_b.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(ls_s_lines_b.len(), 4, "1b ls-files -s:\n{ls_s_b}");
        assert!(ls_s_b.contains(" 0\tnewfile/realfile"), "{ls_s_b}");
        assert!(ls_s_b.contains(" 1\tnewfile~HEAD"), "{ls_s_b}");
        assert!(ls_s_b.contains(" 2\tnewfile~HEAD"), "{ls_s_b}");
        assert!(ls_s_b.contains(" 3\tnewfile~HEAD"), "{ls_s_b}");
        assert!(!ls_s_b.contains("\tfile"), "1b zero file stages:\n{ls_s_b}");
        let ls_u_b = stdout_trimmed(&run_libra_command(&["ls-files", "-u"], pb));
        assert_eq!(
            ls_u_b.lines().filter(|l| !l.trim().is_empty()).count(),
            3,
            "1b ls-files -u:\n{ls_u_b}"
        );
        let ls_o_b = stdout_trimmed(&run_libra_command(&["ls-files", "-o"], pb));
        assert!(
            !ls_o_b.lines().any(|l| l == "file"),
            "1b ls-files -o must not list file:\n{ls_o_b}"
        );

        // Variant 1b with `merge.conflictStyle=diff3`: base label carries `:file`.
        let (repo_d3, base_oid_d3) = setup_1b();
        let pd3 = repo_d3.path();
        let out_d3 = run_libra_command_with_stdin_and_env(
            &[
                "-c",
                "merge.conflictStyle=diff3",
                "merge",
                "-s",
                "recursive",
                "right^0",
            ],
            pd3,
            "",
            env,
        );
        assert_eq!(out_d3.status.code(), Some(1));
        let base_abbrev = &base_oid_d3[..7];
        assert_eq!(
            fs::read_to_string(pd3.join("newfile~HEAD")).unwrap(),
            format!(
                "1\n2\n3\n4\n5\n6\n<<<<<<< HEAD:newfile\n8\n||||||| {base_abbrev}:file\n=======\n7\n>>>>>>> right^0:file\n"
            )
        );

        // Reverse direction (theirs renames `file -> newfile`, HEAD has `newfile/realfile`).
        let (repo_rev, _) = setup_1b();
        let prev = repo_rev.path();
        assert_cli_success(&run_libra_command(&["checkout", "right"], prev), "co right");
        let out_rev = run_libra_command_with_stdin_and_env(
            &["merge", "-s", "recursive", "main^0"],
            prev,
            "",
            env,
        );
        assert_eq!(
            out_rev.status.code(),
            Some(1),
            "rev walk {env:?}: {out_rev:?}"
        );
        let stdout_rev = String::from_utf8_lossy(&out_rev.stdout);
        assert!(
            stdout_rev.contains(
                "CONFLICT (file/directory): directory in the way of newfile from main^0; moving it to newfile~main^0 instead.\nAuto-merging newfile~main^0\nCONFLICT (content): Merge conflict in newfile~main^0\nAutomatic merge failed; fix conflicts and then commit the result."
            ),
            "rev walk {env:?} stdout:\n{stdout_rev}"
        );
        assert!(!prev.join("file").exists(), "rev: file must not exist");
        assert_eq!(
            fs::read_to_string(prev.join("newfile~main^0")).unwrap(),
            "1\n2\n3\n4\n5\n6\n<<<<<<< HEAD:file\n7\n=======\n8\n>>>>>>> main^0:newfile\n"
        );
        let ls_u_rev = stdout_trimmed(&run_libra_command(&["ls-files", "-u"], prev));
        assert_eq!(
            ls_u_rev.lines().filter(|l| !l.trim().is_empty()).count(),
            3,
            "rev ls-files -u:\n{ls_u_rev}"
        );
        assert!(ls_u_rev.contains(" 1\tnewfile~main^0"), "{ls_u_rev}");
        assert!(ls_u_rev.contains(" 2\tnewfile~main^0"), "{ls_u_rev}");
        assert!(ls_u_rev.contains(" 3\tnewfile~main^0"), "{ls_u_rev}");
    }
}

/// CFP-25 (`t/t6433-merge-toplevel.sh#9-#11`, TC-1865/1866):
/// `libra fetch . left right` followed by `libra merge --no-ff FETCH_HEAD`
/// creates a 3-parent octopus merge commit `(old HEAD, left, right)`, while
/// merging `FETCH_HEAD` containing only `not-for-merge` entries fails cleanly.
#[test]
fn fetch_head_multi_entry_octopus_merge_t6433() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "base.txt", "base\n", "base");
    let base_oid = head_commit(p);

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "left"], p),
        "co left",
    );
    commit_file(p, "left.txt", "left\n", "left commit");
    let left_oid = head_commit(p);

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "right", "main"], p),
        "co right",
    );
    commit_file(p, "right.txt", "right\n", "right commit");
    let right_oid = head_commit(p);

    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    assert_eq!(head_commit(p), base_oid);

    // 1. Multi-refspec fetch populates FETCH_HEAD with two mergeable entries in CLI order.
    let fetch_out = run_libra_command(&["fetch", ".", "left", "right"], p);
    assert_cli_success(&fetch_out, "fetch . left right");
    let fetch_head = fs::read_to_string(p.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    let mergeable: Vec<&str> = fetch_head
        .lines()
        .filter(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            parts.len() == 3 && parts[1].is_empty()
        })
        .collect();
    assert_eq!(
        mergeable.len(),
        2,
        "FETCH_HEAD must have 2 mergeable entries:\n{fetch_head}"
    );
    assert!(
        mergeable[0].starts_with(&left_oid) && mergeable[0].contains("branch 'left'"),
        "first entry should be left:\n{fetch_head}"
    );
    assert!(
        mergeable[1].starts_with(&right_oid) && mergeable[1].contains("branch 'right'"),
        "second entry should be right:\n{fetch_head}"
    );

    // 2. `merge --no-ff FETCH_HEAD` builds a 3-parent octopus commit `(base, left, right)`.
    let merge_out = run_libra_command(&["merge", "--no-ff", "FETCH_HEAD"], p);
    assert_cli_success(&merge_out, "merge --no-ff FETCH_HEAD");
    let parents = commit_parents(p);
    assert_eq!(
        parents,
        vec![base_oid.clone(), left_oid.clone(), right_oid.clone()],
        "expected 3-parent octopus commit (HEAD, left, right)"
    );
    let fourth = run_libra_command(&["rev-parse", "--verify", "HEAD^4"], p);
    assert!(
        !fourth.status.success(),
        "HEAD^4 must not exist on 3-parent octopus merge"
    );
    assert_eq!(fs::read_to_string(p.join("left.txt")).unwrap(), "left\n");
    assert_eq!(fs::read_to_string(p.join("right.txt")).unwrap(), "right\n");

    // 3. `FETCH_HEAD` with only `not-for-merge` entries cannot be merged.
    let before = head_commit(p);
    fs::write(
        p.join(".libra/FETCH_HEAD"),
        format!("{left_oid}\tnot-for-merge\tbranch 'left' of .\n"),
    )
    .expect("write not-for-merge FETCH_HEAD");
    let fail = run_libra_command(&["merge", "FETCH_HEAD"], p);
    assert!(!fail.status.success(), "not-for-merge FETCH_HEAD must fail");
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(
        stderr.contains("not something we can merge"),
        "expected 'not something we can merge', got:\n{stderr}"
    );
    assert_eq!(head_commit(p), before);
}

/// MP2-19 (`t/t6426-merge-skip-unneeded-updates.sh#1`, TC-1976 / F-1026):
/// When a 3-way content merge resolves to the exact content of `HEAD` (`b`),
/// the file's mtime is preserved, `Auto-merging b` is printed, the index has a
/// clean stage-0 entry, and both incremental and flat walks behave identically.
#[test]
fn merge_subset_modification_preserves_mtime_f1026() {
    let base_b = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
    let ours_b = "1\n2\n3\n4\n5\n5.5\n6\n7\n8\n9\n10\n10.5\n";
    let theirs_b = "1\n2\n3\n4\n5\n5.5\n6\n7\n8\n9\n10\n";

    for strategy in ["recursive", "ort", "resolve"] {
        for incremental in ["1", "0"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            commit_file(p, "b", base_b, "O");

            assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");
            commit_file(p, "b", ours_b, "A b");
            commit_file(p, "a", "a\n", "A a");
            let ours_b_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD:b"], p));

            assert_cli_success(&run_libra_command(&["checkout", "B"], p), "co B");
            commit_file(p, "b", theirs_b, "B b");
            commit_file(p, "c", "c\n", "B c");

            assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
            let stamp =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            fs::File::options()
                .write(true)
                .open(p.join("b"))
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();

            let out = run_libra_command_with_env(
                &["merge", "-s", strategy, "B"],
                p,
                &[("LIBRA_MERGE_INCREMENTAL", incremental)],
            );
            assert_cli_success(
                &out,
                &format!("merge -s {strategy} (incremental={incremental})"),
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("Auto-merging b"),
                "strategy={strategy} inc={incremental}: expected 'Auto-merging b':\n{stdout}"
            );
            assert!(
                stdout.contains(&format!("Merge made by the '{strategy}' strategy.")),
                "strategy={strategy} inc={incremental}: expected strategy banner:\n{stdout}"
            );
            assert_eq!(
                fs::metadata(p.join("b")).unwrap().modified().unwrap(),
                stamp,
                "strategy={strategy} inc={incremental}: mtime of unchanged-content b must be preserved"
            );
            assert_eq!(
                stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD:b"], p)),
                ours_b_oid,
                "HEAD:b must equal A:b"
            );
            assert_eq!(
                stdout_trimmed(&run_libra_command(&["hash-object", "b"], p)),
                ours_b_oid,
                "worktree b must equal A:b"
            );
            let ls = stdout_trimmed(&run_libra_command(&["ls-files", "-s", "b"], p));
            assert_eq!(
                ls.lines().filter(|l| !l.trim().is_empty()).count(),
                1,
                "ls-files -s b must have 1 stage-0 entry:\n{ls}"
            );
            let status = run_libra_command(&["status", "--porcelain"], p);
            assert!(
                status.stdout.is_empty(),
                "working tree must be clean after merge:\n{}",
                String::from_utf8_lossy(&status.stdout)
            );
        }
    }
}

/// MP2-19 AC2-AC4: Conflicted merges, committing merges with unrelated dirty
/// files, fast-forward merges, `-s ours`, and octopus merges all preserve the
/// mtime of unchanged tracked files.
#[test]
fn merge_preserves_mtime_across_conflicts_dirty_and_strategies() {
    let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_042);

    // 1. Conflicted merge preserves mtime of unchanged non-conflicting file.
    let conflict_repo = create_diverged_repo_for_conflict();
    let pc = conflict_repo.path();
    fs::File::options()
        .write(true)
        .open(pc.join("tracked.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(stamp))
        .unwrap();
    let conflict_out = run_libra_command(&["merge", "feature"], pc);
    assert_eq!(conflict_out.status.code(), Some(1), "expected conflict");
    assert_eq!(
        fs::metadata(pc.join("tracked.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        stamp,
        "conflicted merge must preserve mtime of unchanged tracked.txt"
    );

    // 2. Committing merge (NO --no-commit) preserves content & mtime of unrelated dirty file.
    let dirty_repo = create_diverged_repo_clean();
    let pd = dirty_repo.path();
    fs::write(pd.join("base.txt"), "local dirty\n").unwrap();
    fs::File::options()
        .write(true)
        .open(pd.join("base.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(stamp))
        .unwrap();
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], pd),
        "committing merge with unrelated dirty file",
    );
    assert_eq!(
        fs::read_to_string(pd.join("base.txt")).unwrap(),
        "local dirty\n"
    );
    assert_eq!(
        fs::metadata(pd.join("base.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        stamp
    );

    // 3. Fast-forward and `-s ours` preserve mtime of unchanged tracked file.
    for (mode, args) in [
        ("ff", vec!["merge", "feature"]),
        ("ours", vec!["merge", "-s", "ours", "feature"]),
    ] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        commit_file(p, "keep.txt", "keep\n", "base keep");
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "feature"], p),
            "co feature",
        );
        commit_file(p, "feat.txt", "feat\n", "feat");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
        if mode == "ours" {
            commit_file(p, "main.txt", "main\n", "main");
        }
        fs::File::options()
            .write(true)
            .open(p.join("keep.txt"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
        assert_cli_success(&run_libra_command(&args, p), mode);
        assert_eq!(
            fs::metadata(p.join("keep.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            stamp,
            "{mode}: mtime of unchanged keep.txt must be preserved"
        );
    }

    // 4. Octopus merge preserves mtime of unchanged tracked file.
    let octo = create_committed_repo_via_cli();
    let po = octo.path();
    commit_file(po, "keep.txt", "keep\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "b1"], po), "b1");
    assert_cli_success(&run_libra_command(&["branch", "b2"], po), "b2");
    assert_cli_success(&run_libra_command(&["checkout", "b1"], po), "co b1");
    commit_file(po, "b1.txt", "b1\n", "b1");
    assert_cli_success(&run_libra_command(&["checkout", "b2"], po), "co b2");
    commit_file(po, "b2.txt", "b2\n", "b2");
    assert_cli_success(&run_libra_command(&["checkout", "main"], po), "co main");
    fs::File::options()
        .write(true)
        .open(po.join("keep.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(stamp))
        .unwrap();
    assert_cli_success(&run_libra_command(&["merge", "b1", "b2"], po), "octopus");
    assert_eq!(
        fs::metadata(po.join("keep.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        stamp,
        "octopus: mtime of unchanged keep.txt must be preserved"
    );
}

/// MP2-20 (`t/t7606-merge-custom.sh#3`, TC-1998 / DEFER-MP-04):
/// Verbatim custom strategy `git-merge-theirs` using `read-tree --reset -u`
/// updates both index and worktree, records 2 parents, and formats the default
/// merge commit message cleanly.
#[cfg(unix)]
#[test]
fn custom_merge_strategy_t7606_theirs_updates_index_and_worktree() {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "c0.c", "c0\n", "c0");
    assert_cli_success(&run_libra_command(&["branch", "c2"], p), "branch c2");
    commit_file(p, "c1.c", "c1\n", "c1");
    let c1_oid = head_commit(p);

    assert_cli_success(&run_libra_command(&["checkout", "c2"], p), "co c2");
    commit_file(p, "c1.c", "c1c1\n", "c2 modifies c1");
    commit_file(p, "c2.c", "c2\n", "c2 adds c2");
    let c2_oid = head_commit(p);
    let c2_tree = stdout_trimmed(&run_libra_command(&["rev-parse", "c2^{tree}"], p));

    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");

    let bin = tempfile::tempdir().unwrap();
    let libra = env!("CARGO_BIN_EXE_libra");
    let script = bin.path().join("git-merge-theirs");
    // Mirrors Git's `t/t7606-merge-custom.sh` `git-merge-theirs`.
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
set -e
while [ $# -gt 0 ]; do
    case "$1" in
    --) shift; break ;;
    esac
    shift
done
shift
head="$1"
exec {libra} read-tree --reset -u "$head"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let out = run_libra_command_with_env(&["merge", "-s", "theirs", "c2"], p, &[("PATH", &path)]);
    assert_cli_success(&out, "merge -s theirs c2");

    assert_eq!(fs::read_to_string(p.join("c1.c")).unwrap(), "c1c1\n");
    assert_eq!(fs::read_to_string(p.join("c2.c")).unwrap(), "c2\n");
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p)),
        c2_tree
    );
    assert_eq!(commit_parents(p), vec![c1_oid, c2_oid]);
    let subject = stdout_trimmed(&run_libra_command(&["log", "-1", "--format=%s"], p));
    assert!(
        subject.contains("Merge branch 'c2'"),
        "expected default merge message, got: {subject:?}"
    );
    assert!(
        run_libra_command(&["status", "--porcelain"], p)
            .stdout
            .is_empty()
    );
}

/// MP2-20 AC2/AC3: Custom external strategies support multi-head merges,
/// `--no-commit`, `--squash`, `-m`/`--signoff`, and fast-forward parity.
#[cfg(unix)]
#[test]
fn custom_merge_strategy_options_and_multi_head() {
    use std::os::unix::fs::PermissionsExt as _;

    let bin = tempfile::tempdir().unwrap();
    let libra = env!("CARGO_BIN_EXE_libra");
    let script = bin.path().join("git-merge-picklast");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -e\nlast=''\nfor a in \"$@\"; do last=\"$a\"; done\nexec {libra} read-tree --reset -u \"$last\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. Multi-head external strategy creates a 3-parent commit `(HEAD, c2, c3)`.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(p, "base.txt", "base\n", "base");
    assert_cli_success(&run_libra_command(&["branch", "c2"], p), "c2");
    assert_cli_success(&run_libra_command(&["branch", "c3"], p), "c3");
    commit_file(p, "m.txt", "m\n", "m");
    let h0 = head_commit(p);
    assert_cli_success(&run_libra_command(&["checkout", "c2"], p), "co c2");
    commit_file(p, "c2.txt", "c2\n", "c2");
    let c2 = head_commit(p);
    assert_cli_success(&run_libra_command(&["checkout", "c3"], p), "co c3");
    commit_file(p, "c3.txt", "c3\n", "c3");
    let c3 = head_commit(p);
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");

    let multi = run_libra_command_with_env(
        &[
            "merge",
            "-s",
            "picklast",
            "-m",
            "custom multi",
            "--signoff",
            "c2",
            "c3",
        ],
        p,
        &[("PATH", &path)],
    );
    assert_cli_success(&multi, "multi-head external strategy");
    assert_eq!(commit_parents(p), vec![h0, c2, c3]);
    assert_eq!(fs::read_to_string(p.join("c3.txt")).unwrap(), "c3\n");
    let body = stdout_trimmed(&run_libra_command(&["log", "-1", "--format=%B"], p));
    assert!(body.contains("custom multi"), "{body}");
    assert!(body.contains("Signed-off-by:"), "{body}");

    // 2. `--no-commit` and `--squash` with external strategy.
    for (flag, expect_merge_state) in [("--no-commit", true), ("--squash", false)] {
        let r2 = create_committed_repo_via_cli();
        let p2 = r2.path();
        commit_file(p2, "base.txt", "base\n", "base");
        assert_cli_success(&run_libra_command(&["branch", "side"], p2), "side");
        commit_file(p2, "main.txt", "main\n", "main");
        let before = head_commit(p2);
        assert_cli_success(&run_libra_command(&["checkout", "side"], p2), "co side");
        commit_file(p2, "side.txt", "side\n", "side");
        assert_cli_success(&run_libra_command(&["checkout", "main"], p2), "co main");

        let out = run_libra_command_with_env(
            &["merge", "-s", "picklast", flag, "side"],
            p2,
            &[("PATH", &path)],
        );
        assert_cli_success(&out, flag);
        assert_eq!(head_commit(p2), before, "{flag} must not move HEAD");
        assert_eq!(
            p2.join(".libra/merge-state.json").exists(),
            expect_merge_state,
            "{flag} merge-state presence"
        );
        assert_eq!(fs::read_to_string(p2.join("side.txt")).unwrap(), "side\n");
    }
}

/// CSR2-14 (`t/t6415-merge-dir-to-symlink.sh#19-#24`, TC-1929..1931):
/// Dir->symlink and symlink->dir transitions succeed cleanly across `checkout`,
/// `switch`, fast-forward `merge`, `-s resolve`, and `-s recursive`, while an
/// untracked file inside a directory being replaced by a symlink is refused
/// with Git's directory-overwrite diagnostic and `LBR-CONFLICT-002`.
#[cfg(unix)]
#[test]
fn dir_to_symlink_and_symlink_to_dir_checkout_switch_merge_t6415() {
    let temp = tempfile::tempdir().expect("tempdir");
    let p = temp.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    for (rel, content) in [("a/b/c/d", "d\n"), ("a/b-2/c/d", "d2\n"), ("a/x", "x0\n")] {
        let full = p.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, content).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add start");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "start", "--no-verify"], p),
        "commit start",
    );
    assert_cli_success(&run_libra_command(&["tag", "start"], p), "tag start");

    // Branch `sym`: replace dir a/b-2 with symlink -> b.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "sym"], p),
        "switch -c sym",
    );
    fs::remove_dir_all(p.join("a/b-2")).unwrap();
    std::os::unix::fs::symlink("b", p.join("a/b-2")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add sym");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dir to symlink", "--no-verify"], p),
        "commit sym",
    );

    // Switch back and forth between dir (`main`) and symlink (`sym`).
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch main (sym->dir)",
    );
    assert!(fs::symlink_metadata(p.join("a/b-2")).unwrap().is_dir());
    assert_eq!(fs::read_to_string(p.join("a/b-2/c/d")).unwrap(), "d2\n");

    assert_cli_success(
        &run_libra_command(&["checkout", "sym"], p),
        "checkout sym (dir->sym)",
    );
    assert!(
        fs::symlink_metadata(p.join("a/b-2"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(p.join("a/b-2")).unwrap(), Path::new("b"));

    // Fast-forward merge dir -> symlink on `ff_branch`.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ff_branch", "main"], p),
        "switch -c ff_branch",
    );
    // Untracked file inside a/b-2 must block dir->symlink with Git's directory diagnostic.
    fs::write(p.join("a/b-2/untracked.txt"), "keep me\n").unwrap();
    let blocked = run_libra_command(&["merge", "sym"], p);
    assert!(
        !blocked.status.success(),
        "untracked in dir must block FF dir->symlink"
    );
    let blocked_stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        blocked_stderr
            .contains("Updating the following directories would lose untracked files in them:"),
        "expected Git directory-overwrite diagnostic:\n{blocked_stderr}"
    );
    assert!(
        blocked_stderr.contains("LBR-CONFLICT-002"),
        "{blocked_stderr}"
    );
    assert_eq!(
        fs::read_to_string(p.join("a/b-2/untracked.txt")).unwrap(),
        "keep me\n"
    );

    fs::remove_file(p.join("a/b-2/untracked.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["merge", "sym"], p),
        "FF merge dir->sym",
    );
    assert!(
        fs::symlink_metadata(p.join("a/b-2"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Diverged 3-way merge (`-s resolve` and `-s recursive`) dir -> symlink AND symlink -> dir.
    for strategy in ["resolve", "recursive"] {
        let b_dir = format!("div_dir_{strategy}");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", &b_dir, "main"], p),
            "switch div_dir",
        );
        commit_file(p, "a/x", &format!("x-{strategy}\n"), "edit a/x");
        assert_cli_success(
            &run_libra_command(&["merge", "-s", strategy, "sym"], p),
            &format!("3-way dir->sym ({strategy})"),
        );
        assert!(
            fs::symlink_metadata(p.join("a/b-2"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(p.join("a/b-2")).unwrap(), Path::new("b"));
        assert!(fs::symlink_metadata(p.join("a/b/c/d")).unwrap().is_file());

        // Reverse: starting on symlink branch, merge commit that restored dir a/b-2.
        let b_rev = format!("div_rev_{strategy}");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", &b_rev, "sym"], p),
            "switch div_rev",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", &format!("{b_rev}_back"), "sym"], p),
            "switch rev_back",
        );
        assert_cli_success(&run_libra_command(&["rm", "a/b-2"], p), "rm a/b-2");
        fs::create_dir_all(p.join("a/b-2/c")).unwrap();
        fs::write(p.join("a/b-2/c/d"), "restored\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A"], p), "add restored dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "symlink to dir", "--no-verify"], p),
            "commit restored dir",
        );
        assert_cli_success(&run_libra_command(&["switch", &b_rev], p), "back to b_rev");
        commit_file(p, "a/x", &format!("x-rev-{strategy}\n"), "edit a/x rev");
        assert_cli_success(
            &run_libra_command(&["merge", "-s", strategy, &format!("{b_rev}_back")], p),
            &format!("3-way sym->dir ({strategy})"),
        );
        assert!(fs::symlink_metadata(p.join("a/b-2")).unwrap().is_dir());
        assert_eq!(
            fs::read_to_string(p.join("a/b-2/c/d")).unwrap(),
            "restored\n"
        );
    }
}

#[test]
fn merge_sparse_checkout_preflight_valueless_and_invalid_config_fail_closed() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "main"], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "email",
    );
    fs::write(p.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Create diverged branch `side` that modifies `base.txt` and adds out-of-cone `sub/side.txt`.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch side",
    );
    fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    fs::write(p.join("sub/side.txt"), "side\n").expect("write sub/side");
    fs::write(p.join("base.txt"), "side-base\n").expect("edit base on side");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side edit", "--no-verify"], p),
        "commit side",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("main.txt"), "main\n").expect("write main");
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main",
    );
    let head_before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // 1. Malformed `core.sparseCheckout` must fail closed instead of defaulting to `false`.
    let invalid = run_libra_command(&["-c", "core.sparseCheckout=notabool", "merge", "side"], p);
    assert!(
        !invalid.status.success(),
        "malformed core.sparseCheckout must fail closed; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&invalid.stdout),
        String::from_utf8_lossy(&invalid.stderr),
    );
    let invalid_err = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        invalid_err.contains("core.sparseCheckout"),
        "expected core.sparseCheckout config error, got: {invalid_err}"
    );
    let head_after_invalid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after_invalid, head_before, "HEAD must not move");

    // 2. Valueless `-c core.sparseCheckout` is treated as `true` (CFP-17: general
    // sparse merge succeeds while honoring root-only cone defaults, setting
    // `skip-worktree` on out-of-cone `sub/side.txt` instead of materializing it).
    assert_cli_success(
        &run_libra_command(&["-c", "core.sparseCheckout", "merge", "side"], p),
        "merge with valueless -c core.sparseCheckout",
    );
    assert!(
        !p.join("sub/side.txt").exists(),
        "valueless -c core.sparseCheckout must keep out-of-cone sub/side.txt unmaterialized"
    );
    assert!(
        super::skip_worktree_set(p, "sub/side.txt"),
        "valueless -c core.sparseCheckout must mark sub/side.txt skip-worktree"
    );
    assert_eq!(
        fs::read_to_string(p.join("base.txt")).expect("read base.txt"),
        "side-base\n"
    );
}

/// CSR2-01 AC5 (#551): Conflicted merge in a sparse checkout materializes
/// conflicting entries to disk even when outside the active sparse cone, while
/// clean out-of-cone entries retain `skip-worktree` and stay absent from disk.
#[test]
fn csr2_01_sparse_merge_conflict_materializes_outside_cone() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "main"], p),
        "init",
    );
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("out")).expect("mkdir out");
    fs::write(p.join("top.txt"), "top\n").expect("write top");
    fs::write(p.join("out/conflict.txt"), "base\n").expect("write conflict base");
    fs::write(p.join("out/clean.txt"), "clean-base\n").expect("write clean base");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch side",
    );
    fs::write(p.join("out/conflict.txt"), "side-version\n").expect("edit side conflict");
    fs::write(p.join("out/clean.txt"), "clean-side\n").expect("edit side clean");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], p),
        "commit side",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("out/conflict.txt"), "main-version\n").expect("edit main conflict");
    assert_cli_success(
        &run_libra_command(&["add", "out/conflict.txt"], p),
        "add main",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );

    // Enable root-only cone sparse checkout (`out/` is outside the cone).
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "true"], p),
        "core.sparseCheckout=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckoutCone", "true"], p),
        "core.sparseCheckoutCone=true",
    );
    fs::create_dir_all(p.join(".libra/info")).expect("mkdir info");
    fs::write(p.join(".libra/info/sparse-checkout"), "/*\n!/*/\n").expect("write sparse-checkout");
    for sp in ["out/conflict.txt", "out/clean.txt"] {
        assert_cli_success(
            &run_libra_command(&["update-index", "--skip-worktree", sp], p),
            "mark skip-worktree",
        );
    }
    fs::remove_dir_all(p.join("out")).expect("prune out/");

    let merge = run_libra_command(&["merge", "side"], p);
    assert_eq!(
        merge.status.code(),
        Some(1),
        "conflicting sparse merge must exit 1; stderr={}",
        String::from_utf8_lossy(&merge.stderr)
    );

    // Conflicting out-of-cone file MUST be materialized with conflict markers!
    let conflict_body =
        fs::read_to_string(p.join("out/conflict.txt")).expect("out/conflict.txt must materialize");
    assert!(
        conflict_body.contains("<<<<<<<")
            && conflict_body.contains("main-version")
            && conflict_body.contains("side-version")
            && conflict_body.contains(">>>>>>>"),
        "expected conflict markers in out/conflict.txt:\n{conflict_body}"
    );

    // Clean out-of-cone file MUST stay unmaterialized with `skip-worktree`!
    assert!(
        !p.join("out/clean.txt").exists(),
        "clean out-of-cone out/clean.txt must stay absent from disk"
    );
    assert!(
        super::skip_worktree_set(p, "out/clean.txt"),
        "clean out-of-cone out/clean.txt must stay skip-worktree"
    );
}
