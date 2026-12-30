//! SQR-04 deterministic workload and fresh-process CLI samples.
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::command::{assert_cli_success, gc14, run_libra_command};

fn workload() -> Value {
    serde_json::from_str(include_str!("../fixtures/sqr04_workload.json")).expect("SQR-04 fixture")
}

enum Cli {
    Current,
    Frozen {
        backend: &'static str,
        path: PathBuf,
    },
}

fn verified_pair(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<[Cli; 2]> {
    let required = |key: &str| {
        get(key)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing {key}"))
    };
    let verify = |backend: &'static str| -> anyhow::Result<_> {
        let prefix = format!("SQR04_FROZEN_{}", backend.to_ascii_uppercase());
        let path = PathBuf::from(required(&format!("{prefix}_BIN"))?).canonicalize()?;
        let expected = required(&format!("{prefix}_SHA256"))?;
        let mut file = fs::File::open(&path)?;
        let mut hash = Sha256::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        let actual = hex::encode(hash.finalize());
        anyhow::ensure!(
            actual.eq_ignore_ascii_case(&expected),
            "{backend} SHA-256 mismatch for {}",
            path.display()
        );
        Ok((path, actual))
    };
    let (sqlite, a) = verify("sqlite")?;
    let (redb, b) = verify("redb")?;
    anyhow::ensure!(
        sqlite != redb && a != b,
        "frozen binaries must have distinct paths and digests"
    );
    Ok([
        Cli::Frozen {
            backend: "sqlite",
            path: sqlite,
        },
        Cli::Frozen {
            backend: "redb",
            path: redb,
        },
    ])
}

#[test]
fn sqr04_frozen_identity_fails_closed() {
    let dir = tempfile::tempdir().expect("fixture");
    let a = dir.path().join("sqlite-bin");
    let b = dir.path().join("redb-bin");
    fs::write(&a, b"a").expect("sqlite fixture");
    fs::write(&b, b"b").expect("redb fixture");
    let check = |digest: Option<&str>, path: &Path| {
        verified_pair(|key| match key {
            "SQR04_FROZEN_SQLITE_BIN" => Some(a.display().to_string()),
            "SQR04_FROZEN_REDB_BIN" => Some(path.display().to_string()),
            "SQR04_FROZEN_SQLITE_SHA256" => Some(hex::encode(Sha256::digest(b"a"))),
            "SQR04_FROZEN_REDB_SHA256" => digest.map(str::to_owned),
            _ => None,
        })
    };
    let expected = hex::encode(Sha256::digest(b"b"));
    let same = hex::encode(Sha256::digest(b"a"));
    assert!(check(Some(&expected), &b).is_ok());
    assert!(check(None, &b).is_err());
    assert!(check(Some(&same), &b).is_err());
    assert!(check(Some(&same), &a).is_err());
    fs::write(&b, b"a").expect("replace redb fixture");
    assert!(check(Some(&expected), &b).is_err());
    assert!(check(Some(&same), &b).is_err());
}

