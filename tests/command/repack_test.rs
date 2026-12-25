//! Integration tests for `repack` and the hidden `pack-objects` plumbing.
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! The central correctness check is that a pack produced by the shared writer
//! round-trips through `index-pack` (i.e. it is a well-formed pack whose trailer
//! checksum matches its bytes) and that objects remain readable after `-d`
//! removes the loose copies. The pre-refactor maintenance writer produced packs
//! that failed exactly this check.
//!
//! M-REPACK R1-R5 (ADR-MX-08, pack lifecycle and `-l`) and M-DELTA D1-D6
//! (ADR-MX-09, delta window/depth) from `docs/development/plan/issues/481.md`
//! are covered by the `repack_matrix_*` / `gc_aggressive_*` tests below.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Output, Stdio},
};

use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::pack::Pack,
};

use super::*;

/// Run the Libra binary feeding `stdin_bytes` on stdin (for `pack-objects`).
fn run_libra_with_stdin(args: &[&str], cwd: &std::path::Path, stdin_bytes: &[u8]) -> Output {
    let mut command = base_libra_command(args, cwd);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut child = command.spawn().expect("failed to spawn libra");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(stdin_bytes)
        .expect("failed to write stdin");
    child.wait_with_output().expect("failed to wait for libra")
}

/// Every loose object id currently on disk under `.libra/objects/`.
fn loose_object_ids(repo: &std::path::Path) -> Vec<String> {
    let objects = repo.join(".libra").join("objects");
    let mut ids = Vec::new();
    let Ok(dirs) = fs::read_dir(&objects) else {
        return ids;
    };
    for dir in dirs.flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        // Object shards are the 2-hex-char directories; skip `pack`, `info`, …
        if name.len() != 2 || !name.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            ids.push(format!("{name}{}", file.file_name().to_string_lossy()));
        }
    }
    ids
}

/// Pack files (`*.pack`) currently in the pack directory.
fn pack_files(repo: &std::path::Path) -> Vec<std::path::PathBuf> {
    let pack_dir = repo.join(".libra").join("objects").join("pack");
    let Ok(entries) = fs::read_dir(&pack_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "pack"))
        .collect()
}

/// Build a repo with a few commits so several loose objects exist.
fn repo_with_history() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    for i in 0..3 {
        fs::write(
            repo.path().join(format!("file{i}.txt")),
            format!("contents number {i}\n"),
        )
        .expect("write file");
        let output = run_libra_command(&["add", &format!("file{i}.txt")], repo.path());
        assert_cli_success(&output, "add file");
        let output = run_libra_command(
            &["commit", "-m", &format!("commit {i}"), "--no-verify"],
            repo.path(),
        );
        assert_cli_success(&output, "commit file");
    }
    repo
}

/// M-OID O3: after `repack` (loose + pack coexistence), every short-OID
/// consumer resolves the same unique prefix to the same object.
#[test]
fn test_short_oid_consumers_after_repack() {
    let repo = repo_with_history();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let full_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let prefix = &full_hash[..10];

    let repack = run_libra_command(&["repack"], repo.path());
    assert_cli_success(&repack, "repack (loose + pack)");

    // cat-file -t
    let out = run_libra_command(&["cat-file", "-t", prefix], repo.path());
    assert_cli_success(&out, "cat-file -t <prefix>");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "commit");

    // log --oneline -1
    let out = run_libra_command(&["log", "--oneline", "-1", prefix], repo.path());
    assert_cli_success(&out, "log --oneline -1 <prefix>");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("commit 2"),
        "log must print the resolved commit, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // show -s --format=%s
    let out = run_libra_command(&["show", "-s", "--format=%s", prefix], repo.path());
    assert_cli_success(&out, "show -s --format=%s <prefix>");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "commit 2");

    // merge-base <prefix> HEAD
    let out = run_libra_command(&["merge-base", prefix, "HEAD"], repo.path());
    assert_cli_success(&out, "merge-base <prefix> HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), full_hash);

    // branch <name> <prefix>
    let out = run_libra_command(&["branch", "mx-consumer", prefix], repo.path());
    assert_cli_success(&out, "branch mx-consumer <prefix>");
    let out = run_libra_command(&["rev-parse", "mx-consumer"], repo.path());
    assert_cli_success(&out, "rev-parse mx-consumer");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), full_hash);

    // rev-parse <prefix>^{tree}
    let out = run_libra_command(&["rev-parse", &format!("{prefix}^{{tree}}")], repo.path());
    assert_cli_success(&out, "rev-parse <prefix>^{tree}");
    let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(tree.len(), 40, "expected full tree hash, got: {tree}");
    assert!(tree.chars().all(|c| c.is_ascii_hexdigit()));

    // restore --source=<prefix> -- <path>
    let out = run_libra_command(
        &["restore", &format!("--source={prefix}"), "--", "file0.txt"],
        repo.path(),
    );
    assert_cli_success(&out, "restore --source=<prefix> -- file0.txt");

    // checkout <prefix> detaches to the commit.
    let out = run_libra_command(&["checkout", prefix], repo.path());
    assert_cli_success(&out, "checkout <prefix>");
    let out = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&out, "rev-parse HEAD after checkout");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), full_hash);
}

#[test]
fn repack_all_delete_produces_valid_pack_and_prunes_loose() {
    let repo = repo_with_history();
    assert!(
        !loose_object_ids(repo.path()).is_empty(),
        "precondition: repo should have loose objects"
    );

    let output = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "repack -a -d");

    // A pack + its index now exist.
    let packs = pack_files(repo.path());
    assert_eq!(packs.len(), 1, "exactly one pack should be written");
    let pack = &packs[0];
    assert!(
        pack.with_extension("idx").exists(),
        "the pack's .idx must be written alongside it"
    );

    // The pack round-trips through index-pack — i.e. it is well-formed and its
    // trailer checksum matches its bytes. The old hand-rolled writer failed here.
    let output = run_libra_command(&["index-pack", pack.to_str().unwrap()], repo.path());
    assert_cli_success(&output, "index-pack must validate the repacked pack");

    // Loose objects were pruned...
    assert!(
        loose_object_ids(repo.path()).is_empty(),
        "-d should remove the loose objects now stored in the pack"
    );
    // ...yet history is still fully readable from the pack.
    let output = run_libra_command(&["log", "--oneline"], repo.path());
    assert_cli_success(&output, "log after repack -d");
    let output = run_libra_command(&["cat-file", "-p", "HEAD"], repo.path());
    assert_cli_success(&output, "cat-file HEAD after repack -d");
}

#[test]
fn repack_is_idempotent_when_nothing_is_loose() {
    let repo = repo_with_history();
    let output = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "first repack");

    // With every reachable object already packed and no loose objects left, a
    // default repack has nothing to do.
    let output = run_libra_command(&["repack"], repo.path());
    assert_cli_success(&output, "second repack");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Nothing new to pack"),
        "expected a no-op message, got: {stdout}"
    );
}

#[test]
fn repack_json_reports_pack_and_counts() {
    let repo = repo_with_history();
    let output = run_libra_command(&["--json", "repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "repack --json");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = serde_json::from_str(&stdout).expect("repack --json must emit valid JSON");
    let data = &value["data"];
    assert!(
        data["pack"]
            .as_str()
            .unwrap_or_default()
            .starts_with("pack-"),
        "json should name the new pack, got: {stdout}"
    );
    assert!(
        data["objects_packed"].as_u64().unwrap_or(0) > 0,
        "json should report a positive object count, got: {stdout}"
    );
}

#[test]
fn repack_outside_repository_fails() {
    let dir = tempdir().expect("tempdir");
    let output = run_libra_command(&["repack"], dir.path());
    assert!(
        !output.status.success(),
        "repack outside a repository must fail"
    );
}

#[test]
fn pack_objects_reads_ids_from_stdin_and_writes_valid_pack() {
    let repo = repo_with_history();
    let ids = loose_object_ids(repo.path());
    assert!(!ids.is_empty(), "need loose objects to pack");
    let stdin = ids.join("\n");

    let output = run_libra_with_stdin(&["pack-objects"], repo.path(), stdin.as_bytes());
    assert!(
        output.status.success(),
        "pack-objects should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().starts_with("pack-"),
        "pack-objects should print the new pack's name, got: {stdout}"
    );

    // The written pack validates through index-pack.
    let packs = pack_files(repo.path());
    assert!(!packs.is_empty(), "pack-objects should write a pack");
    let output = run_libra_command(&["index-pack", packs[0].to_str().unwrap()], repo.path());
    assert_cli_success(&output, "index-pack must validate the pack-objects output");
}

#[test]
fn pack_objects_empty_stdin_fails() {
    let repo = repo_with_history();
    let output = run_libra_with_stdin(&["pack-objects"], repo.path(), b"   \n");
    assert!(
        !output.status.success(),
        "pack-objects with no ids on stdin must fail"
    );
}

// ---------------------------------------------------------------------------
// M-REPACK (ADR-MX-08): pack lifecycle, `-l`, deletion safety.
// ---------------------------------------------------------------------------

/// Whether the loose file for `oid` still exists on disk.
fn loose_object_exists(repo: &Path, oid: &str) -> bool {
    repo.join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..])
        .exists()
}

/// M-REPACK R1 + R5: three consecutive `repack -a -d` runs each leave exactly
/// one pack; the final state round-trips through `fsck`, `verify-pack` and
/// short-SHA resolution.
#[test]
fn repack_matrix_r1_three_all_delete_runs_keep_single_pack() {
    let repo = repo_with_history();

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let full_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    for run in 1..=3 {
        let output = run_libra_command(&["repack", "-a", "-d"], repo.path());
        assert_cli_success(&output, &format!("repack -a -d run {run}"));
        let packs = pack_files(repo.path());
        assert_eq!(packs.len(), 1, "run {run}: exactly one pack must remain");
        assert!(
            packs[0].with_extension("idx").exists(),
            "run {run}: the pack's .idx must sit alongside it"
        );
    }

    // R5: integrity after the full R1 sequence.
    let packs = pack_files(repo.path());
    let idx = packs[0].with_extension("idx");
    let output = run_libra_command(&["verify-pack", idx.to_str().unwrap()], repo.path());
    assert_cli_success(&output, "verify-pack after the R1 sequence");
    let output = run_libra_command(&["fsck"], repo.path());
    assert_cli_success(&output, "fsck after the R1 sequence");
    let prefix = &full_hash[..10];
    let output = run_libra_command(&["rev-parse", prefix], repo.path());
    assert_cli_success(&output, "short SHA resolves after the R1 sequence");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), full_hash);
}

/// M-REPACK R2 (fault injection): the deletion phase refuses while another
/// repository borrows this object store — a fault injected between the durable
/// new pack and the deletion — and everything stays intact: old pack, loose
/// objects, `fsck`.
#[test]
fn repack_matrix_r2_borrower_refusal_keeps_old_packs_and_loose() {
    let base = repo_with_history();
    // A pack that a later `-a -d` would be allowed to delete...
    let output = run_libra_command(&["repack", "-a"], base.path());
    assert_cli_success(&output, "repack -a");
    let packs_before = pack_files(base.path());
    assert_eq!(packs_before.len(), 1, "one pack before the refused run");
    let loose_before = loose_object_ids(base.path());
    assert!(
        !loose_before.is_empty(),
        "loose objects before the refused run"
    );

    // ...now a borrower appears, and the next `-d` must fail BEFORE deleting.
    let dest = tempdir().expect("borrower parent");
    let borrower_path = dest.path().join("borrower");
    let clone = run_libra_command(
        &[
            "clone",
            "--shared",
            base.path().to_str().expect("base path"),
            borrower_path.to_str().expect("borrower path"),
        ],
        dest.path(),
    );
    assert_cli_success(&clone, "clone --shared");

    let output = run_libra_command(&["repack", "-a", "-d"], base.path());
    assert!(
        !output.status.success(),
        "repack -a -d must refuse deletion while a borrower exists"
    );
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        diagnostic.contains("LBR-CONFLICT-002"),
        "the refusal carries the stable conflict code, got: {diagnostic}"
    );

    // The pre-existing pack and every loose object survive...
    for pack in &packs_before {
        assert!(
            pack.exists(),
            "old pack {} must survive the refused deletion",
            pack.display()
        );
    }
    for id in &loose_before {
        assert!(
            loose_object_exists(base.path(), id),
            "loose object {id} must survive the refused deletion"
        );
    }
    // ...and the store is fully healthy (R5).
    let output = run_libra_command(&["fsck"], base.path());
    assert_cli_success(&output, "fsck after the refused repack");

    // The borrower still reads every object through the alternate.
    let kind = run_libra_command(&["cat-file", "-t", "HEAD"], &borrower_path);
    assert_cli_success(&kind, "borrower reads HEAD after the refused repack");
    assert_eq!(String::from_utf8_lossy(&kind.stdout).trim(), "commit");
}

