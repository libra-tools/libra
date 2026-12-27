//! Issue #487: an interrupted `init --from-git-repository` must either roll
//! back or stay recoverable, and must never be presented as an ordinary empty
//! repository.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network). The
//! interruption is injected through the conversion failpoints (plan
//! `issues/487.md`, ADR-IG-05), which are inert unless `LIBRA_TEST=1` — the
//! harness always sets it for child processes.

use std::{fs, path::Path, process::Command};

use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

/// Create a Git source repository with one commit; returns the source dir.
fn git_source(root: &Path) -> std::path::PathBuf {
    let source = root.join("src");
    fs::create_dir_all(&source).expect("create source");
    let run = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source)
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(args)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init", "-q", "."]);
    fs::write(source.join("a.txt"), "a\n").expect("write a.txt");
    run(&["add", "a.txt"]);
    run(&["commit", "-q", "-m", "c1"]);
    source
}

/// A target directory with a user file and (optionally) a Git repository, i.e.
/// the realistic "convert in place" shape.
fn target_dir(root: &Path, with_git: bool) -> std::path::PathBuf {
    let target = root.join("target");
    fs::create_dir_all(&target).expect("create target");
    fs::write(target.join("keep.txt"), "keep\n").expect("write keep.txt");
    if with_git {
        let output = Command::new("git")
            .current_dir(&target)
            .args(["init", "-q", "."])
            .output()
            .expect("git init");
        assert!(output.status.success(), "git init target");
    }
    target
}

fn convert(target: &Path, source: &Path, extra_env: &[(&str, &str)]) -> std::process::Output {
    let source = source.to_string_lossy().to_string();
    run_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            &source,
            ".",
        ],
        target,
        extra_env,
    )
}

/// M-FAIL: an ordinary conversion error rolls the run's target state back, so
/// the target is immediately retryable and the user file survives.
#[test]
fn init_conversion_failure_rolls_back_and_is_retryable() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);

    let failed = convert(
        &target,
        &source,
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-database")],
    );
    assert!(
        !failed.status.success(),
        "the injected failure must fail the conversion: {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("injected Git conversion failure"),
        "the injected failure must be reported: {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        !target.join(".libra").exists(),
        "a rolled-back conversion must not leave a storage root behind"
    );
    assert!(
        target.join("keep.txt").exists(),
        "the user file must survive the rollback"
    );
    assert!(
        target.join(".git").exists(),
        "the source history must survive the rollback"
    );

    // The target is retryable immediately.
    let retried = convert(&target, &source, &[]);
    assert_cli_success(&retried, "retry after rollback");
    let log = run_libra_command(&["log", "--oneline"], &target);
    assert!(
        log.status.success(),
        "the retry must import history: {}",
        String::from_utf8_lossy(&log.stderr)
    );
}

/// A missing/.. spelling can name an existing target. Rollback must never
/// classify that target as newly created and remove its user-owned files.
#[test]
fn init_conversion_failure_preserves_existing_target_through_dotdot_alias() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);
    let alias = root.path().join("missing").join("..").join("target");
    let source_arg = source.to_string_lossy().to_string();
    let alias_arg = alias.to_string_lossy().to_string();

    let failed = run_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &alias_arg,
        ],
        root.path(),
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-database")],
    );
    assert!(
        !failed.status.success(),
        "the injected failure must fail the conversion"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("injected Git conversion failure"),
        "the failure must reach the rollback path: {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert!(
        target.join(".git").exists(),
        "Git history must survive rollback"
    );
    assert!(
        !target.join(".libra").exists(),
        "the newly created storage root must be rolled back"
    );

    let retried = convert(&target, &source, &[]);
    assert_cli_success(&retried, "retry after alias rollback");
}

/// Bare conversion writes metadata directly into the target. Its rollback
/// must leave an existing target and unrelated user files in place.
#[test]
fn init_bare_conversion_failure_preserves_existing_target_contents() {
    for stage in ["after-database", "after-setup"] {
        let root = tempfile::tempdir().expect("tempdir");
        let source = git_source(root.path());
        let target = target_dir(root.path(), false);
        let source_arg = source.to_string_lossy().to_string();
        let target_arg = target.to_string_lossy().to_string();
        let args = [
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &target_arg,
        ];

        let failed = run_libra_command_with_env(
            &args,
            root.path(),
            &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", stage)],
        );
        assert!(
            !failed.status.success(),
            "the injected {stage} failure must fail bare conversion"
        );
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("injected Git conversion failure"),
            "the {stage} failure must reach the rollback path: {}",
            String::from_utf8_lossy(&failed.stderr)
        );
        assert_eq!(
            fs::read_to_string(target.join("keep.txt")).unwrap(),
            "keep\n"
        );
        for name in [
            "libra.db",
            "objects",
            "info",
            "hooks",
            "CONVERSION_IN_PROGRESS",
        ] {
            assert!(
                !target.join(name).exists(),
                "{stage} rollback must remove only the new bare metadata entry {name}"
            );
        }

        let retried = run_libra_command(&args, root.path());
        assert_cli_success(&retried, "retry after bare rollback");
        assert_eq!(
            fs::read_to_string(target.join("keep.txt")).unwrap(),
            "keep\n"
        );
    }
}

