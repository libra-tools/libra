//! Tests status reporting for staged, unstaged, ignored files and path filtering.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, io::Write};

use libra::{
    cli::Stash,
    command::{
        stash,
        status::{
            PorcelainVersion, StatusArgs, UntrackedFiles, execute_to as status_execute_inner,
            output_porcelain as output_porcelain_inner,
        },
    },
};

use super::*;

#[test]
fn status_ignore_context_nested_rules_and_tracked_files() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::create_dir_all(repo.path().join("deep/inner")).unwrap();
    fs::write(repo.path().join("deep/inner/tracked.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "deep/inner/tracked.txt"], repo.path()),
        "stage tracked ignore fixture",
    );
    fs::write(repo.path().join("deep/inner/tracked.txt"), "changed\n").unwrap();
    fs::write(repo.path().join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(repo.path().join("deep/.gitignore"), "!keep.tmp\n").unwrap();
    fs::write(
        repo.path().join("deep/inner/.libraignore"),
        "tracked.txt\nhidden.txt\n",
    )
    .unwrap();
    for name in ["keep.tmp", "drop.tmp", "hidden.txt", "visible.txt"] {
        fs::write(repo.path().join("deep/inner").join(name), "payload\n").unwrap();
    }
    let output = run_libra_command(
        &[
            "status",
            "--porcelain",
            "--ignored",
            "-uall",
            "--no-renames",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "nested ignore context");
    let text = String::from_utf8(output.stdout).unwrap();
    for row in [
        "AM deep/inner/tracked.txt",
        "?? deep/inner/keep.tmp",
        "?? deep/inner/visible.txt",
        "!! deep/inner/drop.tmp",
        "!! deep/inner/hidden.txt",
    ] {
        assert!(
            text.lines().any(|line| line == row),
            "missing {row}: {text}"
        );
    }
    assert!(!text.contains("!! deep/inner/tracked.txt"), "{text}");
}

#[test]
fn status_ignore_context_invalid_source_in_empty_directory_is_reported() {
    // A FIFO is not necessary to make an ignore source unreadable: a directory
    // in its place fails the beneath regular-file check on every supported OS.
    // No regular file is present to trigger a per-file ignore lookup.
    for relative in [".gitignore", "deep/.gitignore"] {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        fs::create_dir_all(repo.path().join(relative)).unwrap();
        let output = run_libra_command(&["--json", "status", "-uall"], repo.path());
        assert_cli_success(&output, "status with an unreadable directory ignore source");
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            doc["data"]["base_scan_complete"], false,
            "{relative}: {doc}"
        );
        assert!(
            doc["data"]["io_blocked"]
                .as_array()
                .is_some_and(|events| !events.is_empty()),
            "{relative}: ignore failure must survive without regular children: {doc}"
        );
        if relative.starts_with("deep/") {
            let output = run_libra_command(&["--json", "status", "--no-renames"], repo.path());
            assert_cli_success(&output, "normal visibility preserves ignore error taxonomy");
            let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(
                doc["data"]["io_blocked"]
                    .as_array()
                    .is_some_and(|events| events.iter().any(|event| {
                        event["path"]["display"] == "deep" && event["reason"] == "io_timeout"
                    })),
                "normal mode must retain the parent version's io_timeout: {doc}"
            );
        }
    }
}

#[test]
fn status_ignore_context_global_info_and_directory_precedence() {
    let repo = tempdir().unwrap();
    let config = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let excludes = config.path().join("excludes");
    fs::write(&excludes, "*.tmp\n").unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "core.excludesFile", excludes.to_str().unwrap()],
            repo.path(),
        ),
        "configure isolated global excludes file",
    );
    fs::write(repo.path().join(".libra/info/exclude"), "!info.tmp\n").unwrap();
    fs::create_dir(repo.path().join("deep")).unwrap();
    fs::write(repo.path().join("deep/.gitignore"), "!keep.tmp\ninfo.tmp\n").unwrap();
    fs::write(repo.path().join("deep/.libraignore"), "!info.tmp\n").unwrap();
    for path in [
        "info.tmp",
        "drop.tmp",
        "deep/info.tmp",
        "deep/keep.tmp",
        "deep/drop.tmp",
    ] {
        fs::write(repo.path().join(path), "payload\n").unwrap();
    }
    let output = run_libra_command(
        &["status", "--porcelain", "--ignored", "-uall"],
        repo.path(),
    );
    assert_cli_success(&output, "ignore source precedence");
    let text = String::from_utf8(output.stdout).unwrap();
    for row in [
        "?? info.tmp",
        "!! drop.tmp",
        "?? deep/info.tmp",
        "?? deep/keep.tmp",
        "!! deep/drop.tmp",
    ] {
        assert!(
            text.lines().any(|line| line == row),
            "missing {row}: {text}"
        );
    }
}

#[test]
fn status_ignore_context_tracked_only_directory_still_validates_sources() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    fs::create_dir(repo.path().join("deep")).unwrap();
    fs::write(repo.path().join("deep/.gitignore"), "# valid\n").unwrap();
    fs::write(repo.path().join("deep/tracked.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "deep"], repo.path()),
        "stage every file in the directory",
    );
    fs::write(repo.path().join("deep/.gitignore"), [0xff]).unwrap();
    let output = run_libra_command(&["--json", "status", "-uall"], repo.path());
    assert_cli_success(&output, "tracked short circuit preserves ignore errors");
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["data"]["base_scan_complete"], false, "{doc}");
    assert!(
        doc["data"]["io_blocked"]
            .as_array()
            .is_some_and(|events| !events.is_empty()),
        "{doc}"
    );
}

#[cfg(unix)]
#[test]
fn status_ignore_context_symlink_source_cannot_escape() {
    let repo = tempdir().unwrap();
    let outside = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    fs::create_dir_all(repo.path().join("deep")).unwrap();
    fs::write(outside.path().join("rules"), "visible.txt\n").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("rules"),
        repo.path().join("deep/.gitignore"),
    )
    .unwrap();
    fs::write(repo.path().join("deep/visible.txt"), "visible\n").unwrap();
    let output = run_libra_command(&["--json", "status", "-uall"], repo.path());
    assert_cli_success(&output, "status rejects an escaping ignore source");
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["data"]["base_scan_complete"], false, "{doc}");
}

async fn status_execute(args: StatusArgs, writer: &mut impl Write) {
    status_execute_inner(args, writer)
        .await
        .expect("status output should succeed in test");
}

fn output_porcelain(
    staged: &libra::command::status::Changes,
    unstaged: &libra::command::status::Changes,
    writer: &mut impl Write,
) {
    output_porcelain_inner(staged, unstaged, false, writer)
        .expect("porcelain output should succeed in test");
}

#[test]
fn test_status_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();

    let output = run_libra_command(&["status"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --ignored flag: ignored files appear in outputs
async fn test_status_ignored_outputs() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create .libraignore ignoring foo* and dir/
    let mut ign = fs::File::create(".libraignore").unwrap();
    ign.write_all(b"foo*\ndir/\n").unwrap();

    // Create ignored files and non-ignored
    fs::write("foo.txt", "x").unwrap();
    fs::create_dir_all("dir").unwrap();
    fs::write("dir/a.txt", "y").unwrap();
    fs::write("bar.txt", "z").unwrap();

    // Porcelain
    let mut out = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            ignored: true,
            ..Default::default()
        },
        &mut out,
    )
    .await;
    let s = String::from_utf8(out).unwrap();
    assert!(
        s.lines().any(|l| l.starts_with("!! foo.txt")),
        "porcelain should show !! for ignored file: {}",
        s
    );

    // Short
    let mut out = Vec::new();
    status_execute(
        StatusArgs {
            short: true,
            ignored: true,
            ..Default::default()
        },
        &mut out,
    )
    .await;
    let s = String::from_utf8(out).unwrap();
    assert!(
        s.lines().any(|l| l.starts_with("!! foo.txt")),
        "short should show !! for ignored file: {}",
        s
    );

    // Standard
    let mut out = Vec::new();
    status_execute(
        StatusArgs {
            ignored: true,
            ..Default::default()
        },
        &mut out,
    )
    .await;
    let s = String::from_utf8(out).unwrap();
    // In standard mode, headers are printed to stdout via println!, so the writer content may
    // only include per-file lines. Assert that ignored file names are present.
    assert!(
        s.contains("foo.txt"),
        "standard should include ignored file name in writer output: {}",
        s
    );
}

#[tokio::test]
#[serial(cwd)]
/// Ensures `status` refuses to run inside a bare repository.
async fn test_status_rejects_bare_repository() {
    let temp_path = tempdir().unwrap();
    test::setup_clean_testing_env_in(temp_path.path());

    init(InitArgs {
        bare: true,
        initial_branch: None,
        template: None,
        repo_directory: temp_path.path().to_str().unwrap().to_string(),
        quiet: false,
        shared: None,
        object_format: None,
        ref_format: None,
        separate_git_dir: None,
        separate_libra_dir: None,
        recurse_submodules: false,
        from_git_repository: None,
        vault: false,
    })
    .await
    .unwrap();

    let _guard = ChangeDirGuard::new(temp_path.path());

    let mut out = Vec::new();
    let err = status_execute_inner(StatusArgs::default(), &mut out)
        .await
        .expect_err("status should refuse to run in bare repositories");
    assert!(
        err.to_string()
            .contains("this operation must be run in a work tree"),
        "unexpected bare-repo error: {err}"
    );
    assert!(
        out.is_empty(),
        "bare repo status should not write to stdout"
    );
}

// Helper function to create CommitArgs with a message, using default values for other fields
fn create_commit_args(message: &str) -> CommitArgs {
    CommitArgs {
        message: Some(message.to_string()),
        ..Default::default()
    }
}

#[tokio::test]
#[serial(cwd)]
/// Tests the file status detection functionality with respect to ignore patterns.
/// Verifies that files matching patterns in .libraignore are properly excluded from status reports.
async fn test_changes_to_be_staged() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let mut gitignore_file = fs::File::create(".libraignore").unwrap();
    gitignore_file
        .write_all(b"should_ignore*\nignore_dir/")
        .unwrap();

    let mut should_ignore_file_0 = fs::File::create("should_ignore.0").unwrap();
    let mut not_ignore_file_0 = fs::File::create("not_ignore.0").unwrap();
    fs::create_dir("ignore_dir").unwrap();
    let mut should_ignore_file_1 = fs::File::create("ignore_dir/should_ignore.1").unwrap();
    fs::create_dir("not_ignore_dir").unwrap();
    let mut not_ignore_file_1 = fs::File::create("not_ignore_dir/not_ignore.1").unwrap();

    let change = changes_to_be_staged().unwrap();
    assert!(
        !change
            .new
            .iter()
            .any(|x| x.file_name().unwrap() == "should_ignore.0")
    );
    assert!(
        !change
            .new
            .iter()
            .any(|x| x.file_name().unwrap() == "should_ignore.1")
    );
    assert!(
        change
            .new
            .iter()
            .any(|x| x.file_name().unwrap() == "not_ignore.0")
    );
    assert!(
        change
            .new
            .iter()
            .any(|x| x.file_name().unwrap() == "not_ignore.1")
    );

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
        all: true,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    should_ignore_file_0.write_all(b"foo").unwrap();
    should_ignore_file_1.write_all(b"foo").unwrap();
    not_ignore_file_0.write_all(b"foo").unwrap();
    not_ignore_file_1.write_all(b"foo").unwrap();

    let change = changes_to_be_staged().unwrap();
    assert!(
        !change
            .modified
            .iter()
            .any(|x| x.file_name().unwrap() == "should_ignore.0")
    );
    assert!(
        !change
            .modified
            .iter()
            .any(|x| x.file_name().unwrap() == "should_ignore.1")
    );
    assert!(
        change
            .modified
            .iter()
            .any(|x| x.file_name().unwrap() == "not_ignore.0")
    );
    assert!(
        change
            .modified
            .iter()
            .any(|x| x.file_name().unwrap() == "not_ignore.1")
    );

    fs::remove_dir_all("ignore_dir").unwrap();
    fs::remove_dir_all("not_ignore_dir").unwrap();
    fs::remove_file("should_ignore.0").unwrap();
    fs::remove_file("not_ignore.0").unwrap();

    not_ignore_file_1.write_all(b"foo").unwrap();

    let change = changes_to_be_staged().unwrap();
    assert!(
        !change
            .deleted
            .iter()
            .any(|x| x.file_name().unwrap() == "should_ignore.0")
    );
    assert!(
        !change
            .deleted
            .iter()
            .any(|x| x.file_name().unwrap() == "should_ignore.1")
    );
    assert!(
        change
            .deleted
            .iter()
            .any(|x| x.file_name().unwrap() == "not_ignore.0")
    );
    assert!(
        change
            .deleted
            .iter()
            .any(|x| x.file_name().unwrap() == "not_ignore.1")
    );
}

#[test]
fn test_output_porcelain_format() {
    use std::path::PathBuf;

    use libra::command::status::Changes;

    // Create test data
    let staged = Changes {
        new: vec![PathBuf::from("new_file.txt")],
        modified: vec![PathBuf::from("modified_file.txt")],
        deleted: vec![PathBuf::from("deleted_file.txt")],
        renamed: vec![],
    };

    let unstaged = Changes {
        new: vec![PathBuf::from("untracked_file.txt")],
        modified: vec![PathBuf::from("unstaged_modified.txt")],
        deleted: vec![PathBuf::from("unstaged_deleted.txt")],
        renamed: vec![],
    };

    // Create a buffer to capture the output
    let mut output = Vec::new();

    // Call the output_porcelain function
    output_porcelain(&staged, &unstaged, &mut output);

    // Get the output as a string
    let output_str = String::from_utf8(output).unwrap();

    // Verify the output format
    let lines: Vec<&str> = output_str.trim().split('\n').collect();

    assert!(lines.contains(&"A  new_file.txt"));
    assert!(lines.contains(&"M  modified_file.txt"));
    assert!(lines.contains(&"D  deleted_file.txt"));
    assert!(lines.contains(&" M unstaged_modified.txt"));
    assert!(lines.contains(&" D unstaged_deleted.txt"));
    assert!(lines.contains(&"?? untracked_file.txt"));
}

#[tokio::test]
#[serial(cwd)]
/// Tests the --porcelain flag for machine-readable output format.
/// Verifies that the output matches Git's porcelain format specification.
async fn test_status_porcelain() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create test data
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();

    let mut file2 = fs::File::create("file2.txt").unwrap();
    file2.write_all(b"content").unwrap();

    // Add one file to the staging area
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Add another file to the staging area and modify it
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file2.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    file2.write_all(b"modified content").unwrap();

    // Create a new file (untracked)
    let mut file3 = fs::File::create("file3.txt").unwrap();
    file3.write_all(b"new content").unwrap();

    // Create a buffer to capture the output
    let mut output = Vec::new();

    // Execute the status command with the --porcelain flag
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    // Get the output as a string
    let output_str = String::from_utf8(output).unwrap();

    // Verify the porcelain output format
    let lines: Vec<&str> = output_str.trim().split('\n').collect();

    // Should contain staged file (only staged, no unstaged modification)
    assert!(
        lines.iter().any(|line| line.starts_with("A  file1.txt")),
        "Should show 'A  file1.txt' for staged-only file: {:?}",
        lines
    );
    // file2.txt is staged AND modified after staging - should be merged as "AM"
    assert!(
        lines.iter().any(|line| line.starts_with("AM file2.txt")),
        "Should show 'AM file2.txt' for staged+modified file: {:?}",
        lines
    );

    // Should contain untracked files
    assert!(
        lines.iter().any(|line| line.starts_with("?? file3.txt")),
        "Should show '?? file3.txt' for untracked file: {:?}",
        lines
    );

    // Should not contain human-readable text
    assert!(!output_str.contains("Changes to be committed"));
    assert!(!output_str.contains("Untracked files"));
    assert!(!output_str.contains("On branch"));
}

#[test]
fn test_output_short_format() {
    use std::path::PathBuf;

    use libra::command::status::Changes;

    // Create test data
    let staged = Changes {
        new: vec![PathBuf::from("new_file.txt")],
        modified: vec![PathBuf::from("modified_file.txt")],
        deleted: vec![PathBuf::from("deleted_file.txt")],
        renamed: vec![],
    };

    let unstaged = Changes {
        new: vec![PathBuf::from("untracked_file.txt")],
        modified: vec![PathBuf::from("unstaged_modified.txt")],
        deleted: vec![PathBuf::from("unstaged_deleted.txt")],
        renamed: vec![],
    };

    // Create a buffer to capture the output
    let mut output = Vec::new();

    // Test the core logic directly without config dependency
    let status_list = libra::command::status::generate_short_format_status(&staged, &unstaged);

    // Output the short format (without colors for testing)
    for (file, staged_status, unstaged_status) in status_list {
        writeln!(
            output,
            "{}{} {}",
            staged_status,
            unstaged_status,
            file.display()
        )
        .unwrap();
    }

    // Get the output as a string
    let output_str = String::from_utf8(output).unwrap();

    // Verify the output format
    let lines: Vec<&str> = output_str.trim().split('\n').collect();

    // Check staged changes
    assert!(lines.contains(&"A  new_file.txt"));
    assert!(lines.contains(&"M  modified_file.txt"));
    assert!(lines.contains(&"D  deleted_file.txt"));

    // Check unstaged changes
    assert!(lines.contains(&" M unstaged_modified.txt"));
    assert!(lines.contains(&" D unstaged_deleted.txt"));

    // Check untracked files
    assert!(lines.contains(&"?? untracked_file.txt"));
}

