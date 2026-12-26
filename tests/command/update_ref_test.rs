//! Integration tests for `libra update-ref`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, process::Output};

use tempfile::TempDir;

use super::{
    assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    run_libra_command_with_env, run_libra_command_with_stdin,
};

const ZERO_SHA1: &str = "0000000000000000000000000000000000000000";

fn stdout_trimmed(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn rev_parse(repo: &TempDir, rev: &str) -> Output {
    run_libra_command(&["rev-parse", rev], repo.path())
}

/// A repo with two distinct commits; returns `(repo, first_oid, second_oid)`.
fn repo_with_two_commits() -> (TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let c1 = stdout_trimmed(&rev_parse(&repo, "HEAD"));

    fs::write(repo.path().join("tracked.txt"), "second\n").unwrap();
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(add.status.success());
    let commit = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert!(
        commit.status.success(),
        "second commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let c2 = stdout_trimmed(&rev_parse(&repo, "HEAD"));
    assert_ne!(c1, c2, "expected two distinct commits");
    (repo, c1, c2)
}

#[test]
fn creates_a_new_branch_ref() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "feature")), c1);
}

#[test]
fn updates_an_existing_branch_ref() {
    let (repo, c1, c2) = repo_with_two_commits();
    run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    let out = run_libra_command(&["update-ref", "refs/heads/feature", &c2], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "feature")), c2);
}

#[test]
fn compare_and_swap_succeeds_when_old_matches() {
    let (repo, c1, c2) = repo_with_two_commits();
    run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    let out = run_libra_command(&["update-ref", "refs/heads/feature", &c2, &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "CAS should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "feature")), c2);
}

#[test]
fn compare_and_swap_fails_when_old_mismatches() {
    let (repo, c1, c2) = repo_with_two_commits();
    run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    // Current is c1, but we claim it is c2.
    let out = run_libra_command(&["update-ref", "refs/heads/feature", &c2, &c2], repo.path());
    assert_eq!(out.status.code(), Some(128), "CAS mismatch must fail");
    // The ref is unchanged.
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "feature")), c1);
}

#[test]
fn zero_old_value_creates_only_when_absent() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let create = run_libra_command(
        &["update-ref", "refs/heads/fresh", &c1, ZERO_SHA1],
        repo.path(),
    );
    assert_eq!(
        create.status.code(),
        Some(0),
        "create-only should succeed when absent: {}",
        String::from_utf8_lossy(&create.stderr)
    );
    // Now it exists; a second create-only must fail.
    let again = run_libra_command(
        &["update-ref", "refs/heads/fresh", &c1, ZERO_SHA1],
        repo.path(),
    );
    assert_eq!(
        again.status.code(),
        Some(128),
        "create-only must fail when present"
    );
}

#[test]
fn deletes_a_branch_ref() {
    let (repo, c1, _c2) = repo_with_two_commits();
    run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    let del = run_libra_command(&["update-ref", "-d", "refs/heads/feature"], repo.path());
    assert_eq!(
        del.status.code(),
        Some(0),
        "delete failed: {}",
        String::from_utf8_lossy(&del.stderr)
    );
    assert_ne!(
        rev_parse(&repo, "feature").status.code(),
        Some(0),
        "deleted ref should no longer resolve"
    );
}

#[test]
fn delete_with_mismatched_old_fails() {
    let (repo, c1, c2) = repo_with_two_commits();
    run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    let del = run_libra_command(
        &["update-ref", "-d", "refs/heads/feature", &c2],
        repo.path(),
    );
    assert_eq!(
        del.status.code(),
        Some(128),
        "delete CAS mismatch must fail"
    );
    // Still present.
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "feature")), c1);
}

#[test]
fn deleting_a_missing_ref_is_a_noop() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // Git exits 0 for `update-ref -d <missing>`: nothing to delete, no CAS value.
    let del = run_libra_command(&["update-ref", "-d", "refs/heads/ghost"], repo.path());
    assert_eq!(
        del.status.code(),
        Some(0),
        "deleting an absent ref is a no-op: {}",
        String::from_utf8_lossy(&del.stderr)
    );

    // A non-zero CAS value on a missing ref is still a mismatch.
    let cas = run_libra_command(
        &[
            "update-ref",
            "-d",
            "refs/heads/ghost",
            "1111111111111111111111111111111111111111",
        ],
        repo.path(),
    );
    assert_ne!(
        cas.status.code(),
        Some(0),
        "a CAS delete of an absent ref reports a mismatch: {}",
        String::from_utf8_lossy(&cas.stderr)
    );
    assert!(
        String::from_utf8_lossy(&cas.stderr).contains("cannot lock ref"),
        "stderr: {}",
        String::from_utf8_lossy(&cas.stderr)
    );
}

#[test]
fn argv_delete_zero_old_ignores_cas_for_existing_and_missing_refs() {
    let (repo, c1, _c2) = repo_with_two_commits();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/zero-delete", &c1], repo.path()),
        "create zero-delete fixture",
    );

    let existing = run_libra_command(
        &["update-ref", "-d", "refs/heads/zero-delete", ZERO_SHA1],
        repo.path(),
    );
    assert_cli_success(&existing, "argv delete existing ref with zero old");
    assert!(!ref_exists(&repo, "refs/heads/zero-delete"));

    let missing = run_libra_command(
        &["update-ref", "-d", "refs/heads/zero-missing", ZERO_SHA1],
        repo.path(),
    );
    assert_cli_success(&missing, "argv delete missing ref with zero old");
    assert!(!ref_exists(&repo, "refs/heads/zero-missing"));
}

#[test]
fn rejects_head() {
    let (repo, c1, c2) = repo_with_two_commits();
    // RBT-02 (DEFER-UR-03): `--no-deref HEAD <oid>` detaches HEAD directly without
    // modifying `refs/heads/main`, while attached `-d HEAD` deletes the pointed-to
    // branch leaving HEAD symbolically attached to unborn `refs/heads/main`.
    let no_deref = run_libra_command(&["update-ref", "--no-deref", "HEAD", &c1], repo.path());
    assert_eq!(
        no_deref.status.code(),
        Some(0),
        "--no-deref HEAD must detach HEAD: {}",
        stderr_of(&no_deref)
    );
    assert!(head_symref(repo.path()).is_none(), "HEAD must be detached");
    assert_eq!(head_oid_at(repo.path()), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);

    // Re-attach to main, then `-d HEAD` deletes `refs/heads/main` and leaves HEAD unborn.
    assert_eq!(
        run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/main"], repo.path())
            .status
            .code(),
        Some(0)
    );
    let del = run_libra_command(&["update-ref", "-d", "HEAD", &c2], repo.path());
    assert_eq!(
        del.status.code(),
        Some(0),
        "-d HEAD must delete attached target branch: {}",
        stderr_of(&del)
    );
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert!(!ref_exists(&repo, "refs/heads/main"));

    // Updating unborn `HEAD` re-creates `refs/heads/main`.
    let recreate = run_libra_command(&["update-ref", "HEAD", &c1], repo.path());
    assert_eq!(
        recreate.status.code(),
        Some(0),
        "update-ref on unborn HEAD must create branch: {}",
        stderr_of(&recreate)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
}

#[test]
fn rejects_non_heads_namespace() {
    let (repo, c1, _c2) = repo_with_two_commits();
    // RBT-02 (DEFER-UR-02): arbitrary `refs/*` namespaces succeed, while invalid
    // lowercase root refs (not `HEAD`, not `refs/*`, not a writable pseudo-ref)
    // remain rejected.
    let ok = run_libra_command(&["update-ref", "refs/notes/v1", &c1], repo.path());
    assert_eq!(
        ok.status.code(),
        Some(0),
        "refs/notes/v1 must succeed under RBT-02: {}",
        stderr_of(&ok)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/notes/v1")), c1);

    let bad = run_libra_command(&["update-ref", "not_a_ref", &c1], repo.path());
    assert_eq!(
        bad.status.code(),
        Some(128),
        "lowercase non-refs root name must still be rejected: {}",
        stderr_of(&bad)
    );
}

#[test]
fn rejects_invalid_object_id() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    let out = run_libra_command(
        &["update-ref", "refs/heads/feature", "deadbeef"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn rejects_nonexistent_new_object() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // A syntactically valid id that is not present in the object store: Git's
    // update-ref refuses to create such a dangling ref.
    let ghost = "a".repeat(40);
    let out = run_libra_command(&["update-ref", "refs/heads/feature", &ghost], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "update-ref to a nonexistent object must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rejects_symbolic_ref_value() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    let out = run_libra_command(
        &["update-ref", "refs/heads/feature", "ref:refs/heads/main"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(128), "ref: values must be rejected");
}

#[test]
fn json_output_reports_old_and_new() {
    let (repo, c1, c2) = repo_with_two_commits();
    run_libra_command(&["update-ref", "refs/heads/feature", &c1], repo.path());
    let out = run_libra_command(
        &["--json", "update-ref", "refs/heads/feature", &c2],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["ref"].as_str(), Some("refs/heads/feature"));
    assert_eq!(json["data"]["old"].as_str(), Some(c1.as_str()));
    assert_eq!(json["data"]["new"].as_str(), Some(c2.as_str()));
    assert_eq!(json["data"]["deleted"].as_bool(), Some(false));
}

#[test]
fn outside_repository_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_libra_command(&["update-ref", "refs/heads/x", ZERO_SHA1], dir.path());
    assert_eq!(out.status.code(), Some(128));
}

// ─────────────────────────────────────────────────────────────────────────────
// CT1-02 (plan-20260729): the `<newvalue>` operand goes through the shared
// revision engine, with NO implicit peel. Whatever the expression names must
// itself be a commit — Git's rule, which is why a lightweight tag works, a
// bare annotated tag does not, and `<tag>^{commit}` does.
// ─────────────────────────────────────────────────────────────────────────────

/// stderr of a run, for asserting on stable error codes and messages.
fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Point `refs/heads/feature` at `value` and return the run.
fn update_feature(repo: &TempDir, value: &str) -> Output {
    run_libra_command(&["update-ref", "refs/heads/feature", value], repo.path())
}

/// The commit `refs/heads/feature` currently points at.
fn feature_tip(repo: &TempDir) -> String {
    stdout_trimmed(&rev_parse(repo, "refs/heads/feature"))
}

#[test]
fn update_ref_revision_head_accepted() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let out = update_feature(&repo, "HEAD");
    assert_eq!(out.status.code(), Some(0), "HEAD: {}", stderr_of(&out));
    assert_eq!(feature_tip(&repo), c2, "HEAD resolves to the current tip");
}

#[test]
fn update_ref_revision_branch_name_accepted() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let out = update_feature(&repo, "main");
    assert_eq!(out.status.code(), Some(0), "branch: {}", stderr_of(&out));
    assert_eq!(feature_tip(&repo), c2);
}

#[test]
fn update_ref_revision_lightweight_tag_accepted() {
    let (repo, _c1, c2) = repo_with_two_commits();
    // `libra tag <name>` tags HEAD and, without `-m`, is lightweight: the tag
    // ref holds the commit id directly, so no peeling is involved.
    let tag = run_libra_command(&["tag", "light"], repo.path());
    assert_eq!(tag.status.code(), Some(0), "tag: {}", stderr_of(&tag));

    let out = update_feature(&repo, "light");
    assert_eq!(
        out.status.code(),
        Some(0),
        "lightweight tag: {}",
        stderr_of(&out)
    );
    assert_eq!(feature_tip(&repo), c2);
}

#[test]
fn update_ref_revision_parent_revision_accepted() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = update_feature(&repo, "HEAD^");
    assert_eq!(out.status.code(), Some(0), "HEAD^: {}", stderr_of(&out));
    assert_eq!(feature_tip(&repo), c1, "HEAD^ is the first commit");
}

#[test]
fn update_ref_revision_ancestor_revision_accepted() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = update_feature(&repo, "HEAD~1");
    assert_eq!(out.status.code(), Some(0), "HEAD~1: {}", stderr_of(&out));
    assert_eq!(feature_tip(&repo), c1);
}

#[test]
fn update_ref_revision_abbreviated_oid_accepted() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let short = &c1[..8];
    let out = update_feature(&repo, short);
    assert_eq!(
        out.status.code(),
        Some(0),
        "abbreviated oid {short}: {}",
        stderr_of(&out)
    );
    assert_eq!(feature_tip(&repo), c1);
}

#[test]
fn update_ref_revision_annotated_tag_rejected() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // `-m` is what makes a Libra tag annotated: the ref then names a tag
    // OBJECT, not the commit.
    let tag = run_libra_command(&["tag", "-m", "release", "annotated"], repo.path());
    assert_eq!(
        tag.status.code(),
        Some(0),
        "annotated tag: {}",
        stderr_of(&tag)
    );

    let out = update_feature(&repo, "annotated");
    assert_eq!(
        out.status.code(),
        Some(128),
        "a bare annotated tag must be refused, as Git refuses it"
    );
    let stderr = stderr_of(&out);
    // AC: the refusal names the type that was resolved, so the user can see
    // why it was refused and what to do instead.
    assert!(
        stderr.contains("tag"),
        "the refusal must name the resolved object type: {stderr}"
    );
    assert!(
        stderr.contains("not a commit"),
        "the refusal must say what was expected: {stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-003"),
        "an unusable target is LBR-CLI-003: {stderr}"
    );
    // And nothing was written.
    let after = run_libra_command(&["rev-parse", "refs/heads/feature"], repo.path());
    assert_ne!(
        after.status.code(),
        Some(0),
        "the refused update must not have created the ref"
    );
}

#[test]
fn update_ref_revision_explicit_peel_accepted() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let tag = run_libra_command(&["tag", "-m", "release", "annotated"], repo.path());
    assert_eq!(tag.status.code(), Some(0), "tag: {}", stderr_of(&tag));

    // Explicit peel is how the user says "I mean the commit".
    let out = update_feature(&repo, "annotated^{commit}");
    assert_eq!(
        out.status.code(),
        Some(0),
        "explicit peel: {}",
        stderr_of(&out)
    );
    assert_eq!(feature_tip(&repo), c2);
}

#[test]
fn update_ref_revision_unresolvable_is_cli003_exit128() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    let out = update_feature(&repo, "no-such-revision");
    assert_eq!(out.status.code(), Some(128), "unresolvable exits 128");
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("LBR-CLI-003"),
        "an unresolvable revision is LBR-CLI-003: {stderr}"
    );
}

#[test]
fn update_ref_revision_malformed_is_cli002_exit128() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // `ref:` is refused at the syntax layer, before any lookup: it is
    // `symbolic-ref`'s spelling, not a revision. That keeps the usage class.
    let out = update_feature(&repo, "ref:refs/heads/main");
    assert_eq!(out.status.code(), Some(128), "malformed exits 128");
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "a syntax-layer refusal stays LBR-CLI-002: {stderr}"
    );
}

#[test]
fn update_ref_revision_resolver_storage_failure_keeps_repo_code() {
    let (repo, c1, _c2) = repo_with_two_commits();
    // Corrupt the commit object itself. Resolution now fails inside the
    // object store, which must NOT be reported as bad user input — the
    // command line was fine, the repository is not.
    let loose = repo
        .path()
        .join(".libra/objects")
        .join(&c1[..2])
        .join(&c1[2..]);
    assert!(loose.is_file(), "expected a loose object at {loose:?}");
    fs::write(&loose, b"not a zlib stream").unwrap();

    let out = update_feature(&repo, &c1);
    assert_ne!(out.status.code(), Some(0), "a corrupt object must not pass");
    let stderr = stderr_of(&out);
    assert!(
        !stderr.contains("LBR-CLI-002") && !stderr.contains("LBR-CLI-003"),
        "a storage failure must not be downgraded to an input error: {stderr}"
    );
    assert!(
        stderr.contains("LBR-REPO-") || stderr.contains("LBR-IO-"),
        "a storage failure keeps a repository/IO code: {stderr}"
    );
}

#[test]
fn update_ref_revision_ref_operand_still_narrow() {
    let (repo, _c1, c2) = repo_with_two_commits();
    // RBT-02 (DEFER-UR-01/02): writable pseudo-refs and arbitrary `refs/*` namespaces
    // now succeed, while malformed or non-ref root names remain rejected.
    for target in ["refs/notes/v1", "ORIG_HEAD", "refs/odd/x"] {
        let out = run_libra_command(&["update-ref", target, &c2], repo.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "{target} must succeed under RBT-02: {}",
            stderr_of(&out)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, target)), c2);
    }
    for bad in ["badroot", "refs/heads/a..b", "refs/"] {
        let out = run_libra_command(&["update-ref", bad, &c2], repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "{bad} must still be refused: {}",
            stderr_of(&out)
        );
    }
}

#[test]
fn update_ref_output_shape_human() {
    let (repo, c1, c2) = repo_with_two_commits();
    let ok = update_feature(&repo, &c1);
    assert_eq!(
        ok.status.code(),
        Some(0),
        "human success: {}",
        stderr_of(&ok)
    );
    assert_eq!(feature_tip(&repo), c1);

    // A revision operand behaves the same as a raw id on the human surface.
    let ok_rev = update_feature(&repo, "HEAD");
    assert_eq!(ok_rev.status.code(), Some(0));
    assert_eq!(feature_tip(&repo), c2);

    let err = update_feature(&repo, "no-such-revision");
    assert_eq!(err.status.code(), Some(128), "human failure exit code");
    assert!(
        String::from_utf8_lossy(&err.stdout).trim().is_empty(),
        "a failed update must not print to stdout"
    );
    assert_eq!(feature_tip(&repo), c2, "the failure left the ref alone");
}

#[test]
fn update_ref_output_shape_json() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let seed = update_feature(&repo, &c1);
    assert_eq!(seed.status.code(), Some(0), "seed: {}", stderr_of(&seed));

    let ok = run_libra_command(
        &["--json", "update-ref", "refs/heads/feature", "HEAD"],
        repo.path(),
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "json success: {}",
        stderr_of(&ok)
    );
    let json = parse_json_stdout(&ok);
    assert_eq!(json["data"]["ref"].as_str(), Some("refs/heads/feature"));
    assert_eq!(json["data"]["old"].as_str(), Some(c1.as_str()));
    assert_eq!(json["data"]["deleted"].as_bool(), Some(false));

    let err = run_libra_command(
        &["--json", "update-ref", "refs/heads/feature", "no-such-rev"],
        repo.path(),
    );
    assert_eq!(err.status.code(), Some(128), "json failure exit code");
    let stderr = stderr_of(&err);
    assert!(
        stderr.contains("\"ok\": false") && stderr.contains("LBR-CLI-003"),
        "json failure envelope: {stderr}"
    );
}

#[test]
fn update_ref_output_shape_machine() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let seed = update_feature(&repo, &c1);
    assert_eq!(seed.status.code(), Some(0), "seed: {}", stderr_of(&seed));

    let ok = run_libra_command(
        &["--machine", "update-ref", "refs/heads/feature", "HEAD"],
        repo.path(),
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "machine success: {}",
        stderr_of(&ok)
    );
    let body = String::from_utf8_lossy(&ok.stdout);
    assert!(
        body.contains("\"ref\":\"refs/heads/feature\""),
        "machine success payload: {body}"
    );

    let err = run_libra_command(
        &[
            "--machine",
            "update-ref",
            "refs/heads/feature",
            "no-such-rev",
        ],
        repo.path(),
    );
    assert_eq!(err.status.code(), Some(128), "machine failure exit code");
    assert!(
        stderr_of(&err).contains("LBR-CLI-003"),
        "machine failure carries the stable code: {}",
        stderr_of(&err)
    );
}

// ── CT1-02, edge spellings ───────────────────────────────────────────────────
// The forms below all RESOLVE fine; what makes them interesting is that what
// they resolve to is not a commit. Each must be refused naming the type, and
// must leave the ref untouched — a resolver change that started peeling would
// silently write a branch the user never named.

/// Assert `value` is refused for naming a non-commit of type `type_name`, and
/// that `refs/heads/feature` was not created.
fn assert_refused_as_non_commit(repo: &TempDir, value: &str, type_name: &str) {
    let out = update_feature(repo, value);
    assert_eq!(
        out.status.code(),
        Some(128),
        "{value} must be refused: {}",
        stderr_of(&out)
    );
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains(type_name),
        "the refusal of {value} must name the resolved type {type_name}: {stderr}"
    );
    assert!(
        stderr.contains("not a commit"),
        "the refusal of {value} must say what was expected: {stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-003"),
        "an unusable target is LBR-CLI-003: {stderr}"
    );
    let after = run_libra_command(&["rev-parse", "refs/heads/feature"], repo.path());
    assert_ne!(
        after.status.code(),
        Some(0),
        "the refused update of {value} must not have created the ref"
    );
}

#[test]
fn update_ref_revision_tree_ish_rejected() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    assert_refused_as_non_commit(&repo, "HEAD^{tree}", "tree");
}

#[test]
fn update_ref_revision_tree_path_blob_rejected() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // `<rev>:<path>` names the blob at that path.
    assert_refused_as_non_commit(&repo, "HEAD:tracked.txt", "blob");
}

#[test]
fn update_ref_revision_tag_object_id_rejected() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    let tag = run_libra_command(&["tag", "-m", "release", "annotated"], repo.path());
    assert_eq!(tag.status.code(), Some(0), "tag: {}", stderr_of(&tag));

    // Naming the tag OBJECT by its full id is the same refusal as naming it by
    // tag name: the check is on the resolved object, not on the spelling. This
    // is also what protects against a tag whose target is itself a tag.
    let tag_oid = stdout_trimmed(&rev_parse(&repo, "annotated"));
    let cat = run_libra_command(&["cat-file", "-t", &tag_oid], repo.path());
    assert_eq!(
        stdout_trimmed(&cat),
        "tag",
        "expected rev-parse to name the tag object itself"
    );
    assert_refused_as_non_commit(&repo, &tag_oid, "tag");
}

#[test]
fn update_ref_revision_recursive_peel_accepted() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let tag = run_libra_command(&["tag", "-m", "release", "annotated"], repo.path());
    assert_eq!(tag.status.code(), Some(0), "tag: {}", stderr_of(&tag));

    // `^{}` peels recursively to a non-tag, which for a tagged commit is the
    // commit. It must be accepted for the same reason `^{commit}` is.
    let out = update_feature(&repo, "annotated^{}");
    assert_eq!(
        out.status.code(),
        Some(0),
        "recursive peel: {}",
        stderr_of(&out)
    );
    assert_eq!(feature_tip(&repo), c2);
}

