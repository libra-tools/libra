//! SQR-04 re-runnable concurrency and capacity baseline integration tests.
//!
//! Exercises the selected storage backend through real `libra` subprocesses
//! under isolated GC-14 `HOME` / `TMPDIR` / `XDG_*` / `LIBRA_CONFIG_*_DB`
//! environments. Builds cleanly under default (`storage-sqlite`) features,
//! pure Redb (`--no-default-features --features storage-redb,storage-queue`),
//! and `--all-features`. Uses no `#[serial]` lane so parallel tests stay in
//! isolated temporary directories outside the checkout.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "storage-redb")]
use libra::storage::{
    GitStore as _, RedbGitStore, RefCasOutcome, RefKey, RefTarget, canonical_git_redb_rel_path,
};
#[path = "helpers/gc14.rs"]
mod gc14;

const CMD_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_BUDGET: Duration = Duration::from_secs(90);
const MAX_PER_REF_GROWTH_BYTES: u64 = 64 * 1024;

const fn selected_backend() -> &'static str {
    #[cfg(feature = "storage-redb")]
    {
        "redb"
    }
    #[cfg(not(feature = "storage-redb"))]
    {
        "sqlite"
    }
}

fn assert_no_panic_signature(stderr: &str, context: &str) {
    assert!(
        !stderr.contains("panicked at") && !stderr.contains("stack backtrace:"),
        "{context}: child process emitted a Rust panic signature:\n{stderr}"
    );
}

fn is_lock_contention(stderr: &str) -> bool {
    stderr.contains("LBR-CONFLICT-002")
        || stderr.contains("operation scope lease is already held")
        || stderr.to_ascii_lowercase().contains("database is locked")
        || stderr
            .to_ascii_lowercase()
            .contains("database table is locked")
}

fn backoff_sleep(attempt: usize) {
    let shift = u32::try_from(attempt.min(10)).unwrap_or(10);
    let base_ms = (15_u64 << shift).min(500);
    let jitter_ms = u64::try_from((attempt.wrapping_mul(7) + 13) % 23).unwrap_or(0);
    thread::sleep(Duration::from_millis(base_ms + jitter_ms));
}

struct CommandOutcome {
    code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

impl CommandOutcome {
    fn is_success(&self) -> bool {
        !self.timed_out && self.code == Some(0)
    }

    fn is_retryable_lock(&self) -> bool {
        !self.timed_out && self.code != Some(0) && is_lock_contention(&self.stderr)
    }
}

struct RetrySummary {
    stdout: String,
    lock_conflicts: usize,
}

struct IsolatedRepo {
    identity: gc14::Gc14TestEnv,
    repo_dir: PathBuf,
    backend: &'static str,
    log_seq: AtomicU64,
}

impl IsolatedRepo {
    fn init_new() -> Self {
        let identity = gc14::Gc14TestEnv::new().expect("create isolated SQR-04 identity");
        let base = identity.root().to_path_buf();
        fs::create_dir(base.join("logs")).expect("create log directory");
        let repo_dir = base.join("repo");
        let sandbox = Self {
            identity,
            repo_dir,
            backend: selected_backend(),
            log_seq: AtomicU64::new(0),
        };
        sandbox.run_ok(&base, &["init", "repo"]);
        sandbox
    }

    fn path(&self) -> &Path {
        &self.repo_dir
    }

    fn root_path(&self) -> &Path {
        self.identity.root()
    }

    fn configure_identity(&self) {
        self.run_ok(
            &self.repo_dir,
            &["config", "--local", "user.name", "SQR04 Baseline"],
        );
        self.run_ok(
            &self.repo_dir,
            &["config", "--local", "user.email", "sqr04@example.invalid"],
        );
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = self.identity.command(cwd, &["--no-pager", "--color=never"]);
        cmd.args(args)
            .stdin(Stdio::null())
            .env("LIBRA_STORAGE_BACKEND", self.backend);
        cmd
    }