/// M-REPACK R2 (deterministic interruption): after the new pack is durable but
/// before deletion, both packs remain, `fsck` passes, and a rerun converges.
#[test]
fn repack_matrix_r2_interrupted_before_old_pack_delete_keeps_fsck_clean() {
    let repo = repo_with_history();
    assert_cli_success(
        &run_libra_command(&["repack", "-a"], repo.path()),
        "seed repack",
    );
    assert_eq!(pack_files(repo.path()).len(), 1);
    fs::write(repo.path().join("later.txt"), "later\n").expect("write later");
    assert_cli_success(
        &run_libra_command(&["add", "later.txt"], repo.path()),
        "add later",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "later", "--no-verify"], repo.path()),
        "commit later",
    );
    let interrupted = run_libra_command_with_env(
        &["repack", "-a", "-d"],
        repo.path(),
        &[("LIBRA_TEST_REPACK_AFTER_PUBLISH", "1")],
    );
    assert!(!interrupted.status.success(), "R2: injected failure");
    assert!(
        String::from_utf8_lossy(&interrupted.stderr).contains("test-injected repack interruption"),
        "{}",
        String::from_utf8_lossy(&interrupted.stderr)
    );
    assert_eq!(
        pack_files(repo.path()).len(),
        2,
        "R2: old and new packs both survive the interruption"
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], repo.path()),
        "R2: fsck after interruption",
    );
    assert_cli_success(
        &run_libra_command(&["repack", "-a", "-d"], repo.path()),
        "R2: retry converges",
    );
    assert_eq!(pack_files(repo.path()).len(), 1, "R2: one pack after retry");
    assert_cli_success(
        &run_libra_command(&["fsck"], repo.path()),
        "R2: fsck after retry",
    );
}

/// M-REPACK R2 (coverage side): an old pack holding an object the new pack
/// does not contain is NEVER deleted — only fully-covered packs go, and the
/// uncovered object stays readable.
#[test]
fn repack_matrix_r2_partially_covered_pack_is_retained() {
    let repo = repo_with_history();

    // A loose object nothing references, packed on its own.
    fs::write(repo.path().join("orphan.txt"), "orphan payload\n").expect("write orphan");
    let hash = run_libra_command(&["hash-object", "-w", "orphan.txt"], repo.path());
    assert_cli_success(&hash, "hash-object -w");
    let orphan = String::from_utf8_lossy(&hash.stdout).trim().to_string();
    fs::remove_file(repo.path().join("orphan.txt")).expect("remove orphan");

    let output = run_libra_with_stdin(&["pack-objects"], repo.path(), orphan.as_bytes());
    assert!(
        output.status.success(),
        "pack-objects packs the orphan: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let orphan_pack = {
        let packs = pack_files(repo.path());
        assert_eq!(packs.len(), 1, "pack-objects wrote exactly one pack");
        packs[0].clone()
    };

    // `-a` packs every reachable object into a fresh pack; the orphan pack is
    // NOT fully covered (the orphan is unreachable), so it must be retained.
    let output = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "repack -a -d with a partially-covered pack");
    let packs = pack_files(repo.path());
    assert_eq!(packs.len(), 2, "the partially-covered old pack is retained");
    assert!(
        packs.contains(&orphan_pack),
        "the orphan pack must still exist after repack -a -d"
    );

    // The orphan is still readable, and the store is healthy.
    let output = run_libra_command(&["cat-file", "-t", &orphan], repo.path());
    assert_cli_success(&output, "orphan readable after repack");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "blob");
    let output = run_libra_command(&["fsck"], repo.path());
    assert_cli_success(&output, "fsck with the retained orphan pack");
}

/// M-REPACK R3: `-d` without `-a` removes the loose objects it packed but
/// keeps pre-existing packs (git 2.56 keeps them too — empirical baseline).
#[test]
fn repack_matrix_r3_delete_without_all_keeps_old_packs() {
    let repo = repo_with_history();

    let output = run_libra_command(&["repack"], repo.path());
    assert_cli_success(&output, "repack");
    let first_packs = pack_files(repo.path());
    assert_eq!(first_packs.len(), 1, "one pack after the plain repack");
    assert!(
        !loose_object_ids(repo.path()).is_empty(),
        "a plain repack keeps the loose objects on disk"
    );

    // New history adds new loose objects.
    fs::write(repo.path().join("new.txt"), "new\n").expect("write new file");
    let output = run_libra_command(&["add", "new.txt"], repo.path());
    assert_cli_success(&output, "add new.txt");
    let output = run_libra_command(&["commit", "-m", "new", "--no-verify"], repo.path());
    assert_cli_success(&output, "commit new");

    let output = run_libra_command(&["repack", "-d"], repo.path());
    assert_cli_success(&output, "repack -d");
    assert!(
        loose_object_ids(repo.path()).is_empty(),
        "-d removes the loose objects that are now packed"
    );
    assert_eq!(
        pack_files(repo.path()).len(),
        2,
        "the old pack is kept without -a"
    );
    assert!(
        first_packs[0].exists(),
        "the pre-existing pack must still exist"
    );

    // History remains fully readable, and every pack verifies (R5).
    let output = run_libra_command(&["log", "--oneline"], repo.path());
    assert_cli_success(&output, "log after repack -d");
    for pack in &pack_files(repo.path()) {
        let idx = pack.with_extension("idx");
        let output = run_libra_command(&["verify-pack", idx.to_str().unwrap()], repo.path());
        assert_cli_success(&output, "verify-pack after R3");
    }
}

/// M-REPACK R4: `repack -a -d -l` must not pack objects that exist only in
/// the alternate object store; without `-l` the same objects ARE packed.
#[test]
fn repack_matrix_r4_local_skips_alternate_objects() {
    // The alternate holds a commit (and its history) that the borrower
    // reaches only through `alternates`.
    let alt = repo_with_history();
    let alt_head = run_libra_command(&["rev-parse", "HEAD"], alt.path());
    assert_cli_success(&alt_head, "rev-parse HEAD in the alternate");
    let alt_head = String::from_utf8_lossy(&alt_head.stdout).trim().to_string();

    let build_borrower = || {
        let repo = create_committed_repo_via_cli();
        let output = run_libra_command(
            &["alternates", "add", alt.path().to_str().expect("alt path")],
            repo.path(),
        );
        assert_cli_success(&output, "alternates add");
        let output = run_libra_command(
            &["update-ref", "refs/heads/from-alt", &alt_head],
            repo.path(),
        );
        assert_cli_success(&output, "update-ref to the alternate commit");
        repo
    };

    // Control: without -l the alternate's objects land in the local pack.
    let control = build_borrower();
    let output = run_libra_command(&["repack", "-a", "-d"], control.path());
    assert_cli_success(&output, "repack -a -d (no -l)");
    let packs = pack_files(control.path());
    assert_eq!(packs.len(), 1, "control repack writes one pack");
    let idx = packs[0].with_extension("idx");
    let listed = run_libra_command(
        &["verify-pack", "-v", idx.to_str().unwrap()],
        control.path(),
    );
    assert_cli_success(&listed, "verify-pack -v control");
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains(&alt_head),
        "without -l the alternate commit is packed locally"
    );

    // With -l the same repack must skip alternate-only objects entirely.
    let local = build_borrower();
    let output = run_libra_command(&["repack", "-a", "-d", "-l"], local.path());
    assert_cli_success(&output, "repack -a -d -l");
    let packs = pack_files(local.path());
    assert_eq!(packs.len(), 1, "local repack writes one pack");
    let idx = packs[0].with_extension("idx");
    let listed = run_libra_command(&["verify-pack", "-v", idx.to_str().unwrap()], local.path());
    assert_cli_success(&listed, "verify-pack -v local");
    assert!(
        !String::from_utf8_lossy(&listed.stdout).contains(&alt_head),
        "with -l the alternate commit must not be packed"
    );

    // The borrowed ref still resolves through the alternate (R5)...
    let output = run_libra_command(&["cat-file", "-t", &alt_head], local.path());
    assert_cli_success(&output, "borrowed commit readable through the alternate");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "commit");
    // ...and nothing in the alternate's own store was written or deleted.
    assert_eq!(
        pack_files(alt.path()).len(),
        0,
        "the alternate's store must stay untouched"
    );
}

// ---------------------------------------------------------------------------
// Issue #1266: kept-pack selection, writer failure probes, and packed alternates.
// ---------------------------------------------------------------------------

const ISSUE1266_KEEP_SENTINEL: &[u8] = b"issue1266: retain this exact sentinel\n";

struct Issue1266SplitKeepRepo {
    repo: tempfile::TempDir,
    unkept_pack: PathBuf,
    kept_pack: PathBuf,
    kept_oid: String,
    fresh_oid: String,
}

/// Whether the verbose index listing contains the exact object id, rather than
/// an object id that merely shares a prefix or substring with it.
fn issue1266_pack_contains(repo: &Path, pack: &Path, oid: &str) -> bool {
    let idx = pack.with_extension("idx");
    let output = run_libra_command(
        &["verify-pack", "-v", idx.to_str().expect("UTF-8 index path")],
        repo,
    );
    assert_cli_success(&output, "verify-pack -v issue1266 pack");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .any(|candidate| candidate == oid)
}

/// Reproduce the first t7700-repack setup: one pack has every reachable object
/// except file2, and a second pack has only file2 and a non-empty .keep file.
fn issue1266_split_keep_repo() -> Issue1266SplitKeepRepo {
    issue1266_split_keep_repo_impl(false)
}

/// Variant whose old unkept pack also duplicates the object pinned by the kept
/// pack, so deletion needs kept-pack coverage as well as the replacement pack.
fn issue1266_split_keep_repo_with_kept_object_in_unkept_pack() -> Issue1266SplitKeepRepo {
    issue1266_split_keep_repo_impl(true)
}

fn issue1266_split_keep_repo_impl(duplicate_kept_object: bool) -> Issue1266SplitKeepRepo {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("file1"), "one\n").expect("write file1");
    fs::write(repo.path().join("file2"), "two\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1"], repo.path()),
        "add file1",
    );
    assert_cli_success(
        &run_libra_command(&["add", "file2"], repo.path()),
        "add file2",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "issue1266 split packs", "--no-verify"],
            repo.path(),
        ),
        "commit file1 and file2",
    );

    let kept_oid_out = run_libra_command(&["rev-parse", "HEAD:file2"], repo.path());
    assert_cli_success(&kept_oid_out, "resolve file2 blob");
    let kept_oid = String::from_utf8_lossy(&kept_oid_out.stdout)
        .trim()
        .to_string();

    let objects_out = run_libra_command(&["rev-list", "--objects", "--all"], repo.path());
    assert_cli_success(&objects_out, "rev-list --objects --all");
    let objects = String::from_utf8(objects_out.stdout).expect("UTF-8 rev-list output");
    let mut without_file2 = String::new();
    let mut file2_only = String::new();
    for line in objects.lines() {
        if line.contains("file2") {
            file2_only.push_str(line);
            file2_only.push('\n');
        } else {
            without_file2.push_str(line);
            without_file2.push('\n');
        }
    }
    assert!(!without_file2.is_empty(), "the unkept pack needs objects");
    assert_eq!(
        file2_only.lines().count(),
        1,
        "only the file2 blob belongs in the kept pack"
    );
    if duplicate_kept_object {
        without_file2.push_str(&file2_only);
    }

    let first = run_libra_with_stdin(&["pack-objects"], repo.path(), without_file2.as_bytes());
    assert_cli_success(&first, "pack all objects except file2");
    let unkept_pack = {
        let packs = pack_files(repo.path());
        assert_eq!(packs.len(), 1, "first split pack was published");
        packs[0].clone()
    };

    let second = run_libra_with_stdin(&["pack-objects"], repo.path(), file2_only.as_bytes());
    assert_cli_success(&second, "pack only file2");
    let kept_pack = pack_files(repo.path())
        .into_iter()
        .find(|pack| pack != &unkept_pack)
        .expect("second split pack was published");
    assert!(unkept_pack.with_extension("idx").exists());
    assert!(kept_pack.with_extension("idx").exists());
    assert!(issue1266_pack_contains(repo.path(), &kept_pack, &kept_oid));
    assert_eq!(
        issue1266_pack_contains(repo.path(), &unkept_pack, &kept_oid),
        duplicate_kept_object,
        "the fixture must control whether the old unkept pack duplicates the kept object"
    );
    fs::write(kept_pack.with_extension("keep"), ISSUE1266_KEEP_SENTINEL)
        .expect("write issue1266 .keep sentinel");

    // Force a real replacement: this reachable commit did not exist when either
    // split pack was written, so a no-op cannot satisfy the result assertions.
    fs::write(repo.path().join("fresh"), "fresh\n").expect("write fresh file");
    assert_cli_success(
        &run_libra_command(&["add", "fresh"], repo.path()),
        "add fresh file after split packs",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "issue1266 fresh commit", "--no-verify"],
            repo.path(),
        ),
        "commit fresh object after split packs",
    );
    let fresh_oid_out = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&fresh_oid_out, "resolve fresh commit");
    let fresh_oid = String::from_utf8_lossy(&fresh_oid_out.stdout)
        .trim()
        .to_string();
    assert!(!issue1266_pack_contains(
        repo.path(),
        &unkept_pack,
        &fresh_oid,
    ));

    Issue1266SplitKeepRepo {
        repo,
        unkept_pack,
        kept_pack,
        kept_oid,
        fresh_oid,
    }
}