#[cfg(windows)]
#[test]
fn init_bare_conversion_close_failure_keeps_recovery_marker() {
    use libra::storage::{STORAGE_FORMAT_MANIFEST_FILE, StorageBackendKind};

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), false);
    let source_arg = source.to_string_lossy().to_string();
    let target_arg = target.to_string_lossy().to_string();
    let args = [
        "init",
        "--bare",
        "--vault",
        "false",
        "--from-git-repository",
        &source_arg,
        &target_arg,
    ];
    let redb = StorageBackendKind::compiled_default() == StorageBackendKind::Redb;
    let failed = if redb {
        // Redb has no SQLite pool to close. Hold the published manifest open
        // without FILE_SHARE_DELETE through the failed conversion's rollback.
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let resume = root.path().join("resume");
        let manifest = target.join(STORAGE_FORMAT_MANIFEST_FILE);
        let mut child = super::spawn_libra_command_with_env(
            &args,
            root.path(),
            &[
                ("LIBRA_TEST_INIT_CONVERT_PAUSE_AT", "after-database"),
                (
                    "LIBRA_TEST_INIT_CONVERT_RESUME_FILE",
                    resume.to_str().unwrap(),
                ),
                ("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-setup"),
            ],
        );
        let ready = wait_for_condition(PAUSE_WAIT_TIMEOUT, || {
            manifest.is_file() || child.try_wait().unwrap().is_some()
        });
        let locked = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&manifest)
            .and_then(|file| fs::write(&resume, []).map(|()| file));
        if !ready || locked.is_err() {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "could not hold the Redb manifest and resume conversion: {locked:?}, {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let output = child.wait_with_output().unwrap();
        drop(locked);
        output
    } else {
        run_libra_command_with_env(
            &args,
            root.path(),
            &[
                ("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-database"),
                ("LIBRA_TEST_INIT_CONVERT_CLOSE_FAIL", "1"),
            ],
        )
    };
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert_eq!(failed.status.code(), Some(128), "{stderr}");
    assert!(stderr.contains("LBR-REPO-003"), "{stderr}");
    assert!(
        stderr.contains("injected Git conversion failure"),
        "{stderr}"
    );
    assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep\n");
    let marker = libra::command::init_conversion::read_marker(&target)
        .expect("conversion marker retained")
        .expect("valid recovery marker");
    if redb {
        assert!(
            stderr.contains("rolling back the partially converted repository failed")
                && stderr.contains(STORAGE_FORMAT_MANIFEST_FILE),
            "{stderr}"
        );
        assert!(target.join(STORAGE_FORMAT_MANIFEST_FILE).is_file());
        assert!(
            marker
                .created
                .iter()
                .any(|entry| Path::new(&entry.path).ends_with(STORAGE_FORMAT_MANIFEST_FILE))
        );
        return;
    }
    assert!(
        stderr.contains("injected database close failure"),
        "{stderr}"
    );
    for name in [
        "keep.txt",
        "libra.db",
        "objects",
        "info",
        "hooks",
        "CONVERSION_IN_PROGRESS",
    ] {
        assert!(
            target.join(name).exists(),
            "a close failure must not partially delete {name}"
        );
    }
}

#[test]
fn init_bare_conversion_layout_failure_cleans_only_new_entries() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), false);
    let template = root.path().join("template");
    fs::create_dir(&template).expect("create template");
    fs::write(template.join("objects"), "not a directory\n").expect("write bad layout");
    let template_arg = format!("--template={}", template.display());
    let source_arg = source.to_string_lossy().to_string();
    let target_arg = target.to_string_lossy().to_string();

    let failed = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &template_arg,
            &target_arg,
        ],
        root.path(),
    );
    assert!(!failed.status.success(), "invalid layout must fail");
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert!(
        !target.join("objects").exists(),
        "a failed layout must remove its new top-level entry"
    );
    assert!(
        !target.join("CONVERSION_IN_PROGRESS").exists(),
        "layout failure must not leave a conversion marker"
    );

    let retried = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &target_arg,
        ],
        root.path(),
    );
    assert_cli_success(&retried, "retry after bare layout failure");
}

#[test]
fn init_bare_conversion_refuses_existing_sqlite_journal() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), false);
    let journal = target.join("libra.db-journal");
    fs::write(&journal, "user data\n").expect("write pre-existing journal name");
    let source_arg = source.to_string_lossy().to_string();
    let target_arg = target.to_string_lossy().to_string();

    let refused = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &target_arg,
        ],
        root.path(),
    );
    assert!(
        !refused.status.success(),
        "conflicting journal must be refused"
    );
    assert_eq!(fs::read_to_string(&journal).unwrap(), "user data\n");
    assert!(
        !target.join("objects").exists(),
        "conflict must be detected before layout"
    );
}

#[test]
fn init_bare_conversion_preserves_case_variant_user_file_on_rollback() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), false);
    let user_file = target.join("readme");
    fs::write(&user_file, "user data\n").expect("write user file");
    let user_dir = target.join("docs");
    fs::create_dir(&user_dir).expect("create user directory");
    fs::write(user_dir.join("keep.txt"), "keep\n").expect("write nested user file");
    let template = root.path().join("template");
    fs::create_dir(&template).expect("create template");
    fs::write(template.join("README"), "template data\n").expect("write template file");
    fs::create_dir(template.join("Docs")).expect("create template directory");
    fs::write(template.join("Docs/template.txt"), "template\n")
        .expect("write nested template file");
    let template_arg = format!("--template={}", template.display());
    let source_arg = source.to_string_lossy().to_string();
    let target_arg = target.to_string_lossy().to_string();

    let failed = run_libra_command_with_env(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &template_arg,
            &target_arg,
        ],
        root.path(),
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-database")],
    );
    assert!(
        !failed.status.success(),
        "injected failure must fail conversion"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("injected Git conversion failure"),
        "the failure must reach rollback: {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert_eq!(fs::read_to_string(&user_file).unwrap(), "user data\n");
    assert_eq!(
        fs::read_to_string(user_dir.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert!(target.exists(), "rollback must retain the user's directory");
    for name in ["libra.db", "objects", "CONVERSION_IN_PROGRESS"] {
        assert!(
            !target.join(name).exists(),
            "rollback must remove new metadata entry {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn init_bare_conversion_shared_does_not_widen_existing_user_file() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), false);
    let user_file = target.join("keep.txt");
    fs::set_permissions(&user_file, fs::Permissions::from_mode(0o600))
        .expect("make user file private");
    let source_arg = source.to_string_lossy().to_string();
    let target_arg = target.to_string_lossy().to_string();

    let converted = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            "--shared=all",
            "--from-git-repository",
            &source_arg,
            &target_arg,
        ],
        root.path(),
    );
    assert_cli_success(&converted, "bare conversion with shared storage");
    let mode = fs::metadata(&user_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "existing user file must remain private");
    let db_path = super::repo_storage_db_path(&target);
    for (path, expected) in [
        (&target, 0o775),
        (&target.join("objects"), 0o775),
        (&db_path, 0o664),
    ] {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            expected,
            "new repository entry must use shared mode: {}",
            path.display()
        );
    }
}

/// M-FAIL: a hard kill leaves the conversion marker; every other command
/// refuses to treat the residue as an ordinary empty repository, and a retry
/// moves the residue aside (never deleting it) and completes.
#[test]
fn init_conversion_hard_kill_is_detected_and_recovered() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);

    // The abort failpoint kills the process with SIGABRT, like an OOM kill.
    let killed = convert(
        &target,
        &source,
        &[("LIBRA_TEST_INIT_CONVERT_ABORT_AT", "after-database")],
    );
    assert!(
        !killed.status.success(),
        "the abort failpoint must kill the conversion"
    );
    let marker = target.join(".libra").join("CONVERSION_IN_PROGRESS");
    assert!(
        marker.exists(),
        "a hard kill must leave the conversion marker behind"
    );

    // Ordinary commands refuse with the recovery guidance.
    let status = run_libra_command(&["status"], &target);
    assert_eq!(
        status.status.code(),
        Some(128),
        "status on a half-converted repository must fail: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert!(
        stderr.contains("incomplete Git conversion") || stderr.contains("LBR-REPO-003"),
        "the refusal must name the incomplete conversion: {stderr}"
    );

    // A retry moves the residue aside and converts.
    let retried = convert(&target, &source, &[]);
    assert_cli_success(&retried, "retry after a hard kill");
    assert!(!marker.exists(), "a completed retry must clear the marker");
    let residue: Vec<_> = fs::read_dir(&target)
        .expect("read target")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".libra.incomplete-"))
        .collect();
    assert_eq!(
        residue.len(),
        1,
        "the interrupted storage root must be preserved under one aside name: {residue:?}"
    );
    let log = run_libra_command(&["log", "--oneline"], &target);
    assert!(
        log.status.success(),
        "the recovered repository must have history: {}",
        String::from_utf8_lossy(&log.stderr)
    );
}

