//! Integration tests for `libra fast-import`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use tempfile::tempdir;

use super::{
    create_committed_repo_via_cli, init_repo_via_cli, run_libra_command,
    run_libra_command_with_stdin,
};

const STREAM: &str = "blob
mark :1
data 6
hello

commit refs/heads/imported
mark :2
committer Tester <t@example.com> 1700000000 +0000
data 8
initial

M 100644 :1 greeting.txt

done
";

#[test]
fn fast_import_creates_a_branch_and_objects() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let result = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), STREAM);
    assert_eq!(
        result.status.code(),
        Some(0),
        "fast-import failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    // The imported branch resolves and its commit object reads back.
    let rev = run_libra_command(&["rev-parse", "imported"], repo.path());
    assert_eq!(rev.status.code(), Some(0), "imported branch should resolve");
    let oid = String::from_utf8_lossy(&rev.stdout).trim().to_string();

    // cat-file the commit (no HEAD commit needed) — its message + tree are present.
    let commit = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    assert_eq!(
        commit.status.code(),
        Some(0),
        "cat-file the imported commit"
    );
    let text = String::from_utf8_lossy(&commit.stdout);
    assert!(
        text.contains("initial"),
        "commit should carry the imported message: {text}"
    );
    assert!(
        text.contains("committer Tester"),
        "commit should carry the imported committer: {text}"
    );
}

/// Round-trip: a real `fast-export` stream must import cleanly (idempotently)
/// back into the same repository.
#[test]
fn fast_import_accepts_a_fast_export_stream() {
    let repo = create_committed_repo_via_cli();
    let export = run_libra_command(&["fast-export"], repo.path());
    assert_eq!(export.status.code(), Some(0), "fast-export failed");
    let stream = String::from_utf8(export.stdout).expect("export stream is UTF-8 for a text repo");

    let import = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), &stream);
    assert_eq!(
        import.status.code(),
        Some(0),
        "round-trip import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );
}

#[test]
fn fast_import_reads_from_an_input_file() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let path = repo.path().join("stream.fi");
    fs::write(&path, STREAM).unwrap();

    let result = run_libra_command(
        &["fast-import", "--quiet", "--input", path.to_str().unwrap()],
        repo.path(),
    );
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(
        run_libra_command(&["rev-parse", "imported"], repo.path())
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn fast_import_rejects_out_of_repo_ref() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let bad = "commit not-a-ref
committer T <t@x> 1700000000 +0000
data 2
hi

done
";
    let result = run_libra_command_with_stdin(&["fast-import"], repo.path(), bad);
    assert_eq!(result.status.code(), Some(128));
}

#[test]
fn fast_import_rejects_duplicate_mark() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let dup = "blob
mark :1
data 1
a

blob
mark :1
data 1
b

done
";
    let result = run_libra_command_with_stdin(&["fast-import"], repo.path(), dup);
    assert_eq!(result.status.code(), Some(128));
}

#[test]
fn fast_import_enforces_the_input_size_limit() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    // Cap the input at 10 bytes, then feed a much larger stream.
    let cfg = run_libra_command(&["config", "fastimport.maxInputSize", "10"], repo.path());
    assert_eq!(cfg.status.code(), Some(0), "config set should succeed");

    let result = run_libra_command_with_stdin(&["fast-import"], repo.path(), STREAM);
    assert_eq!(
        result.status.code(),
        Some(128),
        "should reject an oversized stream"
    );
}

#[test]
fn fast_import_outside_repository_is_an_error() {
    let dir = tempdir().unwrap();
    let result = run_libra_command_with_stdin(&["fast-import"], dir.path(), STREAM);
    assert_eq!(result.status.code(), Some(128));
}