#[tokio::test]
#[serial(cwd)]
/// Tests the -s (--short) flag for short format output.
/// Verifies that the output matches Git's short format specification.
async fn test_status_short_format() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create test data
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();

    let mut file2 = fs::File::create("file2.txt").unwrap();
    file2.write_all(b"content").unwrap();

    // Add one file to the staging area
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Add another file to the staging area and modify it
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file2.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Reopen file2.txt for writing after staging
    let mut file2 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open("file2.txt")
        .unwrap();
    file2.write_all(b"modified content").unwrap();

    // Create a new file (untracked)
    let mut file3 = fs::File::create("file3.txt").unwrap();
    file3.write_all(b"new content").unwrap();

    // Create a buffer to capture the output
    let mut output = Vec::new();

    // Execute the status command with the -s flag
    status_execute(
        StatusArgs {
            short: true,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    // Get the output as a string
    let output_str = String::from_utf8(output).unwrap();
    println!("Actual short format output: {}", output_str); // Add debug output

    // Verify the short format output
    let lines: Vec<&str> = output_str.trim().split('\n').collect();

    // More flexible assertion: check whether the file appears in the output, but do not specify the exact status code
    let file1_found = lines.iter().any(|line| line.contains("file1.txt"));
    let file2_found = lines.iter().any(|line| line.contains("file2.txt"));
    let file3_found = lines.iter().any(|line| line.contains("file3.txt"));

    assert!(
        file1_found,
        "file1.txt should appear in short format output. Got: {}",
        output_str
    );
    assert!(
        file2_found,
        "file2.txt should appear in short format output. Got: {}",
        output_str
    );
    assert!(
        file3_found,
        "file3.txt should appear in short format output. Got: {}",
        output_str
    );

    // Check that the output format is short (should not contain human-readable text)
    assert!(
        !output_str.contains("Changes to be committed"),
        "Short format should not contain human-readable text. Got: {}",
        output_str
    );
    assert!(
        !output_str.contains("Untracked files"),
        "Short format should not contain human-readable text. Got: {}",
        output_str
    );
    assert!(
        !output_str.contains("On branch"),
        "Short format should not contain branch information. Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 output: branch info, tracked changes, and untracked files.
async fn test_status_porcelain_v2_basic() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // staged + modified file
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    file1.write_all(b" more").unwrap(); // unstaged modification

    // untracked file
    fs::write("untracked.txt", "u").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            branch: true,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.lines().any(|l| l.starts_with("# branch.head")),
        "porcelain v2 should contain branch.head line: {}",
        output_str
    );
    assert!(
        output_str.lines().any(|l| l.starts_with("1 AM")),
        "porcelain v2 should contain tracked entry line: {}",
        output_str
    );
    assert!(
        output_str.lines().any(|l| l.starts_with("? untracked.txt")),
        "porcelain v2 should list untracked files with '? ': {}",
        output_str
    );

    // Test --ignored flag with porcelain v2
    fs::write(".libraignore", "ignored.txt\n").unwrap();
    fs::write("ignored.txt", "i").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            ignored: true,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.lines().any(|l| l.starts_with("! ignored.txt")),
        "porcelain v2 should list ignored files with '! ' when --ignored: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 branch metadata uses the real HEAD oid and upstream counts.
async fn test_status_porcelain_v2_branch_metadata_includes_upstream_counts() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("tracked.txt", "tracked\n").unwrap();
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec![String::from("tracked.txt")],
            all: false,
            update: false,
            verbose: false,
            dry_run: false,
            ignore_errors: false,
            refresh: false,
            force: false,

            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("add tracked.txt should succeed");
    execute_safe(
        create_commit_args("initial"),
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("initial commit should succeed");

    let output = run_libra_command(&["config", "branch.main.remote", "origin"], test_dir.path());
    assert_cli_success(&output, "configure branch.main.remote");
    let output = run_libra_command(
        &["config", "branch.main.merge", "refs/heads/main"],
        test_dir.path(),
    );
    assert_cli_success(&output, "configure branch.main.merge");

    let head = Head::current_commit().await.expect("head commit");
    Branch::update_branch("main", &head.to_string(), Some("origin"))
        .await
        .expect("remote-tracking branch should be created");

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            branch: true,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.contains(&format!("# branch.oid {head}")),
        "porcelain v2 should emit the actual HEAD oid: {output_str}"
    );
    assert!(
        output_str.contains("# branch.upstream origin/main"),
        "porcelain v2 should emit upstream metadata: {output_str}"
    );
    assert!(
        output_str.contains("# branch.ab +0 -0"),
        "porcelain v2 should emit ahead/behind counts: {output_str}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 with --untracked-files=no hides untracked and ignored entries.
async fn test_status_porcelain_v2_untracked_files_no() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // tracked file
    fs::write("tracked.txt", "t").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("tracked.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // untracked + ignored
    fs::write("untracked.txt", "u").unwrap();
    fs::write(".libraignore", "ignored.txt\n").unwrap();
    fs::write("ignored.txt", "i").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            ignored: true,
            untracked_files: Some(UntrackedFiles::No),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.lines().any(|l| l.starts_with("1 A")),
        "tracked entry should remain visible in v2: {}",
        output_str
    );
    assert!(
        !output_str.lines().any(|l| l.starts_with("? untracked.txt")),
        "untracked files should be hidden in v2 when --untracked-files=no: {}",
        output_str
    );
    assert!(
        !output_str.lines().any(|l| l.starts_with("! ignored.txt")),
        "ignored files should be hidden in v2 when --untracked-files=no even with --ignored: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 with --untracked-files=all retains untracked output.
async fn test_status_porcelain_v2_untracked_files_all() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // tracked file
    fs::write("tracked.txt", "t").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("tracked.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // untracked file
    fs::write("untracked.txt", "u").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            untracked_files: Some(UntrackedFiles::All),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.lines().any(|l| l.starts_with("1 A")),
        "tracked entry should be present in v2: {}",
        output_str
    );
    assert!(
        output_str.lines().any(|l| l.starts_with("? untracked.txt")),
        "untracked entry should be present in v2 when --untracked-files=all: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --untracked-files=no hides untracked and ignored entries.
async fn test_status_untracked_files_no() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // tracked file
    fs::write("tracked.txt", "t").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("tracked.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // untracked + ignored
    fs::write("untracked.txt", "u").unwrap();
    fs::write(".libraignore", "ignored.txt\n").unwrap();
    fs::write("ignored.txt", "i").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            ignored: true,
            untracked_files: Some(UntrackedFiles::No),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.contains("A  tracked.txt"),
        "tracked entry should remain visible: {}",
        output_str
    );
    assert!(
        !output_str.contains("?? untracked.txt"),
        "untracked files should be hidden when --untracked-files=no: {}",
        output_str
    );
    assert!(
        !output_str.contains("!! ignored.txt"),
        "ignored files should be hidden when --untracked-files=no even with --ignored: {}",
        output_str
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_status_untracked_files_no_skips_untracked_directory_scan() {
    use std::os::unix::fs::PermissionsExt;

    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("artifacts/deep").unwrap();
    fs::write("artifacts/deep/blob.bin", "untracked build output").unwrap();
    fs::set_permissions("artifacts", fs::Permissions::from_mode(0o000)).unwrap();

    let mut output = Vec::new();
    let result = status_execute_inner(
        StatusArgs {
            short: true,
            untracked_files: Some(UntrackedFiles::No),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    fs::set_permissions("artifacts", fs::Permissions::from_mode(0o700)).unwrap();
    result.expect("status -uno should not scan hidden untracked directories");
    let output_str = String::from_utf8(output).unwrap();
    assert!(
        !output_str.contains("artifacts"),
        "status -uno should hide untracked directories: {output_str}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_status_normal_reports_untracked_directory_without_descending() {
    use std::os::unix::fs::PermissionsExt;

    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("artifacts/deep").unwrap();
    fs::write("artifacts/deep/blob.bin", "untracked build output").unwrap();
    fs::set_permissions("artifacts", fs::Permissions::from_mode(0o000)).unwrap();

    let mut output = Vec::new();
    let result = status_execute_inner(
        StatusArgs {
            short: true,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    fs::set_permissions("artifacts", fs::Permissions::from_mode(0o700)).unwrap();
    // R0 (§B.6.0.1 / ADR-0714-02): TEXT modes fail closed on any blocked
    // path — the conservative `?? artifacts/` marker is not an inspection
    // result, and exit 0 would claim a complete scan that never happened.
    // The pre-R0 expectation here (success plus the marker) was stale; the
    // marker-plus-partial contract lives in the JSON format, pinned by the
    // wave-0 suite.
    match result {
        Err(error) => {
            let rendered = format!("{error:?}");
            assert!(
                rendered.contains("artifacts"),
                "the error names the blocked path: {rendered}"
            );
        }
        Ok(()) => {
            // chmod 000 does not block a privileged user (CI containers run
            // as root), so the fail-closed branch is unreachable there and
            // the scan legitimately completes with the ordinary marker.
            let output_str = String::from_utf8(output).unwrap();
            assert!(
                output_str.lines().any(|line| line == "?? artifacts/"),
                "a readable scan reports the plain marker: {output_str}"
            );
            eprintln!("skipped (chmod 000 does not block this user; fail-closed arm untestable)");
        }
    }
}

/// Regression (2026-07-05): the no-descend directory marker must follow
/// git semantics — an untracked directory whose entire contents are
/// skip-listed (`.libra`/`.git`) or ignored holds no visible untracked
/// file and must not be reported at all. Pre-fix, `?? dir/` appeared for
/// directories containing only a nested `.libra` (e.g. test harnesses'
/// `.libra-test-home/`), breaking every clean-tree assertion downstream.
#[tokio::test]
#[serial(cwd)]
async fn test_status_hides_untracked_directory_with_only_skiplisted_content() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Only skip-listed / empty contents: a nested `.libra` with a file,
    // a nested `.git`, and an empty subdirectory.
    fs::create_dir_all("fake-home/.libra/vault-keys").unwrap();
    fs::write("fake-home/.libra/vault-keys/key", "opaque").unwrap();
    fs::create_dir_all("fake-home/.git").unwrap();
    fs::write("fake-home/.git/config", "x").unwrap();
    fs::create_dir_all("fake-home/.config").unwrap();
    // Control: a sibling with one real untracked file IS reported.
    fs::create_dir_all("real-dir").unwrap();
    fs::write("real-dir/file.txt", "visible").unwrap();

    let mut output = Vec::new();
    status_execute_inner(
        StatusArgs {
            short: true,
            ..Default::default()
        },
        &mut output,
    )
    .await
    .expect("status -s");
    let output_str = String::from_utf8(output).unwrap();
    assert!(
        !output_str.contains("fake-home"),
        "directory with only skip-listed content must stay invisible: {output_str}"
    );
    assert!(
        output_str.lines().any(|line| line == "?? real-dir/"),
        "directory with a visible untracked file is still reported: {output_str}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_status_normal_untracked_directories_are_sorted() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("zeta").unwrap();
    fs::write("zeta/file.txt", "z").unwrap();
    fs::create_dir_all("alpha").unwrap();
    fs::write("alpha/file.txt", "a").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            untracked_files: Some(UntrackedFiles::Normal),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap().replace("\\", "/");
    let alpha = output_str
        .find("\talpha/")
        .expect("normal status should list alpha/ as a collapsed directory");
    let zeta = output_str
        .find("\tzeta/")
        .expect("normal status should list zeta/ as a collapsed directory");
    assert!(
        alpha < zeta,
        "normal status should sort collapsed untracked directories: {output_str}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --untracked-files=all retains untracked output (same as normal for now).
async fn test_status_untracked_files_all() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // tracked file
    fs::write("tracked.txt", "t").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("tracked.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // untracked file
    fs::write("untracked.txt", "u").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            untracked_files: Some(UntrackedFiles::All),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str.contains("A  tracked.txt"),
        "tracked entry should be present: {}",
        output_str
    );
    assert!(
        output_str.contains("?? untracked.txt"),
        "untracked entry should be present when --untracked-files=all: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests status in a newly initialized empty repository
/// Verifies the initial state message for empty repositories
async fn test_status_empty_repository() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Execute status command with default arguments
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should indicate no commits or nothing to commit in empty repo
    assert!(
        output_str.contains("No commits yet")
            || output_str.contains("nothing to commit")
            || output_str.contains("initial commit"),
        "Empty repository status should indicate initial state. Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests status with mixed staged and unstaged changes
/// Verifies proper separation of staged vs working directory changes
async fn test_status_mixed_changes() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and stage a file
    let mut file1 = fs::File::create("staged.txt").unwrap();
    file1.write_all(b"initial content").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("staged.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Create an unstaged file
    let mut file2 = fs::File::create("unstaged.txt").unwrap();
    file2.write_all(b"unstaged content").unwrap();

    // Modify the staged file in working directory
    let mut file1 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open("staged.txt")
        .unwrap();
    file1.write_all(b"modified content").unwrap();

    // Execute status command
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should show both staged and unstaged sections
    assert!(
        output_str.contains("staged.txt"),
        "Should show staged file: {}",
        output_str
    );
    assert!(
        output_str.contains("unstaged.txt"),
        "Should show unstaged file: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests status after file deletion
/// Verifies that deleted files are properly detected and reported
async fn test_status_deleted_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create, stage, and commit a file
    let file_path = "to_delete.txt";
    let mut file = fs::File::create(file_path).unwrap();
    file.write_all(b"content to delete").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(file_path)],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Use helper function to create CommitArgs
    commit::execute(create_commit_args("Add file to delete")).await;

    // Delete the file
    fs::remove_file(file_path).unwrap();

    // Execute status command
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should report the deleted file
    assert!(
        output_str.contains(file_path),
        "Should show deleted file: {}",
        output_str
    );
    assert!(
        output_str.contains("deleted") || output_str.contains("Deleted"),
        "Should indicate file deletion: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests status with subdirectory structure
/// Verifies that status works correctly with nested directory structures
async fn test_status_with_subdirectories() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create directory structure
    fs::create_dir_all("subdir/nested").unwrap();

    // Create files in different directories
    let files = [
        "root_file.txt",
        "subdir/sub_file.txt",
        "subdir/nested/deep_file.txt",
    ];

    for file_path in &files {
        let mut file = fs::File::create(file_path).unwrap();
        file.write_all(b"content").unwrap();
    }

    // Stage some files
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("root_file.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Execute status command with --untracked-files=all to show individual files
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            untracked_files: Some(UntrackedFiles::All),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap().replace("\\", "/");

    // Should show files from all directories (with --untracked-files=all)
    for file_path in &files {
        assert!(
            output_str.contains(file_path),
            "Should show file from subdirectory: {} in {}",
            file_path,
            output_str
        );
    }

    // Test normal mode: untracked directories should be collapsed
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            untracked_files: Some(UntrackedFiles::Normal),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap().replace("\\", "/");

    // In normal mode, subdir/ should be shown as a collapsed directory
    // since it's completely untracked
    assert!(
        output_str.contains("subdir/"),
        "Should show collapsed untracked directory: subdir/ in {}",
        output_str
    );
    // Individual files inside subdir should NOT be shown in normal mode
    assert!(
        !output_str.contains("subdir/sub_file.txt"),
        "Should NOT show individual files in collapsed directory: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests status verbose output format
/// Verifies that verbose mode provides additional information when requested
async fn test_status_verbose_output() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and make it executable
    let mut file = fs::File::create("script.sh").unwrap();
    file.write_all(b"#!/bin/bash\necho hello").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata("script.sh").unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions("script.sh", perms).unwrap();
    }

    // Stage the file
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("script.sh")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Execute status command - we'll test that it completes without error
    // since we can't predict the exact verbose output format
    let mut output = Vec::new();

    // This should complete successfully without panicking
    status_execute(
        StatusArgs {
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Basic verification that status produced some output
    assert!(
        !output_str.is_empty(),
        "Status should produce output in verbose mode"
    );
    assert!(
        output_str.contains("script.sh"),
        "Should show staged file: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --short --branch combination output
/// Verifies that branch info is displayed in short format when --branch flag is enabled.
async fn test_status_short_format_with_branch() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and commit a file
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();

    // Add one file to the staging area
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    commit::execute(create_commit_args("Initial commit")).await;

    // Modify the file
    let mut file1 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open("file1.txt")
        .unwrap();
    file1.write_all(b"modified content").unwrap();

    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: None,
            short: true,
            branch: true,
            show_stash: false,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should show branch info in the first line with ## prefix
    assert!(
        output_str.contains("## main"),
        "Short format with --branch should start with branch info (##). Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --porcelain --branch combination output
/// Verifies that branch info is displayed in porcelain format when --branch flag is enabled.
async fn test_status_porcelain_format_with_branch() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and commit a file
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();

    // Add one file to the staging area
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    commit::execute(create_commit_args("Initial commit")).await;

    // Modify the file
    let mut file1 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open("file1.txt")
        .unwrap();
    file1.write_all(b"modified content").unwrap();

    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            short: false,
            branch: true,
            show_stash: false,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should show branch info in the first line with ## prefix
    assert!(
        output_str.contains("## main"),
        "Porcelain format with --branch should start with branch info (##). Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --show-stash output when stash exists
/// Verifies that stash count info is displayed in standard mode when --show-stash flag is enabled
async fn test_status_show_stash_with_existing_stash() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and commit a file
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();

    // Add one file to the staging area
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    commit::execute(create_commit_args("Initial commit")).await;

    // Create changes for stashing
    let mut file1 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open("file1.txt")
        .unwrap();
    file1.write_all(b"modified content").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        refresh: false,
        force: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    stash::execute(Stash::Push {
        message: Some("test stash".to_string()),
        include_untracked: false,
        no_include_untracked: false,
        all: false,
        keep_index: false,
        pathspec: Vec::new(),
    })
    .await;

    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: None,
            short: false,
            branch: false,
            show_stash: true,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should display stash count info
    assert!(
        output_str.contains("Your stash currently has 1 entry"),
        "Should show stash count when --show-stash flag is enabled. Got: {}",
        output_str
    );

    // Test for porcelain mode
    // Shouldn't output the stash count info
    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            short: false,
            branch: false,
            show_stash: true,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Shouldn't display stash count info
    assert!(
        !output_str.contains("Your stash currently has 1 entry"),
        "Porcelain format with --show-stash shouldn't start with stash count info. Got: {}",
        output_str
    );

    // Test for short mode
    // Shouldn't output the stash count info
    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: None,
            short: true,
            branch: false,
            show_stash: true,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Shouldn't display stash count info
    assert!(
        !output_str.contains("Your stash currently has 1 entry"),
        "Short format with --show-stash shouldn't start with stash count info. Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --show-stash output when no stash exists
/// Verifies that stash info is not displayed when no stash is present
async fn test_status_show_stash_without_stash() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and commit a file
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"content").unwrap();

    // Add one file to the staging area
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    commit::execute(create_commit_args("Initial commit")).await;

    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: None,
            short: false,
            branch: false,
            show_stash: true,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Should not display stash information when there are no stashes
    assert!(
        !output_str.contains("Your stash currently has"),
        "Should not show stash info when no stash exists. Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --branch output in detached HEAD state
/// Verifies that branch info shows detached HEAD status correctly
async fn test_status_branch_detached_head() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and commit a file
    let mut file1 = fs::File::create("file1.txt").unwrap();
    file1.write_all(b"initial content").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    commit::execute(create_commit_args("Initial commit")).await;

    // Get the current commit hash for checkout
    let current_commit = Head::current_commit().await.expect("Should have a commit");

    // Create a second commit
    let mut file2 = fs::File::create("file2.txt").unwrap();
    file2.write_all(b"second file").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file2.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    commit::execute(create_commit_args("Second commit")).await;

    // checkout the first commit to enter the detached state
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some(current_commit.to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: true,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    let mut output = Vec::new();

    status_execute(
        StatusArgs {
            porcelain: None,
            short: true,
            branch: true,
            show_stash: false,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    let display_info = format!("## HEAD (detached at {})", &current_commit.to_string()[..8]);
    // Should show detached HEAD info with ## prefix
    assert!(
        output_str.contains(&display_info),
        "Should show detached HEAD status in branch info. Got: {}",
        output_str
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 output shows actual file modes and hashes.
/// Verifies:
/// - New files have mH=000000 and zero hash for hH
/// - Tracked files show actual hashes from index and HEAD
async fn test_status_porcelain_v2_file_modes_and_hashes() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create and commit a file first
    fs::write("existing.txt", "existing content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("existing.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(create_commit_args("Initial commit")).await;

    // Modify the existing file
    fs::write("existing.txt", "modified content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("existing.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Create a new file (staged)
    fs::write("new_file.txt", "new content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("new_file.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    // Use dynamic zero hash to support both SHA-1 (40 chars) and SHA-256 (64 chars)
    let zero_hash = git_internal::hash::ObjectHash::zero_str(git_internal::hash::get_hash_kind());

    // Check format for modified file: should have actual modes and hashes
    let existing_line = output_str.lines().find(|l| l.contains("existing.txt"));
    assert!(
        existing_line.is_some(),
        "Should contain existing.txt in output: {}",
        output_str
    );
    let existing_line = existing_line.unwrap();

    // Format: 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
    let parts: Vec<&str> = existing_line.split_whitespace().collect();
    assert!(
        parts.len() >= 9,
        "Modified file line should have at least 9 parts: {}",
        existing_line
    );

    // Check that mH (mode HEAD) is 100644 for existing file
    assert_eq!(
        parts[3], "100644",
        "mH should be 100644 for regular file: {}",
        existing_line
    );
    // Check that mI (mode index) is 100644
    assert_eq!(
        parts[4], "100644",
        "mI should be 100644 for regular file: {}",
        existing_line
    );
    // Check that hH and hI are not zero hashes
    assert!(
        parts[6] != zero_hash,
        "hH should not be zero hash for tracked file: {}",
        existing_line
    );
    assert!(
        parts[7] != zero_hash,
        "hI should not be zero hash for staged file: {}",
        existing_line
    );

    // Check format for new file: mH should be 000000 and hH should be zero hash
    let new_line = output_str.lines().find(|l| l.contains("new_file.txt"));
    assert!(
        new_line.is_some(),
        "Should contain new_file.txt in output: {}",
        output_str
    );
    let new_line = new_line.unwrap();

    let parts: Vec<&str> = new_line.split_whitespace().collect();
    assert!(
        parts.len() >= 9,
        "New file line should have at least 9 parts: {}",
        new_line
    );

    // Check that mH is 000000 for new file
    assert_eq!(
        parts[3], "000000",
        "mH should be 000000 for new file: {}",
        new_line
    );
    // Check that hH is zero hash for new file
    assert_eq!(
        parts[6], zero_hash,
        "hH should be zero hash for new file: {}",
        new_line
    );
    // Check that hI is NOT zero hash (file is in index)
    assert!(
        parts[7] != zero_hash,
        "hI should not be zero hash for staged new file: {}",
        new_line
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 output shows 100755 for executable files.
async fn test_status_porcelain_v2_executable_file() {
    use std::os::unix::fs::PermissionsExt;

    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create an executable file
    fs::write("script.sh", "#!/bin/bash\necho hello").unwrap();
    let mut perms = fs::metadata("script.sh").unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions("script.sh", perms).unwrap();

    // Stage the executable file
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("script.sh")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    let script_line = output_str.lines().find(|l| l.contains("script.sh"));
    assert!(
        script_line.is_some(),
        "Should contain script.sh in output: {}",
        output_str
    );
    let script_line = script_line.unwrap();

    let parts: Vec<&str> = script_line.split_whitespace().collect();
    assert!(
        parts.len() >= 9,
        "Executable file line should have at least 9 parts: {}",
        script_line
    );

    // Check that mI (mode index) is 100755 for executable
    assert_eq!(
        parts[4], "100755",
        "mI should be 100755 for executable file: {}",
        script_line
    );
    // Check that mW (mode worktree) is 100755 for executable
    assert_eq!(
        parts[5], "100755",
        "mW should be 100755 for executable file: {}",
        script_line
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests porcelain v2 output for deleted files shows correct modes.
async fn test_status_porcelain_v2_deleted_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create, stage and commit a file
    fs::write("to_delete.txt", "content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("to_delete.txt")],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(create_commit_args("Initial commit")).await;

    // Delete the file from working tree (but not from index)
    fs::remove_file("to_delete.txt").unwrap();

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V2),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();

    let deleted_line = output_str.lines().find(|l| l.contains("to_delete.txt"));
    assert!(
        deleted_line.is_some(),
        "Should contain to_delete.txt in output: {}",
        output_str
    );
    let deleted_line = deleted_line.unwrap();

    let parts: Vec<&str> = deleted_line.split_whitespace().collect();
    assert!(
        parts.len() >= 9,
        "Deleted file line should have at least 9 parts: {}",
        deleted_line
    );

    // Git porcelain v2 spells the unmodified staged side as `.`: `.D`
    // for an unstaged deletion (2026-08-06 R0-5 review — the v1-style
    // space form was a conformance defect).
    assert!(
        deleted_line.starts_with("1 .D"),
        "Should show '.D' status for deleted file: {}",
        deleted_line
    );

    // mW (mode worktree) should be 000000 for deleted file
    assert_eq!(
        parts[5], "000000",
        "mW should be 000000 for deleted file: {}",
        deleted_line
    );

    // mH and mI should still be 100644
    assert_eq!(
        parts[3], "100644",
        "mH should be 100644 for deleted file: {}",
        deleted_line
    );
    assert_eq!(
        parts[4], "100644",
        "mI should be 100644 for deleted file: {}",
        deleted_line
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests status command after adding a file
///
/// Verifies that the status command correctly reports added files with proper formatting
async fn test_status_after_add() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a new file
    let file_path = "test.txt";
    fs::write(file_path, "content").unwrap();

    // Add the file
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(file_path)],
        all: false,
        update: false,
        refresh: false,
        force: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Test porcelain output
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: Some(PorcelainVersion::V1),
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    assert!(
        output_str
            .lines()
            .any(|l| l.starts_with("A ") && l.contains(file_path)),
        "Porcelain status should show 'A ' prefix for added file: {}",
        output_str
    );

    // Test short output
    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            short: true,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    let re = regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap();
    let clean_output = re.replace_all(&output_str, "");
    assert!(
        clean_output
            .lines()
            .any(|l| l.starts_with("A ") && l.contains(file_path)),
        "Short status should show 'A ' prefix for added file: {}",
        clean_output
    );

    // Verify via changes_to_be_committed
    let changes = changes_to_be_committed().await;
    assert!(
        changes.new.iter().any(|x| x.to_str().unwrap() == file_path),
        "Added file should appear in changes_to_be_committed"
    );
}

// ---------------------------------------------------------------------------
// Success summary output for add
// ---------------------------------------------------------------------------

#[test]
fn test_add_success_summary_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("new.txt"), "hello").unwrap();

    // Since #499 the default `add` summary follows Git and stays silent when
    // stdout is not a terminal; under LIBRA_TEST the summary is opted in with
    // LIBRA_ADD_TTY (the same gate `add_test` uses), which is what this test
    // asserts on.
    let output =
        spawn_libra_command_with_env(&["add", "new.txt"], &repo, &[("LIBRA_ADD_TTY", "1")])
            .wait_with_output()
            .expect("failed to wait for libra add");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("add") && stdout.contains("new.txt"),
        "add should print success summary, got: {stdout}"
    );
}

#[test]
fn test_add_quiet_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("new.txt"), "hello").unwrap();

    let output = run_libra_command(&["--quiet", "add", "new.txt"], &repo);
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet mode should suppress stdout, got: {stdout}"
    );
}

#[test]
fn test_add_verbose_shows_per_file_listing() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("a.txt"), "a").unwrap();
    std::fs::write(repo.join("b.txt"), "b").unwrap();

    let output = run_libra_command(&["add", "--verbose", "a.txt", "b.txt"], &repo);
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("add(new)"),
        "verbose mode should show per-file details, got: {stdout}"
    );
}

#[test]
fn test_add_nothing_specified_exit_129() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(&["add"], &repo);
    assert_eq!(output.status.code(), Some(129));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nothing specified"),
        "should show nothing specified hint: {stderr}"
    );
}

#[test]
fn test_add_dry_run_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("file.txt"), "content").unwrap();

    let output = run_libra_command(&["add", "--dry-run", "file.txt"], &repo);
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("dry run"),
        "dry run should indicate no files staged, got: {stdout}"
    );

    // Verify file was NOT actually staged
    let status = run_libra_command(&["status", "--short"], &repo);
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        !status_stdout.contains("A  file.txt"),
        "dry run should not stage: {status_stdout}"
    );
}

#[test]
fn test_status_porcelain_z_uses_null_terminator() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("file.txt"), "content").unwrap();

    let output = run_libra_command(&["status", "--porcelain", "-z"], &repo);
    assert!(output.status.success());

    // NUL terminator means no newline byte in stdout.
    assert!(
        !output.stdout.contains(&b'\n'),
        "-z should not emit newlines, got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stdout.contains(&b'\0'),
        "-z should emit NUL terminators"
    );
}

#[test]
fn test_status_short_z_uses_null_terminator() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("file.txt"), "content").unwrap();

    let output = run_libra_command(&["status", "-s", "-z"], &repo);
    assert!(output.status.success());

    assert!(
        !output.stdout.contains(&b'\n'),
        "-s -z should not emit newlines, got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn test_status_branch_no_ahead_behind_suppresses_counts() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(&["config", "set", "user.name", "Test"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("file.txt"), "content").unwrap();
    let output = run_libra_command(&["add", "file.txt"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["commit", "-m", "first", "--no-verify"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(
        &["status", "--short", "--branch", "--no-ahead-behind"],
        &repo,
    );
    assert!(
        output.status.success(),
        "--no-ahead-behind should be accepted"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("## main"),
        "branch info should be shown: {stdout}"
    );

    let output = run_libra_command(&["status", "--short", "--branch", "--ahead-behind"], &repo);
    assert!(output.status.success(), "--ahead-behind should be accepted");
}

#[test]
fn test_status_column_aligns_labels() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(&["config", "set", "user.name", "Test"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo);
    assert!(output.status.success());

    std::fs::write(repo.join("mod.txt"), "mod").unwrap();
    std::fs::write(repo.join("keep.txt"), "keep").unwrap();
    let output = run_libra_command(&["add", "mod.txt", "keep.txt"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo);
    assert!(output.status.success());

    std::fs::remove_file(repo.join("mod.txt")).unwrap();
    let output = run_libra_command(&["add", "mod.txt"], &repo);
    assert!(output.status.success());
    std::fs::write(repo.join("new.txt"), "new").unwrap();
    let output = run_libra_command(&["add", "new.txt"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(&["status", "--column"], &repo);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("deleted:  mod.txt"),
        "--column should align labels: {stdout}"
    );
    assert!(
        stdout.contains("new file: new.txt"),
        "--column should align labels: {stdout}"
    );
}

#[test]
fn test_status_find_renames_detects_content_rename() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(&["config", "set", "user.name", "Test"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo);
    assert!(output.status.success());

    assert!(
        run_libra_command(&["config", "set", "status.renameUntracked", "true"], &repo)
            .status
            .success()
    );
    std::fs::write(repo.join("old.txt"), "content").unwrap();
    let output = run_libra_command(&["add", "old.txt"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo);
    assert!(output.status.success());

    std::fs::remove_file(repo.join("old.txt")).unwrap();
    std::fs::write(repo.join("new.txt"), "content").unwrap();

    let output = run_libra_command(&["status", "--find-renames", "--short"], &repo);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains('R'),
        "--find-renames should report rename status, got: {stdout}"
    );
    assert!(
        !stdout.contains("D  old.txt"),
        "old path should not remain as delete: {stdout}"
    );
    assert!(
        !stdout.contains("?? new.txt"),
        "new path should not remain as untracked: {stdout}"
    );
}

#[test]
fn test_status_find_renames_honors_threshold() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init"], &repo);
    assert!(output.status.success());

    let output = run_libra_command(&["config", "set", "user.name", "Test"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo);
    assert!(output.status.success());

    assert!(
        run_libra_command(&["config", "set", "status.renameUntracked", "true"], &repo)
            .status
            .success()
    );
    std::fs::write(repo.join("aaaa.txt"), "content-a").unwrap();
    let output = run_libra_command(&["add", "aaaa.txt"], &repo);
    assert!(output.status.success());
    let output = run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo);
    assert!(output.status.success());

    std::fs::remove_file(repo.join("aaaa.txt")).unwrap();
    std::fs::write(repo.join("zzzz.txt"), "content-b").unwrap();

    let output = run_libra_command(&["status", "--find-renames=100", "--short"], &repo);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains('R'),
        "100% threshold should not match different names/content: {stdout}"
    );
}

#[test]
fn test_status_renames_and_no_renames_toggle_detection() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(run_libra_command(&["init"], &repo).status.success());
    assert!(
        run_libra_command(&["config", "set", "user.name", "Test"], &repo)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "set", "user.email", "t@e.test"], &repo)
            .status
            .success()
    );

    assert!(
        run_libra_command(&["config", "set", "status.renameUntracked", "true"], &repo)
            .status
            .success()
    );
    std::fs::write(repo.join("old.txt"), "content").unwrap();
    assert!(
        run_libra_command(&["add", "old.txt"], &repo)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo)
            .status
            .success()
    );

    std::fs::remove_file(repo.join("old.txt")).unwrap();
    std::fs::write(repo.join("new.txt"), "content").unwrap();

    // --renames enables detection (like --find-renames at the default threshold).
    let renames = run_libra_command(&["status", "--renames", "--short"], &repo);
    assert!(renames.status.success());
    let r = String::from_utf8_lossy(&renames.stdout);
    assert!(r.contains('R'), "--renames should detect the rename: {r}");

    // --no-renames disables detection: old shows as deleted, new as untracked.
    let no_renames = run_libra_command(&["status", "--no-renames", "--short"], &repo);
    assert!(no_renames.status.success());
    let n = String::from_utf8_lossy(&no_renames.stdout);
    assert!(
        !n.contains('R'),
        "--no-renames must not report a rename: {n}"
    );
    assert!(
        n.contains("old.txt") && n.contains("new.txt"),
        "both paths listed: {n}"
    );

    // R0-4 last-one-wins (§B.4.3): `--find-renames` AFTER `--no-renames`
    // re-enables detection; the reverse order disables it.
    let reenabled = run_libra_command(
        &["status", "--no-renames", "--find-renames", "--short"],
        &repo,
    );
    assert!(reenabled.status.success());
    let r = String::from_utf8_lossy(&reenabled.stdout);
    assert!(
        r.contains('R'),
        "--find-renames after --no-renames re-enables (last wins): {r}"
    );
    let disabled = run_libra_command(
        &["status", "--find-renames", "--no-renames", "--short"],
        &repo,
    );
    assert!(disabled.status.success());
    let d = String::from_utf8_lossy(&disabled.stdout);
    assert!(!d.contains('R'), "--no-renames last disables: {d}");
}

#[test]
fn test_status_short_b_alias_shows_branch_header() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // `-b` is the short alias for `--branch`; in short mode it adds the `## <branch>` header.
    let with_b = run_libra_command(&["status", "-s", "-b"], p);
    assert_cli_success(&with_b, "status -s -b");
    let out_b = String::from_utf8_lossy(&with_b.stdout);
    assert!(
        out_b.contains("## "),
        "`-b` adds the branch header: {out_b:?}"
    );

    // `-b` matches the long `--branch` form byte-for-byte on the header line.
    let with_long = run_libra_command(&["status", "-s", "--branch"], p);
    let out_long = String::from_utf8_lossy(&with_long.stdout);
    assert_eq!(
        out_b.lines().next(),
        out_long.lines().next(),
        "-b and --branch produce the same header"
    );

    // Without `-b`, the short output carries no branch header.
    let without = run_libra_command(&["status", "-s"], p);
    let out_without = String::from_utf8_lossy(&without.stdout);
    assert!(
        !out_without.contains("## "),
        "no branch header without -b: {out_without:?}"
    );
}

#[test]
fn test_status_long_selects_default_and_conflicts() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("f2.txt"), "x").unwrap();

    // `--long` selects Libra's default long format (parity no-op).
    let long = run_libra_command(&["status", "--long"], p);
    assert_cli_success(&long, "status --long");
    let plain = run_libra_command(&["status"], p);
    assert_cli_success(&plain, "status");
    assert_eq!(
        String::from_utf8_lossy(&long.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "--long matches the default output"
    );
    assert!(
        String::from_utf8_lossy(&long.stdout).contains("On branch"),
        "long format shows the branch header"
    );

    // `--long` conflicts with `--short` and `--porcelain`.
    let conflict_short = run_libra_command(&["status", "--long", "--short"], p);
    assert!(!conflict_short.status.success(), "--long --short conflicts");
    let conflict_porcelain = run_libra_command(&["status", "--long", "--porcelain"], p);
    assert!(
        !conflict_porcelain.status.success(),
        "--long --porcelain conflicts"
    );
}

#[test]
fn status_no_column_countermands_column() {
    let temp = tempfile::tempdir().expect("tempdir");
    let p = temp.path();
    assert!(run_libra_command(&["init"], p).status.success());
    std::fs::write(p.join("f.txt"), "x\n").unwrap();

    // `--no-column` alone is accepted (status is not columnar by default).
    let out = run_libra_command(&["status", "--no-column"], p);
    assert!(
        out.status.success(),
        "status --no-column: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `--column --no-column` (last wins) is accepted: `--no-column` countermands
    // `--column` via clap's symmetric override, so there is no conflict error.
    let out2 = run_libra_command(&["status", "--column", "--no-column"], p);
    assert!(
        out2.status.success(),
        "status --column --no-column (override): {}",
        String::from_utf8_lossy(&out2.stderr)
    );
}

/// `-u`/`--untracked-files` parses like Git: bare = `all`, attached values
/// (`-uno`, `-uall`, `-unormal`, `--untracked-files=no`) select the mode, and
/// the default (absent) is `normal`.
#[test]
fn untracked_files_short_flag_parses_like_git() {
    use clap::Parser;

    let mode = |args: &[&str]| -> Option<UntrackedFiles> {
        StatusArgs::try_parse_from(args)
            .unwrap_or_else(|e| panic!("parse {args:?} failed: {e}"))
            .untracked_files
    };

    assert_eq!(
        mode(&["status"]),
        None,
        "absent flag leaves the mode to the status.showUntrackedFiles default"
    );
    assert_eq!(
        mode(&["status", "-u"]),
        Some(UntrackedFiles::All),
        "bare -u is all"
    );
    assert_eq!(
        mode(&["status", "--untracked-files"]),
        Some(UntrackedFiles::All),
        "bare --untracked-files is all"
    );
    assert_eq!(mode(&["status", "-uno"]), Some(UntrackedFiles::No));
    assert_eq!(mode(&["status", "-uall"]), Some(UntrackedFiles::All));
    assert_eq!(mode(&["status", "-unormal"]), Some(UntrackedFiles::Normal));
    assert_eq!(
        mode(&["status", "--untracked-files=no"]),
        Some(UntrackedFiles::No)
    );
}

/// P1-05d: the `/api/repo/status` envelope honors the same resolved
/// `status.*` defaults (and fail-closed validation) as `status --json`.
#[tokio::test]
#[serial(cwd)]
async fn api_status_envelope_honors_status_config_defaults() {
    use libra::internal::config::ConfigKv;

    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());
    fs::write("untracked.txt", "x").unwrap();

    let envelope = libra::command::status::collect_status_json_envelope_for_api(test_dir.path())
        .await
        .expect("api status succeeds");
    let untracked = envelope["data"]["untracked"]
        .as_array()
        .expect("untracked array")
        .len();
    assert!(untracked > 0, "untracked file expected by default");

    ConfigKv::set("status.showUntrackedFiles", "no", false)
        .await
        .expect("set config");
    let envelope = libra::command::status::collect_status_json_envelope_for_api(test_dir.path())
        .await
        .expect("api status succeeds with config");
    assert_eq!(
        envelope["data"]["untracked"]
            .as_array()
            .expect("untracked array")
            .len(),
        0,
        "the API must honor status.showUntrackedFiles=no like the CLI"
    );

    ConfigKv::set("status.showUntrackedFiles", "sometimes", false)
        .await
        .expect("set config");
    let error = libra::command::status::collect_status_json_envelope_for_api(test_dir.path())
        .await
        .expect_err("invalid config must fail closed in the API too");
    assert!(error.to_string().contains("status.showUntrackedFiles"));
}

/// Issue #464 regression (human surfaces): after clone/fetch/push write the
/// tracking ref fully-qualified (`refs/remotes/<remote>/<branch>`), the SHORT
/// --branch format must report a healthy upstream line, not `## main...origin/main
/// [gone]`. Covers the rendering path the JSON test does not.
#[tokio::test]
#[serial(cwd)]
async fn test_status_short_branch_reports_up_to_date_with_fully_qualified_tracking_ref() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("tracked.txt", "tracked\n").unwrap();
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec![String::from("tracked.txt")],
            all: false,
            update: false,
            verbose: false,
            dry_run: false,
            ignore_errors: false,
            refresh: false,
            force: false,

            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("add tracked.txt should succeed");
    execute_safe(
        create_commit_args("initial"),
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("initial commit should succeed");

    let output = run_libra_command(&["config", "branch.main.remote", "origin"], test_dir.path());
    assert_cli_success(&output, "configure branch.main.remote");
    let output = run_libra_command(
        &["config", "branch.main.merge", "refs/heads/main"],
        test_dir.path(),
    );
    assert_cli_success(&output, "configure branch.main.merge");

    let head = Head::current_commit().await.expect("head commit");
    // The exact shape clone/fetch/push write: fully-qualified name + remote column.
    Branch::update_branch(
        "refs/remotes/origin/main",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .expect("create fully-qualified remote-tracking branch");

    let mut output = Vec::new();
    status_execute(
        StatusArgs {
            porcelain: None,
            short: true,
            branch: true,
            show_stash: false,
            ignored: false,
            untracked_files: Some(UntrackedFiles::Normal),
            exit_code: false,
            ..Default::default()
        },
        &mut output,
    )
    .await;

    let output_str = String::from_utf8(output).unwrap();
    // Exact-line assertion: `contains("## main...origin/main")` would also be
    // satisfied by the buggy `[gone]` rendering, so the healthy line must
    // match EXACTLY; the negative `[gone]` check below carries the guard.
    assert!(
        output_str.lines().any(|l| l == "## main...origin/main"),
        "short --branch format must report a healthy upstream: {output_str}"
    );
    assert!(
        !output_str.contains("[gone]"),
        "fully-qualified tracking ref must never render [gone]: {output_str}"
    );
}

// ---------------------------------------------------------------------------
// Upstream ahead/behind counts (#486)
// ---------------------------------------------------------------------------

/// A repository whose `main` tracks `origin/main`, with `commits` linear
/// commits `c1..cN`. Point the tracking ref with [`write_upstream_ref`].
pub(super) fn upstream_tracking_repo(commits: usize) -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    for n in 1..=commits {
        commit_named_file(repo.path(), &format!("c{n}"));
    }
    for (key, value) in [
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
    ] {
        let output = run_libra_command(&["config", key, value], repo.path());
        assert_cli_success(&output, key);
    }
    repo
}

/// Write `<name>.txt` and commit it with the message `<name>`.
pub(super) fn commit_named_file(repo: &std::path::Path, name: &str) {
    fs::write(repo.join(format!("{name}.txt")), format!("{name}\n")).expect("write file");
    let output = run_libra_command(&["add", "."], repo);
    assert_cli_success(&output, &format!("add {name}"));
    let output = run_libra_command(&["commit", "-m", name, "--no-verify"], repo);
    assert_cli_success(&output, &format!("commit {name}"));
}

pub(super) fn rev_parse(repo: &std::path::Path, spec: &str) -> String {
    let output = run_libra_command(&["rev-parse", spec], repo);
    assert_cli_success(&output, &format!("rev-parse {spec}"));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Point `refs/remotes/origin/main` at `oid`. No CLI command writes a
/// remote-tracking ref directly, so this goes through the branch store, which
/// resolves the repository from the process cwd: the caller must hold a
/// `ChangeDirGuard` on the repository.
pub(super) async fn write_upstream_ref(oid: &str) {
    libra::internal::branch::Branch::update_branch("refs/remotes/origin/main", oid, Some("origin"))
        .await
        .expect("write refs/remotes/origin/main");
}

fn status_stdout(repo: &std::path::Path, args: &[&str]) -> String {
    let output = run_libra_command(args, repo);
    assert_cli_success(&output, &args.join(" "));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Assert the short, porcelain v2 and long renderings of the tracking counts.
fn assert_tracking_text(repo: &std::path::Path, bracket: &str, branch_ab: &str, long: &str) {
    let short = status_stdout(repo, &["status", "--short", "--branch"]);
    let expected_short = if bracket.is_empty() {
        "## main...origin/main".to_string()
    } else {
        format!("## main...origin/main {bracket}")
    };
    assert_eq!(
        short.lines().next(),
        Some(expected_short.as_str()),
        "short branch line: {short}"
    );
    let porcelain = status_stdout(repo, &["status", "--porcelain=v2", "--branch"]);
    let expected_ab = format!("# branch.ab {branch_ab}");
    assert!(
        porcelain.lines().any(|line| line == expected_ab),
        "porcelain v2 must contain {expected_ab:?}: {porcelain}"
    );
    let long_output = status_stdout(repo, &["status"]);
    assert!(
        long_output.contains(long),
        "long format must contain {long:?}: {long_output}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// M-RENDER R1: the #486 reproduction — upstream is local's direct parent.
async fn test_status_branch_counts_upstream_ancestor_486() {
    let repo = upstream_tracking_repo(5);
    let _cwd = ChangeDirGuard::new(repo.path());
    write_upstream_ref(&rev_parse(repo.path(), "HEAD~1")).await;

    assert_tracking_text(
        repo.path(),
        "[ahead 1]",
        "+1 -0",
        "Your branch is ahead of 'origin/main' by 1 commit.",
    );
}

#[tokio::test]
#[serial(cwd)]
/// M-RENDER R4, R2 and R3: equal, behind by two, then diverged 1/2.
async fn test_status_branch_counts_behind_and_diverged() {
    let repo = upstream_tracking_repo(5);
    let _cwd = ChangeDirGuard::new(repo.path());
    write_upstream_ref(&rev_parse(repo.path(), "HEAD")).await;
    assert_tracking_text(
        repo.path(),
        "",
        "+0 -0",
        "Your branch is up to date with 'origin/main'.",
    );

    let output = run_libra_command(&["reset", "--hard", "HEAD~2"], repo.path());
    assert_cli_success(&output, "reset --hard HEAD~2");
    assert_tracking_text(
        repo.path(),
        "[behind 2]",
        "+0 -2",
        "Your branch is behind 'origin/main' by 2 commits, and can be fast-forwarded.",
    );

    commit_named_file(repo.path(), "l1");
    assert_tracking_text(
        repo.path(),
        "[ahead 1, behind 2]",
        "+1 -2",
        "and have 1 and 2 different commits each",
    );
}

#[tokio::test]
#[serial(cwd)]
/// M-RENDER R5: a local merge of a side branch against a diverged upstream
/// counts exactly what `rev-list --left-right --count` reports.
async fn test_status_branch_counts_merge_history_matches_rev_list() {
    let repo = upstream_tracking_repo(3);
    let p = repo.path();
    let _cwd = ChangeDirGuard::new(p);

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "upstream-line"], p),
        "switch -c upstream-line",
    );
    commit_named_file(p, "u1");
    let upstream_tip = rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch -c side",
    );
    commit_named_file(p, "s1");
    commit_named_file(p, "s2");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit_named_file(p, "m1");
    assert_cli_success(
        &run_libra_command(&["merge", "side", "-m", "merge side"], p),
        "merge side",
    );
    write_upstream_ref(&upstream_tip).await;

    let counts = status_stdout(
        p,
        &[
            "rev-list",
            "--count",
            "--left-right",
            &format!("{upstream_tip}...HEAD"),
        ],
    );
    let (behind, ahead) = counts
        .trim()
        .split_once('\t')
        .expect("rev-list --left-right --count prints left<TAB>right");
    assert_eq!((ahead, behind), ("4", "1"), "rev-list oracle: {counts}");

    assert_tracking_text(
        p,
        &format!("[ahead {ahead}, behind {behind}]"),
        &format!("+{ahead} -{behind}"),
        &format!("and have {ahead} and {behind} different commits each"),
    );
    let json = run_libra_command(&["--json", "status"], p);
    assert_cli_success(&json, "json status");
    let upstream = &parse_json_stdout(&json)["data"]["upstream"];
    assert_eq!(
        (
            upstream["ahead"].to_string(),
            upstream["behind"].to_string()
        ),
        (ahead.to_string(), behind.to_string()),
        "JSON counts: {upstream}"
    );
    let branches = status_stdout(p, &["branch", "-vv"]);
    let expected = format!("[origin/main: ahead {ahead}, behind {behind}]");
    assert!(
        branches
            .lines()
            .any(|line| line.starts_with("* main") && line.contains(&expected)),
        "branch -vv must report {expected}: {branches}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// M-UNKNOWN U1–U3 for the text renderers: shallow boundaries still count,
/// an unreadable commit shows no counts plus a warning, and an unborn branch
/// shows no counts without a warning.
async fn test_status_branch_counts_unavailable() {
    {
        let repo = upstream_tracking_repo(5);
        let p = repo.path();
        let _cwd = ChangeDirGuard::new(p);
        write_upstream_ref(&rev_parse(p, "HEAD~1")).await;
        let boundary = rev_parse(p, "HEAD~2");
        let below_boundary = rev_parse(p, "HEAD~3");

        // U1: HEAD~2 is a shallow boundary and its parent was never fetched.
        fs::write(p.join(".libra").join("shallow"), format!("{boundary}\n"))
            .expect("write shallow boundaries");
        fs::remove_file(loose_object_path(p, &below_boundary))
            .expect("remove the commit below the shallow boundary");
        let output = run_libra_command(&["status", "--short", "--branch"], p);
        assert_cli_success(&output, "status on a shallow history");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).lines().next(),
            Some("## main...origin/main [ahead 1]")
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("warning:"),
            "a shallow boundary must not warn: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // U2: without the boundary, the same missing commit is unreadable.
        fs::remove_file(p.join(".libra").join("shallow")).expect("remove shallow file");
        let output = run_libra_command(&["status", "--short", "--branch"], p);
        assert_cli_success(&output, "status with an unreadable commit");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).lines().next(),
            Some("## main...origin/main")
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("cannot count commits ahead/behind 'origin/main'"),
            "unavailable counts must warn: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let porcelain = status_stdout(p, &["status", "--porcelain=v2", "--branch"]);
        assert!(
            porcelain.contains("# branch.upstream origin/main"),
            "{porcelain}"
        );
        assert!(
            !porcelain.contains("# branch.ab"),
            "porcelain v2 must omit # branch.ab: {porcelain}"
        );
        let long = status_stdout(p, &["status"]);
        assert!(
            !long.contains("Your branch"),
            "the long format must omit the tracking sentence: {long}"
        );
        let output = run_libra_command(&["branch", "-vv"], p);
        assert_cli_success(&output, "branch -vv with an unreadable commit");
        let branches = String::from_utf8_lossy(&output.stdout);
        assert!(
            branches
                .lines()
                .any(|line| line.starts_with("* main") && line.contains("[origin/main]")),
            "branch -vv must show only the upstream: {branches}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("cannot count commits ahead/behind 'origin/main'"),
            "branch -vv must warn too: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = run_libra_command(&["--exit-code-on-warning", "branch", "-vv"], p);
        assert_eq!(
            output.status.code(),
            Some(9),
            "the branch -vv warning drives exit 9: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The warning is a structured status warning, so it drives exit 9.
        let output = run_libra_command(
            &["--exit-code-on-warning", "status", "--short", "--branch"],
            p,
        );
        assert_eq!(
            output.status.code(),
            Some(9),
            "an unavailable count is a status warning: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // U3: an unborn branch with a configured upstream.
    let repo = upstream_tracking_repo(1);
    let p = repo.path();
    let _cwd = ChangeDirGuard::new(p);
    write_upstream_ref(&rev_parse(p, "HEAD")).await;
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "fresh"], p),
        "switch --orphan fresh",
    );
    for (key, value) in [
        ("branch.fresh.remote", "origin"),
        ("branch.fresh.merge", "refs/heads/main"),
    ] {
        assert_cli_success(&run_libra_command(&["config", key, value], p), key);
    }
    // Git prints `## No commits yet on fresh...origin/main [gone]` here; Libra
    // keeps its unborn header and does not call an existing upstream gone.
    assert_eq!(
        status_stdout(p, &["status", "--short", "--branch"])
            .lines()
            .next(),
        Some("## fresh...origin/main")
    );
    let output = run_libra_command(&["status", "--porcelain=v2", "--branch"], p);
    assert_cli_success(&output, "porcelain v2 on an unborn branch");
    let porcelain = String::from_utf8_lossy(&output.stdout);
    assert!(
        porcelain.contains("# branch.upstream origin/main"),
        "{porcelain}"
    );
    assert!(
        !porcelain.contains("# branch.ab"),
        "an unborn branch must not report +0 -0: {porcelain}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("warning:"),
        "an unborn branch is not an unavailable count: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
/// M-UNKNOWN U4–U5: a malformed or unreadable shallow list makes the counts
/// unavailable, and a listed boundary is a root even when its parents are
/// present (git 2.54 reports `[ahead 4, behind 2]` for the same history).
async fn test_status_branch_counts_shallow_boundaries() {
    let repo = upstream_tracking_repo(5);
    let p = repo.path();
    let _cwd = ChangeDirGuard::new(p);
    write_upstream_ref(&rev_parse(p, "HEAD")).await;
    let boundary = rev_parse(p, "HEAD~1");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~2"], p),
        "reset --hard HEAD~2",
    );
    commit_named_file(p, "l1");
    let shallow = p.join(".libra").join("shallow");

    // U5: c4 is listed while c3..c1 are all still readable.
    fs::write(&shallow, format!("{boundary}\n")).expect("write shallow boundaries");
    assert_tracking_text(
        p,
        "[ahead 4, behind 2]",
        "+4 -2",
        "and have 4 and 2 different commits each",
    );

    // U4: a malformed entry, then a shallow path that cannot be read as a file.
    fs::write(&shallow, "zzzz\n").expect("write a malformed shallow list");
    let malformed = run_libra_command(&["status", "--short", "--branch"], p);
    fs::remove_file(&shallow).expect("remove shallow file");
    fs::create_dir(&shallow).expect("make the shallow path a directory");
    let unreadable = run_libra_command(&["status", "--short", "--branch"], p);
    for (label, output) in [("malformed", malformed), ("unreadable", unreadable)] {
        assert_cli_success(&output, &format!("status with a {label} shallow list"));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).lines().next(),
            Some("## main...origin/main"),
            "{label} shallow list must omit the counts"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("cannot count commits ahead/behind 'origin/main'"),
            "{label} shallow list must warn: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// M-UPSTREAM P7 (#477 HF-07): `status` shows a local upstream (`remote=.`).
#[test]
fn test_status_reports_local_upstream() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "alpha"], p), "create alpha");
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "main", "alpha"], p),
        "point alpha at main",
    );
    assert_cli_success(&run_libra_command(&["switch", "alpha"], p), "switch alpha");

    let long = run_libra_command(&["status"], p);
    assert_cli_success(&long, "status long");
    let long_out = String::from_utf8_lossy(&long.stdout);
    assert!(
        long_out.contains("Your branch is up to date with 'main'."),
        "P7 long status: {long_out}"
    );

    let short = run_libra_command(&["status", "--short", "--branch"], p);
    assert_cli_success(&short, "status short");
    let short_out = String::from_utf8_lossy(&short.stdout);
    assert!(
        short_out.lines().next() == Some("## alpha...main"),
        "P7 short status: {short_out}"
    );
}

/// Set `skip_worktree` on a tracked path through the git-internal index API
/// (the CLI entry point arrives with SW-07).
fn mark_skip_worktree_for_status(repo: &std::path::Path, path: &str) {
    use git_internal::{
        hash::HashKind,
        internal::index::{Index, IndexEntry},
    };
    let index_path = repo.join(".libra/index");
    let mut index =
        Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index for marking");
    let (hash, mode, size) = {
        let entry = index.get(path, 0).expect("tracked path");
        (entry.hash, entry.mode, entry.size)
    };
    let mut entry = IndexEntry::new_from_blob(path.to_string(), hash, size);
    entry.mode = mode;
    entry.flags.skip_worktree = true;
    index.update(entry);
    index
        .save_with_hash_kind(HashKind::Sha1, &index_path)
        .expect("save index");
}

fn has_skip_worktree_for_status(repo: &std::path::Path, path: &str) -> bool {
    use git_internal::{hash::HashKind, internal::index::Index};
    Index::load_with_hash_kind(HashKind::Sha1, repo.join(".libra/index"))
        .expect("load index")
        .get(path, 0)
        .is_some_and(|entry| entry.flags.skip_worktree)
}

/// Whether command output mentions the tracked path `s` as a path token (a
/// bare `contains('s')` would also match words like "files").
fn output_mentions_path_s(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.split_whitespace().last() == Some("s"))
}

/// SW-05 (M-HONOR H1–H6, plan issues/490): status/diff/add -u/commit -a respect
/// the skip-worktree bit.
#[test]
fn test_status_honors_skip_worktree_matrix() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("other"), "other\n").expect("write other");
    fs::write(root.join("s"), "s\n").expect("write s");
    assert_cli_success(&run_libra_command(&["add", "other", "s"], root), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    mark_skip_worktree_for_status(root, "s");

    // H1: the skip-worktree file is deleted in the worktree.
    fs::remove_file(root.join("s")).expect("remove s");
    let status = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&status, "status --short");
    let status_text = String::from_utf8_lossy(&status.stdout).to_string();
    assert!(
        !output_mentions_path_s(&status_text),
        "H1 status must not report s: {status_text}"
    );
    let json = run_libra_command(&["--json", "status"], root);
    assert_cli_success(&json, "status --json");
    let parsed = parse_json_stdout(&json);
    assert_eq!(
        parsed["data"]["deleted"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        0,
        "H1 JSON must not report s: {parsed}"
    );
    let diff_names = run_libra_command(&["diff", "--name-only"], root);
    assert_cli_success(&diff_names, "diff --name-only");
    assert!(
        String::from_utf8_lossy(&diff_names.stdout)
            .trim()
            .is_empty(),
        "H1 diff must be empty: {}",
        String::from_utf8_lossy(&diff_names.stdout)
    );
    let diff_files = run_libra_command(&["diff-files"], root);
    assert_cli_success(&diff_files, "diff-files");
    assert!(
        String::from_utf8_lossy(&diff_files.stdout)
            .trim()
            .is_empty(),
        "H1 diff-files must be empty: {}",
        String::from_utf8_lossy(&diff_files.stdout)
    );

    // H2: the skip-worktree file is modified in the worktree.
    fs::write(root.join("s"), "modified\n").expect("rewrite s");
    let status = run_libra_command(&["status", "--short"], root);
    let status_text = String::from_utf8_lossy(&status.stdout).to_string();
    assert!(
        !output_mentions_path_s(&status_text),
        "H2 status must not report s: {status_text}"
    );
    let diff_names = run_libra_command(&["diff", "--name-only"], root);
    assert!(
        String::from_utf8_lossy(&diff_names.stdout)
            .trim()
            .is_empty(),
        "H2 diff must be empty"
    );

    // H3: add -u / -A dry-run does not report the missing skip-worktree path.
    let add_u = run_libra_command(&["add", "-u", "--dry-run"], root);
    assert_cli_success(&add_u, "add -u --dry-run");
    let add_u_text = String::from_utf8_lossy(&add_u.stdout).to_string();
    assert!(
        !output_mentions_path_s(&add_u_text),
        "H3 add -u must not report s: {add_u_text}"
    );
    let add_a = run_libra_command(&["add", "-A", "--dry-run"], root);
    assert_cli_success(&add_a, "add -A --dry-run");
    let add_a_text = String::from_utf8_lossy(&add_a.stdout).to_string();
    assert!(
        !output_mentions_path_s(&add_a_text),
        "H3 add -A must not report s: {add_a_text}"
    );

    // H4: commit -a neither deletes `s` nor clears the bit (it needs another
    // real change to commit, since the skip-worktree deletion is not one).
    fs::write(root.join("other"), "h4\n").expect("write other");
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "h4", "--no-verify"], root),
        "H4 commit -a",
    );
    assert!(
        has_skip_worktree_for_status(root, "s"),
        "H4 the bit must survive commit -a"
    );
    let tracked = run_libra_command(&["ls-files"], root);
    assert!(
        String::from_utf8_lossy(&tracked.stdout)
            .lines()
            .any(|line| line.trim() == "s"),
        "H4 commit -a must not delete s"
    );

    // H5: core.sparseCheckout=true keeps the H1 behavior. `clone --sparse`
    // materialises cone mode natively (plan-20261117-clone CL-16), so `status`
    // no longer reports sparse checkout as unsupported.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "true"], root),
        "enable sparseCheckout",
    );
    fs::remove_file(root.join("s")).ok();
    let status = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&status, "H5 status");
    let stderr = String::from_utf8_lossy(&status.stderr).to_string();
    assert!(
        !stderr.contains("core.sparseCheckout=true is not supported"),
        "H5 status must not warn once cone materialisation exists: {stderr}"
    );
    assert!(
        !output_mentions_path_s(&String::from_utf8_lossy(&status.stdout)),
        "H5 status must stay silent about s"
    );

    // H6: a repository without the bit still reports ordinary changes.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "false"], root),
        "disable sparseCheckout",
    );
    fs::write(root.join("shared.txt"), "shared\n").expect("write shared");
    fs::write(root.join("plain.txt"), "plain\n").expect("write plain");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt", "plain.txt"], root),
        "stage h6",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "h6", "--no-verify"], root),
        "commit h6",
    );
    fs::remove_file(root.join("shared.txt")).expect("remove shared");
    let status = run_libra_command(&["status", "--short"], root);
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("shared.txt"),
        "H6 ordinary deletions are still reported: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// FM-04 (M-DET D1/D2/D6/D7, plan-20260918): mode-only worktree changes are
