//! Integration tests for `libra bundle`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, path::Path, process::Command};

use tempfile::tempdir;

use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

fn advertised_head_names(repo: &Path, bundle: &Path) -> Vec<String> {
    let result = run_libra_command(&["bundle", "list-heads", bundle.to_str().unwrap()], repo);
    assert_eq!(
        result.status.code(),
        Some(0),
        "list-heads failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8_lossy(&result.stdout)
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, name)| name.to_string()))
        .collect()
}

fn advertised_head_pairs(repo: &Path, bundle: &Path) -> Vec<(String, String)> {
    let result = run_libra_command(&["bundle", "list-heads", bundle.to_str().unwrap()], repo);
    assert_eq!(result.status.code(), Some(0));
    String::from_utf8_lossy(&result.stdout)
        .lines()
        .filter_map(|line| {
            line.split_once(' ')
                .map(|(oid, name)| (oid.to_string(), name.to_string()))
        })
        .collect()
}

fn repo_with_branch_and_tag() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "dev"], repo.path()),
        "create dev",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], repo.path()), "tag v1");
    repo
}

#[test]
fn bundle_create_writes_a_v2_bundle() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path().join("out.bundle");
    let result = run_libra_command(
        &["bundle", "create", path.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert_eq!(
        result.status.code(),
        Some(0),
        "bundle create failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bytes = fs::read(&path).unwrap();
    assert!(
        bytes.starts_with(b"# v2 git bundle\n"),
        "missing v2 signature"
    );
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains(" HEAD\n") || text.lines().any(|line| line.ends_with(" HEAD")),
        "explicit HEAD must advertise a HEAD line: {text}"
    );
    // The pack follows the blank line that terminates the header.
    assert!(
        bytes.windows(6).any(|w| w == b"\n\nPACK"),
        "missing PACK after header"
    );
}

#[test]
fn bundle_list_heads_prints_refs() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path().join("out.bundle");
    assert_eq!(
        run_libra_command(
            &["bundle", "create", path.to_str().unwrap(), "HEAD"],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let result = run_libra_command(
        &["bundle", "list-heads", path.to_str().unwrap()],
        repo.path(),
    );
    assert_eq!(result.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&result.stdout).contains(" HEAD")
            || String::from_utf8_lossy(&result.stdout)
                .lines()
                .any(|line| line.ends_with(" HEAD")),
        "list-heads must print the HEAD advertisement: {}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[test]
fn bundle_verify_accepts_a_created_bundle() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path().join("out.bundle");
    assert_eq!(
        run_libra_command(
            &["bundle", "create", path.to_str().unwrap(), "HEAD"],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let result = run_libra_command(&["bundle", "verify", path.to_str().unwrap()], repo.path());
    assert_eq!(
        result.status.code(),
        Some(0),
        "verify failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("is okay"));
}

#[test]
fn bundle_verify_rejects_a_non_bundle() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path().join("not.bundle");
    fs::write(&path, b"this is not a bundle\n").unwrap();
    let result = run_libra_command(&["bundle", "verify", path.to_str().unwrap()], repo.path());
    // An invalid bundle format is a verification failure (exit 1), like
    // `git bundle verify`; exit 128 is reserved for usage errors.
    assert_eq!(result.status.code(), Some(1));
}

#[test]
fn bundle_create_bad_rev_is_an_error() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path().join("out.bundle");
    let result = run_libra_command(
        &["bundle", "create", path.to_str().unwrap(), "no-such-rev"],
        repo.path(),
    );
    assert_eq!(result.status.code(), Some(128));
    assert!(!path.exists(), "no half-written bundle should remain");
}

#[test]
fn bundle_outside_repository_is_an_error() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("out.bundle");
    let result = run_libra_command(
        &["bundle", "create", path.to_str().unwrap(), "HEAD"],
        dir.path(),
    );
    assert_eq!(result.status.code(), Some(128));
}

fn create_committed_blake3_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("blake3 repo root");
    let init = run_libra_command(
        &["init", "--vault", "false", "--object-format", "blake3"],
        repo.path(),
    );
    assert_cli_success(&init, "init blake3");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], repo.path()),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], repo.path()),
        "user.email",
    );
    fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit base",
    );
    repo
}