    fn run_raw(
        &self,
        cwd: &Path,
        args: &[&str],
        input: Option<&str>,
        deadline: Instant,
    ) -> CommandOutcome {
        let seq = self.log_seq.fetch_add(1, Ordering::Relaxed);
        let log_dir = self.identity.root().join("logs");
        let out_path = log_dir.join(format!("cmd-{seq}.out"));
        let err_path = log_dir.join(format!("cmd-{seq}.err"));
        let out_file = fs::File::create(&out_path).expect("create stdout capture file");
        let err_file = fs::File::create(&err_path).expect("create stderr capture file");

        let started = Instant::now();
        let mut command = self.command(cwd, args);
        if let Some(input) = input {
            let path = log_dir.join(format!("cmd-{seq}.in"));
            fs::write(&path, input).expect("write batch input");
            command.stdin(fs::File::open(path).expect("open batch input"));
        }
        let mut child = command
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .spawn()
            .unwrap_or_else(|err| panic!("spawn libra {args:?}: {err}"));

        let mut timed_out = false;
        let code = loop {
            match child.try_wait() {
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("poll libra {args:?}: {err}");
                }
                Ok(Some(status)) => break status.code(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        let status = child.wait().expect("reap timed-out libra child");
                        break status.code();
                    }
                    thread::sleep(Duration::from_millis(15));
                }
            }
        };
        let elapsed = started.elapsed();
        let stdout = fs::read_to_string(&out_path).unwrap_or_default();
        let stderr = fs::read_to_string(&err_path).unwrap_or_default();
        assert_no_panic_signature(&stderr, &format!("libra {args:?}"));
        if !timed_out {
            assert!(
                code.is_some(),
                "libra {args:?} terminated by signal/abort (code={code:?}, timed_out={timed_out}):\n{stderr}"
            );
        }
        CommandOutcome {
            code,
            timed_out,
            stdout,
            stderr,
            elapsed,
        }
    }

    fn run_retry(&self, cwd: &Path, args: &[&str]) -> Result<RetrySummary, String> {
        let deadline = Instant::now() + RETRY_BUDGET;
        let mut attempts = 0_usize;
        let mut lock_conflicts = 0_usize;
        loop {
            if Instant::now() >= deadline {
                return Err(format!(
                    "libra {args:?} exceeded {RETRY_BUDGET:?} after {attempts} attempts"
                ));
            }
            attempts += 1;
            let out = self.run_raw(cwd, args, None, deadline);
            if out.is_success() {
                return Ok(RetrySummary {
                    stdout: out.stdout,
                    lock_conflicts,
                });
            }
            if !out.is_retryable_lock() {
                return Err(format!(
                    "libra {args:?} failed non-retryably (code={:?}, timed_out={}, elapsed={:?}):\nstdout:\n{}\nstderr:\n{}",
                    out.code, out.timed_out, out.elapsed, out.stdout, out.stderr
                ));
            }
            lock_conflicts += 1;
            if Instant::now() >= deadline {
                return Err(format!(
                    "libra {args:?} exceeded {RETRY_BUDGET:?} retry budget after {attempts} attempts ({lock_conflicts} lock conflicts); last stderr:\n{}",
                    out.stderr
                ));
            }
            backoff_sleep(attempts);
        }
    }

    fn run_ok(&self, cwd: &Path, args: &[&str]) -> RetrySummary {
        self.run_retry(cwd, args)
            .unwrap_or_else(|err| panic!("expected libra success for {args:?}: {err}"))
    }

    fn run_stdin_batch(&self, cwd: &Path, args: &[&str], input: &str) {
        let out = self.run_raw(cwd, args, Some(input), Instant::now() + CMD_TIMEOUT);
        assert!(
            out.is_success(),
            "batch libra {args:?} failed: {}",
            out.stderr
        );
    }

    fn head_oid(&self, cwd: &Path) -> String {
        self.run_ok(cwd, &["rev-parse", "HEAD"])
            .stdout
            .trim()
            .to_owned()
    }

    fn head_oid_for_ref(&self, name: &str) -> String {
        self.run_ok(self.path(), &["rev-parse", name])
            .stdout
            .trim()
            .to_owned()
    }

    fn backend_db_bytes(&self, cwd: &Path) -> u64 {
        let libra_dir = cwd.join(".libra");
        if self.backend == "redb" {
            let redb_dir = libra_dir.join("redb");
            let mut total = 0_u64;
            for entry in fs::read_dir(&redb_dir).expect("read .libra/redb directory") {
                let path = entry.expect("redb dir entry").path();
                if path.is_file() {
                    total += path.metadata().expect("stat redb file").len();
                }
            }
            assert!(
                !libra_dir.join("libra.db").exists(),
                "redb repo unexpectedly contains libra.db"
            );
            total
        } else {
            let db_path = libra_dir.join("libra.db");
            assert!(db_path.is_file(), "sqlite repo missing libra.db");
            let mut total = db_path.metadata().expect("stat libra.db").len();
            for suffix in ["-wal", "-shm"] {
                let side = libra_dir.join(format!("libra.db{suffix}"));
                if let Ok(meta) = side.metadata() {
                    total += meta.len();
                }
            }
            total
        }
    }

    fn local_ref_names(&self, cwd: &Path) -> BTreeSet<String> {
        let out = self.run_ok(cwd, &["for-each-ref", "refs/heads", "--format=%(refname)"]);
        out.stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }
}