/// Assert the Git-compatible result shared by `repack -a -d` and the pinned
/// t7700 `repack -A -d -l` case. In particular, the kept object must not be
/// duplicated into the replacement pack.
fn issue1266_assert_split_keep_result(
    fixture: &Issue1266SplitKeepRepo,
    output: &Output,
    command: &str,
    kept_pack_bytes: &[u8],
    kept_idx_bytes: &[u8],
) {
    assert_cli_success(output, command);
    assert_eq!(
        fs::read(&fixture.kept_pack).expect("read retained kept pack"),
        kept_pack_bytes,
        "the kept pack bytes must not be rewritten"
    );
    assert_eq!(
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read retained kept index"),
        kept_idx_bytes,
        "the kept index bytes must not be rewritten"
    );
    assert_eq!(
        fs::read(fixture.kept_pack.with_extension("keep")).expect("read retained .keep"),
        ISSUE1266_KEEP_SENTINEL,
        "the .keep sentinel must survive with unchanged contents"
    );

    let packs = pack_files(fixture.repo.path());
    assert_eq!(
        packs.len(),
        2,
        "one kept pack and one replacement pack must remain"
    );
    let replacement = packs
        .iter()
        .find(|pack| pack.as_path() != fixture.kept_pack.as_path())
        .expect("replacement pack exists");
    assert!(
        replacement.with_extension("idx").exists(),
        "replacement index must be published"
    );
    // The fresh commit forces different replacement bytes and therefore a new
    // content-derived path; reusing the original pack would prove a no-op.
    assert_ne!(
        replacement.as_path(),
        fixture.unkept_pack.as_path(),
        "the fresh commit must produce a changed replacement pack"
    );
    assert!(
        !fixture.unkept_pack.exists(),
        "the fully covered unkept pack must be removed"
    );
    assert!(
        !fixture.unkept_pack.with_extension("idx").exists(),
        "the fully covered unkept index must be removed"
    );
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        replacement,
        &fixture.fresh_oid,
    ));
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &fixture.kept_pack,
        &fixture.kept_oid,
    ));
    assert!(
        !issue1266_pack_contains(fixture.repo.path(), replacement, &fixture.kept_oid),
        "the kept object must not occur in any other pack (t7700-repack.sh#1)"
    );

    let readable = run_libra_command(&["cat-file", "-p", &fixture.kept_oid], fixture.repo.path());
    assert_cli_success(&readable, "kept object remains readable");
    assert_eq!(readable.stdout, b"two\n");
    assert_cli_success(
        &run_libra_command(&["log", "--oneline"], fixture.repo.path()),
        "reachable history remains readable",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], fixture.repo.path()),
        "object store remains consistent",
    );
}

#[test]
fn issue1266_repack_all_delete_keep_pack_and_sentinel_survive() {
    let fixture = issue1266_split_keep_repo();
    let kept_pack_bytes = fs::read(&fixture.kept_pack).expect("read original kept pack");
    let kept_idx_bytes =
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read original kept index");
    let output = run_libra_command(&["repack", "-a", "-d"], fixture.repo.path());
    issue1266_assert_split_keep_result(
        &fixture,
        &output,
        "issue1266 repack -a -d with .keep",
        &kept_pack_bytes,
        &kept_idx_bytes,
    );
}

#[test]
fn issue1266_t7700_keep_pack_object_is_not_duplicated() {
    let fixture = issue1266_split_keep_repo();
    let kept_pack_bytes = fs::read(&fixture.kept_pack).expect("read original kept pack");
    let kept_idx_bytes =
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read original kept index");
    let output = run_libra_command(&["repack", "-A", "-d", "-l"], fixture.repo.path());
    issue1266_assert_split_keep_result(
        &fixture,
        &output,
        "issue1266 t7700 repack -A -d -l",
        &kept_pack_bytes,
        &kept_idx_bytes,
    );
}

#[test]
fn issue1266_repack_all_delete_kept_pack_counts_as_old_pack_coverage() {
    let fixture = issue1266_split_keep_repo_with_kept_object_in_unkept_pack();
    let kept_pack_bytes = fs::read(&fixture.kept_pack).expect("read original kept pack");
    let kept_idx_bytes =
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read original kept index");
    let output = run_libra_command(&["repack", "-a", "-d"], fixture.repo.path());
    issue1266_assert_split_keep_result(
        &fixture,
        &output,
        "issue1266 repack -a -d with kept object duplicated in old pack",
        &kept_pack_bytes,
        &kept_idx_bytes,
    );
}

#[test]
fn issue1266_repack_revalidation_fails_closed_for_damaged_kept_providers() {
    for (mode, expected_code) in [
        ("missing-pack", "LBR-IO-001"),
        ("missing-index", "LBR-IO-001"),
        ("corrupt-pack", "LBR-REPO-002"),
        ("corrupt-index", "LBR-REPO-002"),
        ("mismatched-index", "LBR-REPO-002"),
        ("substitute-valid-pair", "LBR-REPO-002"),
    ] {
        let fixture = issue1266_split_keep_repo_with_kept_object_in_unkept_pack();
        let kept_idx = fixture.kept_pack.with_extension("idx");
        let unkept_idx = fixture.unkept_pack.with_extension("idx");
        let kept_pack_bytes = fs::read(&fixture.kept_pack).expect("read original kept pack");
        let kept_idx_bytes = fs::read(&kept_idx).expect("read original kept index");
        let unkept_pack_bytes = fs::read(&fixture.unkept_pack).expect("read original unkept pack");
        let unkept_idx_bytes = fs::read(&unkept_idx).expect("read original unkept index");
        let loose_before: HashMap<PathBuf, Vec<u8>> = loose_object_ids(fixture.repo.path())
            .into_iter()
            .map(|oid| {
                let path = fixture
                    .repo
                    .path()
                    .join(".libra/objects")
                    .join(&oid[..2])
                    .join(&oid[2..]);
                let bytes = fs::read(&path).expect("read original loose object");
                (path, bytes)
            })
            .collect();
        assert!(
            !loose_before.is_empty(),
            "{mode}: the fixture must include loose objects"
        );
        let donor_pack = if mode == "substitute-valid-pair" {
            let packed = run_libra_with_stdin(
                &["pack-objects"],
                fixture.repo.path(),
                format!("{}\n", fixture.fresh_oid).as_bytes(),
            );
            assert_cli_success(&packed, "write valid replacement donor pack");
            let donor = pack_files(fixture.repo.path())
                .into_iter()
                .find(|pack| pack != &fixture.unkept_pack && pack != &fixture.kept_pack)
                .expect("fresh-only donor pack must be published");
            assert!(!issue1266_pack_contains(
                fixture.repo.path(),
                &donor,
                &fixture.kept_oid,
            ));
            Some(donor)
        } else if mode == "mismatched-index" {
            Some(fixture.unkept_pack.clone())
        } else {
            None
        };
        let donor = donor_pack
            .as_ref()
            .map(|path| path.to_str().expect("UTF-8 donor pack path"));
        let mut env = vec![("LIBRA_TEST_REPACK_DAMAGE_KEPT_PROVIDER", mode)];
        if let Some(donor) = donor {
            env.push(("LIBRA_TEST_REPACK_KEPT_PROVIDER_DONOR", donor));
        }

        // The failpoint runs after kept-pack selection and replacement publication,
        // under the exclusive deletion lock but immediately before revalidation.
        let output = run_libra_command_with_env(&["repack", "-a", "-d"], fixture.repo.path(), &env);
        assert!(
            !output.status.success(),
            "{mode}: revalidation must reject the damaged kept provider"
        );
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            diagnostic.contains("failed to revalidate kept pack")
                && diagnostic.contains(expected_code),
            "{mode}: revalidation error must remain visible, got: {diagnostic}"
        );
        assert!(
            fixture.unkept_pack.exists() && unkept_idx.exists(),
            "{mode}: the old unkept provider must survive the refused deletion"
        );
        assert_eq!(
            fs::read(&fixture.unkept_pack).expect("read retained unkept pack"),
            unkept_pack_bytes,
            "{mode}: the old unkept pack bytes must remain unchanged"
        );
        assert_eq!(
            fs::read(&unkept_idx).expect("read retained unkept index"),
            unkept_idx_bytes,
            "{mode}: the old unkept index bytes must remain unchanged"
        );
        for (path, bytes) in &loose_before {
            assert_eq!(
                fs::read(path).expect("read retained loose object"),
                *bytes,
                "{mode}: loose object '{}' must remain unchanged",
                path.display()
            );
        }

        // Restore the original provider pair; all remaining packs must then
        // support a clean fsck.
        fs::write(&fixture.kept_pack, kept_pack_bytes).expect("restore kept pack");
        fs::write(&kept_idx, kept_idx_bytes).expect("restore kept index");
        assert_cli_success(
            &run_libra_command(&["fsck"], fixture.repo.path()),
            &format!("fsck after repairing injected {mode}"),
        );
    }
}

#[test]
fn issue1266_valid_provider_replacement() {
    let fixture = issue1266_split_keep_repo_with_kept_object_in_unkept_pack();
    let packed = run_libra_with_stdin(
        &["pack-objects"],
        fixture.repo.path(),
        format!("{}\n{}\n", fixture.fresh_oid, fixture.kept_oid).as_bytes(),
    );
    assert_cli_success(
        &packed,
        "write provider donor retaining the selected object",
    );
    let donor = pack_files(fixture.repo.path())
        .into_iter()
        .find(|pack| pack != &fixture.unkept_pack && pack != &fixture.kept_pack)
        .expect("selected-object donor pack must be published");
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &donor,
        &fixture.kept_oid,
    ));
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &donor,
        &fixture.fresh_oid,
    ));
    let donor_pack_bytes = fs::read(&donor).expect("read selected-object donor pack");
    let donor_idx_bytes = fs::read(donor.with_extension("idx")).expect("read donor index");

    let output = run_libra_command_with_env(
        &["repack", "-a", "-d"],
        fixture.repo.path(),
        &[
            (
                "LIBRA_TEST_REPACK_DAMAGE_KEPT_PROVIDER",
                "substitute-valid-pair",
            ),
            (
                "LIBRA_TEST_REPACK_KEPT_PROVIDER_DONOR",
                donor.to_str().expect("UTF-8 donor path"),
            ),
        ],
    );
    assert_cli_success(
        &output,
        "a valid provider pair retaining every selected object must be accepted",
    );
    assert_eq!(
        fs::read(&fixture.kept_pack).expect("read replaced kept pack"),
        donor_pack_bytes
    );
    assert_eq!(
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read replaced kept index"),
        donor_idx_bytes
    );
    assert_eq!(
        fs::read(fixture.kept_pack.with_extension("keep")).expect("read retained .keep"),
        ISSUE1266_KEEP_SENTINEL
    );
    assert!(
        !fixture.unkept_pack.exists() && !donor.exists(),
        "covered old providers must be removed after successful revalidation"
    );
    assert_eq!(pack_files(fixture.repo.path()).len(), 2);
    let readable = run_libra_command(&["cat-file", "-p", &fixture.kept_oid], fixture.repo.path());
    assert_cli_success(
        &readable,
        "selected object remains readable after valid replacement",
    );
    assert_eq!(readable.stdout, b"two\n");
    assert_cli_success(
        &run_libra_command(&["fsck"], fixture.repo.path()),
        "object store remains consistent after valid provider replacement",
    );
}

