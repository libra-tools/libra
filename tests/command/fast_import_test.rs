//! Integration tests for `libra fast-import`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use tempfile::tempdir;

use super::{
    assert_cli_success, create_committed_repo_via_cli, init_repo_via_cli, run_libra_command,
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

#[test]
fn fast_import_issue1050_stream_parent_tree() {
    let repo = create_committed_repo_via_cli();
    let base_id = rev_parse_ok(repo.path(), "refs/heads/main");
    let stream = "\
commit refs/heads/main
mark :1
committer Tester <t@example.com> 1700001001 +0000
data 6
first

from refs/heads/main^0
M 100644 inline first.txt
data 6
hello

commit refs/heads/main
committer Tester <t@example.com> 1700001002 +0000
data 7
second

M 100644 inline second.txt
data 6
world

done
";
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), stream);
    assert_cli_success(&res, "fast-import stream_parent_tree");

    // AC3: refs/heads/main points to the last commit ("second").
    let tip = rev_parse_ok(repo.path(), "refs/heads/main");
    let tip_obj = run_libra_command(&["cat-file", "-p", &tip], repo.path());
    assert_cli_success(&tip_obj, "cat-file tip");
    let tip_text = String::from_utf8_lossy(&tip_obj.stdout);
    assert!(
        tip_text.contains("\nsecond"),
        "AC3: tip should be second commit, got:\n{tip_text}"
    );

    // AC1: second commit's first parent is the first commit (whose parent is base_id).
    let first_parent = rev_parse_ok(repo.path(), "refs/heads/main^");
    assert_ne!(first_parent, base_id, "AC1: first parent must be commit 1");
    let first_obj = run_libra_command(&["cat-file", "-p", &first_parent], repo.path());
    assert_cli_success(&first_obj, "cat-file first_parent");
    let first_text = String::from_utf8_lossy(&first_obj.stdout);
    assert!(
        first_text.contains("\nfirst"),
        "AC1: first parent should be commit 1, got:\n{first_text}"
    );
    assert_eq!(
        rev_parse_ok(repo.path(), "refs/heads/main^^"),
        base_id,
        "AC1: grandparent should be pre-import base commit"
    );

    // AC2: second commit's tree inherits first.txt from commit 1 (not an empty tree).
    let ls = run_libra_command(
        &["ls-tree", "-r", "--name-only", "refs/heads/main"],
        repo.path(),
    );
    assert_cli_success(&ls, "ls-tree refs/heads/main");
    let paths: Vec<&str> = std::str::from_utf8(&ls.stdout).unwrap().lines().collect();
    assert!(
        paths.contains(&"first.txt"),
        "AC2: second commit tree must contain first.txt, got: {paths:?}"
    );
    assert!(
        paths.contains(&"second.txt"),
        "AC2: second commit tree must contain second.txt, got: {paths:?}"
    );
}

#[test]
fn fast_import_issue1050_stream_other_ref() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700001010 +0000
data 5
main

M 100644 inline main.txt
data 2
m

commit refs/heads/other
committer Tester <t@example.com> 1700001011 +0000
data 6
other

M 100644 inline other.txt
data 2
o

done
";
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), stream);
    assert_cli_success(&res, "fast-import stream_other_ref");

    let other_obj = run_libra_command(&["cat-file", "-p", "refs/heads/other"], repo.path());
    assert_cli_success(&other_obj, "cat-file other");
    let other_text = String::from_utf8_lossy(&other_obj.stdout);
    assert!(
        !other_text.lines().any(|l| l.starts_with("parent ")),
        "AC4: refs/heads/other must be a root commit without parents, got:\n{other_text}"
    );
    let ls = run_libra_command(
        &["ls-tree", "-r", "--name-only", "refs/heads/other"],
        repo.path(),
    );
    assert_cli_success(&ls, "ls-tree other");
    let paths: Vec<&str> = std::str::from_utf8(&ls.stdout).unwrap().lines().collect();
    assert_eq!(
        paths,
        vec!["other.txt"],
        "AC4: other must not inherit main tree"
    );
}

#[test]
fn fast_import_issue1050_stream_checkpoint() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700001020 +0000
data 7
before

M 100644 inline a.txt
data 2
a

checkpoint

commit refs/heads/main
committer Tester <t@example.com> 1700001021 +0000
data 6
after

M 100644 inline b.txt
data 2
b