fn rev_parse_ok(repo: &std::path::Path, rev: &str) -> String {
    let out = run_libra_command(&["rev-parse", rev], repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "rev-parse {rev} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn first_parent_of(repo: &std::path::Path, rev: &str) -> Option<String> {
    let out = run_libra_command(&["cat-file", "-p", rev], repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "cat-file -p {rev} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix("parent ").map(str::to_string))
}

#[test]
fn fast_import_issue1050_branch_from() {
    let repo = create_committed_repo_via_cli();
    let before_main = rev_parse_ok(repo.path(), "refs/heads/main");

    let stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700000100 +0000
data 7
second

from refs/heads/main^0

done
";
    let res = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), stream);
    assert_eq!(
        res.status.code(),
        Some(0),
        "fast-import failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let after_main = rev_parse_ok(repo.path(), "refs/heads/main");
    assert_ne!(after_main, before_main);
    assert_eq!(
        first_parent_of(repo.path(), &after_main).as_deref(),
        Some(before_main.as_str())
    );
}

#[test]
fn fast_import_issue1050_hex_from() {
    let repo = create_committed_repo_via_cli();
    let base = rev_parse_ok(repo.path(), "refs/heads/main");

    let stream = format!(
        "\
commit refs/heads/topic
committer Tester <t@example.com> 1700000101 +0000
data 9
from-hex

from {base}^0

done
"
    );
    let res = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), &stream);
    assert_eq!(
        res.status.code(),
        Some(0),
        "fast-import failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let topic = rev_parse_ok(repo.path(), "refs/heads/topic");
    assert_eq!(
        first_parent_of(repo.path(), &topic).as_deref(),
        Some(base.as_str())
    );
}

#[test]
fn fast_import_issue1050_tag_from() {
    let repo = create_committed_repo_via_cli();
    let base_commit = rev_parse_ok(repo.path(), "refs/heads/main");
    let mk_tag = run_libra_command(&["tag", "-a", "v1", "-m", "annotated v1"], repo.path());
    assert_eq!(
        mk_tag.status.code(),
        Some(0),
        "create annotated tag failed: {}",
        String::from_utf8_lossy(&mk_tag.stderr)
    );
    let tag_oid = rev_parse_ok(repo.path(), "refs/tags/v1");
    assert_ne!(tag_oid, base_commit, "v1 must be an annotated tag object");

    let stream = format!(
        "\
tag v2
from {tag_oid}^0
tagger Tester <t@example.com> 1700000102 +0000
data 11
peeled tag

done
"
    );
    let res = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), &stream);
    assert_eq!(
        res.status.code(),
        Some(0),
        "fast-import tag failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let v2_tag_oid = rev_parse_ok(repo.path(), "refs/tags/v2");
    let cat = run_libra_command(&["cat-file", "-p", &v2_tag_oid], repo.path());
    assert_eq!(cat.status.code(), Some(0));
    let body = String::from_utf8_lossy(&cat.stdout);
    let target_line = body
        .lines()
        .find(|line| line.starts_with("object "))
        .expect("annotated tag must have object line");
    assert_eq!(target_line, format!("object {base_commit}"));
}

#[test]
fn fast_import_issue1050_reset_from() {
    let repo = create_committed_repo_via_cli();
    let base = rev_parse_ok(repo.path(), "refs/heads/main");

    let stream = "\
reset refs/heads/moved
from refs/heads/main^0

done
";
    let res = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), stream);
    assert_eq!(
        res.status.code(),
        Some(0),
        "fast-import reset failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let moved = rev_parse_ok(repo.path(), "refs/heads/moved");
    assert_eq!(moved, base);
}

#[test]
fn fast_import_issue1050_hex_unchanged() {
    let repo = create_committed_repo_via_cli();
    let base = rev_parse_ok(repo.path(), "refs/heads/main");

    let stream = format!(
        "\
commit refs/heads/bare-hex
committer Tester <t@example.com> 1700000103 +0000
data 9
bare-hex

from {base}

done
"
    );
    let res = run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), &stream);
    assert_eq!(
        res.status.code(),
        Some(0),
        "fast-import bare hex failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let tip = rev_parse_ok(repo.path(), "refs/heads/bare-hex");
    assert_eq!(
        first_parent_of(repo.path(), &tip).as_deref(),
        Some(base.as_str())
    );
}

