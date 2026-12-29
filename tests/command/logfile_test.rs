//! Integration tests for `libra logfile`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network, no repo).

use std::process::Output;

use tempfile::tempdir;

use super::{parse_json_stdout, run_libra_command_with_stdin_and_env};

/// Run `libra logfile info` in `cwd` with the given extra env, no repo required.
fn logfile_info(cwd: &std::path::Path, extra_env: &[(&str, &str)]) -> Output {
    run_libra_command_with_stdin_and_env(&["logfile", "info"], cwd, "", extra_env)
}

#[test]
fn logfile_info_reports_disabled_by_default() {
    let dir = tempdir().unwrap();
    let result = logfile_info(dir.path(), &[]);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("logging: disabled"),
        "no log env should report disabled, got: {stdout}"
    );
}

#[test]
fn logfile_info_reports_file_and_rotation() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("libra.log");
    let log_path_str = log_path.to_str().unwrap();
    let result = logfile_info(
        dir.path(),
        &[
            ("LIBRA_LOG_FILE", log_path_str),
            ("LIBRA_LOG_ROTATION", "daily"),
        ],
    );
    assert_eq!(result.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("logging: enabled"), "got: {stdout}");
    assert!(stdout.contains("rotation: daily"), "got: {stdout}");
    assert!(stdout.contains(log_path_str), "got: {stdout}");
}

#[test]
fn logfile_info_json_envelope() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("libra.log");
    let result = run_libra_command_with_stdin_and_env(
        &["--json", "logfile", "info"],
        dir.path(),
        "",
        &[
            ("LIBRA_LOG_FILE", log_path.to_str().unwrap()),
            ("LIBRA_LOG_ROTATION", "hourly"),
        ],
    );
    assert_eq!(result.status.code(), Some(0));
    let json = parse_json_stdout(&result);
    assert_eq!(json["data"]["enabled"].as_bool(), Some(true));
    assert_eq!(json["data"]["rotation"].as_str(), Some("hourly"));
    assert!(json["data"]["file"].as_str().is_some());
}

/// Under rotation, the size is summed across the actual rolled `<name>.<suffix>`
/// files on disk (not a bare stat of the base path, which would miss the
/// date-suffixed active file).
#[test]
fn logfile_info_sums_rolled_file_sizes() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("libra.log");
    // Simulate a rolled file on disk (tracing-appender writes `<name>.<date>`).
    std::fs::write(dir.path().join("libra.log.2026-07-01"), b"12345").unwrap();

    let result = run_libra_command_with_stdin_and_env(
        &["--json", "logfile", "info"],
        dir.path(),
        "",
        &[
            ("LIBRA_LOG_FILE", log_path.to_str().unwrap()),
            ("LIBRA_LOG_ROTATION", "daily"),
        ],
    );
    assert_eq!(result.status.code(), Some(0));
    let json = parse_json_stdout(&result);
    assert_eq!(
        json["data"]["size_bytes"].as_u64(),
        Some(5),
        "should sum the rolled file's 5 bytes"
    );
    // DATE-ROBUST: the rolling appender eagerly creates an EMPTY active file
    // named `libra.log.<utc-today>`; when UTC-today happens to equal the
    // fixture's date they collide into one file, otherwise two exist. The
    // sum assertion above is the real contract (empty files add 0).
    let count = json["data"]["file_count"].as_u64().unwrap_or(0);
    assert!(
        (1..=2).contains(&count),
        "rolled fixture plus optionally the empty active file: {json}"
    );
}

/// An unknown rotation value falls back to `never` (not an error).
#[test]
fn logfile_info_unknown_rotation_is_never() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("libra.log");
    let result = logfile_info(
        dir.path(),
        &[
            ("LIBRA_LOG_FILE", log_path.to_str().unwrap()),
            ("LIBRA_LOG_ROTATION", "bogus"),
        ],
    );
    assert_eq!(result.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("rotation: never"), "got: {stdout}");
}