#[test]
fn issue1266_provider_oid_binding() {
    let fixture = issue1266_split_keep_repo();
    let packed = run_libra_with_stdin(
        &["pack-objects"],
        fixture.repo.path(),
        format!("{}\n", fixture.fresh_oid).as_bytes(),
    );
    assert_cli_success(&packed, "write second kept provider");
    let second = pack_files(fixture.repo.path())
        .into_iter()
        .find(|pack| pack != &fixture.unkept_pack && pack != &fixture.kept_pack)
        .expect("second kept provider must be published");
    fs::write(second.with_extension("keep"), ISSUE1266_KEEP_SENTINEL)
        .expect("pin second kept provider");
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &second,
        &fixture.fresh_oid,
    ));
    assert!(!issue1266_pack_contains(
        fixture.repo.path(),
        &second,
        &fixture.kept_oid,
    ));

    let unkept_idx = fixture.unkept_pack.with_extension("idx");
    let unkept_pack_bytes = fs::read(&fixture.unkept_pack).expect("read original unkept pack");
    let unkept_idx_bytes = fs::read(&unkept_idx).expect("read original unkept index");
    let loose_before: HashMap<PathBuf, Vec<u8>> = loose_object_ids(fixture.repo.path())
        .into_iter()
        .map(|oid| {
            let path = fixture
                .repo
                .path()
                .join(".libra/objects")
                .join(&oid[..2])
                .join(&oid[2..]);
            let bytes = fs::read(&path).expect("read original loose object");
            (path, bytes)
        })
        .collect();

    let output = run_libra_command_with_env(
        &["repack", "-a", "-d"],
        fixture.repo.path(),
        &[(
            "LIBRA_TEST_REPACK_DAMAGE_KEPT_PROVIDER",
            "swap-provider-pairs",
        )],
    );
    assert!(
        !output.status.success(),
        "swapped provider OIDs must fail closed"
    );
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        diagnostic.contains("selected object(s) are no longer present")
            && diagnostic.contains("LBR-REPO-002"),
        "per-provider selected-OID error must remain visible, got: {diagnostic}"
    );
    // A union-only validator would accept this swap; each provider must fail its own selected set.
    assert!(!issue1266_pack_contains(
        fixture.repo.path(),
        &fixture.kept_pack,
        &fixture.kept_oid,
    ));
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &fixture.kept_pack,
        &fixture.fresh_oid,
    ));
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &second,
        &fixture.kept_oid,
    ));
    assert_eq!(
        fs::read(&fixture.unkept_pack).expect("old unkept pack must survive"),
        unkept_pack_bytes
    );
    assert_eq!(
        fs::read(&unkept_idx).expect("old unkept index must survive"),
        unkept_idx_bytes
    );
    for (path, bytes) in &loose_before {
        assert_eq!(
            fs::read(path).expect("loose object must survive refused deletion"),
            *bytes,
            "loose object '{}' changed",
            path.display()
        );
    }
    assert_cli_success(
        &run_libra_command(&["fsck"], fixture.repo.path()),
        "swapped pairs remain valid even though their selected OIDs moved",
    );
}

#[test]
fn issue1266_repack_empty_replacement_revalidates_sha256_kept_provider() {
    let root = tempdir().expect("SHA-256 kept-provider root");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("create SHA-256 repository directory");
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], &repo),
        "init SHA-256 repository",
    );
    configure_identity_via_cli(&repo);
    fs::write(repo.join("tracked.txt"), "sha256 kept provider\n")
        .expect("write SHA-256 tracked file");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &repo),
        "add SHA-256 tracked file",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "SHA-256 kept provider", "--no-verify"],
            &repo,
        ),
        "commit SHA-256 tracked file",
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], &repo);
    assert_cli_success(&head, "resolve SHA-256 HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_eq!(head_oid.len(), 64, "fixture must use SHA-256");
    let redundant =
        run_libra_with_stdin(&["pack-objects"], &repo, format!("{head_oid}\n").as_bytes());
    assert_cli_success(&redundant, "pack a redundant SHA-256 commit");
    let redundant_pack = {
        let packs = pack_files(&repo);
        assert_eq!(packs.len(), 1, "one redundant SHA-256 pack must exist");
        packs[0].clone()
    };
    assert_cli_success(
        &run_libra_command(&["repack", "-a"], &repo),
        "pack complete SHA-256 reachability before pinning",
    );
    let packs = pack_files(&repo);
    assert_eq!(
        packs.len(),
        2,
        "redundant and full SHA-256 packs must exist"
    );
    let kept_pack = packs
        .iter()
        .find(|pack| **pack != redundant_pack)
        .expect("full SHA-256 pack must differ from the redundant pack")
        .clone();
    fs::write(kept_pack.with_extension("keep"), ISSUE1266_KEEP_SENTINEL).expect("pin SHA-256 pack");
    let kept_pack_bytes = fs::read(&kept_pack).expect("read SHA-256 kept pack");
    let kept_idx_bytes =
        fs::read(kept_pack.with_extension("idx")).expect("read SHA-256 kept index");

    let output = run_libra_command_with_env(
        &["repack", "-a", "-d"],
        &repo,
        &[("LIBRA_TEST_REPACK_FORCE_SHA1_FOR_KEPT_VALIDATION", "1")],
    );
    assert_cli_success(
        &output,
        "empty replacement must restore the selected SHA-256 kind before validation",
    );
    assert!(
        !redundant_pack.exists() && !redundant_pack.with_extension("idx").exists(),
        "reaching the deletion phase must remove the redundant unkept provider"
    );
    assert_eq!(pack_files(&repo), vec![kept_pack.clone()]);
    assert_eq!(
        fs::read(&kept_pack).expect("read retained SHA-256 pack"),
        kept_pack_bytes
    );
    assert_eq!(
        fs::read(kept_pack.with_extension("idx")).expect("read retained SHA-256 index"),
        kept_idx_bytes
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &head_oid], &repo),
        "SHA-256 HEAD remains readable",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &repo),
        "SHA-256 object store remains consistent",
    );
}

#[test]
fn issue1266_repack_all_delete_empty_replacement_removes_kept_covered_old_packs() {
    let fixture = issue1266_split_keep_repo();
    fs::remove_file(fixture.kept_pack.with_extension("keep"))
        .expect("unpin the original split pack before building the full pack");
    assert_cli_success(
        &run_libra_command(&["repack", "-a"], fixture.repo.path()),
        "pack complete reachability before pinning the full pack",
    );
    let full_kept_pack = pack_files(fixture.repo.path())
        .into_iter()
        .find(|pack| pack != &fixture.unkept_pack && pack != &fixture.kept_pack)
        .expect("full pack must differ from both split packs");
    fs::write(
        full_kept_pack.with_extension("keep"),
        ISSUE1266_KEEP_SENTINEL,
    )
    .expect("pin the full reachable pack");
    let kept_pack_bytes = fs::read(&full_kept_pack).expect("read full kept pack");
    let kept_idx_bytes =
        fs::read(full_kept_pack.with_extension("idx")).expect("read full kept index");

    let output = run_libra_command(&["repack", "-a", "-d"], fixture.repo.path());
    assert_cli_success(
        &output,
        "empty -a -d replacement still removes old packs covered by a kept pack",
    );
    for old_pack in [&fixture.unkept_pack, &fixture.kept_pack] {
        assert!(!old_pack.exists(), "covered old pack must be removed");
        assert!(
            !old_pack.with_extension("idx").exists(),
            "covered old index must be removed"
        );
    }
    assert_eq!(
        pack_files(fixture.repo.path()),
        vec![full_kept_pack.clone()],
        "only the full kept pack remains; no replacement is necessary"
    );
    assert_eq!(
        fs::read(&full_kept_pack).expect("read retained full pack"),
        kept_pack_bytes
    );
    assert_eq!(
        fs::read(full_kept_pack.with_extension("idx")).expect("read retained full index"),
        kept_idx_bytes
    );
    assert_eq!(
        fs::read(full_kept_pack.with_extension("keep")).expect("read retained full sentinel"),
        ISSUE1266_KEEP_SENTINEL
    );
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &full_kept_pack,
        &fixture.fresh_oid,
    ));
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &full_kept_pack,
        &fixture.kept_oid,
    ));
    assert_cli_success(
        &run_libra_command(&["cat-file", "-p", &fixture.kept_oid], fixture.repo.path()),
        "kept object remains readable after empty-replacement deletion",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], fixture.repo.path()),
        "object store remains consistent after empty-replacement deletion",
    );
}

#[test]
fn issue1266_repack_all_delete_unpinned_provider_is_not_deleted() {
    let fixture = issue1266_split_keep_repo_with_kept_object_in_unkept_pack();
    let kept_pack_bytes = fs::read(&fixture.kept_pack).expect("read original kept pack");
    let kept_idx_bytes =
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read original kept index");

    let output = run_libra_command_with_env(
        &["repack", "-a", "-d"],
        fixture.repo.path(),
        &[("LIBRA_TEST_REPACK_UNPIN_KEPT_PROVIDERS", "1")],
    );
    assert_cli_success(
        &output,
        "provider remains protected when its sentinel is released after selection",
    );
    assert!(!fixture.kept_pack.with_extension("keep").exists());
    assert_eq!(
        fs::read(&fixture.kept_pack).expect("read retained provider pack"),
        kept_pack_bytes
    );
    assert_eq!(
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read retained provider index"),
        kept_idx_bytes
    );
    assert!(!fixture.unkept_pack.exists());
    assert!(!fixture.unkept_pack.with_extension("idx").exists());

    let packs = pack_files(fixture.repo.path());
    assert_eq!(packs.len(), 2, "provider and replacement packs must remain");
    let replacement = packs
        .iter()
        .find(|pack| pack.as_path() != fixture.kept_pack.as_path())
        .expect("replacement pack exists");
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        replacement,
        &fixture.fresh_oid,
    ));
    assert!(issue1266_pack_contains(
        fixture.repo.path(),
        &fixture.kept_pack,
        &fixture.kept_oid,
    ));
    assert!(!issue1266_pack_contains(
        fixture.repo.path(),
        replacement,
        &fixture.kept_oid,
    ));
    assert_cli_success(
        &run_libra_command(&["cat-file", "-p", &fixture.kept_oid], fixture.repo.path()),
        "provider object remains readable after the unpin race",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], fixture.repo.path()),
        "object store remains consistent after the unpin race",
    );
}

#[test]
fn issue1266_uppercase_all_delete_does_not_loosen_retained_kept_object() {
    let fixture = issue1266_split_keep_repo_with_kept_object_in_unkept_pack();
    let kept_loose = fixture
        .repo
        .path()
        .join(".libra/objects")
        .join(&fixture.kept_oid[..2])
        .join(&fixture.kept_oid[2..]);
    fs::remove_file(&kept_loose).expect("remove pre-existing loose kept object");
    let kept_pack_bytes = fs::read(&fixture.kept_pack).expect("read original kept pack");
    let kept_idx_bytes =
        fs::read(fixture.kept_pack.with_extension("idx")).expect("read original kept index");

    let output = run_libra_command(&["repack", "-A", "-d", "-l"], fixture.repo.path());
    issue1266_assert_split_keep_result(
        &fixture,
        &output,
        "issue1266 repack -A -d -l with kept object duplicated in old pack",
        &kept_pack_bytes,
        &kept_idx_bytes,
    );
    assert!(
        !kept_loose.exists(),
        "an object retained by the kept pack must not be materialized as loose"
    );
}