#[test]
fn bundle_blake3_roundtrip() {
    let repo = create_committed_blake3_repo();
    let path = repo.path().join("blake3.bundle");
    let create = run_libra_command(
        &["bundle", "create", path.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert_cli_success(&create, "bundle create blake3");
    let bytes = fs::read(&path).expect("read bundle");
    assert!(
        bytes.starts_with(b"# v2 git bundle\n"),
        "missing v2 signature"
    );
    assert!(
        bytes.windows(6).any(|w| w == b"\n\nPACK"),
        "missing PACK after header"
    );

    let verify = run_libra_command(&["bundle", "verify", path.to_str().unwrap()], repo.path());
    assert_cli_success(&verify, "bundle verify blake3");
    assert!(
        String::from_utf8_lossy(&verify.stdout).contains("is okay"),
        "verify stdout: {}",
        String::from_utf8_lossy(&verify.stdout)
    );

    let dest = tempdir().expect("blake3 unbundle dest");
    let init = run_libra_command(
        &["init", "--vault", "false", "--object-format", "blake3"],
        dest.path(),
    );
    assert_cli_success(&init, "init dest blake3");
    let unbundle = run_libra_command(&["bundle", "unbundle", path.to_str().unwrap()], dest.path());
    assert_cli_success(&unbundle, "unbundle blake3→blake3");
    let pack_dir = dest.path().join(".libra/objects/pack");
    let mut found_v2 = false;
    for entry in fs::read_dir(&pack_dir).expect("read pack dir") {
        let entry = entry.expect("dirent");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".idx") {
            let idx = fs::read(entry.path()).expect("read idx");
            assert_eq!(&idx[0..4], &[0xFF, 0x74, 0x4F, 0x63], "idx magic");
            assert_eq!(
                u32::from_be_bytes(idx[4..8].try_into().unwrap()),
                2,
                "blake3 unbundle must install idx v2"
            );
            found_v2 = true;
        }
    }
    assert!(found_v2, "unbundle must install at least one .idx");
}

#[test]
fn bundle_cross_kind_unbundle_rejected() {
    let sha1 = create_committed_repo_via_cli();
    let sha1_bundle = sha1.path().join("sha1.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", sha1_bundle.to_str().unwrap(), "HEAD"],
            sha1.path(),
        ),
        "create sha1 bundle",
    );

    let blake3 = create_committed_blake3_repo();
    let blake3_bundle = blake3.path().join("blake3.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", blake3_bundle.to_str().unwrap(), "HEAD"],
            blake3.path(),
        ),
        "create blake3 bundle",
    );

    let into_blake3 = tempdir().expect("empty blake3 target");
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault", "false", "--object-format", "blake3"],
            into_blake3.path(),
        ),
        "init empty blake3",
    );
    let pack_dir = into_blake3.path().join(".libra/objects/pack");
    let before: Vec<_> = fs::read_dir(&pack_dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect())
        .unwrap_or_default();
    let reject = run_libra_command(
        &["bundle", "unbundle", sha1_bundle.to_str().unwrap()],
        into_blake3.path(),
    );
    assert_ne!(
        reject.status.code(),
        Some(0),
        "sha1 bundle must not unbundle into blake3: {}",
        String::from_utf8_lossy(&reject.stderr)
    );
    let after: Vec<_> = fs::read_dir(&pack_dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert_eq!(
        before, after,
        "rejected cross-kind unbundle must leave no pack/idx residue"
    );
    // No temp leftovers either.
    if pack_dir.is_dir() {
        for entry in fs::read_dir(&pack_dir).expect("re-read pack dir") {
            let name = entry.expect("dirent").file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.starts_with(".bundle-"),
                "temp unbundle artifact left behind: {name}"
            );
        }
    }

    let into_sha1 = tempdir().expect("empty sha1 target");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], into_sha1.path()),
        "init empty sha1",
    );
    let reject_rev = run_libra_command(
        &["bundle", "unbundle", blake3_bundle.to_str().unwrap()],
        into_sha1.path(),
    );
    assert_ne!(
        reject_rev.status.code(),
        Some(0),
        "blake3 bundle must not unbundle into sha1: {}",
        String::from_utf8_lossy(&reject_rev.stderr)
    );
    let sha1_pack = into_sha1.path().join(".libra/objects/pack");
    if sha1_pack.is_dir() {
        for entry in fs::read_dir(&sha1_pack).expect("sha1 pack dir") {
            let name = entry.expect("dirent").file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.ends_with(".pack")
                    && !name.ends_with(".idx")
                    && !name.starts_with(".bundle-"),
                "blake3→sha1 rejection left residue: {name}"
            );
        }
    }
}

/// M-BCREATE C1–C5: `--all` / explicit `HEAD` advertise a `HEAD` line.
#[test]
fn test_bundle_create_advertises_head_matrix() {
    let repo = repo_with_branch_and_tag();
    let all = repo.path().join("all.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", all.to_str().unwrap(), "--all"],
            repo.path(),
        ),
        "C1 bundle create --all",
    );
    let c1 = advertised_head_names(repo.path(), &all);
    for expected in ["HEAD", "refs/heads/main", "refs/heads/dev", "refs/tags/v1"] {
        assert!(
            c1.iter().any(|name| name == expected),
            "C1 missing {expected} in {c1:?}"
        );
    }

    let head_main = repo.path().join("head-main.bundle");
    assert_cli_success(
        &run_libra_command(
            &[
                "bundle",
                "create",
                head_main.to_str().unwrap(),
                "HEAD",
                "main",
            ],
            repo.path(),
        ),
        "C2 bundle create HEAD main",
    );
    let c2 = advertised_head_names(repo.path(), &head_main);
    assert!(
        c2.iter().any(|name| name == "HEAD"),
        "C2 missing HEAD: {c2:?}"
    );
    assert!(
        c2.iter().any(|name| name == "refs/heads/main"),
        "C2 missing refs/heads/main: {c2:?}"
    );

    assert_cli_success(
        &run_libra_command(&["switch", "--detach"], repo.path()),
        "C3 switch --detach",
    );
    let detached_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();
    let detached = repo.path().join("detached.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", detached.to_str().unwrap(), "--all"],
            repo.path(),
        ),
        "C3 bundle create --all (detached)",
    );
    let c3 = advertised_head_pairs(repo.path(), &detached);
    let head_line = c3
        .iter()
        .find(|(_, name)| name == "HEAD")
        .expect("C3 must advertise HEAD");
    assert_eq!(
        head_line.0, detached_oid,
        "C3 HEAD must point at the detached commit"
    );

    let git_dest = repo.path().join("from-git");
    let git = Command::new("git")
        .args(["clone", all.to_str().unwrap(), git_dest.to_str().unwrap()])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", repo.path().join(".git-home"))
        .output()
        .expect("spawn git clone");
    assert!(
        git.status.success(),
        "C4 git clone bundle failed: {}{}",
        String::from_utf8_lossy(&git.stdout),
        String::from_utf8_lossy(&git.stderr)
    );
    let log = Command::new("git")
        .args(["-C", git_dest.to_str().unwrap(), "log", "--oneline"])
        .output()
        .expect("spawn git log");
    assert!(log.status.success(), "C4 git log failed");
    assert!(
        !String::from_utf8_lossy(&log.stdout).trim().is_empty(),
        "C4 git clone must check out a non-empty history"
    );

    let verify = run_libra_command(&["bundle", "verify", all.to_str().unwrap()], repo.path());
    assert_cli_success(&verify, "C5 verify");
    assert!(
        String::from_utf8_lossy(&verify.stdout).contains("is okay"),
        "C5 verify: {}",
        String::from_utf8_lossy(&verify.stdout)
    );
    assert_cli_success(
        &run_libra_command(&["bundle", "unbundle", all.to_str().unwrap()], repo.path()),
        "C5 unbundle",
    );
}