#[test]
fn update_ref_revision_foreign_hash_length_rejected() {
    // In a SHA-256 repository a 40-hex string is not an id of this repository.
    // Widening the operand must not make it resolve to something.
    let dir = tempfile::tempdir().unwrap();
    let init = run_libra_command(&["init", "--object-format", "sha256"], dir.path());
    assert_eq!(init.status.code(), Some(0), "init: {}", stderr_of(&init));
    for (key, value) in [("user.name", "T U Ser"), ("user.email", "t@example.com")] {
        let set = run_libra_command(&["config", "--local", key, value], dir.path());
        assert_eq!(
            set.status.code(),
            Some(0),
            "seed {key}: {}",
            stderr_of(&set)
        );
    }
    fs::write(dir.path().join("a.txt"), "a\n").unwrap();
    assert_eq!(
        run_libra_command(&["add", "a.txt"], dir.path())
            .status
            .code(),
        Some(0)
    );
    let commit = run_libra_command(&["commit", "-m", "c1", "--no-verify"], dir.path());
    assert_eq!(
        commit.status.code(),
        Some(0),
        "commit: {}",
        stderr_of(&commit)
    );

    let sha1_shaped = "a".repeat(40);
    let out = run_libra_command(
        &["update-ref", "refs/heads/feature", &sha1_shaped],
        dir.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "a foreign-length id is refused"
    );
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("LBR-CLI-002") || stderr.contains("LBR-CLI-003"),
        "a bad operand stays an input error: {stderr}"
    );
    let after = run_libra_command(&["rev-parse", "refs/heads/feature"], dir.path());
    assert_ne!(
        after.status.code(),
        Some(0),
        "the refused update must not have created the ref"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// CT1-03 (plan-20260729): `<oldvalue>` goes through the SAME revision entry
// point as `<newvalue>`, but with no commit type check — it states what the
// ref is expected to point at, so the resolved id is compared verbatim.
// ─────────────────────────────────────────────────────────────────────────────

/// Run SQL against a repository's database through python3's bundled sqlite3
/// module; `sqlite3(1)` is not installed on every dev machine.
#[cfg(feature = "storage-sqlite")]
fn repo_sqlite(repo: &TempDir, sql: &str) {
    let db = repo.path().join(".libra/libra.db");
    let out = crate::command::sqlite_python_command()
        .arg("-c")
        .arg(format!(
            "import sqlite3\nc = sqlite3.connect({db:?})\nc.executescript({sql:?})\nc.commit()\n"
        ))
        .output()
        .expect("run python3 sqlite3");
    assert!(
        out.status.success(),
        "sqlite {sql}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The reflog of `refs/heads/<branch>`, for asserting a refused update wrote
/// nothing.
fn reflog_of(repo: &TempDir, branch: &str) -> String {
    let out = run_libra_command(&["reflog", "show", branch], repo.path());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn update_ref_oldvalue_cas_revision() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(update_feature(&repo, &c1).status.code(), Some(0));

    // `<oldvalue>` as a revision: HEAD~1 is c1, which is where feature points.
    let out = run_libra_command(
        &["update-ref", "refs/heads/feature", &c2, "HEAD~1"],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "a revision oldvalue that matches must swap: {}",
        stderr_of(&out)
    );
    assert_eq!(feature_tip(&repo), c2);

    // And one that does not match is an ordinary CAS failure.
    let stale = run_libra_command(
        &["update-ref", "refs/heads/feature", &c1, "HEAD~1"],
        repo.path(),
    );
    assert_eq!(stale.status.code(), Some(128), "stale oldvalue must fail");
    assert_eq!(feature_tip(&repo), c2, "the failed CAS left the ref alone");
}

#[test]
fn update_ref_oldvalue_annotated_tag_is_cas_mismatch() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(update_feature(&repo, &c2).status.code(), Some(0));
    let tag = run_libra_command(&["tag", "-m", "release", "annotated"], repo.path());
    assert_eq!(tag.status.code(), Some(0), "tag: {}", stderr_of(&tag));

    // The tag object id is not the ref's current value, so this is a CAS
    // mismatch — NOT a "not a commit" refusal. `<oldvalue>` asserts state; a
    // wrong assertion is a mismatch, exactly as Git reports it.
    let out = run_libra_command(
        &["update-ref", "refs/heads/feature", &c1, "annotated"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(128), "mismatch exits 128");
    let stderr = stderr_of(&out);
    assert!(
        !stderr.contains("not a commit"),
        "oldvalue must not be type-checked: {stderr}"
    );
    assert!(
        !stderr.contains("LBR-CLI-003"),
        "a state mismatch is not an invalid target: {stderr}"
    );
    assert_eq!(feature_tip(&repo), c2, "the mismatch left the ref alone");
}

#[test]
fn update_ref_oldvalue_delete_with_revision_matches() {
    let (repo, _c1, c2) = repo_with_two_commits();
    assert_eq!(update_feature(&repo, &c2).status.code(), Some(0));

    let out = run_libra_command(
        &["update-ref", "-d", "refs/heads/feature", "HEAD"],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "a matching revision oldvalue must allow the delete: {}",
        stderr_of(&out)
    );
    let after = run_libra_command(&["rev-parse", "refs/heads/feature"], repo.path());
    assert_ne!(after.status.code(), Some(0), "the ref is gone");
}

#[test]
fn update_ref_oldvalue_delete_with_revision_mismatch() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(update_feature(&repo, &c2).status.code(), Some(0));

    // feature is at c2; asserting HEAD~1 (c1) must refuse the delete.
    let out = run_libra_command(
        &["update-ref", "-d", "refs/heads/feature", "HEAD~1"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(128), "mismatched delete must fail");
    assert_eq!(feature_tip(&repo), c2, "the ref survived");
    assert_ne!(c1, c2);
}

#[test]
fn update_ref_oldvalue_unresolvable_changes_nothing() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(update_feature(&repo, &c2).status.code(), Some(0));
    let before = ref_state(&repo, "feature");

    // A short/garbage oldvalue no longer fails a fixed-length hex check; it
    // fails to resolve. Either way the refusal must leave the ref and its
    // reflog exactly as they were.
    for bad in ["deadbeef", "no-such-revision"] {
        let out = run_libra_command(&["update-ref", "refs/heads/feature", &c1, bad], repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "{bad} as oldvalue must be refused: {}",
            stderr_of(&out)
        );
        assert!(
            stderr_of(&out).contains("LBR-CLI-003"),
            "an unresolvable oldvalue is LBR-CLI-003: {}",
            stderr_of(&out)
        );
        let after = ref_state(&repo, "feature");
        assert_eq!(after.0, before.0, "{bad} moved the ref");
        assert_eq!(after.1, before.1, "{bad} wrote a reflog entry");
    }
}

// ── CT1-03 policy invariants ─────────────────────────────────────────────────
// Widening the operand parsing must not open a bypass: protect/archive
// metadata is still enforced INSIDE the transaction, and a metadata read that
// fails still refuses the write (fail-closed) with a repository code.

/// The ref tip (or `None`) plus the reflog, captured so a refusal can be shown
/// to have changed neither.
fn ref_state(repo: &TempDir, branch: &str) -> (Option<String>, String) {
    let full = format!("refs/heads/{branch}");
    let tip = run_libra_command(&["rev-parse", &full], repo.path());
    let tip = tip.status.success().then(|| stdout_trimmed(&tip));
    (tip, reflog_of(repo, branch))
}

/// Assert a refused operation exited 128 with `code` and changed nothing.
fn assert_refused_and_unchanged(
    repo: &TempDir,
    branch: &str,
    before: (Option<String>, String),
    out: &Output,
    code: &str,
) {
    assert_eq!(
        out.status.code(),
        Some(128),
        "the refusal must exit 128: {}",
        stderr_of(out)
    );
    let stderr = stderr_of(out);
    assert!(
        stderr.contains(code),
        "expected {code} in the refusal: {stderr}"
    );
    let after = ref_state(repo, branch);
    assert_eq!(after.0, before.0, "the refusal moved {branch}");
    assert_eq!(
        after.1, before.1,
        "the refusal wrote a reflog entry for {branch}"
    );
}

/// Seed `refs/heads/policy` at HEAD and mark it with `key`.
fn repo_with_marked_branch(key: &str) -> (TempDir, String) {
    let (repo, _c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(&["update-ref", "refs/heads/policy", &c2], repo.path())
            .status
            .code(),
        Some(0)
    );
    let set = run_libra_command(
        &["metadata", "set", "--branch", "policy", key, "true"],
        repo.path(),
    );
    assert_eq!(set.status.code(), Some(0), "metadata: {}", stderr_of(&set));
    (repo, c2)
}

/// A branch NAME that carries policy metadata but has no ref: `metadata set`
/// requires the branch to exist, so mark it and then drop the ref row
/// directly. That is the only way to reach the "create a branch that is
/// already protected" path.
fn repo_with_marked_absent_branch(key: &str) -> (TempDir, String) {
    let (repo, _c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(&["update-ref", "refs/heads/fresh", &c2], repo.path())
            .status
            .code(),
        Some(0)
    );
    let set = run_libra_command(
        &["metadata", "set", "--branch", "fresh", key, "true"],
        repo.path(),
    );
    assert_eq!(set.status.code(), Some(0), "metadata: {}", stderr_of(&set));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        use libra::storage::{
            git_store::{RefKey, RefTarget},
            runtime::open_git_store_read_write,
        };
        let store = open_git_store_read_write(&repo.path().join(".libra"))
            .await
            .expect("open git store");
        store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "fresh".to_string(),
                },
                Some(&RefTarget::Direct(c2.clone())),
                None,
                &[],
            )
            .await
            .expect("delete fresh branch ref");
    });
    let gone = run_libra_command(&["rev-parse", "refs/heads/fresh"], repo.path());
    assert!(!gone.status.success(), "the ref row should be gone");
    (repo, c2)
}

#[test]
fn update_ref_policy_update_protected() {
    let (repo, c2) = repo_with_marked_branch("protect");
    let before = ref_state(&repo, "policy");
    // A value that really would move the ref, so the refusal cannot be
    // mistaken for a no-op.
    let out = run_libra_command(&["update-ref", "refs/heads/policy", "HEAD~1"], repo.path());
    assert_refused_and_unchanged(&repo, "policy", before, &out, "LBR-POLICY-001");
    assert_eq!(
        ref_state(&repo, "policy").0,
        Some(c2),
        "the protected branch is still at its original tip"
    );
}

#[test]
fn update_ref_policy_create_protected() {
    let (repo, c2) = repo_with_marked_absent_branch("protect");
    let before = ref_state(&repo, "fresh");
    let out = run_libra_command(&["update-ref", "refs/heads/fresh", &c2], repo.path());
    assert_refused_and_unchanged(&repo, "fresh", before, &out, "LBR-POLICY-001");
    let after = run_libra_command(&["rev-parse", "refs/heads/fresh"], repo.path());
    assert!(!after.status.success(), "the ref was not created");
}

#[test]
fn update_ref_policy_delete_protected() {
    let (repo, _c2) = repo_with_marked_branch("protect");
    let before = ref_state(&repo, "policy");
    let out = run_libra_command(&["update-ref", "-d", "refs/heads/policy"], repo.path());
    assert_refused_and_unchanged(&repo, "policy", before, &out, "LBR-POLICY-001");
}

#[test]
fn update_ref_policy_update_archived() {
    let (repo, c2) = repo_with_marked_branch("archive");
    let before = ref_state(&repo, "policy");
    let out = run_libra_command(&["update-ref", "refs/heads/policy", &c2], repo.path());
    assert_refused_and_unchanged(&repo, "policy", before, &out, "LBR-POLICY-001");
}

#[test]
fn update_ref_policy_create_archived() {
    let (repo, c2) = repo_with_marked_absent_branch("archive");
    let before = ref_state(&repo, "fresh");
    let out = run_libra_command(&["update-ref", "refs/heads/fresh", &c2], repo.path());
    assert_refused_and_unchanged(&repo, "fresh", before, &out, "LBR-POLICY-001");
    let after = run_libra_command(&["rev-parse", "refs/heads/fresh"], repo.path());
    assert!(!after.status.success(), "the ref was not created");
}

#[test]
fn update_ref_policy_delete_archived() {
    let (repo, _c2) = repo_with_marked_branch("archive");
    let before = ref_state(&repo, "policy");
    let out = run_libra_command(&["update-ref", "-d", "refs/heads/policy"], repo.path());
    assert_refused_and_unchanged(&repo, "policy", before, &out, "LBR-POLICY-001");
}

/// A repository whose branch-policy metadata cannot be read at all. The write
/// must be refused (fail-closed), with a repository code — never silently
/// treated as "no policy set".
#[cfg(feature = "storage-sqlite")]
fn repo_with_unreadable_policy_metadata() -> (TempDir, String) {
    let (repo, _c1, c2) = repo_with_two_commits_sqlite();
    assert_eq!(
        run_sqlite(&repo, &["update-ref", "refs/heads/policy", &c2])
            .status
            .code(),
        Some(0)
    );
    repo_sqlite(&repo, "DROP TABLE metadata_kv;");
    (repo, c2)
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn update_ref_policy_update_storage_error() {
    let (repo, c2) = repo_with_unreadable_policy_metadata();
    let before = ref_state(&repo, "policy");
    let out = run_sqlite(&repo, &["update-ref", "refs/heads/policy", &c2]);
    assert_refused_and_unchanged(&repo, "policy", before, &out, "LBR-REPO-003");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn update_ref_policy_create_storage_error() {
    let (repo, c2) = repo_with_unreadable_policy_metadata();
    let before = ref_state(&repo, "fresh");
    let out = run_sqlite(&repo, &["update-ref", "refs/heads/fresh", &c2]);
    assert_refused_and_unchanged(&repo, "fresh", before, &out, "LBR-REPO-003");
    let after = run_sqlite(&repo, &["rev-parse", "refs/heads/fresh"]);
    assert!(!after.status.success(), "the ref was not created");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn update_ref_policy_delete_storage_error() {
    let (repo, _c2) = repo_with_unreadable_policy_metadata();
    let before = ref_state(&repo, "policy");
    let out = run_sqlite(&repo, &["update-ref", "-d", "refs/heads/policy"]);
    assert_refused_and_unchanged(&repo, "policy", before, &out, "LBR-REPO-003");
    let after = run_sqlite(&repo, &["rev-parse", "refs/heads/policy"]);
    assert!(after.status.success(), "the ref survived");
}

// ---------------------------------------------------------------------------
// issues/479 UR-01: `--stdin [-z]` batch transactions and `--no-deref`.
// ---------------------------------------------------------------------------

fn ref_exists(repo: &TempDir, full_ref: &str) -> bool {
    rev_parse(repo, full_ref).status.success()
}

fn stdin_batch(repo: &TempDir, extra_args: &[&str], body: &str) -> Output {
    let mut args: Vec<&str> = vec!["update-ref"];
    args.extend_from_slice(extra_args);
    args.push("--stdin");
    super::run_libra_command_with_stdin(&args, repo.path(), body)
}

/// UR-01 B1: `create`/`update`/`delete`/`verify` each work, one line per ref.
#[test]
fn update_ref_stdin_basic_matrix() {
    let (repo, c1, c2) = repo_with_two_commits();
    // One command per ref per batch (git rejects multiple updates of one ref,
    // verify included — libra mirrors that, see the B3 test).
    let first = format!(
        "create refs/heads/b1 {c1}\nupdate refs/heads/b2 {c1}\nverify refs/heads/main {c2}\n"
    );
    let out = stdin_batch(&repo, &[], &first);
    assert!(
        out.status.success(),
        "stdin batch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ref_exists(&repo, "refs/heads/b1"), "b1 created");
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/b2")),
        c1,
        "b2 created at c1"
    );

    let second = format!("update refs/heads/b2 {c2} {c1}\ndelete refs/heads/b1 {c1}\n");
    let out = stdin_batch(&repo, &[], &second);
    assert!(
        out.status.success(),
        "second stdin batch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/b1"), "b1 deleted");
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/b2")),
        c2,
        "b2 CAS-updated to c2"
    );
}

/// UR-01 B2: an old-value mismatch fails the WHOLE batch atomically.
#[test]
fn update_ref_stdin_failure_is_atomic() {
    let (repo, c1, _c2) = repo_with_two_commits();
    // new2 does not exist, so expecting c1 is a CAS mismatch (the zero id
    // would be "must not exist" and pass).
    let body = format!("update refs/heads/new1 {c1}\nupdate refs/heads/new2 {c1} {c1}\n");
    let out = stdin_batch(&repo, &[], &body);
    assert_eq!(
        out.status.code(),
        Some(128),
        "CAS mismatch must fail the batch: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/new1"), "new1 must not exist");
    assert!(!ref_exists(&repo, "refs/heads/new2"), "new2 must not exist");
}

/// UR-01 B3: two updates of the same ref are refused (git's message shape).
#[test]
fn update_ref_stdin_rejects_multiple_updates_of_one_ref() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let body = format!("update refs/heads/x {c1}\nupdate refs/heads/x {c1}\n");
    let out = stdin_batch(&repo, &[], &body);
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("multiple updates for ref 'refs/heads/x'"),
        "multiple-updates message: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/x"));
}

/// UR-01 B4: `-z` separates a command's ARGUMENTS with NUL (Git's wire
/// format: `create SP <ref> NUL <newvalue> NUL`), not the records.
#[test]
fn update_ref_stdin_z_nul_records() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let body = format!("create refs/heads/z1\0{c1}\0");
    let out = stdin_batch(&repo, &["-z"], &body);
    assert!(
        out.status.success(),
        "-z batch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ref_exists(&repo, "refs/heads/z1"));
}

/// The pre-fix Libra dialect (`create <ref> <newvalue>` NUL) is NOT Git's
/// format: Git keeps `<newvalue>` in its own NUL-separated field and rejects a
/// ref containing a space as `invalid ref format`, so Libra must reject it too.
#[test]
fn update_ref_stdin_z_rejects_space_separated_ref_field() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let body = format!("create refs/heads/z1 {c1}\0");
    let out = stdin_batch(&repo, &["-z"], &body);
    assert_eq!(
        out.status.code(),
        Some(128),
        "non-Git -z layout must be fatal: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid ref format"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ref_exists(&repo, "refs/heads/z1"),
        "nothing may be applied"
    );
}

/// `-z` is the only mode that can carry a value containing spaces (Git applies
/// no C-style quoting there). The revision syntax `:/fix bug` from RV-02 is the
/// concrete case, and `update` requires the <oldvalue> field in `-z` mode.
#[test]
fn update_ref_stdin_z_value_with_spaces() {
    let (repo, c1, _c2) = repo_with_two_commits();
    fs::write(repo.path().join("spaced.txt"), "spaced\n").unwrap();
    assert!(
        run_libra_command(&["add", "spaced.txt"], repo.path())
            .status
            .success()
    );
    let commit = run_libra_command(&["commit", "-m", "fix bug", "--no-verify"], repo.path());
    assert!(
        commit.status.success(),
        "commit with a spaced message failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let out = stdin_batch(
        &repo,
        &["-z"],
        &format!("create refs/heads/sp1\0{c1}\0update refs/heads/sp2\0:/fix bug\0{ZERO_SHA1}\0"),
    );
    assert!(
        out.status.success(),
        "-z spaced-value batch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ref_exists(&repo, "refs/heads/sp1"));
    assert!(
        ref_exists(&repo, "refs/heads/sp2"),
        "`:/fix bug` should resolve in -z mode"
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/sp2")),
        stdout_trimmed(&rev_parse(&repo, "HEAD")),
        "the spaced message search must select the matching commit"
    );
}

/// Git distinguishes an ABSENT field (end of input: fatal) from an EMPTY field
/// (meaning "no value"): `update <ref> NUL <new> NUL NUL` is an unconditional
/// update, and an empty `<oldvalue>` must not swallow the next command.
#[test]
fn update_ref_stdin_z_empty_oldvalue_field() {
    let (repo, c1, c2) = repo_with_two_commits();
    // Empty trailing field -> no CAS at all. (One command per ref per batch:
    // Git rejects a second update of the same ref in one batch.)
    let created = stdin_batch(&repo, &["-z"], &format!("create refs/heads/e1\0{c1}\0"));
    assert!(
        created.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let out = stdin_batch(&repo, &["-z"], &format!("update refs/heads/e1\0{c2}\0\0"));
    assert!(
        out.status.success(),
        "empty <oldvalue> must mean \"no CAS\": {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/e1")), c2);

    // An empty <oldvalue> must not consume the following command.
    let out = stdin_batch(
        &repo,
        &["-z"],
        &format!("delete refs/heads/e1\0\0create refs/heads/e2\0{c1}\0"),
    );
    assert!(
        out.status.success(),
        "empty <oldvalue> before another command: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/e1"), "e1 must be deleted");
    assert!(ref_exists(&repo, "refs/heads/e2"), "e2 must be created");
}

#[test]
fn update_ref_stdin_delete_rejects_explicit_zero_old() {
    let (repo, c1, _c2) = repo_with_two_commits();
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/heads/stdin-zero-existing", &c1],
            repo.path(),
        ),
        "create stdin zero-delete fixture",
    );

    let cases = vec![
        (
            vec![],
            format!("delete refs/heads/stdin-zero-existing {ZERO_SHA1}\n"),
            "refs/heads/stdin-zero-existing",
            true,
        ),
        (
            vec!["-z"],
            format!("delete refs/heads/stdin-zero-existing\0{ZERO_SHA1}\0"),
            "refs/heads/stdin-zero-existing",
            true,
        ),
        (
            vec![],
            format!("delete refs/heads/stdin-zero-missing {ZERO_SHA1}\n"),
            "refs/heads/stdin-zero-missing",
            false,
        ),
        (
            vec!["-z"],
            format!("delete refs/heads/stdin-zero-missing\0{ZERO_SHA1}\0"),
            "refs/heads/stdin-zero-missing",
            false,
        ),
    ];

    for (args, body, ref_name, originally_present) in cases {
        let output = stdin_batch(&repo, &args, &body);
        assert_eq!(output.status.code(), Some(128), "stdin: {body:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("delete {ref_name}: zero <old-oid>")),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(ref_exists(&repo, ref_name), originally_present);
    }

    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/heads/stdin-empty-existing", &c1],
            repo.path(),
        ),
        "create stdin empty-old fixture",
    );
    for ref_name in [
        "refs/heads/stdin-empty-existing",
        "refs/heads/stdin-empty-missing",
    ] {
        let output = stdin_batch(&repo, &["-z"], &format!("delete {ref_name}\0\0"));
        assert_cli_success(&output, "stdin -z delete with empty old");
        assert!(!ref_exists(&repo, ref_name));
    }

    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/heads/stdin-quoted-empty-existing", &c1],
            repo.path(),
        ),
        "create stdin quoted-empty-old fixture",
    );
    for ref_name in [
        "refs/heads/stdin-quoted-empty-existing",
        "refs/heads/stdin-quoted-empty-missing",
    ] {
        let output = stdin_batch(&repo, &[], &format!("delete {ref_name} \"\"\n"));
        assert_cli_success(&output, "stdin LF delete with quoted empty old");
        assert!(!ref_exists(&repo, ref_name));
    }
}

/// An ABSENT field is end-of-input, which Git treats as fatal.
#[test]
fn update_ref_stdin_z_missing_field_is_fatal() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &["-z"],
        &format!("create refs/heads/m1\0{c1}\0delete refs/heads/m1\0"),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "absent <oldvalue> is fatal: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unexpected end of input"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ref_exists(&repo, "refs/heads/m1"),
        "the whole batch must apply nothing"
    );

    let empty_new = stdin_batch(&repo, &["-z"], "create refs/heads/m2\0\0");
    assert_eq!(empty_new.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&empty_new.stderr).contains("missing <newvalue>"),
        "stderr: {}",
        String::from_utf8_lossy(&empty_new.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/m2"));
}

/// Git: `verify` with NO `<oldvalue>` (LF) or an EMPTY one (`-z`) asserts the
/// ref does NOT exist — the empty value is the all-zero id, not "any value".
#[test]
fn update_ref_verify_without_value_requires_absence() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert!(
        stdin_batch(&repo, &[], "verify refs/heads/main\n")
            .status
            .code()
            .is_some_and(|code| code != 0),
        "LF `verify <ref>` on an existing ref must fail"
    );
    assert!(
        stdin_batch(&repo, &[], "verify refs/heads/absent\n")
            .status
            .success(),
        "LF `verify <ref>` on an absent ref must succeed"
    );

    assert_eq!(
        stdin_batch(&repo, &["-z"], "verify refs/heads/main\0\0")
            .status
            .code(),
        Some(128),
        "-z `verify <ref> NUL NUL` on an existing ref must fail"
    );
    assert!(
        stdin_batch(&repo, &["-z"], "verify refs/heads/absent\0\0")
            .status
            .success(),
        "-z `verify <ref> NUL NUL` on an absent ref must succeed"
    );

    // A matching value still verifies the ref's current commit.
    assert!(
        stdin_batch(&repo, &["-z"], &format!("verify refs/heads/main\0{c2}\0"))
            .status
            .success(),
        "-z: an explicit matching <oldvalue> verifies"
    );
    // The stated matrix needs both modes: LF matching and mismatching values.
    assert!(
        stdin_batch(&repo, &[], &format!("verify refs/heads/main {c2}\n"))
            .status
            .success(),
        "LF: an explicit matching <oldvalue> verifies"
    );
    assert_eq!(
        stdin_batch(&repo, &[], &format!("verify refs/heads/main {c1}\n"))
            .status
            .code(),
        Some(128),
        "LF: a mismatching <oldvalue> fails"
    );
}

/// Git acknowledges commands as it reads them, so a later malformed command must
/// not swallow the earlier `<cmd>: ok` lines.
#[test]
fn update_ref_stdin_keeps_earlier_acknowledgements_on_late_error() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/late {c1}\nbogus\n"),
    );
    assert_eq!(out.status.code(), Some(128), "malformed command is fatal");
    assert!(
        stdout_trimmed(&out).contains("start: ok"),
        "earlier acknowledgements must survive: {}",
        stdout_trimmed(&out)
    );

    let z = stdin_batch(
        &repo,
        &["-z"],
        &format!("start\0create refs/heads/late2\0{c1}\0bogus\0"),
    );
    assert_eq!(z.status.code(), Some(128));
    assert!(
        stdout_trimmed(&z).contains("start: ok"),
        "-z acknowledgements must survive: {}",
        stdout_trimmed(&z)
    );
    assert!(!ref_exists(&repo, "refs/heads/late"), "nothing is applied");
    assert!(!ref_exists(&repo, "refs/heads/late2"), "nothing is applied");

    // Both acknowledgements (`start: ok` AND `prepare: ok`) must survive a
    // malformed command that follows the prepare, in BOTH input modes.
    let lf_prepared = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/late3 {c1}\nprepare\nbogus\n"),
    );
    assert_eq!(lf_prepared.status.code(), Some(128));
    assert_eq!(
        stdout_trimmed(&lf_prepared),
        "start: ok\nprepare: ok",
        "LF acknowledgements: {}",
        stdout_trimmed(&lf_prepared)
    );

    let z_prepared = stdin_batch(
        &repo,
        &["-z"],
        &format!("start\0create refs/heads/late4\0{c1}\0prepare\0bogus\0"),
    );
    assert_eq!(z_prepared.status.code(), Some(128));
    assert_eq!(
        stdout_trimmed(&z_prepared),
        "start: ok\nprepare: ok",
        "-z acknowledgements: {}",
        stdout_trimmed(&z_prepared)
    );
    assert!(!ref_exists(&repo, "refs/heads/late3"), "nothing is applied");
    assert!(!ref_exists(&repo, "refs/heads/late4"), "nothing is applied");
}

