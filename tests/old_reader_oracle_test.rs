//! Opt-in, hash-pinned Linux old-reader oracle. No downloads or ambient DBs.

#[cfg(target_os = "linux")]
#[path = "helpers/config_repair.rs"]
mod repair_support;

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and attested v0.22.16/v0.22.19 Linux binaries"]
fn repaired_config_role_blocks_02216_without_write() {
    use std::{fs, io::Read, path::PathBuf};

    use repair_support::*;
    use sha2::{Digest, Sha256};

    fn pinned_binary(variable: &str, expected: &str) -> PathBuf {
        let binary =
            fs::canonicalize(std::env::var_os(variable).expect("provide pinned oracle binary"))
                .unwrap();
        let mut file = fs::File::open(&binary).unwrap();
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).unwrap();
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        assert_eq!(
            hex::encode(hasher.finalize()),
            expected,
            "binary provenance mismatch"
        );
        binary
    }
    assert_eq!(
        std::env::var("LIBRA_ENABLE_OLD_READER_ORACLE").as_deref(),
        Ok("1")
    );
    let old_sha = "d04f6221e4a8aa77f118e287fa2eba7e45a0b3520e2e9f10f2a1a81b7c0a6f55";
    assert_eq!(
        std::env::var("LIBRA_TEST_OLD_BINARY_SHA256").as_deref(),
        Ok(old_sha)
    );
    let old = pinned_binary("LIBRA_TEST_OLD_BINARY", old_sha);
    let producer = pinned_binary(
        "LIBRA_TEST_PRODUCER_BINARY",
        "03447eb983178433425b5afffba351edae4044e7ded5b9e35c956dddb2bb68a6",
    );
    let fixture = RepairFixture::new();
    // Remove only the newly created synthetic fixture. Reproduce the cohort
    // with the actual hash-pinned producer, not just the current migration SQL.
    fs::remove_file(&fixture.db).unwrap();
    let version = run(fixture.command_for(&producer, &["--version"]));
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        "libra 0.22.19"
    );
    let created = run(fixture.command_for(
        &producer,
        &["config", "set", "--global", "test.repair", "preserved"],
    ));
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert_eq!(
        integer(&fixture.db, "SELECT MAX(version) FROM schema_versions"),
        2026090801
    );
    let before = rowsets(&fixture.db);
    let report = data(&fixture.repair());
    assert_eq!(report["outcome"], "repaired");
    assert_eq!(
        rowsets(std::path::Path::new(
            report["backup_path"].as_str().unwrap()
        )),
        before
    );
    let bytes = fs::read(&fixture.db).unwrap();
    for args in [
        vec!["config", "set", "--global", "test.repair", "must-not-write"],
        vec!["config", "unset", "--global", "test.repair"],
    ] {
        let rejected = run(fixture.command_for(&old, &args));
        assert!(!rejected.status.success());
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            stderr.contains("newer") && stderr.contains("9223372036854775807"),
            "{stderr}"
        );
        assert_eq!(fs::read(&fixture.db).unwrap(), bytes);
    }
    let read = run(fixture.command(&["config", "get", "--global", "test.repair"]));
    assert!(read.status.success());
    assert!(String::from_utf8_lossy(&read.stdout).contains("preserved"));
    assert_eq!(fs::read(&fixture.db).unwrap(), bytes);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and the attested v0.22.16 Linux binary"]