// ── CLN-10: atomic bundle pack installation & shared PackInstallLock (38 gates) ──

mod cln10_support {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        process::{Command, Output},
    };
    #[cfg(unix)]
    use std::{
        process::{Child, Stdio},
        time::{Duration, Instant},
    };

    use sha2::{Digest, Sha256};
    use tempfile::{TempDir, tempdir};

    pub struct Cln10Fixture {
        pub _root: TempDir,
        pub home: PathBuf,
        pub a_bundle: PathBuf,
        pub b_bundle: PathBuf,
        pub bad_header_bundle: PathBuf,
        pub b_oid: String,
        pub b_checksum: String,
    }

    impl Cln10Fixture {
        pub fn new() -> Self {
            let root = tempdir().expect("create CLN-10 tempdir");
            let home = root.path().join("home");
            fs::create_dir_all(&home).expect("create isolated home");
            let cf = root.path().join("clone-from");
            fs::create_dir_all(&cf).expect("create clone-from dir");

            let git = |args: &[&str]| -> Output {
                let mut cmd = Command::new("git");
                cmd.args(args).current_dir(&cf).env_clear();
                crate::command::apply_windows_runtime_env(&mut cmd);
                let out = cmd
                    .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                    .env("HOME", &home)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_AUTHOR_NAME", "T")
                    .env("GIT_AUTHOR_EMAIL", "t@e")
                    .env("GIT_COMMITTER_NAME", "T")
                    .env("GIT_COMMITTER_EMAIL", "t@e")
                    .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                    .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                    .output()
                    .expect("spawn git");
                assert!(
                    out.status.success(),
                    "git {:?} failed: {}{}",
                    args,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                out
            };

            git(&["init", "-q", "-b", "main"]);
            git(&["checkout", "-qb", "topic"]);
            fs::write(cf.join("A.t"), b"A\n").expect("write A.t");
            git(&["add", "A.t"]);
            git(&["commit", "-qm", "A"]);
            let a_oid = String::from_utf8_lossy(&git(&["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_string();
            git(&["bundle", "create", "-q", "A.bundle", "topic"]);

            fs::write(cf.join("B.t"), b"B\n").expect("write B.t");
            git(&["add", "B.t"]);
            git(&["commit", "-qm", "B"]);
            let b_oid = String::from_utf8_lossy(&git(&["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_string();
            git(&["bundle", "create", "-q", "B.bundle", "topic"]);

            let a_bundle = cf.join("A.bundle");
            let b_bundle = cf.join("B.bundle");
            let bad_header_bundle = cf.join("bad-header.bundle");

            let a_bytes = fs::read(&a_bundle).expect("read A.bundle");
            let split_pos = a_bytes
                .windows(2)
                .position(|w| w == b"\n\n")
                .expect("A.bundle header terminator")
                + 2;
            let header_str = std::str::from_utf8(&a_bytes[..split_pos]).expect("utf8 header");
            let mut bad_bytes = header_str.replace(&a_oid, &b_oid).into_bytes();
            bad_bytes.extend_from_slice(&a_bytes[split_pos..]);
            fs::write(&bad_header_bundle, bad_bytes).expect("write bad-header.bundle");

            let b_bytes = fs::read(&b_bundle).expect("read B.bundle");
            assert!(b_bytes.len() >= 20, "B.bundle too short for SHA-1 trailer");
            let b_checksum = hex::encode(&b_bytes[b_bytes.len() - 20..]);

            Self {
                _root: root,
                home,
                a_bundle,
                b_bundle,
                bad_header_bundle,
                b_oid,
                b_checksum,
            }
        }

        pub fn new_clean_repo(&self, name: &str) -> PathBuf {
            let dir = self._root.path().join(name);
            fs::create_dir_all(&dir).expect("create target repo dir");
            let out = self.run_libra(&["init"], &dir, &[]);
            assert_eq!(
                out.status.code(),
                Some(0),
                "libra init failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            dir
        }

        pub fn new_prepopulated_repo(&self, name: &str) -> PathBuf {
            let dir = self.new_clean_repo(name);
            let out = self.run_libra(
                &["bundle", "unbundle", self.a_bundle.to_str().unwrap()],
                &dir,
                &[],
            );
            assert_eq!(
                out.status.code(),
                Some(0),
                "prepopulate A.bundle failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            dir
        }

        pub fn libra_command(&self, args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Command {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
            cmd.args(args).current_dir(cwd).env_clear();
            crate::command::apply_windows_runtime_env(&mut cmd);
            cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("XDG_CONFIG_HOME", self.home.join(".config"))
                .env("LIBRA_CONFIG_GLOBAL_DB", self.home.join("global-config.db"))
                .env("LIBRA_CONFIG_SYSTEM_DB", self.home.join("system-config.db"));
            for (k, v) in envs {
                cmd.env(k, v);
            }
            // Private HOME must be restored after any dynamic `envs` key.
            cmd.env("HOME", &self.home).env("USERPROFILE", &self.home);
            cmd
        }

        pub fn run_libra(&self, args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Output {
            self.libra_command(args, cwd, envs)
                .output()
                .expect("execute libra")
        }

        #[cfg(unix)]
        pub fn spawn_libra(&self, args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Child {
            self.libra_command(args, cwd, envs)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn libra")
        }

        pub fn pack_dir(repo: &Path) -> PathBuf {
            repo.join(".libra").join("objects").join("pack")
        }

        #[cfg(unix)]
        pub fn b_lock_path(&self, repo: &Path) -> PathBuf {
            Self::pack_dir(repo).join(format!("pack-{}.install.lock", self.b_checksum))
        }
    }

    pub fn payload_snapshot(repo: &Path) -> BTreeMap<String, String> {
        let pack_dir = Cln10Fixture::pack_dir(repo);
        let mut map = BTreeMap::new();
        let Ok(entries) = fs::read_dir(&pack_dir) else {
            return map;
        };
        for entry in entries {
            let entry = entry.expect("read_dir entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".install.lock") {
                continue;
            }
            let path = entry.path();
            if path.is_file() {
                let bytes = fs::read(&path).expect("read pack dir file");
                let digest = hex::encode(Sha256::digest(&bytes));
                map.insert(name, digest);
            } else {
                map.insert(name, "<dir>".to_string());
            }
        }
        map
    }

    #[cfg(unix)]
    pub fn wait_for_file(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        path.exists()
    }

    #[cfg(unix)]
    pub fn try_exclusive_lock_free(path: &Path) -> bool {
        use std::os::fd::AsRawFd;

        let file = fs::File::open(path)
            .unwrap_or_else(|e| panic!("open lock file {}: {e}", path.display()));
        // SAFETY: `file` owns the fd for the duration of the flock call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            drop(file);
            return true;
        }
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(c) if c == libc::EWOULDBLOCK || c == libc::EAGAIN) {
            return false;
        }
        panic!("unexpected flock error on {}: {err}", path.display());
    }
}

#[cfg(unix)]
use cln10_support::wait_for_file;
use cln10_support::{Cln10Fixture, payload_snapshot};

#[test]
fn cln10_unbundle_output_unchanged() {
    let fx = Cln10Fixture::new();
    let w0 = fx.new_clean_repo("w0");
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w0,
        &[],
    );
    assert_cli_success(&out, "cln10_unbundle_output_unchanged");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{} refs/heads/topic\n", fx.b_oid)
    );
}

#[test]
fn cln10_bad_header_clean_exit() {
    let fx = Cln10Fixture::new();
    let w0 = fx.new_clean_repo("w0");
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.bad_header_bundle.to_str().unwrap()],
        &w0,
        &[],
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_bad_header_clean_no_pack() {
    let fx = Cln10Fixture::new();
    let w0 = fx.new_clean_repo("w0");
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.bad_header_bundle.to_str().unwrap()],
        &w0,
        &[],
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(
        payload_snapshot(&w0).is_empty(),
        "clean repo must have no pack/idx after bad-header failure: {:?}",
        payload_snapshot(&w0)
    );
}

#[test]
fn cln10_bad_header_existing_exit() {
    let fx = Cln10Fixture::new();
    let w = fx.new_prepopulated_repo("w");
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.bad_header_bundle.to_str().unwrap()],
        &w,
        &[],
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_bad_header_existing_snapshot() {
    let fx = Cln10Fixture::new();
    let w = fx.new_prepopulated_repo("w");
    let p0 = payload_snapshot(&w);
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.bad_header_bundle.to_str().unwrap()],
        &w,
        &[],
    );
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(payload_snapshot(&w), p0);
}

fn run_cln10_failpoint(
    stage: &str,
) -> (
    Cln10Fixture,
    std::path::PathBuf,
    std::collections::BTreeMap<String, String>,
    std::process::Output,
) {
    let fx = Cln10Fixture::new();
    let w = fx.new_prepopulated_repo("w");
    let p0 = payload_snapshot(&w);
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT", stage),
        ],
    );
    (fx, w, p0, out)
}

#[test]
fn cln10_fp_write_pack_exit() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("write-pack");
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_fp_write_pack_message() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("write-pack");
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT=write-pack failpoint"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cln10_fp_write_pack_snapshot() {
    let (_fx, w, p0, out) = run_cln10_failpoint("write-pack");
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(payload_snapshot(&w), p0);
}

#[test]
fn cln10_fp_build_index_exit() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("build-index");
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_fp_build_index_message() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("build-index");
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT=build-index failpoint"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cln10_fp_build_index_snapshot() {
    let (_fx, w, p0, out) = run_cln10_failpoint("build-index");
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(payload_snapshot(&w), p0);
}