done
";
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), stream);
    assert_cli_success(&res, "fast-import stream_checkpoint");

    let count = run_libra_command(&["rev-list", "--count", "refs/heads/main"], repo.path());
    assert_cli_success(&count, "rev-list --count");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "2",
        "AC5: post-checkpoint commit without from must chain onto pre-checkpoint tip"
    );
    let parent_obj = run_libra_command(&["cat-file", "-p", "refs/heads/main^"], repo.path());
    assert_cli_success(&parent_obj, "cat-file main^");
    assert!(
        String::from_utf8_lossy(&parent_obj.stdout).contains("\nbefore"),
        "AC5: parent must be pre-checkpoint commit"
    );
    let ls = run_libra_command(
        &["ls-tree", "-r", "--name-only", "refs/heads/main"],
        repo.path(),
    );
    assert_cli_success(&ls, "ls-tree main");
    let paths: Vec<&str> = std::str::from_utf8(&ls.stdout).unwrap().lines().collect();
    assert!(paths.contains(&"a.txt") && paths.contains(&"b.txt"));
}

#[test]
fn fast_import_issue1050_stream_reset_from() {
    let repo = create_committed_repo_via_cli();
    let base_id = rev_parse_ok(repo.path(), "refs/heads/main");
    let stream = format!(
        "\
reset refs/heads/topic
from {base_id}

commit refs/heads/topic
committer Tester <t@example.com> 1700001030 +0000
data 6
topic

M 100644 inline topic.txt
data 2
t

done
"
    );
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), &stream);
    assert_cli_success(&res, "fast-import stream_reset_from");

    assert_eq!(
        rev_parse_ok(repo.path(), "refs/heads/topic^"),
        base_id,
        "AC6: commit after `reset refs/heads/topic` with `from <hex>` must use that commit as first parent"
    );
    let ls = run_libra_command(
        &["ls-tree", "-r", "--name-only", "refs/heads/topic"],
        repo.path(),
    );
    assert_cli_success(&ls, "ls-tree topic");
    let paths: Vec<&str> = std::str::from_utf8(&ls.stdout).unwrap().lines().collect();
    assert!(
        paths.contains(&"tracked.txt") && paths.contains(&"topic.txt"),
        "AC6: topic tree should inherit base tree plus topic.txt, got: {paths:?}"
    );
}

#[test]
fn fast_import_issue1050_stream_reset_clears() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700001040 +0000
data 6
first

M 100644 inline old.txt
data 4
old

reset refs/heads/main

commit refs/heads/main
committer Tester <t@example.com> 1700001041 +0000
data 6
fresh

M 100644 inline new.txt
data 4
new

done
";
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), stream);
    assert_cli_success(&res, "fast-import stream_reset_clears");

    let tip_obj = run_libra_command(&["cat-file", "-p", "refs/heads/main"], repo.path());
    assert_cli_success(&tip_obj, "cat-file main");
    let tip_text = String::from_utf8_lossy(&tip_obj.stdout);
    assert!(
        !tip_text.lines().any(|l| l.starts_with("parent ")),
        "AC7: commit after bare reset must be a root commit, got:\n{tip_text}"
    );
    let ls = run_libra_command(
        &["ls-tree", "-r", "--name-only", "refs/heads/main"],
        repo.path(),
    );
    assert_cli_success(&ls, "ls-tree main");
    let paths: Vec<&str> = std::str::from_utf8(&ls.stdout).unwrap().lines().collect();
    assert_eq!(
        paths,
        vec!["new.txt"],
        "AC7: tree after bare reset must not inherit old.txt"
    );
}

#[test]
fn fast_import_issue1050_stream_notes_excluded() {
    let repo = create_committed_repo_via_cli();
    let target_id = rev_parse_ok(repo.path(), "refs/heads/main");
    let stream = format!(
        "\
commit refs/notes/commits
committer Tester <t@example.com> 1700001050 +0000
data 7
note 1

N inline {target_id}
data 7
note 1

commit refs/notes/commits
mark :3
committer Tester <t@example.com> 1700001051 +0000
data 7
note 2

N inline {target_id}
data 7
note 2

commit refs/heads/probe
committer Tester <t@example.com> 1700001052 +0000
data 6
probe

from :3

done
"
    );
    let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), &stream);
    assert_cli_success(&res, "fast-import stream_notes_excluded");

    let count = run_libra_command(&["rev-list", "--count", "refs/heads/probe"], repo.path());
    assert_cli_success(&count, "rev-list --count refs/heads/probe");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "2",
        "AC8: second notes commit must not inherit first notes commit (rev-list count must be 2)"
    );
}

// ===========================================================================
// Issue #478 LG-24 (ADR-LG-13 / M-FIMP F1–F7): fast-import options & streams
// ===========================================================================

