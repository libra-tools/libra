//! Issue #1046 (`I1046-04` / `PLM-13`): Dual-track MIDX layout adapter tests
//! for TC-3074 (`fsck --progress`) and TC-3075 (`fsck --no-progress`).
//!
//! **Layer:** L1 — deterministic, self-contained in `/mnt/data/libra` (uses
//! `/usr/bin/git` or `LIBRA_FIXED_GIT` for the Git control track and
//! `env!("CARGO_BIN_EXE_libra")` bound by SHA-256 for the Libra track).
//!
//! Covers all 5 acceptance criteria of `I1046-04`:
//! - `i1046_git_track_tc3074`: Git control track verifies `fsck --progress`
//!   emits both MIDX verification progress lines on stderr.
//! - `i1046_git_track_tc3075`: Git control track verifies `fsck --no-progress`
//!   suppresses both MIDX verification progress lines.
//! - `i1046_libra_track_tc3074`: Libra track builds two distinct packs (one
//!   v1 `.idx` and one v2 `.idx`) + MIDX with the freshly compiled
//!   `CARGO_BIN_EXE_libra`, binds `LIBRA_BIN=` and `LIBRA_SHA256=` receipts,
//!   and asserts `TC-3074 PASS`.
//! - `i1046_libra_track_tc3075`: Libra track verifies `--no-progress`
//!   suppression with `LIBRA_BIN=` and `LIBRA_SHA256=` receipts and asserts
//!   `TC-3075 PASS`.
//! - `i1046_adapter_rejects_forged_result`: Negative control proving a forged
//!   stub binary that exits 0 and prints both progress lines is rejected before
//!   any `TC-3074 PASS` or `TC-3075 PASS` line is emitted.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use sha2::{Digest, Sha256};

const MIDX_PROGRESS_OID_LINE: &str = "Verifying OID order in multi-pack-index";
const MIDX_PROGRESS_OFFSET_LINE: &str = "Verifying object offsets";
const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MidxTcCase {
    Tc3074Progress,
    Tc3075NoProgress,
}

impl MidxTcCase {
    fn pass_label(self) -> &'static str {
        match self {
            Self::Tc3074Progress => "TC-3074 PASS",
            Self::Tc3075NoProgress => "TC-3075 PASS",
        }
    }

    fn fsck_flag(self) -> &'static str {
        match self {
            Self::Tc3074Progress => "--progress",
            Self::Tc3075NoProgress => "--no-progress",
        }
    }
}

#[derive(Debug)]
struct AdapterReport {
    receipt_lines: Vec<String>,
    fsck_stderr: String,
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|err| format!("failed to read '{}': {err}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(hex::encode(digest))
}

fn resolve_git_control_binary() -> PathBuf {
    if let Ok(fixed) = std::env::var("LIBRA_FIXED_GIT") {
        let p = PathBuf::from(fixed);
        if p.is_file() {
            return p;
        }
    }
    #[cfg(windows)]
    {
        if Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return PathBuf::from("git");
        }
    }
    let system_git = PathBuf::from("/usr/bin/git");
    assert!(
        system_git.is_file(),
        "Git control track requires LIBRA_FIXED_GIT or /usr/bin/git"
    );
    system_git
}

fn run_bin(bin: &Path, args: &[&str], cwd: &Path) -> Result<Output, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", DEV_NULL);
    cmd.output()
        .map_err(|err| format!("failed to spawn '{}' {:?}: {err}", bin.display(), args))
}

fn run_bin_with_stdin(
    bin: &Path,
    args: &[&str],
    cwd: &Path,
    stdin_data: &str,
) -> Result<Output, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", DEV_NULL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn '{}' {:?}: {err}", bin.display(), args))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_data.as_bytes())
            .map_err(|err| format!("failed to write stdin to '{}': {err}", bin.display()))?;
    }
    child
        .wait_with_output()
        .map_err(|err| format!("failed to wait for '{}': {err}", bin.display()))
}