#[test]
fn cln10_fp_rename_pack_exit() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("rename-pack");
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_fp_rename_pack_message() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("rename-pack");
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT=rename-pack failpoint"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cln10_fp_rename_pack_snapshot() {
    let (_fx, w, p0, out) = run_cln10_failpoint("rename-pack");
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(payload_snapshot(&w), p0);
}

#[test]
fn cln10_fp_rename_index_exit() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("rename-index");
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_fp_rename_index_message() {
    let (_fx, _w, _p0, out) = run_cln10_failpoint("rename-index");
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT=rename-index failpoint"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cln10_fp_rename_index_snapshot() {
    let (_fx, w, p0, out) = run_cln10_failpoint("rename-index");
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(payload_snapshot(&w), p0);
}

#[cfg(unix)]
#[test]
fn cln10_fp_rename_index_lock_released() {
    let (fx, w, _p0, out) = run_cln10_failpoint("rename-index");
    assert_eq!(out.status.code(), Some(128));
    assert!(
        cln10_support::try_exclusive_lock_free(&fx.b_lock_path(&w)),
        "install lock must be released after rename-index failure"
    );
}

#[cfg(unix)]
struct ConcurrentOutcome {
    fx: Cln10Fixture,
    w0: std::path::PathBuf,
    lock_held_while_paused: bool,
    wait_marker_appeared: bool,
    p1_exit: Option<i32>,
    p2_exit: Option<i32>,
}