fn barrier_config_blocks_02216_without_write() {
    use std::{
        fs,
        io::Read,
        path::Path,
        process::{Command, Output},
    };

    use sha2::{Digest, Sha256};

    const EXPECTED_SHA: &str = "d04f6221e4a8aa77f118e287fa2eba7e45a0b3520e2e9f10f2a1a81b7c0a6f55";
    assert_eq!(
        std::env::var("LIBRA_ENABLE_OLD_READER_ORACLE").as_deref(),
        Ok("1")
    );
    assert_eq!(
        std::env::var("LIBRA_TEST_OLD_BINARY_SHA256").as_deref(),
        Ok(EXPECTED_SHA)
    );
    let old = fs::canonicalize(
        std::env::var_os("LIBRA_TEST_OLD_BINARY").expect("provide pinned old binary"),
    )
    .unwrap();
    let mut file = fs::File::open(&old).unwrap();
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer).unwrap();
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    assert_eq!(
        hex::encode(hasher.finalize()),
        EXPECTED_SHA,
        "old binary provenance mismatch"
    );
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let run = |binary: &Path, args: &[&str]| -> Output {
        Command::new("/usr/bin/timeout")
            .args(["--signal=INT", "--kill-after=5s", "30s"])
            .arg(binary)
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env("LIBRA_CONFIG_GLOBAL_DB", root.join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", root.join("system.db"))
            .env("LIBRA_TEST", "1")
            .output()
            .unwrap()
    };
    let version = run(&old, &["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        "libra 0.22.16"
    );
    let current = Path::new(env!("CARGO_BIN_EXE_libra"));
    for (flag, filename) in [("--global", "global.db"), ("--system", "system.db")] {
        let created = run(
            current,
            &["config", "set", flag, "test.oracle", "preserved"],
        );
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
        let path = root.join(filename);
        let before = fs::read(&path).unwrap();
        for args in [
            vec!["config", "set", flag, "test.oracle", "must-not-write"],
            vec!["config", "unset", flag, "test.oracle"],
        ] {
            let rejected = run(&old, &args);
            assert!(!rejected.status.success());
            assert_ne!(
                rejected.status.code(),
                Some(124),
                "old reader timed out instead of refusing"
            );
            let stderr = String::from_utf8_lossy(&rejected.stderr);
            assert!(
                stderr.contains("newer") && stderr.contains("9223372036854775807"),
                "{stderr}"
            );
            assert_eq!(
                fs::read(&path).unwrap(),
                before,
                "old reader changed {flag}"
            );
        }
        let read = run(current, &["config", "get", flag, "test.oracle"]);
        assert!(read.status.success());
        assert!(String::from_utf8_lossy(&read.stdout).contains("preserved"));
        assert_eq!(fs::read(&path).unwrap(), before);
        let updated = run(
            current,
            &["config", "set", flag, "test.oracle", "new-build"],
        );
        assert!(
            updated.status.success(),
            "{}",
            String::from_utf8_lossy(&updated.stderr)
        );
    }
}

#[cfg(target_os = "linux")]
mod sy01_oracle_support {
    use std::{
        collections::BTreeMap,
        fs,
        io::Read,
        path::{Path, PathBuf},
        process::{Command, Output},
    };

    use sha2::{Digest, Sha256};

    pub fn load_pinned_old_binary() -> PathBuf {
        assert_eq!(
            std::env::var("LIBRA_ENABLE_OLD_READER_ORACLE").as_deref(),
            Ok("1"),
            "LIBRA_ENABLE_OLD_READER_ORACLE=1 is required; refusing silent skip"
        );
        let expected_sha = std::env::var("LIBRA_TEST_OLD_BINARY_SHA256")
            .expect("LIBRA_TEST_OLD_BINARY_SHA256 must be set and attested");
        assert_eq!(
            expected_sha.len(),
            64,
            "LIBRA_TEST_OLD_BINARY_SHA256 must be a 64-hex SHA-256 digest"
        );
        assert!(
            expected_sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "LIBRA_TEST_OLD_BINARY_SHA256 must be hex"
        );
        let old = fs::canonicalize(
            std::env::var_os("LIBRA_TEST_OLD_BINARY")
                .expect("LIBRA_TEST_OLD_BINARY must point to the attested pre-SY-01 binary"),
        )
        .expect("canonicalize old binary path");
        let mut file = fs::File::open(&old).expect("open old binary");
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buffer).expect("read old binary");
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        assert_eq!(
            hex::encode(hasher.finalize()),
            expected_sha.to_ascii_lowercase(),
            "old binary SHA-256 provenance mismatch"
        );
        old
    }

    pub fn run_isolated(binary: &Path, cwd: &Path, home: &Path, args: &[&str]) -> Output {
        Command::new("/usr/bin/timeout")
            .args(["--signal=INT", "--kill-after=5s", "30s"])
            .arg(binary)
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
            .env("LIBRA_STORAGE_BACKEND", "sqlite")
            .env("LIBRA_TEST", "1")
            .output()
            .expect("spawn isolated libra command")
    }

    pub fn snapshot_dir_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let entries = fs::read_dir(cur).expect("read_dir");
            for entry in entries {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
                let rel = path.strip_prefix(base).expect("strip_prefix").to_path_buf();
                if meta.is_dir() {
                    walk(base, &path, out);
                } else {
                    out.insert(rel, fs::read(&path).expect("read file bytes"));
                }
            }
        }
        walk(dir, dir, &mut out);
        out
    }

    pub fn run_sy_old_binary_oracle(min_version: i64, seed_nonempty_row: bool) {
        let old = load_pinned_old_binary();
        let current = Path::new(env!("CARGO_BIN_EXE_libra"));
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let home = temp.path().join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();

        let init = run_isolated(current, &repo, &home, &["init", "--vault", "false"]);
        assert!(
            init.status.success(),
            "current binary init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );

        let db_path = repo.join(".libra").join("libra.db");
        assert!(
            db_path.exists(),
            "expected SQLite repository database at {}",
            db_path.display()
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            use sea_orm::{ConnectionTrait, Database, Statement};
            let url = format!("sqlite://{}", db_path.display());
            let conn = Database::connect(&url).await.expect("connect repo db");
            let max_ver: i64 = conn
                .query_one_raw(Statement::from_string(
                    conn.get_database_backend(),
                    "SELECT MAX(version) FROM schema_versions",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index(0)
                .unwrap();
            assert!(
                max_ver >= min_version,
                "expected migration (>={min_version}), got {max_ver}"
            );
            if seed_nonempty_row {
                conn.execute_unprepared(
                    "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/dangling-symref', 'nowhere', NULL)",
                )
                .await
                .expect("seed non-empty symbolic_reference row");
            }
            conn.close().await.unwrap();
        });

        let libra_dir = repo.join(".libra");
        let before = snapshot_dir_bytes(&libra_dir);

        for args in [
            &["status"][..],
            &["branch"][..],
            &["config", "set", "--local", "test.oracle", "must-not-write"][..],
        ] {
            let rejected = run_isolated(&old, &repo, &home, args);
            assert!(
                !rejected.status.success(),
                "old binary unexpectedly succeeded for {args:?}"
            );
            assert_ne!(
                rejected.status.code(),
                Some(124),
                "old binary timed out instead of refusing {args:?}"
            );
            let stderr = String::from_utf8_lossy(&rejected.stderr);
            assert!(
                stderr.contains("newer") || stderr.contains("LBR-REPO-002"),
                "expected UnsupportedFuture refusal for {args:?}, got: {stderr}"
            );
            assert_eq!(
                snapshot_dir_bytes(&libra_dir),
                before,
                "old binary modified .libra bytes during {args:?}"
            );
        }

        // Current binary continues reading and writing normally.
        let status_ok = run_isolated(current, &repo, &home, &["status"]);
        assert!(
            status_ok.status.success(),
            "current binary status failed: {}",
            String::from_utf8_lossy(&status_ok.stderr)
        );
        let write_ok = run_isolated(
            current,
            &repo,
            &home,
            &["config", "set", "--local", "test.sy_oracle", "readable"],
        );
        assert!(
            write_ok.status.success(),
            "current binary write failed: {}",
            String::from_utf8_lossy(&write_ok.stderr)
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and hash-pinned pre-SY-01 Linux binary (LIBRA_ENABLE_OLD_READER_ORACLE=1)"]
fn symbolic_reference_old_binary_refuses_empty_migration_without_writes() {
    sy01_oracle_support::run_sy_old_binary_oracle(2026120101, false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and hash-pinned pre-SY-01 Linux binary (LIBRA_ENABLE_OLD_READER_ORACLE=1)"]
fn symbolic_reference_old_binary_refuses_nonempty_migration_without_writes() {
    sy01_oracle_support::run_sy_old_binary_oracle(2026120101, true);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and hash-pinned pre-SY-09 Linux binary (LIBRA_ENABLE_OLD_READER_ORACLE=1)"]
fn sy09_old_binary_refuses_empty_migration_without_writes() {
    sy01_oracle_support::run_sy_old_binary_oracle(2026120301, false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and hash-pinned pre-SY-09 Linux binary (LIBRA_ENABLE_OLD_READER_ORACLE=1)"]
fn sy09_old_binary_refuses_nonempty_migration_without_writes() {
    sy01_oracle_support::run_sy_old_binary_oracle(2026120301, true);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and hash-pinned pre-SY-14 Linux binary (LIBRA_ENABLE_OLD_READER_ORACLE=1)"]
fn sy14_old_binary_refuses_empty_migration_without_writes() {
    sy01_oracle_support::run_sy_old_binary_oracle(2026120302, false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit opt-in and hash-pinned pre-SY-14 Linux binary (LIBRA_ENABLE_OLD_READER_ORACLE=1)"]
fn sy14_old_binary_refuses_nonempty_migration_without_writes() {
    sy01_oracle_support::run_sy_old_binary_oracle(2026120302, true);
}