/// Git validates the queued updates during `prepare` (it locks the refs there),
/// so a `create` of an existing ref must fail at `prepare` without `prepare: ok`.
#[test]
fn update_ref_stdin_prepare_validates_preconditions() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/main {c1}\nprepare\ncommit\n"),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "prepare must validate the create"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("prepare: cannot lock ref"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout_trimmed(&out),
        "start: ok",
        "`prepare: ok` must not be printed for a failing prepare"
    );

    // A CAS mismatch is also reported at prepare.
    let cas = stdin_batch(
        &repo,
        &[],
        &format!("start\nupdate refs/heads/main {c1} {ZERO_SHA1}\nprepare\ncommit\n"),
    );
    assert_eq!(cas.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&cas.stderr).contains("prepare: cannot lock ref"),
        "stderr: {}",
        String::from_utf8_lossy(&cas.stderr)
    );
    assert!(!stdout_trimmed(&cas).contains("prepare: ok"));
}

/// Git allows a fresh `start` after a finished transaction; per-transaction
/// state must be reset. Commands after `commit`/`abort` (including
/// `option no-deref`) are refused.
#[test]
fn update_ref_stdin_reopens_transaction_and_checks_closed_phase() {
    let (repo, c1, _c2) = repo_with_two_commits();

    let reopened = stdin_batch(
        &repo,
        &[],
        &format!(
            "start\ncreate refs/heads/r1 {c1}\ncommit\nstart\ncreate refs/heads/r2 {c1}\ncommit\n"
        ),
    );
    assert!(
        reopened.status.success(),
        "two transactions in one batch: {}",
        String::from_utf8_lossy(&reopened.stderr)
    );
    assert_eq!(
        stdout_trimmed(&reopened),
        "start: ok\ncommit: ok\nstart: ok\ncommit: ok"
    );
    assert!(ref_exists(&repo, "refs/heads/r1"));
    assert!(ref_exists(&repo, "refs/heads/r2"));

    let after_abort = stdin_batch(
        &repo,
        &[],
        &format!("start\nabort\ncreate refs/heads/r3 {c1}\n"),
    );
    assert_eq!(after_abort.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&after_abort.stderr).contains("transaction is closed"),
        "stderr: {}",
        String::from_utf8_lossy(&after_abort.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/r3"));

    let option_after_commit = stdin_batch(&repo, &[], "start\ncommit\noption no-deref\n");
    assert_eq!(option_after_commit.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&option_after_commit.stderr).contains("transaction is closed"));
}

/// The protocol is interactive: `start: ok` must reach the caller while stdin is
/// still open, or a client that waits for it would deadlock.
#[test]
fn update_ref_stdin_ack_is_streamed_before_stdin_closes() {
    use std::{
        io::{BufRead, BufReader, Read as _, Write as _},
        process::Stdio,
        time::Duration,
    };

    let (repo, _c1, _c2) = repo_with_two_commits();
    let mut child = super::base_libra_command(&["update-ref", "--stdin"], repo.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra update-ref --stdin");

    let mut stdin = child.child.stdin.take().expect("child stdin");
    let stdout = child.child.stdout.take().expect("child stdout");
    stdin.write_all(b"start\n").expect("write start");
    stdin.flush().expect("flush start");

    // The reader keeps stdout open until EOF: closing it after the first line
    // would make the child's next acknowledgement fail with EPIPE (which the
    // command reports as a fatal output error after committing).
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut first = String::new();
        let _ = reader.read_line(&mut first);
        let _ = sender.send(first);
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        rest
    });
    let line = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("`start: ok` must arrive before stdin is closed");
    assert_eq!(line.trim(), "start: ok");

    stdin.write_all(b"commit\n").expect("write commit");
    drop(stdin);
    let status = child.child.wait().expect("wait for child");
    let rest = reader_thread.join().expect("reader thread");
    let output = child
        .wait_with_output()
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(
        status.success(),
        "streamed transaction exits 0 (rest of stdout: {rest:?}, wait error: {output})"
    );
    assert!(rest.contains("commit: ok"), "rest of stdout: {rest:?}");
}

/// Git lets `prepare` be closed by `abort` (UR-01 T2), and a `delete` of an
/// absent ref is a no-op even inside a prepared transaction.
#[test]
fn update_ref_stdin_abort_after_prepare_and_delete_missing() {
    let (repo, c1, _c2) = repo_with_two_commits();

    let out = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/pa1 {c1}\nprepare\nabort\n"),
    );
    assert!(
        out.status.success(),
        "abort must close a prepared transaction: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_trimmed(&out), "start: ok\nprepare: ok\nabort: ok");
    assert!(
        !ref_exists(&repo, "refs/heads/pa1"),
        "abort applies nothing"
    );

    let missing = stdin_batch(
        &repo,
        &[],
        "start\ndelete refs/heads/absent\nprepare\ncommit\n",
    );
    assert!(
        missing.status.success(),
        "deleting an absent ref is a no-op: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert_eq!(
        stdout_trimmed(&missing),
        "start: ok\nprepare: ok\ncommit: ok"
    );
}

/// `--json` accumulates every transaction committed in the batch, even when a
/// later transaction is aborted.
#[test]
fn update_ref_stdin_json_reports_all_committed_transactions() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &["--json"],
        &format!("start\ncreate refs/heads/js1 {c1}\ncommit\nstart\nabort\n"),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Protocol acknowledgements share stdout with the JSON envelope, so match
    // the envelope fields instead of parsing the whole stream.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"committed\": true"),
        "an earlier commit must still be reported: {stdout}"
    );
    assert!(
        stdout.contains("refs/heads/js1"),
        "the committed ref must be listed: {stdout}"
    );
}

/// A closed stdout must be detected BEFORE the commit, so the refs never move.
#[test]
fn update_ref_stdin_refuses_commit_when_stdout_is_closed() {
    use std::{io::Write as _, process::Stdio};

    let (repo, c1, _c2) = repo_with_two_commits();
    let mut child = super::base_libra_command(&["update-ref", "--stdin"], repo.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra update-ref --stdin");

    let mut stdin = child.child.stdin.take().expect("child stdin");
    // Close the read end before the transaction commits: a plain batch prints
    // nothing before `commit: ok`, so only the pre-commit probe can catch this.
    drop(child.child.stdout.take());
    let _ = stdin.write_all(format!("create refs/heads/closed1 {c1}\ncommit\n").as_bytes());
    let _ = stdin.flush();
    drop(stdin);

    let output = child.wait_with_output().expect("wait for child");
    assert_eq!(
        output.status.code(),
        Some(128),
        "a closed stdout must fail the batch with exit code 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !ref_exists(&repo, "refs/heads/closed1"),
        "no ref may be written when the acknowledgement channel is gone"
    );
}

/// `-z` handles a multi-command batch and the transaction commands.
#[test]
fn update_ref_stdin_z_multi_command_batch() {
    let (repo, c1, c2) = repo_with_two_commits();
    let body = format!(
        "create refs/heads/m1\0{c1}\0create refs/heads/m2\0{c2}\0verify refs/heads/main\0{c2}\0"
    );
    let out = stdin_batch(&repo, &["-z"], &body);
    assert!(
        out.status.success(),
        "-z multi batch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Plain (non-transaction) batches are silent, like Git.
    assert_eq!(stdout_trimmed(&out), "");
    assert!(ref_exists(&repo, "refs/heads/m1"));
    assert!(ref_exists(&repo, "refs/heads/m2"));

    let txn = format!("start\0create refs/heads/m3\0{c1}\0prepare\0commit\0");
    let out = stdin_batch(&repo, &["-z"], &txn);
    assert!(
        out.status.success(),
        "-z transaction failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_trimmed(&out), "start: ok\nprepare: ok\ncommit: ok");
    assert!(ref_exists(&repo, "refs/heads/m3"));
}

/// UR-01 T1/T2/T3: the start/prepare/commit/abort state machine prints
/// `<cmd>: ok` and commit/abort control whether anything is applied.
#[test]
fn update_ref_stdin_transaction_matrix() {
    let (repo, c1, _c2) = repo_with_two_commits();

    // Git's order: queue the commands, prepare, then commit.
    let committed = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/t1 {c1}\nprepare\ncommit\n"),
    );
    assert!(
        committed.status.success(),
        "commit transaction failed: {}",
        String::from_utf8_lossy(&committed.stderr)
    );
    let out = stdout_trimmed(&committed);
    assert_eq!(out, "start: ok\nprepare: ok\ncommit: ok", "ok lines: {out}");
    assert!(ref_exists(&repo, "refs/heads/t1"));

    let aborted = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/t2 {c1}\nabort\n"),
    );
    assert!(
        aborted.status.success(),
        "abort transaction failed: {}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert_eq!(
        stdout_trimmed(&aborted),
        "start: ok\nabort: ok",
        "abort lines"
    );
    assert!(!ref_exists(&repo, "refs/heads/t2"), "abort applies nothing");

    // T3: an update after commit is refused ("transaction is closed").
    let after = stdin_batch(
        &repo,
        &[],
        &format!("start\ncommit\nupdate refs/heads/t3 {c1}\n"),
    );
    assert_eq!(after.status.code(), Some(128), "closed transaction");
    assert!(
        String::from_utf8_lossy(&after.stderr).contains("transaction is closed"),
        "closed message: {}",
        String::from_utf8_lossy(&after.stderr)
    );

    // A nested start is refused.
    let nested = stdin_batch(&repo, &[], "start\nstart\n");
    assert_eq!(nested.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&nested.stderr).contains("cannot restart ongoing transaction"),
        "nested start message: {}",
        String::from_utf8_lossy(&nested.stderr)
    );

    // After `prepare` only commit/abort may follow (Git: "prepared transactions
    // can only be closed") — a queued update in that window is refused and
    // nothing is applied.
    let late = stdin_batch(
        &repo,
        &[],
        &format!("start\nprepare\ncreate refs/heads/t4 {c1}\ncommit\n"),
    );
    assert_eq!(late.status.code(), Some(128), "post-prepare update");
    assert!(
        String::from_utf8_lossy(&late.stderr).contains("prepared transactions can only be closed"),
        "prepared message: {}",
        String::from_utf8_lossy(&late.stderr)
    );
    assert!(!ref_exists(&repo, "refs/heads/t4"), "nothing is applied");

    // A second `prepare` after a successful one is refused the same way.
    let double_prepare = stdin_batch(&repo, &[], "start\nprepare\nprepare\n");
    assert_eq!(double_prepare.status.code(), Some(128));

    // An explicit transaction left uncommitted at end of input applies nothing
    // but still exits 0, like Git.
    let dangling = stdin_batch(&repo, &[], &format!("start\ncreate refs/heads/t5 {c1}\n"));
    assert!(
        dangling.status.success(),
        "an uncommitted transaction exits 0: {}",
        String::from_utf8_lossy(&dangling.stderr)
    );
    assert_eq!(stdout_trimmed(&dangling), "start: ok");
    assert!(
        !ref_exists(&repo, "refs/heads/t5"),
        "an uncommitted transaction applies nothing"
    );
    let prepared_only = stdin_batch(
        &repo,
        &[],
        &format!("start\ncreate refs/heads/t6 {c1}\nprepare\n"),
    );
    assert!(prepared_only.status.success());
    assert!(!ref_exists(&repo, "refs/heads/t6"));

    // A plain batch with no `start` still commits on its `commit` line.
    let implicit = stdin_batch(&repo, &[], &format!("create refs/heads/t7 {c1}\ncommit\n"));
    assert!(implicit.status.success());
    assert_eq!(stdout_trimmed(&implicit), "commit: ok");
    assert!(ref_exists(&repo, "refs/heads/t7"));

    // `commit: ok` must not be printed when the commit itself fails.
    let failing = stdin_batch(
        &repo,
        &[],
        &format!("start\nupdate refs/heads/main {c1} {ZERO_SHA1}\ncommit\n"),
    );
    assert_eq!(failing.status.code(), Some(128), "CAS failure is fatal");
    assert!(
        !stdout_trimmed(&failing).contains("commit: ok"),
        "a failed commit must not acknowledge success: {}",
        stdout_trimmed(&failing)
    );
}

/// UR-01 + RBT-02: invalid/unsupported root ref names fail the whole batch with
/// the invalid-target class (129 / `LBR-CLI-003`) and apply nothing.
#[test]
fn update_ref_stdin_out_of_scope_ref_aborts_batch() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let body = format!("create refs/heads/ok {c1}\ncreate not_a_valid_root_ref {c1}\n");
    let out = stdin_batch(&repo, &[], &body);
    assert_eq!(
        out.status.code(),
        Some(129),
        "out-of-scope ref must be 129: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Error-Code: LBR-CLI-003"),
        "stable code: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ref_exists(&repo, "refs/heads/ok"),
        "nothing may be applied"
    );

    // Under RBT-02, `symref-update HEAD refs/heads/main` succeeds.
    let symref = stdin_batch(&repo, &[], "symref-update HEAD refs/heads/main\n");
    assert_eq!(symref.status.code(), Some(0), "{}", stderr_of(&symref));
}