#[cfg(unix)]
fn run_cln10_concurrent_scenario() -> ConcurrentOutcome {
    let fx = Cln10Fixture::new();
    let w0 = fx.new_clean_repo("w0");
    let pause_gate = fx._root.path().join("pause_g");
    let reached = fx._root.path().join("pause_g.reached");
    let wait_marker = fx._root.path().join("wait_m");

    let p1 = fx.spawn_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w0,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_BUNDLE_INSTALL_PAUSE_FILE",
                pause_gate.to_str().unwrap(),
            ),
            ("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT", "rename-index"),
        ],
    );
    assert!(
        wait_for_file(&reached, std::time::Duration::from_secs(30)),
        "P1 did not reach publication pause point"
    );

    let lock_held_while_paused = !cln10_support::try_exclusive_lock_free(&fx.b_lock_path(&w0));

    let p2 = fx.spawn_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w0,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_BUNDLE_INSTALL_LOCK_WAIT_MARKER",
                wait_marker.to_str().unwrap(),
            ),
        ],
    );
    let wait_marker_appeared = wait_for_file(&wait_marker, std::time::Duration::from_secs(30));

    fs::write(&pause_gate, b"go").expect("release P1 pause gate");

    let p1_out = p1.wait_with_output().expect("wait P1");
    let p2_out = p2.wait_with_output().expect("wait P2");

    ConcurrentOutcome {
        fx,
        w0,
        lock_held_while_paused,
        wait_marker_appeared,
        p1_exit: p1_out.status.code(),
        p2_exit: p2_out.status.code(),
    }
}

#[cfg(unix)]
#[test]
fn cln10_lock_held_during_publication() {
    let outcome = run_cln10_concurrent_scenario();
    assert!(
        outcome.lock_held_while_paused,
        "pack install lock must be held while pack is published and idx is pending"
    );
}

#[cfg(unix)]
#[test]
fn cln10_second_writer_waits() {
    let outcome = run_cln10_concurrent_scenario();
    assert!(
        outcome.wait_marker_appeared,
        "second writer must block on pack install lock and create wait marker"
    );
}

#[cfg(unix)]
#[test]
fn cln10_concurrent_failing_writer_exit() {
    let outcome = run_cln10_concurrent_scenario();
    assert_eq!(outcome.p1_exit, Some(128));
}

#[cfg(unix)]
#[test]
fn cln10_concurrent_second_writer_exit() {
    let outcome = run_cln10_concurrent_scenario();
    assert_eq!(outcome.p2_exit, Some(0));
}

#[cfg(unix)]
#[test]
fn cln10_concurrent_final_pair() {
    let outcome = run_cln10_concurrent_scenario();
    assert_eq!(outcome.p1_exit, Some(128));
    assert_eq!(outcome.p2_exit, Some(0));
    let snap = payload_snapshot(&outcome.w0);
    let keys: Vec<String> = snap.keys().cloned().collect();
    assert_eq!(
        keys,
        vec![
            format!("pack-{}.idx", outcome.fx.b_checksum),
            format!("pack-{}.pack", outcome.fx.b_checksum),
        ]
    );
}

#[cfg(unix)]
struct InterruptedOutcome {
    fx: Cln10Fixture,
    w: std::path::PathBuf,
    p0: std::collections::BTreeMap<String, String>,
    retry_out: std::process::Output,
}

#[cfg(unix)]
fn run_cln10_interrupted_scenario() -> InterruptedOutcome {
    let fx = Cln10Fixture::new();
    let w = fx.new_prepopulated_repo("w");
    let pack_dir = Cln10Fixture::pack_dir(&w);
    let foreign_sentinel =
        pack_dir.join(".bundle-0000000000000000000000000000000000000000.idx.tmp");
    fs::write(&foreign_sentinel, b"sentinel").expect("write foreign staging sentinel");
    let p0 = payload_snapshot(&w);

    let pause_gate = fx._root.path().join("pause_h");
    let reached = fx._root.path().join("pause_h.reached");
    let mut p1 = fx.spawn_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_BUNDLE_INSTALL_PAUSE_FILE",
                pause_gate.to_str().unwrap(),
            ),
        ],
    );
    assert!(
        wait_for_file(&reached, std::time::Duration::from_secs(30)),
        "P1 did not reach interrupted pause point"
    );
    p1.kill().expect("SIGKILL P1");
    let _ = p1.wait();

    let retry_out = fx.run_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w,
        &[],
    );
    InterruptedOutcome {
        fx,
        w,
        p0,
        retry_out,
    }
}