#[test]
fn issue1266_uppercase_all_delete_empty_replacement_still_processes_old_packs() {
    let (repo, orphan_oid, old_pack) = repo_with_packed_orphan_only();
    assert_cli_success(
        &run_libra_command(&["repack", "-a"], repo.path()),
        "pack all reachable objects before pinning them",
    );
    let packs = pack_files(repo.path());
    assert_eq!(packs.len(), 2, "reachable and orphan packs must exist");
    let kept_pack = packs
        .iter()
        .find(|pack| pack.as_path() != old_pack.as_path())
        .expect("reachable pack exists")
        .to_path_buf();
    fs::write(kept_pack.with_extension("keep"), ISSUE1266_KEEP_SENTINEL)
        .expect("pin every reachable object");
    let kept_pack_bytes = fs::read(&kept_pack).expect("read reachable kept pack");
    let kept_idx_bytes =
        fs::read(kept_pack.with_extension("idx")).expect("read reachable kept index");
    assert!(!loose_object_exists(repo.path(), &orphan_oid));

    let output = run_libra_command(&["repack", "-A", "-d"], repo.path());
    assert_cli_success(
        &output,
        "issue1266 repack -A -d with empty replacement input",
    );
    assert!(
        loose_object_exists(repo.path(), &orphan_oid),
        "unreachable old-pack work must still be loosened without a replacement"
    );
    assert!(!old_pack.exists(), "processed old pack must be removed");
    assert!(
        !old_pack.with_extension("idx").exists(),
        "processed old index must be removed"
    );
    assert_eq!(pack_files(repo.path()), vec![kept_pack.clone()]);
    assert_eq!(
        fs::read(&kept_pack).expect("read retained reachable pack"),
        kept_pack_bytes
    );
    assert_eq!(
        fs::read(kept_pack.with_extension("idx")).expect("read retained reachable index"),
        kept_idx_bytes
    );
}

/// Snapshot every regular file below the local object store, including packs,
/// indexes, alternates metadata, and borrower registrations.
fn issue1266_object_store_snapshot(repo: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, directory: &Path, snapshot: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries = fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
            .map(|entry| entry.expect("read object-store directory entry"))
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let file_type = entry.file_type().expect("object-store entry type");
            if file_type.is_dir() {
                visit(root, &path, snapshot);
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .expect("snapshot entry is below the object store")
                    .to_path_buf();
                snapshot.push((relative, fs::read(&path).expect("read object-store file")));
            }
        }
    }

    let objects = repo.join(".libra").join("objects");
    let mut snapshot = Vec::new();
    visit(&objects, &objects, &mut snapshot);
    snapshot
}

#[test]
fn issue1266_repack_all_delete_packed_alternate_is_read_only() {
    let alt = repo_with_history();
    let alt_head_out = run_libra_command(&["rev-parse", "HEAD"], alt.path());
    assert_cli_success(&alt_head_out, "resolve packed alternate HEAD");
    let alt_head = String::from_utf8_lossy(&alt_head_out.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["repack", "-a", "-d"], alt.path()),
        "pack the alternate before registering it",
    );
    assert_eq!(pack_files(alt.path()).len(), 1);
    assert!(loose_object_ids(alt.path()).is_empty());

    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &[
                "alternates",
                "add",
                alt.path().to_str().expect("UTF-8 alt path"),
            ],
            repo.path(),
        ),
        "register packed alternate",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/heads/from-alt", &alt_head],
            repo.path(),
        ),
        "reference packed alternate history",
    );
    let before = issue1266_object_store_snapshot(alt.path());

    let output = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "issue1266 repack -a -d with packed alternate");
    let local_packs = pack_files(repo.path());
    assert_eq!(local_packs.len(), 1, "borrower writes one local pack");
    assert!(
        issue1266_pack_contains(repo.path(), &local_packs[0], &alt_head),
        "without -l, the borrowed commit is included in the local pack"
    );
    let readable = run_libra_command(&["cat-file", "-t", &alt_head], repo.path());
    assert_cli_success(&readable, "borrowed packed object remains readable");
    assert_eq!(String::from_utf8_lossy(&readable.stdout).trim(), "commit");
    assert_eq!(
        issue1266_object_store_snapshot(alt.path()),
        before,
        "repack must not create, rewrite, or remove any alternate object-store file"
    );
}

// ---------------------------------------------------------------------------
// M-DELTA (ADR-MX-09): delta window/depth forwarding and validation.
// ---------------------------------------------------------------------------

/// Build a repository whose history contains three near-duplicate large blob
/// versions (long shared prefix, small per-version tail) — the corpus for
/// M-DELTA D1/D2: `--window > 0` must delta-compress it, `--window=0` must not.
fn repo_with_duplicate_blob_versions() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let versions: [&[usize]; 3] = [&[], &[100, 1500], &[100, 1500, 2000, 2500]];
    for (version, changed) in versions.iter().enumerate() {
        let mut body = String::new();
        for line in 0..2000 {
            if changed.contains(&line) {
                body.push_str(&format!("line {line:06} CHANGED in version {version}\n"));
            } else {
                body.push_str("line 000000 shared filler content for delta compression\n");
            }
        }
        fs::write(repo.path().join("big.txt"), &body).expect("write big file");
        let output = run_libra_command(&["add", "big.txt"], repo.path());
        assert_cli_success(&output, "add big.txt");
        let output = run_libra_command(
            &["commit", "-m", &format!("version {version}"), "--no-verify"],
            repo.path(),
        );
        assert_cli_success(&output, "commit big.txt version");
    }
    repo
}

/// Per-entry delta statistics of a pack file, obtained by walking the raw
/// entries with git-internal's pack decoder (the same one the object store
/// uses to read packs).
struct PackDeltaStats {
    #[allow(dead_code)] // kept for diagnostics alongside the assertions
    objects: usize,
    deltas: usize,
    max_chain: usize,
}

/// Scan a pack's raw entries and count delta objects and the longest delta
/// chain. The matching index supplies object-id → pack-offset mapping so
/// REF_DELTA bases (which are named by hash) resolve to their entry's chain
/// length. Sha1 repositories only (every test repository above uses the
/// default object format).
fn scan_pack_delta_stats(pack_path: &Path, idx_path: &Path) -> PackDeltaStats {
    let file = fs::File::open(pack_path).expect("open pack file");
    let mut reader = io::BufReader::new(file);
    let mut header = [0u8; 12];
    reader.read_exact(&mut header).expect("read pack header");
    assert_eq!(&header[..4], b"PACK", "pack magic");
    let object_count = u32::from_be_bytes(header[8..12].try_into().expect("object count")) as usize;

    let idx_bytes = fs::read(idx_path).expect("read pack index");
    let idx = git_internal::internal::pack::pack_index::parse_idx_v2(&idx_bytes, HashKind::Sha1)
        .expect("parse pack index v2");
    let offset_by_hash: HashMap<ObjectHash, usize> = idx
        .entries
        .iter()
        .map(|entry| (entry.hash, entry.offset as usize))
        .collect();

    // Bases are decoded before the deltas that reference them, so walking the
    // entries in order lets us resolve every base's chain length.
    let mut chain_by_offset: HashMap<usize, usize> = HashMap::new();
    let mut offset = 12usize;
    let mut deltas = 0usize;
    let mut max_chain = 0usize;
    for _ in 0..object_count {
        let entry_offset = offset;
        let obj = Pack::decode_pack_object_with_kind(HashKind::Sha1, &mut reader, &mut offset)
            .expect("decode pack entry")
            .expect("object count matches entries");
        if obj.is_delta_in_pack {
            deltas += 1;
            let base_chain = if let Some(base_offset) = obj.offset_delta() {
                chain_by_offset.get(&base_offset).copied().unwrap_or(0)
            } else if let Some(base_hash) = obj.hash_delta() {
                offset_by_hash
                    .get(&base_hash)
                    .and_then(|base| chain_by_offset.get(base).copied())
                    .unwrap_or(0)
            } else {
                0
            };
            let chain = base_chain + 1;
            chain_by_offset.insert(entry_offset, chain);
            max_chain = max_chain.max(chain);
        } else {
            chain_by_offset.insert(entry_offset, 0);
        }
    }
    PackDeltaStats {
        objects: object_count,
        deltas,
        max_chain,
    }
}

/// M-DELTA D1/D2: `--window=10 --depth=50` produces delta objects and a pack
/// no larger than the window-0 pack of the same corpus; `--window=0` produces
/// no deltas at all.
#[test]
fn repack_matrix_d1_d2_window_controls_delta_compression() {
    let delta_repo = repo_with_duplicate_blob_versions();
    let output = run_libra_command(
        &["repack", "-a", "-d", "--window=10", "--depth=50"],
        delta_repo.path(),
    );
    assert_cli_success(&output, "repack --window=10 --depth=50");
    let delta_packs = pack_files(delta_repo.path());
    assert_eq!(delta_packs.len(), 1, "windowed repack writes one pack");
    let delta_stats = scan_pack_delta_stats(&delta_packs[0], &delta_packs[0].with_extension("idx"));
    assert!(
        delta_stats.deltas > 0,
        "D1: window > 0 must produce delta objects"
    );
    let delta_size = fs::metadata(&delta_packs[0]).expect("pack metadata").len();

    let no_delta_repo = repo_with_duplicate_blob_versions();
    let output = run_libra_command(&["repack", "-a", "-d", "--window=0"], no_delta_repo.path());
    assert_cli_success(&output, "repack --window=0");
    let no_delta_packs = pack_files(no_delta_repo.path());
    assert_eq!(no_delta_packs.len(), 1, "window-0 repack writes one pack");
    let no_delta_stats =
        scan_pack_delta_stats(&no_delta_packs[0], &no_delta_packs[0].with_extension("idx"));
    assert_eq!(
        no_delta_stats.deltas, 0,
        "D2: window=0 must produce no deltas"
    );
    let no_delta_size = fs::metadata(&no_delta_packs[0])
        .expect("pack metadata")
        .len();

    assert!(
        delta_size <= no_delta_size,
        "D1: delta pack ({delta_size}B) must not exceed the no-delta pack ({no_delta_size}B)"
    );

    // D4: both packs round-trip through verify-pack, index-pack and fsck.
    for repo in [&delta_repo, &no_delta_repo] {
        let packs = pack_files(repo.path());
        let idx = packs[0].with_extension("idx");
        let output = run_libra_command(
            &["verify-pack", "--stat-only", idx.to_str().unwrap()],
            repo.path(),
        );
        assert_cli_success(&output, "verify-pack --stat-only on the pack");
        let output = run_libra_command(&["verify-pack", idx.to_str().unwrap()], repo.path());
        assert_cli_success(&output, "verify-pack on the pack");
        let output = run_libra_command(&["index-pack", packs[0].to_str().unwrap()], repo.path());
        assert_cli_success(&output, "index-pack validates the pack");
        let output = run_libra_command(&["fsck"], repo.path());
        assert_cli_success(&output, "fsck after the windowed repack");
        let output = run_libra_command(&["log", "--oneline"], repo.path());
        assert_cli_success(&output, "history readable after the windowed repack");
    }
}

/// M-DELTA D3: `--depth=1` is accepted and yields a valid pack. Chain-depth
/// capping itself is an upstream dependency (ER-MX-03): git-internal's encoder
/// applies a fixed `MAX_CHAIN_LEN` of 50 and ignores the depth value, so this
/// test asserts the actual guarantee — every delta chain stays within the
/// encoder's 50 cap — and documents the gap instead of asserting chains ≤ 1.
#[test]
fn repack_matrix_d3_depth_chain_cap_is_upstream_dependency() {
    let repo = repo_with_duplicate_blob_versions();
    let output = run_libra_command(&["repack", "-a", "-d", "--depth=1"], repo.path());
    assert_cli_success(&output, "repack --depth=1");
    let packs = pack_files(repo.path());
    assert_eq!(packs.len(), 1, "depth=1 repack writes one pack");
    let stats = scan_pack_delta_stats(&packs[0], &packs[0].with_extension("idx"));
    assert!(
        stats.max_chain <= 50,
        "ER-MX-03: the upstream encoder caps chains at 50, observed {}",
        stats.max_chain
    );
    let idx = packs[0].with_extension("idx");
    let output = run_libra_command(&["verify-pack", idx.to_str().unwrap()], repo.path());
    assert_cli_success(&output, "verify-pack accepts the depth=1 pack");
    let output = run_libra_command(&["fsck"], repo.path());
    assert_cli_success(&output, "fsck accepts the depth=1 pack");
}