/// UR-01: `--no-deref` and `option no-deref` are accepted and change nothing
/// (no symbolic refs exist inside the `refs/heads/*` scope).
#[test]
fn update_ref_no_deref_accepted() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &["--no-deref"],
        &format!("option no-deref\ncreate refs/heads/nd1 {c1}\n"),
    );
    assert!(
        out.status.success(),
        "--no-deref batch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ref_exists(&repo, "refs/heads/nd1"));

    // The argv form accepts the flag as a no-op too.
    let argv = run_libra_command(
        &["update-ref", "--no-deref", "refs/heads/nd2", &c1],
        repo.path(),
    );
    assert!(
        argv.status.success(),
        "--no-deref argv form failed: {}",
        String::from_utf8_lossy(&argv.stderr)
    );
    assert!(ref_exists(&repo, "refs/heads/nd2"));
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URC-01: public `--create-reflog` compatibility no-op
// ─────────────────────────────────────────────────────────────────────────────

fn snapshot_all_refs(repo: &TempDir) -> String {
    let out = run_libra_command(
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "for-each-ref snapshot failed: {}",
        stderr_of(&out)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn reflog_of_ref(repo: &TempDir, ref_name: &str) -> String {
    let out = run_libra_command(&["reflog", "show", ref_name], repo.path());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn urc01_create_reflog_heads() {
    let (repo, c1, c2) = repo_with_two_commits();
    let create = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "urc01 create reason",
            "refs/heads/urc01-branch",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(
        create.status.code(),
        Some(0),
        "--create-reflog create failed: {}",
        stderr_of(&create)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/urc01-branch")),
        c1
    );
    let log_create = reflog_of_ref(&repo, "refs/heads/urc01-branch");
    assert!(
        log_create.contains("urc01 create reason"),
        "expected -m reason in reflog after create, got:\n{log_create}"
    );

    let update = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "urc01 update reason",
            "refs/heads/urc01-branch",
            &c2,
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(
        update.status.code(),
        Some(0),
        "--create-reflog update failed: {}",
        stderr_of(&update)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/urc01-branch")),
        c2
    );
    let log_update = reflog_of_ref(&repo, "refs/heads/urc01-branch");
    assert!(
        log_update.contains("urc01 update reason"),
        "expected -m reason in reflog after update, got:\n{log_update}"
    );
}

#[test]
fn urc01_create_reflog_stdin_failure_refs() {
    let (repo, c1, c2) = repo_with_two_commits();
    let seed = run_libra_command(&["update-ref", "refs/heads/existing", &c1], repo.path());
    assert_eq!(seed.status.code(), Some(0));

    let refs_before = snapshot_all_refs(&repo);
    // First command would succeed; second fails CAS against existing.
    let body = format!("create refs/heads/new-branch {c2}\nupdate refs/heads/existing {c2} {c2}\n");
    let out = stdin_batch(&repo, &["--create-reflog", "-m", "should-rollback"], &body);
    assert!(
        !out.status.success(),
        "failing --create-reflog stdin batch must fail"
    );
    assert_eq!(
        snapshot_all_refs(&repo),
        refs_before,
        "failing --create-reflog stdin batch must preserve all refs"
    );
    assert!(!ref_exists(&repo, "refs/heads/new-branch"));
}

#[test]
fn urc01_create_reflog_stdin_failure_reflogs() {
    let (repo, c1, c2) = repo_with_two_commits();
    let seed = run_libra_command(
        &["update-ref", "-m", "seed", "refs/heads/existing", &c1],
        repo.path(),
    );
    assert_eq!(seed.status.code(), Some(0));

    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let existing_log_before = reflog_of_ref(&repo, "refs/heads/existing");
    let new_log_before = reflog_of_ref(&repo, "refs/heads/new-branch");

    let body = format!("create refs/heads/new-branch {c2}\nupdate refs/heads/existing {c2} {c2}\n");
    let out = stdin_batch(&repo, &["--create-reflog", "-m", "should-rollback"], &body);
    assert!(
        !out.status.success(),
        "failing --create-reflog stdin batch must fail"
    );
    assert_eq!(
        reflog_of_ref(&repo, "HEAD"),
        head_log_before,
        "HEAD reflog must remain unchanged"
    );
    assert_eq!(
        reflog_of_ref(&repo, "refs/heads/existing"),
        existing_log_before,
        "existing branch reflog must remain unchanged"
    );
    assert_eq!(
        reflog_of_ref(&repo, "refs/heads/new-branch"),
        new_log_before,
        "uncreated branch must have no reflog entries"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URM-10: direct `refs/remotes/<remote>/HEAD` CRUD/CAS & symbolic rejection
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(feature = "storage-sqlite")]
fn run_sqlite(repo: &TempDir, args: &[&str]) -> Output {
    super::run_libra_command_with_env(args, repo.path(), &[("LIBRA_STORAGE_BACKEND", "sqlite")])
}

#[cfg(feature = "storage-sqlite")]
fn stdin_batch_sqlite(repo: &TempDir, extra_args: &[&str], body: &str) -> Output {
    let mut args: Vec<&str> = vec!["update-ref"];
    args.extend_from_slice(extra_args);
    args.push("--stdin");
    super::run_libra_command_with_stdin_and_env(
        &args,
        repo.path(),
        body,
        &[("LIBRA_STORAGE_BACKEND", "sqlite")],
    )
}

#[cfg(feature = "storage-sqlite")]
fn repo_with_two_commits_sqlite() -> (TempDir, String, String) {
    let repo = TempDir::new().expect("tempdir");
    let init = run_sqlite(&repo, &["init"]);
    assert!(
        init.status.success(),
        "sqlite init failed: {}",
        stderr_of(&init)
    );
    assert!(
        run_sqlite(&repo, &["config", "user.name", "Tester"])
            .status
            .success()
    );
    assert!(
        run_sqlite(&repo, &["config", "user.email", "tester@example.com"])
            .status
            .success()
    );

    fs::write(repo.path().join("f.txt"), "one\n").unwrap();
    assert!(run_sqlite(&repo, &["add", "f.txt"]).status.success());
    let first = run_sqlite(&repo, &["commit", "-m", "first", "--no-verify"]);
    assert!(
        first.status.success(),
        "first commit: {}",
        stderr_of(&first)
    );
    let c1 = stdout_trimmed(&run_sqlite(&repo, &["rev-parse", "HEAD"]));

    fs::write(repo.path().join("f.txt"), "two\n").unwrap();
    assert!(run_sqlite(&repo, &["add", "f.txt"]).status.success());
    let second = run_sqlite(&repo, &["commit", "-m", "second", "--no-verify"]);
    assert!(
        second.status.success(),
        "second commit: {}",
        stderr_of(&second)
    );
    let c2 = stdout_trimmed(&run_sqlite(&repo, &["rev-parse", "HEAD"]));
    assert_ne!(c1, c2);
    (repo, c1, c2)
}

#[cfg(feature = "storage-sqlite")]
fn sqlite_scalar(repo: &TempDir, query: &str) -> String {
    let db = repo.path().join(".libra/libra.db");
    let out = crate::command::sqlite_python_command()
        .arg("-c")
        .arg(format!(
            "import sqlite3\nc = sqlite3.connect({db:?})\nrow = c.execute({query:?}).fetchone()\nprint('' if row is None else row[0])\n"
        ))
        .output()
        .expect("run python3 sqlite3");
    assert!(
        out.status.success(),
        "sqlite query {query}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn urm10_remote_head_direct_create_read() {
    let (repo, c1, c2) = repo_with_two_commits();
    // Create via argv update on missing remote HEAD.
    let create_argv = run_libra_command(
        &["update-ref", "refs/remotes/origin/HEAD", &c1],
        repo.path(),
    );
    assert_eq!(
        create_argv.status.code(),
        Some(0),
        "argv direct remote HEAD create failed: {}",
        stderr_of(&create_argv)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c1
    );

    // Create via stdin `create` on another missing remote HEAD.
    let create_stdin = stdin_batch(
        &repo,
        &[],
        &format!("create refs/remotes/upstream/HEAD {c2}\n"),
    );
    assert_eq!(
        create_stdin.status.code(),
        Some(0),
        "stdin direct remote HEAD create failed: {}",
        stderr_of(&create_stdin)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/upstream/HEAD")),
        c2
    );
}

#[test]
fn urm10_remote_head_update_cas() {
    let (repo, c1, c2) = repo_with_two_commits();
    let create = run_libra_command(
        &["update-ref", "refs/remotes/origin/HEAD", &c1, ZERO_SHA1],
        repo.path(),
    );
    assert_eq!(create.status.code(), Some(0), "{}", stderr_of(&create));

    let upd = run_libra_command(
        &["update-ref", "refs/remotes/origin/HEAD", &c2, &c1],
        repo.path(),
    );
    assert_eq!(upd.status.code(), Some(0), "{}", stderr_of(&upd));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c2
    );

    // Stdin CAS update back to c1.
    let stdin_upd = stdin_batch(
        &repo,
        &[],
        &format!("update refs/remotes/origin/HEAD {c1} {c2}\n"),
    );
    assert_eq!(
        stdin_upd.status.code(),
        Some(0),
        "{}",
        stderr_of(&stdin_upd)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c1
    );
}

#[test]
fn urm10_remote_head_delete_and_verify() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/HEAD", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );

    // Verify matching live snapshot succeeds; wrong OID fails.
    let verify_ok = stdin_batch(
        &repo,
        &[],
        &format!("verify refs/remotes/origin/HEAD {c1}\n"),
    );
    assert_eq!(
        verify_ok.status.code(),
        Some(0),
        "{}",
        stderr_of(&verify_ok)
    );
    let verify_bad = stdin_batch(
        &repo,
        &[],
        &format!("verify refs/remotes/origin/HEAD {c2}\n"),
    );
    assert_eq!(verify_bad.status.code(), Some(128));

    // Delete with exact oldvalue via argv succeeds.
    let del = run_libra_command(
        &["update-ref", "-d", "refs/remotes/origin/HEAD", &c1],
        repo.path(),
    );
    assert_eq!(del.status.code(), Some(0), "{}", stderr_of(&del));
    assert!(!ref_exists(&repo, "refs/remotes/origin/HEAD"));

    // Verify absence with zero OID succeeds.
    let verify_absent = stdin_batch(&repo, &[], "verify refs/remotes/origin/HEAD\n");
    assert_eq!(
        verify_absent.status.code(),
        Some(0),
        "{}",
        stderr_of(&verify_absent)
    );

    // Re-create and delete via stdin.
    let recreate = stdin_batch(
        &repo,
        &[],
        &format!("create refs/remotes/origin/HEAD {c2}\n"),
    );
    assert_eq!(recreate.status.code(), Some(0));
    let stdin_del = stdin_batch(
        &repo,
        &[],
        &format!("delete refs/remotes/origin/HEAD {c2}\n"),
    );
    assert_eq!(
        stdin_del.status.code(),
        Some(0),
        "{}",
        stderr_of(&stdin_del)
    );
    assert!(!ref_exists(&repo, "refs/remotes/origin/HEAD"));
}

#[test]
fn urm10_remote_head_cas_failure_zero_write() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "-m", "seed", "refs/remotes/origin/HEAD", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let log_before = reflog_of_ref(&repo, "refs/remotes/origin/HEAD");

    // Argv CAS mismatch on update & delete.
    let bad_upd = run_libra_command(
        &[
            "update-ref",
            "-m",
            "fail-upd",
            "refs/remotes/origin/HEAD",
            &c2,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(bad_upd.status.code(), Some(128));
    let bad_del = run_libra_command(
        &[
            "update-ref",
            "-m",
            "fail-del",
            "-d",
            "refs/remotes/origin/HEAD",
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(bad_del.status.code(), Some(128));
    // Stdin CAS mismatch in a mixed batch leaves everything unchanged.
    let bad_stdin = stdin_batch(
        &repo,
        &["-m", "fail-stdin"],
        &format!(
            "create refs/heads/should-not-exist {c2}\nupdate refs/remotes/origin/HEAD {c2} {c2}\n"
        ),
    );
    assert_eq!(bad_stdin.status.code(), Some(128));

    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c1
    );
    assert!(!ref_exists(&repo, "refs/heads/should-not-exist"));
    assert_eq!(
        reflog_of_ref(&repo, "refs/remotes/origin/HEAD"),
        log_before,
        "remote HEAD reflog must be untouched on CAS failure"
    );
}

#[test]
#[cfg(feature = "storage-sqlite")]
fn urm10_remote_head_read_fault_never_means_missing() {
    let (repo, c1, c2) = repo_with_two_commits_sqlite();
    assert_eq!(
        run_sqlite(&repo, &["update-ref", "refs/remotes/origin/HEAD", &c1])
            .status
            .code(),
        Some(0)
    );

    let refs_before = sqlite_scalar(&repo, "SELECT count(*) FROM reference");
    let logs_before = sqlite_scalar(&repo, "SELECT count(*) FROM reflog");

    // Replace `reference` with a view that faults ONLY on remote HEAD SELECTs.
    repo_sqlite(
        &repo,
        "ALTER TABLE reference RENAME TO reference_backing;
         CREATE VIEW reference AS
         SELECT id,
                CASE WHEN kind = 'Head' AND remote IS NOT NULL
                     THEN abs(-9223372036854775808)
                     ELSE name END AS name,
                kind, \"commit\", remote, worktree_id
         FROM reference_backing;",
    );

    for (label, out) in [
        (
            "argv update",
            run_sqlite(&repo, &["update-ref", "refs/remotes/origin/HEAD", &c2]),
        ),
        (
            "argv create (zero old)",
            run_sqlite(
                &repo,
                &["update-ref", "refs/remotes/origin/HEAD", &c2, ZERO_SHA1],
            ),
        ),
        (
            "argv delete",
            run_sqlite(&repo, &["update-ref", "-d", "refs/remotes/origin/HEAD"]),
        ),
        (
            "stdin create",
            stdin_batch_sqlite(
                &repo,
                &[],
                &format!("create refs/remotes/origin/HEAD {c2}\n"),
            ),
        ),
        (
            "stdin update",
            stdin_batch_sqlite(
                &repo,
                &[],
                &format!("update refs/remotes/origin/HEAD {c2}\n"),
            ),
        ),
        (
            "stdin delete",
            stdin_batch_sqlite(&repo, &[], "delete refs/remotes/origin/HEAD\n"),
        ),
        (
            "stdin verify",
            stdin_batch_sqlite(
                &repo,
                &[],
                &format!("verify refs/remotes/origin/HEAD {c1}\n"),
            ),
        ),
    ] {
        assert_ne!(
            out.status.code(),
            Some(0),
            "{label} must fail closed on remote HEAD SELECT fault"
        );
    }

    assert_eq!(
        sqlite_scalar(&repo, "SELECT count(*) FROM reference_backing"),
        refs_before,
        "no reference rows may be written on SELECT fault"
    );
    assert_eq!(
        sqlite_scalar(&repo, "SELECT count(*) FROM reflog"),
        logs_before,
        "no reflog rows may be written on SELECT fault"
    );
}

#[test]
fn urm10_create_reflog_direct_head() {
    let (repo, c1, c2) = repo_with_two_commits();
    let out = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "urm10 create-reflog reason",
            "refs/remotes/origin/HEAD",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c1
    );
    let log = reflog_of_ref(&repo, "refs/remotes/origin/HEAD");
    assert!(
        log.contains("urm10 create-reflog reason"),
        "expected reason in reflog, got:\n{log}"
    );

    let upd = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urm10 stdin reason"],
        &format!("update refs/remotes/origin/HEAD {c2} {c1}\n"),
    );
    assert_eq!(upd.status.code(), Some(0), "{}", stderr_of(&upd));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c2
    );
    let log2 = reflog_of_ref(&repo, "refs/remotes/origin/HEAD");
    assert!(
        log2.contains("urm10 stdin reason"),
        "expected stdin reason in reflog, got:\n{log2}"
    );
}

#[test]
#[cfg(feature = "storage-sqlite")]
fn urm10_remote_head_write_fault_rolls_back() {
    let (repo, c1, c2) = repo_with_two_commits_sqlite();
    assert_eq!(
        run_sqlite(
            &repo,
            &["update-ref", "-m", "seed", "refs/remotes/origin/HEAD", &c1]
        )
        .status
        .code(),
        Some(0)
    );

    repo_sqlite(
        &repo,
        "CREATE TRIGGER fail_remote_head_ins BEFORE INSERT ON reference
         WHEN NEW.kind = 'Head' AND NEW.remote IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected remote head insert fault'); END;
         CREATE TRIGGER fail_remote_head_upd BEFORE UPDATE ON reference
         WHEN NEW.kind = 'Head' AND NEW.remote IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected remote head update fault'); END;
         CREATE TRIGGER fail_remote_head_del BEFORE DELETE ON reference
         WHEN OLD.kind = 'Head' AND OLD.remote IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected remote head delete fault'); END;",
    );

    let refs_before = sqlite_scalar(
        &repo,
        "SELECT group_concat(coalesce(name,'')||':'||coalesce(\"commit\",'')||':'||coalesce(remote,''), '|') FROM reference ORDER BY id",
    );
    let logs_before = sqlite_scalar(&repo, "SELECT count(*) FROM reflog");

    for (label, out) in [
        (
            "argv insert",
            run_sqlite(&repo, &["update-ref", "refs/remotes/newrem/HEAD", &c2]),
        ),
        (
            "argv update",
            run_sqlite(&repo, &["update-ref", "refs/remotes/origin/HEAD", &c2, &c1]),
        ),
        (
            "argv delete",
            run_sqlite(
                &repo,
                &["update-ref", "-d", "refs/remotes/origin/HEAD", &c1],
            ),
        ),
        (
            "stdin mixed batch",
            stdin_batch_sqlite(
                &repo,
                &[],
                &format!(
                    "create refs/heads/rollback-branch {c2}\nupdate refs/remotes/origin/HEAD {c2} {c1}\n"
                ),
            ),
        ),
    ] {
        assert_ne!(
            out.status.code(),
            Some(0),
            "{label} must fail when remote HEAD write faults"
        );
    }

    let refs_after = sqlite_scalar(
        &repo,
        "SELECT group_concat(coalesce(name,'')||':'||coalesce(\"commit\",'')||':'||coalesce(remote,''), '|') FROM reference ORDER BY id",
    );
    assert_eq!(refs_after, refs_before, "refs must roll back completely");
    assert_eq!(
        sqlite_scalar(&repo, "SELECT count(*) FROM reflog"),
        logs_before,
        "reflogs must roll back completely"
    );
}

#[test]
fn urm10_remote_head_symbolic_form_rejected() {
    // RBT-02 (DEFER-UR-04): symbolic `refs/remotes/origin/HEAD -> refs/remotes/origin/main`
    // now dereferences by default (updating/verifying/deleting the target remote branch)
    // and overwrites/deletes the symbolic ref directly under `--no-deref`.
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/main", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let sym = run_libra_command(
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
        repo.path(),
    );
    assert_eq!(
        sym.status.code(),
        Some(0),
        "seed symbolic remote HEAD: {}",
        stderr_of(&sym)
    );

    // Default (deref) update moves `refs/remotes/origin/main` to `c2` while keeping HEAD symbolic.
    let deref_upd = run_libra_command(
        &["update-ref", "refs/remotes/origin/HEAD", &c2, &c1],
        repo.path(),
    );
    assert_eq!(
        deref_upd.status.code(),
        Some(0),
        "deref update through symbolic remote HEAD must succeed: {}",
        stderr_of(&deref_upd)
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(
            &["symbolic-ref", "refs/remotes/origin/HEAD"],
            repo.path()
        )),
        "refs/remotes/origin/main"
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/main")),
        c2
    );

    // `stdin` verify through symbolic remote HEAD checks resolved target OID.
    let ver = stdin_batch(
        &repo,
        &[],
        &format!("verify refs/remotes/origin/HEAD {c2}\n"),
    );
    assert_eq!(ver.status.code(), Some(0), "{}", stderr_of(&ver));

    // `--no-deref` replaces symbolic remote HEAD with direct detached ref at `c1`,
    // leaving `refs/remotes/origin/main` at `c2`.
    let nd_upd = run_libra_command(
        &["update-ref", "--no-deref", "refs/remotes/origin/HEAD", &c1],
        repo.path(),
    );
    assert_eq!(
        nd_upd.status.code(),
        Some(0),
        "--no-deref update must detach remote HEAD: {}",
        stderr_of(&nd_upd)
    );
    assert_ne!(
        run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], repo.path())
            .status
            .code(),
        Some(0),
        "remote HEAD must no longer be symbolic after --no-deref update"
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/HEAD")),
        c1
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/main")),
        c2
    );

    // `--no-deref -d` deletes the detached remote HEAD directly.
    let nd_del = run_libra_command(
        &["update-ref", "--no-deref", "-d", "refs/remotes/origin/HEAD"],
        repo.path(),
    );
    assert_eq!(nd_del.status.code(), Some(0), "{}", stderr_of(&nd_del));
    assert!(!ref_exists(&repo, "refs/remotes/origin/HEAD"));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/main")),
        c2
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URM-02: `refs/remotes/<remote>/<branch>` argv CRUD/CAS
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn urm02_remote_branch_create_read() {
    let (repo, c1, _c2) = repo_with_two_commits();
    assert!(
        run_libra_command(
            &["remote", "add", "origin", "https://example.com/repo.git"],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(
        &["update-ref", "refs/remotes/origin/main", &c1],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/main")),
        c1
    );
    let br = run_libra_command(&["branch", "-r"], repo.path());
    assert!(br.status.success());
    assert!(
        String::from_utf8_lossy(&br.stdout).contains("origin/main"),
        "branch -r should list origin/main:\n{}",
        String::from_utf8_lossy(&br.stdout)
    );
}

#[test]
fn urm02_remote_branch_preserves_slashes() {
    let (repo, c1, _c2) = repo_with_two_commits();
    assert!(
        run_libra_command(
            &[
                "remote",
                "add",
                "slip-remote",
                "https://example.com/slip.git"
            ],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(
        &["update-ref", "refs/remotes/slip-remote/slip/feature", &c1],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/slip-remote/slip/feature")),
        c1
    );
    let br = run_libra_command(&["branch", "-r"], repo.path());
    assert!(br.status.success());
    assert!(
        String::from_utf8_lossy(&br.stdout).contains("slip-remote/slip/feature"),
        "branch -r should preserve slashes:\n{}",
        String::from_utf8_lossy(&br.stdout)
    );
}

#[test]
fn urm02_remote_branch_update_cas() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/topic", &c1, ZERO_SHA1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let upd = run_libra_command(
        &["update-ref", "refs/remotes/origin/topic", &c2, &c1],
        repo.path(),
    );
    assert_eq!(upd.status.code(), Some(0), "{}", stderr_of(&upd));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/topic")),
        c2
    );
}

#[test]
fn urm02_remote_branch_cas_failure_zero_write() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "-m", "seed", "refs/remotes/origin/topic", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let log_before = reflog_of_ref(&repo, "refs/remotes/origin/topic");
    let fail = run_libra_command(
        &[
            "update-ref",
            "-m",
            "should-not-log",
            "refs/remotes/origin/topic",
            &c2,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/topic")),
        c1
    );
    assert_eq!(
        reflog_of_ref(&repo, "refs/remotes/origin/topic"),
        log_before
    );
}

#[test]
fn urm02_remote_branch_argv_delete() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/remote-del", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let bad_del = run_libra_command(
        &["update-ref", "-d", "refs/remotes/origin/remote-del", &c2],
        repo.path(),
    );
    assert_eq!(bad_del.status.code(), Some(128));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/remote-del")),
        c1
    );

    let ok_del = run_libra_command(
        &["update-ref", "-d", "refs/remotes/origin/remote-del", &c1],
        repo.path(),
    );
    assert_eq!(ok_del.status.code(), Some(0), "{}", stderr_of(&ok_del));
    assert!(!ref_exists(&repo, "refs/remotes/origin/remote-del"));
}

#[test]
fn urm02_remote_branch_unconfigured() {
    let (repo, c1, c2) = repo_with_two_commits();
    // Do NOT configure `ghost-remote` in config_kv.
    let create = run_libra_command(
        &["update-ref", "refs/remotes/ghost-remote/dev/sub", &c1],
        repo.path(),
    );
    assert_eq!(create.status.code(), Some(0), "{}", stderr_of(&create));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/ghost-remote/dev/sub")),
        c1
    );
    let upd = run_libra_command(
        &["update-ref", "refs/remotes/ghost-remote/dev/sub", &c2, &c1],
        repo.path(),
    );
    assert_eq!(upd.status.code(), Some(0), "{}", stderr_of(&upd));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/ghost-remote/dev/sub")),
        c2
    );
}

#[test]
fn urm02_create_reflog_remote_branch() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "urm02 reflog reason",
            "refs/remotes/origin/logged",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/logged")),
        c1
    );
    let log = reflog_of_ref(&repo, "refs/remotes/origin/logged");
    assert!(
        log.contains("urm02 reflog reason"),
        "expected reason in remote branch reflog:\n{log}"
    );
}

#[test]
fn urm02_remote_branch_invalid_names() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    for bad in [
        "refs/remotes/",
        "refs/remotes/origin",
        "refs/remotes/origin/",
        "refs/remotes//main",
        "refs/remotes/origin/a..b",
        "refs/remotes/origin/bad.lock",
        "refs/remotes/origin/bad~1",
    ] {
        let out = run_libra_command(&["update-ref", bad, &c1], repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "invalid remote ref '{bad}' must be rejected"
        );
    }
    assert_eq!(snapshot_all_refs(&repo), refs_before);
}

#[test]
fn urm02_local_branch_policy_guards_unchanged() {
    let (repo, c1, c2) = repo_with_two_commits();
    // Protect local `main`.
    let protect = run_libra_command(
        &["metadata", "set", "--branch", "main", "protect", "true"],
        repo.path(),
    );
    assert!(
        protect.status.success(),
        "protect failed: {}",
        stderr_of(&protect)
    );

    // Local branch `refs/heads/main` stays blocked by protect guard.
    let local_blocked = run_libra_command(&["update-ref", "refs/heads/main", &c1], repo.path());
    assert_eq!(local_blocked.status.code(), Some(128));
    assert!(
        stderr_of(&local_blocked).contains("LBR-POLICY-001"),
        "local protect guard must remain active: {}",
        stderr_of(&local_blocked)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);

    // Remote-tracking `refs/remotes/origin/main` is NOT blocked by local branch policy.
    let remote_ok = run_libra_command(
        &["update-ref", "refs/remotes/origin/main", &c1],
        repo.path(),
    );
    assert_eq!(
        remote_ok.status.code(),
        Some(0),
        "{}",
        stderr_of(&remote_ok)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/main")),
        c1
    );
}

#[test]
fn urm02_comment_fixture_map() {
    let (repo, c1, c2) = repo_with_two_commits();
    // Sanitized setup map covering #541 comments 3-11, TC-0199, TC-2094/2095.
    let fixtures = [
        ("refs/remotes/origin/main", c1.as_str()),
        ("refs/remotes/slip-remote/slip-feature", c1.as_str()),
        ("refs/remotes/slip-remote/slip/feature", c2.as_str()),
        ("refs/remotes/origin/remote-del", c1.as_str()),
        ("refs/remotes/origin/checkout", c2.as_str()),
        ("refs/remotes/origin/tc0199-a", c1.as_str()),
        ("refs/remotes/origin/tc0199-b", c2.as_str()),
        ("refs/remotes/me/copy", c2.as_str()),
    ];
    for (ref_name, oid) in fixtures {
        let out = run_libra_command(&["update-ref", ref_name, oid], repo.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "fixture setup {ref_name} failed: {}",
            stderr_of(&out)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, ref_name)), oid);
    }
    // Exercise delete of `origin/remote-del`.
    let del = run_libra_command(
        &["update-ref", "-d", "refs/remotes/origin/remote-del", &c1],
        repo.path(),
    );
    assert_eq!(del.status.code(), Some(0));
    assert!(!ref_exists(&repo, "refs/remotes/origin/remote-del"));
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URM-06: `refs/remotes/<remote>/<branch>` stdin protocol
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn urm06_stdin_remote_branch_create() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &[],
        &format!(
            "create refs/remotes/origin/stdin-feat {c1}\ncreate refs/remotes/slip-remote/a/b {c1}\n"
        ),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/stdin-feat")),
        c1
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/slip-remote/a/b")),
        c1
    );
}

#[test]
fn urm06_stdin_remote_branch_update() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/stdin-upd", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let out = stdin_batch(
        &repo,
        &[],
        &format!("update refs/remotes/origin/stdin-upd {c2} {c1}\n"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/stdin-upd")),
        c2
    );
}

#[test]
fn urm06_stdin_remote_branch_delete() {
    let (repo, c1, _c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/stdin-del", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let out = stdin_batch(
        &repo,
        &[],
        &format!("delete refs/remotes/origin/stdin-del {c1}\n"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert!(!ref_exists(&repo, "refs/remotes/origin/stdin-del"));
}

#[test]
fn urm06_stdin_remote_branch_verify() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "refs/remotes/origin/stdin-ver", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let ok = stdin_batch(
        &repo,
        &[],
        &format!("verify refs/remotes/origin/stdin-ver {c1}\nverify refs/remotes/origin/absent\n"),
    );
    assert_eq!(ok.status.code(), Some(0), "{}", stderr_of(&ok));

    let bad = stdin_batch(
        &repo,
        &[],
        &format!("verify refs/remotes/origin/stdin-ver {c2}\n"),
    );
    assert_eq!(bad.status.code(), Some(128));
}

#[test]
fn urm06_stdin_remote_branch_cas_failure_zero_write() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "-m", "seed", "refs/remotes/origin/keep", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let refs_before = snapshot_all_refs(&repo);
    let keep_log_before = reflog_of_ref(&repo, "refs/remotes/origin/keep");

    let fail = stdin_batch(
        &repo,
        &["-m", "should-rollback"],
        &format!(
            "create refs/remotes/origin/new-one {c2}\n\
             create refs/heads/local-new {c2}\n\
             update refs/remotes/origin/keep {c2} {c2}\n"
        ),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(!ref_exists(&repo, "refs/remotes/origin/new-one"));
    assert!(!ref_exists(&repo, "refs/heads/local-new"));
    assert_eq!(
        reflog_of_ref(&repo, "refs/remotes/origin/keep"),
        keep_log_before
    );
    assert!(reflog_of_ref(&repo, "refs/remotes/origin/new-one").is_empty());
}

#[test]
fn urm06_stdin_remote_branch_invalid_names() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    for bad in [
        "refs/remotes/",
        "refs/remotes/origin",
        "refs/remotes/origin/",
        "refs/remotes/origin/a..b",
    ] {
        let out = stdin_batch(
            &repo,
            &[],
            &format!("create refs/remotes/origin/good {c1}\ncreate {bad} {c1}\n"),
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "invalid remote ref '{bad}' on stdin must abort with 129"
        );
        assert!(!ref_exists(&repo, "refs/remotes/origin/good"));
        assert!(reflog_of_ref(&repo, "refs/remotes/origin/good").is_empty());
    }
    assert_eq!(snapshot_all_refs(&repo), refs_before);
}

#[test]
fn urm06_create_reflog_stdin_remote_branch_atomic() {
    let (repo, c1, c2) = repo_with_two_commits();
    let ok = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urm06 atomic ok"],
        &format!("create refs/remotes/origin/r1 {c1}\n"),
    );
    assert_eq!(ok.status.code(), Some(0), "{}", stderr_of(&ok));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/r1")),
        c1
    );
    assert!(reflog_of_ref(&repo, "refs/remotes/origin/r1").contains("urm06 atomic ok"));

    let refs_before = snapshot_all_refs(&repo);
    let r1_log_before = reflog_of_ref(&repo, "refs/remotes/origin/r1");
    let fail = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urm06 atomic fail"],
        &format!("create refs/remotes/origin/r2 {c2}\nupdate refs/remotes/origin/r1 {c2} {c2}\n"),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(!ref_exists(&repo, "refs/remotes/origin/r2"));
    assert_eq!(
        reflog_of_ref(&repo, "refs/remotes/origin/r1"),
        r1_log_before
    );
    assert!(reflog_of_ref(&repo, "refs/remotes/origin/r2").is_empty());
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URT-01 & URT-02: `refs/tags/*` argv & stdin CRUD/CAS + validation
// ─────────────────────────────────────────────────────────────────────────────

fn encode_loose_git_object(kind: &str, payload: &[u8]) -> (String, Vec<u8>) {
    use std::io::Write;

    let obj_type = match kind {
        "commit" => git_internal::internal::object::types::ObjectType::Commit,
        "tree" => git_internal::internal::object::types::ObjectType::Tree,
        "blob" => git_internal::internal::object::types::ObjectType::Blob,
        "tag" => git_internal::internal::object::types::ObjectType::Tag,
        other => panic!("unsupported test git object kind: {other}"),
    };
    let oid = git_internal::hash::ObjectHash::from_type_and_data(obj_type, payload).to_string();
    let header = format!("{kind} {}\0", payload.len());
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(header.as_bytes()).unwrap();
    encoder.write_all(payload).unwrap();
    let compressed = encoder.finish().unwrap();
    (oid, compressed)
}

fn write_loose_git_object(repo: &TempDir, kind: &str, payload: &[u8]) -> String {
    let (oid, compressed) = encode_loose_git_object(kind, payload);
    let dir = repo.path().join(".libra/objects").join(&oid[..2]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(&oid[2..]), compressed).unwrap();
    oid
}

fn build_valid_tag_payload(
    target_oid: &str,
    target_type: &str,
    tag_name: &str,
    body: &str,
) -> Vec<u8> {
    format!(
        "object {target_oid}\ntype {target_type}\ntag {tag_name}\ntagger Tester <tester@example.com> 1700000000 +0000\n\n{body}"
    )
    .into_bytes()
}

fn cat_file_type(repo: &TempDir, rev: &str) -> String {
    let out = run_libra_command(&["cat-file", "-t", rev], repo.path());
    assert!(
        out.status.success(),
        "cat-file -t {rev} failed: {}",
        stderr_of(&out)
    );
    stdout_trimmed(&out)
}

/// Seed a raw tag ref directly into the active backend (bypassing `update-ref`
/// validation) so tests can exercise named operands resolving to oversized/bad
/// tag objects on both SQLite and Redb.
fn seed_raw_tag_ref_unvalidated(repo: &TempDir, tag_name: &str, oid: &str) {
    let full_ref = format!("refs/tags/{tag_name}");
    let storage_dir = repo.path().join(".libra");
    if storage_dir.join("storage-format.json").exists() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let store = libra::storage::runtime::open_git_store_read_write(&storage_dir)
                .await
                .expect("open redb git store");
            let key = libra::storage::git_store::RefKey::Tag { name: full_ref };
            let target = libra::storage::git_store::RefTarget::Direct(oid.to_string());
            let cur = store.get_ref(&key).await.expect("get ref");
            store
                .update_ref_cas(&key, cur.as_ref(), Some(&target), &[])
                .await
                .expect("seed redb tag ref");
        });
    } else {
        #[cfg(feature = "storage-sqlite")]
        {
            let sql = format!(
                "DELETE FROM reference WHERE kind = 'Tag' AND name = '{full_ref}';\n\
                 INSERT INTO reference (name, kind, \"commit\", remote, worktree_id) \
                 VALUES ('{full_ref}', 'Tag', '{oid}', NULL, NULL);"
            );
            repo_sqlite(repo, &sql);
        }
    }
}