impl Cli {
    fn output(&self, repo: &Path, args: &[&str], body: Option<&str>) -> Output {
        let Self::Frozen { backend, path } = self else {
            return run_libra_command(args, repo);
        };
        let identity = gc14::repo_identity(repo).expect("isolated frozen identity");
        let mut cmd = Command::new(path);
        identity.apply_isolated_env(&mut cmd);
        cmd.current_dir(repo)
            .args(args)
            .env("LIBRA_STORAGE_BACKEND", backend);
        let Some(body) = body else {
            return cmd.output().expect("run frozen CLI");
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn frozen CLI");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(body.as_bytes())
            .expect("send session");
        child.wait_with_output().expect("collect session")
    }

    fn run(&self, repo: &Path, args: &[&str]) -> String {
        let output = self.output(repo, args, None);
        assert_cli_success(&output, &format!("sqr04 {args:?}"));
        String::from_utf8(output.stdout)
            .expect("UTF-8 CLI output")
            .trim()
            .to_owned()
    }

    fn seed_repo(&self, repo: &Path, spec: &Value) -> String {
        self.run(repo, &["init"]);
        self.run(repo, &["config", "--local", "user.name", "SQR04"]);
        self.run(
            repo,
            &["config", "--local", "user.email", "sqr04@example.invalid"],
        );
        fs::write(repo.join("fixture.txt"), "frozen corpus\n").expect("write frozen corpus");
        self.run(repo, &["add", "fixture.txt"]);
        let term = spec["frozen_memory_query"]["term"].as_str().expect("query");
        self.run(repo, &["commit", "-m", term]);
        let oid = self.run(repo, &["rev-parse", "HEAD"]);
        assert!(matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(self.run(repo, &["cat-file", "-t", &oid]), "commit");
        oid
    }
}
#[test]
fn sqr04_workload_fixture_and_cli_baseline() {
    let spec = workload();
    assert_eq!(spec["seed"], 20261227);
    assert_eq!(spec["phases"], json!(["cold", "warm"]));
    assert_eq!(
        spec["p1"]["reads"],
        json!(["status", "log", "for-each-ref"])
    );
    assert_eq!(spec["p3"]["lost"], 0);
    assert_eq!(spec["p3"]["duplicates"], 0);
    assert_eq!(spec["frozen_memory_query"]["redb"], "LBR-MEMORY-004");
    assert_eq!(spec["frozen_memory_query"]["sqlite"]["hits"], 1);
    let mut digest = Sha256::new();
    let mut start = 0;
    for (index, count) in [1000, 100_000, 1_000_000].into_iter().enumerate() {
        let tier = &spec["tiers"][index];
        assert_eq!(tier["records"], count);
        for i in start..count {
            digest.update(format!("sqr04-{}-{i}\n", spec["seed"]));
        }
        assert_eq!(tier["sha256"], hex::encode(digest.clone().finalize()));
        start = count;
    }

    let dir = tempfile::tempdir().expect("isolated baseline");
    let oid = Cli::Current.seed_repo(dir.path(), &spec);
    assert_eq!(Cli::Current.run(dir.path(), &["rev-parse", "HEAD"]), oid);
    assert!(
        Cli::Current
            .run(dir.path(), &["status", "--short"])
            .is_empty()
    );
}

fn sample_queue(cli: &Cli, repo: &Path, sid: &str) {
    let envelope = json!({"hook_event_name":"SessionStart", "session_id":sid, "cwd":repo});
    let out = cli.output(
        repo,
        &["agent", "hooks", "claude-code", "session-start"],
        Some(&envelope.to_string()),
    );
    assert_cli_success(&out, "enqueue SQR-04 session");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let sessions: Value =
            serde_json::from_str(&cli.run(repo, &["--json", "agent", "session", "list"]))
                .expect("session page");
        let rows = sessions["data"]["sessions"].as_array().expect("sessions");
        if !rows.is_empty() {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["session_id"], format!("claude__{sid}"));
            break;
        }
        assert!(Instant::now() < deadline, "reopen timed out for {sid}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore]
fn sqr04_sample_cold_warm_baseline() {
    for cli in verified_pair(|key| std::env::var(key).ok()).expect("verify both frozen artifacts") {
        if let Cli::Frozen { backend, path } = &cli {
            eprintln!("sqr04 frozen {backend} {}", path.display());
            sample_backend(&cli, *backend == "sqlite");
        }
    }
}

fn sample_backend(cli: &Cli, sqlite: bool) {
    let spec = workload();
    let reads: &[&[&str]] = &[
        &["status", "--short"],
        &["log", "--oneline", "-n", "20"],
        &["for-each-ref"],
    ];
    for phase in ["cold", "warm"] {
        for i in 0..spec["rounds_per_phase"].as_u64().expect("round count") {
            let dir = tempfile::tempdir().expect("isolated sample");
            let repo = dir.path().canonicalize().expect("canonical sample path");
            let oid = cli.seed_repo(&repo, &spec);
            if phase == "warm" {
                for args in reads {
                    cli.run(&repo, args);
                }
            }
            let name = format!("refs/heads/sqr04-{i}");
            for args in reads
                .iter()
                .copied()
                .chain([&["update-ref", &name, "HEAD"][..]])
            {
                let start = Instant::now();
                let stdout = cli.run(&repo, args);
                eprintln!("sqr04 {phase} {i} {} {:?}", args[0], start.elapsed());
                match args[0] {
                    "status" => assert!(stdout.is_empty()),
                    "log" | "for-each-ref" => assert!(!stdout.is_empty()),
                    _ => {}
                }
            }
            assert_eq!(cli.run(&repo, &["rev-parse", &name]), oid);
            let start = Instant::now();
            sample_queue(cli, &repo, &format!("sqr04-{}-{i}", spec["seed"]));
            eprintln!("sqr04 {phase} {i} queue_reopen {:?}", start.elapsed());
            cli.run(&repo, &["memory", "rebuild"]);
            let term = spec["frozen_memory_query"]["term"].as_str().expect("query");
            assert_eq!(repo.join(".libra/libra.db").is_file(), sqlite);
            let mut args = vec!["memory", "search", term, "--limit", "1"];
            if sqlite {
                args.insert(0, "--json");
            }
            for pass in 0..=usize::from(phase == "warm") {
                let start = Instant::now();
                let result = cli.output(&repo, &args, None);
                if phase == "cold" || pass == 1 {
                    eprintln!("sqr04 {phase} {i} memory search {:?}", start.elapsed());
                }
                if sqlite {
                    assert_cli_success(&result, "SQLite memory hit");
                    let output: Value =
                        serde_json::from_slice(&result.stdout).expect("memory search JSON");
                    let hits = output["data"]["hits"].as_array().expect("SQLite hits");
                    assert_eq!(hits.len(), 1);
                    assert_eq!(hits[0]["title"], term);
                } else {
                    assert!(!result.status.success());
                    assert!(String::from_utf8_lossy(&result.stderr).contains("LBR-MEMORY-004"));
                }
            }
        }
    }
}