#[test]
fn fast_import_issue1050_bare_ref_rejected() {
    let repo = create_committed_repo_via_cli();
    let stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700000104 +0000
data 9
bare-ref

from refs/heads/main

done
";
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), stream);
    assert_eq!(res.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("does not match the repository hash format"),
        "expected hash format error, got:\n{stderr}"
    );
}

#[test]
fn fast_import_issue1050_missing_ref_rejected() {
    let repo = create_committed_repo_via_cli();

    // AC7: commit with missing ref^0 exits 128.
    let commit_stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700000105 +0000
data 8
missing

from refs/heads/missing^0

done
";
    let res_commit = run_libra_command_with_stdin(&["fast-import"], repo.path(), commit_stream);
    assert_eq!(res_commit.status.code(), Some(128));

    // AC20: reset refs/heads/main with missing ref^0 after a commit in the same stream exits 128.
    let reset_stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700000106 +0000
data 7
staged

from refs/heads/main^0

reset refs/heads/main
from refs/heads/missing^0

done
";
    let res_reset = run_libra_command_with_stdin(&["fast-import"], repo.path(), reset_stream);
    assert_eq!(res_reset.status.code(), Some(128));

    // AC22: tag v-missing with missing ref^0 exits 128.
    let tag_stream = "\
tag v-missing
from refs/heads/missing^0
tagger Tester <t@example.com> 1700000107 +0000
data 8
missing

done
";
    let res_tag = run_libra_command_with_stdin(&["fast-import"], repo.path(), tag_stream);
    assert_eq!(res_tag.status.code(), Some(128));
}

#[test]
fn fast_import_issue1050_peel_failure_publishes_nothing() {
    let repo = create_committed_repo_via_cli();
    let before_main = rev_parse_ok(repo.path(), "refs/heads/main");

    let blob_out = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        repo.path(),
        "not a commit\n",
    );
    assert_eq!(blob_out.status.code(), Some(0));
    let blob_oid = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

    // AC8: commit refs/heads/side followed by commit with blob^0 must not publish refs/heads/side.
    let commit_stream = format!(
        "\
commit refs/heads/side
committer Tester <t@example.com> 1700000108 +0000
data 5
side

commit refs/heads/other
committer Tester <t@example.com> 1700000109 +0000
data 5
fail

from {blob_oid}^0

done
"
    );
    let res_commit = run_libra_command_with_stdin(&["fast-import"], repo.path(), &commit_stream);
    assert_eq!(res_commit.status.code(), Some(128));
    let side_check = run_libra_command(&["rev-parse", "--verify", "refs/heads/side"], repo.path());
    assert!(
        !side_check.status.success(),
        "AC8: refs/heads/side must not exist after stream failure"
    );

    // AC21: reset refs/heads/main with missing^0 leaves refs/heads/main at its pre-import commit.
    let reset_stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700000110 +0000
data 7
staged

from refs/heads/main^0

reset refs/heads/main
from refs/heads/missing^0

done
";
    let res_reset = run_libra_command_with_stdin(&["fast-import"], repo.path(), reset_stream);
    assert_eq!(res_reset.status.code(), Some(128));
    assert_eq!(
        rev_parse_ok(repo.path(), "refs/heads/main"),
        before_main,
        "AC21: refs/heads/main must remain unchanged after reset failure"
    );

    // AC23: tag v-missing with missing^0 does not create refs/tags/v-missing.
    let tag_stream = "\
tag v-missing
from refs/heads/missing^0
tagger Tester <t@example.com> 1700000111 +0000
data 8
missing

done
";
    let res_tag = run_libra_command_with_stdin(&["fast-import"], repo.path(), tag_stream);
    assert_eq!(res_tag.status.code(), Some(128));
    let tag_check = run_libra_command(
        &["rev-parse", "--verify", "refs/tags/v-missing"],
        repo.path(),
    );
    assert!(
        !tag_check.status.success(),
        "AC23: refs/tags/v-missing must not exist after tag failure"
    );
}