#[test]
fn sqr04_init_and_empty_repo_disk_footprint() {
    let repo = IsolatedRepo::init_new();
    let libra_dir = repo.path().join(".libra");
    assert!(libra_dir.is_dir());
    if repo.backend == "redb" {
        let manifest_path = libra_dir.join("storage-format.json");
        assert!(manifest_path.is_file(), "redb manifest missing");
        let manifest = fs::read_to_string(&manifest_path).expect("read storage-format.json");
        assert!(
            manifest.contains("\"backend\": \"redb\"") || manifest.contains("\"backend\":\"redb\""),
            "unexpected manifest backend: {manifest}"
        );
    }
    let initial_bytes = repo.backend_db_bytes(repo.path());
    assert!(
        initial_bytes > 0,
        "empty repo database footprint must be non-zero"
    );

    // A fresh process reopen after init must read the empty ref set cleanly.
    let refs = repo.local_ref_names(repo.path());
    assert!(
        refs.is_empty(),
        "fresh init should have no local branch refs"
    );
}

#[test]
fn sqr04_capacity_sizing_invariants_across_tiers() {
    let repo = IsolatedRepo::init_new();
    repo.configure_identity();
    fs::write(repo.path().join("seed.txt"), b"sqr04 seed\n").expect("write seed file");
    repo.run_ok(repo.path(), &["add", "seed.txt"]);
    repo.run_ok(repo.path(), &["commit", "-m", "sqr04 seed commit"]);
    let head = repo.head_oid(repo.path());
    assert!(!head.is_empty());

    let size0 = repo.backend_db_bytes(repo.path());
    let mut expected_refs = BTreeSet::new();

    // Note: Redb performs page compaction on commit/close so physical file size
    // is NOT guaranteed to increase monotonically step-by-step. Sizing
    // invariants therefore assert (a) non-zero bounded footprint, (b) linear
    // upper bound per added ref rather than quadratic blow-up, and (c) exact
    // logical cardinality and target OIDs after fresh-process reopen.
    for (tier, count) in [("a", 64_usize), ("b", 64_usize), ("c", 128_usize)] {
        let mut batch = String::new();
        for i in 0..count {
            let name = format!("refs/heads/sqr04-cap-{tier}-{i:04}");
            batch.push_str(&format!("create {name} {head}\n"));
            expected_refs.insert(name);
        }
        repo.run_stdin_batch(repo.path(), &["update-ref", "--stdin"], &batch);
    }

    let size_end = repo.backend_db_bytes(repo.path());
    assert!(size_end > 0, "final footprint must be non-zero");
    let total_added = 256_u64;
    assert!(
        size_end <= size0 + total_added * MAX_PER_REF_GROWTH_BYTES + 8 * 1024 * 1024,
        "footprint grew from {size0} to {size_end} for {total_added} refs (super-linear blow-up)"
    );
    assert!(
        size_end / expected_refs.len() as u64 <= MAX_PER_REF_GROWTH_BYTES,
        "average physical footprint per ref {} exceeds bound",
        size_end / expected_refs.len() as u64
    );

    // Reopen in fresh processes and verify every logical ref and target survived.
    let actual = repo.local_ref_names(repo.path());
    for name in &expected_refs {
        assert!(actual.contains(name), "missing ref after reopen: {name}");
    }
    for name in ["refs/heads/sqr04-cap-a-0000", "refs/heads/sqr04-cap-c-0127"] {
        assert_eq!(repo.head_oid_for_ref(name), head);
    }
    let status = repo.run_ok(repo.path(), &["status", "--short"]);
    assert!(
        status.stdout.is_empty(),
        "clean repo reported dirty status: {}",
        status.stdout
    );
}