/// Tiny localhost HTTP/1.1 mock S3 server for remote-only TieredStorage tests.
struct MockS3Server {
    endpoint: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockS3Server {
    fn start(objects: std::collections::HashMap<String, Vec<u8>>) -> Self {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock s3");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let objects = Arc::new(objects);

        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&chunk[..n]);
                            if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req_str = String::from_utf8_lossy(&req_buf);
                let first_line = req_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let raw_target = parts.next().unwrap_or("/");
                let path_no_query = raw_target.split('?').next().unwrap_or(raw_target);
                let segments: Vec<&str> = path_no_query
                    .trim_matches('/')
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .collect();
                let key = if segments.len() >= 2 {
                    format!(
                        "{}/{}",
                        segments[segments.len() - 2],
                        segments[segments.len() - 1]
                    )
                } else {
                    path_no_query.trim_start_matches('/').to_string()
                };

                if let Some(body) = objects.get(&key) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"mock\"\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    if method == "GET" {
                        let _ = stream.write_all(body);
                    }
                } else {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                }
                let _ = stream.flush();
            }
        });

        Self {
            endpoint,
            stop,
            handle: Some(handle),
        }
    }

    fn env_pairs(&self) -> Vec<(&'static str, String)> {
        vec![
            ("LIBRA_STORAGE_TYPE", "s3".to_string()),
            ("LIBRA_STORAGE_BUCKET", "test-bucket".to_string()),
            ("LIBRA_STORAGE_ENDPOINT", self.endpoint.clone()),
            ("LIBRA_STORAGE_REGION", "us-east-1".to_string()),
            ("LIBRA_STORAGE_ACCESS_KEY", "test".to_string()),
            ("LIBRA_STORAGE_SECRET_KEY", "test".to_string()),
            ("LIBRA_STORAGE_ALLOW_HTTP", "true".to_string()),
        ]
    }
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(addr) = self.endpoint.strip_prefix("http://") {
            let _ = std::net::TcpStream::connect(addr);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn urt01_tag_commit_create_and_read() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = run_libra_command(&["update-ref", "refs/tags/v1.0", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/v1.0")), c1);
    assert_eq!(cat_file_type(&repo, "refs/tags/v1.0"), "commit");
}

#[test]
fn urt01_tag_named_head() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = run_libra_command(&["update-ref", "refs/tags/HEAD", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/HEAD")), c1);
    assert_eq!(cat_file_type(&repo, "refs/tags/HEAD"), "commit");
}

#[test]
fn urt01_tag_object_id_preserved() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let tag_oid = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "v-ann", "annotated tag\n"),
    );
    let out = run_libra_command(&["update-ref", "refs/tags/v-ann", &tag_oid], repo.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/v-ann")),
        tag_oid,
        "tag ref must preserve annotated tag OID verbatim (no peel)"
    );
    assert_eq!(cat_file_type(&repo, "refs/tags/v-ann"), "tag");
}

#[test]
fn urt01_tag_blob_id_preserved() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    let blob_oid = write_loose_git_object(&repo, "blob", b"blob payload for tag\n");
    let out = run_libra_command(&["update-ref", "refs/tags/v-blob", &blob_oid], repo.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/v-blob")),
        blob_oid
    );
    assert_eq!(cat_file_type(&repo, "refs/tags/v-blob"), "blob");
}

#[test]
fn urt01_tag_tree_id_preserved() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let tree_oid = stdout_trimmed(&rev_parse(&repo, &format!("{c2}^{{tree}}")));
    let out = run_libra_command(&["update-ref", "refs/tags/v-tree", &tree_oid], repo.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/v-tree")),
        tree_oid
    );
    assert_eq!(cat_file_type(&repo, "refs/tags/v-tree"), "tree");
}

#[test]
fn urt01_tag_update_cas_success() {
    let (repo, c1, c2) = repo_with_two_commits();
    let create = run_libra_command(
        &["update-ref", "refs/tags/v-cas", &c1, ZERO_SHA1],
        repo.path(),
    );
    assert_eq!(create.status.code(), Some(0), "{}", stderr_of(&create));
    let upd = run_libra_command(&["update-ref", "refs/tags/v-cas", &c2, &c1], repo.path());
    assert_eq!(upd.status.code(), Some(0), "{}", stderr_of(&upd));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/v-cas")), c2);
}

#[test]
fn urt01_tag_update_cas_failure_is_zero_write() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "-m", "seed-tag", "refs/tags/v-cas-fail", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let log_before = reflog_of_ref(&repo, "refs/tags/v-cas-fail");
    let fail = run_libra_command(
        &[
            "update-ref",
            "-m",
            "should-not-log",
            "refs/tags/v-cas-fail",
            &c2,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/v-cas-fail")),
        c1
    );
    assert_eq!(reflog_of_ref(&repo, "refs/tags/v-cas-fail"), log_before);
}

#[test]
fn urt01_tag_delete_cas() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/v-del", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    let bad = run_libra_command(&["update-ref", "-d", "refs/tags/v-del", &c2], repo.path());
    assert_eq!(bad.status.code(), Some(128));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/v-del")), c1);

    let ok = run_libra_command(&["update-ref", "-d", "refs/tags/v-del", &c1], repo.path());
    assert_eq!(ok.status.code(), Some(0), "{}", stderr_of(&ok));
    assert!(!ref_exists(&repo, "refs/tags/v-del"));
}

#[test]
fn urt01_tag_missing_delete_is_noop() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let noop = run_libra_command(
        &["update-ref", "-d", "refs/tags/never-existed"],
        repo.path(),
    );
    assert_eq!(noop.status.code(), Some(0), "{}", stderr_of(&noop));
    assert!(reflog_of_ref(&repo, "refs/tags/never-existed").is_empty());

    // Explicit non-zero CAS on missing tag still fails.
    let bad = run_libra_command(
        &["update-ref", "-d", "refs/tags/never-existed", &c1],
        repo.path(),
    );
    assert_eq!(bad.status.code(), Some(128));
}

fn seed_bad_tag_cases(repo: &TempDir, c1: &str) -> Vec<(&'static str, String)> {
    let missing_oid = "b".repeat(40);
    // 1. TC-3062: dangling target (points to non-existent commit)
    let dangling = write_loose_git_object(
        repo,
        "tag",
        &build_valid_tag_payload(&missing_oid, "commit", "dangling", "msg\n"),
    );
    // 2. TC-3063: declared type mismatch (claims blob, actually commit)
    let type_mismatch = write_loose_git_object(
        repo,
        "tag",
        &build_valid_tag_payload(c1, "blob", "mismatch", "msg\n"),
    );
    // 3a. TC-3064: bad tag name
    let bad_tag_name = write_loose_git_object(
        repo,
        "tag",
        &build_valid_tag_payload(c1, "commit", "../bad..name", "msg\n"),
    );
    // 3b. TC-3064: missing tagger
    let missing_tagger = write_loose_git_object(
        repo,
        "tag",
        format!("object {c1}\ntype commit\ntag no-tagger\n\nbody\n").as_bytes(),
    );
    // 4. TC-3065: bad tagger syntax
    let bad_tagger = write_loose_git_object(
        repo,
        "tag",
        format!("object {c1}\ntype commit\ntag bad-tagger\ntagger broken-line\n\nbody\n")
            .as_bytes(),
    );
    // 5. TC-3066: NUL byte in header
    let mut nul_header =
        format!("object {c1}\ntype commit\ntag nul-hdr\ntagger Tester <t@e.com> 1700000000 +0000")
            .into_bytes();
    nul_header.push(0);
    nul_header.extend_from_slice(b"\n\nbody\n");
    let header_nul = write_loose_git_object(repo, "tag", &nul_header);
    // 6. Duplicate header
    let dup_header = write_loose_git_object(
        repo,
        "tag",
        format!(
            "object {c1}\ntype commit\ntag dup\ntag dup2\ntagger Tester <t@e.com> 1700000000 +0000\n\nbody\n"
        )
        .as_bytes(),
    );
    // 7. Unknown header
    let unknown_header = write_loose_git_object(
        repo,
        "tag",
        format!(
            "object {c1}\ntype commit\ntag unk\ntagger Tester <t@e.com> 1700000000 +0000\nextra bogus\n\nbody\n"
        )
        .as_bytes(),
    );
    // 8. Valid outer tag pointing to inner dangling/malformed tag
    let nested_dangling = write_loose_git_object(
        repo,
        "tag",
        &build_valid_tag_payload(&dangling, "tag", "outer-dangling", "outer\n"),
    );
    let nested_malformed = write_loose_git_object(
        repo,
        "tag",
        &build_valid_tag_payload(&bad_tagger, "tag", "outer-malformed", "outer\n"),
    );
    // 9. Over-deep tag chain (> 64)
    let mut chain_oid = c1.to_string();
    let mut target_type = "commit";
    for depth in 0..66 {
        chain_oid = write_loose_git_object(
            repo,
            "tag",
            &build_valid_tag_payload(&chain_oid, target_type, &format!("deep-{depth}"), "ok\n"),
        );
        target_type = "tag";
    }

    vec![
        ("nonexistent oid", missing_oid),
        ("TC-3062 dangling target", dangling),
        ("TC-3063 type mismatch", type_mismatch),
        ("TC-3064 bad tag name", bad_tag_name),
        ("TC-3064 missing tagger", missing_tagger),
        ("TC-3065 bad tagger", bad_tagger),
        ("TC-3066 header NUL", header_nul),
        ("duplicate header", dup_header),
        ("unknown header", unknown_header),
        ("nested outer->dangling inner", nested_dangling),
        ("nested outer->malformed inner", nested_malformed),
        ("over-deep tag chain (>64)", chain_oid),
    ]
}

#[test]
fn urt01_rejects_malformed_or_dangling_tag_objects() {
    // RBT-02 (DEFER-UR-07): `update-ref refs/tags/*` checks object existence (rejecting
    // nonexistent OIDs), while allowing malformed or dangling tag objects (`TC-3062..3066`)
    // verbatim so `fsck --tags` fixtures can be seeded identically to Git.
    let (repo, c1, _c2) = repo_with_two_commits();
    let cases = seed_bad_tag_cases(&repo, &c1);

    for (label, oid) in cases {
        let out = run_libra_command(&["update-ref", "refs/tags/bad-tag", &oid], repo.path());
        if label == "nonexistent oid" {
            assert_eq!(
                out.status.code(),
                Some(128),
                "nonexistent oid must still be rejected: {}",
                stderr_of(&out)
            );
            assert!(!ref_exists(&repo, "refs/tags/bad-tag"));
        } else {
            assert_eq!(
                out.status.code(),
                Some(0),
                "{label} must succeed under DEFER-UR-07: {}",
                stderr_of(&out)
            );
            assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/bad-tag")), oid);
            // Both `for-each-ref` and `show-ref` must stay healthy with malformed tags present.
            assert!(snapshot_all_refs(&repo).contains(&format!("refs/tags/bad-tag {oid}")));
            assert_eq!(
                run_libra_command(&["update-ref", "-d", "refs/tags/bad-tag"], repo.path())
                    .status
                    .code(),
                Some(0)
            );
        }
    }
}

#[test]
fn urt01_rejects_oversized_or_budget_exceeding_tag_chain() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);

    // Single tag > 1 MiB still rejected by streaming `MAX_TAG_OBJECT_BYTES` bound.
    let over_1mib_body = "a".repeat(1024 * 1024 + 1024);
    let single_oversized = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "huge-single", &over_1mib_body),
    );
    let out1 = run_libra_command(
        &["update-ref", "refs/tags/huge-single", &single_oversized],
        repo.path(),
    );
    assert_eq!(
        out1.status.code(),
        Some(128),
        "single >1 MiB tag must be rejected: {}",
        stderr_of(&out1)
    );
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(reflog_of_ref(&repo, "refs/tags/huge-single").is_empty());

    // Under DEFER-UR-07, a chain of tags each <=1 MiB succeeds because update-ref
    // probes only the top object header without walking nested tag payloads.
    let chunk_body = "b".repeat(900 * 1024);
    let mut chain_oid = c1.clone();
    let mut target_type = "commit";
    for idx in 0..5 {
        chain_oid = write_loose_git_object(
            &repo,
            "tag",
            &build_valid_tag_payload(
                &chain_oid,
                target_type,
                &format!("chain-{idx}"),
                &chunk_body,
            ),
        );
        target_type = "tag";
    }
    let out2 = run_libra_command(
        &["update-ref", "refs/tags/huge-chain", &chain_oid],
        repo.path(),
    );
    assert_eq!(
        out2.status.code(),
        Some(0),
        "tag chain with each tag <=1 MiB succeeds under DEFER-UR-07: {}",
        stderr_of(&out2)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/huge-chain")),
        chain_oid
    );
}

#[test]
fn urt01_remote_only_large_blob_and_named_operands() {
    let (repo, c1, c2) = repo_with_two_commits();

    // 5 MiB (>4 MiB) valid blob stored ONLY on remote S3 mock, never locally.
    let large_blob_bytes = vec![0x5au8; 5 * 1024 * 1024 + 32];
    let (large_blob_oid, large_blob_compressed) =
        encode_loose_git_object("blob", &large_blob_bytes);

    // 1.5 MiB (>1 MiB, <4 MiB) annotated tag stored ONLY on remote S3 mock.
    let big_tag_body = "x".repeat(1536 * 1024);
    let (big_tag_oid, big_tag_compressed) = encode_loose_git_object(
        "tag",
        &build_valid_tag_payload(&c1, "commit", "remote-big", &big_tag_body),
    );

    let mut objects = std::collections::HashMap::new();
    objects.insert(
        format!("{}/{}", &large_blob_oid[..2], &large_blob_oid[2..]),
        large_blob_compressed,
    );
    objects.insert(
        format!("{}/{}", &big_tag_oid[..2], &big_tag_oid[2..]),
        big_tag_compressed,
    );
    let server = MockS3Server::start(objects);
    let env_owned = server.env_pairs();
    let env_refs: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // 1. Remote-only >4 MiB blob is accepted by raw OID without local copy.
    let blob_ok = super::run_libra_command_with_env(
        &["update-ref", "refs/tags/remote-big-blob", &large_blob_oid],
        repo.path(),
        &env_refs,
    );
    assert_eq!(
        blob_ok.status.code(),
        Some(0),
        "remote-only >4 MiB blob must succeed: {}",
        stderr_of(&blob_ok)
    );
    assert_eq!(
        stdout_trimmed(&super::run_libra_command_with_env(
            &["rev-parse", "refs/tags/remote-big-blob"],
            repo.path(),
            &env_refs
        )),
        large_blob_oid
    );

    // 2. Named operands (`refs/tags/remote-big-blob` and `HEAD`) succeed.
    let named_blob = super::run_libra_command_with_env(
        &[
            "update-ref",
            "refs/tags/copy-big-blob",
            "refs/tags/remote-big-blob",
        ],
        repo.path(),
        &env_refs,
    );
    assert_eq!(
        named_blob.status.code(),
        Some(0),
        "{}",
        stderr_of(&named_blob)
    );
    let named_head = super::run_libra_command_with_env(
        &["update-ref", "refs/tags/from-head", "HEAD"],
        repo.path(),
        &env_refs,
    );
    assert_eq!(
        named_head.status.code(),
        Some(0),
        "{}",
        stderr_of(&named_head)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/from-head")), c2);

    // 3. Remote-only 1.5 MiB tag rejected both by raw OID and via named operand.
    let raw_tag_fail = super::run_libra_command_with_env(
        &["update-ref", "refs/tags/remote-big-tag", &big_tag_oid],
        repo.path(),
        &env_refs,
    );
    assert_eq!(raw_tag_fail.status.code(), Some(128));
    assert!(!ref_exists(&repo, "refs/tags/remote-big-tag"));

    seed_raw_tag_ref_unvalidated(&repo, "seeded-oversized", &big_tag_oid);
    let named_tag_fail = super::run_libra_command_with_env(
        &[
            "update-ref",
            "refs/tags/copy-oversized",
            "refs/tags/seeded-oversized",
        ],
        repo.path(),
        &env_refs,
    );
    assert_eq!(named_tag_fail.status.code(), Some(128));
    assert!(!ref_exists(&repo, "refs/tags/copy-oversized"));
}

#[test]
fn urt01_create_reflog_tag() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let tag_oid = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "v-log", "msg\n"),
    );
    let out = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "urt01 tag reflog reason",
            "refs/tags/v-log",
            &tag_oid,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/v-log")),
        tag_oid
    );
    assert!(reflog_of_ref(&repo, "refs/tags/v-log").contains("urt01 tag reflog reason"));
}

#[test]
fn urt01_upstream_fixture_map() {
    let (repo, c1, c2) = repo_with_two_commits();
    // TC-1044: refs/tags/Q and refs/tags/A
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/Q", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/A", &c2], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/Q")), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/A")), c2);

    // TC-2908: refs/tags/HEAD
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/HEAD", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/HEAD")), c1);

    // Valid annotated tag-object setup
    let ann_oid = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c2, "commit", "v-valid", "valid annotated\n"),
    );
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/v-valid", &ann_oid], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/v-valid")),
        ann_oid
    );
    assert_eq!(cat_file_type(&repo, "refs/tags/v-valid"), "tag");
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URT-02: `refs/tags/*` stdin protocol
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn urt02_stdin_tag_command_matrix() {
    let (repo, c1, c2) = repo_with_two_commits();
    let blob_oid = write_loose_git_object(&repo, "blob", b"stdin tag blob\n");
    let tag_oid = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "stdin-ann", "msg\n"),
    );

    let batch1 = stdin_batch(
        &repo,
        &[],
        &format!(
            "create refs/tags/t-commit {c1}\n\
             create refs/tags/t-blob {blob_oid}\n\
             create refs/tags/t-ann {tag_oid}\n\
             create refs/tags/HEAD {c2}\n"
        ),
    );
    assert_eq!(batch1.status.code(), Some(0), "{}", stderr_of(&batch1));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/t-commit")), c1);
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/t-blob")),
        blob_oid
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/t-ann")),
        tag_oid
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/HEAD")), c2);

    let batch2 = stdin_batch(
        &repo,
        &[],
        &format!(
            "update refs/tags/t-commit {c2} {c1}\n\
             verify refs/tags/t-blob {blob_oid}\n\
             delete refs/tags/t-ann {tag_oid}\n"
        ),
    );
    assert_eq!(batch2.status.code(), Some(0), "{}", stderr_of(&batch2));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/t-commit")), c2);
    assert!(!ref_exists(&repo, "refs/tags/t-ann"));
}

#[test]
fn urt02_stdin_mixed_commit() {
    let (repo, c1, c2) = repo_with_two_commits();
    let batch = stdin_batch(
        &repo,
        &["-m", "mixed batch"],
        &format!(
            "create refs/heads/mixed-br {c1}\n\
             create refs/tags/mixed-tag {c2}\n\
             create refs/remotes/origin/mixed-rem {c1}\n"
        ),
    );
    assert_eq!(batch.status.code(), Some(0), "{}", stderr_of(&batch));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/mixed-br")), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/mixed-tag")), c2);
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/remotes/origin/mixed-rem")),
        c1
    );
}

#[test]
fn urt02_stdin_failure_rolls_back_refs() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/existing", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    let refs_before = snapshot_all_refs(&repo);
    let fail = stdin_batch(
        &repo,
        &[],
        &format!(
            "create refs/heads/new-br {c2}\n\
             create refs/tags/new-tag {c2}\n\
             update refs/tags/existing {c2} {c2}\n"
        ),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
}

#[test]
fn urt02_stdin_failure_rolls_back_reflogs() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(
        run_libra_command(
            &["update-ref", "-m", "seed", "refs/tags/existing", &c1],
            repo.path()
        )
        .status
        .code(),
        Some(0)
    );
    let existing_log_before = reflog_of_ref(&repo, "refs/tags/existing");
    let fail = stdin_batch(
        &repo,
        &["-m", "should-rollback"],
        &format!(
            "create refs/heads/new-br {c2}\n\
             create refs/tags/new-tag {c2}\n\
             update refs/tags/existing {c2} {c2}\n"
        ),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(
        reflog_of_ref(&repo, "refs/tags/existing"),
        existing_log_before
    );
    assert!(reflog_of_ref(&repo, "refs/tags/new-tag").is_empty());
    assert!(reflog_of_ref(&repo, "refs/heads/new-br").is_empty());
}

#[test]
fn urt02_stdin_invalid_tag_inputs() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    for bad in ["refs/tags/", "refs/tags/a..b", "refs/tags/bad.lock"] {
        let out = stdin_batch(
            &repo,
            &[],
            &format!("create refs/tags/good {c1}\ncreate {bad} {c1}\n"),
        );
        assert_eq!(out.status.code(), Some(129), "invalid tag ref '{bad}'");
    }
    let missing = stdin_batch(
        &repo,
        &[],
        &format!(
            "create refs/tags/good {c1}\ncreate refs/tags/ghost {}\n",
            "c".repeat(40)
        ),
    );
    assert_eq!(missing.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(reflog_of_ref(&repo, "refs/tags/good").is_empty());
}

#[test]
fn urt02_stdin_rejects_malformed_or_dangling_tag_objects() {
    // RBT-02 (DEFER-UR-07): nonexistent OID rolls back atomically, while malformed/dangling
    // tag objects (`TC-3062..3066`) succeed in `--stdin` batches just like argv mode.
    let (repo, c1, _c2) = repo_with_two_commits();
    let cases = seed_bad_tag_cases(&repo, &c1);
    let refs_before = snapshot_all_refs(&repo);
    for (label, oid) in cases {
        if label == "nonexistent oid" {
            let out = stdin_batch(
                &repo,
                &[],
                &format!("create refs/heads/rollback-br {c1}\ncreate refs/tags/bad-stdin {oid}\n"),
            );
            assert_eq!(
                out.status.code(),
                Some(128),
                "stdin nonexistent oid must fail: {}",
                stderr_of(&out)
            );
            assert!(!ref_exists(&repo, "refs/heads/rollback-br"));
            assert!(!ref_exists(&repo, "refs/tags/bad-stdin"));
            assert_eq!(snapshot_all_refs(&repo), refs_before);
            assert!(reflog_of_ref(&repo, "refs/heads/rollback-br").is_empty());
        } else {
            let out = stdin_batch(&repo, &[], &format!("update refs/tags/bad-stdin {oid}\n"));
            assert_eq!(
                out.status.code(),
                Some(0),
                "stdin {label} must succeed under DEFER-UR-07: {}",
                stderr_of(&out)
            );
            assert_eq!(
                stdout_trimmed(&rev_parse(&repo, "refs/tags/bad-stdin")),
                oid
            );
        }
    }
}

#[test]
fn urt02_stdin_rejects_oversized_or_budget_exceeding_tag_chain() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);

    // Single >1 MiB tag still fails atomically.
    let single_oversized = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "huge", &"a".repeat(1024 * 1024 + 512)),
    );
    let out1 = stdin_batch(
        &repo,
        &[],
        &format!("create refs/heads/rollback {c1}\ncreate refs/tags/huge {single_oversized}\n"),
    );
    assert_eq!(out1.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(reflog_of_ref(&repo, "refs/heads/rollback").is_empty());

    // Chain of tags each <=1 MiB succeeds under DEFER-UR-07.
    let chunk_body = "b".repeat(900 * 1024);
    let mut chain_oid = c1.clone();
    let mut target_type = "commit";
    for idx in 0..5 {
        chain_oid = write_loose_git_object(
            &repo,
            "tag",
            &build_valid_tag_payload(
                &chain_oid,
                target_type,
                &format!("s-chain-{idx}"),
                &chunk_body,
            ),
        );
        target_type = "tag";
    }
    let out2 = stdin_batch(
        &repo,
        &[],
        &format!("create refs/heads/chain-ok {c1}\ncreate refs/tags/huge-chain {chain_oid}\n"),
    );
    assert_eq!(out2.status.code(), Some(0), "{}", stderr_of(&out2));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/huge-chain")),
        chain_oid
    );
}

#[test]
fn urt02_stdin_remote_only_large_blob_and_named_operands() {
    let (repo, c1, c2) = repo_with_two_commits();
    let large_blob_bytes = vec![0x3cu8; 5 * 1024 * 1024 + 16];
    let (large_blob_oid, large_blob_compressed) =
        encode_loose_git_object("blob", &large_blob_bytes);
    let (big_tag_oid, big_tag_compressed) = encode_loose_git_object(
        "tag",
        &build_valid_tag_payload(&c1, "commit", "rem-big", &"y".repeat(1536 * 1024)),
    );

    let mut objects = std::collections::HashMap::new();
    objects.insert(
        format!("{}/{}", &large_blob_oid[..2], &large_blob_oid[2..]),
        large_blob_compressed,
    );
    objects.insert(
        format!("{}/{}", &big_tag_oid[..2], &big_tag_oid[2..]),
        big_tag_compressed,
    );
    let server = MockS3Server::start(objects);
    let env_owned = server.env_pairs();
    let env_refs: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let ok = super::run_libra_command_with_stdin_and_env(
        &["update-ref", "--stdin"],
        repo.path(),
        &format!("create refs/tags/rem-blob {large_blob_oid}\ncreate refs/tags/rem-head HEAD\n"),
        &env_refs,
    );
    assert_eq!(ok.status.code(), Some(0), "{}", stderr_of(&ok));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/rem-head")), c2);

    let named_ok = super::run_libra_command_with_stdin_and_env(
        &["update-ref", "--stdin"],
        repo.path(),
        "create refs/tags/rem-blob-copy refs/tags/rem-blob\n",
        &env_refs,
    );
    assert_eq!(named_ok.status.code(), Some(0), "{}", stderr_of(&named_ok));

    let fail = super::run_libra_command_with_stdin_and_env(
        &["update-ref", "--stdin"],
        repo.path(),
        &format!(
            "create refs/heads/should-rollback {c1}\ncreate refs/tags/rem-big {big_tag_oid}\n"
        ),
        &env_refs,
    );
    assert_eq!(fail.status.code(), Some(128));
    assert!(!ref_exists(&repo, "refs/heads/should-rollback"));
}

#[test]
fn urt02_stdin_unsupported_namespace_remains_atomic() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    let out = stdin_batch(
        &repo,
        &[],
        &format!("create refs/tags/good-tag {c1}\ncreate invalid_root_ref {c1}\n"),
    );
    assert_eq!(out.status.code(), Some(129), "{}", stderr_of(&out));
    assert!(
        stderr_of(&out).contains("Error-Code: LBR-CLI-003"),
        "expected LBR-CLI-003, got: {}",
        stderr_of(&out)
    );
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(reflog_of_ref(&repo, "refs/tags/good-tag").is_empty());
}