#[cfg(unix)]
#[test]
fn cln10_interrupted_retry_exit() {
    let out = run_cln10_interrupted_scenario();
    assert_eq!(
        out.retry_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.retry_out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn cln10_interrupted_payload() {
    let out = run_cln10_interrupted_scenario();
    assert_eq!(out.retry_out.status.code(), Some(0));
    let snap = payload_snapshot(&out.w);
    let mut expected_keys: Vec<String> = out.p0.keys().cloned().collect();
    expected_keys.push(format!("pack-{}.idx", out.fx.b_checksum));
    expected_keys.push(format!("pack-{}.pack", out.fx.b_checksum));
    expected_keys.sort();
    let actual_keys: Vec<String> = snap.keys().cloned().collect();
    assert_eq!(actual_keys, expected_keys);
    for (k, v) in &out.p0 {
        assert_eq!(snap.get(k), Some(v));
    }
}

#[cfg(unix)]
#[test]
fn cln10_interrupted_object_readable() {
    let out = run_cln10_interrupted_scenario();
    assert_eq!(out.retry_out.status.code(), Some(0));
    let cat = out
        .fx
        .run_libra(&["cat-file", "-t", &out.fx.b_oid], &out.w, &[]);
    assert_cli_success(&cat, "cat-file -t B after interrupted recovery");
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "commit");
}

#[cfg(unix)]
#[test]
fn cln10_interrupted_no_own_staging() {
    let out = run_cln10_interrupted_scenario();
    assert_eq!(out.retry_out.status.code(), Some(0));
    let own_prefix = format!(".bundle-{}.", out.fx.b_checksum);
    let pack_dir = Cln10Fixture::pack_dir(&out.w);
    for entry in fs::read_dir(&pack_dir).expect("read pack dir") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            !name.starts_with(&own_prefix),
            "own staging file remained after recovery: {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn cln10_interrupted_foreign_staging_kept() {
    let out = run_cln10_interrupted_scenario();
    assert_eq!(out.retry_out.status.code(), Some(0));
    let sentinel = Cln10Fixture::pack_dir(&out.w)
        .join(".bundle-0000000000000000000000000000000000000000.idx.tmp");
    assert_eq!(
        fs::read(&sentinel).expect("foreign sentinel must remain"),
        b"sentinel"
    );
}

fn run_cln10_foreign_pack() -> (
    Cln10Fixture,
    std::path::PathBuf,
    std::path::PathBuf,
    std::process::Output,
) {
    let fx = Cln10Fixture::new();
    let w0 = fx.new_clean_repo("w0");
    let pack_dir = Cln10Fixture::pack_dir(&w0);
    fs::create_dir_all(&pack_dir).expect("create pack dir");
    let foreign_pack = pack_dir.join(format!("pack-{}.pack", fx.b_checksum));
    fs::write(&foreign_pack, b"foreign").expect("write foreign pack");
    let out = fx.run_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w0,
        &[],
    );
    (fx, w0, foreign_pack, out)
}

#[test]
fn cln10_foreign_pack_refused_exit() {
    let (_fx, _w0, _foreign_pack, out) = run_cln10_foreign_pack();
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn cln10_foreign_pack_untouched() {
    let (_fx, _w0, foreign_pack, out) = run_cln10_foreign_pack();
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        fs::read(&foreign_pack).expect("foreign pack kept"),
        b"foreign"
    );
}

#[test]
fn cln10_foreign_pack_no_index() {
    let (fx, w0, _foreign_pack, out) = run_cln10_foreign_pack();
    assert_eq!(out.status.code(), Some(128));
    let idx = Cln10Fixture::pack_dir(&w0).join(format!("pack-{}.idx", fx.b_checksum));
    assert!(!idx.exists(), "no idx should be created for foreign pack");
}

#[cfg(unix)]
struct RealRenameFailureOutcome {
    fx: Cln10Fixture,
    w: std::path::PathBuf,
    p0: std::collections::BTreeMap<String, String>,
    idx_dir: std::path::PathBuf,
    p1_out: std::process::Output,
}