#[test]
fn sqr04_multithread_multiprocess_cli_concurrency_safety() {
    let repo = Arc::new(IsolatedRepo::init_new());
    repo.configure_identity();
    fs::write(repo.path().join("base.txt"), b"base\n").expect("write base file");
    repo.run_ok(repo.path(), &["add", "base.txt"]);
    repo.run_ok(repo.path(), &["commit", "-m", "initial"]);

    // Pre-create linked worktrees so concurrent commit writers each own a
    // private index/HEAD while contending on the shared repository store.
    let worktree_count = 3_usize;
    let mut worktrees = Vec::new();
    for w in 0..worktree_count {
        let wt_path = repo.root_path().join(format!("wt-{w}"));
        let branch = format!("sqr04-wt-branch-{w}");
        let wt_str = wt_path.to_str().expect("utf8 worktree path").to_owned();
        repo.run_ok(
            repo.path(),
            &["worktree", "add", wt_str.as_str(), "-b", branch.as_str()],
        );
        worktrees.push(wt_path);
    }

    let config_threads = 4_usize;
    let config_keys_per_thread = 3_usize;
    let branch_threads = 4_usize;
    let branches_per_thread = 4_usize;
    let wt_iters = 2_usize;
    let barrier = Arc::new(Barrier::new(
        config_threads + branch_threads + worktree_count,
    ));

    // Each tuple is (mutating_ops_completed, reader_ops_completed, lock_conflicts).
    let results = thread::scope(|scope| {
        let mut handles = Vec::new();

        for t in 0..config_threads {
            let repo = Arc::clone(&repo);
            let barrier = Arc::clone(&barrier);
            handles.push(scope.spawn(move || -> (usize, usize, usize) {
                barrier.wait();
                let mut conflicts = 0;
                let mut writes_done = 0;
                let mut reads_done = 0;
                for j in 0..config_keys_per_thread {
                    let key = format!("sqr04.load.t{t}.k{j}");
                    let val = format!("v-{t}-{j}");
                    let r = repo
                        .run_retry(
                            repo.path(),
                            &["config", "--local", key.as_str(), val.as_str()],
                        )
                        .expect("concurrent config --local");
                    conflicts += r.lock_conflicts;
                    writes_done += 1;

                    let read = repo
                        .run_retry(repo.path(), &["config", "--local", "--get", key.as_str()])
                        .expect("read back config key");
                    assert_eq!(read.stdout.trim(), val, "config key {key} lost update");
                    conflicts += read.lock_conflicts;
                    reads_done += 1;

                    // Interleave concurrent readers alongside active writers.
                    for args in [
                        &["status", "--short"][..],
                        &["log", "--oneline", "-n", "5"][..],
                        &["for-each-ref", "refs/heads"][..],
                    ] {
                        let out = repo
                            .run_retry(repo.path(), args)
                            .expect("concurrent reader");
                        if args[0] == "log" || args[0] == "for-each-ref" {
                            assert!(!out.stdout.trim().is_empty());
                        }
                        conflicts += out.lock_conflicts;
                        reads_done += 1;
                    }
                }
                (writes_done, reads_done, conflicts)
            }));
        }

        for t in 0..branch_threads {
            let repo = Arc::clone(&repo);
            let barrier = Arc::clone(&barrier);
            handles.push(scope.spawn(move || -> (usize, usize, usize) {
                barrier.wait();
                let mut conflicts = 0;
                for j in 0..branches_per_thread {
                    let refname = format!("refs/heads/sqr04-conc-{t}-{j}");
                    let r = repo
                        .run_retry(repo.path(), &["update-ref", refname.as_str(), "HEAD"])
                        .expect("concurrent update-ref");
                    conflicts += r.lock_conflicts;
                }
                (branches_per_thread, 0, conflicts)
            }));
        }

        for (w, wt_item) in worktrees.iter().enumerate() {
            let repo = Arc::clone(&repo);
            let barrier = Arc::clone(&barrier);
            let wt = wt_item.clone();
            handles.push(scope.spawn(move || -> (usize, usize, usize) {
                barrier.wait();
                let mut conflicts = 0;
                for j in 0..wt_iters {
                    let rel = format!("work-{w}-{j}.txt");
                    fs::write(wt.join(&rel), format!("payload {w} {j}\n"))
                        .expect("write worktree file");
                    let add = repo
                        .run_retry(&wt, &["add", rel.as_str()])
                        .expect("worktree add");
                    conflicts += add.lock_conflicts;
                    let msg = format!("sqr04 worktree {w} commit {j}");
                    let commit = repo
                        .run_retry(&wt, &["commit", "-m", msg.as_str()])
                        .expect("worktree commit");
                    conflicts += commit.lock_conflicts;
                }
                (worktree_count_commit_steps(wt_iters), 0, conflicts)
            }));
        }

        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread must not panic"))
            .collect::<Vec<_>>()
    });

    let writes_done: usize = results.iter().map(|(w, _, _)| *w).sum();
    let reads_done: usize = results.iter().map(|(_, r, _)| *r).sum();
    let total_conflicts: usize = results.iter().map(|(_, _, c)| *c).sum();
    let expected_writes = config_threads * config_keys_per_thread
        + branch_threads * branches_per_thread
        + worktree_count * worktree_count_commit_steps(wt_iters);
    let expected_reads = config_threads * config_keys_per_thread * 4;
    assert_eq!(writes_done, expected_writes, "mutating operations dropped");
    assert_eq!(reads_done, expected_reads, "reader operations dropped");
    eprintln!(
        "SQR-04 concurrency summary: backend={} writes={} reads={} retried_lock_conflicts={}",
        repo.backend, writes_done, reads_done, total_conflicts
    );

    // Reopen from fresh processes and verify every published branch and OID.
    let head = repo.head_oid(repo.path());
    let all_refs = repo.local_ref_names(repo.path());
    for t in 0..branch_threads {
        for j in 0..branches_per_thread {
            let full = format!("refs/heads/sqr04-conc-{t}-{j}");
            assert!(all_refs.contains(&full), "missing published ref {full}");
            assert_eq!(repo.head_oid_for_ref(&full), head);
        }
    }
    for (w, wt) in worktrees.iter().enumerate() {
        let branch = format!("refs/heads/sqr04-wt-branch-{w}");
        assert!(all_refs.contains(&branch));
        let count = repo.run_ok(wt, &["rev-list", "--count", "HEAD"]);
        let commits: usize = count.stdout.trim().parse().expect("rev-list count integer");
        assert_eq!(commits, 1 + wt_iters, "worktree {w} commit count mismatch");
    }
}