/// M-FAIL: a marker owned by a LIVE process blocks the retry instead of
/// racing it (ADR-IG-03 item 2).
#[test]
fn init_conversion_retry_refuses_a_live_owner() {
    use libra::command::init_conversion::{CONVERSION_MARKER, ConversionGuard};

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);
    fs::create_dir_all(target.join(".libra")).expect("mkdir .libra");
    // Use the production writer so the current process is provably alive in
    // both the legacy Linux/Windows and compatible macOS marker formats.
    let canonical_source = source.canonicalize().expect("source path").join(".git");
    let _guard = ConversionGuard::begin(&target.join(".libra"), &canonical_source)
        .expect("write live marker");
    assert!(target.join(".libra").join(CONVERSION_MARKER).exists());

    let refused = convert(&target, &source, &[]);
    assert!(
        !refused.status.success(),
        "a live conversion must refuse the retry"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("already running") || stderr.contains("LBR-CONFLICT-002"),
        "the refusal must name the live conversion: {stderr}"
    );
    assert!(
        target.join(".libra").join(CONVERSION_MARKER).exists(),
        "a refused retry must leave the marker untouched"
    );
}

#[test]
fn init_conversion_unstamped_marker_explains_manual_recovery() {
    use libra::command::init_conversion::{
        CONVERSION_MARKER, ConversionMarker, ConversionOwner, MARKER_VERSION, write_marker,
    };

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), false);
    let initialized = run_libra_command(&["init", "--vault", "false", "."], &target);
    assert_cli_success(&initialized, "initialize marker fixture");
    let storage = target.join(".libra");
    let marker = ConversionMarker {
        version: MARKER_VERSION,
        source: source
            .join(".git")
            .canonicalize()
            .expect("source .git")
            .display()
            .to_string(),
        started_at: 0,
        owner: ConversionOwner {
            pid: u32::MAX,
            start_time: None,
        },
        owner_start_time_v2: None,
        owner_boot_session: None,
        created: Vec::new(),
        replaced_default_ignores: Vec::new(),
    };
    write_marker(&storage, &marker).expect("write marker");

    let status = run_libra_command(&["status"], &target);
    let status_error = String::from_utf8_lossy(&status.stderr);
    assert_eq!(status.status.code(), Some(128));
    assert!(status_error.contains("LBR-REPO-003"), "{status_error}");
    assert!(
        status_error.contains("confirm no conversion is running on any host"),
        "{status_error}"
    );

    let retry = convert(&target, &source, &[]);
    let retry_error = String::from_utf8_lossy(&retry.stderr);
    assert_eq!(retry.status.code(), Some(128));
    assert!(retry_error.contains("LBR-REPO-003"), "{retry_error}");
    assert!(
        retry_error.contains("confirm no conversion is running on any host"),
        "{retry_error}"
    );
    assert!(storage.join(CONVERSION_MARKER).exists());
}

/// M-FAIL: a marker recorded for a DIFFERENT source is refused rather than
/// silently re-using another conversion's residue.
#[test]
fn init_conversion_retry_refuses_a_source_mismatch() {
    use libra::command::init_conversion::{ConversionGuard, read_marker, write_marker};

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);
    fs::create_dir_all(target.join(".libra")).expect("mkdir .libra");
    let storage = target.join(".libra");
    let _guard = ConversionGuard::begin(&storage, Path::new("/somewhere/else/.git"))
        .expect("write source-mismatch marker");
    let mut marker = read_marker(&storage)
        .expect("marker exists")
        .expect("parse marker");
    marker.owner.pid = 999_999;
    write_marker(&storage, &marker).expect("write dead-owner marker");

    let refused = convert(&target, &source, &[]);
    assert!(
        !refused.status.success(),
        "a source mismatch must refuse the retry"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("interrupted conversion") || stderr.contains("LBR-REPO-003"),
        "the refusal must explain the mismatch: {stderr}"
    );
}