#[test]
fn urt02_create_reflog_stdin_tag_atomic() {
    let (repo, c1, c2) = repo_with_two_commits();
    let tag_oid = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "t-flag", "msg\n"),
    );
    let ok = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urt02 flag ok"],
        &format!("create refs/tags/t-flag {tag_oid}\n"),
    );
    assert_eq!(ok.status.code(), Some(0), "{}", stderr_of(&ok));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/tags/t-flag")),
        tag_oid
    );
    assert!(reflog_of_ref(&repo, "refs/tags/t-flag").contains("urt02 flag ok"));

    let refs_before = snapshot_all_refs(&repo);
    let log_before = reflog_of_ref(&repo, "refs/tags/t-flag");
    let fail = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urt02 flag fail"],
        &format!("create refs/tags/t-new {c2}\nupdate refs/tags/t-flag {c2} {c2}\n"),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert_eq!(reflog_of_ref(&repo, "refs/tags/t-flag"), log_before);
    assert!(reflog_of_ref(&repo, "refs/tags/t-new").is_empty());
}

#[test]
fn urt02_tag_stdin_fixture_map() {
    let (repo, c1, c2) = repo_with_two_commits();
    let ann_oid = write_loose_git_object(
        &repo,
        "tag",
        &build_valid_tag_payload(&c1, "commit", "ann-stdin", "annotated\n"),
    );
    let blob_oid = write_loose_git_object(&repo, "blob", b"stdin blob fixture\n");
    let tree_oid = stdout_trimmed(&rev_parse(&repo, &format!("{c2}^{{tree}}")));
    let out = stdin_batch(
        &repo,
        &[],
        &format!(
            "start\n\
             create refs/tags/Q {c1}\n\
             create refs/tags/A {c2}\n\
             create refs/tags/HEAD {c1}\n\
             create refs/tags/ann {ann_oid}\n\
             create refs/tags/blob {blob_oid}\n\
             create refs/tags/tree {tree_oid}\n\
             prepare\n\
             commit\n"
        ),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/tags/ann")), ann_oid);
    assert_eq!(cat_file_type(&repo, "refs/tags/ann"), "tag");
    assert_eq!(cat_file_type(&repo, "refs/tags/blob"), "blob");
    assert_eq!(cat_file_type(&repo, "refs/tags/tree"), "tree");
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URH-01: `HEAD` argv attached/detached updates & scoped reflogs
// ─────────────────────────────────────────────────────────────────────────────

fn head_symref(repo_dir: &std::path::Path) -> Option<String> {
    let out = run_libra_command(&["symbolic-ref", "HEAD"], repo_dir);
    if out.status.success() {
        Some(stdout_trimmed(&out))
    } else {
        None
    }
}

fn head_oid_at(repo_dir: &std::path::Path) -> String {
    let out = run_libra_command(&["rev-parse", "HEAD"], repo_dir);
    assert!(
        out.status.success(),
        "rev-parse HEAD failed: {}",
        stderr_of(&out)
    );
    stdout_trimmed(&out)
}

fn reflog_at(repo_dir: &std::path::Path, ref_name: &str) -> String {
    let out = run_libra_command(&["reflog", "show", ref_name], repo_dir);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn add_linked_worktree(repo: &TempDir, branch_name: &str) -> TempDir {
    let wt_parent = TempDir::new().expect("wt parent");
    let wt_path = wt_parent.path().join(branch_name);
    let out = run_libra_command(
        &[
            "worktree",
            "add",
            branch_name,
            "-b",
            branch_name,
            "--path",
            wt_path.to_str().unwrap(),
        ],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "worktree add {branch_name} failed: {}",
        stderr_of(&out)
    );
    wt_parent
}

#[test]
fn urh01_attached_head_updates_current_branch() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert_eq!(head_oid_at(repo.path()), c2);

    let out = run_libra_command(&["update-ref", "HEAD", &c1, &c2], repo.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));

    // HEAD stays symbolic to refs/heads/main; refs/heads/main moved to c1.
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
    assert_eq!(head_oid_at(repo.path()), c1);
}

#[test]
fn urh01_attached_head_writes_two_reflogs() {
    let (repo, c1, c2) = repo_with_two_commits();
    let out = run_libra_command(
        &[
            "update-ref",
            "-m",
            "urh01 dual log reason",
            "HEAD",
            &c1,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));

    let head_log = reflog_of_ref(&repo, "HEAD");
    let branch_log = reflog_of_ref(&repo, "refs/heads/main");
    assert!(
        head_log.contains("urh01 dual log reason"),
        "HEAD reflog missing reason:\n{head_log}"
    );
    assert!(
        branch_log.contains("urh01 dual log reason"),
        "refs/heads/main reflog missing reason:\n{branch_log}"
    );
}

#[test]
fn update_ref_effective_current_branch_writes_head_reflog() {
    let (repo, c1, c2) = repo_with_two_commits();
    let assert_dual = |reason: &str| {
        let head_log = reflog_of_ref(&repo, "HEAD");
        let branch_log = reflog_of_ref(&repo, "refs/heads/main");
        assert!(
            head_log.contains(reason),
            "HEAD reflog missing {reason:?}:\n{head_log}"
        );
        assert!(
            branch_log.contains(reason),
            "branch reflog missing {reason:?}:\n{branch_log}"
        );
    };

    let direct = run_libra_command(
        &[
            "update-ref",
            "-m",
            "direct current branch",
            "refs/heads/main",
            &c1,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(direct.status.code(), Some(0), "{}", stderr_of(&direct));
    assert_dual("direct current branch");

    let no_deref = run_libra_command(
        &[
            "update-ref",
            "--no-deref",
            "-m",
            "no-deref current branch",
            "refs/heads/main",
            &c2,
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(no_deref.status.code(), Some(0), "{}", stderr_of(&no_deref));
    assert_dual("no-deref current branch");

    assert!(
        run_libra_command(
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            repo.path(),
        )
        .status
        .success()
    );
    let alias = run_libra_command(
        &[
            "update-ref",
            "-m",
            "alias current branch",
            "refs/heads/alias",
            &c1,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(alias.status.code(), Some(0), "{}", stderr_of(&alias));
    assert_dual("alias current branch");

    let stdin = run_libra_command_with_stdin(
        &["update-ref", "-m", "stdin current branch", "--stdin"],
        repo.path(),
        &format!("update refs/heads/main {c2} {c1}\n"),
    );
    assert_eq!(stdin.status.code(), Some(0), "{}", stderr_of(&stdin));
    assert_dual("stdin current branch");

    let no_op = run_libra_command(
        &[
            "update-ref",
            "-m",
            "direct current no-op",
            "refs/heads/main",
            &c2,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(no_op.status.code(), Some(0), "{}", stderr_of(&no_op));
    assert_dual("direct current no-op");
}

#[test]
fn update_ref_multi_hop_head_writes_current_branch_and_head_reflogs() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            repo.path(),
        ),
        "alias to current branch",
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/alias"], repo.path()),
        "HEAD through multi-hop alias",
    );
    assert_eq!(head_oid_at(repo.path()), c2);

    let out = run_libra_command(
        &[
            "update-ref",
            "-m",
            "multi-hop current branch",
            "refs/heads/main",
            &c1,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(head_oid_at(repo.path()), c1);
    assert!(
        reflog_of_ref(&repo, "HEAD").contains("multi-hop current branch"),
        "HEAD reflog must include the multi-hop update"
    );
    assert!(
        reflog_of_ref(&repo, "refs/heads/main").contains("multi-hop current branch"),
        "current branch reflog must include the direct update"
    );
    assert!(
        !reflog_of_ref(&repo, "refs/heads/alias").contains("multi-hop current branch"),
        "intermediate symbolic refs must not gain direct-update logs"
    );
}

#[test]
fn update_ref_detached_and_no_deref_alias_do_not_write_head() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert!(
        run_libra_command(
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            repo.path(),
        )
        .status
        .success()
    );
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");

    let alias = run_libra_command(
        &[
            "update-ref",
            "--no-deref",
            "-m",
            "replace alias itself",
            "refs/heads/alias",
            &c1,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(alias.status.code(), Some(0), "{}", stderr_of(&alias));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/alias")), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert_eq!(head_oid_at(repo.path()), c2);
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);

    let detach = run_libra_command(&["switch", "--detach", &c2], repo.path());
    assert!(detach.status.success(), "{}", stderr_of(&detach));
    let detached_head_log = reflog_of_ref(&repo, "HEAD");
    let branch = run_libra_command(
        &[
            "update-ref",
            "-m",
            "detached direct branch",
            "refs/heads/main",
            &c1,
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(branch.status.code(), Some(0), "{}", stderr_of(&branch));
    assert_eq!(head_oid_at(repo.path()), c2);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
    assert_eq!(reflog_of_ref(&repo, "HEAD"), detached_head_log);
    assert!(reflog_of_ref(&repo, "refs/heads/main").contains("detached direct branch"));
}

#[test]
fn update_ref_linked_worktree_direct_branch_head_reflog_is_scoped() {
    let (repo, c1, c2) = repo_with_two_commits();
    let wt_parent = add_linked_worktree(&repo, "wt-direct-scoped");
    let wt_dir = wt_parent.path().join("wt-direct-scoped");
    let main_head_log_before = reflog_at(repo.path(), "HEAD");

    let output = run_libra_command(
        &[
            "update-ref",
            "-m",
            "linked direct current branch",
            "refs/heads/wt-direct-scoped",
            &c1,
            &c2,
        ],
        &wt_dir,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(head_oid_at(&wt_dir), c1);
    assert!(reflog_at(&wt_dir, "HEAD").contains("linked direct current branch"));
    assert!(
        reflog_at(&wt_dir, "refs/heads/wt-direct-scoped").contains("linked direct current branch")
    );
    assert_eq!(head_oid_at(repo.path()), c2);
    assert_eq!(reflog_at(repo.path(), "HEAD"), main_head_log_before);
}

#[test]
fn urh01_attached_head_cas_failure_preserves_refs() {
    let (repo, c1, c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    // Current HEAD is c2, pass wrong expected c1.
    let fail = run_libra_command(&["update-ref", "HEAD", &c1, &c1], repo.path());
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert_eq!(snapshot_all_refs(&repo), refs_before);
}

#[test]
fn urh01_attached_head_cas_failure_preserves_reflogs() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let branch_log_before = reflog_of_ref(&repo, "refs/heads/main");

    let fail = run_libra_command(
        &["update-ref", "-m", "must-not-appear", "HEAD", &c1, &c1],
        repo.path(),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), branch_log_before);
}

#[test]
fn urh01_detached_head_updates_only_head() {
    let (repo, c1, c2) = repo_with_two_commits();
    let detach = run_libra_command(&["switch", "--detach", &c2], repo.path());
    assert!(
        detach.status.success(),
        "detach failed: {}",
        stderr_of(&detach)
    );
    assert!(head_symref(repo.path()).is_none());

    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");
    let out = run_libra_command(
        &["update-ref", "-m", "urh01 detached move", "HEAD", &c1, &c2],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));

    // HEAD moved to c1 (still detached), main stayed at c2, only HEAD reflog updated.
    assert!(head_symref(repo.path()).is_none());
    assert_eq!(head_oid_at(repo.path()), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert!(reflog_of_ref(&repo, "HEAD").contains("urh01 detached move"));
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
}

#[test]
fn urh01_detached_head_cas_failure_zero_write() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert!(
        run_libra_command(&["switch", "--detach", &c2], repo.path())
            .status
            .success()
    );
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");

    let fail = run_libra_command(
        &["update-ref", "-m", "should-not-write", "HEAD", &c1, &c1],
        repo.path(),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert!(head_symref(repo.path()).is_none());
    assert_eq!(head_oid_at(repo.path()), c2);
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
}

#[test]
fn urh01_create_reflog_head_forms() {
    let (repo, c1, c2) = repo_with_two_commits();
    // TC-3173 on attached HEAD
    let attached = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "tc3173 attached",
            "HEAD",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(attached.status.code(), Some(0), "{}", stderr_of(&attached));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
    assert!(reflog_of_ref(&repo, "HEAD").contains("tc3173 attached"));
    assert!(reflog_of_ref(&repo, "refs/heads/main").contains("tc3173 attached"));

    // TC-3173 on detached HEAD (sync working tree after plumbing ref move before detaching)
    assert!(
        run_libra_command(&["reset", "--hard", "HEAD"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["switch", "--detach", &c1], repo.path())
            .status
            .success()
    );
    let detached = run_libra_command(
        &[
            "update-ref",
            "--create-reflog",
            "-m",
            "tc3173 detached",
            "HEAD",
            &c2,
        ],
        repo.path(),
    );
    assert_eq!(detached.status.code(), Some(0), "{}", stderr_of(&detached));
    assert_eq!(head_oid_at(repo.path()), c2);
    assert!(reflog_of_ref(&repo, "HEAD").contains("tc3173 detached"));
}

#[test]
fn urh01_branch_policy_and_worktree_guards() {
    let (repo, c1, c2) = repo_with_two_commits();

    // 1. Protect guard on attached HEAD
    assert!(
        run_libra_command(
            &["metadata", "set", "--branch", "main", "protect", "true"],
            repo.path()
        )
        .status
        .success()
    );
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");
    let prot_fail = run_libra_command(
        &["update-ref", "-m", "blocked-protect", "HEAD", &c1],
        repo.path(),
    );
    assert_eq!(prot_fail.status.code(), Some(128));
    assert!(stderr_of(&prot_fail).contains("LBR-POLICY-001"));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
    assert!(
        run_libra_command(
            &["metadata", "unset", "--branch", "main", "protect"],
            repo.path()
        )
        .status
        .success()
    );

    // 2. Archive guard on attached HEAD
    assert!(
        run_libra_command(
            &["metadata", "set", "--branch", "main", "archive", "true"],
            repo.path()
        )
        .status
        .success()
    );
    let arch_fail = run_libra_command(
        &["update-ref", "-m", "blocked-archive", "HEAD", &c1],
        repo.path(),
    );
    assert_eq!(arch_fail.status.code(), Some(128));
    assert!(stderr_of(&arch_fail).contains("LBR-POLICY-001"));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
    assert!(
        run_libra_command(
            &["metadata", "unset", "--branch", "main", "archive"],
            repo.path()
        )
        .status
        .success()
    );

    // 3. Checked-out-elsewhere guard (branch checked out in linked worktree
    //    cannot be moved from main worktree).
    let wt_parent = add_linked_worktree(&repo, "wt-guard");
    let wt_dir = wt_parent.path().join("wt-guard");
    let wt_log_before = reflog_at(&wt_dir, "refs/heads/wt-guard");
    let cross_fail = run_libra_command(
        &[
            "update-ref",
            "-m",
            "cross-blocked",
            "refs/heads/wt-guard",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(cross_fail.status.code(), Some(128));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/wt-guard")), c2);
    assert_eq!(reflog_at(&wt_dir, "refs/heads/wt-guard"), wt_log_before);
}

#[test]
fn urh01_linked_worktree_head_reflog_is_scoped() {
    let (repo, c1, c2) = repo_with_two_commits();
    let wt_parent = add_linked_worktree(&repo, "wt-scoped");
    let wt_dir = wt_parent.path().join("wt-scoped");

    let main_head_before = head_oid_at(repo.path());
    let main_head_log_before = reflog_at(repo.path(), "HEAD");

    // Attached HEAD update in linked worktree must leave main's HEAD and HEAD reflog untouched.
    let wt_upd = run_libra_command(
        &["update-ref", "-m", "linked attached move", "HEAD", &c1, &c2],
        &wt_dir,
    );
    assert_eq!(wt_upd.status.code(), Some(0), "{}", stderr_of(&wt_upd));
    assert_eq!(head_oid_at(&wt_dir), c1);
    assert!(reflog_at(&wt_dir, "HEAD").contains("linked attached move"));
    assert!(reflog_at(&wt_dir, "refs/heads/wt-scoped").contains("linked attached move"));

    // Main worktree is completely untouched.
    assert_eq!(head_oid_at(repo.path()), main_head_before);
    assert_eq!(reflog_at(repo.path(), "HEAD"), main_head_log_before);

    // Detached HEAD update in linked worktree also stays isolated.
    assert!(
        run_libra_command(&["reset", "--hard", "HEAD"], &wt_dir)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["switch", "--detach", &c1], &wt_dir)
            .status
            .success()
    );
    let wt_det = run_libra_command(
        &["update-ref", "-m", "linked detached move", "HEAD", &c2, &c1],
        &wt_dir,
    );
    assert_eq!(wt_det.status.code(), Some(0), "{}", stderr_of(&wt_det));
    assert_eq!(head_oid_at(&wt_dir), c2);
    assert!(reflog_at(&wt_dir, "HEAD").contains("linked detached move"));
    assert_eq!(head_oid_at(repo.path()), main_head_before);
    assert_eq!(reflog_at(repo.path(), "HEAD"), main_head_log_before);
}

#[test]
fn urh01_unsupported_positional_forms_zero_write() {
    // RBT-02 (DEFER-UR-03): `--no-deref HEAD`, `-d HEAD`, and unborn `HEAD` creation
    // are now supported with full Git parity.
    let (repo, c1, c2) = repo_with_two_commits();

    // 1. argv `--no-deref HEAD` detaches HEAD to `c1`, leaving `refs/heads/main` at `c2`.
    let nd = run_libra_command(&["update-ref", "--no-deref", "HEAD", &c1], repo.path());
    assert_eq!(nd.status.code(), Some(0), "{}", stderr_of(&nd));
    assert!(head_symref(repo.path()).is_none());
    assert_eq!(head_oid_at(repo.path()), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);

    // 2. Re-attach to `main` and run `-d HEAD`: deletes `refs/heads/main`, leaving HEAD unborn.
    assert_eq!(
        run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/main"], repo.path())
            .status
            .code(),
        Some(0)
    );
    let del = run_libra_command(&["update-ref", "-d", "HEAD"], repo.path());
    assert_eq!(del.status.code(), Some(0), "{}", stderr_of(&del));
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert!(!ref_exists(&repo, "refs/heads/main"));

    // 3. unborn HEAD creation (`symbolic-ref HEAD refs/heads/unborn-branch` + `update-ref HEAD <c1>`).
    let sym = run_libra_command(
        &["symbolic-ref", "HEAD", "refs/heads/unborn-branch"],
        repo.path(),
    );
    assert_eq!(sym.status.code(), Some(0), "{}", stderr_of(&sym));
    let unborn_upd = run_libra_command(
        &["update-ref", "-m", "birth branch", "HEAD", &c1],
        repo.path(),
    );
    assert_eq!(
        unborn_upd.status.code(),
        Some(0),
        "unborn HEAD update must create branch: {}",
        stderr_of(&unborn_upd)
    );
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/unborn-branch")),
        c1
    );
    assert_eq!(head_oid_at(repo.path()), c1);
    assert!(reflog_of_ref(&repo, "refs/heads/unborn-branch").contains("birth branch"));
}

#[test]
fn urh01_upstream_fixture_map() {
    let (repo, c1, c2) = repo_with_two_commits();
    // TC-0760/0761/0762: `update-ref HEAD $C` + `tag C0`
    assert_eq!(
        run_libra_command(&["update-ref", "refs/tags/C0", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["update-ref", "HEAD", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(head_oid_at(repo.path()), c1);

    // TC-3174/3175/3176: new/old CAS forms on HEAD
    assert_eq!(
        run_libra_command(&["update-ref", "HEAD", &c2, &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    assert_eq!(head_oid_at(repo.path()), c2);
    assert_eq!(
        run_libra_command(&["update-ref", "HEAD", &c1, &c1], repo.path())
            .status
            .code(),
        Some(128)
    );

    // Linked-worktree snapshot isolation
    let wt_parent = add_linked_worktree(&repo, "wt-fixture");
    let wt_dir = wt_parent.path().join("wt-fixture");
    let main_log_before = reflog_at(repo.path(), "HEAD");
    assert_eq!(
        run_libra_command(&["update-ref", "-m", "wt-move", "HEAD", &c1], &wt_dir)
            .status
            .code(),
        Some(0)
    );
    assert_eq!(head_oid_at(&wt_dir), c1);
    assert_eq!(head_oid_at(repo.path()), c2);
    assert_eq!(reflog_at(repo.path(), "HEAD"), main_log_before);
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #541 URH-02: `HEAD` stdin protocol, alias dedup, no-deref rejection
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn urh02_stdin_attached_head_update() {
    let (repo, c1, c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &["-m", "urh02 attached stdin"],
        &format!("update HEAD {c1} {c2}\ncreate refs/heads/side {c2}\n"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/side")), c2);
    assert!(reflog_of_ref(&repo, "HEAD").contains("urh02 attached stdin"));
    assert!(reflog_of_ref(&repo, "refs/heads/main").contains("urh02 attached stdin"));
}

#[test]
fn urh02_stdin_detached_head_update() {
    let (repo, c1, c2) = repo_with_two_commits();
    assert!(
        run_libra_command(&["switch", "--detach", &c2], repo.path())
            .status
            .success()
    );
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");
    let out = stdin_batch(
        &repo,
        &["-m", "urh02 detached stdin"],
        &format!("update HEAD {c1} {c2}\ncreate refs/heads/side {c1}\n"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert!(head_symref(repo.path()).is_none());
    assert_eq!(head_oid_at(repo.path()), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/side")), c1);
    assert!(reflog_of_ref(&repo, "HEAD").contains("urh02 detached stdin"));
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
}

#[test]
fn urh02_stdin_failure_rolls_back_refs() {
    let (repo, c1, c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    // Attached HEAD succeeds first, second command fails CAS.
    let fail = stdin_batch(
        &repo,
        &[],
        &format!("update HEAD {c1} {c2}\nupdate refs/heads/missing {c1} {c2}\n"),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert_eq!(head_oid_at(repo.path()), c2);
}

#[test]
fn urh02_stdin_failure_rolls_back_reflogs() {
    let (repo, c1, c2) = repo_with_two_commits();
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");

    let fail = stdin_batch(
        &repo,
        &["-m", "must-rollback-both-logs"],
        &format!("update HEAD {c1} {c2}\nverify refs/heads/side {c2}\n"),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
}

#[test]
fn urh02_alias_update_create_duplicate_rejected() {
    let (repo, c1, c2) = repo_with_two_commits();
    for (label, body) in [
        (
            "update HEAD + update refs/heads/main",
            format!("update HEAD {c1} {c2}\nupdate refs/heads/main {c1} {c2}\n"),
        ),
        (
            "update refs/heads/main + update HEAD",
            format!("update refs/heads/main {c1} {c2}\nupdate HEAD {c1} {c2}\n"),
        ),
        (
            "create HEAD + create refs/heads/main",
            format!("create HEAD {c1}\ncreate refs/heads/main {c1}\n"),
        ),
        (
            "create refs/heads/main + update HEAD",
            format!("create refs/heads/main {c1}\nupdate HEAD {c1}\n"),
        ),
    ] {
        let out = stdin_batch(&repo, &[], &body);
        assert_eq!(out.status.code(), Some(128), "{label} must fail");
        let err = stderr_of(&out);
        assert!(
            err.contains("including one via symref 'HEAD'"),
            "{label} stderr must explain symref HEAD alias: {err}"
        );
    }
}

#[test]
fn urh02_alias_delete_verify_duplicate_rejected() {
    let (repo, c1, c2) = repo_with_two_commits();
    for (label, body) in [
        (
            "update HEAD + delete refs/heads/main",
            format!("update HEAD {c1} {c2}\ndelete refs/heads/main {c2}\n"),
        ),
        (
            "delete refs/heads/main + verify HEAD",
            format!("delete refs/heads/main {c2}\nverify HEAD {c2}\n"),
        ),
        (
            "verify HEAD + update refs/heads/main",
            format!("verify HEAD {c2}\nupdate refs/heads/main {c1} {c2}\n"),
        ),
        (
            "verify refs/heads/main + update HEAD",
            format!("verify refs/heads/main {c2}\nupdate HEAD {c1} {c2}\n"),
        ),
    ] {
        let out = stdin_batch(&repo, &[], &body);
        assert_eq!(out.status.code(), Some(128), "{label} must fail");
        let err = stderr_of(&out);
        assert!(
            err.contains("including one via symref 'HEAD'"),
            "{label} stderr must explain symref HEAD alias: {err}"
        );
    }
}

#[test]
fn urh02_alias_duplicate_has_zero_writes() {
    let (repo, c1, c2) = repo_with_two_commits();
    let refs_before = snapshot_all_refs(&repo);
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");

    let out = stdin_batch(
        &repo,
        &["-m", "alias-zero-write"],
        &format!(
            "create refs/heads/bystander {c1}\n\
             update HEAD {c1} {c2}\n\
             verify refs/heads/main {c2}\n"
        ),
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(stderr_of(&out).contains("including one via symref 'HEAD'"));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert!(!ref_exists(&repo, "refs/heads/bystander"));
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
    assert!(reflog_of_ref(&repo, "refs/heads/bystander").is_empty());
}

#[test]
fn urh02_create_reflog_stdin_head_atomic() {
    let (repo, c1, c2) = repo_with_two_commits();
    let ok = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urh02 flag ok"],
        &format!("update HEAD {c1} {c2}\n"),
    );
    assert_eq!(ok.status.code(), Some(0), "{}", stderr_of(&ok));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
    assert!(reflog_of_ref(&repo, "HEAD").contains("urh02 flag ok"));
    assert!(reflog_of_ref(&repo, "refs/heads/main").contains("urh02 flag ok"));

    let refs_before = snapshot_all_refs(&repo);
    let head_log_before = reflog_of_ref(&repo, "HEAD");
    let main_log_before = reflog_of_ref(&repo, "refs/heads/main");
    let fail = stdin_batch(
        &repo,
        &["--create-reflog", "-m", "urh02 flag rollback"],
        &format!("update HEAD {c2} {c1}\ncreate refs/heads/main {c2}\n"),
    );
    assert_eq!(fail.status.code(), Some(128));
    assert_eq!(snapshot_all_refs(&repo), refs_before);
    assert_eq!(reflog_of_ref(&repo, "HEAD"), head_log_before);
    assert_eq!(reflog_of_ref(&repo, "refs/heads/main"), main_log_before);
}

#[test]
fn urh02_stdin_option_no_deref_head_rejected() {
    // RBT-02 (DEFER-UR-03): `option no-deref` applies forward-only to subsequent
    // commands in `--stdin`: when set before `update HEAD`, HEAD is detached directly;
    // when placed after `update HEAD`, the earlier `update HEAD` still dereferences.
    {
        let (repo, c1, c2) = repo_with_two_commits();
        let out = stdin_batch(
            &repo,
            &[],
            &format!(
                "create refs/heads/nd-bystander {c1}\noption no-deref\nupdate HEAD {c1} {c2}\n"
            ),
        );
        assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
        assert!(head_symref(repo.path()).is_none(), "HEAD must be detached");
        assert_eq!(head_oid_at(repo.path()), c1);
        assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
        assert_eq!(
            stdout_trimmed(&rev_parse(&repo, "refs/heads/nd-bystander")),
            c1
        );
    }
    {
        let (repo, c1, c2) = repo_with_two_commits();
        let out = stdin_batch(
            &repo,
            &[],
            &format!(
                "create refs/heads/nd-bystander {c1}\nupdate HEAD {c1} {c2}\noption no-deref\n"
            ),
        );
        assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
        assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
        assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c1);
    }
}

#[test]
fn urh02_stdin_argv_no_deref_head_rejected() {
    // RBT-02 (DEFER-UR-03): `update-ref --stdin --no-deref` detaches HEAD directly.
    let (repo, c1, c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &["--no-deref"],
        &format!("create refs/heads/argv-nd-bystander {c1}\nupdate HEAD {c1} {c2}\n"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert!(head_symref(repo.path()).is_none(), "HEAD must be detached");
    assert_eq!(head_oid_at(repo.path()), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/main")), c2);
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/argv-nd-bystander")),
        c1
    );
}

#[test]
fn urh02_stdin_delete_head_rejected() {
    // RBT-02 (DEFER-UR-03): `--stdin` `delete HEAD` dereferences attached HEAD,
    // deleting `refs/heads/main` atomically along with sibling commands.
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &[],
        &format!("create refs/heads/del-bystander {c1}\ndelete HEAD\n"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(head_symref(repo.path()).as_deref(), Some("refs/heads/main"));
    assert!(!ref_exists(&repo, "refs/heads/main"));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/del-bystander")),
        c1
    );
}

#[test]
fn urh02_stdin_option_deref_remains_unknown() {
    let (repo, c1, _c2) = repo_with_two_commits();
    let out = stdin_batch(
        &repo,
        &[],
        &format!("option deref\ncreate refs/heads/x {c1}\n"),
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(
        stderr_of(&out).contains("unknown option 'deref'"),
        "expected unknown option error, got: {}",
        stderr_of(&out)
    );
    assert!(!ref_exists(&repo, "refs/heads/x"));
}

#[test]
fn urh02_prepare_and_commit_phase_matrix() {
    let (repo, c1, c2) = repo_with_two_commits();
    let wt_parent = add_linked_worktree(&repo, "wt-matrix");
    let wt_dir = wt_parent.path().join("wt-matrix");

    let main_head_before = head_oid_at(repo.path());
    let main_log_before = reflog_at(repo.path(), "HEAD");
    let wt_head_before = head_oid_at(&wt_dir);
    let wt_log_before = reflog_at(&wt_dir, "HEAD");

    let alias_pairs = [
        (
            "update",
            format!("update HEAD {c1} {c2}\nupdate refs/heads/main {c1} {c2}\n"),
        ),
        (
            "create",
            format!("create HEAD {c1}\ncreate refs/heads/main {c1}\n"),
        ),
        (
            "delete",
            format!("update HEAD {c1} {c2}\ndelete refs/heads/main {c2}\n"),
        ),
        (
            "verify",
            format!("verify HEAD {c2}\nupdate refs/heads/main {c1} {c2}\n"),
        ),
    ];

    for (kind, pair) in &alias_pairs {
        // 1. Explicit `prepare` phase: must fail BEFORE printing `prepare: ok` and write nothing.
        let prep = stdin_batch(
            &repo,
            &[],
            &format!("start\ncreate refs/heads/prep-bystander {c1}\n{pair}prepare\ncommit\n"),
        );
        assert_eq!(
            prep.status.code(),
            Some(128),
            "prepare alias ({kind}) must fail"
        );
        assert!(
            !stdout_trimmed(&prep).contains("prepare: ok"),
            "prepare alias ({kind}) must NOT print prepare: ok: {}",
            stdout_trimmed(&prep)
        );
        assert!(
            stderr_of(&prep).contains("including one via symref 'HEAD'"),
            "prepare alias ({kind}) stderr: {}",
            stderr_of(&prep)
        );
        assert!(!ref_exists(&repo, "refs/heads/prep-bystander"));

        // 2. Implicit commit phase: must fail before any DB write.
        let implicit = stdin_batch(
            &repo,
            &[],
            &format!("create refs/heads/imp-bystander {c1}\n{pair}"),
        );
        assert_eq!(
            implicit.status.code(),
            Some(128),
            "implicit commit alias ({kind}) must fail"
        );
        assert!(
            stderr_of(&implicit).contains("including one via symref 'HEAD'"),
            "implicit alias ({kind}) stderr: {}",
            stderr_of(&implicit)
        );
        assert!(!ref_exists(&repo, "refs/heads/imp-bystander"));
    }

    // Main and linked worktrees remain completely untouched.
    assert_eq!(head_oid_at(repo.path()), main_head_before);
    assert_eq!(reflog_at(repo.path(), "HEAD"), main_log_before);
    assert_eq!(head_oid_at(&wt_dir), wt_head_before);
    assert_eq!(reflog_at(&wt_dir, "HEAD"), wt_log_before);

    // Linked worktree attached HEAD update via stdin prepare+commit succeeds
    // and leaves main worktree untouched.
    let wt_ok = super::run_libra_command_with_stdin(
        &["update-ref", "-m", "wt-stdin-ok", "--stdin"],
        &wt_dir,
        &format!("start\nupdate HEAD {c1} {c2}\nprepare\ncommit\n"),
    );
    assert_eq!(wt_ok.status.code(), Some(0), "{}", stderr_of(&wt_ok));
    assert_eq!(head_oid_at(&wt_dir), c1);
    assert!(reflog_at(&wt_dir, "HEAD").contains("wt-stdin-ok"));
    assert_eq!(head_oid_at(repo.path()), main_head_before);
    assert_eq!(reflog_at(repo.path(), "HEAD"), main_log_before);
}

// ─────────────────────────────────────────────────────────────────────────────
// Wave-R Redb single-WriteTransaction atomicity & zero-TOCTOU guard regressions
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(feature = "storage-redb")]
fn run_redb(repo: &TempDir, args: &[&str]) -> Output {
    super::run_libra_command_with_env(args, repo.path(), &[("LIBRA_STORAGE_BACKEND", "redb")])
}

#[cfg(feature = "storage-redb")]
fn stdin_batch_redb(repo: &TempDir, extra_args: &[&str], body: &str) -> Output {
    let mut args: Vec<&str> = vec!["update-ref"];
    args.extend_from_slice(extra_args);
    args.push("--stdin");
    super::run_libra_command_with_stdin_and_env(
        &args,
        repo.path(),
        body,
        &[("LIBRA_STORAGE_BACKEND", "redb")],
    )
}

#[cfg(feature = "storage-redb")]
fn repo_with_two_commits_redb() -> (TempDir, String, String) {
    let repo = TempDir::new().expect("tempdir");
    let init = run_redb(&repo, &["init"]);
    assert!(
        init.status.success(),
        "redb init failed: {}",
        stderr_of(&init)
    );
    assert!(
        repo.path().join(".libra/storage-format.json").is_file(),
        "redb repo must have finalized storage-format.json"
    );
    assert!(
        !repo.path().join(".libra/libra.db").exists(),
        "redb repo must not create SQLite libra.db"
    );
    assert!(
        run_redb(&repo, &["config", "user.name", "Tester"])
            .status
            .success()
    );
    assert!(
        run_redb(&repo, &["config", "user.email", "tester@example.com"])
            .status
            .success()
    );

    fs::write(repo.path().join("f.txt"), "one\n").unwrap();
    assert!(run_redb(&repo, &["add", "f.txt"]).status.success());
    let first = run_redb(&repo, &["commit", "-m", "first", "--no-verify"]);
    assert!(
        first.status.success(),
        "first commit: {}",
        stderr_of(&first)
    );
    let c1 = stdout_trimmed(&run_redb(&repo, &["rev-parse", "HEAD"]));

    fs::write(repo.path().join("f.txt"), "two\n").unwrap();
    assert!(run_redb(&repo, &["add", "f.txt"]).status.success());
    let second = run_redb(&repo, &["commit", "-m", "second", "--no-verify"]);
    assert!(
        second.status.success(),
        "second commit: {}",
        stderr_of(&second)
    );
    let c2 = stdout_trimmed(&run_redb(&repo, &["rev-parse", "HEAD"]));
    assert_ne!(c1, c2);
    (repo, c1, c2)
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_stdin_batch_failure_leaves_zero_writes_and_preserves_preexisting_reflogs() {
    let (repo, c1, c2) = repo_with_two_commits_redb();

    // Seed an existing branch with pre-existing reflog entries and branch metadata.
    assert_eq!(
        run_redb(
            &repo,
            &[
                "update-ref",
                "-m",
                "seed-existing-1",
                "refs/heads/existing",
                &c1,
            ],
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_redb(
            &repo,
            &[
                "update-ref",
                "-m",
                "seed-existing-2",
                "refs/heads/existing",
                &c2,
                &c1,
            ],
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_redb(
            &repo,
            &[
                "metadata", "set", "--branch", "existing", "owner", "keep-me",
            ],
        )
        .status
        .code(),
        Some(0)
    );

    let head_log_before = stdout_trimmed(&run_redb(&repo, &["reflog", "show", "HEAD"]));
    let main_log_before = stdout_trimmed(&run_redb(&repo, &["reflog", "show", "refs/heads/main"]));
    let existing_log_before =
        stdout_trimmed(&run_redb(&repo, &["reflog", "show", "refs/heads/existing"]));
    assert!(existing_log_before.contains("seed-existing-1"));
    assert!(existing_log_before.contains("seed-existing-2"));

    // Multi-command batch that mutates HEAD, creates a branch + tag, deletes
    // `existing`, and then fails CAS on the final command.
    let body = format!(
        "update HEAD {c1} {c2}\n\
         create refs/heads/bystander {c1}\n\
         create refs/tags/v-aborted {c1}\n\
         delete refs/heads/existing {c2}\n\
         update refs/heads/missing {c1} {c2}\n"
    );
    let fail = stdin_batch_redb(&repo, &["-m", "must-abort-atomically"], &body);
    assert_eq!(
        fail.status.code(),
        Some(128),
        "batch with failing final CAS must fail: {}",
        stderr_of(&fail)
    );

    // Zero ref mutations persisted.
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["rev-parse", "HEAD"])),
        c2,
        "HEAD must remain at c2"
    );
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["rev-parse", "refs/heads/main"])),
        c2,
        "refs/heads/main must remain at c2"
    );
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["rev-parse", "refs/heads/existing"])),
        c2,
        "refs/heads/existing must not have been deleted"
    );
    assert!(
        !run_redb(&repo, &["rev-parse", "refs/heads/bystander"])
            .status
            .success(),
        "refs/heads/bystander must not exist"
    );
    assert!(
        !run_redb(&repo, &["rev-parse", "refs/tags/v-aborted"])
            .status
            .success(),
        "refs/tags/v-aborted must not exist"
    );

    // Branch metadata for `existing` survived untouched.
    let meta_after = run_redb(&repo, &["metadata", "get", "--branch", "existing", "owner"]);
    assert_eq!(meta_after.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&meta_after), "keep-me");

    // Every pre-existing reflog entry is preserved intact, and zero aborted
    // reflog entries were written.
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["reflog", "show", "HEAD"])),
        head_log_before
    );
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["reflog", "show", "refs/heads/main"])),
        main_log_before
    );
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["reflog", "show", "refs/heads/existing"])),
        existing_log_before
    );
    let bystander_log = stdout_trimmed(&run_redb(
        &repo,
        &["reflog", "show", "refs/heads/bystander"],
    ));
    assert!(
        bystander_log.is_empty(),
        "aborted branch must have empty reflog, got: {bystander_log}"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_single_txn_branch_policy_and_worktree_guards_reject_atomically() {
    let (repo, c1, c2) = repo_with_two_commits_redb();

    // Seed protected, archived, and deletable branches.
    for name in ["prot", "arch", "clean-del"] {
        assert_eq!(
            run_redb(&repo, &["update-ref", &format!("refs/heads/{name}"), &c2])
                .status
                .code(),
            Some(0)
        );
    }
    assert_eq!(
        run_redb(
            &repo,
            &["metadata", "set", "--branch", "prot", "protect", "true"]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_redb(
            &repo,
            &["metadata", "set", "--branch", "arch", "archive", "true"]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_redb(
            &repo,
            &[
                "metadata",
                "set",
                "--branch",
                "clean-del",
                "note",
                "drop-me"
            ],
        )
        .status
        .code(),
        Some(0)
    );

    // 1. Protected & archived branches reject both single argv and multi-command
    //    stdin batches with LBR-POLICY-001 and zero writes.
    for guarded in ["prot", "arch"] {
        let log_before = stdout_trimmed(&run_redb(
            &repo,
            &["reflog", "show", &format!("refs/heads/{guarded}")],
        ));
        let single = run_redb(
            &repo,
            &[
                "update-ref",
                "-m",
                "blocked-single",
                &format!("refs/heads/{guarded}"),
                &c1,
                &c2,
            ],
        );
        assert_eq!(single.status.code(), Some(128));
        assert!(
            stderr_of(&single).contains("LBR-POLICY-001"),
            "{guarded} single stderr: {}",
            stderr_of(&single)
        );
        assert_eq!(
            stdout_trimmed(&run_redb(
                &repo,
                &["rev-parse", &format!("refs/heads/{guarded}")]
            )),
            c2
        );
        assert_eq!(
            stdout_trimmed(&run_redb(
                &repo,
                &["reflog", "show", &format!("refs/heads/{guarded}")],
            )),
            log_before
        );

        let batch = stdin_batch_redb(
            &repo,
            &["-m", "blocked-batch"],
            &format!(
                "create refs/heads/batch-bystander-{guarded} {c1}\n\
                 update refs/heads/{guarded} {c1} {c2}\n"
            ),
        );
        assert_eq!(batch.status.code(), Some(128));
        assert!(
            stderr_of(&batch).contains("LBR-POLICY-001"),
            "{guarded} batch stderr: {}",
            stderr_of(&batch)
        );
        assert!(
            !run_redb(
                &repo,
                &[
                    "rev-parse",
                    &format!("refs/heads/batch-bystander-{guarded}")
                ],
            )
            .status
            .success(),
            "earlier create in batch must abort atomically on policy block"
        );
        assert_eq!(
            stdout_trimmed(&run_redb(
                &repo,
                &["rev-parse", &format!("refs/heads/{guarded}")]
            )),
            c2
        );
        assert_eq!(
            stdout_trimmed(&run_redb(
                &repo,
                &["reflog", "show", &format!("refs/heads/{guarded}")],
            )),
            log_before
        );
    }

    // 2. Checked-out-elsewhere linked worktree branch rejects single argv and
    //    multi-command stdin batch with LBR-CONFLICT-001 and zero writes.
    let wt_parent = TempDir::new().expect("wt parent tempdir");
    let wt_path = wt_parent.path().join("wt-redb-guard");
    let wt_add = run_redb(
        &repo,
        &[
            "worktree",
            "add",
            "wt-redb-guard",
            "-b",
            "wt-redb-guard",
            "--path",
            wt_path.to_str().expect("utf8 wt path"),
        ],
    );
    assert!(
        wt_add.status.success(),
        "redb worktree add failed: {}",
        stderr_of(&wt_add)
    );
    let wt_log_before = stdout_trimmed(&run_redb(
        &repo,
        &["reflog", "show", "refs/heads/wt-redb-guard"],
    ));

    let wt_single = run_redb(
        &repo,
        &[
            "update-ref",
            "-m",
            "wt-single-blocked",
            "refs/heads/wt-redb-guard",
            &c1,
            &c2,
        ],
    );
    assert_eq!(wt_single.status.code(), Some(128));
    assert!(
        stderr_of(&wt_single).contains("LBR-CONFLICT-002"),
        "wt single stderr: {}",
        stderr_of(&wt_single)
    );
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["rev-parse", "refs/heads/wt-redb-guard"])),
        c2
    );

    let wt_batch = stdin_batch_redb(
        &repo,
        &["-m", "wt-batch-blocked"],
        &format!(
            "create refs/heads/wt-bystander {c1}\n\
             update refs/heads/wt-redb-guard {c1} {c2}\n"
        ),
    );
    assert_eq!(wt_batch.status.code(), Some(128));
    assert!(
        stderr_of(&wt_batch).contains("LBR-CONFLICT-002"),
        "wt batch stderr: {}",
        stderr_of(&wt_batch)
    );
    assert!(
        !run_redb(&repo, &["rev-parse", "refs/heads/wt-bystander"])
            .status
            .success(),
        "earlier create in batch must abort atomically on checked-out-elsewhere guard"
    );
    assert_eq!(
        stdout_trimmed(&run_redb(&repo, &["rev-parse", "refs/heads/wt-redb-guard"])),
        c2
    );
    assert_eq!(
        stdout_trimmed(&run_redb(
            &repo,
            &["reflog", "show", "refs/heads/wt-redb-guard"]
        )),
        wt_log_before
    );

    // 3. Deleting an unguarded local branch on Redb atomically cascades its metadata deletion.
    let del_ok = run_redb(&repo, &["update-ref", "-d", "refs/heads/clean-del", &c2]);
    assert_eq!(del_ok.status.code(), Some(0), "{}", stderr_of(&del_ok));
    assert!(
        !run_redb(&repo, &["rev-parse", "refs/heads/clean-del"])
            .status
            .success()
    );
    let meta_gone = run_redb(&repo, &["metadata", "get", "--branch", "clean-del", "note"]);
    assert_ne!(
        meta_gone.status.code(),
        Some(0),
        "branch metadata must be deleted atomically when deleting local branch on Redb"
    );
}

// ===========================================================================
// RBT-02 (#541): writable pseudo-refs, arbitrary refs/* namespaces,
// `--stdin` symref-* transactions (LF & -z), and C-style double-quote unescaping
// ===========================================================================

#[test]
fn rbt02_writable_pseudo_refs_worktree_isolation_and_show_ref() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // All 8 writable worktree-scoped pseudo-refs support create, CAS update, rev-parse,
    // show-ref --verify / --exists, and delete.
    for pseudo in [
        "CHERRY_PICK_HEAD",
        "ORIG_HEAD",
        "MERGE_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "FETCH_HEAD",
        "AUTO_MERGE",
        "MERGE_AUTOSTASH",
    ] {
        let create = run_libra_command(&["update-ref", pseudo, &c1], p);
        assert_eq!(
            create.status.code(),
            Some(0),
            "create {pseudo}: {}",
            stderr_of(&create)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, pseudo)), c1);

        let verify = run_libra_command(&["show-ref", "--verify", pseudo], p);
        assert_eq!(
            verify.status.code(),
            Some(0),
            "show-ref --verify {pseudo}: {}",
            stderr_of(&verify)
        );
        assert_eq!(stdout_trimmed(&verify), format!("{c1} {pseudo}"));

        let exists = run_libra_command(&["show-ref", "--exists", pseudo], p);
        assert_eq!(exists.status.code(), Some(0), "show-ref --exists {pseudo}");

        // CAS mismatch fails with exit 128 and preserves `c1`.
        let bad_cas = run_libra_command(&["update-ref", pseudo, &c2, &c2], p);
        assert_eq!(bad_cas.status.code(), Some(128));
        assert_eq!(stdout_trimmed(&rev_parse(&repo, pseudo)), c1);

        // CAS update succeeds.
        let upd = run_libra_command(&["update-ref", pseudo, &c2, &c1], p);
        assert_eq!(
            upd.status.code(),
            Some(0),
            "update {pseudo}: {}",
            stderr_of(&upd)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, pseudo)), c2);

        // Delete removes pseudo-ref cleanly.
        let del = run_libra_command(&["update-ref", "-d", pseudo, &c2], p);
        assert_eq!(
            del.status.code(),
            Some(0),
            "delete {pseudo}: {}",
            stderr_of(&del)
        );
        assert_ne!(rev_parse(&repo, pseudo).status.code(), Some(0));
        assert_ne!(
            run_libra_command(&["show-ref", "--exists", pseudo], p)
                .status
                .code(),
            Some(0)
        );
    }

    // Worktree isolation: `ORIG_HEAD` in main worktree is independent from linked worktree.
    let wt_parent = add_linked_worktree(&repo, "wt-pseudo");
    let wt_dir = wt_parent.path().join("wt-pseudo");
    assert_eq!(
        run_libra_command(&["update-ref", "ORIG_HEAD", &c1], p)
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["update-ref", "ORIG_HEAD", &c2], &wt_dir)
            .status
            .code(),
        Some(0)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "ORIG_HEAD")), c1);
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["rev-parse", "ORIG_HEAD"], &wt_dir)),
        c2
    );
}

#[test]
fn rbt02_arbitrary_refs_namespaces_and_log_decorate_isolation() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    std::fs::write(p.join("blob.txt"), "blob payload\n").expect("write blob.txt");
    let tree_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p));
    let blob_oid = stdout_trimmed(&run_libra_command(&["hash-object", "-w", "blob.txt"], p));

    // Arbitrary `refs/*` namespaces accept commit, tree, and blob objects.
    for (refname, oid) in [
        ("refs/odd/spot", c1.as_str()),
        ("refs/odd/tree-obj", tree_oid.as_str()),
        ("refs/odd/blob-obj", blob_oid.as_str()),
        ("refs/pull/42/head", c2.as_str()),
        ("refs/prefetch/remotes/origin/main", c2.as_str()),
        ("refs/rebase-merge/onto", c1.as_str()),
        ("refs/bundle/v1", c2.as_str()),
    ] {
        let out = run_libra_command(&["update-ref", refname, oid], p);
        assert_eq!(
            out.status.code(),
            Some(0),
            "update-ref {refname}: {}",
            stderr_of(&out)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, refname)), oid);
    }

    // `refs/replace/<oid>` mirrors into `.libra/refs/replace/<oid>` and cleans up on delete.
    let replace_ref = format!("refs/replace/{c1}");
    assert_eq!(
        run_libra_command(&["update-ref", &replace_ref, &c2], p)
            .status
            .code(),
        Some(0)
    );
    let replace_file = p.join(".libra/refs/replace").join(&c1);
    assert!(
        replace_file.is_file(),
        "replace sidecar file must be written"
    );
    assert_eq!(
        std::fs::read_to_string(&replace_file)
            .expect("read replace file")
            .trim(),
        c2
    );
    assert_eq!(
        run_libra_command(&["update-ref", "-d", &replace_ref], p)
            .status
            .code(),
        Some(0)
    );
    assert!(
        !replace_file.exists(),
        "replace sidecar must be removed on -d"
    );

    // TC-1714: `branch` and `log --decorate` must NOT leak `refs/odd/*`, `refs/prefetch/*`,
    // `refs/rebase-merge/*`, `refs/bundle/*`, or `refs/pull/*` as local branches.
    let br = run_libra_command(&["branch"], p);
    assert_eq!(br.status.code(), Some(0));
    let br_out = String::from_utf8_lossy(&br.stdout);
    assert_eq!(
        br_out.trim(),
        "* main",
        "branch must not leak generic refs: {br_out}"
    );

    let log_dec = run_libra_command(&["log", "--decorate=short", "--oneline"], p);
    assert_eq!(log_dec.status.code(), Some(0));
    let log_out = String::from_utf8_lossy(&log_dec.stdout);
    for hidden in ["prefetch", "rebase-merge", "bundle", "odd/spot", "pull/42"] {
        assert!(
            !log_out.contains(hidden),
            "log --decorate must not leak {hidden}: {log_out}"
        );
    }
}