const fn worktree_count_commit_steps(iters: usize) -> usize {
    // Each round performs one `add` and one `commit` subprocess (2 writes).
    iters * 2
}

#[cfg(feature = "storage-redb")]
mod redb_store_mvcc {
    use std::{env, process::Child};

    use super::*;

    const ROLE_ENV: &str = "LIBRA_SQR04_STORE_ROLE";
    const DB_ENV: &str = "LIBRA_SQR04_STORE_DB";
    const WORKER_ENV: &str = "LIBRA_SQR04_STORE_WORKER";

    const WRITERS: usize = 3;
    const READERS: usize = 4;
    const WRITER_ITERS: usize = 12;
    const READER_ITERS: usize = 20;

    fn writer_oid(worker: usize, iter: usize) -> String {
        format!("{worker:08x}{iter:08x}{:024x}", 0x5A04_0001_u64)
    }

    fn shared_oid(worker: usize, iter: usize) -> String {
        format!("{worker:08x}{iter:08x}{:024x}", 0x5A04_BEEF_u64)
    }

    async fn run_child(role: &str) {
        let db_path = PathBuf::from(env::var_os(DB_ENV).expect("DB_ENV"));
        let worker_id: usize = env::var(WORKER_ENV)
            .expect("WORKER_ENV")
            .parse()
            .expect("parse worker id");
        match role {
            "writer" => {
                let store = RedbGitStore::open_read_write(&db_path)
                    .expect("writer open_read_write")
                    .with_write_timeout(Duration::from_secs(30));
                let own_key = RefKey::LocalBranch {
                    name: format!("sqr04-store-w{worker_id}"),
                };
                let shared_key = RefKey::LocalBranch {
                    name: "sqr04-store-shared".to_string(),
                };
                for iter in 0..WRITER_ITERS {
                    let cur_own = store.get_ref(&own_key).await.expect("get own ref");
                    let next_own = RefTarget::Direct(writer_oid(worker_id, iter + 1));
                    let applied = store
                        .update_ref_cas(&own_key, cur_own.as_ref(), Some(&next_own), &[])
                        .await
                        .expect("own CAS");
                    assert!(matches!(applied, RefCasOutcome::Applied { .. }));

                    // Optimistic CAS on the contended shared branch; only CAS
                    // conflicts are retried, never swallowed or skipped.
                    let deadline = Instant::now() + CMD_TIMEOUT;
                    loop {
                        assert!(
                            Instant::now() < deadline,
                            "writer {worker_id} shared CAS iteration {iter} timed out"
                        );
                        let cur = store.get_ref(&shared_key).await.expect("get shared ref");
                        let next = RefTarget::Direct(shared_oid(worker_id, iter + 1));
                        match store
                            .update_ref_cas(&shared_key, cur.as_ref(), Some(&next), &[])
                            .await
                            .expect("shared CAS call")
                        {
                            RefCasOutcome::Applied { .. } => break,
                            RefCasOutcome::CasConflict { .. } => {
                                thread::sleep(Duration::from_millis(3));
                            }
                        }
                    }
                }
            }
            "reader" => {
                for _ in 0..READER_ITERS {
                    let store =
                        RedbGitStore::open_read_only(&db_path).expect("reader open_read_only");
                    let refs = store.list_refs(None).await.expect("reader list_refs");
                    assert!(!refs.is_empty(), "reader observed empty ref set");
                    let shared = store
                        .get_ref(&RefKey::LocalBranch {
                            name: "sqr04-store-shared".to_string(),
                        })
                        .await
                        .expect("reader get shared");
                    assert!(shared.is_some(), "reader lost shared ref");
                }
            }
            other => panic!("unknown store role {other}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqr04_redb_git_store_multiprocess_mvcc_and_sizing() {
        if let Ok(role) = env::var(ROLE_ENV) {
            run_child(&role).await;
            return;
        }

        let dir = gc14::Gc14TestEnv::new().expect("redb store identity");
        let storage_dir = dir.root().join(".libra");
        fs::create_dir_all(storage_dir.join("redb")).expect("mkdir redb dir");
        let db_path = storage_dir.join(canonical_git_redb_rel_path(1));
        {
            let seed = RedbGitStore::create(&db_path).expect("create RedbGitStore");
            let shared_key = RefKey::LocalBranch {
                name: "sqr04-store-shared".to_string(),
            };
            let initial = RefTarget::Direct("0000000000000000000000000000000000000001".to_string());
            let out = seed
                .update_ref_cas(&shared_key, None, Some(&initial), &[])
                .await
                .expect("seed shared ref");
            assert!(matches!(out, RefCasOutcome::Applied { .. }));
        }

        let size_before = fs::metadata(&db_path).expect("stat seeded redb").len();
        assert!(size_before > 0);
        let exe = env::current_exe().expect("current test binary");
        let deadline = Instant::now() + CMD_TIMEOUT;
        let mut workers: Vec<(&str, usize, Child)> = Vec::new();
        let result = (|| -> Result<(), String> {
            for (role, count) in [("writer", WRITERS), ("reader", READERS)] {
                for id in 0..count {
                    let stderr = fs::File::create(dir.root().join(format!("{role}-{id}.err")))
                        .map_err(|err| format!("capture store {role} #{id}: {err}"))?;
                    let mut command = Command::new(&exe);
                    dir.apply_isolated_env(&mut command);
                    let child = command
                        .stderr(stderr)
                        .current_dir(dir.root())
                        .arg("--exact")
                        .arg("redb_store_mvcc::sqr04_redb_git_store_multiprocess_mvcc_and_sizing")
                        .arg("--nocapture")
                        .env(ROLE_ENV, role)
                        .env(DB_ENV, &db_path)
                        .env(WORKER_ENV, id.to_string())
                        .stdin(Stdio::null())
                        .spawn()
                        .map_err(|err| format!("spawn store {role} #{id}: {err}"))?;
                    workers.push((role, id, child));
                }
            }

            while !workers.is_empty() {
                for i in (0..workers.len()).rev() {
                    let (role, id, child) = &mut workers[i];
                    let context = format!("store {role} #{id} CAS/list_refs");
                    match child
                        .try_wait()
                        .map_err(|err| format!("poll {context}: {err}"))?
                    {
                        Some(status) => {
                            let stderr =
                                fs::read_to_string(dir.root().join(format!("{role}-{id}.err")))
                                    .map_err(|err| format!("read {context} stderr: {err}"))?;
                            if !status.success()
                                || stderr.contains("panicked at")
                                || stderr.contains("stack backtrace:")
                            {
                                return Err(format!("{context} failed: {status}\n{stderr}"));
                            }
                            workers.swap_remove(i);
                        }
                        None if Instant::now() >= deadline => {
                            return Err(format!("{context} exceeded {CMD_TIMEOUT:?}"));
                        }
                        None => {}
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        })();
        if let Err(error) = result {
            for (_, _, child) in &mut workers {
                let _ = child.kill();
            }
            for (role, id, mut child) in workers {
                if let Err(err) = child.wait() {
                    eprintln!("reap store {role} #{id}: {err}");
                }
            }
            panic!("{error}");
        }

        let size_after = fs::metadata(&db_path).expect("stat final redb").len();
        assert!(size_after > 0);
        assert!(
            size_after < size_before + 64 * 1024 * 1024,
            "redb file growth from {size_before} to {size_after} exceeds MVCC sizing bound"
        );

        // Fresh read-only reopen verifies every CAS-published writer tip and a
        // valid final shared tip with no lost or partially applied updates.
        let verify = RedbGitStore::open_read_only(&db_path).expect("final open_read_only");
        for id in 0..WRITERS {
            let got = verify
                .get_ref(&RefKey::LocalBranch {
                    name: format!("sqr04-store-w{id}"),
                })
                .await
                .expect("read writer ref");
            assert_eq!(
                got,
                Some(RefTarget::Direct(writer_oid(id, WRITER_ITERS))),
                "writer {id} final OID mismatch after reopen"
            );
        }
        let shared = verify
            .get_ref(&RefKey::LocalBranch {
                name: "sqr04-store-shared".to_string(),
            })
            .await
            .expect("read shared ref");
        let valid_shared: Vec<RefTarget> = (0..WRITERS)
            .flat_map(|id| {
                (1..=WRITER_ITERS).map(move |iter| RefTarget::Direct(shared_oid(id, iter)))
            })
            .collect();
        assert!(
            shared
                .as_ref()
                .is_some_and(|t| valid_shared.iter().any(|v| v == t)),
            "shared ref final target is not a published writer OID: {shared:?}"
        );
    }
}