/// Spawn `libra` in `work_dir` while isolating HOME/config into a separate
/// `home_dir` so `work_dir` remains completely untouched (allowing empty-dir
/// assertions). Does not inherit host `LIBRA_TRACE` or `GIT_TRACE`.
fn run_libra_isolated_trace(
    args: &[&str],
    work_dir: &std::path::Path,
    home_dir: &std::path::Path,
    extra_env: &[(&str, &str)],
) -> Output {
    let config_home = home_dir.join(".config");
    let global_db = home_dir.join(".libra").join("config.db");
    let system_db = home_dir.join(".libra").join("system-config.db");
    std::fs::create_dir_all(&config_home).expect("create isolated config home");

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(work_dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    crate::command::apply_windows_runtime_env(&mut command);
    if let Some(llvm_profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", llvm_profile_file);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    // Private HOME/USERPROFILE is re-applied after `extra_env` so a dynamic key
    // can never redirect the child at the ambient host home.
    command.env("HOME", home_dir).env("USERPROFILE", home_dir);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("execute libra binary")
}

fn dir_entry_count(path: &std::path::Path) -> usize {
    std::fs::read_dir(path)
        .expect("read dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect dir entries")
        .len()
}

#[test]
fn trace_stderr_card() {
    let work = tempdir().unwrap();
    let home = tempdir().unwrap();
    let level1_re = regex::Regex::new(r"(?m)^trace: built-in: [A-Za-z]").unwrap();
    let level2_re =
        regex::Regex::new(r"(?m)^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T").unwrap();

    // AC1 & AC8: unset LIBRA_TRACE produces no trace and exits 0.
    let unset = run_libra_isolated_trace(&["--version"], work.path(), home.path(), &[]);
    assert_eq!(unset.status.code(), Some(0));
    let unset_stderr = String::from_utf8_lossy(&unset.stderr);
    assert!(
        !unset_stderr.contains("trace:"),
        "unset trace should not emit trace lines: {unset_stderr}"
    );

    // AC2 & AC6: LIBRA_TRACE=1 writes level-1 built-in trace line and exits 0.
    let l1 = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "1")],
    );
    assert_eq!(l1.status.code(), Some(0));
    let l1_stderr = String::from_utf8_lossy(&l1.stderr);
    assert!(
        level1_re.is_match(&l1_stderr),
        "expected level-1 trace line, got: {l1_stderr}"
    );
    assert!(!l1_stderr.contains("not-changed"));

    // AC3: LIBRA_TRACE=true writes level-1 built-in trace line.
    let ltrue = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "true")],
    );
    assert_eq!(ltrue.status.code(), Some(0));
    let ltrue_stderr = String::from_utf8_lossy(&ltrue.stderr);
    assert!(
        level1_re.is_match(&ltrue_stderr),
        "expected level-1 trace line for true, got: {ltrue_stderr}"
    );

    // AC4: LIBRA_TRACE=2 writes ISO-8601 timestamp immediately after `trace: built-in: `.
    let l2 = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "2")],
    );
    assert_eq!(l2.status.code(), Some(0));
    let l2_stderr = String::from_utf8_lossy(&l2.stderr);
    assert!(
        level2_re.is_match(&l2_stderr),
        "expected level-2 timestamped trace line, got: {l2_stderr}"
    );

    // AC5: formatter never emits `--token SECRET` values.
    let formatted = libra::utils::trace::format_trace_line(
        &["libra", "--token", "SECRET", "status"],
        libra::utils::trace::TraceLevel::Standard,
        None,
    );
    assert!(
        !formatted.contains("SECRET"),
        "formatter leaked secret: {formatted}"
    );

    // AC7: `--json --version` and `--json logfile info` stdout never contain `trace:`.
    let json_ver = run_libra_isolated_trace(
        &["--json", "--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "1")],
    );
    let json_ver_stdout = String::from_utf8_lossy(&json_ver.stdout);
    assert!(
        !json_ver_stdout.contains("trace:"),
        "stdout must never contain trace lines: {json_ver_stdout}"
    );

    let json_logfile = run_libra_isolated_trace(
        &["--json", "logfile", "info"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "1")],
    );
    assert_eq!(json_logfile.status.code(), Some(0));
    let json_logfile_stdout = String::from_utf8_lossy(&json_logfile.stdout);
    assert!(!json_logfile_stdout.contains("trace:"));
    let _parsed = parse_json_stdout(&json_logfile);
}