#[test]
fn incomplete_conversion_guards_status_writes_json_and_live_owner() {
    let root = tempfile::tempdir().expect("tempdir");
    let target = root.path().join("half");
    fs::create_dir_all(&target).expect("create target");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &target),
        "init marker target",
    );
    let libra_dir = target.join(".libra");
    let write_marker = |owner: serde_json::Value| {
        fs::write(
            libra_dir.join("CONVERSION_IN_PROGRESS"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "source": "/tmp/git-source",
                "started_at": 0,
                "owner": owner,
                "created": []
            }))
            .unwrap(),
        )
        .unwrap();
    };
    let start = libra::command::control_lock::current_pid_starttime().expect("start time");
    write_marker(serde_json::json!({"pid": 999_999_999u32, "start_time": 1u64}));

    let status = run_libra_command(&["status"], &target);
    assert_eq!(status.status.code(), Some(128));
    let (_, report) = super::parse_cli_error_stderr(&status.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");

    let add = run_libra_command(&["add", "new.txt"], &target);
    assert_eq!(add.status.code(), Some(128));
    assert!(!target.join("new.txt").exists());

    let json = run_libra_command(&["--json", "status"], &target);
    assert_eq!(json.status.code(), Some(128));
    let (_human, report) = super::parse_cli_error_stderr(&json.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");

    write_marker(serde_json::json!({
        "pid": std::process::id(),
        "start_time": start
    }));
    let live = run_libra_command(&["status"], &target);
    assert_eq!(live.status.code(), Some(128));
    let (_human, report) = super::parse_cli_error_stderr(&live.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");

    // An ordinary repository without the marker is unaffected.
    let normal = crate::command::create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["status"], normal.path()),
        "normal status",
    );
}

#[test]
fn move_aside_uses_incrementing_suffix_on_collision() {
    use libra::command::init_conversion::{aside_path, move_aside};
    let root = tempfile::tempdir().expect("tempdir");
    let storage = root.path().join(".libra");
    fs::create_dir_all(&storage).expect("storage");
    fs::write(storage.join("marker"), "x").unwrap();
    let first = aside_path(&storage);
    fs::create_dir_all(&first).expect("first aside");
    let moved = move_aside(&storage).expect("move aside");
    assert_eq!(
        moved,
        std::path::PathBuf::from(format!("{}-1", first.display()))
    );
    assert!(!storage.exists());
    assert!(moved.join("marker").exists());
}

// ============================================================================
// IG-02 (M-FAIL F1–F9) + IG-03 (M-CRASH C1–C13) comprehensive matrix
// ============================================================================

/// Snapshot a Git directory's HEAD, refs, and objects file sets (GC-IG-02).
fn snapshot_git_dir(git_dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut entries = Vec::new();
    for rel in ["HEAD", "refs", "objects"] {
        let p = git_dir.join(rel);
        if p.is_file() {
            entries.push((rel.to_string(), fs::read(&p).expect("read git file")));
        } else if p.is_dir() {
            for entry in walkdir::WalkDir::new(&p).into_iter().filter_map(Result::ok) {
                if entry.file_type().is_file() {
                    let key = entry
                        .path()
                        .strip_prefix(git_dir)
                        .expect("strip git_dir")
                        .to_string_lossy()
                        .into_owned();
                    entries.push((key, fs::read(entry.path()).expect("read git entry")));
                }
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// Create a Git source repo with root and nested `.gitignore` files plus two commits.
fn git_source_with_ignores(root: &Path) -> std::path::PathBuf {
    let source = git_source(root);
    let run = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source)
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(args)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    fs::write(source.join(".gitignore"), "*.root-tmp\n").expect("write root .gitignore");
    fs::create_dir_all(source.join("nested/deep")).expect("mkdir nested/deep");
    fs::write(source.join("nested/.gitignore"), "*.nested-tmp\n").expect("write nested .gitignore");
    fs::write(source.join("nested/deep/.gitignore"), "*.deep-tmp\n")
        .expect("write deep .gitignore");
    fs::write(source.join("nested/file.txt"), "hello\n").expect("write nested/file.txt");
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "c2"]);
    source
}

#[cfg(any(unix, windows))]
const PAUSE_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
#[cfg(unix)]
const CHILD_WATCHDOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(any(unix, windows))]
fn wait_for_condition(timeout: std::time::Duration, mut pred: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

#[cfg(unix)]
fn wait_child_with_watchdog(
    mut child: super::LimitedChild,
    timeout: std::time::Duration,
    label: &str,
) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("try_wait child") {
            return status;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{label} timed out after {:?} (watchdog killed child)",
                start.elapsed()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// M-FAIL F1 + F5 + GC-IG-02: FAIL_AT=after-fetch rolls back cleanly with LBR-REPO-003,
/// leaves keep.txt, pre-existing .libraignore, and source .git intact, and is retryable.
#[test]
fn init_conversion_m_fail_f1_f5_after_fetch_rolls_back_and_retries() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source_with_ignores(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let target = target_dir(root.path(), true);
    let user_ignore = target.join(".libraignore");
    fs::write(&user_ignore, "# user-owned ignore\n*.keep\n").expect("write user .libraignore");

    let failed = convert(
        &target,
        &source,
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-fetch")],
    );
    assert_eq!(failed.status.code(), Some(128));
    let (_, report) = super::parse_cli_error_stderr(&failed.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(!target.join(".libra").exists());
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(
        fs::read_to_string(&user_ignore).unwrap(),
        "# user-owned ignore\n*.keep\n"
    );
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);

    // F5: immediate retry succeeds.
    let retried = convert(&target, &source, &[]);
    assert_cli_success(&retried, "F5 retry after F1");
    assert!(!target.join(".libra/CONVERSION_IN_PROGRESS").exists());
    assert_eq!(
        fs::read_to_string(&user_ignore).unwrap(),
        "# user-owned ignore\n*.keep\n"
    );
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);
}

/// M-FAIL F2: FAIL_AT=after-setup rolls back BOTH root and nested generated `.libraignore`
/// files while preserving any pre-existing user `.libraignore`.
#[test]
fn init_conversion_m_fail_f2_after_setup_rolls_back_nested_libraignores() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source_with_ignores(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let target = target_dir(root.path(), true);
    fs::create_dir_all(target.join("nested")).expect("mkdir nested");
    // Pre-existing user `.libraignore` in nested/ must survive; root and nested/deep must be removed.
    fs::write(target.join("nested/.libraignore"), "# user nested\n")
        .expect("write user nested .libraignore");

    let failed = convert(
        &target,
        &source,
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-setup")],
    );
    assert_eq!(failed.status.code(), Some(128));
    let (_, report) = super::parse_cli_error_stderr(&failed.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(!target.join(".libra").exists());
    assert!(
        !target.join(".libraignore").exists(),
        "generated root .libraignore must be rolled back"
    );
    assert!(
        !target.join("nested/deep/.libraignore").exists(),
        "generated nested .libraignore must be rolled back"
    );
    assert_eq!(
        fs::read_to_string(target.join("nested/.libraignore")).unwrap(),
        "# user nested\n",
        "pre-existing user .libraignore must remain untouched"
    );
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);
}

/// M-FAIL F3: FAIL_AT=after-vault on `--vault true` rolls back storage root and vault artifacts.
#[test]
fn init_conversion_m_fail_f3_after_vault_rolls_back_vault_and_storage() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let target = target_dir(root.path(), true);
    let source_arg = source.to_string_lossy().to_string();

    let failed = run_libra_command_with_env(
        &[
            "init",
            "--vault",
            "true",
            "--from-git-repository",
            &source_arg,
            ".",
        ],
        &target,
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-vault")],
    );
    assert_eq!(failed.status.code(), Some(128));
    let (_, report) = super::parse_cli_error_stderr(&failed.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        !target.join(".libra").exists(),
        "storage root and vault.db must be rolled back"
    );
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);

    // Retry with `--vault false` succeeds cleanly.
    let retried = convert(&target, &source, &[]);
    assert_cli_success(&retried, "retry after F3");
}