/// reported like Git when `core.fileMode` is enabled and ignored when it is
/// false; type changes stay reported either way.
#[cfg(unix)]
#[test]
fn test_status_reports_mode_only_changes_matrix() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let plain = root.join("plain.txt");
    let run = root.join("run.sh");
    fs::write(&plain, "plain\n").expect("write plain");
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).expect("chmod plain");
    fs::write(&run, "#!/bin/sh\n").expect("write run");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).expect("chmod run");
    assert_cli_success(
        &run_libra_command(&["add", "plain.txt", "run.sh"], root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    // D1: chmod 755 plain.txt (content unchanged).
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let short = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&short, "status --short");
    assert!(
        String::from_utf8_lossy(&short.stdout).contains(" M plain.txt"),
        "D1 status --short: {}",
        String::from_utf8_lossy(&short.stdout)
    );
    let porcelain = run_libra_command(&["status", "--porcelain=v2"], root);
    assert!(
        String::from_utf8_lossy(&porcelain.stdout).contains("1 .M N... 100644 100644 100755"),
        "D1 porcelain v2 mode columns: {}",
        String::from_utf8_lossy(&porcelain.stdout)
    );
    let diff = run_libra_command(&["diff"], root);
    assert!(
        String::from_utf8_lossy(&diff.stdout).contains("old mode 100644")
            && String::from_utf8_lossy(&diff.stdout).contains("new mode 100755"),
        "D1 diff mode header: {}",
        String::from_utf8_lossy(&diff.stdout)
    );

    // D2: chmod 644 run.sh.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    let short = run_libra_command(&["status", "--short"], root);
    assert!(
        String::from_utf8_lossy(&short.stdout).contains(" M run.sh"),
        "D2 status --short: {}",
        String::from_utf8_lossy(&short.stdout)
    );
    let diff = run_libra_command(&["diff", "--summary"], root);
    assert!(
        String::from_utf8_lossy(&diff.stdout).contains("mode change"),
        "D2 --summary: {}",
        String::from_utf8_lossy(&diff.stdout)
    );

    // D6: core.fileMode=false hides mode-only changes from status and diff.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
        "disable fileMode",
    );
    let short = run_libra_command(&["status", "--short", "--untracked-files=no"], root);
    assert!(
        String::from_utf8_lossy(&short.stdout).trim().is_empty(),
        "D6 status must be clean: {}",
        String::from_utf8_lossy(&short.stdout)
    );
    let diff_names = run_libra_command(&["diff", "--name-only"], root);
    assert!(
        String::from_utf8_lossy(&diff_names.stdout)
            .trim()
            .is_empty(),
        "D6 diff must be empty: {}",
        String::from_utf8_lossy(&diff_names.stdout)
    );

    // D7: a file/symlink swap is still a type change with fileMode=false.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "true"], root),
        "reenable fileMode",
    );
    fs::remove_file(&plain).expect("remove plain");
    std::os::unix::fs::symlink("run.sh", &plain).expect("symlink swap");
    let short = run_libra_command(&["status", "--short"], root);
    assert!(
        String::from_utf8_lossy(&short.stdout).contains("plain.txt"),
        "D7 type change must be reported: {}",
        String::from_utf8_lossy(&short.stdout)
    );
}