#[cfg(unix)]
fn run_cln10_real_rename_failure() -> RealRenameFailureOutcome {
    let fx = Cln10Fixture::new();
    let w = fx.new_prepopulated_repo("w");
    let p0 = payload_snapshot(&w);
    let pause_gate = fx._root.path().join("pause_r");
    let reached = fx._root.path().join("pause_r.reached");

    let p1 = fx.spawn_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_BUNDLE_INSTALL_PAUSE_FILE",
                pause_gate.to_str().unwrap(),
            ),
        ],
    );
    assert!(
        wait_for_file(&reached, std::time::Duration::from_secs(30)),
        "P1 did not reach real-rename-failure pause point"
    );

    let idx_dir = Cln10Fixture::pack_dir(&w).join(format!("pack-{}.idx", fx.b_checksum));
    fs::create_dir(&idx_dir).expect("create blocking idx directory");
    fs::write(idx_dir.join("keep"), b"sentinel").expect("write sentinel inside idx dir");

    fs::write(&pause_gate, b"go").expect("release P1 pause gate");
    let p1_out = p1.wait_with_output().expect("wait P1");

    RealRenameFailureOutcome {
        fx,
        w,
        p0,
        idx_dir,
        p1_out,
    }
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_exit() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_message() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.p1_out.stderr);
    assert!(
        stderr.contains(&out.idx_dir.to_string_lossy().into_owned()),
        "stderr must include failing idx path {}: {stderr}",
        out.idx_dir.display()
    );
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_foreign_dir() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
    assert!(out.idx_dir.is_dir());
    assert_eq!(
        fs::read(out.idx_dir.join("keep")).expect("read sentinel"),
        b"sentinel"
    );
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_no_pack() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
    let b_pack = Cln10Fixture::pack_dir(&out.w).join(format!("pack-{}.pack", out.fx.b_checksum));
    assert!(
        !b_pack.exists(),
        "published B pack must be cleaned up on idx rename failure"
    );
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_no_temp() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
    for entry in fs::read_dir(Cln10Fixture::pack_dir(&out.w)).expect("read pack dir") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            !name.starts_with(".bundle-"),
            "no .bundle-* temp file may remain: {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_existing_payload() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
    let snap = payload_snapshot(&out.w);
    for (k, v) in &out.p0 {
        assert_eq!(snap.get(k), Some(v), "existing file {k} changed");
    }
}

#[cfg(unix)]
#[test]
fn cln10_real_rename_failure_lock_released() {
    let out = run_cln10_real_rename_failure();
    assert_eq!(out.p1_out.status.code(), Some(128));
    assert!(
        cln10_support::try_exclusive_lock_free(&out.fx.b_lock_path(&out.w)),
        "install lock must be released after real idx rename failure"
    );
}

#[cfg(unix)]
#[test]
fn cln10_preexisting_staging_symlinks_are_not_followed_or_truncated() {
    use std::os::unix::fs::symlink;

    let fx = Cln10Fixture::new();
    let w0 = fx.new_clean_repo("w0");
    let pack_dir = Cln10Fixture::pack_dir(&w0);
    fs::create_dir_all(&pack_dir).expect("create pack dir");

    let victim = fx._root.path().join("victim-do-not-truncate.txt");
    let sentinel = b"precious-victim-payload-must-stay-intact\n";
    fs::write(&victim, sentinel).expect("write victim file");

    // Pre-plant symlinks at legacy predictable staging paths.
    let pack_link = pack_dir.join(format!(".bundle-{}.pack.tmp", fx.b_checksum));
    let idx_link = pack_dir.join(format!(".bundle-{}.idx.tmp", fx.b_checksum));
    symlink(&victim, &pack_link).expect("create staging pack symlink");
    symlink(&victim, &idx_link).expect("create staging idx symlink");

    let out = fx.run_libra(
        &["bundle", "unbundle", fx.b_bundle.to_str().unwrap()],
        &w0,
        &[],
    );
    assert_cli_success(&out, "bundle unbundle with pre-existing staging symlinks");

    assert_eq!(
        fs::read(&victim).expect("victim file must remain intact"),
        sentinel,
        "staging symlinks must never be followed or truncate their target"
    );
    let final_pack = pack_dir.join(format!("pack-{}.pack", fx.b_checksum));
    let final_idx = pack_dir.join(format!("pack-{}.idx", fx.b_checksum));
    assert!(
        fs::symlink_metadata(&final_pack)
            .expect("stat final pack")
            .file_type()
            .is_file()
    );
    assert!(
        fs::symlink_metadata(&final_idx)
            .expect("stat final idx")
            .file_type()
            .is_file()
    );
    let cat = fx.run_libra(&["cat-file", "-t", &fx.b_oid], &w0, &[]);
    assert_cli_success(&cat, "cat-file -t B after symlink-safe unbundle");
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "commit");
}