/// M-FAIL F4 + after-layout + marker fsync failure: when `newdir` is created by this run,
/// failure removes `newdir` completely with zero residue.
#[test]
fn init_conversion_m_fail_f4_new_target_dir_is_removed_on_failure() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let source_arg = source.to_string_lossy().to_string();

    for (env_key, env_val) in [
        ("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-layout"),
        ("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-fetch"),
        ("LIBRA_TEST_INIT_CONVERT_FAIL_MARKER_FSYNC", "1"),
    ] {
        let newdir = root.path().join(format!("newdir-{env_val}"));
        let newdir_arg = newdir.to_string_lossy().to_string();
        let failed = run_libra_command_with_env(
            &[
                "init",
                "--vault",
                "false",
                "--from-git-repository",
                &source_arg,
                &newdir_arg,
            ],
            root.path(),
            &[(env_key, env_val)],
        );
        assert!(
            !failed.status.success(),
            "{env_key}={env_val} must fail conversion"
        );
        assert!(
            !newdir.exists(),
            "{env_key}={env_val}: newly created target directory must be removed"
        );
    }
}

/// M-FAIL F6 & F7 (Unix): SIGINT -> exit 130, SIGTERM -> exit 143, both roll back cleanly
/// and leave the target immediately retryable.
#[cfg(unix)]
#[test]
fn init_conversion_m_fail_f6_f7_unix_signals_roll_back_and_retry() {
    for (sig_flag, expected_exit) in [("-INT", 130), ("-TERM", 143)] {
        let root = tempfile::tempdir().expect("tempdir");
        let source = git_source(root.path());
        let source_before = snapshot_git_dir(&source.join(".git"));
        let target = target_dir(root.path(), true);
        let resume = root.path().join("resume");
        let source_arg = source.to_string_lossy().to_string();
        let resume_arg = resume.to_string_lossy().to_string();

        let child = super::spawn_libra_command_with_env(
            &[
                "init",
                "--vault",
                "false",
                "--from-git-repository",
                &source_arg,
                ".",
            ],
            &target,
            &[
                ("LIBRA_TEST_INIT_CONVERT_PAUSE_AT", "after-database"),
                ("LIBRA_TEST_INIT_CONVERT_RESUME_FILE", &resume_arg),
            ],
        );
        let pid = child.id();

        let reached = wait_for_condition(PAUSE_WAIT_TIMEOUT, || {
            let storage = target.join(".libra");
            storage.join("CONVERSION_IN_PROGRESS").exists()
                && (storage.join("libra.db").exists()
                    || storage.join("storage-format.json").exists())
        });
        assert!(
            reached,
            "child did not reach after-database pause for {sig_flag}"
        );
        // Give the pause loop a moment to settle into wait_for_resume_file.
        std::thread::sleep(std::time::Duration::from_millis(100));

        let kill_status = Command::new("kill")
            .args([sig_flag, &pid.to_string()])
            .status()
            .expect("invoke kill");
        assert!(kill_status.success(), "kill {sig_flag} {pid} failed");

        let status =
            wait_child_with_watchdog(child, CHILD_WATCHDOG_TIMEOUT, &format!("signal {sig_flag}"));
        assert_eq!(
            status.code(),
            Some(expected_exit),
            "expected exit {expected_exit} for {sig_flag}"
        );
        assert!(
            !target.join(".libra").exists(),
            "{sig_flag} rollback must remove .libra"
        );
        assert_eq!(
            fs::read_to_string(target.join("keep.txt")).unwrap(),
            "keep\n"
        );
        assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);

        // Immediately retryable.
        let retried = convert(&target, &source, &[]);
        assert_cli_success(&retried, "retry after signal rollback");
    }
}

/// M-FAIL F8 (Unix): rollback deletion failure preserves original error code,
/// emits cleanup failure warning and manual recovery command, and retains the marker.
#[cfg(unix)]
#[test]
fn init_conversion_m_fail_f8_rollback_failure_keeps_marker_and_original_code() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);
    let resume = root.path().join("resume");
    let source_arg = source.to_string_lossy().to_string();
    let resume_arg = resume.to_string_lossy().to_string();

    let mut child = super::spawn_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            ".",
        ],
        &target,
        &[
            ("LIBRA_TEST_INIT_CONVERT_PAUSE_AT", "after-database"),
            ("LIBRA_TEST_INIT_CONVERT_RESUME_FILE", &resume_arg),
            ("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-setup"),
        ],
    );

    let storage = target.join(".libra");
    let reached = wait_for_condition(PAUSE_WAIT_TIMEOUT, || {
        storage.join("CONVERSION_IN_PROGRESS").exists()
            && (storage.join("libra.db").exists() || storage.join("storage-format.json").exists())
    });
    assert!(reached, "child did not reach after-database pause");

    let locked = storage.join("locked");
    fs::create_dir_all(&locked).expect("mkdir locked");
    fs::write(locked.join("pinned"), "x").expect("write pinned");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("chmod 500");

    // Resume so child hits FAIL_AT=after-setup and enters rollback.
    fs::write(&resume, "go").expect("write resume");

    let start = std::time::Instant::now();
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if start.elapsed() >= CHILD_WATCHDOG_TIMEOUT {
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
            let _ = child.kill();
            panic!("F8 child timed out");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let output = child.wait_with_output().expect("collect F8 output");
    // Restore permissions before assertions so tempdir cleanup succeeds even on panic.
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));

    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (_, report) = super::parse_cli_error_stderr(&output.stderr);
    assert_eq!(
        report.error_code, "LBR-REPO-003",
        "original error code must be preserved: {stderr}"
    );
    assert!(
        stderr.contains("warning:") && stderr.contains("rolling back"),
        "cleanup failure warning must be printed: {stderr}"
    );
    assert!(
        stderr.contains(".libra.incomplete-"),
        "manual recovery command must be printed: {stderr}"
    );
    assert!(
        storage.join("CONVERSION_IN_PROGRESS").exists(),
        "CONVERSION_IN_PROGRESS marker must be retained when rollback fails"
    );
}