#[test]
fn trace_off_card() {
    let home = tempdir().unwrap();

    for off_val in ["0", "false"] {
        let empty_work = tempdir().unwrap();
        let out = run_libra_isolated_trace(
            &["--version"],
            empty_work.path(),
            home.path(),
            &[("LIBRA_TRACE", off_val)],
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "LIBRA_TRACE={off_val} should exit 0"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("trace:"),
            "LIBRA_TRACE={off_val} emitted trace: {stderr}"
        );
        assert!(
            !stderr.contains("warning: LIBRA_TRACE"),
            "LIBRA_TRACE={off_val} emitted warning: {stderr}"
        );
        assert_eq!(
            dir_entry_count(empty_work.path()),
            0,
            "LIBRA_TRACE={off_val} must create no files in empty dir"
        );
    }
}

#[test]
fn trace_file_card() {
    let home = tempdir().unwrap();
    let trace_dir = tempdir().unwrap();
    let trace_file = trace_dir.path().join("trace.out");
    let trace_file_str = trace_file.to_str().unwrap();

    // AC1 & AC2: absolute path is created as regular file with a `^trace: built-in: ` line.
    let first = run_libra_isolated_trace(
        &["--version"],
        trace_dir.path(),
        home.path(),
        &[("LIBRA_TRACE", trace_file_str)],
    );
    assert_eq!(first.status.code(), Some(0));
    assert!(
        trace_file.is_file(),
        "expected regular file at {trace_file_str}"
    );
    let content1 = std::fs::read_to_string(&trace_file).unwrap();
    let count1 = content1
        .lines()
        .filter(|l| l.starts_with("trace: built-in: "))
        .count();
    assert_eq!(count1, 1, "expected 1 trace line, got:\n{content1}");

    // AC3: second invocation appends instead of truncating -> 2 matching lines.
    let second = run_libra_isolated_trace(
        &["--version"],
        trace_dir.path(),
        home.path(),
        &[("LIBRA_TRACE", trace_file_str)],
    );
    assert_eq!(second.status.code(), Some(0));
    let content2 = std::fs::read_to_string(&trace_file).unwrap();
    let count2 = content2
        .lines()
        .filter(|l| l.starts_with("trace: built-in: "))
        .count();
    assert_eq!(
        count2, 2,
        "expected 2 appended trace lines, got:\n{content2}"
    );

    // AC4, AC5, AC6: directory target warns once, exits 0, and emits no `trace: built-in:`.
    let dir_target = tempdir().unwrap();
    let dir_out = run_libra_isolated_trace(
        &["--version"],
        dir_target.path(),
        home.path(),
        &[("LIBRA_TRACE", dir_target.path().to_str().unwrap())],
    );
    assert_eq!(dir_out.status.code(), Some(0));
    let dir_stderr = String::from_utf8_lossy(&dir_out.stderr);
    assert!(
        dir_stderr.contains("warning: LIBRA_TRACE disabled: cannot open trace target"),
        "expected fixed warning on directory target, got: {dir_stderr}"
    );
    assert!(
        !dir_stderr.contains("trace: built-in:"),
        "directory target must not emit built-in trace: {dir_stderr}"
    );

    // AC7 & AC8: LIBRA_TRACE=1 and unset LIBRA_TRACE create no files in an empty dir.
    let empty_l1 = tempdir().unwrap();
    let out_l1 = run_libra_isolated_trace(
        &["--version"],
        empty_l1.path(),
        home.path(),
        &[("LIBRA_TRACE", "1")],
    );
    assert_eq!(out_l1.status.code(), Some(0));
    assert_eq!(dir_entry_count(empty_l1.path()), 0);

    let empty_unset = tempdir().unwrap();
    let out_unset = run_libra_isolated_trace(&["--version"], empty_unset.path(), home.path(), &[]);
    assert_eq!(out_unset.status.code(), Some(0));
    assert_eq!(dir_entry_count(empty_unset.path()), 0);
}