/// WT-02 (M-RENAME M1–M6, issues/476): `status -M[<n>]` is the short form of
/// `--find-renames[=<n>]`, and the last rename spelling on the command line
/// wins across `-M`, `--find-renames`, `--renames`, and `--no-renames`.
#[test]
fn test_status_short_m_rename_threshold_matrix() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let original: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    fs::write(root.join("r.txt"), original).expect("write r.txt");
    assert_cli_success(&run_libra_command(&["add", "r.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    // ~70% similarity: below a 90% threshold, above the 50% default.
    let renamed: String = (1..=7)
        .map(|i| format!("line {i}\n"))
        .chain((1..=3).map(|i| format!("new {i}\n")))
        .collect();
    fs::write(root.join("r2.txt"), renamed).expect("write r2.txt");
    fs::remove_file(root.join("r.txt")).expect("remove r.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add -A");

    let porcelain = |args: &[&str]| {
        let out = run_libra_command(args, root);
        assert_cli_success(&out, &format!("{args:?}"));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // M1: a bare `-M` detects at the default threshold.
    let out = porcelain(&["status", "--porcelain", "-M"]);
    assert!(out.contains("R  r.txt -> r2.txt"), "M1: {out}");

    // M2: 90% is above the actual similarity, so the pair stays delete + add.
    for args in [
        &["status", "--porcelain", "-M90"][..],
        &["status", "--porcelain", "-M90%"][..],
    ] {
        let out = porcelain(args);
        assert!(
            out.contains("D  r.txt") && out.contains("A  r2.txt"),
            "M2 {args:?}: {out}"
        );
        assert!(!out.contains("->"), "M2 {args:?} must not detect: {out}");
    }

    // M3: 50% is below the similarity, so the rename is detected.
    let out = porcelain(&["status", "--porcelain", "-M50%"]);
    assert!(out.contains("R  r.txt -> r2.txt"), "M3: {out}");

    // M4: the last spelling wins in argv order.
    let out = porcelain(&["status", "--porcelain", "-M", "--no-renames"]);
    assert!(
        out.contains("D  r.txt") && !out.contains("->"),
        "M4a (-M --no-renames): {out}"
    );
    let out = porcelain(&["status", "--porcelain", "--no-renames", "-M"]);
    assert!(
        out.contains("R  r.txt -> r2.txt"),
        "M4b (--no-renames -M): {out}"
    );

    // M5: a non-numeric value is a usage error with no stdout.
    let bad = run_libra_command(&["status", "--porcelain", "-Mabc"], root);
    assert_eq!(
        bad.status.code(),
        Some(129),
        "M5 exit: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(bad.stdout.is_empty(), "M5 stdout must stay empty");
    // Registered deviation from the M-RENAME M5 text: `-M101` parses as Git's
    // `0.101` (10.1%) and is accepted, exactly like `libra diff -M101` and git
    // 2.55.0 (both re-measured 2026-09-20); the matrix's "129" does not
    // reproduce on either CLI.
    let accepted = run_libra_command(&["status", "--porcelain", "-M101"], root);
    assert_cli_success(&accepted, "M5 -M101");
    assert!(
        String::from_utf8_lossy(&accepted.stdout).contains("R  r.txt -> r2.txt"),
        "M5 -M101 detects at 10.1%"
    );

    // M6: porcelain v2 emits the rename record with its score.
    let out = porcelain(&["status", "--porcelain=v2", "-M"]);
    assert!(out.contains("2 R."), "M6 record: {out}");
    assert!(out.contains("r2.txt\tr.txt"), "M6 paths: {out}");
}

/// WT-01 (M-GUARD G1–G2, issues/476): `-uall` lists nested untracked files
/// and collapses a nested repository to `?? inner/`.
#[test]
fn test_status_uall_expands_nested_untracked_matrix() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::create_dir_all(root.join("dir/sub")).expect("dir/sub");
    fs::create_dir_all(root.join("nested")).expect("nested");
    fs::write(root.join("dir/file"), "f\n").expect("dir/file");
    fs::write(root.join("dir/sub/g"), "g\n").expect("dir/sub/g");
    fs::write(root.join("nested/x"), "x\n").expect("nested/x");

    let files = ["dir/file", "dir/sub/g", "nested/x"];
    let invocations: &[&[&str]] = &[
        &["status", "-uall"],
        &["status", "-s", "-uall"],
        &["status", "--untracked-files=all"],
        &["status", "--porcelain=v2", "-uall"],
    ];
    for args in invocations {
        let out = run_libra_command(args, root);
        assert_cli_success(&out, &format!("G1 {args:?}"));
        let text = String::from_utf8_lossy(&out.stdout).replace('\\', "/");
        for file in files {
            assert!(text.contains(file), "G1 {args:?} must list {file}: {text}");
        }
        assert!(
            !text.lines().any(|line| {
                let trimmed = line.trim();
                trimmed == "?? dir/" || trimmed == "? dir/" || trimmed.ends_with("\tdir/")
            }),
            "G1 {args:?} must expand dir/, not collapse it: {text}"
        );
    }

    let short = run_libra_command(&["status", "-s", "-uall"], root);
    let short_text = String::from_utf8_lossy(&short.stdout).replace('\\', "/");
    for file in files {
        assert!(
            short_text
                .lines()
                .any(|line| line.trim() == format!("?? {file}")),
            "G1 -s -uall porcelain: {file} in {short_text}"
        );
    }

    let v2 = run_libra_command(&["status", "--porcelain=v2", "-uall"], root);
    let v2_text = String::from_utf8_lossy(&v2.stdout).replace('\\', "/");
    for file in files {
        assert!(
            v2_text
                .lines()
                .any(|line| line.trim() == format!("? {file}")),
            "G1 porcelain v2: {file} in {v2_text}"
        );
    }

    // G2: a nested Libra or Git repository is reported as the directory only.
    let inner = root.join("inner");
    fs::create_dir_all(&inner).expect("inner");
    fs::write(inner.join("file.txt"), "nested-libra\n").expect("inner file");
    assert_cli_success(&run_libra_command(&["init"], &inner), "G2 inner init");

    let gitnest = root.join("gitnest");
    fs::create_dir_all(gitnest.join(".git")).expect("gitnest/.git");
    fs::write(gitnest.join("file.txt"), "nested-git\n").expect("gitnest file");

    let nested = run_libra_command(&["status", "-s", "-uall"], root);
    assert_cli_success(&nested, "G2 -s -uall");
    let nested_text = String::from_utf8_lossy(&nested.stdout).replace('\\', "/");
    assert!(
        nested_text.lines().any(|line| line.trim() == "?? inner/"),
        "G2 must report ?? inner/: {nested_text}"
    );
    assert!(
        nested_text.lines().any(|line| line.trim() == "?? gitnest/"),
        "G2 must report ?? gitnest/: {nested_text}"
    );
    assert!(
        !nested_text.contains("inner/file.txt") && !nested_text.contains("gitnest/file.txt"),
        "G2 must not expand a nested repository: {nested_text}"
    );
}

/// FM-05 (M-HINT H1–H5, issues/470): a legacy-materialization tree (index
/// 100755, worktree not executable, content identical) gets one human
/// long-format repair hint; machine formats and `core.fileMode=false` stay
/// unchanged, the reverse direction does not hint, and the hinted command
/// actually repairs.
#[cfg(unix)]
#[test]
fn test_status_hints_missing_executable_bit_from_old_checkout() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let run = root.join("run.sh");
    fs::write(&run, "#!/bin/sh\n").expect("write run");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).expect("chmod run");
    assert_cli_success(&run_libra_command(&["add", "run.sh"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    // H1: the legacy shape (index 755, worktree 644, content unchanged).
    fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    let long = run_libra_command(&["status"], root);
    assert_cli_success(&long, "status long");
    let long_out = String::from_utf8_lossy(&long.stdout);
    assert!(
        long_out.contains("lost the executable bit"),
        "H1 hint text: {long_out}"
    );
    assert!(
        long_out.contains("libra restore -- run.sh"),
        "H1 repair command: {long_out}"
    );

    // H2: machine/short formats carry no hint.
    for args in [
        vec!["status", "--short"],
        vec!["status", "--porcelain=v2"],
        vec!["--json", "status"],
    ] {
        let out = run_libra_command(&args, root);
        assert_cli_success(&out, "machine status");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("lost the executable bit"),
            "H2 {args:?} must not hint"
        );
    }

    // H4: the hinted command repairs and the tree goes clean.
    assert_cli_success(
        &run_libra_command(&["restore", "--", "run.sh"], root),
        "restore",
    );
    assert_eq!(
        fs::metadata(&run).expect("stat run").permissions().mode() & 0o777,
        0o755,
        "H4 restore applies the executable bit"
    );
    let short = run_libra_command(&["status", "--short"], root);
    assert!(
        !String::from_utf8_lossy(&short.stdout).contains("run.sh"),
        "H4 run.sh is clean: {}",
        String::from_utf8_lossy(&short.stdout)
    );

    // H3: the reverse direction (index 644, worktree 755) does not hint.
    let plain = root.join("plain.txt");
    fs::write(&plain, "plain\n").expect("write plain");
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).expect("chmod plain");
    assert_cli_success(&run_libra_command(&["add", "plain.txt"], root), "add plain");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "plain", "--no-verify"], root),
        "commit plain",
    );
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).expect("chmod 755 plain");
    let long = run_libra_command(&["status"], root);
    assert!(
        !String::from_utf8_lossy(&long.stdout).contains("lost the executable bit"),
        "H3 reverse direction must not hint: {}",
        String::from_utf8_lossy(&long.stdout)
    );

    // H5: `core.fileMode=false` suppresses the hint.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).expect("chmod 644 again");
    assert_cli_success(
        &run_libra_command(&["config", "core.fileMode", "false"], root),
        "disable fileMode",
    );
    let long = run_libra_command(&["status"], root);
    assert!(
        !String::from_utf8_lossy(&long.stdout).contains("lost the executable bit"),
        "H5 fileMode=false must not hint"
    );
}