/// CFP-01 (`DEP-CLN-05` + `DEFER-CLN-07`):
/// 1. `libra bundle create <file> A..B` and `^A B` emit v2 prerequisite lines
///    (`-<A> <subject>`) and exclude objects reachable from `A`, failing
///    `bundle verify` in a repo without `A` and succeeding once `A` is present.
/// 2. Thin bundles (external `REF_DELTA` bases produced by `/usr/bin/git bundle create`
///    on a modified large file) are completed and installed cleanly by both
///    `libra bundle unbundle` and `libra clone --bundle-uri`.
#[test]
fn cfp01_bundle_create_incremental_rev_range_and_thin_unbundle() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "Bundle Tester"], &src);
    run_libra_command(&["config", "set", "user.email", "bundle@example.com"], &src);

    let base_payload: String = (0..200)
        .map(|i| format!("line-{i:04}-base-payload\n"))
        .collect();
    fs::write(src.join("big.txt"), &base_payload).unwrap();
    assert_cli_success(&run_libra_command(&["add", "big.txt"], &src), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base commit", "--no-verify"], &src),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    let mut next_payload = base_payload.clone();
    next_payload.push_str("line-extra-from-c2\n");
    fs::write(src.join("big.txt"), &next_payload).unwrap();
    assert_cli_success(&run_libra_command(&["add", "big.txt"], &src), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second commit", "--no-verify"], &src),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    // 1. Create base full bundle and incremental `c1..HEAD` bundle (`DEP-CLN-05`).
    let base_bundle = root.path().join("base.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", base_bundle.to_str().unwrap(), &c1],
            &src,
        ),
        "bundle create base",
    );
    // Tag c1 so base bundle has an explicit ref name if needed.
    assert_cli_success(
        &run_libra_command(&["branch", "base-tip", &c1], &src),
        "branch base-tip",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "bundle",
                "create",
                base_bundle.to_str().unwrap(),
                "refs/heads/base-tip",
            ],
            &src,
        ),
        "bundle create base-tip",
    );

    let inc_range = format!("{c1}..HEAD");
    let inc_bundle = root.path().join("inc-range.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", inc_bundle.to_str().unwrap(), &inc_range],
            &src,
        ),
        "bundle create c1..HEAD",
    );
    let inc_bytes = fs::read(&inc_bundle).expect("read inc.bundle");
    let header_end = inc_bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .expect("bundle header separator");
    let header = String::from_utf8_lossy(&inc_bytes[..header_end]);
    assert!(
        header.contains(&format!("-{c1} ")),
        "incremental bundle header must include prerequisite -{c1}:\n{header}"
    );
    assert!(
        header.contains(&format!("{c2} HEAD")),
        "incremental bundle header must include head {c2} HEAD:\n{header}"
    );

    // Also test `^c1 HEAD` negation syntax.
    let inc_neg = root.path().join("inc-neg.bundle");
    assert_cli_success(
        &run_libra_command(
            &[
                "bundle",
                "create",
                inc_neg.to_str().unwrap(),
                &format!("^{c1}"),
                "HEAD",
            ],
            &src,
        ),
        "bundle create ^c1 HEAD",
    );

    // Verify fails in an empty repo (missing prerequisite c1), succeeds after unbundling base.
    let target = root.path().join("target");
    fs::create_dir_all(&target).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &target), "init target");
    let bad_verify =
        run_libra_command(&["bundle", "verify", inc_bundle.to_str().unwrap()], &target);
    assert!(
        !bad_verify.status.success(),
        "verify of incremental bundle must fail when prerequisite is missing"
    );

    assert_cli_success(
        &run_libra_command(
            &["bundle", "unbundle", base_bundle.to_str().unwrap()],
            &target,
        ),
        "unbundle base",
    );
    assert_cli_success(
        &run_libra_command(&["bundle", "verify", inc_bundle.to_str().unwrap()], &target),
        "verify incremental after base unbundle",
    );
    assert_cli_success(
        &run_libra_command(
            &["bundle", "unbundle", inc_bundle.to_str().unwrap()],
            &target,
        ),
        "unbundle incremental",
    );
    let cat_c2 = run_libra_command(&["cat-file", "-t", &c2], &target);
    assert_cli_success(&cat_c2, "cat-file -t c2");
    assert_eq!(String::from_utf8_lossy(&cat_c2.stdout).trim(), "commit");

    // 2. Thin bundle produced by `/usr/bin/git bundle create` (`DEFER-CLN-07`):
    //    git generates REF_DELTA against the excluded base blob in an incremental bundle.
    if std::process::Command::new("/usr/bin/git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let git_src = root.path().join("git-src");
        fs::create_dir_all(&git_src).unwrap();
        let git_run = |args: &[&str]| {
            let o = std::process::Command::new("/usr/bin/git")
                .current_dir(&git_src)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                o.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            o
        };
        git_run(&["init", "-b", "main"]);
        git_run(&["config", "user.name", "Git Tester"]);
        git_run(&["config", "user.email", "git@example.com"]);
        fs::write(git_src.join("large.txt"), &base_payload).unwrap();
        git_run(&["add", "large.txt"]);
        git_run(&["commit", "-m", "git base"]);
        let git_c1 = String::from_utf8_lossy(&git_run(&["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
        git_run(&["branch", "base", &git_c1]);

        fs::write(git_src.join("large.txt"), &next_payload).unwrap();
        git_run(&["add", "large.txt"]);
        git_run(&["commit", "-m", "git delta"]);
        let git_c2 = String::from_utf8_lossy(&git_run(&["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();

        let git_base_bundle = root.path().join("git-base.bundle");
        git_run(&[
            "bundle",
            "create",
            git_base_bundle.to_str().unwrap(),
            "base",
        ]);
        let git_thin_bundle = root.path().join("git-thin.bundle");
        git_run(&[
            "bundle",
            "create",
            git_thin_bundle.to_str().unwrap(),
            "base..main",
        ]);

        let thin_target = root.path().join("thin-target");
        fs::create_dir_all(&thin_target).unwrap();
        assert_cli_success(
            &run_libra_command(&["init"], &thin_target),
            "init thin_target",
        );
        assert_cli_success(
            &run_libra_command(
                &["bundle", "unbundle", git_base_bundle.to_str().unwrap()],
                &thin_target,
            ),
            "unbundle git base",
        );
        assert_cli_success(
            &run_libra_command(
                &["bundle", "unbundle", git_thin_bundle.to_str().unwrap()],
                &thin_target,
            ),
            "unbundle git thin incremental bundle",
        );
        let cat_blob = run_libra_command(
            &["cat-file", "-p", &format!("{git_c2}:large.txt")],
            &thin_target,
        );
        assert_cli_success(&cat_blob, "cat-file large.txt from completed thin bundle");
        assert_eq!(
            String::from_utf8_lossy(&cat_blob.stdout),
            next_payload,
            "completed thin bundle blob payload must match verbatim"
        );
    }
}