#[test]
fn test_fast_import_options_and_streams_matrix() {
    const DIRECTIVES_FI: &str = "\
feature date-format=raw
feature done
blob
mark :1
data 4
foo

commit refs/heads/main
mark :2
committer Tester <t@example.com> 1700002000 +0000
data 4
msg

M 100644 :1 a.txt

checkpoint
progress halfway there
done
";

    // F1: default streams — `progress` on stdout, statistics block on stderr, ref updated.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let res = run_libra_command_with_stdin(&["fast-import"], repo.path(), DIRECTIVES_FI);
        assert_cli_success(&res, "F1 default fast-import");
        assert_eq!(
            String::from_utf8_lossy(&res.stdout),
            "progress halfway there\n",
            "F1: stdout must carry only progress line"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        for needle in [
            "fast-import statistics:",
            "Total objects:",
            "blobs  :",
            "trees  :",
            "commits:",
            "tags   :",
            "Total branches:",
            "marks:",
        ] {
            assert!(
                stderr.contains(needle),
                "F1: stderr stats missing '{needle}':\n{stderr}"
            );
        }
        assert!(
            !stderr.contains("Alloc'd objects:"),
            "F1: memory allocator lines must be omitted"
        );
        let _ = rev_parse_ok(repo.path(), "refs/heads/main");
    }

    // F2: `--quiet --force` suppresses stats while keeping `progress` on stdout.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let res = run_libra_command_with_stdin(
            &["fast-import", "--quiet", "--force"],
            repo.path(),
            DIRECTIVES_FI,
        );
        assert_cli_success(&res, "F2 --quiet --force");
        assert_eq!(
            String::from_utf8_lossy(&res.stdout),
            "progress halfway there\n"
        );
        assert!(
            res.stderr.is_empty(),
            "F2: --quiet must suppress stderr stats, got: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }

    // F3: `--stats --quiet` vs `--quiet --stats` (last wins, matching Git) and `--no-stats`.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let res = run_libra_command_with_stdin(
            &["fast-import", "--stats", "--quiet"],
            repo.path(),
            DIRECTIVES_FI,
        );
        assert_cli_success(&res, "F3 --stats --quiet");
        assert!(
            res.stderr.is_empty(),
            "F3: --stats --quiet suppresses stats"
        );
        assert_eq!(
            String::from_utf8_lossy(&res.stdout),
            "progress halfway there\n"
        );
    }
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let res = run_libra_command_with_stdin(
            &["fast-import", "--quiet", "--stats"],
            repo.path(),
            DIRECTIVES_FI,
        );
        assert_cli_success(&res, "F3 --quiet --stats");
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("Total objects:"),
            "F3: --quiet --stats re-enables stats on stderr"
        );
    }
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let res = run_libra_command_with_stdin(
            &["fast-import", "--no-stats"],
            repo.path(),
            DIRECTIVES_FI,
        );
        assert_cli_success(&res, "F3 --no-stats");
        assert!(res.stderr.is_empty(), "F3: --no-stats suppresses stats");
    }

    // F4 (t9300:833): non-fast-forward without `--force` warns, preserves old ref,
    // still updates unrelated refs, and exits 1; `--force` and `feature force` succeed.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let seed =
            run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), DIRECTIVES_FI);
        assert_cli_success(&seed, "F4 seed");
        let old_main = rev_parse_ok(repo.path(), "refs/heads/main");

        let non_ff_stream = "\
commit refs/heads/main
committer Tester <t@example.com> 1700002010 +0000
data 8
diverged

M 100644 inline d.txt
data 2
d

commit refs/heads/other
committer Tester <t@example.com> 1700002011 +0000
data 6
other

M 100644 inline o.txt
data 2
o

done
";
        let res =
            run_libra_command_with_stdin(&["fast-import", "--quiet"], repo.path(), non_ff_stream);
        assert_eq!(
            res.status.code(),
            Some(1),
            "F4: non-ff without --force must exit 1, stderr={}",
            String::from_utf8_lossy(&res.stderr)
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains("warning: not updating refs/heads/main (new tip ")
                && stderr.contains(&format!("does not contain {old_main})")),
            "F4: expected Git non-ff warning, got:\n{stderr}"
        );
        assert_eq!(
            rev_parse_ok(repo.path(), "refs/heads/main"),
            old_main,
            "F4: non-ff branch must keep old tip"
        );
        let _ = rev_parse_ok(repo.path(), "refs/heads/other");

        // Now with `--force`: succeeds and replaces `refs/heads/main`.
        let forced = run_libra_command_with_stdin(
            &["fast-import", "--quiet", "--force"],
            repo.path(),
            non_ff_stream,
        );
        assert_cli_success(&forced, "F4 --force");
        let forced_main = rev_parse_ok(repo.path(), "refs/heads/main");
        assert_ne!(forced_main, old_main, "F4: --force must advance non-ff ref");

        // And with `feature force` in stream preamble: succeeds and replaces again.
        let feature_force_stream = "\
feature force
commit refs/heads/main
committer Tester <t@example.com> 1700002020 +0000
data 14
feature-force