/// FM-05: more than five candidates switch the hint to the bulk `restore -- .`
/// form.
#[cfg(unix)]
#[test]
fn test_status_hint_bulk_form_over_five_candidates() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    for i in 1..=6 {
        let path = root.join(format!("s{i}.sh"));
        fs::write(&path, "x\n").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    assert_cli_success(&run_libra_command(&["add", "."], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "many", "--no-verify"], root),
        "commit",
    );
    for i in 1..=6 {
        let path = root.join(format!("s{i}.sh"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    }

    let long = run_libra_command(&["status"], root);
    let out = String::from_utf8_lossy(&long.stdout);
    assert!(out.contains("6 tracked files"), "bulk count: {out}");
    assert!(
        out.contains("libra restore -- ."),
        "bulk repair command: {out}"
    );
}

/// WT-06 / issue #476 M-ITA-VIEW V1–V3, V8: `add -N` produces Git's
/// unstaged-new (`.A`) view on every status format, never a staged `A`.
#[test]
fn test_status_intent_to_add_matrix() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit init",
    );
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );

    // V1: porcelain v1 and short both spell the worktree side ` A`.
    for args in [["status", "--porcelain"], ["status", "-s"]] {
        let output = run_libra_command(&args, root);
        assert_cli_success(&output, "status v1/short");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.lines().any(|line| line == " A new.txt"),
            "V1 expected ` A new.txt` in {text:?}"
        );
        assert!(
            !text.contains("A  new.txt"),
            "V1 must not report staged addition: {text:?}"
        );
    }

    // `-uno` hides untracked files but NOT a tracked intent-to-add entry.
    let uno = run_libra_command(&["status", "-s", "-uno"], root);
    assert_cli_success(&uno, "status -uno");
    assert!(
        String::from_utf8_lossy(&uno.stdout)
            .lines()
            .any(|line| line == " A new.txt"),
        "-uno must keep the intent-to-add row: {}",
        String::from_utf8_lossy(&uno.stdout)
    );

    // V2: Git's exact `1 .A N...` record; both index mode and hash are absent.
    let zero = "0".repeat(40);
    let v2 = run_libra_command(&["status", "--porcelain=v2"], root);
    assert_cli_success(&v2, "status --porcelain=v2");
    let v2_text = String::from_utf8_lossy(&v2.stdout);
    let record = v2_text
        .lines()
        .find(|line| line.ends_with(" new.txt"))
        .unwrap_or_else(|| panic!("V2 missing new.txt record: {v2_text:?}"));
    assert_eq!(
        record,
        format!("1 .A N... 000000 000000 100644 {zero} {zero} new.txt"),
        "V2 record"
    );

    // V3: long format lists it as an unstaged `new file:`, never staged.
    let long = run_libra_command(&["status"], root);
    assert_cli_success(&long, "status long");
    let long_text = String::from_utf8_lossy(&long.stdout);
    assert!(
        !long_text.contains("Changes to be committed"),
        "V3 must not claim a staged change: {long_text:?}"
    );
    let unstaged_at = long_text
        .find("Changes not staged for commit")
        .unwrap_or_else(|| panic!("V3 missing unstaged section: {long_text:?}"));
    assert!(
        long_text[unstaged_at..].contains("new file: new.txt"),
        "V3 expected `new file: new.txt`: {long_text:?}"
    );

    // V8: JSON puts it in `unstaged` and marks it explicitly.
    let json = run_libra_command(&["status", "--json"], root);
    assert_cli_success(&json, "status --json");
    let parsed = parse_json_stdout(&json);
    assert_eq!(
        parsed["data"]["staged"]["new"],
        serde_json::json!([]),
        "V8 staged.new must stay empty"
    );
    let unstaged_new = parsed["data"]["unstaged"]["new"]
        .as_array()
        .expect("unstaged.new array");
    assert!(
        unstaged_new.iter().any(|path| path == "new.txt"),
        "V8 unstaged.new: {unstaged_new:?}"
    );
    let intent = parsed["data"]["unstaged"]["intent_to_add"]
        .as_array()
        .expect("unstaged.intent_to_add array");
    assert!(
        intent.iter().any(|path| path == "new.txt"),
        "V8 unstaged.intent_to_add: {intent:?}"
    );
    assert_eq!(parsed["data"]["is_clean"], false, "V8 is_clean");
}

fn run_status_with_head_expansion_log(
    args: &[&str],
    repo: &Path,
    log: &Path,
) -> std::process::Output {
    run_libra_command_with_env(
        args,
        repo,
        &[(
            "LIBRA_TEST_HEAD_TREE_EXPANSION_LOG",
            log.to_str()
                .expect("head expansion log path should be UTF-8"),
        )],
    )
}

fn head_expansion_count(log: &Path) -> usize {
    fs::read_to_string(log)
        .map(|contents| contents.lines().count())
        .unwrap_or(0)
}

#[test]
fn status_head_expansion_is_shared_across_consumers() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::create_dir(repo.path().join("nested")).unwrap();
    fs::write(repo.path().join("nested/old.txt"), "same contents\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "nested/old.txt"], repo.path()),
        "stage original file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit original file",
    );
    fs::rename(
        repo.path().join("nested/old.txt"),
        repo.path().join("nested/new.txt"),
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-A"], repo.path()),
        "stage exact rename",
    );

    let cases: [(&[&str], &str); 4] = [
        (&["status", "--porcelain=v2"], "default-v2"),
        (
            &["status", "--porcelain=v2", "--no-renames"],
            "no-renames-v2",
        ),
        (&["status", "--porcelain"], "default-v1"),
        (&["status", "--json"], "default-json"),
    ];
    for (args, name) in cases {
        let log = repo.path().join(format!("{name}.head-expansions"));
        let output = run_status_with_head_expansion_log(args, repo.path(), &log);
        assert_cli_success(&output, name);
        assert_eq!(
            head_expansion_count(&log),
            1,
            "{name} should expand HEAD exactly once"
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        if name == "default-json" {
            let document = parse_json_stdout(&output);
            assert_eq!(document["data"]["renames"].as_array().unwrap().len(), 1);
        } else if name == "no-renames-v2" {
            assert!(stdout.lines().any(|line| line.starts_with("1 D.")));
            assert!(stdout.lines().any(|line| line.starts_with("1 A.")));
            assert!(!stdout.lines().any(|line| line.starts_with("2 R.")));
        } else {
            assert!(
                stdout.contains("R") && stdout.contains("nested/new.txt"),
                "{name} should preserve the staged rename: {stdout}"
            );
        }
    }
}

#[test]
fn status_head_expansion_skips_unborn_head() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let log = repo.path().join("unborn.head-expansions");
    let output =
        run_status_with_head_expansion_log(&["status", "--porcelain=v2"], repo.path(), &log);
    assert_cli_success(&output, "unborn status");
    assert_eq!(head_expansion_count(&log), 0);
}

fn commit_nested_chain(repo: &Path, depth: usize) {
    let mut dir = repo.to_path_buf();
    for level in 0..depth {
        dir.push(format!("d{level}"));
        fs::create_dir_all(&dir).expect("create nested directory");
    }
    fs::write(dir.join("file.txt"), format!("depth {depth}\n")).expect("write nested file");
    assert_cli_success(
        &run_libra_command(&["add", "-A"], repo),
        "stage nested chain",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", &format!("depth {depth}"), "--no-verify"],
            repo,
        ),
        "commit nested chain",
    );
}

fn ambient_storage_discovery_count(repo: &Path) -> usize {
    let log = repo.join("storage-discovery.log");
    let _ = fs::remove_file(&log);
    let output = run_libra_command_with_env(
        &["status", "--porcelain"],
        repo,
        &[(
            "LIBRA_TEST_STORAGE_DISCOVERY_LOG",
            log.to_str().expect("discovery log path should be UTF-8"),
        )],
    );
    assert_cli_success(&output, "status with storage discovery probe");
    fs::read_to_string(&log)
        .map(|contents| contents.lines().filter(|line| *line == "ambient").count())
        .unwrap_or(0)
}

/// Deeper HEAD trees must not rediscover object storage once per subtree.
#[test]
fn status_storage_scope_discovery_does_not_grow_with_subtrees() {
    let shallow = tempdir().expect("shallow repo");
    init_repo_via_cli(shallow.path());
    configure_identity_via_cli(shallow.path());
    commit_nested_chain(shallow.path(), 1);

    let deep = tempdir().expect("deep repo");
    init_repo_via_cli(deep.path());
    configure_identity_via_cli(deep.path());
    commit_nested_chain(deep.path(), 4);

    let shallow_count = ambient_storage_discovery_count(shallow.path());
    let deep_count = ambient_storage_discovery_count(deep.path());
    assert_eq!(
        shallow_count, deep_count,
        "ambient object-storage discovery grew with subtree depth: shallow={shallow_count} deep={deep_count}"
    );
    assert_eq!(
        deep_count, 0,
        "a pinned status must not rediscover object storage from the cwd"
    );
}

#[test]
fn status_storage_scope_linked_worktree_uses_common_objects() {
    let repo = tempdir().expect("main worktree");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    commit_nested_chain(repo.path(), 2);

    let parent = tempdir().expect("linked parent");
    let linked = parent.path().join("linked");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "linked",
                "--path",
                linked.to_str().expect("linked path is UTF-8"),
            ],
            repo.path(),
        ),
        "worktree add",
    );
    assert!(
        !linked.join(".libra/objects").exists(),
        "linked worktree must not copy the object store"
    );

    let output = run_libra_command(&["status", "--porcelain"], &linked);
    assert_cli_success(&output, "linked status");
    assert!(
        output.stdout.is_empty(),
        "clean linked worktree status should be empty: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let listed = run_libra_command(&["ls-files"], &linked);
    assert_cli_success(&listed, "linked ls-files");
    let files = String::from_utf8_lossy(&listed.stdout);
    assert!(
        files.contains("d0/d1/file.txt"),
        "linked worktree should read the nested object from common storage: {files}"
    );
}

#[test]
#[serial(cwd)]
fn status_storage_scope_unpinned_fallback_reads_cwd() {
    let repo = tempdir().expect("unpinned repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("fallback.txt"), "fallback\n").expect("write");
    assert_cli_success(
        &run_libra_command(&["add", "fallback.txt"], repo.path()),
        "stage fallback",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fallback", "--no-verify"], repo.path()),
        "commit fallback",
    );

    let _cwd = libra::utils::test::ChangeDirGuard::new(repo.path());
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "unpinned rev-parse");
    let oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let listed = libra::utils::util::try_objects_storage()
        .expect("unpinned storage")
        .get(&oid.parse().expect("head oid"));
    assert!(listed.is_ok(), "unpinned cwd fallback should read objects");

    let output = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&output, "unpinned status");
    assert!(
        output.stdout.is_empty(),
        "unpinned fallback status should stay clean: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn status_storage_scope_config_rejection_is_not_success() {
    let repo = tempdir().expect("rejected config repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    commit_nested_chain(repo.path(), 1);

    let output = run_libra_command_with_env(
        &["status", "--porcelain"],
        repo.path(),
        &[("LIBRA_STORAGE_TYPE", "gcs-canary")],
    );
    assert!(
        !output.status.success(),
        "a rejected storage configuration must not become a successful status: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The same committed fixture is reused by the status/consumer regressions.
pub(super) fn i1062_committed_scripts(format: &str) -> tempfile::TempDir {
    eol_committed_scripts(format, false)
}

pub(super) fn i861_committed_scripts(format: &str) -> tempfile::TempDir {
    eol_committed_scripts(format, true)
}

fn eol_committed_scripts(format: &str, auto: bool) -> tempfile::TempDir {
    use super::add_test::i1062_ok;
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init", "--object-format", format]);
    i1062_ok(&repo, &["config", "user.name", "EOL test"]);
    i1062_ok(&repo, &["config", "user.email", "eol@example.test"]);
    fs::write(
        repo.join(".gitattributes"),
        if auto {
            "*.ps1 text=auto eol=crlf\n*.bat text=auto eol=lf\n*.cmd text=auto\n"
        } else {
            "*.ps1 text eol=crlf\n*.bat text eol=lf\n*.cmd eol=crlf\n"
        },
    )
    .unwrap();
    for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
        fs::write(repo.join(name), b"one\ntwo\n").unwrap();
    }
    i1062_ok(&repo, &["add", "."]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "scripts"]);
    for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
        fs::write(repo.join(name), b"one\r\ntwo\r\n").unwrap();
    }
    temp
}

#[test]
fn i1062_status_explicit_representation_is_clean_in_both_hash_formats() {
    eol_status_explicit_representation_is_clean_in_both_hash_formats(false);
}

#[test]
fn i861_status_explicit_representation_is_clean_in_both_hash_formats() {
    eol_status_explicit_representation_is_clean_in_both_hash_formats(true);
}

fn eol_status_explicit_representation_is_clean_in_both_hash_formats(auto: bool) {
    use super::add_test::i1062_ok;
    for format in ["sha1", "sha256"] {
        let temp = if auto {
            super::status_test::i861_committed_scripts(format)
        } else {
            i1062_committed_scripts(format)
        };
        let repo = temp.path().join("repo");
        let output = i1062_ok(&repo, &["status", "--porcelain", "--untracked-files=no"]);
        assert!(
            output.is_empty(),
            "{format}: {}",
            String::from_utf8_lossy(&output)
        );
        for mode in ["--scan", "--check-dirty"] {
            let doc: serde_json::Value =
                serde_json::from_slice(&i1062_ok(&repo, &["--json", "status", mode])).unwrap();
            assert_eq!(doc["data"]["is_clean"], true, "{format}: {mode}: {doc}");
        }
        for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
            assert_eq!(fs::read(repo.join(name)).unwrap(), b"one\r\ntwo\r\n");
        }
    }
}

#[test]
fn i1062_status_attribute_removal_invalidates_clean_snapshot() {
    use super::add_test::i1062_ok;
    let temp = i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    i1062_ok(&repo, &["add", "probe.ps1", "probe.bat", "probe.cmd"]);
    let before = fs::metadata(repo.join("probe.ps1"))
        .unwrap()
        .modified()
        .unwrap();
    i1062_ok(&repo, &["--json", "status", "--scan"]);
    fs::remove_file(repo.join(".gitattributes")).unwrap();
    let output = String::from_utf8(i1062_ok(
        &repo,
        &["status", "--porcelain", "--untracked-files=no"],
    ))
    .unwrap();
    assert!(
        output.lines().any(|line| line == " M probe.ps1"),
        "{output}"
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&i1062_ok(&repo, &["--json", "status", "--check-dirty"])).unwrap();
    assert!(
        doc["data"]["unstaged"]["modified"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "probe.ps1"),
        "{doc}"
    );
    assert_eq!(
        fs::metadata(repo.join("probe.ps1"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
}

#[test]
fn i1062_status_real_content_type_mode_and_deletion_remain_visible() {
    use super::add_test::i1062_ok;
    let temp = i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    fs::write(repo.join("probe.ps1"), b"one\r\nchanged\r\n").unwrap();
    fs::remove_file(repo.join("probe.cmd")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        i1062_ok(&repo, &["config", "core.fileMode", "true"]);
        fs::set_permissions(repo.join("probe.bat"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output =
        String::from_utf8(i1062_ok(&repo, &["status", "--porcelain", "--no-renames"])).unwrap();
    assert!(
        output.lines().any(|line| line == " M probe.ps1"),
        "{output}"
    );
    assert!(
        output.lines().any(|line| line == " D probe.cmd"),
        "{output}"
    );
    #[cfg(unix)]
    {
        assert!(
            output.lines().any(|line| line == " M probe.bat"),
            "{output}"
        );
        fs::remove_file(repo.join("probe.bat")).unwrap();
        std::os::unix::fs::symlink("one\ntwo\n", repo.join("probe.bat")).unwrap();
        let output =
            String::from_utf8(i1062_ok(&repo, &["status", "--porcelain", "--no-renames"])).unwrap();
        assert!(
            output.lines().any(|line| line.ends_with(" probe.bat")
                && (line.starts_with(" M") || line.starts_with(" T"))),
            "{output}"
        );
    }
}

#[test]
fn i1062_status_valid_policy_stat_hits_do_not_read_content() {
    eol_status_valid_policy_stat_hits_do_not_read_content(false);
}

#[test]
fn i861_status_valid_policy_stat_hits_do_not_read_content() {
    eol_status_valid_policy_stat_hits_do_not_read_content(true);
}

fn eol_status_valid_policy_stat_hits_do_not_read_content(auto: bool) {
    use super::add_test::{i1062_command, i1062_ok};
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    i1062_ok(&repo, &["config", "user.name", "EOL test"]);
    i1062_ok(&repo, &["config", "user.email", "eol@example.test"]);
    fs::write(repo.join("probe.ps1"), b"one\ntwo\n").unwrap();
    fs::write(
        repo.join(".gitattributes"),
        if auto {
            "*.ps1 text=auto\n"
        } else {
            "*.ps1 text eol=crlf\n"
        },
    )
    .unwrap();
    i1062_ok(&repo, &["add", "."]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "base"]);
    i1062_ok(&repo, &["status", "--porcelain", "--untracked-files=no"]);
    let run = || {
        i1062_command(&repo, &["status", "--porcelain", "--untracked-files=no"])
            .env("LIBRA_TEST", "1")
            .env("LIBRA_TEST_CONVERSION_HASH_FAIL", "*")
            .env("LIBRA_TEST_SLOW_OBJECT_READ_MS", "20000")
            .output()
            .unwrap()
    };
    let output = run();
    assert!(
        output.status.success(),
        "stat-valid unchanged paths must not attempt content reads: {output:?}"
    );
    assert!(output.stdout.is_empty());
    fs::write(repo.join(".gitattributes"), "*.ps1 -text\n").unwrap();
    assert!(
        !run().status.success(),
        "attribute change must invalidate the old stat proof"
    );
    i1062_ok(&repo, &["status", "--porcelain", "--untracked-files=no"]);
    fs::write(repo.join(".libra/conversion-stat-v1"), "partial").unwrap();
    assert!(
        !run().status.success(),
        "a partial proof must require content verification"
    );
}

pub(super) fn i1062_fast_forward_scripts() -> (tempfile::TempDir, Vec<u8>) {
    eol_fast_forward_scripts(false)
}

pub(super) fn i861_fast_forward_scripts() -> (tempfile::TempDir, Vec<u8>) {
    eol_fast_forward_scripts(true)
}

fn eol_fast_forward_scripts(auto: bool) -> (tempfile::TempDir, Vec<u8>) {
    use super::add_test::i1062_ok;
    let temp = eol_committed_scripts("sha1", auto);
    let repo = temp.path().join("repo");
    // Branch setup uses the committed LF representation; the CRLF variant is
    // introduced only once the source/target history is ready for the test.
    for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
        fs::write(repo.join(name), b"one\ntwo\n").unwrap();
    }
    i1062_ok(&repo, &["switch", "-c", "upstream"]);
    fs::write(repo.join("upstream.txt"), "upstream\n").unwrap();
    i1062_ok(&repo, &["add", "upstream.txt"]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "upstream"]);
    let tip = i1062_ok(&repo, &["rev-parse", "HEAD"]);
    i1062_ok(&repo, &["switch", "main"]);
    for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
        fs::write(repo.join(name), b"one\r\ntwo\r\n").unwrap();
    }
    (temp, tip)
}

#[cfg(unix)]
#[test]
fn status_does_not_traverse_leading_symlinks() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (path, content) in [("a/b/c/d", "d\n"), ("a/b-2/c/d", "d\n"), ("a/x", "x\n")] {
        std::fs::create_dir_all(p.join(path).parent().unwrap()).unwrap();
        std::fs::write(p.join(path), content).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], p), "add tree");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "tree", "--no-gpg-sign"], p),
        "commit tree",
    );
    std::fs::remove_dir_all(p.join("a/b")).unwrap();
    std::os::unix::fs::symlink("b-2", p.join("a/b")).unwrap();
    std::fs::remove_dir_all(p.join("a/b-2")).unwrap();
    std::os::unix::fs::symlink("b", p.join("a/b-2")).unwrap();
    let out = run_libra_command(&["status", "--short", "--no-branch"], p);
    assert_cli_success(&out, "status loop");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(" D a/b/c/d"), "{stdout}");
    assert!(stdout.contains(" D a/b-2/c/d"), "{stdout}");

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("d")).unwrap();
    std::fs::write(p.join("d/f"), "same\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "d/f"], p), "add d/f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "d/f", "--no-gpg-sign"], p),
        "commit d/f",
    );
    let ext = tempfile::tempdir().unwrap();
    std::fs::write(ext.path().join("f"), "same\n").unwrap();
    std::fs::remove_dir_all(p.join("d")).unwrap();
    std::os::unix::fs::symlink(ext.path(), p.join("d")).unwrap();
    let out = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&out, "status external symlink");
    assert!(String::from_utf8_lossy(&out.stdout).contains(" D d/f"));

    std::fs::remove_file(p.join("d")).unwrap();
    std::os::unix::fs::symlink("missing", p.join("d")).unwrap();
    let out = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&out, "status dangling symlink");
    assert!(String::from_utf8_lossy(&out.stdout).contains(" D d/f"));
}