/// M-DELTA D5: without flags the window/depth come from `pack.window` /
/// `pack.depth`, defaulting to Git's 10/50; explicit flags win.
#[test]
fn repack_matrix_d5_defaults_and_config_resolution() {
    let repo = repo_with_history();

    // Git defaults when nothing is configured.
    let output = run_libra_command(&["--json", "repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "repack --json (defaults)");
    let value: Value = serde_json::from_slice(&output.stdout).expect("json envelope");
    assert_eq!(
        value["data"]["window"].as_u64(),
        Some(10),
        "default window is Git's 10"
    );
    assert_eq!(
        value["data"]["depth"].as_u64(),
        Some(50),
        "default depth is Git's 50"
    );

    // pack.window / pack.depth configuration is honored...
    let output = run_libra_command(&["config", "set", "pack.window", "0"], repo.path());
    assert_cli_success(&output, "config set pack.window 0");
    let output = run_libra_command(&["config", "set", "pack.depth", "17"], repo.path());
    assert_cli_success(&output, "config set pack.depth 17");
    let output = run_libra_command(&["--json", "repack", "-a", "-d"], repo.path());
    assert_cli_success(&output, "repack --json (configured)");
    let value: Value = serde_json::from_slice(&output.stdout).expect("json envelope");
    assert_eq!(
        value["data"]["window"].as_u64(),
        Some(0),
        "pack.window=0 is honored"
    );
    assert_eq!(
        value["data"]["depth"].as_u64(),
        Some(17),
        "pack.depth=17 is honored"
    );

    // ...and explicit flags override the configuration.
    let output = run_libra_command(
        &["--json", "repack", "-a", "-d", "--window=5", "--depth=7"],
        repo.path(),
    );
    assert_cli_success(&output, "repack --json (explicit flags)");
    let value: Value = serde_json::from_slice(&output.stdout).expect("json envelope");
    assert_eq!(value["data"]["window"].as_u64(), Some(5));
    assert_eq!(value["data"]["depth"].as_u64(), Some(7));
}

/// M-DELTA D6: invalid `--window`/`--depth` values are usage errors (exit
/// 129, LBR-CLI-002) with zero writes — no pack appears and no loose object
/// is removed.
#[test]
fn repack_matrix_d6_invalid_window_depth_zero_writes() {
    let repo = repo_with_history();
    let loose_before = loose_object_ids(repo.path());
    assert!(
        !loose_before.is_empty(),
        "precondition: loose objects exist"
    );

    for bad in [
        &["repack", "-a", "-d", "--window=abc"][..],
        &["repack", "-a", "-d", "--window=-3"][..],
        &["repack", "-a", "-d", "--depth=nope"][..],
        &["repack", "-a", "-d", "--depth=-1"][..],
    ] {
        let output = run_libra_command(bad, repo.path());
        assert_eq!(
            output.status.code(),
            Some(129),
            "{bad:?} must exit 129, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Zero writes: no packs appeared and every loose object is untouched.
    assert!(
        pack_files(repo.path()).is_empty(),
        "no pack may be written for usage errors"
    );
    let loose_after = loose_object_ids(repo.path());
    assert_eq!(
        loose_before, loose_after,
        "loose objects unchanged after usage errors"
    );
}

/// ADR-MX-09: `gc --aggressive` forwards Git's `gc.aggressiveWindow` default
/// (250) into the repack step. With `pack.window=0` configured, a plain `gc`
/// honors the configuration and writes no deltas; `gc --aggressive` must
/// override it with its hard-coded enlarged window and delta-compress the
/// corpus (the only way to beat the configured window is the explicit value
/// gc passes).
#[test]
fn gc_aggressive_forwards_enlarged_delta_window() {
    let build = || {
        let repo = repo_with_duplicate_blob_versions();
        let output = run_libra_command(&["config", "set", "pack.window", "0"], repo.path());
        assert_cli_success(&output, "config set pack.window 0");
        repo
    };

    // Control: the default gc honors pack.window=0 and produces no deltas.
    let default_repo = build();
    let output = run_libra_command(&["gc"], default_repo.path());
    assert_cli_success(&output, "gc with pack.window=0");
    let default_packs = pack_files(default_repo.path());
    assert_eq!(default_packs.len(), 1, "default gc leaves one pack");
    let default_stats =
        scan_pack_delta_stats(&default_packs[0], &default_packs[0].with_extension("idx"));
    assert_eq!(
        default_stats.deltas, 0,
        "default gc honors pack.window=0 (no deltas)"
    );

    // --aggressive overrides the configured window with the 250 aggressive
    // window, so the same corpus delta-compresses.
    let aggressive_repo = build();
    let output = run_libra_command(&["gc", "--aggressive"], aggressive_repo.path());
    assert_cli_success(&output, "gc --aggressive with pack.window=0");
    let aggressive_packs = pack_files(aggressive_repo.path());
    assert_eq!(aggressive_packs.len(), 1, "gc --aggressive leaves one pack");
    let aggressive_stats = scan_pack_delta_stats(
        &aggressive_packs[0],
        &aggressive_packs[0].with_extension("idx"),
    );
    assert!(
        aggressive_stats.deltas > 0,
        "gc --aggressive overrides pack.window=0 with the aggressive window"
    );

    // Both packs verify and the history stays readable.
    for repo in [&aggressive_repo, &default_repo] {
        let packs = pack_files(repo.path());
        let idx = packs[0].with_extension("idx");
        let output = run_libra_command(&["verify-pack", idx.to_str().unwrap()], repo.path());
        assert_cli_success(&output, "verify-pack after gc");
        let output = run_libra_command(&["log", "--oneline"], repo.path());
        assert_cli_success(&output, "log after gc");
    }
}

// ---------------------------------------------------------------------------
// issues/674 I674-01: `repack -A` / `-Ad` unreachable object loosening
// ---------------------------------------------------------------------------

const I674_ORPHAN_PAYLOAD: &[u8] = b"i674 unreachable orphan payload\n";

/// Build a repo with committed history plus an unreachable blob stored ONLY
/// inside an old packfile (its loose file has been removed so `-Ad` must
/// materialize it back to loose from the old pack).
fn repo_with_packed_orphan_only() -> (tempfile::TempDir, String, PathBuf) {
    let repo = repo_with_history();
    let orphan_file = repo.path().join("orphan.txt");
    fs::write(&orphan_file, I674_ORPHAN_PAYLOAD).expect("write orphan");
    let hash_out = run_libra_command(&["hash-object", "-w", "orphan.txt"], repo.path());
    assert_cli_success(&hash_out, "hash-object -w orphan.txt");
    let orphan_oid = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
    fs::remove_file(&orphan_file).expect("remove orphan worktree file");

    let packed = run_libra_with_stdin(&["pack-objects"], repo.path(), orphan_oid.as_bytes());
    assert!(
        packed.status.success(),
        "pack-objects orphan failed: {}",
        String::from_utf8_lossy(&packed.stderr)
    );
    let old_pack = {
        let packs = pack_files(repo.path());
        assert_eq!(packs.len(), 1, "expected exactly one old orphan pack");
        packs[0].clone()
    };

    // Remove the loose copy of the orphan so it lives ONLY inside `old_pack`.
    let loose_orphan = repo
        .path()
        .join(".libra/objects")
        .join(&orphan_oid[..2])
        .join(&orphan_oid[2..]);
    fs::remove_file(&loose_orphan).expect("remove loose orphan copy");
    assert!(
        !loose_orphan.exists(),
        "orphan must not be loose before -Ad"
    );

    (repo, orphan_oid, old_pack)
}

fn read_loose_object(repo_path: &Path, oid: &str) -> (String, Vec<u8>) {
    use std::io::Read as _;
    let loose_path = repo_path
        .join(".libra/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    let compressed = fs::read(&loose_path).expect("read loose object file");
    let mut decoder = flate2::read::ZlibDecoder::new(&compressed[..]);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw).expect("inflate loose object");
    let nul = raw
        .iter()
        .position(|&b| b == 0)
        .expect("loose object header NUL");
    let header = std::str::from_utf8(&raw[..nul]).expect("utf8 header");
    let (obj_type, size_str) = header.split_once(' ').expect("type and size");
    let payload = raw[nul + 1..].to_vec();
    assert_eq!(
        size_str.parse::<usize>().expect("size"),
        payload.len(),
        "loose header size matches payload length"
    );
    (obj_type.to_string(), payload)
}

fn scan_pack_chain_length_counts_for_oids(
    pack_path: &Path,
    idx_path: &Path,
    target_oids: &std::collections::HashSet<ObjectHash>,
) -> HashMap<usize, usize> {
    let file = fs::File::open(pack_path).expect("open pack file");
    let mut reader = io::BufReader::new(file);
    let mut header = [0u8; 12];
    reader.read_exact(&mut header).expect("read pack header");
    assert_eq!(&header[..4], b"PACK", "pack magic");
    let object_count = u32::from_be_bytes(header[8..12].try_into().expect("object count")) as usize;

    let idx_bytes = fs::read(idx_path).expect("read pack index");
    let idx = git_internal::internal::pack::pack_index::parse_idx_v2(&idx_bytes, HashKind::Sha1)
        .expect("parse pack index v2");
    let offset_by_hash: HashMap<ObjectHash, usize> = idx
        .entries
        .iter()
        .map(|entry| (entry.hash, entry.offset as usize))
        .collect();
    let hash_by_offset: HashMap<usize, ObjectHash> = idx
        .entries
        .iter()
        .map(|entry| (entry.offset as usize, entry.hash))
        .collect();

    let mut chain_by_offset: HashMap<usize, usize> = HashMap::new();
    let mut counts: HashMap<usize, usize> = HashMap::new();
    let mut offset = 12usize;
    for _ in 0..object_count {
        let entry_offset = offset;
        let obj = Pack::decode_pack_object_with_kind(HashKind::Sha1, &mut reader, &mut offset)
            .expect("decode pack entry")
            .expect("object count matches entries");
        let chain = if obj.is_delta_in_pack {
            let base_chain = if let Some(base_offset) = obj.offset_delta() {
                chain_by_offset.get(&base_offset).copied().unwrap_or(0)
            } else if let Some(base_hash) = obj.hash_delta() {
                offset_by_hash
                    .get(&base_hash)
                    .and_then(|base| chain_by_offset.get(base).copied())
                    .unwrap_or(0)
            } else {
                0
            };
            base_chain + 1
        } else {
            0
        };
        chain_by_offset.insert(entry_offset, chain);
        if chain > 0
            && hash_by_offset
                .get(&entry_offset)
                .is_some_and(|h| target_oids.contains(h))
        {
            *counts.entry(chain).or_insert(0) += 1;
        }
    }
    counts
}

fn t5003_corpus_blob_oids(repo_path: &Path) -> std::collections::HashSet<ObjectHash> {
    ["HEAD:base", "HEAD:delta-1", "HEAD:delta-2"]
        .iter()
        .map(|spec| {
            let out = run_libra_command(&["rev-parse", spec], repo_path);
            assert_cli_success(&out, spec);
            let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
            hex.parse::<ObjectHash>().expect("valid object hash")
        })
        .collect()
}

fn repo_with_t5003_delta_chain_corpus() -> tempfile::TempDir {
    let repo = tempfile::TempDir::new().expect("tempdir");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], repo.path()),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], repo.path()),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], repo.path()),
        "user.email",
    );

    // Construct three large related blobs (base, delta-1, delta-2) with
    // strictly decreasing similarity to the largest blob so PackEncoder forms
    // a 2-step delta chain: chain length 1 = 1 object, chain length 2 = 1 object.
    let mut base = String::new();
    for i in 0..1024 {
        base.push_str(&format!(
            "base-block-{i:04}-payload-content-for-t5003-delta-chain\n"
        ));
    }
    let mut delta1 = base.clone();
    for i in 0..40 {
        delta1.push_str(&format!(
            "delta-one-extra-segment-{i:04}-appended-for-chain-1\n"
        ));
    }
    let mut delta2 = delta1.clone();
    for i in 0..40 {
        delta2.push_str(&format!(
            "delta-two-extra-segment-{i:04}-appended-for-chain-2\n"
        ));
    }

    fs::write(repo.path().join("base"), &base).expect("write base");
    fs::write(repo.path().join("delta-1"), &delta1).expect("write delta-1");
    fs::write(repo.path().join("delta-2"), &delta2).expect("write delta-2");
    assert_cli_success(
        &run_libra_command(&["add", "base", "delta-1", "delta-2"], repo.path()),
        "add t5003 corpus",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "t5003 delta corpus", "--no-verify"],
            repo.path(),
        ),
        "commit t5003 corpus",
    );
    repo
}