#[test]
fn rbt02_stdin_symref_commands_lf_and_nul_and_c_quoting() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // 1. LF-mode `symref-create` + `symref-update` + C-style double-quoted unescaping (`\165` = 'u').
    let lf_create = stdin_batch(
        &repo,
        &[],
        &format!(
            "symref-create refs/odd/sym1 refs/heads/main\n\
             create \"refs/odd/q\\165oted\" {c1}\n"
        ),
    );
    assert_eq!(
        lf_create.status.code(),
        Some(0),
        "{}",
        stderr_of(&lf_create)
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["symbolic-ref", "refs/odd/sym1"], p)),
        "refs/heads/main"
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/odd/quoted")), c1);

    // 2. `symref-verify` and `symref-delete` without `option no-deref` must fail exit 128.
    let need_nd_verify = stdin_batch(&repo, &[], "symref-verify refs/odd/sym1 refs/heads/main\n");
    assert_eq!(need_nd_verify.status.code(), Some(128));
    let need_nd_del = stdin_batch(&repo, &[], "symref-delete refs/odd/sym1 refs/heads/main\n");
    assert_eq!(need_nd_del.status.code(), Some(128));

    // 3. `ref:` prefix in `<newtarget>` is rejected just like Git (`invalid ref format`).
    let bad_prefix = stdin_batch(
        &repo,
        &[],
        "symref-create refs/odd/bad ref:refs/heads/main\n",
    );
    assert_eq!(bad_prefix.status.code(), Some(128));

    // 4. `symref-verify` in its own transaction, then `symref-update` with `ref <oldtarget>`
    //    and direct->symref atomic swap with `oid <oldoid>`.
    let ver = stdin_batch(
        &repo,
        &[],
        "option no-deref\nsymref-verify refs/odd/sym1 refs/heads/main\n",
    );
    assert_eq!(ver.status.code(), Some(0), "{}", stderr_of(&ver));

    let swap = stdin_batch(
        &repo,
        &[],
        &format!(
            "option no-deref\n\
             symref-update refs/odd/sym1 refs/odd/quoted ref refs/heads/main\n\
             symref-update refs/odd/quoted refs/heads/main oid {c1}\n"
        ),
    );
    assert_eq!(swap.status.code(), Some(0), "{}", stderr_of(&swap));
    assert_eq!(
        stdout_trimmed(&run_libra_command(
            &["symbolic-ref", "--no-recurse", "refs/odd/sym1"],
            p
        )),
        "refs/odd/quoted"
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["symbolic-ref", "refs/odd/sym1"], p)),
        "refs/heads/main"
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["symbolic-ref", "refs/odd/quoted"], p)),
        "refs/heads/main"
    );

    // 5. Rollback on `symref-update` mismatch leaves everything untouched.
    let bad_swap = stdin_batch(
        &repo,
        &[],
        &format!(
            "option no-deref\n\
             create refs/odd/rollback-sym {c2}\n\
             symref-update refs/odd/sym1 refs/heads/main ref refs/heads/wrong\n"
        ),
    );
    assert_eq!(bad_swap.status.code(), Some(128));
    assert!(!ref_exists(&repo, "refs/odd/rollback-sym"));
    assert_eq!(
        stdout_trimmed(&run_libra_command(
            &["symbolic-ref", "--no-recurse", "refs/odd/sym1"],
            p
        )),
        "refs/odd/quoted"
    );

    // 6. `-z` NUL-delimited `symref-create`, `symref-verify`, and `symref-delete`.
    let nul_body = concat!(
        "option no-deref\0",
        "symref-create refs/odd/zsym\0refs/heads/main\0",
        "symref-verify refs/odd/quoted\0refs/heads/main\0",
        "symref-delete refs/odd/sym1\0refs/odd/quoted\0",
    );
    let nul_out = stdin_batch(&repo, &["-z"], nul_body);
    assert_eq!(nul_out.status.code(), Some(0), "{}", stderr_of(&nul_out));
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["symbolic-ref", "refs/odd/zsym"], p)),
        "refs/heads/main"
    );
    assert_ne!(
        run_libra_command(&["symbolic-ref", "refs/odd/sym1"], p)
            .status
            .code(),
        Some(0)
    );

    // `-z` `symref-update` without `option no-deref` dereferences `refs/odd/zsym` -> `refs/heads/main`
    // and rejects `ref refs/heads/main` (matching Git 2.56.0); with `option no-deref` it updates `zsym`.
    let nul_upd_deref = "symref-update refs/odd/zsym\0refs/odd/quoted\0ref\0refs/heads/main\0";
    let nul_upd_deref_out = stdin_batch(&repo, &["-z"], nul_upd_deref);
    assert_eq!(nul_upd_deref_out.status.code(), Some(128));

    let nul_upd = concat!(
        "option no-deref\0",
        "symref-update refs/odd/zsym\0refs/odd/quoted\0ref\0refs/heads/main\0",
    );
    let nul_upd_out = stdin_batch(&repo, &["-z"], nul_upd);
    assert_eq!(
        nul_upd_out.status.code(),
        Some(0),
        "{}",
        stderr_of(&nul_upd_out)
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(
            &["symbolic-ref", "--no-recurse", "refs/odd/zsym"],
            p
        )),
        "refs/odd/quoted"
    );
}