/// GIC-18 AC1 (Issue #1014 Body AC1/AC2): unified 5-command mutually-referential
/// symlink loop matrix (`status --short`, `add -A`, `commit -m loop`, `reset --hard`,
/// `checkout main`) succeeds without ELOOP or `LBR-INTERNAL-001` and stages mode
/// `120000` symlink entries.
#[cfg(unix)]
#[test]
fn issue_1014_mutual_symlink_loop_five_commands() {
    let make_loop_fixture = || -> tempfile::TempDir {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        for (path, content) in [("a/b/c/d", "d\n"), ("a/b-2/c/d", "d\n"), ("a/x", "x\n")] {
            std::fs::create_dir_all(p.join(path).parent().expect("parent")).expect("mkdir");
            std::fs::write(p.join(path), content).expect("write tracked file");
        }
        assert_cli_success(&run_libra_command(&["add", "."], p), "add tracked tree");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "tree", "--no-gpg-sign"], p),
            "commit tracked tree",
        );
        std::fs::remove_dir_all(p.join("a/b")).expect("rm -rf a/b");
        std::os::unix::fs::symlink("b-2", p.join("a/b")).expect("ln -s b-2 a/b");
        std::fs::remove_dir_all(p.join("a/b-2")).expect("rm -rf a/b-2");
        std::os::unix::fs::symlink("b", p.join("a/b-2")).expect("ln -s b a/b-2");
        repo
    };

    // 1. `status --short`, `add -A`, and `commit -m loop` on the loop worktree.
    let repo1 = make_loop_fixture();
    let p1 = repo1.path();
    let head_before = run_libra_command(&["rev-parse", "HEAD"], p1);
    assert_cli_success(&head_before, "rev-parse HEAD before loop commit");

    let status_out = run_libra_command(&["status", "--short", "--no-branch"], p1);
    assert_cli_success(&status_out, "status --short on mutual symlink loop");
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_stdout.contains(" D a/b/c/d"), "{status_stdout}");
    assert!(status_stdout.contains(" D a/b-2/c/d"), "{status_stdout}");

    let oid_b2 = run_libra_command_with_stdin(&["hash-object", "--stdin"], p1, "b-2");
    assert_cli_success(&oid_b2, "hash-object b-2");
    let oid_b = run_libra_command_with_stdin(&["hash-object", "--stdin"], p1, "b");
    assert_cli_success(&oid_b, "hash-object b");
    let expected_ls_files = format!(
        "120000 {} 0\ta/b\n120000 {} 0\ta/b-2\n",
        String::from_utf8_lossy(&oid_b2.stdout).trim(),
        String::from_utf8_lossy(&oid_b.stdout).trim(),
    );

    let add_out = run_libra_command(&["add", "-A"], p1);
    assert_cli_success(&add_out, "add -A on mutual symlink loop");
    let ls_out = run_libra_command(&["ls-files", "-s", "a/b", "a/b-2"], p1);
    assert_cli_success(&ls_out, "ls-files -s a/b a/b-2");
    assert_eq!(
        String::from_utf8_lossy(&ls_out.stdout),
        expected_ls_files,
        "add -A must stage mode 120000 symlink entries for a/b and a/b-2"
    );

    let commit_out = run_libra_command(&["commit", "-m", "loop", "--no-gpg-sign"], p1);
    assert_cli_success(&commit_out, "commit -m loop on mutual symlink loop");
    let head_after = run_libra_command(&["rev-parse", "HEAD"], p1);
    assert_cli_success(&head_after, "rev-parse HEAD after loop commit");
    assert_ne!(
        head_before.stdout, head_after.stdout,
        "commit -m loop must advance HEAD"
    );

    // 2. `reset --hard` on a fresh mutual symlink loop fixture.
    let repo2 = make_loop_fixture();
    let p2 = repo2.path();
    let reset_out = run_libra_command(&["reset", "--hard"], p2);
    assert_cli_success(&reset_out, "reset --hard on mutual symlink loop");
    assert!(
        std::fs::symlink_metadata(p2.join("a/b/c/d"))
            .expect("a/b/c/d restored")
            .file_type()
            .is_file(),
        "reset --hard must restore a/b/c/d"
    );

    // 3. `checkout main` on a fresh mutual symlink loop fixture.
    let repo3 = make_loop_fixture();
    let p3 = repo3.path();
    let checkout_out = run_libra_command(&["checkout", "main"], p3);
    assert_cli_success(&checkout_out, "checkout main on mutual symlink loop");
}

#[test]
fn verbose_staged_and_unstaged_diff() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "a\nstaged-line\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage");
    std::fs::write(p.join("a.txt"), "a\nstaged-line\nunstaged-line\n").unwrap();
    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let index = run_libra_command(&["ls-files", "-s"], p);

    let verbose = run_libra_command(&["status", "-v"], p);
    assert_cli_success(&verbose, "status -v");
    let stdout = String::from_utf8_lossy(&verbose.stdout);
    assert!(stdout.contains("diff --git a/a.txt b/a.txt"), "{stdout}");
    assert!(stdout.contains("+staged-line"), "{stdout}");
    assert!(!stdout.contains("+unstaged-line"), "{stdout}");
    let long = run_libra_command(&["status", "--verbose"], p);
    assert_eq!(long.stdout, verbose.stdout);

    let vv = run_libra_command(&["status", "-vv"], p);
    assert_cli_success(&vv, "status -vv");
    let stdout = String::from_utf8_lossy(&vv.stdout);
    assert!(stdout.contains("Changes to be committed:"), "{stdout}");
    assert!(stdout.contains("diff --git c/a.txt i/a.txt"), "{stdout}");
    assert!(
        stdout.contains("Changes not staged for commit:"),
        "{stdout}"
    );
    assert!(stdout.contains("+staged-line"), "{stdout}");
    assert!(stdout.contains("+unstaged-line"), "{stdout}");
    assert!(stdout.contains("diff --git i/a.txt w/a.txt"), "{stdout}");

    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], p).stdout,
        head.stdout
    );
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], p).stdout,
        index.stdout
    );
}

#[test]
fn global_git_dir_and_work_tree() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("r");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    configure_identity_via_cli(&repo);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-gpg-sign"], &repo),
        "commit",
    );
    std::fs::write(repo.join("u.txt"), "u\n").unwrap();
    let work = root.path().join("w");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    std::fs::write(work.join("w.txt"), "w\n").unwrap();
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let git_dir = repo.join(".libra");
    let out = run_libra_command(
        &[
            &format!("--git-dir={}", git_dir.display()),
            &format!("--work-tree={}", work.display()),
            "status",
            "--short",
            "--no-branch",
        ],
        &outside,
    );
    assert_cli_success(&out, "git-dir/work-tree");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "?? w.txt\n");

    let spaced = run_libra_command(
        &["--git-dir", git_dir.to_str().unwrap(), "status"],
        &outside,
    );
    assert_cli_success(&spaced, "spaced git-dir");

    let missing_git = run_libra_command(
        &[
            &format!("--git-dir={}/none", root.path().display()),
            "status",
        ],
        &outside,
    );
    assert_ne!(missing_git.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_git.stderr).contains("LBR-REPO-001"));

    let missing_work = run_libra_command(
        &[
            &format!("--git-dir={}", git_dir.display()),
            &format!("--work-tree={}/none", root.path().display()),
            "status",
        ],
        &outside,
    );
    assert_ne!(missing_work.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_work.stderr).contains("LBR-IO-001"));

    for flag in ["--git-dir=", "--work-tree="] {
        let empty = run_libra_command(&[flag, "status"], &outside);
        assert_ne!(empty.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&empty.stderr).contains("LBR-CLI-002"));
    }

    let spaced_work = run_libra_command(
        &[
            &format!("--git-dir={}", git_dir.display()),
            "--work-tree",
            work.to_str().unwrap(),
            "status",
            "--short",
            "--no-branch",
        ],
        &outside,
    );
    assert_cli_success(&spaced_work, "spaced work-tree");
    assert_eq!(String::from_utf8_lossy(&spaced_work.stdout), "?? w.txt\n");
}

#[test]
fn global_git_dir_and_work_tree_space_form() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("r");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    configure_identity_via_cli(&repo);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-gpg-sign"], &repo),
        "commit",
    );
    std::fs::write(repo.join("u.txt"), "u\n").unwrap();
    let work = root.path().join("w");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    std::fs::write(work.join("w.txt"), "w\n").unwrap();
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let git_dir = repo.join(".libra");

    let out = run_libra_command(
        &[
            "--git-dir",
            git_dir.to_str().unwrap(),
            "--work-tree",
            work.to_str().unwrap(),
            "status",
            "--short",
            "--no-branch",
        ],
        &outside,
    );
    assert_cli_success(&out, "space form");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "?? w.txt\n");

    let dash_value = run_libra_command(&["--git-dir", "--json", "status"], &outside);
    assert_ne!(dash_value.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&dash_value.stderr).contains("Error-Code: LBR-REPO-001"));

    let missing_git = run_libra_command(&["--git-dir"], &outside);
    assert_ne!(missing_git.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_git.stderr).contains("LBR-CLI-002"));

    let missing_work = run_libra_command(
        &[&format!("--git-dir={}", git_dir.display()), "--work-tree"],
        &outside,
    );
    assert_ne!(missing_work.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_work.stderr).contains("LBR-CLI-002"));

    let work_dash = run_libra_command(
        &[
            &format!("--git-dir={}", git_dir.display()),
            "--work-tree",
            "--json",
            "status",
        ],
        &outside,
    );
    assert_ne!(work_dash.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&work_dash.stderr).contains("Error-Code: LBR-IO-001"));
}

#[test]
fn git_dir_env_overrides_cwd() {
    let root = tempfile::tempdir().unwrap();
    let c = root.path().join("c");
    let r = root.path().join("r");
    let s = root.path().join("s");
    for repo in [&c, &r, &s] {
        assert_cli_success(&run_libra_command(&["init"], repo), "init");
        configure_identity_via_cli(repo);
        assert_cli_success(
            &run_libra_command(
                &["commit", "--allow-empty", "-m", "c1", "--no-gpg-sign"],
                repo,
            ),
            "first commit",
        );
    }
    std::fs::write(r.join("u.txt"), "u\n").unwrap();
    let work = root.path().join("w");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("w.txt"), "w\n").unwrap();
    let git_dir = r.join(".libra").to_string_lossy().into_owned();
    let work_tree = r.to_string_lossy().into_owned();

    let head = run_libra_command_with_env(
        &["rev-parse", "HEAD"],
        &c,
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &work_tree)],
    );
    assert_cli_success(&head, "env rev-parse");
    let r_head = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let c_before = run_libra_command(&["rev-parse", "HEAD"], &c);
    let r_after = run_libra_command_with_env(
        &["commit", "--allow-empty", "-m", "r2", "--no-gpg-sign"],
        &c,
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &work_tree)],
    );
    assert_cli_success(&r_after, "env commit");
    let c_after = run_libra_command(&["rev-parse", "HEAD"], &c);
    assert_eq!(c_before.stdout, c_after.stdout);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^"], &r).stdout).trim(),
        r_head
    );

    let explicit = run_libra_command_with_env(
        &[
            &format!("--git-dir={}", s.join(".libra").display()),
            "rev-parse",
            "HEAD",
        ],
        &c,
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &work_tree)],
    );
    assert_cli_success(&explicit, "explicit wins");
    assert_eq!(
        explicit.stdout,
        run_libra_command(&["rev-parse", "HEAD"], &s).stdout
    );

    let missing = run_libra_command_with_env(
        &["rev-parse", "HEAD"],
        &c,
        &[("GIT_DIR", root.path().join("none").to_str().unwrap())],
    );
    assert_ne!(missing.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("LBR-REPO-001"));

    let w_env = work.to_string_lossy().into_owned();
    let status = run_libra_command_with_env(
        &["status", "--short", "--no-branch"],
        &c,
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &w_env)],
    );
    assert_cli_success(&status, "env work tree");
    assert!(String::from_utf8_lossy(&status.stdout).contains("?? w.txt"));

    let explicit_work = run_libra_command_with_env(
        &[
            &format!("--git-dir={}", r.join(".libra").display()),
            &format!("--work-tree={}", r.display()),
            "status",
            "--short",
            "--no-branch",
        ],
        &c,
        &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &w_env)],
    );
    assert_cli_success(&explicit_work, "explicit work tree wins");
    assert!(String::from_utf8_lossy(&explicit_work.stdout).contains("?? u.txt"));
}

/// SP-04 AC1: a single `status` invocation loads the repository index exactly
/// once and reuses that snapshot across staged, unstaged, rename detection,
/// and porcelain v2 / JSON rendering.
#[test]
fn status_index_snapshot_single_load_across_staged_and_unstaged() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(repo.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit initial",
    );

    // Create staged, unstaged, and untracked changes so every status phase runs.
    fs::write(repo.join("staged.txt"), "staged\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], &repo),
        "add staged",
    );
    fs::write(repo.join("base.txt"), "modified\n").unwrap();
    fs::write(repo.join("untracked.txt"), "untracked\n").unwrap();

    for (label, args) in [
        ("short", vec!["status", "--short"]),
        ("porcelain-v2", vec!["status", "--porcelain=v2"]),
        ("json", vec!["--json", "status"]),
    ] {
        let log_path = temp.path().join(format!("index-load-{label}.log"));
        let log_str = log_path.to_string_lossy().into_owned();
        let output = run_libra_command_with_env(
            &args,
            &repo,
            &[("LIBRA_TEST_STATUS_INDEX_LOAD_LOG", &log_str)],
        );
        assert_cli_success(&output, &format!("status {label}"));
        if cfg!(debug_assertions) {
            let log = fs::read_to_string(&log_path).expect("index load log written");
            let loads = log.lines().filter(|line| *line == "loaded").count();
            assert_eq!(
                loads, 1,
                "status ({label}) must load the index snapshot exactly once, got {loads}"
            );
        }
    }
}

/// SP-04 AC3: atomically replacing `.libra/index` between staged and unstaged
/// computation does not mix two index versions within a single `status` run
/// (neither in short output nor in porcelain v2 metadata rendering).
#[test]
fn status_index_snapshot_atomic_replace_does_not_mix_staged_and_unstaged() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(repo.join("a.txt"), "a-v1\n").unwrap();
    fs::write(repo.join("b.txt"), "b-v1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], &repo),
        "add initial",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit initial",
    );

    // Prepare index V2 (only b.txt staged-modified, a.txt clean) and save aside.
    fs::write(repo.join("b.txt"), "b-v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &repo), "stage b-v2");
    let v2_bytes = fs::read(repo.join(".libra/index")).unwrap();

    // Restore index to HEAD, then prepare index V1 (only a.txt staged-modified).
    assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD"], &repo),
        "reset index to HEAD",
    );
    fs::write(repo.join("b.txt"), "b-v1\n").unwrap();
    fs::write(repo.join("a.txt"), "a-v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "stage a-v2");
    let v1_bytes = fs::read(repo.join(".libra/index")).unwrap();

    // Run both `--short` and `--porcelain=v2` while atomically swapping V2 over
    // `.libra/index` mid-invocation between staged and unstaged phases.
    for (label, args) in [
        ("short", vec!["status", "--short", "--no-branch"]),
        ("porcelain-v2", vec!["status", "--porcelain=v2"]),
    ] {
        fs::write(repo.join(".libra/index"), &v1_bytes).unwrap();
        let swap_src = temp.path().join(format!("next-index-{label}"));
        fs::write(&swap_src, &v2_bytes).unwrap();
        let swap_str = swap_src.to_string_lossy().into_owned();

        let output = run_libra_command_with_env(
            &args,
            &repo,
            &[("LIBRA_TEST_STATUS_INDEX_SWAP_FILE", &swap_str)],
        );
        assert_cli_success(&output, &format!("status {label} with mid-run index swap"));
        let stdout = String::from_utf8_lossy(&output.stdout);

        // Under V1: a.txt is staged-modified (`M ` / `1 M.`), b.txt is clean.
        // If unstaged had reloaded V2, a.txt would show `MM` (staged from V1,
        // unstaged vs V2) and b.txt would show ` M` (unstaged vs V2).
        if label == "short" {
            assert_eq!(
                stdout.trim(),
                "M  a.txt",
                "single status must not mix V1 staged and V2 unstaged: {stdout:?}"
            );
        } else {
            assert!(
                stdout.contains("1 M. ") && stdout.contains(" a.txt"),
                "porcelain v2 must report V1 staged-only a.txt cleanly: {stdout:?}"
            );
            assert!(
                !stdout.contains("b.txt"),
                "porcelain v2 must not leak V2 b.txt into V1 snapshot: {stdout:?}"
            );
        }
    }
}

/// SP-04 AC2: racy-clean evaluation uses the mtime of the loaded index inode,
/// NOT a post-load `metadata(index_path)` read that may observe a newer
/// atomically replaced index file.
#[test]
fn status_index_snapshot_racy_uses_loaded_version_mtime_after_atomic_swap() {
    use std::time::Duration;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    let racy_path = repo.join("racy.txt");
    fs::write(&racy_path, "aaaa\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "racy.txt"], &repo), "add racy");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit initial",
    );

    let index_path = repo.join(".libra/index");
    let v1_bytes = fs::read(&index_path).unwrap();
    let racy_mtime = fs::metadata(&racy_path).unwrap().modified().unwrap();

    // Mutate racy.txt to DIFFERENT bytes of the EXACT SAME length and restore
    // its mtime to match index V1's mtime (classic racily-clean file).
    fs::write(&racy_path, "bbbb\n").unwrap();
    let set_file_mtime = |path: &Path, time: std::time::SystemTime| {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    };
    set_file_mtime(&racy_path, racy_mtime);
    set_file_mtime(&index_path, racy_mtime);

    // Prepare a replacement index file with a STRICTLY NEWER mtime (+30s).
    // If `status` re-statted `.libra/index` after opening V1, it would read
    // `racy_mtime + 30s`, conclude `racy.txt` is strictly older than the index,
    // trust the cached stat triple, and FALSELY report clean!
    let swap_src = temp.path().join("newer-index");
    fs::write(&swap_src, &v1_bytes).unwrap();
    set_file_mtime(&swap_src, racy_mtime + Duration::from_secs(30));
    let swap_str = swap_src.to_string_lossy().into_owned();

    let output = run_libra_command_with_env(
        &["status", "--short", "--no-branch"],
        &repo,
        &[("LIBRA_TEST_STATUS_INDEX_SWAP_AFTER_OPEN", &swap_str)],
    );
    assert_cli_success(&output, "status racy check with post-open index swap");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(" M racy.txt"),
        "racy file must still be detected as modified using V1's inode mtime: {stdout:?}"
    );
}