#[test]
fn repack_uppercase_all_selection_matches_lowercase_without_delete() {
    let (repo_a, _, _) = repo_with_packed_orphan_only();
    let (repo_upper, _, _) = repo_with_packed_orphan_only();

    let out_a = run_libra_command(&["--json", "repack", "-a"], repo_a.path());
    let out_upper = run_libra_command(&["--json", "repack", "-A"], repo_upper.path());
    assert_cli_success(&out_a, "repack -a");
    assert_cli_success(&out_upper, "repack -A");

    let json_a: serde_json::Value =
        serde_json::from_slice(&out_a.stdout).expect("parse repack -a json");
    let json_upper: serde_json::Value =
        serde_json::from_slice(&out_upper.stdout).expect("parse repack -A json");
    assert_eq!(
        json_upper["data"]["objects_packed"], json_a["data"]["objects_packed"],
        "without -d, -A must select the same reachable object count as -a"
    );
    assert_eq!(
        pack_files(repo_upper.path()).len(),
        2,
        "-A without -d keeps old pack"
    );
}

#[test]
fn repack_uppercase_all_delete_new_pack_durable_before_unlink() {
    let (repo, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let interrupted = run_libra_command_with_env(
        &["repack", "-Ad"],
        repo.path(),
        &[("LIBRA_TEST_REPACK_AFTER_PUBLISH", "1")],
    );
    assert!(
        !interrupted.status.success(),
        "injected after-publish interruption must fail before unlinking old pack"
    );
    let packs = pack_files(repo.path());
    assert_eq!(
        packs.len(),
        2,
        "new durable pack and old pack must both exist before unlink"
    );
    assert!(
        old_pack.exists(),
        "old pack must remain intact before deletion phase"
    );
    let new_pack = packs
        .iter()
        .find(|p| **p != old_pack)
        .expect("new pack written");
    let new_idx = new_pack.with_extension("idx");
    assert!(
        new_idx.exists(),
        "new pack index must be durable before unlink"
    );
    let verify = run_libra_command(
        &["verify-pack", new_idx.to_str().expect("utf8")],
        repo.path(),
    );
    assert_cli_success(&verify, "new pack verifies before deletion phase");
}

#[test]
fn repack_uppercase_all_delete_reachable_remains_readable() {
    let (repo, _orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    let log = run_libra_command(&["log", "--oneline"], repo.path());
    assert_cli_success(&log, "log after repack -Ad");
    assert!(
        !log.stdout.is_empty(),
        "reachable commits must remain readable"
    );
    let fsck = run_libra_command(&["fsck"], repo.path());
    assert_cli_success(&fsck, "fsck after repack -Ad");
}

#[test]
fn repack_uppercase_all_delete_unreachable_loose_path_exists() {
    let (repo, orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    assert!(
        loose_object_exists(repo.path(), &orphan_oid),
        "unreachable object {orphan_oid} must be materialized at its loose path"
    );
}

#[test]
fn repack_uppercase_all_delete_loose_oid_matches() {
    let (repo, orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    let (obj_type, payload) = read_loose_object(repo.path(), &orphan_oid);
    assert_eq!(obj_type, "blob");
    let recomputed = ObjectHash::from_type_and_data_for_kind(
        HashKind::Sha1,
        git_internal::internal::object::types::ObjectType::Blob,
        &payload,
    )
    .expect("recompute oid");
    assert_eq!(
        recomputed.to_string(),
        orphan_oid,
        "recomputed loose OID must match original"
    );
}

#[test]
fn repack_uppercase_all_delete_loose_type_matches() {
    let (repo, orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    let (obj_type, _) = read_loose_object(repo.path(), &orphan_oid);
    assert_eq!(
        obj_type, "blob",
        "loosened object type must match original blob type"
    );
}

#[test]
fn repack_uppercase_all_delete_loose_payload_matches() {
    let (repo, orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    let (_, payload) = read_loose_object(repo.path(), &orphan_oid);
    assert_eq!(
        payload.as_slice(),
        I674_ORPHAN_PAYLOAD,
        "loosened object payload bytes must match original"
    );
}

#[test]
fn repack_uppercase_all_delete_removes_unkept_pack() {
    let (repo, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    assert!(
        !old_pack.exists(),
        "unkept old .pack must be removed after loosening unreachable objects"
    );
}

#[test]
fn repack_uppercase_all_delete_removes_unkept_idx() {
    let (repo, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let old_idx = old_pack.with_extension("idx");
    assert!(old_idx.exists(), "old .idx exists before repack -Ad");
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad");
    assert!(
        !old_idx.exists(),
        "unkept old .idx must be removed after loosening unreachable objects"
    );
}

#[test]
fn repack_uppercase_all_delete_keep_pack_retained() {
    let (repo, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let keep_file = old_pack.with_extension("keep");
    fs::write(&keep_file, "pinned\n").expect("write .keep sentinel");
    let out = run_libra_command(&["repack", "-Ad"], repo.path());
    assert_cli_success(&out, "repack -Ad with .keep");
    assert!(old_pack.exists(), ".keep pack must be retained under -Ad");
    assert!(
        old_pack.with_extension("idx").exists(),
        ".keep pack index must be retained under -Ad"
    );
}

#[test]
fn repack_uppercase_all_delete_materialize_failure_exits_nonzero() {
    let (repo, _orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command_with_env(
        &["repack", "-Ad"],
        repo.path(),
        &[("LIBRA_TEST_REPACK_FAIL_LOOSEN", "1")],
    );
    assert!(
        !out.status.success(),
        "loose materialization failure under -Ad must exit non-zero"
    );
}

#[test]
fn repack_uppercase_all_delete_materialize_failure_keeps_pack() {
    let (repo, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let out = run_libra_command_with_env(
        &["repack", "-Ad"],
        repo.path(),
        &[("LIBRA_TEST_REPACK_FAIL_LOOSEN", "1")],
    );
    assert!(!out.status.success());
    assert!(
        old_pack.exists(),
        "old .pack must be preserved when loose materialization fails"
    );
}

#[test]
fn repack_uppercase_all_delete_materialize_failure_keeps_idx() {
    let (repo, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let old_idx = old_pack.with_extension("idx");
    let out = run_libra_command_with_env(
        &["repack", "-Ad"],
        repo.path(),
        &[("LIBRA_TEST_REPACK_FAIL_LOOSEN", "1")],
    );
    assert!(!out.status.success());
    assert!(
        old_idx.exists(),
        "old .idx must be preserved when loose materialization fails"
    );
}

#[test]
fn repack_uppercase_all_delete_borrower_returns_lbr_conflict_002() {
    let (base, _orphan_oid, _old_pack) = repo_with_packed_orphan_only();
    let dest = tempdir().expect("borrower parent");
    let borrower_path = dest.path().join("borrower");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--shared",
                base.path().to_str().expect("base path"),
                borrower_path.to_str().expect("borrower path"),
            ],
            dest.path(),
        ),
        "clone --shared",
    );

    let out = run_libra_command(&["repack", "-Ad"], base.path());
    assert!(
        !out.status.success(),
        "repack -Ad must refuse with live borrower"
    );
    let diag = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        diag.contains("LBR-CONFLICT-002"),
        "live borrower refusal must emit LBR-CONFLICT-002, got:\n{diag}"
    );
}

#[test]
fn repack_uppercase_all_delete_borrower_keeps_pack() {
    let (base, _orphan_oid, old_pack) = repo_with_packed_orphan_only();
    let dest = tempdir().expect("borrower parent");
    let borrower_path = dest.path().join("borrower");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--shared",
                base.path().to_str().expect("base path"),
                borrower_path.to_str().expect("borrower path"),
            ],
            dest.path(),
        ),
        "clone --shared",
    );

    let out = run_libra_command(&["repack", "-Ad"], base.path());
    assert!(!out.status.success());
    assert!(
        old_pack.exists(),
        "old .pack must remain intact after live borrower refusal"
    );
    assert!(
        old_pack.with_extension("idx").exists(),
        "old .idx must remain intact after live borrower refusal"
    );
}

#[test]
fn repack_t5003_chain_length_one_object() {
    let repo = repo_with_t5003_delta_chain_corpus();
    let corpus_oids = t5003_corpus_blob_oids(repo.path());
    let out = run_libra_command(&["repack", "-Ad", "--window=10"], repo.path());
    assert_cli_success(&out, "repack -Ad on t5003 corpus");
    let packs = pack_files(repo.path());
    assert_eq!(packs.len(), 1, "repack -Ad writes one consolidated pack");
    let counts = scan_pack_chain_length_counts_for_oids(
        &packs[0],
        &packs[0].with_extension("idx"),
        &corpus_oids,
    );
    assert_eq!(
        counts.get(&1).copied().unwrap_or(0),
        1,
        "expected chain length = 1: 1 object, got counts: {counts:?}"
    );
}

#[test]
fn repack_t5003_chain_length_two_objects() {
    let repo = repo_with_t5003_delta_chain_corpus();
    let corpus_oids = t5003_corpus_blob_oids(repo.path());
    let out = run_libra_command(&["repack", "-Ad", "--window=10"], repo.path());
    assert_cli_success(&out, "repack -Ad on t5003 corpus");
    let packs = pack_files(repo.path());
    assert_eq!(packs.len(), 1, "repack -Ad writes one consolidated pack");
    let counts = scan_pack_chain_length_counts_for_oids(
        &packs[0],
        &packs[0].with_extension("idx"),
        &corpus_oids,
    );
    assert_eq!(
        counts.get(&2).copied().unwrap_or(0),
        1,
        "expected chain length = 2: 1 object, got counts: {counts:?}"
    );
}

// ---------------------------------------------------------------------------
// PLM-08 (#674): `repack --cruft` (`.mtimes`), `--cruft-expiration`, and
// `-b`/`--write-bitmap-index` (`.bitmap`) — TC-0129, TC-3010, TC-3471.
// ---------------------------------------------------------------------------

#[test]
fn plm08_repack_cruft_quiet_writes_valid_mtimes_and_expires_unreachable() {
    let repo = repo_with_history();
    let p = repo.path();

    // Create an unreachable loose blob.
    let orphan_out =
        run_libra_with_stdin(&["hash-object", "-w", "--stdin"], p, b"cruft orphan 1\n");
    assert_cli_success(&orphan_out, "hash-object orphan");
    let orphan_oid = String::from_utf8_lossy(&orphan_out.stdout)
        .trim()
        .to_string();
    assert!(loose_object_exists(p, &orphan_oid));

    // TC-3010: `repack --cruft -d --quiet` produces zero stdout and zero stderr.
    let repack = run_libra_command(&["repack", "--cruft", "-d", "--quiet"], p);
    assert_cli_success(&repack, "repack --cruft -d --quiet");
    assert!(
        repack.stdout.is_empty(),
        "repack --cruft --quiet must emit zero stdout, got: {}",
        String::from_utf8_lossy(&repack.stdout)
    );
    assert!(
        repack.stderr.is_empty(),
        "repack --cruft --quiet must emit zero stderr, got: {}",
        String::from_utf8_lossy(&repack.stderr)
    );

    // Loose objects were pruned, including the unreachable blob (now in cruft pack).
    assert!(
        loose_object_ids(p).is_empty(),
        "repack --cruft -d must prune loose objects covered by reachable/cruft packs"
    );

    let packs = pack_files(p);
    assert_eq!(
        packs.len(),
        2,
        "expected 1 reachable pack + 1 cruft pack, got: {packs:?}"
    );
    let mtimes_files: Vec<_> = packs
        .iter()
        .map(|pk| pk.with_extension("mtimes"))
        .filter(|m| m.exists())
        .collect();
    assert_eq!(
        mtimes_files.len(),
        1,
        "exactly one cruft pack must have a .mtimes sidecar"
    );

    // Verify exact Git `.mtimes` v1 binary header, length, and checksums.
    let mtimes_path = &mtimes_files[0];
    let idx_path = mtimes_path.with_extension("idx");
    let raw = fs::read(mtimes_path).expect("read .mtimes");
    assert_eq!(&raw[0..4], b"MTME", ".mtimes magic must be MTME");
    assert_eq!(
        u32::from_be_bytes(raw[4..8].try_into().unwrap()),
        1,
        ".mtimes version must be 1"
    );
    assert_eq!(
        u32::from_be_bytes(raw[8..12].try_into().unwrap()),
        1,
        ".mtimes hash_id must be 1 for SHA-1"
    );
    // 1 unreachable object => 12 header + 4 mtime + 20 pack checksum + 20 file checksum = 56 bytes.
    assert_eq!(
        raw.len(),
        56,
        "single-object SHA-1 .mtimes must be 56 bytes"
    );

    let parsed =
        libra::internal::pack_writer::read_mtimes_file(mtimes_path, &idx_path, HashKind::Sha1)
            .expect("read_mtimes_file must validate checksums and parse mtimes");
    let orphan_hash: ObjectHash = orphan_oid.parse().expect("parse orphan oid");
    assert!(
        parsed.contains_key(&orphan_hash),
        "cruft .mtimes must contain the unreachable orphan OID"
    );

    // Unreachable blob remains readable from the cruft pack, and fsck passes.
    let cat = run_libra_command(&["cat-file", "-p", &orphan_oid], p);
    assert_cli_success(&cat, "cat-file orphan from cruft pack");
    assert_eq!(cat.stdout, b"cruft orphan 1\n");
    assert_cli_success(&run_libra_command(&["fsck"], p), "fsck with cruft pack");

    // `--cruft-expiration=now` expires the unreachable object and removes the cruft pack + `.mtimes`.
    let expire = run_libra_command(
        &[
            "repack",
            "--cruft",
            "-d",
            "--cruft-expiration=now",
            "--quiet",
        ],
        p,
    );
    assert_cli_success(&expire, "repack --cruft -d --cruft-expiration=now");
    assert_eq!(
        pack_files(p).len(),
        1,
        "expired cruft pack must be deleted, leaving only the reachable pack"
    );
    assert!(
        !mtimes_path.exists(),
        "stale .mtimes sidecar must be removed when cruft pack is expired"
    );
    let cat_after = run_libra_command(&["cat-file", "-p", &orphan_oid], p);
    assert!(
        !cat_after.status.success(),
        "expired unreachable object must no longer exist"
    );

    // `-A --cruft` is rejected with exit 128 matching Git.
    let conflict = run_libra_command(&["repack", "-A", "--cruft"], p);
    assert_eq!(
        conflict.status.code(),
        Some(128),
        "-A --cruft must exit 128, stderr: {}",
        String::from_utf8_lossy(&conflict.stderr)
    );
}

#[test]
fn plm08_repack_write_bitmap_index_verifies_with_git_test_bitmap() {
    const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    let repo = repo_with_history();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], p),
        "create branch topic",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1.0", "-m", "release v1.0"], p),
        "create annotated tag",
    );

    // Incremental `-b` without `-a`/`-A`/`--cruft` fails with exit 128.
    let inc = run_libra_command(&["repack", "-b"], p);
    assert_eq!(
        inc.status.code(),
        Some(128),
        "repack -b without -a/-A/--cruft must exit 128, stderr: {}",
        String::from_utf8_lossy(&inc.stderr)
    );

    // TC-3471: `repack -adb` writes a valid `.bitmap` index.
    let out = run_libra_command(&["repack", "-adb"], p);
    assert_cli_success(&out, "repack -adb");

    let packs = pack_files(p);
    assert_eq!(packs.len(), 1, "repack -adb leaves one consolidated pack");
    let pack = &packs[0];
    let idx = pack.with_extension("idx");
    let bitmap = pack.with_extension("bitmap");
    assert!(idx.exists(), "repack -adb must write an .idx file");
    assert!(bitmap.exists(), "repack -adb must write a .bitmap file");

    let bm_bytes = fs::read(&bitmap).expect("read .bitmap");
    let parsed = libra_core::internal::pack_bitmap::parse_pack_bitmap(&bm_bytes, HashKind::Sha1)
        .expect("parse_pack_bitmap must validate header, EWAH bitmaps, and checksum");
    assert_eq!(parsed.version, 1);
    assert_eq!(
        parsed.flags,
        libra_core::internal::pack_bitmap::BITMAP_OPT_FULL_DAG
    );
    assert!(
        !parsed.commit_bitmaps.is_empty(),
        "bitmap must contain commit reachability bitmaps"
    );
    assert!(
        parsed.tags_type.count_ones() >= 1,
        "annotated tag object must appear in tags type bitmap"
    );

    // Verify with real `/usr/bin/git rev-list --use-bitmap-index --test-bitmap HEAD`
    // in an isolated temp git repo populated with Libra's generated pack/idx/bitmap.
    #[cfg(windows)]
    let git_available = std::process::Command::new(GIT_BIN)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(not(windows))]
    let git_available = Path::new(GIT_BIN).exists();
    if git_available {
        let head_out = run_libra_command(&["rev-parse", "HEAD"], p);
        assert_cli_success(&head_out, "rev-parse HEAD");
        let head_oid = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

        let git_dir = tempdir().expect("git verify tempdir");
        let init = std::process::Command::new(GIT_BIN)
            .args(["init", "-q", "--bare"])
            .current_dir(git_dir.path())
            .output()
            .expect("spawn git init");
        assert!(init.status.success(), "git init --bare");

        let git_pack_dir = git_dir.path().join("objects").join("pack");
        for ext in ["pack", "idx", "bitmap"] {
            let src = pack.with_extension(ext);
            let dst = git_pack_dir.join(src.file_name().expect("file name"));
            fs::copy(&src, &dst).expect("copy pack artifact to temp git repo");
        }
        fs::write(
            git_dir.path().join("refs/heads/main"),
            format!("{head_oid}\n"),
        )
        .expect("write refs/heads/main");
        fs::write(git_dir.path().join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");

        let test_bm = std::process::Command::new(GIT_BIN)
            .args(["rev-list", "--use-bitmap-index", "--test-bitmap", "HEAD"])
            .current_dir(git_dir.path())
            .output()
            .expect("spawn git rev-list --test-bitmap");
        assert!(
            test_bm.status.success(),
            "git rev-list --use-bitmap-index --test-bitmap HEAD failed!\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&test_bm.stdout),
            String::from_utf8_lossy(&test_bm.stderr)
        );
    }
}

#[test]
fn plm08_repack_cruft_and_bitmap_sha256() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256", "--vault", "false"], p),
        "init sha256",
    );
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "sha256 content\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sha256 commit", "--no-verify"], p),
        "commit",
    );
    let orphan = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], p, b"sha256 orphan\n");
    assert_cli_success(&orphan, "hash-object sha256 orphan");

    let out = run_libra_command(&["repack", "--cruft", "-d", "-b", "--quiet"], p);
    assert_cli_success(&out, "repack --cruft -d -b on sha256");
    assert!(out.stdout.is_empty() && out.stderr.is_empty());

    let packs = pack_files(p);
    assert_eq!(packs.len(), 2, "expected reachable + cruft pack in sha256");
    let mtimes: Vec<_> = packs
        .iter()
        .map(|pk| pk.with_extension("mtimes"))
        .filter(|m| m.exists())
        .collect();
    let bitmaps: Vec<_> = packs
        .iter()
        .map(|pk| pk.with_extension("bitmap"))
        .filter(|b| b.exists())
        .collect();
    assert_eq!(mtimes.len(), 1, "one .mtimes for cruft pack");
    assert_eq!(bitmaps.len(), 1, "one .bitmap for reachable pack");

    let mtimes_raw = fs::read(&mtimes[0]).expect("read sha256 .mtimes");
    assert_eq!(
        u32::from_be_bytes(mtimes_raw[8..12].try_into().unwrap()),
        2,
        "SHA-256 .mtimes hash_id must be 2"
    );
    // 12 + 4 + 32 + 32 = 80 bytes
    assert_eq!(mtimes_raw.len(), 80);
    libra::internal::pack_writer::read_mtimes_file(
        &mtimes[0],
        &mtimes[0].with_extension("idx"),
        HashKind::Sha256,
    )
    .expect("sha256 .mtimes validates");

    let bm_raw = fs::read(&bitmaps[0]).expect("read sha256 .bitmap");
    let parsed_bm = libra_core::internal::pack_bitmap::parse_pack_bitmap(&bm_raw, HashKind::Sha256)
        .expect("sha256 .bitmap validates");
    assert!(!parsed_bm.commit_bitmaps.is_empty());
}