#[test]
fn rbt02_generic_ref_does_not_overwrite_local_branch_named_refs_foo() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // Create a valid local branch literally named `refs/foo` (`refs/heads/refs/foo`).
    let create_branch = run_libra_command(&["update-ref", "refs/heads/refs/foo", &c1], p);
    assert_eq!(
        create_branch.status.code(),
        Some(0),
        "create refs/heads/refs/foo failed: {}",
        stderr_of(&create_branch)
    );
    // Create a generic ref `refs/foo` pointing to a DIFFERENT commit `c2`.
    let create_generic = run_libra_command(&["update-ref", "refs/foo", &c2], p);
    assert_eq!(
        create_generic.status.code(),
        Some(0),
        "create refs/foo failed: {}",
        stderr_of(&create_generic)
    );

    // Both refs coexist independently with their own OIDs.
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/refs/foo")), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/foo")), c2);

    // `branch` lists the local branch `refs/foo`, while `for-each-ref` and `show-ref`
    // show BOTH `refs/foo` (at c2) and `refs/heads/refs/foo` (at c1).
    let branch_list = run_libra_command(&["branch"], p);
    assert_eq!(branch_list.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&branch_list.stdout)
            .lines()
            .any(|l| l.trim().trim_start_matches("* ") == "refs/foo"),
        "branch list must include local branch refs/foo: {}",
        String::from_utf8_lossy(&branch_list.stdout)
    );

    let fer = run_libra_command(&["for-each-ref", "--format=%(objectname) %(refname)"], p);
    assert_eq!(fer.status.code(), Some(0));
    let fer_out = String::from_utf8_lossy(&fer.stdout);
    assert!(
        fer_out.contains(&format!("{c2} refs/foo")),
        "for-each-ref missing refs/foo -> c2:\n{fer_out}"
    );
    assert!(
        fer_out.contains(&format!("{c1} refs/heads/refs/foo")),
        "for-each-ref missing refs/heads/refs/foo -> c1:\n{fer_out}"
    );

    let show_ref = run_libra_command(&["show-ref"], p);
    assert_eq!(show_ref.status.code(), Some(0));
    let show_out = String::from_utf8_lossy(&show_ref.stdout);
    assert!(
        show_out.contains(&format!("{c2} refs/foo")),
        "show-ref missing refs/foo -> c2:\n{show_out}"
    );
    assert!(
        show_out.contains(&format!("{c1} refs/heads/refs/foo")),
        "show-ref missing refs/heads/refs/foo -> c1:\n{show_out}"
    );

    // Deleting generic `refs/foo` leaves `refs/heads/refs/foo` untouched!
    // Exact canonical check (`show-ref --verify refs/foo`) reports absent, while
    // Git DWIM `rev-parse refs/foo` now falls back to `refs/heads/refs/foo` (`c1`).
    let del_generic = run_libra_command(&["update-ref", "-d", "refs/foo", &c2], p);
    assert_eq!(
        del_generic.status.code(),
        Some(0),
        "{}",
        stderr_of(&del_generic)
    );
    assert_ne!(
        run_libra_command(&["show-ref", "--verify", "refs/foo"], p)
            .status
            .code(),
        Some(0),
        "exact generic ref refs/foo must be absent after delete"
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/refs/foo")), c1);
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/foo")), c1);

    // Recreate generic `refs/foo` and delete local branch `refs/heads/refs/foo`:
    // generic `refs/foo` stays intact!
    assert_eq!(
        run_libra_command(&["update-ref", "refs/foo", &c2], p)
            .status
            .code(),
        Some(0)
    );
    let del_branch = run_libra_command(&["update-ref", "-d", "refs/heads/refs/foo", &c1], p);
    assert_eq!(
        del_branch.status.code(),
        Some(0),
        "{}",
        stderr_of(&del_branch)
    );
    assert_ne!(
        run_libra_command(&["show-ref", "--verify", "refs/heads/refs/foo"], p)
            .status
            .code(),
        Some(0),
        "local branch refs/heads/refs/foo must be absent after delete"
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/foo")), c2);
}

#[cfg(unix)]
#[test]
fn rbt02_replace_ref_unwritable_dir_aborts_before_db_commit() {
    use std::os::unix::fs::PermissionsExt;

    // Root ignores POSIX mode 0555 directory write restrictions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();
    let replace_dir = p.join(".libra/refs/replace");
    std::fs::create_dir_all(&replace_dir).expect("mkdir .libra/refs/replace");

    // Make `.libra/refs/replace` read-only so staging fails BEFORE DB commit.
    std::fs::set_permissions(&replace_dir, std::fs::Permissions::from_mode(0o555))
        .expect("chmod 0555 replace dir");
    let replace_ref = format!("refs/replace/{c1}");
    let zero = "0".repeat(c1.len());

    let fail_create = run_libra_command(&["update-ref", &replace_ref, &c2, &zero], p);
    assert_ne!(
        fail_create.status.code(),
        Some(0),
        "update-ref into read-only refs/replace must fail"
    );

    // Restore permissions first so cleanup and retry work cleanly.
    std::fs::set_permissions(&replace_dir, std::fs::Permissions::from_mode(0o755))
        .expect("restore 0755 replace dir");

    // The DB ref MUST NOT have committed on failure, so retry with `zero` CAS succeeds!
    assert!(
        !ref_exists(&repo, &replace_ref),
        "DB ref {replace_ref} must NOT be committed when replace mirror staging fails"
    );
    assert!(
        reflog_of_ref(&repo, &replace_ref).is_empty(),
        "reflog for {replace_ref} must stay empty on aborted update"
    );

    let retry = run_libra_command(&["update-ref", &replace_ref, &c2, &zero], p);
    assert_eq!(
        retry.status.code(),
        Some(0),
        "retry with zero CAS must succeed after permissions restored: {}",
        stderr_of(&retry)
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, &replace_ref)), c2);

    // Deleting when `.libra/refs/replace` is read-only MUST also fail BEFORE DB commit.
    std::fs::set_permissions(&replace_dir, std::fs::Permissions::from_mode(0o555))
        .expect("chmod 0555 replace dir before delete");
    let fail_delete = run_libra_command(&["update-ref", "-d", &replace_ref, &c2], p);
    assert_ne!(
        fail_delete.status.code(),
        Some(0),
        "delete in read-only refs/replace must fail"
    );
    std::fs::set_permissions(&replace_dir, std::fs::Permissions::from_mode(0o755))
        .expect("restore 0755 replace dir after delete");

    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, &replace_ref)),
        c2,
        "DB ref must remain intact when replace file delete fails"
    );
    let retry_del = run_libra_command(&["update-ref", "-d", &replace_ref, &c2], p);
    assert_eq!(
        retry_del.status.code(),
        Some(0),
        "retry delete with old CAS must succeed: {}",
        stderr_of(&retry_del)
    );
    assert!(!ref_exists(&repo, &replace_ref));
}

#[test]
fn rbt02_notes_ref_corrupt_target_aborts_before_db_commit() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    let p = repo.path();

    // Seed a real notes commit, then delete its tree object so reading the notes
    // tree fails during pre-commit sync extraction.
    let add = run_libra_command(&["notes", "--ref=broken-src", "add", "-m", "hello"], p);
    assert_eq!(add.status.code(), Some(0), "{}", stderr_of(&add));
    let notes_commit = stdout_trimmed(&rev_parse(&repo, "refs/notes/broken-src"));
    let notes_tree = stdout_trimmed(&rev_parse(&repo, "refs/notes/broken-src^{tree}"));

    let tree_obj_path = p
        .join(".libra/objects")
        .join(&notes_tree[..2])
        .join(&notes_tree[2..]);
    std::fs::remove_file(&tree_obj_path).expect("remove notes tree object to simulate corruption");

    let fail = run_libra_command(&["update-ref", "refs/notes/dst-bad", &notes_commit], p);
    assert_ne!(
        fail.status.code(),
        Some(0),
        "update-ref refs/notes/dst-bad with missing tree must fail"
    );
    assert!(
        !ref_exists(&repo, "refs/notes/dst-bad"),
        "refs/notes/dst-bad must NOT be committed when notes tree extraction fails"
    );
    assert!(
        reflog_of_ref(&repo, "refs/notes/dst-bad").is_empty(),
        "reflog for refs/notes/dst-bad must stay empty"
    );
}

#[test]
fn rbt02_gc_preserves_generic_ref_objects_after_reflog_expire() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // Create a detached commit reachable ONLY via an arbitrary `refs/custom/pin`
    // generic ref after moving `main` back to `c1` and expiring all reflogs.
    let pin = run_libra_command(&["update-ref", "refs/custom/pin", &c2], p);
    assert_eq!(pin.status.code(), Some(0), "{}", stderr_of(&pin));

    let reset = run_libra_command(&["reset", "--hard", &c1], p);
    assert_eq!(reset.status.code(), Some(0), "{}", stderr_of(&reset));

    let expire = run_libra_command(
        &[
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ],
        p,
    );
    assert_eq!(expire.status.code(), Some(0), "{}", stderr_of(&expire));

    let gc = run_libra_command(&["gc", "--prune=now"], p);
    assert_eq!(gc.status.code(), Some(0), "{}", stderr_of(&gc));

    // `c2` must remain readable (not pruned) and `fsck` must not report it dangling.
    let cat = run_libra_command(&["cat-file", "-t", &c2], p);
    assert_eq!(cat.status.code(), Some(0), "{}", stderr_of(&cat));
    assert_eq!(stdout_trimmed(&cat), "commit");

    let fsck = run_libra_command(&["fsck", "--full"], p);
    assert_eq!(fsck.status.code(), Some(0), "{}", stderr_of(&fsck));
    let fsck_out = format!(
        "{}\n{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
    assert!(
        !fsck_out.contains(&c2),
        "commit pinned by refs/custom/pin must not be reported dangling by fsck:\n{fsck_out}"
    );
}

#[test]
fn csn03_update_ref_replace_interop_cas_stdin_and_custom_base() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();
    let zero = "0".repeat(c1.len());

    // 1. `libra replace` writes both loose file and DB ref so `update-ref` CAS sees it.
    let rep = run_libra_command(&["replace", &c1, &c2], p);
    assert_eq!(rep.status.code(), Some(0), "{}", stderr_of(&rep));
    let replace_ref = format!("refs/replace/{c1}");
    assert_eq!(stdout_trimmed(&rev_parse(&repo, &replace_ref)), c2);

    // Wrong CAS old-value on `update-ref -d` fails atomically leaving replace intact.
    let bad_cas = run_libra_command(&["update-ref", "-d", &replace_ref, &c1], p);
    assert_ne!(bad_cas.status.code(), Some(0), "wrong CAS must fail");
    assert!(p.join(".libra/refs/replace").join(&c1).is_file());

    // Exact CAS old-value succeeds and removes both DB ref and loose file.
    let good_del = run_libra_command(&["update-ref", "-d", &replace_ref, &c2], p);
    assert_eq!(good_del.status.code(), Some(0), "{}", stderr_of(&good_del));
    assert!(!p.join(".libra/refs/replace").join(&c1).exists());
    assert!(!ref_exists(&repo, &replace_ref));

    // 2. `--stdin` create / verify / update / delete on `refs/replace/<oid>`.
    let stdin_batch = format!("create {replace_ref} {c2}\n");
    let out_create = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &stdin_batch);
    assert_eq!(
        out_create.status.code(),
        Some(0),
        "{}",
        stderr_of(&out_create)
    );
    assert!(p.join(".libra/refs/replace").join(&c1).is_file());
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["replace", "-l"], p)),
        c1
    );

    let stdin_verify_del = format!("verify {replace_ref} {c2}\ndelete {replace_ref} {c2}\n");
    // Same ref twice in one transaction is rejected (leaves state untouched).
    let dup = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &stdin_verify_del);
    assert_ne!(dup.status.code(), Some(0));
    assert!(p.join(".libra/refs/replace").join(&c1).is_file());

    let del_stdin = format!("delete {replace_ref} {c2}\n");
    let out_del = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &del_stdin);
    assert_eq!(out_del.status.code(), Some(0), "{}", stderr_of(&out_del));
    assert!(!p.join(".libra/refs/replace").join(&c1).exists());

    // 3. `GIT_REPLACE_REF_BASE=refs/custom/repl/` mirrors `update-ref` into `.libra/refs/custom/repl/<oid>`.
    let custom_ref = format!("refs/custom/repl/{c1}");
    let env = &[("GIT_REPLACE_REF_BASE", "refs/custom/repl/")];
    let create_custom =
        run_libra_command_with_env(&["update-ref", &custom_ref, &c2, &zero], p, env);
    assert_eq!(
        create_custom.status.code(),
        Some(0),
        "{}",
        stderr_of(&create_custom)
    );
    assert!(
        p.join(".libra/refs/custom/repl").join(&c1).is_file(),
        "custom GIT_REPLACE_REF_BASE mirror file must be created"
    );
    let cat_custom = run_libra_command_with_env(&["cat-file", "-p", &c1], p, env);
    assert_eq!(cat_custom.status.code(), Some(0));
    let c2_body = run_libra_command(&["cat-file", "-p", &c2], p).stdout;
    assert_eq!(cat_custom.stdout, c2_body);

    let del_custom = run_libra_command_with_env(&["update-ref", "-d", &custom_ref, &c2], p, env);
    assert_eq!(
        del_custom.status.code(),
        Some(0),
        "{}",
        stderr_of(&del_custom)
    );
    assert!(!p.join(".libra/refs/custom/repl").join(&c1).exists());
}

#[test]
fn plm01_update_ref_stdin_lf_c_quoting_and_malformed_rejection() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // Commit a third commit with a spaced message so `:/fix bug` resolves uniquely.
    std::fs::write(p.join("bug.txt"), "fixed\n").unwrap();
    assert_eq!(
        run_libra_command(&["add", "bug.txt"], p).status.code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["commit", "-m", "fix bug in parser"], p)
            .status
            .code(),
        Some(0)
    );
    let c3 = stdout_trimmed(&rev_parse(&repo, "HEAD"));

    // Valid C-quoted tokens with spaces and octal escapes in LF mode.
    let batch = format!(
        "create refs/heads/quoted-space \":/fix bug\"\n\
         create \"refs/heads/oct\\141l\" {c2}\n\
         update refs/heads/octal {c1} {c2}\n"
    );
    // Note: updating same ref twice in one batch isn't allowed, so test in two batches.
    let _ = batch;
    let batch1 = format!(
        "create refs/heads/quoted-space \":/fix bug\"\n\
         create \"refs/heads/oct\\141l\" \"{c2}\"\n"
    );
    let res1 = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &batch1);
    assert_eq!(res1.status.code(), Some(0), "{}", stderr_of(&res1));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/quoted-space")),
        c3
    );
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/heads/octal")), c2);

    // Malformed quotes (unclosed quote, bad escape, trailing garbage) MUST fail with
    // exit 128 and leave refs untouched.
    for bad in [
        "create refs/heads/bad1 \":/unclosed\n".to_string(),
        "create refs/heads/bad2 \"bad\\xescape\"\n".to_string(),
        format!("create refs/heads/bad3 \"{c1}\"extra\n"),
        "create refs/heads/bad4 \"\\999\"\n".to_string(),
    ] {
        let out = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &bad);
        assert_eq!(
            out.status.code(),
            Some(128),
            "malformed quoted stdin {bad:?} must exit 128, got {:?}: {}",
            out.status.code(),
            stderr_of(&out)
        );
    }
    assert!(!ref_exists(&repo, "refs/heads/bad1"));
    assert!(!ref_exists(&repo, "refs/heads/bad2"));
    assert!(!ref_exists(&repo, "refs/heads/bad3"));
    assert!(!ref_exists(&repo, "refs/heads/bad4"));
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/heads/quoted-space")),
        c3
    );
}

#[test]
fn cfp19_update_ref_custom_pull_and_hidden_namespaces_cas_delete_stdin() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // 1. Direct CLI create, rev-parse, show-ref --verify, CAS mismatch, CAS update, and -d
    //    for arbitrary `refs/*` namespaces (`refs/pull/42/head` & `refs/hidden/foo/otherbranch`).
    for custom_ref in ["refs/pull/42/head", "refs/hidden/foo/otherbranch"] {
        let create = run_libra_command(&["update-ref", custom_ref, &c1], p);
        assert_eq!(
            create.status.code(),
            Some(0),
            "create {custom_ref}: {}",
            stderr_of(&create)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, custom_ref)), c1);

        let verify = run_libra_command(&["show-ref", "--verify", custom_ref], p);
        assert_eq!(verify.status.code(), Some(0));
        assert_eq!(stdout_trimmed(&verify), format!("{c1} {custom_ref}"));

        // Wrong oldvalue fails CAS cleanly without changing ref.
        let bad_cas = run_libra_command(&["update-ref", custom_ref, &c2, &c2], p);
        assert_eq!(bad_cas.status.code(), Some(128));
        assert_eq!(stdout_trimmed(&rev_parse(&repo, custom_ref)), c1);

        // Correct oldvalue advances ref.
        let good_cas = run_libra_command(&["update-ref", custom_ref, &c2, &c1], p);
        assert_eq!(
            good_cas.status.code(),
            Some(0),
            "CAS update {custom_ref}: {}",
            stderr_of(&good_cas)
        );
        assert_eq!(stdout_trimmed(&rev_parse(&repo, custom_ref)), c2);

        // Delete with oldvalue check removes the ref.
        let del = run_libra_command(&["update-ref", "-d", custom_ref, &c2], p);
        assert_eq!(
            del.status.code(),
            Some(0),
            "delete {custom_ref}: {}",
            stderr_of(&del)
        );
        assert_ne!(
            run_libra_command(&["show-ref", "--verify", custom_ref], p)
                .status
                .code(),
            Some(0),
            "{custom_ref} must be absent after delete"
        );
    }

    // 2. `--stdin` batch create/verify/update/delete across arbitrary `refs/*`.
    let batch_create = format!(
        "create refs/pull/42/head {c1}\n\
         create refs/hidden/foo/otherbranch {c2}\n"
    );
    let r1 = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &batch_create);
    assert_eq!(r1.status.code(), Some(0), "{}", stderr_of(&r1));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/pull/42/head")), c1);
    assert_eq!(
        stdout_trimmed(&rev_parse(&repo, "refs/hidden/foo/otherbranch")),
        c2
    );

    let batch_verify = format!("verify refs/pull/42/head {c1}\n");
    let r_verify = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &batch_verify);
    assert_eq!(r_verify.status.code(), Some(0), "{}", stderr_of(&r_verify));

    let batch_mut = format!(
        "update refs/pull/42/head {c2} {c1}\n\
         delete refs/hidden/foo/otherbranch {c2}\n"
    );
    let r2 = run_libra_command_with_stdin(&["update-ref", "--stdin"], p, &batch_mut);
    assert_eq!(r2.status.code(), Some(0), "{}", stderr_of(&r2));
    assert_eq!(stdout_trimmed(&rev_parse(&repo, "refs/pull/42/head")), c2);
    assert!(!ref_exists(&repo, "refs/hidden/foo/otherbranch"));

    // 3. Invalid custom refnames (`refs/pull/..bad/head`) are rejected cleanly.
    let invalid = run_libra_command(&["update-ref", "refs/pull/..bad/head", &c1], p);
    assert_ne!(invalid.status.code(), Some(0));
}