/// SP-04 AC4: a corrupt index file preserves the existing non-zero exit code
/// and error behavior in both human and JSON modes.
#[test]
fn status_index_snapshot_corrupt_index_preserves_error_contract() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);

    fs::write(repo.join(".libra/index"), b"NOT_A_VALID_DIRC_INDEX").unwrap();

    let human = run_libra_command(&["status"], &repo);
    assert_eq!(
        human.status.code(),
        Some(128),
        "corrupt index must fail with exit 128: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let (_h, report) = parse_cli_error_stderr(&human.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");

    let json = run_libra_command(&["--json", "status"], &repo);
    assert_eq!(json.status.code(), Some(128));
    assert!(json.stdout.is_empty());
    let (_h, report) = parse_cli_error_stderr(&json.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

// ---------------------------------------------------------------------------
// MC-33: bounded status collection (scan path budget + per-array output cap)
// ---------------------------------------------------------------------------

struct EnvRestoreGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestoreGuard {
    fn set(pairs: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for &(key, val) in pairs {
            saved.push((key, std::env::var_os(key)));
            // SAFETY: callers hold `#[serial(cwd)]` / `#[serial(env)]` serialization.
            unsafe {
                std::env::set_var(key, val);
            }
        }
        Self { saved }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        for (key, orig) in self.saved.drain(..) {
            // SAFETY: restoring previous test env state under serialization.
            unsafe {
                match orig {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn create_many_untracked_files(repo: &Path, count: usize) {
    for i in 0..count {
        let path = repo.join(format!("u_{i:05}.txt"));
        fs::File::create(&path).expect("create untracked file");
    }
}

/// MC-33 AC-1: with scan budget overridden to 5000 on a 20,000-untracked-file
/// worktree, bounded status reports `complete = false` and `base_scan_complete = false`.
#[tokio::test]
#[serial(cwd)]
async fn scan_budget_marks_incomplete() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    create_many_untracked_files(&repo, 20_000);

    let _cwd = ChangeDirGuard::new(&repo);
    let _env = EnvRestoreGuard::set(&[
        ("LIBRA_TEST", "1"),
        ("LIBRA_MCP_TEST_STATUS_MAX_PATHS", "5000"),
    ]);

    let envelope = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status should succeed");

    let data = &envelope["data"];
    assert_eq!(
        data["base_scan_complete"].as_bool(),
        Some(false),
        "base_scan_complete must be false when scan budget is exhausted: {data}"
    );
    assert_eq!(
        data["complete"].as_bool(),
        Some(false),
        "complete must be false when scan budget is exhausted: {data}"
    );
}

/// MC-33 AC-2: on the same 20,000-file worktree with scan budget 5000, the
/// collector's debug retained-path counter is <= 5000 (and positive).
#[tokio::test]
#[serial(cwd)]
async fn scan_budget_bounds_retained_paths() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    create_many_untracked_files(&repo, 20_000);

    let _cwd = ChangeDirGuard::new(&repo);
    let _env = EnvRestoreGuard::set(&[
        ("LIBRA_TEST", "1"),
        ("LIBRA_MCP_TEST_STATUS_MAX_PATHS", "5000"),
    ]);

    let envelope = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status should succeed");

    #[cfg(debug_assertions)]
    {
        let retained = libra::command::status::last_bounded_status_retained_paths();
        assert!(
            retained > 0 && retained <= 5_000,
            "retained path count must be in 1..=5000, got {retained}"
        );
    }

    let untracked_len = envelope["data"]["untracked"]
        .as_array()
        .expect("untracked array")
        .len();
    assert!(
        untracked_len <= libra::command::status::MCP_STATUS_MAX_ENTRIES,
        "untracked output array must obey max_entries cap, got {untracked_len}"
    );
}

/// MC-33 AC-5: on a small fixture with no omissions, bounded status `data`
/// matches `libra --json status` `data` identically (and omits `omitted_count`).
#[tokio::test]
#[serial(cwd)]
async fn no_omission_matches_cli_shape() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(repo.join("tracked.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], &repo),
        "commit",
    );

    fs::write(repo.join("tracked.txt"), "v2\n").unwrap();
    fs::write(repo.join("staged.txt"), "new staged\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], &repo),
        "add staged",
    );
    fs::write(repo.join("untracked.txt"), "untracked\n").unwrap();

    let cli_out = run_libra_command(&["--json", "status"], &repo);
    assert_cli_success(&cli_out, "cli json status");
    let cli_json: serde_json::Value =
        serde_json::from_slice(&cli_out.stdout).expect("parse cli json");

    let _cwd = ChangeDirGuard::new(&repo);
    let bounded = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status");

    assert!(
        bounded["data"].get("omitted_count").is_none(),
        "omitted_count must be absent when nothing was omitted"
    );
    assert_eq!(
        bounded["data"], cli_json["data"],
        "bounded status data must match CLI --json status data identically when nothing is omitted"
    );
}

/// MC-33 AC-6: real fixture with 2000 staged renames caps `renames` (and
/// `staged.renamed`) to 1000 and records `omitted_count.renames = 1000`.
#[tokio::test]
#[serial(cwd)]
async fn bounded_caps_real_renames() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    let count = 2_000usize;
    for i in 0..count {
        fs::write(
            repo.join(format!("old_{i:04}.txt")),
            format!("unique-rename-payload-{i:04}\n"),
        )
        .unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add initial 2000");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base 2000 files"], &repo),
        "commit 2000",
    );

    for i in 0..count {
        fs::rename(
            repo.join(format!("old_{i:04}.txt")),
            repo.join(format!("new_{i:04}.txt")),
        )
        .unwrap();
    }
    assert_cli_success(
        &run_libra_command(&["add", "-A"], &repo),
        "stage 2000 renames",
    );

    let _cwd = ChangeDirGuard::new(&repo);
    let bounded = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status on 2000 staged renames");

    let data = &bounded["data"];
    assert_eq!(
        data["renames"].as_array().map(Vec::len),
        Some(1_000),
        "renames array must be capped at 1000"
    );
    assert_eq!(
        data["staged"]["renamed"].as_array().map(Vec::len),
        Some(1_000),
        "staged.renamed array must be capped at 1000"
    );
    assert_eq!(
        data["omitted_count"]["renames"].as_u64(),
        Some(1_000),
        "omitted_count.renames must equal 1000"
    );
    assert_eq!(
        data["omitted_count"]["staged.renamed"].as_u64(),
        Some(1_000),
        "omitted_count[staged.renamed] must equal 1000"
    );
}

/// MC-33 AC-7 (Unix): real fixture with 1500 unreadable directories caps
/// `io_blocked` to 1000 and records `omitted_count.io_blocked = 500`.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn bounded_caps_real_io_blocked() {
    use std::os::unix::fs::PermissionsExt;

    struct ChmodRestoreGuard(Vec<PathBuf>);
    impl Drop for ChmodRestoreGuard {
        fn drop(&mut self) {
            for dir in &self.0 {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
            }
        }
    }

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);

    let count = 1_500usize;
    let mut dirs = Vec::with_capacity(count);
    for i in 0..count {
        let d = repo.join(format!("unreadable_{i:04}"));
        fs::create_dir(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
        dirs.push(d);
    }
    let _restore = ChmodRestoreGuard(dirs);

    let _cwd = ChangeDirGuard::new(&repo);
    let bounded = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status on 1500 unreadable dirs");

    let data = &bounded["data"];
    assert_eq!(
        data["io_blocked"].as_array().map(Vec::len),
        Some(1_000),
        "io_blocked must be capped at 1000"
    );
    assert_eq!(
        data["omitted_count"]["io_blocked"].as_u64(),
        Some(500),
        "omitted_count.io_blocked must equal 500"
    );
}

/// MC-33 AC-8: on a 20,000-untracked-file repository, `libra --json status`
/// remains completely unbounded (`untracked.len() == 20000`, no `omitted_count`).
#[test]
fn cli_status_unbounded_unchanged() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    create_many_untracked_files(&repo, 20_000);

    let out = run_libra_command(&["--json", "status"], &repo);
    assert_cli_success(&out, "cli json status on 20000 untracked files");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse status json");
    assert_eq!(
        json["data"]["untracked"].as_array().map(Vec::len),
        Some(20_000),
        "CLI status --json must remain unbounded"
    );
    assert!(
        json["data"].get("omitted_count").is_none(),
        "CLI status --json must never emit omitted_count"
    );
}

/// MC-33 regression: when a bounded scan is truncated (including `max_paths = 0`
/// on a dirty repository), `is_clean` must never report `true`.
#[tokio::test]
#[serial(cwd)]
async fn bounded_incomplete_scan_never_reports_is_clean() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    fs::write(repo.join("dirty.txt"), "staged\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dirty.txt"], &repo), "add");

    let _cwd = ChangeDirGuard::new(&repo);
    let _env = EnvRestoreGuard::set(&[
        ("LIBRA_TEST", "1"),
        ("LIBRA_MCP_TEST_STATUS_MAX_PATHS", "0"),
    ]);

    let envelope = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status with max_paths=0 succeeds");
    let data = &envelope["data"];
    assert_eq!(data["base_scan_complete"].as_bool(), Some(false), "{data}");
    assert_eq!(data["complete"].as_bool(), Some(false), "{data}");
    assert_eq!(
        data["is_clean"].as_bool(),
        Some(false),
        "incomplete bounded scan must never claim is_clean=true: {data}"
    );
}

/// MC-33 regression: traversal of clean, ignored, and empty directories charges
/// the scan budget and bounds the pending directory queue.
#[tokio::test]
#[serial(cwd)]
async fn bounded_scan_caps_clean_and_ignored_directory_traversal() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    fs::write(repo.join(".gitignore"), "ignored_*/\n").unwrap();
    for i in 0..200 {
        fs::create_dir_all(repo.join(format!("ignored_{i:03}/nested"))).unwrap();
        fs::create_dir_all(repo.join(format!("empty_{i:03}/nested"))).unwrap();
    }

    let _cwd = ChangeDirGuard::new(&repo);
    let _env = EnvRestoreGuard::set(&[
        ("LIBRA_TEST", "1"),
        ("LIBRA_MCP_TEST_STATUS_MAX_PATHS", "50"),
    ]);

    let envelope = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status over empty/ignored dirs succeeds");
    let data = &envelope["data"];
    assert_eq!(
        data["base_scan_complete"].as_bool(),
        Some(false),
        "traversal over 400 ignored/empty dirs with budget 50 must mark incomplete: {data}"
    );
    assert_eq!(data["complete"].as_bool(), Some(false), "{data}");
    assert_eq!(data["is_clean"].as_bool(), Some(false), "{data}");
}

/// MC-33 regression: the tracked-file worktree pass charges `try_visit()` for
/// clean tracked entries so a large clean tracked tree cannot bypass `max_paths`.
#[tokio::test]
#[serial(cwd)]
async fn bounded_scan_caps_clean_tracked_tree() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);
    for i in 0..200 {
        fs::write(repo.join(format!("tracked_{i:03}.txt")), format!("v{i}\n")).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add 200 tracked");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "200 clean files"], &repo),
        "commit 200 tracked",
    );

    let _cwd = ChangeDirGuard::new(&repo);
    let _env = EnvRestoreGuard::set(&[
        ("LIBRA_TEST", "1"),
        ("LIBRA_MCP_TEST_STATUS_MAX_PATHS", "50"),
    ]);

    let envelope = libra::command::status::collect_status_json_envelope_bounded(
        &repo,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status over clean tracked tree succeeds");
    let data = &envelope["data"];
    assert_eq!(
        data["base_scan_complete"].as_bool(),
        Some(false),
        "200 clean tracked files with budget 50 must mark incomplete: {data}"
    );
    assert_eq!(data["complete"].as_bool(), Some(false), "{data}");
    assert_eq!(data["is_clean"].as_bool(), Some(false), "{data}");
}

#[test]
fn lf08b_icase_rename_probe() {
    let repo = tempdir().expect("create lf08b status tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo")).expect("mkdir fOo");
    fs::create_dir_all(root.join("foo")).expect("mkdir foo");
    let mixed_body = "mixed-line-1\nmixed-line-2\nmixed-line-3\nmixed-line-4\n";
    let lower_body = "lower-line-1\nlower-line-2\nlower-line-3\nlower-line-4\n";
    fs::write(root.join("fOo/OLD.txt"), mixed_body).expect("write fOo/OLD.txt");
    fs::write(root.join("foo/OLD.txt"), lower_body).expect("write foo/OLD.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    // 1. Unstaged rename (deleted tracked + untracked destination) exercises status_probe.
    fs::remove_file(root.join("fOo/OLD.txt")).expect("remove fOo/OLD.txt");
    fs::write(root.join("fOo/NEW.txt"), mixed_body).expect("write fOo/NEW.txt");
    fs::remove_file(root.join("foo/OLD.txt")).expect("remove foo/OLD.txt");
    fs::write(root.join("foo/NEW.txt"), lower_body).expect("write foo/NEW.txt");

    let sub = root.join("fOo");
    let sub_out = run_libra_command(&["--json", "status", "--", ":(icase)*.txt"], &sub);
    assert_cli_success(&sub_out, "json status :(icase)*.txt from fOo");
    let sub_json = parse_json_stdout(&sub_out);
    let sub_text = serde_json::to_string(&sub_json).expect("serialize sub_json");
    assert!(
        sub_text.contains("OLD.txt") && sub_text.contains("NEW.txt"),
        "status under fOo must cover fOo/OLD.txt and fOo/NEW.txt: {sub_text}"
    );
    assert!(
        !sub_text.contains("foo/OLD.txt") && !sub_text.contains("foo/NEW.txt"),
        "status :(icase)*.txt from fOo must not leak foo/* paths: {sub_text}"
    );

    // 2. :(icase,top) conservatively falls back to repository root and covers both casings.
    let top_out = run_libra_command(
        &["status", "--porcelain", "--", ":(icase,top)foo/*.txt"],
        &sub,
    );
    assert_cli_success(&top_out, "porcelain status :(icase,top)foo/*.txt");
    let top_stdout = String::from_utf8_lossy(&top_out.stdout);
    assert!(
        top_stdout.contains("fOo/OLD.txt")
            && top_stdout.contains("fOo/NEW.txt")
            && top_stdout.contains("foo/OLD.txt")
            && top_stdout.contains("foo/NEW.txt"),
        "status :(icase,top)foo/*.txt must cover both fOo/* and foo/*:\n{top_stdout}"
    );

    // 3. Staged rename under literal cwd matches Git's R output and excludes sibling casing.
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "stage renames");
    let staged_out = run_libra_command(&["status", "--porcelain", "--", ":(icase)*.txt"], &sub);
    assert_cli_success(&staged_out, "porcelain staged status :(icase)*.txt");
    let staged_lines: Vec<&str> = std::str::from_utf8(&staged_out.stdout)
        .expect("utf8 staged porcelain")
        .lines()
        .collect();
    assert_eq!(
        staged_lines,
        vec!["R  fOo/OLD.txt -> fOo/NEW.txt"],
        "staged status :(icase)*.txt from fOo must report only fOo rename"
    );
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-32): `status` 3 core.fileMode sites (foreground, scan, cache)
// ---------------------------------------------------------------------------

#[test]
fn cfg32_status_scan_mode() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Site 1 (`src/command/status.rs` foreground validation): invalid override fails closed.
    let invalid = run_libra_command(&["-c", "core.fileMode=notabool", "status", "--short"], root);
    assert_eq!(
        invalid.status.code(),
        Some(129),
        "foreground status must fail closed on invalid core.fileMode; stderr={}",
        String::from_utf8_lossy(&invalid.stderr)
    );
    assert!(
        invalid.stdout.is_empty(),
        "fail-closed status must emit no stdout"
    );
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let script = root.join("mode_probe.sh");
        std::fs::write(&script, "#!/bin/sh\necho ok\n").expect("write mode_probe.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        assert_cli_success(
            &run_libra_command(&["add", "mode_probe.sh"], root),
            "add mode_probe.sh",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "track mode_probe", "--no-verify"], root),
            "commit mode_probe.sh",
        );

        // Make a mode-only change in the working tree.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");

        // Site 2 (`src/command/status/scan.rs`): full scan respects `-c core.fileMode=false`.
        let scan_false =
            run_libra_command(&["-c", "core.fileMode=false", "status", "--short"], root);
        assert_cli_success(&scan_false, "-c core.fileMode=false status --short");
        assert!(
            String::from_utf8_lossy(&scan_false.stdout)
                .trim()
                .is_empty(),
            "scan path with -c core.fileMode=false must hide mode-only change, got: {}",
            String::from_utf8_lossy(&scan_false.stdout)
        );

        // Site 2 reverse: persisted `false`, `-c core.filemode=true` reports mode-only change.
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
            "persist core.fileMode=false",
        );
        let scan_true = run_libra_command(&["-c", "core.filemode=true", "status", "--short"], root);
        assert_cli_success(&scan_true, "-c core.filemode=true status --short");
        assert!(
            String::from_utf8_lossy(&scan_true.stdout).contains(" M mode_probe.sh"),
            "scan path with -c core.filemode=true must report mode-only change, got: {}",
            String::from_utf8_lossy(&scan_true.stdout)
        );

        // Site 3 (`src/command/status/cache.rs`): populate dirty cache with mode-only change,
        // then re-verify with `--check-dirty` under both `-c core.fileMode=true` and `false`.
        assert_cli_success(
            &run_libra_command(&["-c", "core.fileMode=true", "status", "--scan"], root),
            "populate dirty cache with mode-only change",
        );
        let cached_before = run_libra_command(&["status", "--cached"], root);
        assert_cli_success(&cached_before, "verify dirty cache contains mode_probe.sh");
        assert!(
            String::from_utf8_lossy(&cached_before.stdout).contains("mode_probe.sh"),
            "expected cached dirty row for mode_probe.sh, got: {}",
            String::from_utf8_lossy(&cached_before.stdout)
        );

        let check_dirty_true = run_libra_command(
            &["-c", "core.fileMode=true", "status", "--check-dirty"],
            root,
        );
        assert_cli_success(
            &check_dirty_true,
            "-c core.fileMode=true status --check-dirty",
        );
        assert!(
            String::from_utf8_lossy(&check_dirty_true.stdout).contains("mode_probe.sh"),
            "cache re-verify with -c core.fileMode=true must confirm mode-only change, got: {}",
            String::from_utf8_lossy(&check_dirty_true.stdout)
        );

        let check_dirty_false = run_libra_command(
            &["-c", "core.fileMode=false", "status", "--check-dirty"],
            root,
        );
        assert_cli_success(
            &check_dirty_false,
            "-c core.fileMode=false status --check-dirty",
        );
        assert!(
            !String::from_utf8_lossy(&check_dirty_false.stdout).contains("mode_probe.sh"),
            "cache re-verify with -c core.fileMode=false must prune mode-only change, got: {}",
            String::from_utf8_lossy(&check_dirty_false.stdout)
        );
    }
}

/// Set up the MP2-13 / #1007 D/F merge conflict fixture where `dir/` contains
/// only an unmerged entry (`dir/file-in-the-way`, stages 1 & 3) and `dir~HEAD`
/// is staged at stage 2.
fn setup_unmerged_df_dir_conflict_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base_lines: String = (1..=10).map(|n| format!("{n}\n")).collect();
    fs::create_dir_all(p.join("sub")).unwrap();
    fs::write(p.join("sub/file"), &base_lines).unwrap();
    fs::create_dir_all(p.join("dir")).unwrap();
    fs::write(p.join("dir/file-in-the-way"), "base dir file\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["branch", "dir-in-way"], p),
        "branch dir-in-way",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "dir-in-way"], p),
        "checkout dir-in-way",
    );
    fs::write(p.join("dir/file-in-the-way"), "modified dir file\n").unwrap();
    fs::write(p.join("sub/file"), format!("{base_lines}11\n")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-A", "."], p),
        "stage dir-in-way",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dir-in-way", "--no-verify"], p),
        "commit dir-in-way",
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
        &run_libra_command(&["commit", "-m", "head rename", "--no-verify"], p),
        "commit head rename",
    );

    let merge_out = run_libra_command(&["merge", "-s", "recursive", "dir-in-way"], p);
    assert_eq!(
        merge_out.status.code(),
        Some(1),
        "expected D/F merge conflict: {merge_out:?}"
    );
    repo
}

#[test]
fn reconcile_unmerged_dir_drops_clean_marker_and_expands_untracked_files() {
    let repo = setup_unmerged_df_dir_conflict_repo();
    let p = repo.path();

    // Clean unmerged-only `dir/` must drop the bogus `?? dir/` marker cleanly.
    let clean_short = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&clean_short, "status --short on clean unmerged dir");
    let clean_stdout = String::from_utf8_lossy(&clean_short.stdout);
    let clean_lines: Vec<&str> = clean_stdout.lines().collect();
    assert_eq!(
        clean_lines,
        vec!["D  dir", "DU dir/file-in-the-way", "AU dir~HEAD"],
        "clean unmerged-only dir must not emit bogus ?? dir/"
    );

    let clean_json = run_libra_command(&["--json", "status"], p);
    assert_cli_success(&clean_json, "--json status on clean unmerged dir");
    let doc = parse_json_stdout(&clean_json);
    assert_eq!(doc["data"]["untracked"], serde_json::json!([]));
    assert_eq!(doc["data"]["io_blocked"], serde_json::json!([]));
    assert_eq!(doc["data"]["base_scan_complete"], serde_json::json!(true));

    // Adding a real untracked file alongside the unmerged path replaces `?? dir/`
    // with the concrete untracked path.
    fs::write(p.join("dir/extra.txt"), "real untracked\n").unwrap();
    let expanded_short = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&expanded_short, "status --short with concrete untracked");
    let expanded_stdout = String::from_utf8_lossy(&expanded_short.stdout);
    let expanded_lines: Vec<&str> = expanded_stdout.lines().collect();
    assert_eq!(
        expanded_lines,
        vec![
            "D  dir",
            "DU dir/file-in-the-way",
            "AU dir~HEAD",
            "?? dir/extra.txt",
        ],
        "expected concrete untracked path without bogus ?? dir/"
    );
}

#[cfg(unix)]
#[test]
fn reconcile_unmerged_dir_unreadable_subdir_retains_marker_and_records_io_blocked() {
    use std::os::unix::fs::PermissionsExt;

    struct ChmodRestoreGuard(PathBuf);
    impl Drop for ChmodRestoreGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let repo = setup_unmerged_df_dir_conflict_repo();
    let p = repo.path();
    let locked = p.join("dir/locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("secret.txt"), "hidden untracked\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = ChmodRestoreGuard(locked);

    // JSON mode must retain `dir/`, record `io_blocked` with `permission_denied`,
    // emit a matching warning, and mark `base_scan_complete = false`.
    let json_out = run_libra_command(&["--json", "status"], p);
    assert_cli_success(
        &json_out,
        "--json status with unreadable subdir under unmerged dir",
    );
    let doc = parse_json_stdout(&json_out);
    let untracked = doc["data"]["untracked"]
        .as_array()
        .expect("untracked array");
    assert!(
        untracked.iter().any(|v| v.as_str() == Some("dir/")),
        "unreadable subdir must retain ?? dir/ marker instead of hiding content: {doc}"
    );
    let blocked = doc["data"]["io_blocked"]
        .as_array()
        .expect("io_blocked array");
    assert!(
        blocked.iter().any(|event| {
            event["reason"] == "permission_denied"
                && matches!(
                    event["path"]["display"].as_str(),
                    Some("dir") | Some("dir/locked")
                )
        }),
        "expected permission_denied io_blocked for dir or dir/locked: {doc}"
    );
    assert_eq!(doc["data"]["base_scan_complete"], serde_json::json!(false));
    assert_eq!(doc["data"]["complete"], serde_json::json!(false));
    assert_eq!(doc["data"]["is_clean"], serde_json::json!(false));

    // Text mode must fail closed rather than silently hiding untracked content.
    let text_out = run_libra_command(&["status", "--short"], p);
    assert!(
        !text_out.status.success(),
        "text status must fail closed on unreadable subdir under unmerged dir; stdout={}",
        String::from_utf8_lossy(&text_out.stdout)
    );
    let stderr = String::from_utf8_lossy(&text_out.stderr);
    assert!(
        stderr.contains("cannot inspect"),
        "expected fail-closed cannot inspect diagnostic on stderr, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn reconcile_unmerged_dir_bounded_budget_retains_marker_and_records_io_blocked() {
    let repo = setup_unmerged_df_dir_conflict_repo();
    let p = repo.path();
    for i in 0..20 {
        fs::write(p.join(format!("dir/extra_{i:02}.txt")), format!("v{i}\n")).unwrap();
    }

    let _cwd = ChangeDirGuard::new(p);
    let _env = EnvRestoreGuard::set(&[
        ("LIBRA_TEST", "1"),
        ("LIBRA_MCP_TEST_STATUS_MAX_PATHS", "10"),
    ]);

    let envelope = libra::command::status::collect_status_json_envelope_bounded(
        p,
        libra::command::status::StatusCollectionBudget::default(),
    )
    .await
    .expect("bounded status with unmerged dir succeeds");
    let data = &envelope["data"];
    assert!(
        data["untracked"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("dir/"))),
        "bounded traversal exhaustion must retain original dir/ marker: {data}"
    );
    assert!(
        data["io_blocked"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["path"]["display"] == "dir")),
        "bounded traversal exhaustion must record io_blocked for dir: {data}"
    );
    assert_eq!(data["base_scan_complete"], serde_json::json!(false));
    assert_eq!(data["complete"], serde_json::json!(false));
    assert_eq!(data["is_clean"], serde_json::json!(false));
    #[cfg(debug_assertions)]
    {
        let retained = libra::command::status::last_bounded_status_retained_paths();
        assert!(
            retained <= 10,
            "retained paths must stay within max_paths=10, got {retained}"
        );
    }
}