#[test]
fn plm08_tc0129_repack_ad_verify_pack_and_big_file_archive_zip() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let big_content = "line of content for tc0129 bigFileThreshold test\n".repeat(100);
    fs::write(p.join("big.txt"), &big_content).expect("write big.txt");
    assert_cli_success(&run_libra_command(&["add", "big.txt"], p), "add big.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add big file", "--no-verify"], p),
        "commit big.txt",
    );

    let repack = run_libra_command(&["repack", "-Ad"], p);
    assert_cli_success(&repack, "repack -Ad");
    let packs = pack_files(p);
    assert_eq!(packs.len(), 1);
    let idx = packs[0].with_extension("idx");
    let verify = run_libra_command(&["verify-pack", "-v", idx.to_str().unwrap()], p);
    assert_cli_success(&verify, "verify-pack -v");

    let archive = run_libra_command(
        &[
            "-c",
            "core.bigFileThreshold=1k",
            "archive",
            "--format=zip",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&archive, "archive --format=zip with bigFileThreshold=1k");
    assert!(
        archive.stdout.starts_with(b"PK\x03\x04"),
        "zip archive must start with PK\\x03\\x04"
    );
}

#[test]
fn gic02_tc3424_repack_write_bitmaps_config() {
    let bitmap_files = |repo: &Path| -> Vec<std::path::PathBuf> {
        let pack_dir = repo.join(".libra").join("objects").join("pack");
        let Ok(entries) = fs::read_dir(&pack_dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "bitmap"))
            .collect()
    };

    // 1. `-c repack.writebitmaps=true repack -a -d` generates a `.bitmap` file.
    {
        let repo = repo_with_history();
        let p = repo.path();
        let out = run_libra_command(&["-c", "repack.writebitmaps=true", "repack", "-a", "-d"], p);
        assert_cli_success(&out, "-c repack.writebitmaps=true repack -a -d");
        assert_eq!(
            bitmap_files(p).len(),
            1,
            "repack.writebitmaps=true with -a -d must write a .bitmap file"
        );
    }

    // 2. `-c repack.writebitmaps=false repack -a -d` omits `.bitmap`, while `-b` overrides it.
    {
        let repo = repo_with_history();
        let p = repo.path();
        let out = run_libra_command(
            &["-c", "repack.writebitmaps=false", "repack", "-a", "-d"],
            p,
        );
        assert_cli_success(&out, "-c repack.writebitmaps=false repack -a -d");
        assert!(
            bitmap_files(p).is_empty(),
            "repack.writebitmaps=false must not write a .bitmap file"
        );

        let override_out = run_libra_command(
            &[
                "-c",
                "repack.writebitmaps=false",
                "repack",
                "-a",
                "-d",
                "-b",
            ],
            p,
        );
        assert_cli_success(&override_out, "-b overrides repack.writebitmaps=false");
        assert_eq!(
            bitmap_files(p).len(),
            1,
            "explicit -b must override repack.writebitmaps=false"
        );
    }

    // 3. Incremental repack with `repack.writebitmaps=true` fails closed (exit 128), matching Git.
    {
        let repo = repo_with_history();
        let p = repo.path();
        let out = run_libra_command(&["-c", "repack.writebitmaps=true", "repack"], p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "incremental repack with repack.writebitmaps=true must fail with exit 128; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Incremental repacks are incompatible with bitmap indexes"),
            "unexpected stderr: {stderr}"
        );
    }

    // 4. Malformed boolean fails closed.
    {
        let repo = repo_with_history();
        let p = repo.path();
        let out = run_libra_command(
            &["-c", "repack.writebitmaps=maybe", "repack", "-a", "-d"],
            p,
        );
        assert!(
            !out.status.success(),
            "malformed repack.writebitmaps must fail closed"
        );
    }
}