#[test]
fn trace_fd_card() {
    use libra::utils::trace::{FdClassification, classify_fd};

    // AC6 & AC7: pure classifier checks run on all platforms.
    assert_eq!(classify_fd("3", false), FdClassification::Unsupported);
    assert_eq!(classify_fd("3", true), FdClassification::Fd(3));
    assert_eq!(classify_fd("1024", true), FdClassification::OutOfRange);
    assert_eq!(classify_fd("1024", false), FdClassification::Unsupported);

    // AC3, AC4, AC5: out-of-range fd warns, exits 0, emits no `trace: built-in:`.
    let work = tempdir().unwrap();
    let home = tempdir().unwrap();
    let oor = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "1024")],
    );
    assert_eq!(oor.status.code(), Some(0));
    let oor_stderr = String::from_utf8_lossy(&oor.stderr);
    let expected = if cfg!(unix) {
        "warning: LIBRA_TRACE disabled: fd out of range"
    } else {
        "warning: LIBRA_TRACE disabled: fd unsupported on this platform"
    };
    assert!(
        oor_stderr.contains(expected),
        "expected {expected}, got: {oor_stderr}"
    );
    assert!(
        !oor_stderr.contains("trace: built-in:"),
        "out-of-range fd must not emit built-in trace: {oor_stderr}"
    );

    // AC1 & AC2 (Unix): inherited pipe fd receives `^trace: built-in: ` and
    // remains open for the parent to write one more byte after child exit.
    #[cfg(unix)]
    {
        use std::{
            io::Read,
            os::unix::{
                io::{FromRawFd, RawFd},
                process::CommandExt,
            },
        };

        let mut fds: [RawFd; 2] = [-1, -1];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        let read_fd = fds[0];
        let write_fd = fds[1];
        // Set FD_CLOEXEC on both in parent to prevent accidental leaks to other threads.
        assert_eq!(
            unsafe { libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
        assert_eq!(
            unsafe { libc::fcntl(write_fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );

        // Pick a valid fd number in 3..=1023 for the child.
        let child_fd: RawFd = if (3..=1023).contains(&write_fd) {
            write_fd
        } else {
            9
        };

        let config_home = home.path().join(".config");
        let global_db = home.path().join(".libra").join("config.db");
        let system_db = home.path().join(".libra").join("system-config.db");
        std::fs::create_dir_all(&config_home).unwrap();

        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(["--version"])
            .current_dir(work.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1")
            .env("LIBRA_TRACE", child_fd.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        unsafe {
            cmd.pre_exec(move || {
                if child_fd == write_fd {
                    if libc::fcntl(write_fd, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(write_fd, child_fd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let output = cmd.output().expect("run libra with inherited trace fd");
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // AC2: parent writes one more byte to the same pipe write end after child exits.
        let sentinel = b"Z";
        let written = unsafe {
            libc::write(
                write_fd,
                sentinel.as_ptr().cast::<libc::c_void>(),
                sentinel.len(),
            )
        };
        assert_eq!(written, 1, "parent write after child exit must succeed");

        unsafe {
            libc::close(write_fd);
        }

        let mut reader = unsafe { std::fs::File::from_raw_fd(read_fd) };
        let mut received = String::new();
        reader.read_to_string(&mut received).unwrap();

        assert!(
            received
                .lines()
                .any(|line| line.starts_with("trace: built-in: ")),
            "expected built-in trace line on pipe fd, got: {received:?}"
        );
        assert!(
            received.ends_with('Z'),
            "expected parent sentinel byte on pipe fd, got: {received:?}"
        );
    }
}

#[test]
fn git_trace_card() {
    let home = tempdir().unwrap();
    let level1_re = regex::Regex::new(r"(?m)^trace: built-in: [A-Za-z]").unwrap();
    let level2_re =
        regex::Regex::new(r"(?m)^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T").unwrap();

    // AC1 & AC2: GIT_TRACE=<abs-path> (with LIBRA_TRACE unset) creates regular file
    // containing a `^trace: built-in: ` line.
    let trace_dir = tempdir().unwrap();
    let trace_file = trace_dir.path().join("git-trace.out");
    let trace_file_str = trace_file.to_str().unwrap();
    let file_out = run_libra_isolated_trace(
        &["--version"],
        trace_dir.path(),
        home.path(),
        &[("GIT_TRACE", trace_file_str)],
    );
    assert_eq!(file_out.status.code(), Some(0));
    assert!(trace_file.is_file());
    let file_content = std::fs::read_to_string(&trace_file).unwrap();
    assert!(
        file_content
            .lines()
            .any(|l| l.starts_with("trace: built-in: ")),
        "expected built-in trace line in GIT_TRACE file, got: {file_content}"
    );
    assert!(!file_content.contains("not-changed"));

    // AC3: GIT_TRACE=1 writes level-1 line to stderr.
    let l1 = run_libra_isolated_trace(
        &["--version"],
        trace_dir.path(),
        home.path(),
        &[("GIT_TRACE", "1")],
    );
    assert_eq!(l1.status.code(), Some(0));
    let l1_stderr = String::from_utf8_lossy(&l1.stderr);
    assert!(
        level1_re.is_match(&l1_stderr),
        "expected level-1 GIT_TRACE line, got: {l1_stderr}"
    );

    // AC4: GIT_TRACE=2 writes level-2 timestamped line to stderr.
    let l2 = run_libra_isolated_trace(
        &["--version"],
        trace_dir.path(),
        home.path(),
        &[("GIT_TRACE", "2")],
    );
    assert_eq!(l2.status.code(), Some(0));
    let l2_stderr = String::from_utf8_lossy(&l2.stderr);
    assert!(
        level2_re.is_match(&l2_stderr),
        "expected level-2 GIT_TRACE line, got: {l2_stderr}"
    );

    // AC5..AC8: GIT_TRACE=0 and GIT_TRACE=false emit no trace and create no files.
    for off_val in ["0", "false"] {
        let empty_work = tempdir().unwrap();
        let off = run_libra_isolated_trace(
            &["--version"],
            empty_work.path(),
            home.path(),
            &[("GIT_TRACE", off_val)],
        );
        assert_eq!(off.status.code(), Some(0));
        let stderr = String::from_utf8_lossy(&off.stderr);
        assert!(
            !stderr.contains("trace:"),
            "GIT_TRACE={off_val} emitted trace: {stderr}"
        );
        assert_eq!(
            dir_entry_count(empty_work.path()),
            0,
            "GIT_TRACE={off_val} created files in empty dir"
        );
    }
}

#[test]
fn trace_precedence_card() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let level2_re =
        regex::Regex::new(r"(?m)^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T").unwrap();

    // AC1, AC2, AC3: LIBRA_TRACE=1 overrides GIT_TRACE=<abs-path>.
    let unused_path_1 = work.path().join("ignored-by-l1.out");
    let out1 = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[
            ("LIBRA_TRACE", "1"),
            ("GIT_TRACE", unused_path_1.to_str().unwrap()),
        ],
    );
    assert_eq!(out1.status.code(), Some(0));
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        stderr1.contains("trace: built-in: version"),
        "expected version trace line: {stderr1}"
    );
    assert!(
        stderr1.contains("trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE"),
        "expected precedence line: {stderr1}"
    );
    assert!(
        !unused_path_1.exists(),
        "GIT_TRACE target file must not be created when LIBRA_TRACE=1 overrides it"
    );

    // AC4: LIBRA_TRACE=0 overrides GIT_TRACE=1 -> no `trace:` on stderr.
    let out4 = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "0"), ("GIT_TRACE", "1")],
    );
    assert_eq!(out4.status.code(), Some(0));
    let stderr4 = String::from_utf8_lossy(&out4.stderr);
    assert!(
        !stderr4.contains("trace:"),
        "LIBRA_TRACE=0 must suppress GIT_TRACE=1: {stderr4}"
    );

    // AC5: LIBRA_TRACE=0 overrides GIT_TRACE=<abs-path> -> path does not exist.
    let unused_path_0 = work.path().join("ignored-by-l0.out");
    let out5 = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[
            ("LIBRA_TRACE", "0"),
            ("GIT_TRACE", unused_path_0.to_str().unwrap()),
        ],
    );
    assert_eq!(out5.status.code(), Some(0));
    let stderr5 = String::from_utf8_lossy(&out5.stderr);
    assert!(!stderr5.contains("trace:"));
    assert!(
        !unused_path_0.exists(),
        "GIT_TRACE target file must not be created when LIBRA_TRACE=0 overrides it"
    );

    // AC6: LIBRA_TRACE=2 overrides GIT_TRACE=1 -> level-2 timestamped line.
    let out6 = run_libra_isolated_trace(
        &["--version"],
        work.path(),
        home.path(),
        &[("LIBRA_TRACE", "2"), ("GIT_TRACE", "1")],
    );
    assert_eq!(out6.status.code(), Some(0));
    let stderr6 = String::from_utf8_lossy(&out6.stderr);
    assert!(
        level2_re.is_match(&stderr6),
        "expected level-2 timestamped trace line: {stderr6}"
    );
    assert!(
        stderr6.contains("trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE"),
        "expected precedence line: {stderr6}"
    );
}