/// M-FAIL F9: ordinary `libra init` never writes `CONVERSION_IN_PROGRESS`.
#[test]
fn init_conversion_m_fail_f9_ordinary_init_writes_no_marker() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = run_libra_command(&["init", "--vault", "false", "."], root.path());
    assert_cli_success(&out, "ordinary init");
    assert!(
        !root.path().join(".libra/CONVERSION_IN_PROGRESS").exists(),
        "ordinary init must not create CONVERSION_IN_PROGRESS"
    );
}

/// M-CRASH C1–C5: ABORT_AT across all 5 stages leaves a parseable marker whose
/// `created` list matches the executed steps.
#[test]
fn init_conversion_m_crash_c1_to_c5_all_five_stages_leave_valid_marker() {
    use libra::command::init_conversion::read_marker;

    for stage in [
        "after-layout",
        "after-database",
        "after-fetch",
        "after-setup",
        "after-vault",
    ] {
        let root = tempfile::tempdir().expect("tempdir");
        let source = git_source_with_ignores(root.path());
        let target = target_dir(root.path(), true);

        let killed = convert(
            &target,
            &source,
            &[("LIBRA_TEST_INIT_CONVERT_ABORT_AT", stage)],
        );
        assert!(
            !killed.status.success(),
            "ABORT_AT={stage} must terminate abnormally"
        );

        let storage = target.join(".libra");
        let parsed = read_marker(&storage)
            .unwrap_or_else(|| panic!("stage {stage} must leave CONVERSION_IN_PROGRESS"))
            .unwrap_or_else(|e| panic!("stage {stage} marker must parse: {e:?}"));
        assert_eq!(parsed.version, 1);
        assert!(
            parsed
                .created
                .iter()
                .any(|entry| entry.directory && entry.path.ends_with(".libra")),
            "stage {stage} must record .libra in created: {:?}",
            parsed.created
        );
        if matches!(stage, "after-setup" | "after-vault") {
            assert!(
                parsed
                    .created
                    .iter()
                    .any(|entry| !entry.directory && entry.path.ends_with(".libraignore")),
                "stage {stage} must record generated .libraignore in created: {:?}",
                parsed.created
            );
        }
    }
}

/// M-CRASH C6 + C12: retrying C3 (`after-fetch`) with the same source moves the residue
/// aside, imports full history matching source commits/refs, reports the aside path in
/// JSON `warnings`, and leaves no marker behind.
#[test]
fn init_conversion_m_crash_c6_c12_retry_after_fetch_reports_aside_and_matches_source() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source_with_ignores(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let target = target_dir(root.path(), true);

    let killed = convert(
        &target,
        &source,
        &[("LIBRA_TEST_INIT_CONVERT_ABORT_AT", "after-fetch")],
    );
    assert!(!killed.status.success(), "ABORT_AT=after-fetch must abort");
    assert!(target.join(".libra/CONVERSION_IN_PROGRESS").exists());

    let source_arg = source.to_string_lossy().to_string();
    let retried = run_libra_command(
        &[
            "--json",
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            ".",
        ],
        &target,
    );
    assert_cli_success(&retried, "C6 --json retry after after-fetch");
    assert!(
        !target.join(".libra/CONVERSION_IN_PROGRESS").exists(),
        "C12: completed conversion must not leave marker"
    );

    let aside_names: Vec<_> = fs::read_dir(&target)
        .expect("read target")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".libra.incomplete-"))
        .collect();
    assert_eq!(aside_names.len(), 1, "aside_names={aside_names:?}");

    let json: serde_json::Value =
        serde_json::from_slice(&retried.stdout).expect("parse retry JSON output");
    let warnings = json["data"]["warnings"]
        .as_array()
        .expect("data.warnings array");
    assert!(
        warnings
            .iter()
            .any(|w| { w.as_str().is_some_and(|s| s.contains(&aside_names[0])) }),
        "JSON warnings must report aside path {}: {warnings:?}",
        aside_names[0]
    );

    // Compare commit count against source Git repository.
    let git_count_out = Command::new("git")
        .current_dir(&source)
        .args(["rev-list", "--count", "HEAD"])
        .output()
        .expect("git rev-list --count HEAD");
    let git_count = String::from_utf8_lossy(&git_count_out.stdout)
        .trim()
        .to_string();
    let libra_count_out = run_libra_command(&["rev-list", "--count", "HEAD"], &target);
    assert_cli_success(&libra_count_out, "libra rev-list --count HEAD");
    let libra_count = String::from_utf8_lossy(&libra_count_out.stdout)
        .trim()
        .to_string();
    assert_eq!(libra_count, git_count);
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);
}