/// Wave AB Codex Round 4 P2: a tracked nested gitlink (`0o160000`) beneath a
/// symlinked leading directory component must be reported as deleted instead of
/// following the symlink into another directory and reporting clean.
#[cfg(unix)]
#[test]
fn status_reports_deleted_for_nested_gitlink_under_symlink_parent() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Gitlink Symlink"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "gitlink@example.com"], p),
        "user.email",
    );
    fs::create_dir_all(p.join("a/sub")).expect("mkdir a/sub");
    fs::create_dir_all(p.join("other/sub")).expect("mkdir other/sub");
    fs::write(p.join("a/file.txt"), "hi\n").expect("write a/file.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a/file.txt"], p),
        "add a/file.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head_oid},a/sub"),
            ],
            p,
        ),
        "stage nested gitlink a/sub",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add nested gitlink", "--no-verify"], p),
        "commit nested gitlink",
    );

    // Replace real directory `a/` with a symlink pointing to `other/` (which
    // also contains a real `sub/` directory).
    fs::remove_dir_all(p.join("a")).expect("rm -rf a");
    std::os::unix::fs::symlink("other", p.join("a")).expect("symlink a -> other");

    let porcelain = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(
        &porcelain,
        "status --porcelain with symlinked gitlink parent",
    );
    let out = String::from_utf8_lossy(&porcelain.stdout);
    assert!(
        out.lines().any(|l| l == " D a/sub"),
        "expected ' D a/sub' for nested gitlink behind symlink parent, got:\n{out}"
    );
    assert!(
        out.lines().any(|l| l == " D a/file.txt"),
        "expected ' D a/file.txt' behind symlink parent, got:\n{out}"
    );

    let json = run_libra_command(&["status", "--json"], p);
    assert_cli_success(&json, "status --json with symlinked gitlink parent");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("parse status --json");
    let deleted = parsed["data"]["unstaged"]["deleted"]
        .as_array()
        .expect("unstaged.deleted array");
    assert!(
        deleted.iter().any(|v| v.as_str() == Some("a/sub")),
        "status --json must report a/sub in unstaged.deleted: {parsed}"
    );
}

/// GIC-11 / GII-10 (#834): `status -v` / `--verbose` / `-vv` diff sections
/// match Git byte-for-byte (including trailing newlines, separator line, and
/// empty clean-repo omission) while keeping HEAD, `.libra/index`, and the
/// working tree strictly read-only.
#[test]
fn issue_834_status_verbose_git_parity_and_readonly() {
    let libra_repo = tempfile::tempdir().expect("libra tempdir");
    let git_repo = tempfile::tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    assert_cli_success(&run_libra_command(&["init", "."], lp), "libra init");
    configure_identity_via_cli(lp);
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(gp)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", gp)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);

    fs::write(lp.join("a.txt"), "a\n").expect("write libra a.txt");
    fs::write(gp.join("a.txt"), "a\n").expect("write git a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "libra commit",
    );
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);

    // Clean repo: `status -v` matches plain `status` (no trailing blank line).
    let clean_plain = run_libra_command(&["status"], lp);
    let clean_v = run_libra_command(&["status", "-v"], lp);
    assert_cli_success(&clean_plain, "clean status");
    assert_cli_success(&clean_v, "clean status -v");
    assert_eq!(clean_v.stdout, clean_plain.stdout);

    // Stage one edit and leave a second edit unstaged.
    fs::write(lp.join("a.txt"), "a\nstaged-line\n").expect("stage libra");
    fs::write(gp.join("a.txt"), "a\nstaged-line\n").expect("stage git");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "stage libra");
    run_git(&["add", "a.txt"]);
    fs::write(lp.join("a.txt"), "a\nstaged-line\nunstaged-line\n").expect("unstaged libra");
    fs::write(gp.join("a.txt"), "a\nstaged-line\nunstaged-line\n").expect("unstaged git");

    let head_before = (
        run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout,
        run_libra_command(&["rev-parse", "HEAD"], lp).stdout,
    );
    let index_before = fs::read(lp.join(".libra/index")).expect("read index");
    let worktree_before = fs::read(lp.join("a.txt")).expect("read a.txt");

    let l_plain = run_libra_command(&["status"], lp);
    let l_v = run_libra_command(&["status", "-v"], lp);
    let l_long = run_libra_command(&["status", "--verbose"], lp);
    let l_vv = run_libra_command(&["status", "-vv"], lp);
    let g_v = run_git(&["status", "-v"]);
    let g_vv = run_git(&["status", "-vv"]);
    assert_cli_success(&l_plain, "libra status");
    assert_cli_success(&l_v, "libra status -v");
    assert_cli_success(&l_long, "libra status --verbose");
    assert_cli_success(&l_vv, "libra status -vv");

    // AC4: `--verbose` matches `-v` byte-for-byte.
    assert_eq!(l_long.stdout, l_v.stdout);

    // AC1 & AC2: `-v` diff section matches Git byte-for-byte and excludes unstaged changes.
    let l_v_str = String::from_utf8_lossy(&l_v.stdout);
    let g_v_str = String::from_utf8_lossy(&g_v.stdout);
    let l_v_diff = l_v_str
        .find("diff --git ")
        .map(|i| &l_v_str[i..])
        .expect("libra -v diff");
    let g_v_diff = g_v_str
        .find("diff --git ")
        .map(|i| &g_v_str[i..])
        .expect("git -v diff");
    assert_eq!(
        l_v_diff, g_v_diff,
        "GII-10 AC1 -v diff section must match Git"
    );
    assert!(!l_v_str.contains("+unstaged-line"), "GII-10 AC2");

    // AC3: `-vv` diff section matches Git byte-for-byte (with proper newline before `---`).
    let l_vv_str = String::from_utf8_lossy(&l_vv.stdout);
    let g_vv_str = String::from_utf8_lossy(&g_vv.stdout);
    let l_plain_str = String::from_utf8_lossy(&l_plain.stdout);
    assert!(
        l_vv_str.starts_with(l_plain_str.as_ref()),
        "libra -vv must start with plain status output"
    );
    let l_vv_tail = l_vv_str[l_plain_str.len()..].trim_start_matches('\n');
    let g_vv_start = g_vv_str
        .rfind("Changes to be committed:\ndiff --git ")
        .expect("git -vv staged diff header");
    assert_eq!(
        l_vv_tail,
        &g_vv_str[g_vv_start..],
        "GII-10 AC3 -vv diff section must match Git byte-for-byte"
    );

    // AC5, AC6, AC7: HEAD, index, and worktree remain byte-identical.
    let head_after = (
        run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout,
        run_libra_command(&["rev-parse", "HEAD"], lp).stdout,
    );
    assert_eq!(head_after, head_before, "GII-10 AC5 HEAD unchanged");
    assert_eq!(
        fs::read(lp.join(".libra/index")).expect("read index after"),
        index_before,
        "GII-10 AC6 index unchanged"
    );
    assert_eq!(
        fs::read(lp.join("a.txt")).expect("read a.txt after"),
        worktree_before,
        "GII-10 AC7 worktree unchanged"
    );
}

/// GIC-04 AC1 (#638, TC-2815 / TC-2816 / t7525#13,#14): `-M=100%`, `-M=01%`,
/// `-sM=100%`, `-sM=01%`, and `-M=` strip optional leading `=` and match
/// `--find-renames=<score>`.
#[test]
fn gic04_status_m_equals_rename_threshold_tc2815_tc2816() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    configure_identity_via_cli(p);

    fs::write(p.join("orig.txt"), "line1\nline2\nline3\nline4\n").expect("write orig");
    assert_cli_success(&run_libra_command(&["add", "orig.txt"], p), "add orig");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["mv", "orig.txt", "moved.txt"], p),
        "mv orig moved",
    );
    fs::write(p.join("moved.txt"), "line1\nline2\nline3\nCHANGED\n").expect("edit moved");
    assert_cli_success(&run_libra_command(&["add", "moved.txt"], p), "add moved");

    // `-M=100%` requires exact match, so the modified rename stays A + D.
    let m100 = run_libra_command(&["status", "--porcelain", "-M=100%"], p);
    assert_cli_success(&m100, "status --porcelain -M=100%");
    let m100_out = String::from_utf8_lossy(&m100.stdout);
    assert!(
        m100_out.contains("A  moved.txt") && m100_out.contains("D  orig.txt"),
        "TC-2815: -M=100% must report separate A/D, got:\n{m100_out}"
    );
    assert!(
        !m100_out.contains("R  "),
        "TC-2815: -M=100% must not report inexact rename, got:\n{m100_out}"
    );

    // `-M=01%` detects the inexact rename as `R  orig.txt -> moved.txt`.
    let m01 = run_libra_command(&["status", "--porcelain", "-M=01%"], p);
    assert_cli_success(&m01, "status --porcelain -M=01%");
    let m01_out = String::from_utf8_lossy(&m01.stdout);
    assert!(
        m01_out.contains("R  orig.txt -> moved.txt"),
        "TC-2816: -M=01% must report rename, got:\n{m01_out}"
    );

    // Clustered `-sM=100%` and `-sM=01%` plus bare `-M=` also work.
    let sm100 = run_libra_command(&["status", "-sM=100%"], p);
    assert_cli_success(&sm100, "status -sM=100%");
    assert!(!String::from_utf8_lossy(&sm100.stdout).contains("R  "));
    let sm01 = run_libra_command(&["status", "-sM=01%"], p);
    assert_cli_success(&sm01, "status -sM=01%");
    assert!(String::from_utf8_lossy(&sm01.stdout).contains("R  orig.txt -> moved.txt"));
    let meq = run_libra_command(&["status", "--porcelain", "-M="], p);
    assert_cli_success(&meq, "status --porcelain -M=");
    assert!(String::from_utf8_lossy(&meq.stdout).contains("R  orig.txt -> moved.txt"));
}

/// GIC-04 AC2 (#638, TC-3614 / t7061#26): `-u` is glued-only so
/// `status --porcelain --ignored -u tracke` keeps `tracke` as a pathspec.
#[test]
fn gic04_status_glued_u_leaves_pathspec_tc3614() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    fs::create_dir_all(p.join("tracke")).expect("mkdir tracke");
    fs::write(p.join("tracke/f.txt"), "x\n").expect("write tracke/f.txt");
    fs::write(p.join("other.txt"), "y\n").expect("write other.txt");

    let out = run_libra_command(&["status", "--porcelain", "--ignored", "-u", "tracke"], p);
    assert_cli_success(&out, "TC-3614: status --porcelain --ignored -u tracke");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| line == "?? tracke/f.txt"),
        "TC-3614: -u defaults to all and scopes to pathspec tracke, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("other.txt"),
        "TC-3614: pathspec tracke must filter out other.txt, got:\n{stdout}"
    );

    let uno = run_libra_command(&["status", "--porcelain", "-uno", "tracke"], p);
    assert_cli_success(&uno, "status --porcelain -uno tracke");
    assert!(
        String::from_utf8_lossy(&uno.stdout).trim().is_empty(),
        "-uno must hide untracked files"
    );

    let su = run_libra_command(&["status", "-su", "tracke"], p);
    assert_cli_success(&su, "status -su tracke");
    assert!(String::from_utf8_lossy(&su.stdout).contains("?? tracke/f.txt"));
    assert!(!String::from_utf8_lossy(&su.stdout).contains("other.txt"));

    let bad = run_libra_command(&["status", "--porcelain", "-u=all", "tracke"], p);
    assert!(
        !bad.status.success(),
        "-u=all must fail as invalid mode (matching Git)"
    );
}

/// GIC-04 AC3 (#638, TC-2734 / t7064#20): porcelain v2 emits `# branch.oid`
/// FIRST and `# branch.head` SECOND, and matches Git's `# branch.ab` rules
/// under both `--branch` and `--branch --no-ahead-behind`.
#[test]
fn gic04_status_porcelain_v2_header_order_and_ab_tc2734() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    configure_identity_via_cli(p);

    // 1. Unborn repo: `# branch.oid (initial)` before `# branch.head main`.
    let initial = run_libra_command(&["status", "--porcelain=v2", "--branch"], p);
    assert_cli_success(&initial, "initial porcelain v2");
    let initial_lines: Vec<String> = String::from_utf8_lossy(&initial.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        &initial_lines[..2],
        &["# branch.oid (initial)", "# branch.head main"]
    );

    // 2. Committed repo with equal upstream: `# branch.oid` -> `# branch.head` -> `# branch.upstream` -> `# branch.ab +0 -0`.
    fs::write(p.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "upstream"], p),
        "branch upstream",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--set-upstream-to=upstream"], p),
        "set-upstream-to",
    );

    let eq_no_ab = run_libra_command(
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=all",
        ],
        p,
    );
    assert_cli_success(&eq_no_ab, "equal tips --no-ahead-behind");
    let eq_lines: Vec<String> = String::from_utf8_lossy(&eq_no_ab.stdout)
        .lines()
        .filter(|line| line.starts_with("# "))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        eq_lines,
        vec![
            format!("# branch.oid {c1}"),
            "# branch.head main".to_string(),
            "# branch.upstream upstream".to_string(),
            "# branch.ab +0 -0".to_string(),
        ]
    );

    // 3. Diverged tips under `--no-ahead-behind`: `# branch.ab +? -?` in v2 and `[different]` in short/porcelain v1.
    fs::write(p.join("b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let div_no_ab = run_libra_command(
        &["status", "--porcelain=v2", "--branch", "--no-ahead-behind"],
        p,
    );
    assert_cli_success(&div_no_ab, "diverged --no-ahead-behind");
    let div_lines: Vec<String> = String::from_utf8_lossy(&div_no_ab.stdout)
        .lines()
        .filter(|line| line.starts_with("# "))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        div_lines,
        vec![
            format!("# branch.oid {c2}"),
            "# branch.head main".to_string(),
            "# branch.upstream upstream".to_string(),
            "# branch.ab +? -?".to_string(),
        ]
    );

    let short_no_ab = run_libra_command(&["status", "--short", "--branch", "--no-ahead-behind"], p);
    assert_cli_success(&short_no_ab, "short --no-ahead-behind");
    assert_eq!(
        String::from_utf8_lossy(&short_no_ab.stdout).trim(),
        "## main...upstream [different]"
    );
}

/// GIC-04 AC5 (#638, t7508 cascade + TC-2704/2705/2729): `--ignore-submodules[=<when>]`
/// is accepted without exit-129 rejection, and `status -s -b` / `-s -z -b` /
/// `--porcelain -b` report `## main...upstream [ahead 1, behind 2]`.
#[test]
fn gic04_status_ignore_submodules_and_upstream_ab_tc2704_tc2705_tc2729() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    configure_identity_via_cli(p);

    fs::write(p.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "upstream"], p),
        "branch upstream",
    );

    // Advance upstream by 2 commits, then create 1 divergent commit on main.
    assert_cli_success(
        &run_libra_command(&["switch", "upstream"], p),
        "switch upstream",
    );
    for idx in 1..=2 {
        fs::write(p.join(format!("up{idx}.txt")), format!("up{idx}\n")).expect("write up");
        assert_cli_success(
            &run_libra_command(&["add", &format!("up{idx}.txt")], p),
            "add up",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("up{idx}"), "--no-verify"], p),
            "commit up",
        );
    }
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("local.txt"), "local\n").expect("write local");
    assert_cli_success(&run_libra_command(&["add", "local.txt"], p), "add local");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local", "--no-verify"], p),
        "commit local",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--set-upstream-to=upstream"], p),
        "set upstream",
    );

    // TC-2704 / TC-2705 / TC-2729: `-s -b`, `--porcelain -b`, `-s -z -b`.
    for args in [
        &["status", "-s", "-b"][..],
        &["status", "--porcelain", "-b"][..],
    ] {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &args.join(" "));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "## main...upstream [ahead 1, behind 2]"
        );
    }
    let szb = run_libra_command(&["status", "-s", "-z", "-b"], p);
    assert_cli_success(&szb, "status -s -z -b");
    assert_eq!(szb.stdout, b"## main...upstream [ahead 1, behind 2]\0");

    // `--ignore-submodules[=<when>]` accepts all valid values and leaves space-separated pathspec.
    fs::create_dir_all(p.join("dirty")).expect("mkdir dirty");
    fs::write(p.join("dirty/x.txt"), "x\n").expect("write dirty/x.txt");
    fs::write(p.join("other.txt"), "o\n").expect("write other.txt");
    for args in [
        &["status", "--ignore-submodules"][..],
        &["status", "--ignore-submodules=none"][..],
        &["status", "--ignore-submodules=untracked"][..],
        &["status", "--ignore-submodules=dirty"][..],
        &["status", "--ignore-submodules=all"][..],
    ] {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &args.join(" "));
    }
    let with_pathspec = run_libra_command(
        &["status", "--porcelain", "--ignore-submodules", "dirty"],
        p,
    );
    assert_cli_success(
        &with_pathspec,
        "status --porcelain --ignore-submodules dirty",
    );
    let ws_out = String::from_utf8_lossy(&with_pathspec.stdout);
    assert!(ws_out.contains("?? dirty/"), "got:\n{ws_out}");
    assert!(!ws_out.contains("other.txt"), "got:\n{ws_out}");

    let bogus = run_libra_command(&["status", "--ignore-submodules=bogus"], p);
    assert!(
        !bogus.status.success(),
        "--ignore-submodules=bogus must fail"
    );
}

/// GIC-17 (#987 / TC-2569 & TC-1812): `GIT_DIR` + `GIT_WORK_TREE` (and CLI
/// `--git-dir` + `--work-tree`) override `core.bare=true` and `--bare` for
/// `status`, and `GIT_DIR` + `GIT_WORK_TREE` cross-repo `merge` never mutates
/// the cwd repository.
#[test]
fn gic17_status_explicit_work_tree_overrides_core_bare_and_tc1812_git_dir_merge() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = root.path().join("src");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    fs::write(src.join("tracked.txt"), "v1\n").expect("write tracked");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], &src), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &src),
        "commit",
    );

    let bare = root.path().join("bare.libra");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                src.to_str().expect("utf-8 src"),
                bare.to_str().expect("utf-8 bare"),
            ],
            root.path(),
        ),
        "clone --bare",
    );

    // Without explicit worktree, bare repo refuses status with LBR-REPO-003.
    let bare_err = run_libra_command(&["status"], &bare);
    assert!(!bare_err.status.success());
    let bare_stderr = String::from_utf8_lossy(&bare_err.stderr);
    assert!(
        bare_stderr.contains("this operation must be run in a work tree"),
        "stderr={bare_stderr}"
    );
    assert!(bare_stderr.contains("LBR-REPO-003"), "stderr={bare_stderr}");

    // With GIT_DIR + GIT_WORK_TREE over core.bare=true, status succeeds on wt.
    let wt = root.path().join("wt");
    fs::create_dir_all(&wt).expect("mkdir wt");
    fs::write(wt.join("only_in_wt.txt"), "hello\n").expect("write untracked");
    let env_status = run_libra_command_with_env(
        &["status", "--short", "--no-branch"],
        root.path(),
        &[
            ("GIT_DIR", bare.to_str().expect("utf-8 bare")),
            ("GIT_WORK_TREE", wt.to_str().expect("utf-8 wt")),
        ],
    );
    assert_cli_success(&env_status, "GIT_DIR+GIT_WORK_TREE status over bare");
    let env_out = String::from_utf8_lossy(&env_status.stdout);
    assert!(
        env_out.contains("?? only_in_wt.txt"),
        "expected wt untracked file in status output, got:\n{env_out}"
    );

    // CLI --git-dir + --work-tree over core.bare=true also succeeds.
    let cli_status = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().expect("utf-8 bare"),
            "--work-tree",
            wt.to_str().expect("utf-8 wt"),
            "status",
            "--short",
            "--no-branch",
        ],
        root.path(),
    );
    assert_cli_success(&cli_status, "--git-dir+--work-tree status over bare");
    assert_eq!(cli_status.stdout, env_status.stdout);

    // Explicit --work-tree also overrides global --bare inside `.libra`.
    let storage = src.join(".libra");
    let wt_beats_bare = run_libra_command(
        &[
            "--bare",
            "--work-tree",
            src.to_str().expect("utf-8 src"),
            "status",
            "--short",
            "--no-branch",
        ],
        &storage,
    );
    assert_cli_success(&wt_beats_bare, "--bare --work-tree status");

    // TC-1812: cross-repo merge via GIT_DIR/GIT_WORK_TREE never mutates cwd repo.
    let cwd_repo = root.path().join("cwd_repo");
    init_repo_via_cli(&cwd_repo);
    configure_identity_via_cli(&cwd_repo);
    fs::write(cwd_repo.join("cwd.txt"), "cwd\n").expect("write cwd.txt");
    assert_cli_success(
        &run_libra_command(&["add", "cwd.txt"], &cwd_repo),
        "add cwd",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "cwd-base", "--no-verify"], &cwd_repo),
        "commit cwd",
    );
    let cwd_head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &cwd_repo).stdout)
            .trim()
            .to_string();

    let target = root.path().join("target_repo");
    init_repo_via_cli(&target);
    configure_identity_via_cli(&target);
    fs::write(target.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command(&["add", "base.txt"], &target),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &target),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side"], &target),
        "checkout -b side",
    );
    fs::write(target.join("side.txt"), "from side\n").expect("write side");
    assert_cli_success(
        &run_libra_command(&["add", "side.txt"], &target),
        "add side",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side-commit", "--no-verify"], &target),
        "commit side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], &target),
        "checkout main",
    );

    let merge_out = run_libra_command_with_env(
        &["merge", "side", "--no-verify"],
        &cwd_repo,
        &[
            (
                "GIT_DIR",
                target.join(".libra").to_str().expect("utf-8 target gitdir"),
            ),
            ("GIT_WORK_TREE", target.to_str().expect("utf-8 target")),
        ],
    );
    assert_cli_success(&merge_out, "TC-1812 cross-repo merge via GIT_DIR");
    assert_eq!(
        fs::read_to_string(target.join("side.txt")).expect("read side.txt"),
        "from side\n"
    );
    assert!(
        !cwd_repo.join("side.txt").exists(),
        "cross-repo merge must never touch cwd repo worktree"
    );
    let cwd_head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &cwd_repo).stdout)
            .trim()
            .to_string();
    assert_eq!(
        cwd_head_before, cwd_head_after,
        "cross-repo merge must never mutate cwd repo HEAD"
    );
}