M 100644 inline ff.txt
data 3
ff

done
";
        let fforced = run_libra_command_with_stdin(
            &["fast-import", "--quiet"],
            repo.path(),
            feature_force_stream,
        );
        assert_cli_success(&fforced, "F4 feature force");
        assert_ne!(
            rev_parse_ok(repo.path(), "refs/heads/main"),
            forced_main,
            "F4: feature force must allow non-ff update"
        );
    }

    // F5 (t9300:2763-2793): `--done` and `feature done` reject streams ending without `done`
    // and leave refs untouched.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let missing_done = "\
commit refs/heads/nodone
committer Tester <t@example.com> 1700002030 +0000
data 7
nodone

";
        let res = run_libra_command_with_stdin(
            &["fast-import", "--done", "--quiet"],
            repo.path(),
            missing_done,
        );
        assert_eq!(
            res.status.code(),
            Some(128),
            "F5: --done without done fails"
        );
        assert!(
            !run_libra_command(&["rev-parse", "refs/heads/nodone"], repo.path())
                .status
                .success(),
            "F5: --done failure must not update refs"
        );

        let feature_missing_done = format!("feature done\n{missing_done}");
        let res2 = run_libra_command_with_stdin(
            &["fast-import", "--quiet"],
            repo.path(),
            &feature_missing_done,
        );
        assert_eq!(
            res2.status.code(),
            Some(128),
            "F5: feature done without done fails"
        );
        assert!(
            !run_libra_command(&["rev-parse", "refs/heads/nodone"], repo.path())
                .status
                .success(),
            "F5: feature done failure must not update refs"
        );

        let with_done = format!("{missing_done}done\n");
        let ok = run_libra_command_with_stdin(
            &["fast-import", "--done", "--quiet"],
            repo.path(),
            &with_done,
        );
        assert_cli_success(&ok, "F5 --done with done");
        let _ = rev_parse_ok(repo.path(), "refs/heads/nodone");
    }

    // F6: `--big-file-threshold` accepts `<n>[k|m|g]` and rejects invalid values with usage error (129).
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let ok = run_libra_command_with_stdin(
            &["fast-import", "--quiet", "--big-file-threshold=1k"],
            repo.path(),
            DIRECTIVES_FI,
        );
        assert_cli_success(&ok, "F6 --big-file-threshold=1k");

        let bad = run_libra_command_with_stdin(
            &["fast-import", "--quiet", "--big-file-threshold=abc"],
            repo.path(),
            DIRECTIVES_FI,
        );
        assert_eq!(
            bad.status.code(),
            Some(129),
            "F6: invalid --big-file-threshold must exit 129, stderr={}",
            String::from_utf8_lossy(&bad.stderr)
        );
    }

    // F7: retain existing Libra extensions `<file>` positional arg and `--dry-run`.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let stream_file = repo.path().join("directives.fi");
        fs::write(&stream_file, DIRECTIVES_FI).unwrap();

        // `--dry-run` parses and previews without updating refs.
        let dry =
            run_libra_command_with_stdin(&["fast-import", "--dry-run"], repo.path(), DIRECTIVES_FI);
        assert_cli_success(&dry, "F7 --dry-run");
        assert_eq!(
            String::from_utf8_lossy(&dry.stdout),
            "progress halfway there\n"
        );
        assert!(
            String::from_utf8_lossy(&dry.stderr).contains("planned"),
            "F7: --dry-run stats should report planned"
        );
        assert!(
            !run_libra_command(&["rev-parse", "refs/heads/main"], repo.path())
                .status
                .success(),
            "F7: --dry-run must not update refs"
        );

        // Positional `<file>` equivalent to `--input <file>`.
        let pos = run_libra_command(
            &["fast-import", "--quiet", stream_file.to_str().unwrap()],
            repo.path(),
        );
        assert_cli_success(&pos, "F7 positional <file>");
        let _ = rev_parse_ok(repo.path(), "refs/heads/main");
    }
}