fn require_ok(out: &Output, label: &str) -> Result<(), String> {
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "{label} failed with status {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

fn run_git_control_track(case: MidxTcCase) -> Result<AdapterReport, String> {
    let git_bin = resolve_git_control_binary();
    let repo = tempfile::TempDir::new().map_err(|err| format!("tempdir: {err}"))?;
    let p = repo.path();

    require_ok(
        &run_bin(&git_bin, &["init", "-q", "-b", "main"], p)?,
        "git init",
    )?;
    require_ok(
        &run_bin(&git_bin, &["config", "user.name", "Test User"], p)?,
        "git config user.name",
    )?;
    require_ok(
        &run_bin(&git_bin, &["config", "user.email", "test@example.com"], p)?,
        "git config user.email",
    )?;

    // Pack 1 (v1 index)
    fs::write(p.join("first.txt"), "alpha pack one\n")
        .map_err(|err| format!("write first.txt: {err}"))?;
    require_ok(
        &run_bin(&git_bin, &["add", "first.txt"], p)?,
        "git add first",
    )?;
    require_ok(
        &run_bin(&git_bin, &["commit", "-q", "-m", "commit one"], p)?,
        "git commit one",
    )?;
    let list_one = run_bin(&git_bin, &["rev-list", "--objects", "HEAD"], p)?;
    require_ok(&list_one, "git rev-list one")?;
    let oids_one: String = String::from_utf8_lossy(&list_one.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(|oid| format!("{oid}\n"))
        .collect();
    require_ok(
        &run_bin_with_stdin(
            &git_bin,
            &[
                "pack-objects",
                "--index-version=1",
                ".git/objects/pack/pack",
            ],
            p,
            &oids_one,
        )?,
        "git pack-objects v1",
    )?;

    // Pack 2 (v2 index)
    fs::write(p.join("second.txt"), "beta pack two\n")
        .map_err(|err| format!("write second.txt: {err}"))?;
    require_ok(
        &run_bin(&git_bin, &["add", "second.txt"], p)?,
        "git add second",
    )?;
    require_ok(
        &run_bin(&git_bin, &["commit", "-q", "-m", "commit two"], p)?,
        "git commit two",
    )?;
    let list_two = run_bin(&git_bin, &["rev-list", "--objects", "HEAD~1..HEAD"], p)?;
    require_ok(&list_two, "git rev-list two")?;
    let oids_two: String = String::from_utf8_lossy(&list_two.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(|oid| format!("{oid}\n"))
        .collect();
    require_ok(
        &run_bin_with_stdin(
            &git_bin,
            &[
                "pack-objects",
                "--index-version=2",
                ".git/objects/pack/pack",
            ],
            p,
            &oids_two,
        )?,
        "git pack-objects v2",
    )?;

    require_ok(
        &run_bin(&git_bin, &["multi-pack-index", "write"], p)?,
        "git multi-pack-index write",
    )?;

    let fsck = run_bin(&git_bin, &["fsck", case.fsck_flag()], p)?;
    require_ok(&fsck, "git fsck")?;
    let stderr = String::from_utf8_lossy(&fsck.stderr).into_owned();
    verify_midx_progress_contract(case, &stderr)?;

    Ok(AdapterReport {
        receipt_lines: vec![
            format!("GIT_BIN={}", git_bin.display()),
            case.pass_label().to_string(),
        ],
        fsck_stderr: stderr,
    })
}

/// Dual-track Libra adapter (`I1046-04`):
/// 1. Verifies `libra_bin` exists, is non-empty, matches `expected_sha256`,
///    and reports a genuine `libra` version banner.
/// 2. Creates a fresh Libra repo, produces two distinct packs (one v1 `.idx`,
///    one v2 `.idx`) via `pack-objects`, verifies both real index formats on
///    disk, writes a real `multi-pack-index`, and runs `fsck --progress` or
///    `fsck --no-progress`.
/// 3. Emits `LIBRA_BIN=`, `LIBRA_SHA256=`, and exactly one PASS label ONLY
///    after every binary-receipt, artifact, and progress assertion succeeds.
fn run_libra_midx_layout_adapter(
    libra_bin: &Path,
    expected_sha256: &str,
    case: MidxTcCase,
) -> Result<AdapterReport, String> {
    if libra_bin.as_os_str().is_empty() || !libra_bin.is_file() {
        return Err(format!(
            "adapter rejected missing or non-file LIBRA_BIN '{}'",
            libra_bin.display()
        ));
    }
    let canonical_bin = fs::canonicalize(libra_bin).map_err(|err| {
        format!(
            "adapter failed to canonicalize LIBRA_BIN '{}': {err}",
            libra_bin.display()
        )
    })?;
    let actual_sha256 = sha256_file_hex(&canonical_bin)?;
    if actual_sha256 != expected_sha256 {
        return Err(format!(
            "adapter rejected LIBRA_BIN '{}': SHA-256 mismatch (expected {expected_sha256}, got {actual_sha256})",
            canonical_bin.display()
        ));
    }

    let probe = super::gc14::Gc14TestEnv::new().map_err(|err| format!("version probe: {err}"))?;
    let mut version = Command::new(&canonical_bin);
    probe.apply_isolated_env(&mut version);
    let version_out = version
        .current_dir(&probe.probe_cwd)
        .arg("--version")
        .output()
        .map_err(|err| {
            format!(
                "failed to run '{}' --version: {err}",
                canonical_bin.display()
            )
        })?;
    require_ok(&version_out, "libra --version")?;
    let version_str = String::from_utf8_lossy(&version_out.stdout);
    if !version_str.to_ascii_lowercase().contains("libra") {
        return Err(format!(
            "adapter rejected LIBRA_BIN '{}': unexpected --version output '{}'",
            canonical_bin.display(),
            version_str.trim()
        ));
    }

    let temp = tempfile::TempDir::new().map_err(|err| format!("tempdir: {err}"))?;
    let home = temp.path().join("home");
    let repo_dir = temp.path().join("repo");
    fs::create_dir_all(&home).map_err(|err| format!("mkdir home: {err}"))?;
    fs::create_dir_all(&repo_dir).map_err(|err| format!("mkdir repo: {err}"))?;
    let p = repo_dir.as_path();
    let run_libra_isolated = |args: &[&str]| -> Result<Output, String> {
        let mut cmd = Command::new(&canonical_bin);
        cmd.args(args)
            .current_dir(p)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env(
                "LIBRA_CONFIG_GLOBAL",
                home.join(".nonexistent-global-config"),
            )
            .env(
                "LIBRA_CONFIG_SYSTEM",
                home.join(".nonexistent-system-config"),
            );
        cmd.output()
            .map_err(|err| format!("failed to run libra {:?}: {err}", args))
    };
    let run_libra_isolated_stdin = |args: &[&str], stdin_data: &str| -> Result<Output, String> {
        let mut cmd = Command::new(&canonical_bin);
        cmd.args(args)
            .current_dir(p)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env(
                "LIBRA_CONFIG_GLOBAL",
                home.join(".nonexistent-global-config"),
            )
            .env(
                "LIBRA_CONFIG_SYSTEM",
                home.join(".nonexistent-system-config"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn libra {:?}: {err}", args))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(stdin_data.as_bytes())
                .map_err(|err| format!("failed to write stdin to libra: {err}"))?;
        }
        child
            .wait_with_output()
            .map_err(|err| format!("failed to wait for libra: {err}"))
    };

    require_ok(
        &run_libra_isolated(&["init", "--vault", "false"])?,
        "libra init",
    )?;
    require_ok(
        &run_libra_isolated(&["config", "user.name", "Test User"])?,
        "libra config user.name",
    )?;
    require_ok(
        &run_libra_isolated(&["config", "user.email", "test@example.com"])?,
        "libra config user.email",
    )?;

    // Pack 1 (v1 index)
    fs::write(p.join("first.txt"), "alpha pack one\n")
        .map_err(|err| format!("write first.txt: {err}"))?;
    require_ok(
        &run_libra_isolated(&["add", "first.txt"])?,
        "libra add first",
    )?;
    require_ok(
        &run_libra_isolated(&["commit", "-m", "commit one", "--no-verify"])?,
        "libra commit one",
    )?;
    let list_one = run_libra_isolated(&["rev-list", "--objects", "HEAD"])?;
    require_ok(&list_one, "libra rev-list one")?;
    let oids_one: String = String::from_utf8_lossy(&list_one.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(|oid| format!("{oid}\n"))
        .collect();
    if oids_one.is_empty() {
        return Err("adapter expected non-empty object list for pack one".to_string());
    }
    require_ok(
        &run_libra_isolated_stdin(&["pack-objects", "--index-version=1"], &oids_one)?,
        "libra pack-objects --index-version=1",
    )?;

    // Pack 2 (v2 index)
    fs::write(p.join("second.txt"), "beta pack two\n")
        .map_err(|err| format!("write second.txt: {err}"))?;
    require_ok(
        &run_libra_isolated(&["add", "second.txt"])?,
        "libra add second",
    )?;
    require_ok(
        &run_libra_isolated(&["commit", "-m", "commit two", "--no-verify"])?,
        "libra commit two",
    )?;
    let list_two = run_libra_isolated(&["rev-list", "--objects", "HEAD~1..HEAD"])?;
    require_ok(&list_two, "libra rev-list two")?;
    let oids_two: String = String::from_utf8_lossy(&list_two.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(|oid| format!("{oid}\n"))
        .collect();
    if oids_two.is_empty() {
        return Err("adapter expected non-empty object list for pack two".to_string());
    }
    require_ok(
        &run_libra_isolated_stdin(&["pack-objects", "--index-version=2"], &oids_two)?,
        "libra pack-objects --index-version=2",
    )?;

    // Confirm both real v1 and v2 pack index files were actually produced on disk.
    let pack_dir = p.join(".libra/objects/pack");
    let idx_files: Vec<PathBuf> = fs::read_dir(&pack_dir)
        .map_err(|err| format!("read pack dir '{}': {err}", pack_dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("idx"))
        .collect();
    if idx_files.len() != 2 {
        return Err(format!(
            "adapter expected 2 pack .idx files (v1 + v2), found {}",
            idx_files.len()
        ));
    }
    let has_v1 = idx_files.iter().any(|idx| {
        fs::read(idx)
            .map(|b| !b.starts_with(&[0xff, b't', b'O', b'c']))
            .unwrap_or(false)
    });
    let has_v2 = idx_files.iter().any(|idx| {
        fs::read(idx)
            .map(|b| b.starts_with(&[0xff, b't', b'O', b'c']))
            .unwrap_or(false)
    });
    if !(has_v1 && has_v2) {
        return Err("adapter expected both v1 and v2 pack .idx files on disk".to_string());
    }

    require_ok(
        &run_libra_isolated(&["multi-pack-index", "write"])?,
        "libra multi-pack-index write",
    )?;
    let midx_path = pack_dir.join("multi-pack-index");
    let midx_bytes = fs::read(&midx_path)
        .map_err(|err| format!("read MIDX '{}': {err}", midx_path.display()))?;
    if !midx_bytes.starts_with(b"MIDX") {
        return Err("adapter found invalid multi-pack-index header".to_string());
    }

    let fsck = run_libra_isolated(&["fsck", case.fsck_flag()])?;
    require_ok(&fsck, "libra fsck")?;
    let stderr = String::from_utf8_lossy(&fsck.stderr).into_owned();
    verify_midx_progress_contract(case, &stderr)?;

    Ok(AdapterReport {
        receipt_lines: vec![
            format!("LIBRA_BIN={}", canonical_bin.display()),
            format!("LIBRA_SHA256={actual_sha256}"),
            case.pass_label().to_string(),
        ],
        fsck_stderr: stderr,
    })
}

fn verify_midx_progress_contract(case: MidxTcCase, stderr: &str) -> Result<(), String> {
    let has_oid = stderr.contains(MIDX_PROGRESS_OID_LINE);
    let has_offset = stderr.contains(MIDX_PROGRESS_OFFSET_LINE);
    match case {
        MidxTcCase::Tc3074Progress => {
            if !has_oid || !has_offset {
                return Err(format!(
                    "TC-3074 requires both MIDX progress lines on stderr (oid={has_oid}, offset={has_offset}), got:\n{stderr}"
                ));
            }
        }
        MidxTcCase::Tc3075NoProgress => {
            if has_oid || has_offset {
                return Err(format!(
                    "TC-3075 requires both MIDX progress lines hidden on stderr (oid={has_oid}, offset={has_offset}), got:\n{stderr}"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn i1046_git_track_tc3074() {
    let report = run_git_control_track(MidxTcCase::Tc3074Progress)
        .expect("Git control track TC-3074 must pass");
    assert!(
        report.fsck_stderr.contains(MIDX_PROGRESS_OID_LINE),
        "Git stderr missing OID progress line: {}",
        report.fsck_stderr
    );
    assert!(
        report.fsck_stderr.contains(MIDX_PROGRESS_OFFSET_LINE),
        "Git stderr missing object-offset progress line: {}",
        report.fsck_stderr
    );
    assert_eq!(
        report
            .receipt_lines
            .iter()
            .filter(|line| line.as_str() == "TC-3074 PASS")
            .count(),
        1
    );
}

#[test]
fn i1046_git_track_tc3075() {
    let report = run_git_control_track(MidxTcCase::Tc3075NoProgress)
        .expect("Git control track TC-3075 must pass");
    assert!(!report.fsck_stderr.contains(MIDX_PROGRESS_OID_LINE));
    assert!(!report.fsck_stderr.contains(MIDX_PROGRESS_OFFSET_LINE));
    assert_eq!(
        report
            .receipt_lines
            .iter()
            .filter(|line| line.as_str() == "TC-3075 PASS")
            .count(),
        1
    );
}

#[test]
fn i1046_libra_track_tc3074() {
    let bin = fs::canonicalize(Path::new(env!("CARGO_BIN_EXE_libra")))
        .expect("canonicalize CARGO_BIN_EXE_libra");
    let expected_sha256 = sha256_file_hex(&bin).expect("compute SHA-256 of CARGO_BIN_EXE_libra");

    let report = run_libra_midx_layout_adapter(&bin, &expected_sha256, MidxTcCase::Tc3074Progress)
        .expect("Libra track TC-3074 must pass");

    assert!(
        report
            .receipt_lines
            .contains(&format!("LIBRA_BIN={}", bin.display())),
        "receipt must bind LIBRA_BIN, got: {:?}",
        report.receipt_lines
    );
    assert!(
        report
            .receipt_lines
            .contains(&format!("LIBRA_SHA256={expected_sha256}")),
        "receipt must bind LIBRA_SHA256, got: {:?}",
        report.receipt_lines
    );
    assert_eq!(
        report
            .receipt_lines
            .iter()
            .filter(|line| line.as_str() == "TC-3074 PASS")
            .count(),
        1,
        "receipt must emit exactly one TC-3074 PASS line, got: {:?}",
        report.receipt_lines
    );
}

#[test]
fn i1046_libra_track_tc3075() {
    let bin = fs::canonicalize(Path::new(env!("CARGO_BIN_EXE_libra")))
        .expect("canonicalize CARGO_BIN_EXE_libra");
    let expected_sha256 = sha256_file_hex(&bin).expect("compute SHA-256 of CARGO_BIN_EXE_libra");

    let report =
        run_libra_midx_layout_adapter(&bin, &expected_sha256, MidxTcCase::Tc3075NoProgress)
            .expect("Libra track TC-3075 must pass");

    assert!(
        report
            .receipt_lines
            .contains(&format!("LIBRA_BIN={}", bin.display())),
        "receipt must bind LIBRA_BIN, got: {:?}",
        report.receipt_lines
    );
    assert!(
        report
            .receipt_lines
            .contains(&format!("LIBRA_SHA256={expected_sha256}")),
        "receipt must bind LIBRA_SHA256, got: {:?}",
        report.receipt_lines
    );
    assert_eq!(
        report
            .receipt_lines
            .iter()
            .filter(|line| line.as_str() == "TC-3075 PASS")
            .count(),
        1,
        "receipt must emit exactly one TC-3075 PASS line, got: {:?}",
        report.receipt_lines
    );
}

#[test]
fn i1046_adapter_rejects_forged_result() {
    let real_bin = fs::canonicalize(Path::new(env!("CARGO_BIN_EXE_libra")))
        .expect("canonicalize CARGO_BIN_EXE_libra");
    let expected_sha256 =
        sha256_file_hex(&real_bin).expect("compute SHA-256 of CARGO_BIN_EXE_libra");

    // Create a forged stub executable that always exits 0 and prints both MIDX
    // progress lines to stderr.
    let stub_dir = tempfile::TempDir::new().expect("stub tempdir");
    let stub_path = stub_dir.path().join("forged-libra");
    fs::write(
        &stub_path,
        "#!/bin/sh\necho 'libra 0.0.0-forged'\necho 'Verifying OID order in multi-pack-index: 100% (1/1), done.' >&2\necho 'Verifying object offsets: 100% (1/1), done.' >&2\nexit 0\n",
    )
    .expect("write forged stub");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub_path, fs::Permissions::from_mode(0o755))
            .expect("chmod +x forged stub");
    }

    // 1) Forged stub rejected on SHA-256 mismatch before any PASS label.
    for case in [MidxTcCase::Tc3074Progress, MidxTcCase::Tc3075NoProgress] {
        let err = run_libra_midx_layout_adapter(&stub_path, &expected_sha256, case)
            .expect_err("forged stub must be rejected by SHA-256 receipt check");
        assert!(
            !err.contains("TC-3074 PASS") && !err.contains("TC-3075 PASS"),
            "rejection error must not contain any PASS label: {err}"
        );
        assert!(
            err.contains("SHA-256 mismatch"),
            "expected SHA-256 mismatch rejection, got: {err}"
        );
    }

    // 2) Even if someone supplied the stub's own SHA-256, the adapter still
    // rejects it because no real v1+v2 pack indexes or MIDX were created on disk.
    let stub_sha256 = sha256_file_hex(&stub_path).expect("hash stub");
    let err = run_libra_midx_layout_adapter(&stub_path, &stub_sha256, MidxTcCase::Tc3074Progress)
        .expect_err("forged stub must fail artifact verification even with self-hash");
    assert!(
        !err.contains("TC-3074 PASS") && !err.contains("TC-3075 PASS"),
        "artifact rejection must not contain any PASS label: {err}"
    );
}