/// M-CRASH C7 (Unix): retry while a paused conversion process is still live returns
/// `LBR-CONFLICT-002` and leaves the storage root in place; resuming lets the first finish.
#[cfg(unix)]
#[test]
fn init_conversion_m_crash_c7_live_pause_blocks_retry() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);
    let resume = root.path().join("resume");
    let source_arg = source.to_string_lossy().to_string();
    let resume_arg = resume.to_string_lossy().to_string();

    let child = super::spawn_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            ".",
        ],
        &target,
        &[
            ("LIBRA_TEST_INIT_CONVERT_PAUSE_AT", "after-fetch"),
            ("LIBRA_TEST_INIT_CONVERT_RESUME_FILE", &resume_arg),
        ],
    );

    let reached = wait_for_condition(PAUSE_WAIT_TIMEOUT, || {
        target.join(".libra/CONVERSION_IN_PROGRESS").exists()
            && target.join(".libra/objects/pack").exists()
    });
    assert!(reached, "first conversion did not reach after-fetch pause");
    std::thread::sleep(std::time::Duration::from_millis(100));

    let refused = convert(&target, &source, &[]);
    assert_eq!(refused.status.code(), Some(128));
    let (_, report) = super::parse_cli_error_stderr(&refused.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(target.join(".libra/CONVERSION_IN_PROGRESS").exists());
    let asides: Vec<_> = fs::read_dir(&target)
        .expect("read target")
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".libra.incomplete-")
        })
        .collect();
    assert!(asides.is_empty(), "live conversion must not be moved aside");

    // Let the first process finish cleanly.
    fs::write(&resume, "go").expect("write resume");
    let status = wait_child_with_watchdog(child, CHILD_WATCHDOG_TIMEOUT, "C7 first");
    assert!(status.success(), "resumed first conversion must succeed");
    assert!(!target.join(".libra/CONVERSION_IN_PROGRESS").exists());
}

/// M-CRASH C9: corrupt marker JSON or unknown marker version is refused with LBR-REPO-003
/// without renaming the storage root.
#[test]
fn init_conversion_m_crash_c9_corrupt_and_unknown_version_marker_refused() {
    for (label, payload) in [
        ("corrupt", "{ not valid json".to_string()),
        (
            "unknown-version",
            serde_json::json!({
                "version": 99,
                "source": "/tmp/src/.git",
                "started_at": 0,
                "owner": {"pid": 999999, "start_time": 1},
                "created": []
            })
            .to_string(),
        ),
    ] {
        let root = tempfile::tempdir().expect("tempdir");
        let source = git_source(root.path());
        let target = target_dir(root.path(), true);
        let storage = target.join(".libra");
        fs::create_dir_all(&storage).expect("mkdir .libra");
        fs::write(storage.join("CONVERSION_IN_PROGRESS"), &payload).expect("write marker");

        let refused = convert(&target, &source, &[]);
        assert_eq!(refused.status.code(), Some(128), "{label} must exit 128");
        let (_, report) = super::parse_cli_error_stderr(&refused.stderr);
        assert_eq!(report.error_code, "LBR-REPO-003", "{label}");
        assert!(
            storage.exists(),
            "{label}: storage root must not be renamed"
        );
        assert!(storage.join("CONVERSION_IN_PROGRESS").exists());
    }
}

/// M-CRASH C10 (Unix): symlink storage root containing a marker is refused, leaving both
/// the symlink and its target completely untouched.
#[cfg(unix)]
#[test]
fn init_conversion_m_crash_c10_symlink_storage_root_refused() {
    use std::os::unix::fs::symlink;

    use libra::command::init_conversion::{
        CONVERSION_MARKER, ConversionMarker, ConversionOwner, MARKER_VERSION, write_marker,
    };

    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let target = target_dir(root.path(), true);
    let real_storage = root.path().join("external-libra");
    fs::create_dir_all(&real_storage).expect("mkdir external-libra");
    fs::write(real_storage.join("precious.txt"), "do not touch\n").expect("write precious");
    let canonical_source = source
        .join(".git")
        .canonicalize()
        .expect("canonical source");
    let marker = ConversionMarker {
        version: MARKER_VERSION,
        source: canonical_source.display().to_string(),
        started_at: 0,
        owner: ConversionOwner {
            pid: 999_999,
            start_time: Some(1),
        },
        owner_start_time_v2: None,
        owner_boot_session: None,
        created: Vec::new(),
        replaced_default_ignores: Vec::new(),
    };
    write_marker(&real_storage, &marker).expect("write marker");

    let link = target.join(".libra");
    symlink(&real_storage, &link).expect("create .libra symlink");

    let refused = convert(&target, &source, &[]);
    assert_eq!(refused.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    let (_, report) = super::parse_cli_error_stderr(&refused.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(stderr.contains("symlink"), "stderr={stderr}");
    assert!(
        fs::symlink_metadata(&link)
            .expect("link meta")
            .file_type()
            .is_symlink(),
        "symlink must remain untouched"
    );
    assert_eq!(
        fs::read_to_string(real_storage.join("precious.txt")).unwrap(),
        "do not touch\n"
    );
    assert!(real_storage.join(CONVERSION_MARKER).exists());
}

/// M-CRASH C13: bare target (`--bare`) aborted at `after-fetch` retries by moving
/// `<bare>.incomplete-<ts>` aside and completes with matching commits and no leftover marker.
#[test]
fn init_conversion_m_crash_c13_bare_target_retry_after_fetch() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let bare_target = root.path().join("bare-repo.libra");
    let source_arg = source.to_string_lossy().to_string();
    let bare_arg = bare_target.to_string_lossy().to_string();

    let killed = run_libra_command_with_env(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &bare_arg,
        ],
        root.path(),
        &[("LIBRA_TEST_INIT_CONVERT_ABORT_AT", "after-fetch")],
    );
    assert!(
        !killed.status.success(),
        "bare ABORT_AT=after-fetch must abort"
    );
    assert!(bare_target.join("CONVERSION_IN_PROGRESS").exists());

    let retried = run_libra_command(
        &[
            "--json",
            "init",
            "--bare",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            &bare_arg,
        ],
        root.path(),
    );
    assert_cli_success(&retried, "C13 bare --json retry");
    assert!(!bare_target.join("CONVERSION_IN_PROGRESS").exists());

    let asides: Vec<_> = fs::read_dir(root.path())
        .expect("read root")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("bare-repo.libra.incomplete-"))
        .collect();
    assert_eq!(asides.len(), 1, "asides={asides:?}");

    let json: serde_json::Value =
        serde_json::from_slice(&retried.stdout).expect("parse bare retry JSON");
    let warnings = json["data"]["warnings"]
        .as_array()
        .expect("data.warnings array");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains(&asides[0]))),
        "bare retry JSON warnings must report aside path {}: {warnings:?}",
        asides[0]
    );

    let rev_list = run_libra_command(&["rev-list", "--count", "HEAD"], &bare_target);
    assert_cli_success(&rev_list, "bare rev-list --count HEAD");
    assert_eq!(String::from_utf8_lossy(&rev_list.stdout).trim(), "1");
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);
}

/// Regression: when a pre-existing default `.libraignore` stub is replaced by
/// a converted `.gitignore` during setup and conversion subsequently fails,
/// normal rollback restores the original default stub instead of deleting it or
/// leaving converted content behind, while newly created `.libraignore` files
/// are still removed.
#[test]
fn init_conversion_replaced_default_libraignore_restored_on_normal_rollback() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source_with_ignores(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let target = target_dir(root.path(), true);

    let root_ignore = target.join(".libraignore");
    fs::write(
        &root_ignore,
        libra_core::utils::ignore::DEFAULT_LIBRAIGNORE_CONTENT,
    )
    .expect("seed default .libraignore stub");

    let failed = convert(
        &target,
        &source,
        &[("LIBRA_TEST_INIT_CONVERT_FAIL_AT", "after-setup")],
    );
    assert_eq!(failed.status.code(), Some(128));
    let (_, report) = super::parse_cli_error_stderr(&failed.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        !target.join(".libra").exists(),
        ".libra must be rolled back"
    );
    assert_eq!(
        fs::read(&root_ignore).expect("default .libraignore must still exist"),
        libra_core::utils::ignore::DEFAULT_LIBRAIGNORE_CONTENT,
        "replaced default .libraignore stub must be restored verbatim on rollback"
    );
    assert!(
        !target.join("nested/.libraignore").exists(),
        "newly created nested/.libraignore must be removed on rollback"
    );
    assert!(
        !target.join("nested/deep/.libraignore").exists(),
        "newly created nested/deep/.libraignore must be removed on rollback"
    );
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);
}

/// Regression (Unix): when conversion is interrupted by SIGINT after replacing
/// a pre-existing default `.libraignore` stub, signal rollback restores the
/// default stub verbatim and removes newly created `.libraignore` files.
#[cfg(unix)]
#[test]
fn init_conversion_replaced_default_libraignore_restored_on_signal_rollback() {
    let root = tempfile::tempdir().expect("tempdir");
    let source = git_source_with_ignores(root.path());
    let source_before = snapshot_git_dir(&source.join(".git"));
    let target = target_dir(root.path(), true);
    let resume = root.path().join("resume");

    let root_ignore = target.join(".libraignore");
    fs::write(
        &root_ignore,
        libra_core::utils::ignore::DEFAULT_LIBRAIGNORE_CONTENT,
    )
    .expect("seed default .libraignore stub");

    let source_arg = source.to_string_lossy().to_string();
    let resume_arg = resume.to_string_lossy().to_string();
    let child = super::spawn_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            &source_arg,
            ".",
        ],
        &target,
        &[
            ("LIBRA_TEST_INIT_CONVERT_PAUSE_AT", "after-setup"),
            ("LIBRA_TEST_INIT_CONVERT_RESUME_FILE", &resume_arg),
        ],
    );
    let pid = child.id();

    let reached = wait_for_condition(PAUSE_WAIT_TIMEOUT, || {
        target.join(".libra/CONVERSION_IN_PROGRESS").exists()
            && target.join("nested/.libraignore").exists()
            && fs::read(&root_ignore)
                .map(|bytes| bytes != libra_core::utils::ignore::DEFAULT_LIBRAIGNORE_CONTENT)
                .unwrap_or(false)
    });
    assert!(
        reached,
        "child did not reach after-setup pause with replaced .libraignore"
    );
    std::thread::sleep(std::time::Duration::from_millis(100));

    let kill_status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .expect("invoke kill -INT");
    assert!(kill_status.success(), "kill -INT {pid} failed");

    let status =
        wait_child_with_watchdog(child, CHILD_WATCHDOG_TIMEOUT, "signal SIGINT after-setup");
    assert_eq!(status.code(), Some(130));
    assert!(
        !target.join(".libra").exists(),
        "SIGINT rollback must remove .libra"
    );
    assert_eq!(
        fs::read(&root_ignore).expect("default .libraignore must still exist after SIGINT"),
        libra_core::utils::ignore::DEFAULT_LIBRAIGNORE_CONTENT,
        "replaced default .libraignore stub must be restored verbatim on signal rollback"
    );
    assert!(
        !target.join("nested/.libraignore").exists(),
        "newly created nested/.libraignore must be removed on signal rollback"
    );
    assert!(
        !target.join("nested/deep/.libraignore").exists(),
        "newly created nested/deep/.libraignore must be removed on signal rollback"
    );
    assert_eq!(snapshot_git_dir(&source.join(".git")), source_before);
}

/// Regression: rollback fails closed on any out-of-root file or directory entry
/// (including siblings under the target's parent directory) and leaves external
/// files/directories untouched.
#[test]
fn init_conversion_rollback_refuses_out_of_root_marker_path() {
    use libra::command::init_conversion::{CreatedEntry, rollback_created};

    let root = tempfile::tempdir().expect("tempdir");
    let target = target_dir(root.path(), false);
    let outside_file = root.path().join("outside-precious.txt");
    let outside_dir = root.path().join("outside-dir");
    fs::write(&outside_file, "do not delete\n").expect("write outside file");
    fs::create_dir_all(&outside_dir).expect("mkdir outside dir");
    fs::write(outside_dir.join("inside.txt"), "keep dir\n").expect("write inside file");

    let entries = vec![
        CreatedEntry {
            path: outside_dir.display().to_string(),
            directory: true,
        },
        CreatedEntry {
            path: outside_file.display().to_string(),
            directory: false,
        },
        CreatedEntry {
            path: "../outside-precious.txt".to_string(),
            directory: false,
        },
    ];

    let failures = rollback_created(&entries, &target);
    assert_eq!(
        failures.len(),
        3,
        "all out-of-root rollback entries must fail closed: {failures:?}"
    );
    for (_, reason) in &failures {
        assert!(
            reason.contains("refusing") || reason.contains("must not contain '..'"),
            "expected fail-closed refusal message, got: {reason}"
        );
    }
    assert_eq!(
        fs::read_to_string(&outside_file).expect("outside file must remain intact"),
        "do not delete\n"
    );
    assert_eq!(
        fs::read_to_string(outside_dir.join("inside.txt")).expect("outside dir must remain intact"),
        "keep dir\n"
    );
}
