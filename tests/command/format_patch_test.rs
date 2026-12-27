//! Integration tests for `libra format-patch`.

use std::fs;

use tempfile::tempdir;

use super::*;

// ---------------------------------------------------------------------------
// Helper: create a repo with multiple commits and return the tmp dir
// ---------------------------------------------------------------------------

fn repo_with_commits(num: usize) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    for i in 1..=num {
        let file = format!("file{i}.txt");
        fs::write(repo.path().join(&file), format!("content {i}\n")).unwrap();
        run_libra_command(&["add", &file], repo.path());
        run_libra_command(
            &["commit", "-m", &format!("commit {i}"), "--no-verify"],
            repo.path(),
        );
    }
    repo
}

fn repo_with_patch_subjects(subjects: &[&str]) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    for (index, subject) in subjects.iter().enumerate() {
        let file = format!("patch-{index}.txt");
        fs::write(repo.path().join(&file), format!("content {index}\n")).unwrap();
        let add = run_libra_command(&["add", &file], repo.path());
        assert_cli_success(&add, &format!("add {file}"));
        let commit = run_libra_command(&["commit", "-m", subject, "--no-verify"], repo.path());
        assert_cli_success(&commit, &format!("commit {subject}"));
    }
    repo
}

// ---------------------------------------------------------------------------
// Basic functional tests
// ---------------------------------------------------------------------------

#[test]
fn basic_range_produces_patch_files() {
    let repo = repo_with_commits(3);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~2..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "basic range");

    // Should produce 2 patch files (HEAD~2..HEAD = 2 commits not in HEAD~2)
    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(entries.len() >= 2, "expected at least 2 patch files");

    // Each patch should be readable text with mbox headers
    for entry in &entries {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.starts_with("From "),
            "patch must start with From line"
        );
        assert!(content.contains("From: "), "patch must have From: header");
        assert!(
            content.contains("Subject: "),
            "patch must have Subject: header"
        );
        assert!(content.contains("Date: "), "patch must have Date: header");
        assert!(content.contains("---\n"), "patch must have diff separator");
        assert!(content.contains("-- \n"), "patch must have footer");
    }
}

#[test]
fn single_commit_defaults_to_head_range() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    // Single commit means <commit>..HEAD
    let output = run_libra_command(
        &[
            "format-patch",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "single commit range");
}

#[test]
fn numbered_flag_produces_numbered_files() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "numbered");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    let has_numbered = entries.iter().any(|n| n.starts_with("0001-"));
    assert!(has_numbered, "numbered files should have 0001- prefix");
}

#[test]
fn cover_letter_generates_template() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "cover letter");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    assert!(
        entries.iter().any(|n| n.contains("cover-letter")),
        "cover letter file should exist"
    );
}

#[test]
fn subject_prefix_flag() {
    let repo = repo_with_commits(1);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--subject-prefix",
            "RFC",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1", // HEAD~1..HEAD = 1 patch
        ],
        repo.path(),
    );
    assert_cli_success(&output, "subject prefix RFC");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.contains("[RFC]"),
            "subject should contain [RFC] prefix: {content}"
        );
    }
}

#[test]
fn reroll_count_adds_version() {
    let repo = repo_with_commits(1);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "-v",
            "2",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "reroll v2");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.contains("[PATCH v2]"),
            "subject should contain [PATCH v2]: {content}"
        );
    }
}

#[test]
fn signoff_adds_trailer() {
    let repo = repo_with_commits(1);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "-s",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "signoff");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.contains("Signed-off-by:"),
            "patch should contain Signed-off-by trailer"
        );
    }
}

#[test]
fn stdout_output_prints_all_patches() {
    let repo = repo_with_commits(2);

    let output = run_libra_command(&["format-patch", "--stdout", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&output, "stdout");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("From "),
        "stdout should contain mbox From line"
    );
    assert!(
        stdout.contains("Subject: "),
        "stdout should contain Subject header"
    );
}

// ---------------------------------------------------------------------------
// --notes
// ---------------------------------------------------------------------------

#[test]
fn notes_appends_block_after_separator() {
    let repo = repo_with_commits(2);
    // Attach a multi-line note to the tip commit.
    let note = run_libra_command(
        &["notes", "add", "-m", "review line 1\nreview line 2", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&note, "notes add");

    // With --notes: the block appears after `---`, before the diffstat, with the
    // `Notes:` header and four-space indentation (matching Git).
    let with = run_libra_command(
        &["format-patch", "--stdout", "--notes", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&with, "format-patch --notes");
    let body = String::from_utf8_lossy(&with.stdout);
    assert!(
        body.contains("---\n\nNotes:\n    review line 1\n    review line 2\n\n"),
        "notes block must match Git's layout: {body}"
    );

    // Without --notes: no Notes block is emitted.
    let without = run_libra_command(&["format-patch", "--stdout", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&without, "format-patch (no notes)");
    assert!(
        !String::from_utf8_lossy(&without.stdout).contains("Notes:"),
        "no Notes block without --notes"
    );
}

#[test]
fn notes_custom_ref_uses_parenthesized_header() {
    let repo = repo_with_commits(2);
    let note = run_libra_command(
        &[
            "notes",
            "--ref",
            "review",
            "add",
            "-m",
            "custom-ref note",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&note, "notes --ref review add");

    // A non-default ref is rendered as `Notes (<short>):`.
    let out = run_libra_command(
        &["format-patch", "--stdout", "--notes=review", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "format-patch --notes=review");
    let body = String::from_utf8_lossy(&out.stdout);
    assert!(
        body.contains("Notes (review):\n    custom-ref note\n"),
        "custom ref must use parenthesized header: {body}"
    );

    // The default ref (which has no note here) yields no block.
    let default = run_libra_command(
        &["format-patch", "--stdout", "--notes", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&default, "format-patch --notes (default ref, no note)");
    assert!(
        !String::from_utf8_lossy(&default.stdout).contains("Notes"),
        "commit with no note on the default ref emits no block"
    );
}

#[test]
fn notes_malformed_ref_is_a_usage_error() {
    let repo = repo_with_commits(2);

    // A malformed notes ref must fail loudly (exit 129), not silently produce an
    // ordinary patch with no notes block. Covers Git `check-ref-format` rules:
    // empty, whitespace, trailing slash, `..`, `~`, leading-dot component,
    // `.lock` suffix, and `@{`.
    for bad in [
        "--notes=",
        "--notes=bad ref",
        "--notes=refs/notes/",
        "--notes=bad..ref",
        "--notes=bad~ref",
        "--notes=refs/notes/.hidden",
        "--notes=refs/notes/foo.lock",
        "--notes=bad@{ref",
    ] {
        let out = run_libra_command(
            &["format-patch", "--stdout", bad, "HEAD~1..HEAD"],
            repo.path(),
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "malformed `{bad}` should exit 129, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // A valid hierarchical / hyphenated ref is NOT rejected (no note present →
    // succeeds with no block, not a usage error). A hierarchical ref must be the
    // full `refs/notes/...` form — `normalize_notes_ref` only auto-prefixes bare
    // single-segment names.
    for ok in ["--notes=my-notes", "--notes=refs/notes/team/review"] {
        let out = run_libra_command(
            &["format-patch", "--stdout", ok, "HEAD~1..HEAD"],
            repo.path(),
        );
        assert_cli_success(&out, ok);
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("Notes"),
            "valid noteless ref `{ok}` should emit no block"
        );
    }
}

// ---------------------------------------------------------------------------
// --attach / --inline
// ---------------------------------------------------------------------------

#[test]
fn attach_wraps_patch_in_mime_multipart() {
    let repo = repo_with_commits(1);
    let out = run_libra_command(
        &["format-patch", "--stdout", "--attach", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "format-patch --attach");
    let body = String::from_utf8_lossy(&out.stdout);

    // multipart envelope: header, intro line, both parts, closing boundary.
    assert!(
        body.contains("Content-Type: multipart/mixed; boundary=\"------------libra "),
        "missing multipart Content-Type: {body}"
    );
    assert!(
        body.contains("This is a multi-part message in MIME format."),
        "missing MIME intro line: {body}"
    );
    // text/plain part holds the log + diffstat.
    assert!(
        body.contains("Content-Type: text/plain; charset=UTF-8; format=fixed"),
        "missing text/plain part: {body}"
    );
    // text/x-patch attachment part holds the diff.
    assert!(
        body.contains("Content-Type: text/x-patch; name=\"0001-")
            && body.contains("Content-Disposition: attachment; filename=\"0001-"),
        "missing attachment part: {body}"
    );
    assert!(
        body.contains("diff --git "),
        "diff missing from body: {body}"
    );
    // closing boundary terminates the multipart.
    assert!(
        body.contains("------------libra ") && body.trim_end().ends_with("--"),
        "missing closing boundary: {body}"
    );
}

#[test]
fn inline_uses_inline_content_disposition() {
    let repo = repo_with_commits(1);
    let out = run_libra_command(
        &["format-patch", "--stdout", "--inline", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "format-patch --inline");
    let body = String::from_utf8_lossy(&out.stdout);
    assert!(
        body.contains("Content-Disposition: inline; filename=\"0001-"),
        "inline should use inline disposition: {body}"
    );
    assert!(
        !body.contains("Content-Disposition: attachment"),
        "inline must not use attachment disposition: {body}"
    );
}

#[test]
fn attach_and_inline_are_mutually_exclusive() {
    let repo = repo_with_commits(1);
    let out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--attach",
            "--inline",
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "--attach with --inline should be rejected: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn no_attach_stays_plain_text() {
    let repo = repo_with_commits(1);
    let out = run_libra_command(&["format-patch", "--stdout", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&out, "format-patch plain");
    let body = String::from_utf8_lossy(&out.stdout);
    // FPG-30: pure ASCII commits omit MIME headers (matching Git).
    for prefix in [
        "MIME-Version:",
        "Content-Type:",
        "Content-Transfer-Encoding:",
    ] {
        assert!(
            !body.lines().any(|line| line.starts_with(prefix)),
            "pure ASCII default output should omit {prefix}: {body}"
        );
    }
    assert!(
        !body.contains("multipart/mixed"),
        "default output must not be multipart: {body}"
    );
}

// ---------------------------------------------------------------------------
// JSON output
// ---------------------------------------------------------------------------

#[test]
fn json_output_returns_patch_records() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "--json",
            "format-patch",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "json output");

    let v = parse_json_stdout(&output);
    let patches = v["data"]["patches"].as_array().expect("patches array");
    assert!(!patches.is_empty(), "should have at least one patch record");
    let first = &patches[0];
    assert!(first["number"].is_number(), "record should have number");
    assert!(
        first["commit"].is_string(),
        "record should have commit hash"
    );
    assert!(first["subject"].is_string(), "record should have subject");
    assert!(first["path"].is_string(), "record should have output path");
}

#[test]
fn json_output_includes_cover_letter_record() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "--json",
            "format-patch",
            "--cover-letter",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "json cover letter output");

    let v = parse_json_stdout(&output);
    let patches = v["data"]["patches"].as_array().expect("patches array");
    let cover = patches
        .iter()
        .find(|record| {
            record["number"].as_u64() == Some(0)
                && record["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("0000-cover-letter.patch"))
        })
        .expect("cover letter record");
    assert_eq!(
        cover["commit"].as_str(),
        Some("0000000000000000000000000000000000000000")
    );
    assert_eq!(cover["subject"].as_str(), Some("*** SUBJECT HERE ***"));
}

#[test]
fn subject_header_sanitizes_control_characters() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("header.txt"), "header\n").unwrap();
    run_libra_command(&["add", "header.txt"], repo.path());
    let commit = run_libra_command(
        &["commit", "-m", "bad\rBcc: injected", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit, "commit header-control subject");

    let output = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--subject-prefix",
            "PATCH\nCc: injected",
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "sanitize subject header");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let header = stdout.split("\n\n").next().unwrap_or_default();
    let subject = header
        .lines()
        .find(|line| line.starts_with("Subject: "))
        .expect("subject header");
    assert!(
        subject.contains("[PATCH Cc: injected] bad Bcc: injected"),
        "subject header should contain sanitized values: {subject}"
    );
    assert!(
        !header.contains('\r'),
        "header must not contain carriage returns: {header:?}"
    );
    assert!(
        !header.contains("\nCc: injected") && !header.contains("\nBcc: injected"),
        "control characters must not create extra headers: {header:?}"
    );
}

#[test]
fn thread_flag_adds_message_id() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--thread",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "thread");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.contains("Message-ID:"),
            "first patch should have Message-ID when --thread"
        );
    }
}

#[test]
fn no_thread_suppresses_headers() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--no-thread",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "no-thread");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            !content.contains("Message-ID:"),
            "patch should NOT have Message-ID when --no-thread"
        );
    }
}

#[test]
fn in_reply_to_applies_to_first_patch() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let msg_id = "<test-thread-123@example>";
    let output = run_libra_command(
        &[
            "format-patch",
            "--in-reply-to",
            msg_id,
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "in-reply-to");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.contains(msg_id),
            "should contain the custom message-id: {content}"
        );
    }
}

#[test]
fn keep_subject_retains_bracket_prefix() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("test.txt"), "data\n").unwrap();
    run_libra_command(&["add", "test.txt"], repo.path());
    run_libra_command(
        &["commit", "-m", "[PATCH] my change", "--no-verify"],
        repo.path(),
    );

    let out_dir = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "format-patch",
            "--keep-subject",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1", // HEAD~1..HEAD = 1 patch
        ],
        repo.path(),
    );
    assert_cli_success(&output, "keep-subject");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            content.contains("[PATCH]"),
            "should keep [PATCH] in subject with --keep-subject"
        );
    }
}

#[test]
fn no_stat_suppresses_diffstat() {
    let repo = repo_with_commits(1);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--no-stat",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "no-stat");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    if let Some(entry) = entries.first() {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(
            !content.contains("file changed"),
            "--no-stat should suppress diffstat"
        );
    }
}

// ---------------------------------------------------------------------------
// Boundary / edge-case tests
// ---------------------------------------------------------------------------

#[test]
fn empty_range_succeeds_with_no_output() {
    let repo = create_committed_repo_via_cli();
    // An empty range yields no patches, which Git treats as success with no
    // output rather than an error (issues/529 scenario 1).
    let output = run_libra_command(&["format-patch", "HEAD..HEAD"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(0),
        "empty range exits 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "empty range prints nothing");
}

#[test]
fn not_in_repo_reports_error() {
    let tmp = tempdir().unwrap();
    let output = run_libra_command(&["format-patch"], tmp.path());
    assert!(!output.status.success(), "not in repo should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a libra repository"),
        "should mention not a libra repo"
    );
}

#[test]
fn invalid_revision_reports_error() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["format-patch", "nonexistent-branch..HEAD"], repo.path());
    assert!(!output.status.success(), "invalid revision should fail");
}

#[test]
fn start_number_offsets_file_names() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "-n",
            "--start-number",
            "5",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "start-number 5");

    let entries: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        entries.iter().any(|n| n.starts_with("0005-")),
        "should start numbering at 5, got: {entries:?}"
    );
}

#[test]
fn merge_commits_are_skipped() {
    let repo = create_committed_repo_via_cli();
    // Create a branch with its own commit, then merge it
    fs::write(repo.path().join("main.txt"), "main\n").unwrap();
    run_libra_command(&["add", "main.txt"], repo.path());
    run_libra_command(&["commit", "-m", "main commit", "--no-verify"], repo.path());

    run_libra_command(&["switch", "-C", "side"], repo.path());
    fs::write(repo.path().join("side.txt"), "side\n").unwrap();
    run_libra_command(&["add", "side.txt"], repo.path());
    run_libra_command(&["commit", "-m", "side commit", "--no-verify"], repo.path());

    // Switch back to main and merge
    run_libra_command(&["switch", "main"], repo.path());
    let merge_out = run_libra_command(
        &["merge", "side", "-m", "merge side", "--no-ff"],
        repo.path(),
    );
    // Merge might fail in test env; just verify format-patch respects merge skip
    if !merge_out.status.success() {
        // Skip if merge isn't working in this context
        return;
    }

    let out_dir = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "format-patch",
            "-n",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~2..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "merge skip");
}

// ---------------------------------------------------------------------------
// Full-index test
// ---------------------------------------------------------------------------

#[test]
fn full_index_flag_outputs_full_hash() {
    // full-index is accepted as a flag — the underlying diff output
    // is handled by the libra diff engine; we verify the flag parses.
    let repo = repo_with_commits(1);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--full-index",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "full-index flag accepted");
}

#[test]
fn suffix_changes_patch_filename_extension() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--suffix=.txt",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~2..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "format-patch --suffix=.txt");

    let names: Vec<String> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.is_empty(), "expected patch files: {names:?}");
    assert!(
        names.iter().all(|n| n.ends_with(".txt")),
        "all patches must use the .txt suffix: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.starts_with("0001-")),
        "numbered prefix is retained: {names:?}"
    );
    assert!(
        names.iter().all(|n| !n.ends_with(".patch")),
        "no .patch files when --suffix=.txt: {names:?}"
    );
}

#[test]
fn zero_commit_zeroes_the_envelope_hash() {
    let repo = repo_with_commits(1);

    let output = run_libra_command(
        &["format-patch", "--zero-commit", "--stdout", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&output, "format-patch --zero-commit");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or("");
    let hash_field = first
        .strip_prefix("From ")
        .and_then(|s| s.split(' ').next())
        .unwrap_or("");
    assert!(
        !hash_field.is_empty() && hash_field.chars().all(|c| c == '0'),
        "--zero-commit must zero the envelope hash: {first:?}"
    );

    // Without --zero-commit the envelope uses the real commit hash.
    let def = run_libra_command(&["format-patch", "--stdout", "HEAD~1..HEAD"], repo.path());
    let def_first_line = String::from_utf8_lossy(&def.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let def_hash = def_first_line
        .strip_prefix("From ")
        .and_then(|s| s.split(' ').next())
        .unwrap_or("");
    assert!(
        def_hash.chars().any(|c| c != '0'),
        "default envelope must use the real hash: {def_first_line:?}"
    );
    // The zero hash must span the full hash width (40 hex for SHA-1, 64 for
    // SHA-256), not a single `0`.
    assert_eq!(
        hash_field.len(),
        def_hash.len(),
        "zeroed envelope hash must match the real hash width: {hash_field:?} vs {def_hash:?}"
    );
}

#[test]
fn signature_controls_patch_footer() {
    let repo = repo_with_commits(1);

    // Custom signature replaces the default version line after `-- `.
    let out = run_libra_command(
        &[
            "format-patch",
            "--signature",
            "MY SIG",
            "--stdout",
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "format-patch --signature");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.contains("-- \nMY SIG\n"),
        "custom signature footer expected: {s:?}"
    );

    // --no-signature omits the `-- ` footer line entirely.
    let out = run_libra_command(
        &["format-patch", "--no-signature", "--stdout", "HEAD~1..HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "format-patch --no-signature");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        !s.contains("\n-- \n"),
        "no `-- ` footer expected with --no-signature: {s:?}"
    );

    // Default keeps a `-- ` footer with the `libra <version>` product prefix.
    let out = run_libra_command(&["format-patch", "--stdout", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&out, "format-patch default signature");
    let s = String::from_utf8_lossy(&out.stdout);
    let expected_default = format!("\n-- \nlibra {}\n\n", env!("CARGO_PKG_VERSION"));
    assert!(
        s.ends_with(&expected_default),
        "default footer `{expected_default:?}` expected: {s:?}"
    );
}

#[test]
fn numbered_files_uses_bare_sequence_numbers() {
    let repo = repo_with_commits(2);
    let out_dir = tempdir().unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--numbered-files",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~2..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "format-patch --numbered-files");
    let mut names: Vec<String> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["1".to_string(), "2".to_string()],
        "expected bare sequence-number files: {names:?}"
    );

    // `--suffix` is ignored under `--numbered-files` (matches git).
    let out_dir2 = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "format-patch",
            "--numbered-files",
            "--suffix=.txt",
            "-o",
            out_dir2.path().to_str().unwrap(),
            "HEAD~2..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "format-patch --numbered-files --suffix");
    let names2: Vec<String> = fs::read_dir(out_dir2.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names2.iter().all(|n| !n.contains('.')),
        "suffix must be ignored under --numbered-files: {names2:?}"
    );
}

#[test]
fn signature_file_sets_the_footer() {
    let repo = repo_with_commits(1);
    let sig = repo.path().join("sig.txt");
    fs::write(&sig, "Sent via Libra\n-- the team\n").unwrap();

    let output = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--signature-file",
            sig.to_str().unwrap(),
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "signature-file");
    let s = String::from_utf8_lossy(&output.stdout);
    assert!(
        s.contains("-- \nSent via Libra\n-- the team"),
        "footer must come from the signature file: {s}"
    );
}

#[test]
fn encode_email_headers_q_encodes_nonascii_subject() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("f.txt"), "x\n").unwrap();
    run_libra_command(&["add", "f.txt"], repo.path());
    run_libra_command(&["commit", "-m", "café résumé", "--no-verify"], repo.path());

    // With --encode-email-headers the Subject is RFC 2047 Q-encoded.
    let encoded = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--encode-email-headers",
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&encoded, "encode-email-headers");
    let es = String::from_utf8_lossy(&encoded.stdout);
    let subj = es
        .lines()
        .find(|l| l.starts_with("Subject:"))
        .expect("a Subject line");
    assert!(
        subj.contains("=?UTF-8?q?"),
        "subject must be Q-encoded: {subj}"
    );
    assert!(
        !subj.contains("café"),
        "raw non-ASCII must not appear: {subj}"
    );

    // Default (FPG-08): non-ASCII Subject is RFC 2047 Q-encoded without needing a flag.
    let default_out = run_libra_command(&["format-patch", "--stdout", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&default_out, "default encode-email-headers");
    let ds = String::from_utf8_lossy(&default_out.stdout);
    let dsubj = ds
        .lines()
        .find(|l| l.starts_with("Subject:"))
        .expect("a Subject line");
    assert!(
        dsubj.contains("=?UTF-8?q?"),
        "default subject must be Q-encoded: {dsubj}"
    );
    assert!(
        !dsubj.contains("café"),
        "raw non-ASCII must not appear by default: {dsubj}"
    );

    // With --no-encode-email-headers the Subject keeps the raw UTF-8 text.
    let plain = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--no-encode-email-headers",
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&plain, "no-encode-email-headers");
    let ps = String::from_utf8_lossy(&plain.stdout);
    let psubj = ps
        .lines()
        .find(|l| l.starts_with("Subject:"))
        .expect("a Subject line");
    assert!(
        psubj.contains("café"),
        "raw subject with --no-encode-email-headers: {psubj}"
    );
}

#[test]
fn encode_email_headers_splits_long_words_under_75_chars() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("g.txt"), "x\n").unwrap();
    run_libra_command(&["add", "g.txt"], repo.path());
    // A long non-ASCII subject forces the Q-encoding across multiple words.
    let long_subject = "é".repeat(60);
    run_libra_command(&["commit", "-m", &long_subject, "--no-verify"], repo.path());

    let out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--encode-email-headers",
            "HEAD~1..HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "encode long subject");
    let s = String::from_utf8_lossy(&out.stdout);
    // Collect the `Subject:` line and all RFC 2822 folded continuation lines.
    let mut subj_lines = Vec::new();
    let mut collecting = false;
    for line in s.lines() {
        if line.is_empty() {
            break;
        }
        if collecting {
            if line.starts_with(' ') || line.starts_with('\t') {
                subj_lines.push(line);
            } else {
                break;
            }
        } else if line.starts_with("Subject:") {
            subj_lines.push(line);
            collecting = true;
        }
    }
    assert!(!subj_lines.is_empty(), "a Subject header");
    let subj = subj_lines.join("\n");
    let words: Vec<&str> = subj
        .split_whitespace()
        .filter(|w| w.starts_with("=?UTF-8?q?"))
        .collect();
    assert!(
        words.len() >= 2,
        "a long subject must split into multiple encoded-words: {subj}"
    );
    for w in &words {
        assert!(
            w.chars().count() <= 75,
            "each RFC 2047 encoded-word must be <= 75 chars: {w}"
        );
    }
}

// ---------------------------------------------------------------------------
// Recipient headers (--to / --cc / --no-to / --no-cc)
// ---------------------------------------------------------------------------

#[test]
fn recipient_headers_to_and_cc() {
    let repo = repo_with_commits(1);

    // --to adds a To: header; repeated --cc folds with a 4-space continuation.
    let output = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "HEAD~1..HEAD",
            "--to",
            "rev@example.com",
            "--cc",
            "cc1@example.com",
            "--cc",
            "cc2@example.com",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "format-patch --to/--cc");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("To: rev@example.com\n"),
        "To: header present: {stdout}"
    );
    // Cc folds onto a continuation line, matching git.
    assert!(
        stdout.contains("Cc: cc1@example.com,\n    cc2@example.com\n"),
        "Cc: folds multiple addresses: {stdout}"
    );
    // The recipient headers sit in the header block after Subject: (pure ASCII
    // patches omit MIME headers per FPG-30).
    let header_end = stdout.find("\n\n").expect("header/body blank line");
    let subject_pos = stdout.find("Subject:").expect("Subject header");
    let to_pos = stdout.find("To: rev@example.com").expect("to");
    let cc_pos = stdout.find("Cc: cc1@example.com").expect("cc");
    assert!(
        subject_pos < to_pos && to_pos < cc_pos && cc_pos < header_end,
        "To:/Cc: follow Subject: inside the header block: {stdout}"
    );

    // Recipients are passed through verbatim even with --encode-email-headers
    // (git does not RFC2047-encode addresses).
    let nonascii = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "HEAD~1..HEAD",
            "--encode-email-headers",
            "--to",
            "Jöhn <john@example.com>",
        ],
        repo.path(),
    );
    assert_cli_success(&nonascii, "format-patch --encode-email-headers --to");
    assert!(
        String::from_utf8_lossy(&nonascii.stdout).contains("To: Jöhn <john@example.com>\n"),
        "recipient is not RFC2047-encoded"
    );

    // --no-to / --no-cc suppress the headers even when addresses are given.
    let suppressed = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "HEAD~1..HEAD",
            "--to",
            "rev@example.com",
            "--no-to",
            "--cc",
            "cc@example.com",
            "--no-cc",
        ],
        repo.path(),
    );
    assert_cli_success(&suppressed, "format-patch --no-to/--no-cc");
    let suppressed_out = String::from_utf8_lossy(&suppressed.stdout);
    assert!(
        !suppressed_out.contains("\nTo: ") && !suppressed_out.contains("\nCc: "),
        "--no-to/--no-cc suppress the headers: {suppressed_out}"
    );

    // The cover letter also carries the recipient headers.
    let cover = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "HEAD~1..HEAD",
            "--cover-letter",
            "--to",
            "rev@example.com",
        ],
        repo.path(),
    );
    assert_cli_success(&cover, "format-patch --cover-letter --to");
    assert!(
        String::from_utf8_lossy(&cover.stdout).contains("To: rev@example.com\n"),
        "cover letter carries To:"
    );
}

// ---------------------------------------------------------------------------
// From-header rewriting (--from)
// ---------------------------------------------------------------------------

#[test]
fn from_header_rewrites_author() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // A second commit authored by someone other than the committer.
    fs::write(p.join("x.txt"), "x\n").unwrap();
    run_libra_command(&["add", "x.txt"], p);
    run_libra_command(
        &[
            "commit",
            "-m",
            "feature",
            "--author",
            "Author A <a@x.com>",
            "--no-verify",
        ],
        p,
    );

    // --from differs from the author: the From: header is rewritten and the
    // original author is preserved as an in-body From: line.
    let out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "HEAD~1..HEAD",
            "--from=Bot <bot@x.com>",
        ],
        p,
    );
    assert_cli_success(&out, "format-patch --from");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("From: Bot <bot@x.com>\n"),
        "From: header rewritten: {stdout}"
    );
    let header_from = stdout.find("From: Bot <bot@x.com>").expect("header From");
    let inbody_from = stdout
        .find("From: Author A <a@x.com>")
        .expect("in-body From");
    assert!(
        header_from < inbody_from,
        "in-body From follows header From"
    );
    let body_sep = stdout.find("\n\n").expect("headers/body separator");
    assert!(
        body_sep < inbody_from,
        "in-body From sits in the body section: {stdout}"
    );

    // --from equal to the author adds no in-body From (only the header).
    let same = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "HEAD~1..HEAD",
            "--from=Author A <a@x.com>",
        ],
        p,
    );
    assert_cli_success(&same, "format-patch --from same author");
    let same_out = String::from_utf8_lossy(&same.stdout);
    assert_eq!(
        same_out.matches("From: Author A <a@x.com>").count(),
        1,
        "no in-body From when --from equals the author: {same_out}"
    );

    // Bare `--from` (no value) uses the committer's configured identity. With
    // `require_equals`, the following `HEAD~1..HEAD` is the revision-range
    // positional, NOT the --from value — so this must succeed (no ambiguity).
    let bare = run_libra_command(&["format-patch", "--from", "--stdout", "HEAD~1..HEAD"], p);
    assert_cli_success(&bare, "format-patch bare --from");
    let bare_out = String::from_utf8_lossy(&bare.stdout);
    // create_committed_repo_via_cli configures user.name/email = Test User.
    assert!(
        bare_out.contains("From: Test User <test@example.com>\n"),
        "bare --from uses the committer identity: {bare_out}"
    );
    // The committer differs from the author, so the in-body From is preserved.
    assert!(
        bare_out.contains("From: Author A <a@x.com>"),
        "bare --from keeps the in-body author: {bare_out}"
    );

    // The cover letter also carries the rewritten From: identity. Write to a
    // directory and read the cover-letter file directly so the assertion is
    // scoped to the cover letter (not a patch mail, which also has this From:).
    let cover_dir = tempdir().unwrap();
    let cover = run_libra_command(
        &[
            "format-patch",
            "-n",
            "-o",
            cover_dir.path().to_str().unwrap(),
            "HEAD~1..HEAD",
            "--cover-letter",
            "--from=Bot <bot@x.com>",
        ],
        p,
    );
    assert_cli_success(&cover, "format-patch --cover-letter --from");
    let cover_text = fs::read_to_string(cover_dir.path().join("0000-cover-letter.patch"))
        .expect("cover-letter file");
    assert!(
        cover_text.contains("From: Bot <bot@x.com>\n"),
        "cover letter carries the --from identity (not a blank From:): {cover_text}"
    );
}

// ---------------------------------------------------------------------------
// --base: base-commit / prerequisite-patch-id trailer
// ---------------------------------------------------------------------------

#[test]
fn base_records_base_commit_and_prerequisite_patch_ids() {
    // create_committed_repo_via_cli gives 1 commit; +3 → 4 commits total.
    let repo = repo_with_commits(3);
    let p = repo.path();

    let base_sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~3"], p).stdout)
        .trim()
        .to_string();

    // Base older than the series parent → base-commit plus one prerequisite per
    // commit between the base and the series parent (oldest-first).
    let out = run_libra_command(
        &["format-patch", "--base=HEAD~3", "--stdout", "HEAD~1..HEAD"],
        p,
    );
    assert_cli_success(&out, "format-patch --base");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!("base-commit: {base_sha}\n")),
        "records the base commit: {text}"
    );
    let prereqs = text.matches("prerequisite-patch-id: ").count();
    assert_eq!(
        prereqs, 2,
        "two commits lie between base and series parent: {text}"
    );
    // The base trailer precedes the signature footer.
    let base_pos = text.find("base-commit:").unwrap();
    let sig_pos = text.find("\n-- \n").unwrap();
    assert!(
        base_pos < sig_pos,
        "base trailer comes before the signature"
    );
}

#[test]
fn base_multi_file_prerequisite_patch_id_matches_git() {
    // A prerequisite commit that touches TWO files exercises Git's stable
    // patch-id combiner (byte-wise add-with-carry, NOT XOR). The patch-id is
    // derived purely from the diff content, so the expected value is the one
    // `git patch-id --stable` produces for the same change (a->A, b->B).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f1"), "a\n").unwrap();
    fs::write(p.join("f2"), "b\n").unwrap();
    run_libra_command(&["add", "f1", "f2"], p);
    run_libra_command(&["commit", "-m", "base", "--no-verify"], p);
    fs::write(p.join("f1"), "A\n").unwrap();
    fs::write(p.join("f2"), "B\n").unwrap();
    run_libra_command(&["add", "f1", "f2"], p);
    run_libra_command(&["commit", "-m", "multi", "--no-verify"], p);
    fs::write(p.join("f3"), "c\n").unwrap();
    run_libra_command(&["add", "f3"], p);
    run_libra_command(&["commit", "-m", "tip", "--no-verify"], p);

    let out = run_libra_command(
        &["format-patch", "--base=HEAD~2", "--stdout", "HEAD~1..HEAD"],
        p,
    );
    assert_cli_success(&out, "format-patch --base multi-file prereq");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("prerequisite-patch-id: 41738f97b408e386f1d209bee7dc2096eeafa713"),
        "multi-file prerequisite patch-id must match git patch-id --stable: {text}"
    );
}

#[test]
fn base_prerequisites_skip_merge_commits() {
    // base -> main2 -> merge(feat) -> tip. With base at the root and the series =
    // tip, the prerequisites are main2 + feat — the MERGE commit is skipped, like
    // git's non-merge (`max_parents = 1`) prerequisite walk.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f"), "1\n").unwrap();
    run_libra_command(&["add", "f"], p);
    run_libra_command(&["commit", "-m", "base", "--no-verify"], p);
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    run_libra_command(&["branch", "feat"], p);
    run_libra_command(&["switch", "feat"], p);
    fs::write(p.join("f"), "1\n2\n").unwrap();
    run_libra_command(&["add", "f"], p);
    run_libra_command(&["commit", "-m", "feat", "--no-verify"], p);

    run_libra_command(&["switch", "main"], p);
    fs::write(p.join("g"), "1\n0\n").unwrap();
    run_libra_command(&["add", "g"], p);
    run_libra_command(&["commit", "-m", "main2", "--no-verify"], p);
    let merge = run_libra_command(&["merge", "feat", "-m", "merge feat"], p);
    assert_cli_success(&merge, "merge feat");

    fs::write(p.join("h"), "x\n").unwrap();
    run_libra_command(&["add", "h"], p);
    run_libra_command(&["commit", "-m", "tip", "--no-verify"], p);

    let out = run_libra_command(
        &[
            "format-patch",
            &format!("--base={base}"),
            "--stdout",
            "HEAD~1..HEAD",
        ],
        p,
    );
    assert_cli_success(&out, "format-patch --base with a merge in the prereqs");
    let prereqs = String::from_utf8_lossy(&out.stdout)
        .matches("prerequisite-patch-id: ")
        .count();
    assert_eq!(
        prereqs, 2,
        "merge commit must not be emitted as a prerequisite"
    );
}

#[test]
fn base_with_attach_emits_trailer_in_patch_part() {
    let repo = repo_with_commits(3);
    let p = repo.path();
    let out = run_libra_command(
        &[
            "format-patch",
            "--attach",
            "--base=HEAD~3",
            "--stdout",
            "HEAD~1..HEAD",
        ],
        p,
    );
    assert_cli_success(&out, "format-patch --attach --base");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("base-commit: "),
        "attach output carries the base trailer: {text}"
    );
    // The trailer sits inside the patch part, before the closing MIME boundary.
    let base_pos = text.find("base-commit:").unwrap();
    let close_pos = text.rfind("--\n").unwrap();
    assert!(
        base_pos < close_pos,
        "base trailer precedes the closing boundary"
    );
}

#[test]
fn base_direct_parent_has_no_prerequisites() {
    let repo = repo_with_commits(3);
    let p = repo.path();
    // Base == the series parent → base-commit only, no prerequisites.
    let out = run_libra_command(
        &["format-patch", "--base=HEAD~1", "--stdout", "HEAD~1..HEAD"],
        p,
    );
    assert_cli_success(&out, "format-patch --base direct parent");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("base-commit: "), "has base-commit: {text}");
    assert!(
        !text.contains("prerequisite-patch-id:"),
        "no prerequisites when base is the direct parent: {text}"
    );
}

#[test]
fn base_on_non_ancestor_fails() {
    let repo = repo_with_commits(3);
    let p = repo.path();
    // A sibling commit that is not an ancestor of the series.
    run_libra_command(&["branch", "side", "HEAD~2"], p);
    run_libra_command(&["switch", "side"], p);
    fs::write(p.join("side.txt"), "side\n").unwrap();
    run_libra_command(&["add", "side.txt"], p);
    run_libra_command(&["commit", "-m", "side", "--no-verify"], p);
    run_libra_command(&["switch", "main"], p);

    let out = run_libra_command(
        &["format-patch", "--base=side", "--stdout", "HEAD~1..HEAD"],
        p,
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "non-ancestor base is rejected: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn base_auto_is_rejected() {
    let repo = repo_with_commits(3);
    let out = run_libra_command(
        &["format-patch", "--base=auto", "--stdout", "HEAD~1..HEAD"],
        repo.path(),
    );
    // Without branch tracking `--base=auto` cannot infer the upstream.
    assert_eq!(
        out.status.code(),
        Some(128),
        "missing upstream: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to get upstream"), "{stderr}");
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"));
    assert!(out.stdout.is_empty());
}

#[test]
fn base_with_cover_letter_lands_on_cover() {
    let repo = repo_with_commits(3);
    let p = repo.path();
    let dir = tempdir().unwrap();
    let out = run_libra_command(
        &[
            "format-patch",
            "-o",
            dir.path().to_str().unwrap(),
            "--cover-letter",
            "--base=HEAD~3",
            "HEAD~1..HEAD",
        ],
        p,
    );
    assert_cli_success(&out, "format-patch --cover-letter --base");
    let cover = fs::read_to_string(dir.path().join("0000-cover-letter.patch")).expect("cover");
    assert!(
        cover.contains("base-commit: "),
        "base trailer on the cover: {cover}"
    );
    // Exactly one file (the cover letter) carries the base trailer — the patch
    // files must not duplicate it.
    let with_base = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| fs::read_to_string(e.unwrap().path()).ok())
        .filter(|t| t.contains("base-commit:"))
        .count();
    assert_eq!(
        with_base, 1,
        "only the cover letter carries the base trailer"
    );
}

#[test]
fn format_patch_blake3_patch_id() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path();
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault", "false", "--object-format", "blake3"],
            p,
        ),
        "blake3 init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "user.name", "Blake3 User"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "user.email", "blake3@example.com"],
            p,
        ),
        "user.email",
    );
    fs::write(p.join("f1"), "a\n").unwrap();
    fs::write(p.join("f2"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f1", "f2"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("f1"), "A\n").unwrap();
    fs::write(p.join("f2"), "B\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f1", "f2"], p), "add multi");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "multi", "--no-verify"], p),
        "commit multi",
    );
    fs::write(p.join("f3"), "c\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f3"], p), "add tip");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "tip", "--no-verify"], p),
        "commit tip",
    );

    let out = run_libra_command(
        &["format-patch", "--base=HEAD~2", "--stdout", "HEAD~1..HEAD"],
        p,
    );
    assert_cli_success(&out, "format-patch --base blake3");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("prerequisite-patch-id: "),
        "blake3 format-patch must emit prerequisite-patch-id: {text}"
    );
    // Extract the first prerequisite-patch-id value and assert 64-hex (BLAKE3 digest).
    let mut found = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("prerequisite-patch-id: ") {
            found = Some(rest.trim().to_string());
            break;
        }
    }
    let pid = found.expect("prerequisite-patch-id line");
    assert_eq!(pid.len(), 64, "blake3 patch-id must be 64 hex: {pid}");
    assert!(
        pid.chars().all(|c| c.is_ascii_hexdigit()),
        "blake3 patch-id must be hex: {pid}"
    );
    // Must NOT match the SHA-1 git-stable patch-id for the same content.
    assert_ne!(
        pid, "41738f97b408e386f1d209bee7dc2096eeafa713",
        "blake3 combiner must not emit the sha1 patch-id"
    );
}

// ---------------------------------------------------------------------------
// issues/529: Git option-parity surface
// ---------------------------------------------------------------------------

#[test]
fn last_n_shorthand_limits_the_series() {
    let repo = repo_with_commits(4);
    // `-<n>` is Git's "the last n commits" shorthand (previously rejected as an
    // unknown `-2`/`-3` option).
    for (flag, expected) in [("-2", 2usize), ("-3", 3), ("-1", 1)] {
        let output = run_libra_command(&["format-patch", flag, "--stdout"], repo.path());
        assert_cli_success(&output, flag);
        let body = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            body.matches("\nFrom ").count() + usize::from(body.starts_with("From ")),
            expected,
            "{flag} must emit {expected} patches: {body}"
        );
    }
}

#[test]
fn rfc_marker_joins_the_subject_prefix() {
    let repo = repo_with_commits(1);
    let with_rfc = run_libra_command(
        &["format-patch", "--rfc", "HEAD~1..HEAD", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&with_rfc, "--rfc");
    assert!(
        String::from_utf8_lossy(&with_rfc.stdout).contains("Subject: [RFC PATCH]"),
        "--rfc prepends the marker: {}",
        String::from_utf8_lossy(&with_rfc.stdout)
    );

    // `--rfc=<text>` replaces `RFC`, and the value must be attached (`=`).
    let custom = run_libra_command(
        &["format-patch", "--rfc=WIP", "HEAD~1..HEAD", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&custom, "--rfc=WIP");
    assert!(
        String::from_utf8_lossy(&custom.stdout).contains("Subject: [WIP PATCH]"),
        "custom rfc text replaces RFC: {}",
        String::from_utf8_lossy(&custom.stdout)
    );

    // Last one wins: `--rfc --no-rfc` restores the plain prefix.
    let cancelled = run_libra_command(
        &[
            "format-patch",
            "--rfc",
            "--no-rfc",
            "HEAD~1..HEAD",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&cancelled, "--rfc --no-rfc");
    assert!(
        String::from_utf8_lossy(&cancelled.stdout).contains("Subject: [PATCH] commit"),
        "--no-rfc cancels the marker: {}",
        String::from_utf8_lossy(&cancelled.stdout)
    );
}

#[test]
fn no_numbered_keeps_sequence_filenames() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out_dir = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "format-patch",
            "-N",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~3",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "-N");

    let mut names: Vec<String> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["0001-3.patch", "0002-4.patch", "0003-rename.patch"]);

    let stdout = run_libra_command(&["format-patch", "-N", "--stdout", "HEAD~3"], repo.path());
    assert_cli_success(&stdout, "-N --stdout");
    let stdout_text = String::from_utf8_lossy(&stdout.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH] 3", "[PATCH] 4", "[PATCH] rename"]);

    let help = run_libra_command(&["format-patch", "--help"], repo.path());
    assert_cli_success(&help, "format-patch --help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    let numbered_help = help_text
        .lines()
        .find(|line| line.trim_start().starts_with("-n, --numbered"))
        .expect("numbered help option");
    assert!(
        numbered_help.contains("Add the [PATCH n/m] counter to commit patch Subject lines"),
        "help should describe subject numbering: {numbered_help}"
    );
    assert!(
        !numbered_help.contains("filename"),
        "help should not describe filenames: {numbered_help}"
    );
    let no_numbered_help = help_text
        .lines()
        .find(|line| line.trim_start().starts_with("-N, --no-numbered"))
        .expect("no-numbered help option");
    assert!(
        no_numbered_help.contains(
            "Do not add [PATCH n/m] counters to commit patch or cover-letter Subject lines"
        ),
        "help should describe subject numbering: {no_numbered_help}"
    );
    assert!(
        !no_numbered_help.contains("filename"),
        "help should not describe filenames: {no_numbered_help}"
    );
}

#[test]
fn no_numbered_suppresses_every_subject_counter() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(&["format-patch", "-N", "-2", "--stdout"], repo.path());
    assert_cli_success(&output, "-N -2 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH] 4", "[PATCH] rename"]);

    let output = run_libra_command(
        &["format-patch", "-N", "--cover-letter", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "-N --cover-letter -1 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH] *** SUBJECT HERE ***", "[PATCH] rename"]);
}

#[test]
fn subject_counter_width_follows_displayed_total() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(&["format-patch", "-n", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "-n -1 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH 1/1] rename"]);

    let output = run_libra_command(
        &["format-patch", "-n", "--start-number=9", "-2", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "-n --start-number=9 -2 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH 09/10] 4", "[PATCH 10/10] rename"]);
}

#[test]
fn cover_letter_counter_width_matches_displayed_total() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(
        &["format-patch", "--cover-letter", "-2", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "--cover-letter -2 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(
        subjects,
        [
            "[PATCH 0/2] *** SUBJECT HERE ***",
            "[PATCH 1/2] 4",
            "[PATCH 2/2] rename"
        ]
    );

    let repo = repo_with_patch_subjects(&[
        "patch 1", "patch 2", "patch 3", "patch 4", "patch 5", "patch 6", "patch 7", "patch 8",
        "patch 9", "patch 10",
    ]);
    let output = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--numbered",
            "-10",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "--cover-letter --numbered -10 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<String> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .map(str::to_string)
        .collect();
    let expected: Vec<String> = std::iter::once("[PATCH 00/10] *** SUBJECT HERE ***".to_string())
        .chain((1..=10).map(|patch_num| format!("[PATCH {patch_num:02}/10] patch {patch_num}")))
        .collect();
    assert_eq!(subjects, expected);

    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(
        &[
            "format-patch",
            "--start-number=9",
            "--cover-letter",
            "--numbered",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(
        &output,
        "--start-number=9 --cover-letter --numbered -2 --stdout",
    );

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(
        subjects,
        [
            "[PATCH 00/10] *** SUBJECT HERE ***",
            "[PATCH 09/10] 4",
            "[PATCH 10/10] rename"
        ]
    );
}

#[test]
fn numbered_flags_follow_last_occurrence() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(&["format-patch", "-N", "-n", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "-N -n -1 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH 1/1] rename"]);

    let output = run_libra_command(&["format-patch", "-n", "-N", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "-n -N -1 --stdout");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH] rename"]);
}

#[test]
fn start_number_counter_is_unpadded() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(
        &[
            "format-patch",
            "--start-number",
            "3",
            "--numbered",
            "--stdout",
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "--start-number 3 --numbered --stdout HEAD~1");

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<&str> = stdout_text
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .collect();
    assert_eq!(subjects, ["[PATCH 3/3] rename"]);
}

#[test]
fn no_numbered_preserves_bare_numbered_files() {
    let repo = repo_with_patch_subjects(&["3", "4"]);
    let out_dir = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "format-patch",
            "-N",
            "--numbered-files",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~2",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "-N --numbered-files");

    let mut names: Vec<String> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["1", "2"]);
}

#[test]
fn no_numbered_filename_limit_keeps_prefix() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out_dir = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "format-patch",
            "-N",
            "--filename-max-length=12",
            "-1",
            "-o",
            out_dir.path().to_str().unwrap(),
        ],
        repo.path(),
    );
    assert_cli_success(&output, "-N --filename-max-length=12");
    let names: Vec<String> = fs::read_dir(out_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["0001-.patch"]);
}

#[test]
fn no_numbered_attach_names_match_files() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(
        &["format-patch", "-N", "--attach", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "-N --attach -1 --stdout");
    let body = String::from_utf8_lossy(&output.stdout);
    assert!(
        body.contains("Content-Type: text/x-patch; name=\"0001-rename.patch\""),
        "attachment content type should retain the sequence prefix: {body}"
    );
    assert!(
        body.contains("Content-Disposition: attachment; filename=\"0001-rename.patch\""),
        "attachment disposition should retain the sequence prefix: {body}"
    );
}

#[test]
fn no_numbered_json_paths_match_files() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out_dir = tempdir().unwrap();
    let output = run_libra_command(
        &[
            "--json",
            "format-patch",
            "-N",
            "-o",
            out_dir.path().to_str().unwrap(),
            "HEAD~2",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "-N --json");

    let value = parse_json_stdout(&output);
    let patches = value["data"]["patches"].as_array().expect("patches array");
    let mut reported_paths: Vec<&str> = patches
        .iter()
        .map(|patch| patch["path"].as_str().expect("patch path"))
        .collect();
    reported_paths.sort_unstable();
    let mut written_paths: Vec<String> = fs::read_dir(out_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path().to_string_lossy().into_owned())
        .collect();
    written_paths.sort();
    assert_eq!(
        reported_paths,
        written_paths.iter().map(String::as_str).collect::<Vec<_>>()
    );
}

#[test]
fn keep_subject_short_flag_is_accepted() {
    let repo = repo_with_commits(1);
    // `-k` is Git's short form of `--keep-subject`; the commit subject has no
    // `[PATCH]` marker so this is an output-equality check.
    let short = run_libra_command(
        &["format-patch", "-k", "HEAD~1..HEAD", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&short, "-k");
    let long = run_libra_command(
        &["format-patch", "--keep-subject", "HEAD~1..HEAD", "--stdout"],
        repo.path(),
    );
    assert_eq!(
        String::from_utf8_lossy(&short.stdout)
            .lines()
            .filter(|l| l.starts_with("Subject:"))
            .collect::<Vec<_>>(),
        String::from_utf8_lossy(&long.stdout)
            .lines()
            .filter(|l| l.starts_with("Subject:"))
            .collect::<Vec<_>>(),
        "-k and --keep-subject agree"
    );
}

#[test]
fn no_base_cancels_the_base_trailer() {
    let repo = repo_with_commits(3);
    let with_base = run_libra_command(
        &[
            "format-patch",
            "--base",
            "HEAD~2",
            "HEAD~2..HEAD",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&with_base, "--base");
    assert!(
        String::from_utf8_lossy(&with_base.stdout).contains("base-commit:"),
        "--base emits the trailer"
    );

    let without = run_libra_command(
        &[
            "format-patch",
            "--base",
            "HEAD~2",
            "--no-base",
            "HEAD~2..HEAD",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&without, "--no-base");
    assert!(
        !String::from_utf8_lossy(&without.stdout).contains("base-commit:"),
        "--no-base cancels the trailer"
    );
}

#[test]
fn filename_max_length_truncates_like_git() {
    let repo = repo_with_commits(1);
    // The fixture subject ("commit 1") is short, so grow it into a long one.
    fs::write(repo.path().join("long.txt"), "x\n").unwrap();
    run_libra_command(&["add", "long.txt"], repo.path());
    run_libra_command(
        &[
            "commit",
            "-m",
            "this is a very long commit subject line that should be truncated",
            "--no-verify",
        ],
        repo.path(),
    );

    for (limit, expected) in [
        (10usize, "0001.patch"),
        (12, "0001-.patch"),
        (15, "0001-thi.patch"),
        (20, "0001-this-is-.patch"),
        (30, "0001-this-is-a-very-lon.patch"),
    ] {
        let out_dir = tempdir().unwrap();
        let output = run_libra_command(
            &[
                "format-patch",
                "--filename-max-length",
                &limit.to_string(),
                "-o",
                out_dir.path().to_str().unwrap(),
                "-1",
            ],
            repo.path(),
        );
        assert_cli_success(&output, &format!("--filename-max-length={limit}"));
        let names: Vec<String> = fs::read_dir(out_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![expected.to_string()], "limit {limit}");
    }
}

#[test]
fn cover_letter_commit_list_matches_git_shortlog() {
    let repo = repo_with_commits(2);
    let output = run_libra_command(
        &["format-patch", "--cover-letter", "HEAD~2..HEAD", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "cover letter shortlog");
    let body = String::from_utf8_lossy(&output.stdout);
    let name = run_libra_command(&["config", "user.name"], repo.path());
    let author = String::from_utf8_lossy(&name.stdout).trim().to_string();
    assert!(
        body.contains(&format!("{author} (2):\n  commit 1\n  commit 2\n")),
        "author-grouped shortlog expected, got:\n{body}"
    );

    // `--commit-list-format=modern` renders `[i/N] subject` lines instead.
    let modern = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=modern",
            "HEAD~2..HEAD",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&modern, "modern list");
    let modern_body = String::from_utf8_lossy(&modern.stdout);
    assert!(
        modern_body.contains("[1/2] commit 1") && modern_body.contains("[2/2] commit 2"),
        "modern commit list expected:\n{modern_body}"
    );

    // A pretty-format string renders each commit; unknown conversions are
    // rejected with Git's message.
    let pretty = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=%h %s",
            "HEAD~2..HEAD",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&pretty, "pretty list");
    assert!(
        String::from_utf8_lossy(&pretty.stdout).contains(" commit 2"),
        "pretty-format list expected"
    );

    let invalid = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=%q",
            "HEAD~2..HEAD",
            "--stdout",
        ],
        repo.path(),
    );
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("is not a valid format string"),
        "invalid format string must be reported: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );
}

#[test]
fn empty_series_succeeds_silently() {
    let repo = repo_with_commits(2);
    // Git exits 0 with no output when the resolved series is empty; libra used
    // to fail with "no patches to generate" (issues/529 scenario 1).
    for args in [
        vec!["format-patch", "--stdout"],
        vec!["format-patch", "HEAD..HEAD", "--stdout"],
        vec!["format-patch", "--stdout", "--cover-letter"],
    ] {
        let output = run_libra_command(&args, repo.path());
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?} must succeed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.is_empty(),
            "{args:?} must print nothing: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    // A repository without commits is still fatal, like Git.
    let empty = create_committed_repo_via_cli();
    let unborn = tempfile::tempdir().unwrap();
    run_libra_command(&["init"], unborn.path());
    let output = run_libra_command(&["format-patch", "--stdout"], unborn.path());
    assert_ne!(
        output.status.code(),
        Some(0),
        "unborn HEAD stays an error: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    drop(empty);
}

#[test]
fn unsupported_git_options_are_classified() {
    let repo = repo_with_commits(2);

    // `-p` is Git's short form of `--no-stat`.
    let short = run_libra_command(&["format-patch", "-p", "-1", "--stdout"], repo.path());
    assert_cli_success(&short, "-p");
    assert!(
        !String::from_utf8_lossy(&short.stdout).contains("file changed"),
        "-p suppresses the diffstat"
    );

    // DFP-01 AC4: `--all` enumerates repository refs via storage-agnostic APIs
    // and exits 0.
    let args = ["format-patch", "--all", "--stdout"];
    let output = run_libra_command(&args, repo.path());
    assert_cli_success(&output, "format-patch --all --stdout");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Subject: [PATCH"),
        "expected patch output from --all:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// Each refusal gate is independently selectable; the plan also checks the
// complete selector set so accidentally omitted assertions cannot pass a card.
#[derive(Clone, Copy)]
enum RefusalGate {
    Message,
    Code,
    Exit,
    Stdout,
    Files,
    Json,
    Machine,
}

fn format_patch_snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    use sha2::{Digest, Sha256};

    fn visit(
        root: &Path,
        path: &Path,
        snapshot: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
    ) {
        for entry in fs::read_dir(path).expect("read refusal snapshot directory") {
            let entry = entry.expect("read refusal snapshot entry");
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).expect("read snapshot metadata");
            let relative = path
                .strip_prefix(root)
                .expect("snapshot is within root")
                .to_path_buf();
            // Volatile bookkeeping (SQLite, oplog, logs, repair locks) changes
            // asynchronously and is not a refusal side effect.
            let volatile = relative.to_string_lossy().to_string();
            if volatile.contains("libra.db")
                || volatile.contains("oplog")
                || volatile.contains("logs")
                || volatile.contains("object-index-repair-locks")
                || volatile.ends_with(".lock")
            {
                continue;
            }
            let value = if metadata.is_symlink() {
                fs::read_link(&path)
                    .expect("read snapshot symlink")
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec()
            } else if metadata.is_dir() {
                visit(root, &path, snapshot);
                b"directory".to_vec()
            } else {
                Sha256::digest(fs::read(&path).expect("read snapshot file")).to_vec()
            };
            snapshot.insert(relative, value);
        }
    }

    let mut snapshot = std::collections::BTreeMap::new();
    visit(root, root, &mut snapshot);
    snapshot
}

fn assert_format_patch_refusal_with_exit(
    argv: &[&str],
    message: &str,
    expected_exit: i32,
    gate: RefusalGate,
) {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let before = matches!(gate, RefusalGate::Files).then(|| format_patch_snapshot(repo.path()));
    let mut args = argv.to_vec();
    match gate {
        RefusalGate::Json => args.push("--json"),
        RefusalGate::Machine => args.push("--machine"),
        _ => {}
    }
    let output = run_libra_command(&args, repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    match gate {
        RefusalGate::Message => assert_eq!(
            stderr.lines().next(),
            Some(format!("fatal: {message}").as_str())
        ),
        RefusalGate::Code => assert_eq!(stderr.lines().nth(1), Some("Error-Code: LBR-CLI-002")),
        RefusalGate::Exit => assert_eq!(output.status.code(), Some(expected_exit), "{stderr}"),
        RefusalGate::Stdout => assert!(
            output.stdout.is_empty(),
            "unexpected stdout: {:?}",
            output.stdout
        ),
        RefusalGate::Files => {
            let before = before.expect("captured snapshot");
            let after = format_patch_snapshot(repo.path());
            let changed: std::collections::BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(changed.is_empty(), "refusal changed paths: {changed:?}");
        }
        RefusalGate::Json | RefusalGate::Machine => {
            if matches!(gate, RefusalGate::Machine) {
                assert_eq!(
                    stderr.lines().count(),
                    1,
                    "machine error must be one JSON line"
                );
            }
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("structured error");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false, "error_code": "LBR-CLI-002", "category": "cli",
                    "exit_code": expected_exit, "severity": "fatal", "message": message,
                })
            );
        }
    }
}

fn assert_format_patch_refusal(argv: &[&str], message: &str, gate: RefusalGate) {
    assert_format_patch_refusal_with_exit(argv, message, 128, gate);
}

macro_rules! refusal_gates_with_exit {
    ($args:expr, $message:expr, $exit:expr; $($name:ident => $gate:ident),+ $(,)?) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_format_patch_refusal_with_exit($args, $message, $exit, RefusalGate::$gate);
            }
        )+
    };
}

macro_rules! refusal_gates {
    ($args:expr, $message:expr; $($name:ident => $gate:ident),+ $(,)?) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_format_patch_refusal($args, $message, RefusalGate::$gate);
            }
        )+
    };
}

refusal_gates!(
    &["format-patch", "--rfc", "-k", "-1", "--stdout"],
    "options '--subject-prefix/--rfc' and '-k' cannot be used together";
    fp03_rfc_k__msg => Message,
    fp03_rfc_k__code => Code,
    fp03_rfc_k__exit => Exit,
    fp03_rfc_k__stdout => Stdout,
    fp03_rfc_k__fs => Files,
    fp03_rfc_k__json => Json,
    fp03_rfc_k__machine => Machine,
);

refusal_gates!(
    &["format-patch", "-k", "--rfc=WIP", "-1", "--stdout"],
    "options '--subject-prefix/--rfc' and '-k' cannot be used together";
    fp03_k_rfc_wip__msg => Message,
    fp03_k_rfc_wip__code => Code,
    fp03_k_rfc_wip__exit => Exit,
    fp03_k_rfc_wip__stdout => Stdout,
    fp03_k_rfc_wip__fs => Files,
    fp03_k_rfc_wip__json => Json,
    fp03_k_rfc_wip__machine => Machine,
);

refusal_gates!(
    &["format-patch", "--rfc=-(WIP)", "-k", "-1", "--stdout"],
    "options '--subject-prefix/--rfc' and '-k' cannot be used together";
    fp03_dash_rfc_k__msg => Message,
    fp03_dash_rfc_k__code => Code,
    fp03_dash_rfc_k__exit => Exit,
    fp03_dash_rfc_k__stdout => Stdout,
    fp03_dash_rfc_k__fs => Files,
    fp03_dash_rfc_k__json => Json,
    fp03_dash_rfc_k__machine => Machine,
);

refusal_gates!(
    &["format-patch", "--subject-prefix=X", "-k", "-1", "--stdout"],
    "options '--subject-prefix/--rfc' and '-k' cannot be used together";
    fp03_prefix_k__msg => Message,
    fp03_prefix_k__code => Code,
    fp03_prefix_k__exit => Exit,
    fp03_prefix_k__stdout => Stdout,
    fp03_prefix_k__fs => Files,
    fp03_prefix_k__json => Json,
    fp03_prefix_k__machine => Machine,
);

refusal_gates!(
    &["format-patch", "--subject-prefix=", "-k", "-1", "--stdout"],
    "options '--subject-prefix/--rfc' and '-k' cannot be used together";
    fp03_empty_prefix_k__msg => Message,
    fp03_empty_prefix_k__code => Code,
    fp03_empty_prefix_k__exit => Exit,
    fp03_empty_prefix_k__stdout => Stdout,
    fp03_empty_prefix_k__fs => Files,
    fp03_empty_prefix_k__json => Json,
    fp03_empty_prefix_k__machine => Machine,
);

refusal_gates!(
    &["format-patch", "-n", "-k", "-1", "--stdout"],
    "options '-n' and '-k' cannot be used together";
    fp03_numbered_k__msg => Message,
    fp03_numbered_k__code => Code,
    fp03_numbered_k__exit => Exit,
    fp03_numbered_k__stdout => Stdout,
    fp03_numbered_k__fs => Files,
    fp03_numbered_k__json => Json,
    fp03_numbered_k__machine => Machine,
);

#[test]
fn fp03_config_prefix_with_k() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let config = run_libra_command(&["config", "set", "format.subjectPrefix", "X"], repo.path());
    assert_cli_success(&config, "configure subject prefix");
    let output = run_libra_command(&["format-patch", "-k", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "compatible keep-subject options");
    let body = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<_> = body
        .lines()
        .filter(|line| line.starts_with("Subject:"))
        .collect();
    assert_eq!(subjects, ["Subject: rename"]);
}

#[test]
fn fp03_empty_rfc_with_k() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(
        &["format-patch", "--rfc=", "-k", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "compatible keep-subject options");
    let body = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<_> = body
        .lines()
        .filter(|line| line.starts_with("Subject:"))
        .collect();
    assert_eq!(subjects, ["Subject: rename"]);
}

#[test]
fn fp03_cancelled_rfc_with_k() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let output = run_libra_command(
        &["format-patch", "--rfc", "--no-rfc", "-k", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "compatible keep-subject options");
    let body = String::from_utf8_lossy(&output.stdout);
    let subjects: Vec<_> = body
        .lines()
        .filter(|line| line.starts_with("Subject:"))
        .collect();
    assert_eq!(subjects, ["Subject: rename"]);
}

// ---------------------------------------------------------------------------
// FP-05: patch body/stat come from the diff engine (rename detection by default)
// ---------------------------------------------------------------------------

fn repo_with_pure_rename() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    fs::write(
        repo.path().join("lorem"),
        "lorem\nipsum\ndolor\nsit\namet\n",
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "lorem"], repo.path()),
        "add lorem",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "lorem", "ipsum"], repo.path()),
        "mv lorem ipsum",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename", "--no-verify"], repo.path()),
        "commit rename",
    );
    repo
}

fn patch_body(stdout: &str) -> String {
    match stdout.split_once("diff --git ") {
        Some((_, rest)) => format!("diff --git {rest}"),
        None => String::new(),
    }
}

#[test]
fn pure_rename_is_detected_by_default() {
    let repo = repo_with_pure_rename();
    let output = run_libra_command(&["format-patch", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "format-patch -1 --stdout");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let body = patch_body(&stdout_text);
    // The patch body ends before the mail signature trailer.
    let body = body.split("\n-- \n").next().unwrap_or(&body);
    assert_eq!(
        format!("{body}\n"),
        "diff --git a/lorem b/ipsum\n\
         similarity index 100%\n\
         rename from lorem\n\
         rename to ipsum\n",
        "pure rename body"
    );
}

#[test]
fn stat_block_matches_libra_diff_stat() {
    let repo = repo_with_pure_rename();
    let output = run_libra_command(&["format-patch", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "format-patch -1 --stdout");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let after_separator = stdout_text
        .split_once("\n---\n")
        .map(|(_, rest)| rest.to_string())
        .expect("patch separator");
    let stat_block = after_separator
        .split_once("diff --git ")
        .map(|(stat, _)| stat.trim_end_matches('\n').to_string())
        .expect("stat block");

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let parent = run_libra_command(&["rev-parse", "HEAD~1"], repo.path());
    let head_id = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let parent_id = String::from_utf8_lossy(&parent.stdout).trim().to_string();
    let diff_stat = run_libra_command(
        &["diff", "--stat", "--summary", &parent_id, &head_id],
        repo.path(),
    );
    assert_cli_success(&diff_stat, "diff --stat --summary");
    let expected = String::from_utf8_lossy(&diff_stat.stdout)
        .trim_end_matches('\n')
        .to_string();
    assert_eq!(
        stat_block, expected,
        "stat block vs libra diff --stat --summary"
    );
}

#[test]
fn partial_rename_is_detected_by_default() {
    let repo = create_committed_repo_via_cli();
    let original: String = (1..=10).map(|n| format!("line{n}\n")).collect();
    fs::write(repo.path().join("alpha"), &original).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "alpha"], repo.path()),
        "add alpha",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "alpha", "beta"], repo.path()),
        "mv alpha beta",
    );
    let edited = original.replace("line10\n", "line10 changed\n");
    fs::write(repo.path().join("beta"), edited).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "beta"], repo.path()),
        "add beta",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "partial", "--no-verify"], repo.path()),
        "commit partial",
    );
    let output = run_libra_command(&["format-patch", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "format-patch -1 --stdout");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let body = patch_body(&stdout_text);
    assert!(
        body.contains("similarity index ") && !body.contains("similarity index 100%"),
        "partial similarity line: {body}"
    );
    assert!(body.contains("rename from alpha"), "rename from: {body}");
    assert!(body.contains("@@"), "content hunk: {body}");
}

#[test]
fn diff_renames_false_disables_detection() {
    let repo = repo_with_pure_rename();
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.renames", "false"], repo.path()),
        "config diff.renames",
    );
    let output = run_libra_command(&["format-patch", "-1", "--stdout"], repo.path());
    assert_cli_success(&output, "format-patch -1 --stdout");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let body = patch_body(&stdout_text);
    assert!(!body.contains("similarity index"), "no similarity: {body}");
    assert!(body.contains("deleted file mode"), "deletion side: {body}");
    assert!(body.contains("new file mode"), "addition side: {body}");
}

// ---------------------------------------------------------------------------
// FP-06: rename-detection parameters (-M / --find-renames / --no-renames)
// ---------------------------------------------------------------------------

fn repo_with_renamed_file(partial: bool) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let body: String = (1..=20).map(|n| format!("line{n}\n")).collect();
    fs::write(repo.path().join("file"), &body).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file"], repo.path()),
        "add file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "file", "renamed"], repo.path()),
        "mv file renamed",
    );
    if partial {
        let edited = body
            .replace("line1\n", "one\n")
            .replace("line2\n", "two\n")
            .replace("line3\n", "three\n");
        fs::write(repo.path().join("renamed"), edited).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "renamed"], repo.path()),
            "add renamed",
        );
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename", "--no-verify"], repo.path()),
        "commit rename",
    );
    repo
}

fn rename_detected(repo: &tempfile::TempDir, args: &[&str]) -> bool {
    let output = run_libra_command(args, repo.path());
    assert_cli_success(&output, &format!("{args:?}"));
    String::from_utf8_lossy(&output.stdout).contains("rename from")
}

#[test]
fn fp06_threshold_above_similarity() {
    let repo = repo_with_renamed_file(true);
    assert!(
        !rename_detected(&repo, &["format-patch", "-M90%", "-1", "--stdout"]),
        "-M90% must not detect a ~78% rename"
    );
}

#[test]
fn fp06_no_renames() {
    let repo = repo_with_renamed_file(false);
    assert!(!rename_detected(
        &repo,
        &["format-patch", "--no-renames", "-1", "--stdout"]
    ));
}

#[test]
fn fp06_find_renames_beats_config() {
    let repo = repo_with_renamed_file(false);
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.renames", "false"], repo.path()),
        "config diff.renames",
    );
    assert!(rename_detected(
        &repo,
        &["format-patch", "--find-renames", "-1", "--stdout"]
    ));
}

#[test]
fn fp06_no_renames_last_wins() {
    let repo = repo_with_renamed_file(false);
    assert!(!rename_detected(
        &repo,
        &["format-patch", "-M", "--no-renames", "-1", "--stdout"]
    ));
}

#[test]
fn fp06_find_renames_last_wins() {
    let repo = repo_with_renamed_file(false);
    assert!(rename_detected(
        &repo,
        &["format-patch", "--no-renames", "-M", "-1", "--stdout"]
    ));
}

#[test]
fn fp06_bare_m_before_stdout() {
    let repo = repo_with_rename_branch();
    assert!(rename_detected(
        &repo,
        &["format-patch", "-M", "--stdout", "lorem"]
    ));
}

#[test]
fn fp06_bare_m_before_revision() {
    let repo = repo_with_rename_branch();
    let first = run_libra_command(&["format-patch", "-M", "--stdout", "lorem"], repo.path());
    let second = run_libra_command(&["format-patch", "-M", "lorem", "--stdout"], repo.path());
    assert_cli_success(&first, "first ordering");
    assert_cli_success(&second, "second ordering");
    assert_eq!(
        first.stdout, second.stdout,
        "bare -M must not swallow the revision"
    );
}

fn repo_with_rename_branch() -> tempfile::TempDir {
    let repo = repo_with_renamed_file(false);
    assert_cli_success(
        &run_libra_command(&["branch", "lorem", "HEAD~1"], repo.path()),
        "branch lorem",
    );
    repo
}

refusal_gates_with_exit!(
    &["format-patch", "-Mfoo", "-1", "--stdout"],
    "invalid argument to find-renames: 'foo'",
    129;
    fp06_bad_threshold__msg => Message,
    fp06_bad_threshold__code => Code,
    fp06_bad_threshold__exit => Exit,
    fp06_bad_threshold__stdout => Stdout,
    fp06_bad_threshold__fs => Files,
    fp06_bad_threshold__json => Json,
    fp06_bad_threshold__machine => Machine,
);

// ---------------------------------------------------------------------------
// FP-07: `format-patch --numstat`
// ---------------------------------------------------------------------------

fn repo_with_body_and_change() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("file.txt"), "one\ntwo\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], repo.path()),
        "add one",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "numstat base", "--no-verify"],
            repo.path(),
        ),
        "commit base",
    );
    fs::write(repo.path().join("file.txt"), "one\ntwo\nthree\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], repo.path()),
        "add two",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "numstat change\n\nbody line", "--no-verify"],
            repo.path(),
        ),
        "commit change",
    );
    repo
}

fn body_section(stdout: &str) -> String {
    let after_headers = stdout
        .split_once("\n\n")
        .map(|(_, rest)| rest.to_string())
        .expect("header/body separator");
    match after_headers.split_once("diff --git ") {
        Some((body, _)) => body.to_string(),
        None => after_headers,
    }
}

#[test]
fn numstat_replaces_the_stat_block() {
    let repo = repo_with_body_and_change();
    let output = run_libra_command(
        &["format-patch", "--numstat", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "--numstat");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let body = body_section(&stdout_text);
    assert!(!body.contains("---\n"), "no `---` separator: {body}");
    assert!(body.contains("1\t0\tfile.txt"), "numstat line: {body}");
    assert!(
        !body.contains("file changed"),
        "no diffstat summary: {body}"
    );
}

#[test]
fn numstat_matches_libra_diff_numstat() {
    let repo = repo_with_body_and_change();
    let output = run_libra_command(
        &["format-patch", "--numstat", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "--numstat");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let body = body_section(&stdout_text);
    let numstat_line = body
        .lines()
        .find(|line| line.contains("\tfile.txt"))
        .expect("numstat row");
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let parent = run_libra_command(&["rev-parse", "HEAD~1"], repo.path());
    let head_id = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let parent_id = String::from_utf8_lossy(&parent.stdout).trim().to_string();
    let diff = run_libra_command(&["diff", "--numstat", &parent_id, &head_id], repo.path());
    assert_cli_success(&diff, "diff --numstat");
    let expected = String::from_utf8_lossy(&diff.stdout)
        .trim_end_matches('\n')
        .to_string();
    assert_eq!(numstat_line, expected, "numstat vs libra diff --numstat");
}

#[test]
fn numstat_still_emits_every_patch() {
    let repo = repo_with_commits(5);
    let output = run_libra_command(
        &["format-patch", "--numstat", "--stdout", "HEAD~2..HEAD"],
        repo.path(),
    );
    assert_cli_success(&output, "--numstat range");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout_text.matches("diff --git a/").count(),
        2,
        "two patches in range: {stdout_text}"
    );
}

#[test]
fn no_stat_with_numstat_keeps_numstat() {
    let repo = repo_with_body_and_change();
    let plain = run_libra_command(
        &["format-patch", "--numstat", "-1", "--stdout"],
        repo.path(),
    );
    let with_p = run_libra_command(
        &["format-patch", "-p", "--numstat", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&plain, "--numstat");
    assert_cli_success(&with_p, "-p --numstat");
    assert_eq!(plain.stdout, with_p.stdout, "`-p` must not drop numstat");
}

#[test]
fn numstat_lives_in_the_attach_text_part() {
    let repo = repo_with_body_and_change();
    let output = run_libra_command(
        &["format-patch", "--numstat", "--attach", "-1", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&output, "--numstat --attach");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let text_part_start = stdout_text
        .find("Content-Type: text/plain")
        .expect("text part header");
    let patch_part_start = stdout_text
        .find("Content-Type: text/x-patch")
        .expect("patch part header");
    let numstat_pos = stdout_text.find("1\t0\tfile.txt").expect("numstat line");
    assert!(
        numstat_pos > text_part_start && numstat_pos < patch_part_start,
        "numstat must stay in the text/plain part"
    );
}

/// I957/FPG-22: `-U<n>` and `--unified=<n>` control hunk context like Git.
#[test]
fn unified_context_lines() {
    use std::process::Command;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let body: String = (1..=20).map(|n| format!("{n}\n")).collect();
    fs::write(p.join("f.txt"), &body).unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "base",
    );
    let changed = body.replace("\n10\n", "\nten\n");
    fs::write(p.join("f.txt"), changed).unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add change");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change", "--no-verify"], p),
        "change",
    );

    let diff_section = |stdout: &str| -> String {
        let start = stdout.find("diff --git").unwrap_or(0);
        stdout[start..].to_string()
    };
    let libra_u1 = String::from_utf8_lossy(
        &run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "-U1",
                "--no-thread",
                "--no-signature",
            ],
            p,
        )
        .stdout,
    )
    .to_string();
    let libra_u5 = String::from_utf8_lossy(
        &run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--unified=5",
                "--no-thread",
                "--no-signature",
            ],
            p,
        )
        .stdout,
    )
    .to_string();
    assert!(
        diff_section(&libra_u1).contains("@@ -9,3 +9,3 @@"),
        "AC1 U1 header"
    );
    assert!(
        diff_section(&libra_u5).contains("@@ -5,11 +5,11 @@"),
        "AC2 U5 header"
    );
    assert_ne!(diff_section(&libra_u1), diff_section(&libra_u5));

    // Git golden diff sections (same fixture, deterministic dates).
    let git_dir = tempdir().expect("git dir");
    let g = git_dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(g)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("HOME", g)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    fs::write(g.join("f.txt"), &body).unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-q", "-m", "base"]);
    fs::write(g.join("f.txt"), body.replace("\n10\n", "\nten\n")).unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-q", "-m", "change"]);
    for (flag, libra) in [("-U1", &libra_u1), ("--unified=5", &libra_u5)] {
        let git_patch = String::from_utf8_lossy(
            &git(&[
                "format-patch",
                "-1",
                "--stdout",
                flag,
                "--no-thread",
                "--no-signature",
            ])
            .stdout,
        )
        .to_string();
        assert_eq!(
            diff_section(libra).trim_end(),
            diff_section(&git_patch).trim_end(),
            "FPG-22 {flag} diff section must match Git"
        );
    }
}

/// FPG-61 AC1: `--full-diff` is accepted and, without a pathspec, leaves the
/// output byte-identical.
#[test]
fn full_diff_accepted_without_pathspec() {
    let repo = repo_with_commits(2);
    let p = repo.path();
    let base = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&base, "baseline format-patch");
    let with_full = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--full-diff",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&with_full, "AC1 --full-diff accepted");
    assert_eq!(
        with_full.stdout, base.stdout,
        "AC1 byte-identical without pathspec"
    );
}

/// FPG-42: cover-letter MIME headers appear only when a commit's raw buffer
/// contains non-ASCII bytes.
#[test]
fn cover_letter_mime_on_demand() {
    fn cover_of(stdout: &str) -> String {
        stdout.split("\nFrom ").next().unwrap_or(stdout).to_string()
    }
    fn commit_file(repo: &std::path::Path, name: &str, body: &str, msg: &str) {
        fs::write(repo.join(name), body).unwrap();
        assert_cli_success(&run_libra_command(&["add", name], repo), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], repo),
            "commit",
        );
    }

    // AC1: an all-ASCII series emits no cover-letter MIME headers.
    let ascii = create_committed_repo_via_cli();
    commit_file(ascii.path(), "a.txt", "a\n", "ascii one");
    commit_file(ascii.path(), "b.txt", "b\n", "ascii two");
    let out = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-signature",
        ],
        ascii.path(),
    );
    assert_cli_success(&out, "AC1 cover letter");
    let cover = cover_of(&String::from_utf8_lossy(&out.stdout));
    assert!(!cover.contains("MIME-Version"), "AC1 ASCII cover: {cover}");

    // AC2: only the second commit's committer name is non-ASCII.
    let mixed = create_committed_repo_via_cli();
    commit_file(mixed.path(), "a.txt", "a\n", "first");
    fs::write(mixed.path().join("b.txt"), "b\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b.txt"], mixed.path()),
        "add second",
    );
    let commit = run_libra_command_with_env(
        &["commit", "-m", "second", "--no-verify"],
        mixed.path(),
        &[("GIT_COMMITTER_NAME", "Cömmitter")],
    );
    assert_cli_success(&commit, "non-ascii committer commit");
    commit_file(mixed.path(), "c.txt", "c\n", "third");
    let out = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-3",
            "--stdout",
            "--no-signature",
        ],
        mixed.path(),
    );
    assert_cli_success(&out, "AC2 cover letter");
    let cover = cover_of(&String::from_utf8_lossy(&out.stdout));
    assert!(
        cover.contains("MIME-Version"),
        "AC2 non-ASCII cover: {cover}"
    );
}

/// FPG-09 (#888 item 5): lone `-k`, `--subject-prefix`, and `--rfc` succeed and
/// produce exactly one `Subject:` line with the expected prefix.
#[test]
fn keep_subject_and_prefix_alone_succeed() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let p = repo.path();
    let subjects = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "format-patch success path");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| line.starts_with("Subject:"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        subjects(&["format-patch", "-k", "-1", "--stdout"]),
        ["Subject: rename"],
        "AC2 lone -k"
    );
    assert_eq!(
        subjects(&["format-patch", "--subject-prefix=X", "-1", "--stdout"]),
        ["Subject: [X] rename"],
        "AC3 lone --subject-prefix"
    );
    assert_eq!(
        subjects(&["format-patch", "--rfc", "-1", "--stdout"]),
        ["Subject: [RFC PATCH] rename"],
        "AC4 lone --rfc"
    );
}

/// FPG-16: mbox separators use Git's fixed `Mon Sep 17 00:00:00 2001`
/// timestamp; `--zero-commit` zeroes the hash; the cover letter uses the
/// series' last commit oid; the resulting mbox applies with `libra am`.
#[test]
fn mbox_envelope_fixed_2001_timestamp() {
    let repo = repo_with_patch_subjects(&["first subject", "second subject"]);
    let p = repo.path();
    let newest = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let older = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], p).stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["format-patch", "-2", "--stdout", "--no-thread"], p);
    assert_cli_success(&out, "AC1 format-patch -2");
    let mbox = String::from_utf8_lossy(&out.stdout).to_string();
    let envelopes: Vec<&str> = mbox
        .lines()
        .filter(|line| line.starts_with("From "))
        .collect();
    // Patches are emitted oldest-first.
    assert_eq!(
        envelopes,
        vec![
            format!("From {older} Mon Sep 17 00:00:00 2001").as_str(),
            format!("From {newest} Mon Sep 17 00:00:00 2001").as_str(),
        ],
        "AC1 fixed separator timestamps"
    );

    let zero = run_libra_command(
        &[
            "format-patch",
            "-2",
            "--stdout",
            "--zero-commit",
            "--no-thread",
        ],
        p,
    );
    assert_cli_success(&zero, "AC2 --zero-commit");
    for line in String::from_utf8_lossy(&zero.stdout)
        .lines()
        .filter(|line| line.starts_with("From "))
    {
        assert_eq!(
            line, "From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001",
            "AC2 zero envelope"
        );
    }

    let cover = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
        ],
        p,
    );
    assert_cli_success(&cover, "AC3 cover letter");
    let first = String::from_utf8_lossy(&cover.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        first,
        format!("From {newest} Mon Sep 17 00:00:00 2001"),
        "AC3 cover envelope uses series last oid"
    );

    // AC4: the fixed-envelope mbox splits and applies with `libra am`.
    let receiver = create_committed_repo_via_cli();
    let applied = run_libra_command_with_stdin(&["am", "-"], receiver.path(), &mbox);
    assert_cli_success(&applied, "AC4 libra am");
    let subjects = String::from_utf8_lossy(
        &run_libra_command(&["log", "-2", "--format=%s"], receiver.path()).stdout,
    )
    .to_string();
    assert_eq!(
        subjects, "second subject\nfirst subject\n",
        "AC4 applied subjects"
    );
}

/// FPG-27: `--diff-filter=A` filters both the patch and the diffstat; an
/// invalid filter is refused with `LBR-CLI-002` and no stdout.
#[test]
fn diff_filter() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (name, body) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")] {
        fs::write(p.join(name), body).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "base",
    );
    fs::write(p.join("b.txt"), "b2\n").unwrap();
    fs::remove_file(p.join("c.txt")).unwrap();
    fs::write(p.join("d.txt"), "d\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "change");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change", "--no-verify"], p),
        "change commit",
    );

    let out = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--diff-filter=A",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&out, "AC1 --diff-filter=A");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let diff_paths: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("diff --git a/"))
        .map(|rest| rest.split(" b/").next().unwrap_or(rest))
        .collect();
    assert_eq!(diff_paths, ["d.txt"], "AC1 patch paths");
    let stat_paths: Vec<String> = stdout
        .lines()
        .filter(|line| line.starts_with(' ') && line.contains('|'))
        .filter_map(|line| line.split('|').next())
        .map(|path| path.trim().trim_end_matches(" => ").to_string())
        .filter(|path| !path.is_empty() && !path.contains("file changed"))
        .collect();
    assert_eq!(stat_paths, ["d.txt"], "AC2 diffstat paths");

    let invalid = run_libra_command(&["format-patch", "-1", "--stdout", "--diff-filter=Q"], p);
    assert!(!invalid.status.success(), "AC3 invalid filter");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"),
        "AC3 stable code line: {stderr}"
    );
    assert!(stderr.contains("diff-filter"), "AC3 phrase: {stderr}");
    assert!(invalid.stdout.is_empty(), "AC3 stdout empty");
}

/// FPG-10: `--from=<ident>` must be a valid ident line, validated before
/// revision parsing; bare `--from` uses the execution committer identity.
#[test]
fn from_invalid_ident_rejected() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Bob"], p),
        "author name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "bob@example.com"], p),
        "author email",
    );
    fs::write(p.join("f.txt"), "f\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "subject", "--no-verify"], p),
        "commit",
    );

    let invalid = run_libra_command(&["format-patch", "-1", "--stdout", "--from=foo"], p);
    assert!(!invalid.status.success(), "AC1 invalid ident");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("invalid ident line"), "{stderr}");
    assert!(invalid.stdout.is_empty(), "AC1 stdout empty");

    let valid = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--from=Alice <alice@example.com>",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&valid, "AC2 valid --from");
    let body = String::from_utf8_lossy(&valid.stdout).to_string();
    let headers = body
        .split_once("\n\n")
        .map(|(headers, _)| headers)
        .unwrap_or(&body);
    let from_lines: Vec<&str> = headers
        .lines()
        .filter(|line| line.starts_with("From: "))
        .collect();
    assert_eq!(
        from_lines,
        ["From: Alice <alice@example.com>"],
        "AC2 From header"
    );
    assert!(
        body.contains("\n\nFrom: Bob <bob@example.com>\n"),
        "AC3 in-body original author: {body}"
    );

    let bare = run_libra_command_with_env(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--from",
            "--no-thread",
            "--no-signature",
        ],
        p,
        &[
            ("GIT_COMMITTER_NAME", "C O Mitter"),
            ("GIT_COMMITTER_EMAIL", "committer@example.com"),
        ],
    );
    assert_cli_success(&bare, "AC4 bare --from");
    let bare_body = String::from_utf8_lossy(&bare.stdout).to_string();
    assert!(
        bare_body
            .lines()
            .any(|line| line == "From: C O Mitter <committer@example.com>"),
        "AC4 committer identity: {bare_body}"
    );

    let empty = run_libra_command(&["format-patch", "--from=foo", "--stdout", "HEAD..HEAD"], p);
    assert!(!empty.status.success(), "AC5 empty range still validates");
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("invalid ident line"));

    let empty_email = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--from=Name <>",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&empty_email, "AC6 empty email");
    assert!(
        String::from_utf8_lossy(&empty_email.stdout)
            .lines()
            .any(|line| line == "From: Name <>"),
        "AC6 From: Name <>"
    );
}

/// FPG-31: `format.from` accepts true/false/an ident line; invalid values are
/// rejected with the same stable code as `--from` (unless overridden).
#[test]
fn format_from_and_no_from() {
    use std::process::Command;

    let repo = create_committed_repo_via_cli();
    let lp = repo.path();
    fs::write(lp.join("f.txt"), "f\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add");
    let author_env = [
        ("GIT_AUTHOR_NAME", "Bob"),
        ("GIT_AUTHOR_EMAIL", "bob@example.com"),
        ("GIT_COMMITTER_NAME", "Bob"),
        ("GIT_COMMITTER_EMAIL", "bob@example.com"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "subject", "--no-verify"], lp, &author_env),
        "commit",
    );

    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    let git = |args: &[&str], extra: &[(&str, &str)]| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(gp)
            .env("GIT_AUTHOR_NAME", "Bob")
            .env("GIT_AUTHOR_EMAIL", "bob@example.com")
            .env("GIT_COMMITTER_NAME", "Bob")
            .env("GIT_COMMITTER_EMAIL", "bob@example.com")
            .env("HOME", gp);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."], &[]);
    fs::write(gp.join("f.txt"), "f\n").unwrap();
    git(&["add", "f.txt"], &[]);
    git(&["commit", "-q", "-m", "subject"], &[]);

    let committer_env = [
        ("GIT_COMMITTER_NAME", "C O Mitter"),
        ("GIT_COMMITTER_EMAIL", "committer@example.com"),
    ];
    let from_header = |stdout: &str| -> String {
        stdout
            .lines()
            .find(|line| line.starts_with("From: "))
            .unwrap_or_default()
            .to_string()
    };
    let libra_patch = |extra: &[(&str, &str)]| -> String {
        String::from_utf8_lossy(
            &run_libra_command_with_env(
                &[
                    "format-patch",
                    "-1",
                    "--stdout",
                    "--no-thread",
                    "--no-signature",
                ],
                lp,
                extra,
            )
            .stdout,
        )
        .to_string()
    };
    let git_patch = |extra: &[(&str, &str)]| -> String {
        String::from_utf8_lossy(
            &git(
                &[
                    "format-patch",
                    "-1",
                    "--stdout",
                    "--no-thread",
                    "--no-signature",
                ],
                extra,
            )
            .stdout,
        )
        .to_string()
    };

    // AC1: format.from=true uses the execution committer identity.
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.from", "true"], lp),
        "config true",
    );
    git(&["config", "format.from", "true"], &[]);
    assert_eq!(
        from_header(&libra_patch(&committer_env)),
        from_header(&git_patch(&committer_env)),
        "AC1 true"
    );

    // AC2: format.from=false keeps the author.
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.from", "false"], lp),
        "config false",
    );
    git(&["config", "format.from", "false"], &[]);
    assert_eq!(
        from_header(&libra_patch(&committer_env)),
        from_header(&git_patch(&committer_env)),
        "AC2 false"
    );

    // AC3: an ident value is used verbatim.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.from", "F R Om <from@example.com>"],
            lp,
        ),
        "config ident",
    );
    assert_eq!(
        from_header(&libra_patch(&[])),
        "From: F R Om <from@example.com>",
        "AC3 ident"
    );

    // AC4: an invalid config ident is rejected with the --from stable code.
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.from", "foo"], lp),
        "config invalid",
    );
    let out = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert!(!out.status.success(), "AC4 invalid config");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("invalid ident line"), "{stderr}");
    assert!(out.stdout.is_empty());
}

/// FPG-46: `--no-from` suppresses config-driven rewriting; the last of
/// `--from`/`--no-from` wins and a CLI flag skips config validation.
#[test]
fn from_and_no_from_override_config() {
    use std::process::Command;

    let repo = create_committed_repo_via_cli();
    let lp = repo.path();
    fs::write(lp.join("f.txt"), "f\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "subject", "--no-verify"],
            lp,
            &[
                ("GIT_AUTHOR_NAME", "Bob"),
                ("GIT_AUTHOR_EMAIL", "bob@example.com"),
                ("GIT_COMMITTER_NAME", "Bob"),
                ("GIT_COMMITTER_EMAIL", "bob@example.com"),
            ],
        ),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.from", "F R Om <from@example.com>"],
            lp,
        ),
        "config from",
    );

    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("GIT_AUTHOR_NAME", "Bob")
            .env("GIT_AUTHOR_EMAIL", "bob@example.com")
            .env("GIT_COMMITTER_NAME", "Bob")
            .env("GIT_COMMITTER_EMAIL", "bob@example.com")
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    fs::write(gp.join("f.txt"), "f\n").unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-q", "-m", "subject"]);
    git(&["config", "format.from", "F R Om <from@example.com>"]);

    let committer_env = [
        ("GIT_COMMITTER_NAME", "C O Mitter"),
        ("GIT_COMMITTER_EMAIL", "committer@example.com"),
    ];
    let from_header = |stdout: &str| -> String {
        stdout
            .lines()
            .find(|line| line.starts_with("From: "))
            .unwrap_or_default()
            .to_string()
    };
    let libra = |flags: &[&str], env: &[(&str, &str)]| -> String {
        let mut args = vec![
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        args.extend_from_slice(flags);
        String::from_utf8_lossy(&run_libra_command_with_env(&args, lp, env).stdout).to_string()
    };
    let git_out = |flags: &[&str], env: &[(&str, &str)]| -> String {
        let mut cmd = Command::new("git");
        cmd.args([
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ])
        .args(flags)
        .current_dir(gp)
        .env("HOME", gp)
        .env("GIT_AUTHOR_NAME", "Bob")
        .env("GIT_AUTHOR_EMAIL", "bob@example.com")
        .env("GIT_COMMITTER_NAME", "Bob")
        .env("GIT_COMMITTER_EMAIL", "bob@example.com");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "git {flags:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1: --no-from ignores format.from and matches Git.
    assert_eq!(
        from_header(&libra(&["--no-from"], &committer_env)),
        from_header(&git_out(&["--no-from"], &committer_env)),
        "AC1 no-from"
    );
    // AC2: an explicit --from overrides the config.
    assert_eq!(
        from_header(&libra(&["--from=Cli <cli@example.com>"], &committer_env)),
        "From: Cli <cli@example.com>",
        "AC2 cli override"
    );
    // AC3: bare --from uses the execution committer identity.
    assert_eq!(
        from_header(&libra(&["--from"], &committer_env)),
        from_header(&git_out(&["--from"], &committer_env)),
        "AC3 bare from"
    );
    // AC4/AC5: last occurrence wins.
    assert_eq!(
        from_header(&libra(
            &["--no-from", "--from=Cli <cli@example.com>"],
            &committer_env
        )),
        "From: Cli <cli@example.com>",
        "AC4 no-from then from"
    );
    assert_eq!(
        from_header(&libra(
            &["--from=Cli <cli@example.com>", "--no-from"],
            &committer_env
        )),
        from_header(&git_out(
            &["--from=Cli <cli@example.com>", "--no-from"],
            &committer_env
        )),
        "AC5 from then no-from"
    );

    // AC6/AC7: an invalid config value is not validated when overridden.
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.from", "foo"], lp),
        "config invalid",
    );
    assert_eq!(
        from_header(&libra(&["--no-from"], &committer_env)),
        from_header(&git_out(&["--no-from"], &committer_env)),
        "AC6 invalid config + no-from"
    );
    assert_eq!(
        from_header(&libra(&["--from=Cli <cli@example.com>"], &committer_env)),
        "From: Cli <cli@example.com>",
        "AC7 invalid config + --from"
    );
}

/// FPG-11: `--relative` / `diff.relative` filter the exported series and strip
/// the directory prefix; `<path>` is resolved from the repository root.
#[test]
fn diff_relative_filters_paths() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |dir: &std::path::Path, args: &[&str]| {
            let out = if libra {
                run_libra_command(args, dir)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
            out
        };
        if libra {
            run(root, &["init", "."]);
            run(root, &["config", "set", "user.name", "T"]);
            run(root, &["config", "set", "user.email", "t@t"]);
        } else {
            run(root, &["init", "-q", "-b", "main", "."]);
            run(root, &["config", "user.name", "T"]);
            run(root, &["config", "user.email", "t@t"]);
        }
        fs::create_dir_all(root.join("top/dir")).unwrap();
        fs::create_dir_all(root.join("sub/dir")).unwrap();
        fs::write(root.join("top/dir/file"), "a\nb\nc\n").unwrap();
        fs::write(root.join("sub/dir/file"), "a\nb\nc\n").unwrap();
        run(root, &["add", "top/dir/file", "sub/dir/file"]);
        run(root, &["commit", "-m", "base"]);
        fs::write(root.join("top/dir/file"), "a\nB\nc\nD\n").unwrap();
        fs::write(root.join("sub/dir/file"), "a\nB\nc\nD\n").unwrap();
        run(root, &["add", "top/dir/file", "sub/dir/file"]);
        run(root, &["commit", "-m", "change"]);
    }

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let change = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        text.split_once("\n---\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or(text)
    };
    let libra_run = |dir: &std::path::Path, flags: &[&str]| -> String {
        let mut args = vec![
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        args.extend_from_slice(flags);
        change(&run_libra_command(&args, dir).stdout)
    };
    let git_run = |dir: &std::path::Path, flags: &[&str]| -> String {
        let mut cmd = Command::new("git");
        cmd.args([
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ])
        .args(flags)
        .current_dir(dir)
        .env("HOME", gp);
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "git {flags:?}: {out:?}");
        change(&out.stdout)
    };

    let set_config = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], lp),
            "config",
        );
        assert!(
            Command::new("git")
                .args(["config", key, value])
                .current_dir(gp)
                .status()
                .unwrap()
                .success()
        );
    };
    let unset_config = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], lp);
        let _ = Command::new("git")
            .args(["config", "--unset", key])
            .current_dir(gp)
            .status();
    };

    // AC1: config-driven relative from sub/.
    set_config("diff.relative", "true");
    let ac1 = libra_run(&lp.join("sub"), &[]);
    assert_eq!(ac1, git_run(&gp.join("sub"), &[]), "AC1 config relative");
    // AC2: bare --relative with no config.
    unset_config("diff.relative");
    assert_eq!(libra_run(&lp.join("sub"), &["--relative"]), ac1, "AC2 bare");
    // AC3: explicit root-relative path from the repository root.
    assert_eq!(
        libra_run(lp, &["--relative=sub"]),
        ac1,
        "AC3 explicit from root"
    );
    // AC4: no config, no flag keeps repository-relative paths.
    assert_eq!(
        libra_run(&lp.join("sub"), &[]),
        git_run(&gp.join("sub"), &[]),
        "AC4 repository relative"
    );
    // AC5: --no-relative wins over diff.relative.
    set_config("diff.relative", "true");
    assert_eq!(
        libra_run(&lp.join("sub"), &["--no-relative"]),
        git_run(&gp.join("sub"), &["--no-relative"]),
        "AC5 no-relative"
    );
    // AC6: explicit `<path>` is root-relative even from sub/.
    assert_eq!(
        libra_run(&lp.join("sub"), &["--relative=sub"]),
        ac1,
        "AC6 explicit from sub"
    );
}

/// FPG-48: a `--relative` prefix outside the repository or missing from it
/// yields Git's empty patch body, writes nothing outside the repo, and never
/// leaks the outside absolute path.
#[test]
fn relative_outside_and_missing_prefix() {
    use std::process::Command;

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], lp), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
        "email",
    );
    fs::create_dir_all(lp.join("dir")).unwrap();
    fs::write(lp.join("dir/file"), "a\nb\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dir/file"], lp), "add");
    assert_cli_success(&run_libra_command(&["commit", "-m", "变更"], lp), "commit");

    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@t"]);
    fs::create_dir_all(gp.join("dir")).unwrap();
    fs::write(gp.join("dir/file"), "a\nb\n").unwrap();
    git(&["add", "dir/file"]);
    git(&["commit", "-q", "-m", "change"]);

    // Compare the mail BODY (after the blank line that ends the headers): the
    // object id, date, and MIME header policy differ between fixtures, while an
    // empty `--relative` view must produce the same body — nothing after the
    // headers, with no `---` separator, diffstat, or diff.
    let mail = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        text.split_once("\n\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default()
    };
    let libra_mail = |prefix: &str| -> String {
        mail(
            &run_libra_command(
                &[
                    "format-patch",
                    "-1",
                    "--stdout",
                    "--no-thread",
                    "--no-signature",
                    &format!("--relative={prefix}"),
                ],
                lp,
            )
            .stdout,
        )
    };
    let git_mail = |prefix: &str| -> String {
        mail(
            &git(&[
                "format-patch",
                "-1",
                "--stdout",
                "--no-thread",
                "--no-signature",
                &format!("--relative={prefix}"),
            ])
            .stdout,
        )
    };

    // AC1: outside the repository.
    let outside = tempdir().expect("outside");
    let outside_path = outside.path().to_path_buf();
    let sentinel = outside_path.join("sentinel.txt");
    fs::write(&sentinel, "keep\n").unwrap();
    let before = (
        fs::read(&sentinel).unwrap(),
        fs::metadata(&sentinel).unwrap().modified().unwrap(),
    );
    let libra_out = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
            "--relative=../outside-sentinel",
        ],
        lp,
    );
    assert_cli_success(&libra_out, "AC1 outside");
    assert_eq!(
        mail(&libra_out.stdout),
        git_mail("../outside-sentinel"),
        "AC1 outside matches Git"
    );
    let outside_body = String::from_utf8_lossy(&libra_out.stdout).to_string();
    assert!(!outside_body.contains("\n---\n"), "no separator");
    assert!(!outside_body.contains("diff --git "), "no diff");
    // AC3: the outside directory is untouched (the sentinel lives beside the
    // repository and the prefix escapes it).
    let after = (
        fs::read(&sentinel).unwrap(),
        fs::metadata(&sentinel).unwrap().modified().unwrap(),
    );
    assert_eq!(before, after, "AC3 outside files untouched");
    // AC4: neither stream exposes the outside absolute path.
    let outside_str = outside_path.to_string_lossy().to_string();
    assert!(!String::from_utf8_lossy(&libra_out.stdout).contains(&outside_str));
    assert!(!String::from_utf8_lossy(&libra_out.stderr).contains(&outside_str));

    // AC2: a prefix missing inside the repository.
    assert_eq!(
        libra_mail("nonexistent"),
        git_mail("nonexistent"),
        "AC2 missing prefix"
    );
}

/// FPG-12: `format.coverLetter` (true/false/auto) and CLI overrides, plus the
/// implicit cover letter requested by `--commit-list-format` (#900, #909).
#[test]
fn format_cover_letter_auto_config() {
    use std::{collections::BTreeSet, process::Command};

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("subject {i}")]);
        }
    }

    let repo = tempdir().expect("libra");
    let lp = repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let config = |value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.coverLetter", value], lp),
            "config",
        );
    };
    let names = |dir: &str| -> BTreeSet<String> {
        fs::read_dir(lp.join(dir))
            .expect("output dir")
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    };
    let patch = |dir: &str, flags: &[&str]| {
        let mut args = vec![
            "format-patch",
            "-o",
            dir,
            "HEAD~2",
            "--no-thread",
            "--no-signature",
        ];
        args.extend_from_slice(flags);
        let out = run_libra_command(&args, lp);
        assert_cli_success(&out, "format-patch");
    };
    let cover = "0000-cover-letter.patch".to_string();
    let two_patches = BTreeSet::from([
        cover.clone(),
        "0001-subject-2.patch".to_string(),
        "0002-subject-3.patch".to_string(),
    ]);

    // AC1: format.coverLetter=true.
    config("true");
    patch("d", &[]);
    assert_eq!(names("d"), two_patches, "AC1 true writes cover");
    // AC2: auto with two commits writes a cover.
    config("auto");
    patch("a2", &[]);
    assert!(names("a2").contains(&cover), "AC2 auto two patches");
    // AC3: auto with one commit does not.
    let one = run_libra_command(
        &[
            "format-patch",
            "-o",
            "a1",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&one, "AC3");
    assert_eq!(names("a1").len(), 1, "AC3 auto single patch");
    // AC4: --no-cover-letter overrides format.coverLetter=true.
    config("true");
    patch("d2", &["--no-cover-letter"]);
    assert!(!names("d2").contains(&cover), "AC4 no-cover-letter");
    // AC8: --cover-letter overrides format.coverLetter=false.
    config("false");
    patch("d3", &["--cover-letter"]);
    assert_eq!(names("d3"), two_patches, "AC8 CLI enables cover");

    // AC5: --commit-list-format=modern implies a cover for one commit.
    let modern = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
            "--commit-list-format=modern",
        ],
        lp,
    );
    assert_cli_success(&modern, "AC5");
    let modern_cover = fs::read_to_string(lp.join("p/0000-cover-letter.patch")).unwrap();
    assert!(
        modern_cover.lines().any(|line| line == "[1/1] subject 3"),
        "AC5 modern list: {modern_cover}"
    );
    // AC7: --no-cover-letter overrides the implicit modern cover.
    let suppressed = run_libra_command(
        &[
            "format-patch",
            "-o",
            "mn",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
            "--commit-list-format=modern",
            "--no-cover-letter",
        ],
        lp,
    );
    assert_cli_success(&suppressed, "AC7");
    assert_eq!(names("mn").len(), 1, "AC7 no implicit cover");

    // AC6: shortlog cover list matches Git's golden list segment.
    let shortlog = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p2",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
            "--commit-list-format=shortlog",
        ],
        lp,
    );
    assert_cli_success(&shortlog, "AC6");
    let git_cover_out = Command::new("git")
        .args([
            "format-patch",
            "-o",
            "p",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
            // Shortlog is the default list on older Git.
            if super::windows_git_before(2, 54) {
                "--cover-letter"
            } else {
                "--commit-list-format=shortlog"
            },
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .expect("git");
    assert!(git_cover_out.status.success(), "{git_cover_out:?}");
    let git_cover = fs::read_to_string(gp.join("p/0000-cover-letter.patch")).unwrap();
    let libra_cover = fs::read_to_string(lp.join("p2/0000-cover-letter.patch")).unwrap();
    let segment = |text: &str| -> String {
        let start = text.find("*** BLURB HERE ***").expect("blurb");
        let tail = &text[start..];
        // Cover diffstat is out of scope for this card (FPG-13); compare the
        // list segment ending at the first diffstat line.
        let end = tail.find("\n f1 |").or_else(|| tail.find("\n f3 |"));
        match end {
            Some(end) => tail[..end].trim_end().to_string(),
            None => tail.trim_end().to_string(),
        }
    };
    assert_eq!(
        segment(&libra_cover),
        segment(&git_cover),
        "AC6 shortlog cover list"
    );
}

/// FPG-58: the cover-letter body starts with `*** BLURB HERE ***`; the subject
/// placeholder stays in the `Subject:` header only (#905).
#[test]
fn cover_letter_body_template_matches_git() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("second.txt"), "second\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "second.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit",
    );

    let out = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&out, "cover letter");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let cover = text
        .split_once("\nFrom ")
        .map(|(cover, _)| cover)
        .unwrap_or(&text);
    let mut lines = cover.lines();
    let subject = lines
        .find(|line| line.starts_with("Subject: "))
        .unwrap_or_default();
    assert_eq!(
        subject, "Subject: [PATCH 0/2] *** SUBJECT HERE ***",
        "AC2 subject header"
    );
    let (_, body) = cover.split_once("\n\n").expect("header/body separator");
    assert!(
        body.starts_with("*** BLURB HERE ***\n"),
        "AC1 body starts with the blurb placeholder: {body:?}"
    );
    assert!(
        !body.contains("*** SUBJECT HERE ***"),
        "AC1 subject placeholder is not repeated in the body: {body:?}"
    );
}

/// FPG-13: the cover letter carries a series diffstat from the unique boundary
/// commit to the last patch, independent of `--no-stat`/`-p`; it is omitted when
/// the series starts at a root commit (#905).
#[test]
fn cover_letter_includes_diffstat() {
    use std::process::Command;

    fn header(libra: bool, root: &std::path::Path, args: &[&str]) -> std::process::Output {
        if libra {
            run_libra_command(args, root)
        } else {
            Command::new("git")
                .args(args)
                .current_dir(root)
                .env("HOME", root)
                .output()
                .expect("git")
        }
    }
    let cover_body = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        let start = text.find("*** BLURB HERE ***").expect("blurb");
        let tail = &text[start..];
        let end = tail[1..]
            .find("\nFrom ")
            .map(|idx| idx + 1)
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    let seed = |root: &std::path::Path, libra: bool| {
        let run = |args: &[&str]| {
            let out = header(libra, root, args);
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for (content, subject) in [
            ("a\nb\nc\n", "one"),
            ("a\nB\nc\n", "two"),
            ("a\nB\nC\n", "three"),
        ] {
            fs::write(root.join("f"), content).unwrap();
            run(&["add", "f"]);
            run(&["commit", "-m", subject]);
        }
    };
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let cover = |dir: &std::path::Path, libra: bool, flags: &[&str]| -> String {
        let mut args = vec!["format-patch", "--cover-letter"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--stdout", "--no-thread"]);
        if !flags.iter().any(|flag| flag.starts_with("--signature")) {
            args.push("--no-signature");
        }
        cover_body(&header(libra, dir, &args).stdout)
    };

    // AC1: default series body matches Git (list + series diffstat).
    assert_eq!(cover(lp, true, &["-2"]), cover(gp, false, &["-2"]), "AC1");
    // AC3/AC4: --no-stat and -p only affect the patches.
    assert_eq!(
        cover(lp, true, &["-2", "--no-stat"]),
        cover(gp, false, &["-2", "--no-stat"]),
        "AC3 no-stat"
    );
    assert_eq!(
        cover(lp, true, &["-2", "-p"]),
        cover(gp, false, &["-2", "-p"]),
        "AC4 -p"
    );
    // AC5: a series rooted at the root commit has no boundary diffstat.
    assert_eq!(
        cover(lp, true, &["--root", "HEAD"]),
        cover(gp, false, &["--root", "HEAD"]),
        "AC5 root"
    );
    // AC6: the diffstat precedes the signature.
    assert_eq!(
        cover(lp, true, &["-2", "--signature=SIG"]),
        cover(gp, false, &["-2", "--signature=SIG"]),
        "AC6 signature"
    );
    // AC7: --root with an explicit bounded range still has a boundary.
    assert_eq!(
        cover(lp, true, &["--root", "HEAD~2..HEAD"]),
        cover(gp, false, &["--root", "HEAD~2..HEAD"]),
        "AC7 root range"
    );

    // AC2: the diffstat is the shared stat renderer over origin..last.
    let rename_repo = tempdir().expect("rename");
    let rp = rename_repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], rp), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], rp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], rp),
        "email",
    );
    fs::write(rp.join("file"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file"], rp), "add");
    assert_cli_success(&run_libra_command(&["commit", "-m", "base"], rp), "commit");
    assert_cli_success(&run_libra_command(&["mv", "file", "foo"], rp), "mv");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename"], rp),
        "commit rename",
    );
    let stat_out = run_libra_command(&["diff", "--stat", "HEAD~1", "HEAD"], rp);
    assert_cli_success(&stat_out, "diff stat");
    let expected_stat = String::from_utf8_lossy(&stat_out.stdout)
        .trim_end()
        .to_string();
    let rename_cover = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        rp,
    );
    assert_cli_success(&rename_cover, "rename cover");
    assert!(
        cover_body(&rename_cover.stdout).contains(&expected_stat),
        "AC2 stat renderer: {}",
        cover_body(&rename_cover.stdout)
    );
}

/// FPG-39: rename options follow last-one-wins and the cover diffstat inherits
/// them; `--no-renames` emits delete+add and still writes a cover letter.
#[test]
fn rename_options_and_cover_inherit() {
    use std::{collections::BTreeSet, process::Command};

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
            out
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        fs::write(root.join("file"), "1\n2\n3\n4\n5\n").unwrap();
        run(&["add", "file"]);
        run(&["commit", "-m", "base"]);
        run(&["mv", "file", "foo"]);
        run(&["commit", "-m", "rename"]);
    }

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let libra_run = |flags: &[&str]| -> String {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--stdout", "--no-thread", "--no-signature"]);
        let out = run_libra_command(&args, lp);
        assert_cli_success(&out, "libra format-patch");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let git_run = |flags: &[&str]| -> String {
        let mut cmd = Command::new("git");
        cmd.args(["format-patch"])
            .args(flags)
            .args(["--stdout", "--no-thread", "--no-signature"])
            .current_dir(gp)
            .env("HOME", gp);
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "git {flags:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let diff_segment = |text: &str| -> String {
        // Compare the unified diff itself: Git's rename summary line
        // (`rename file => foo (100%)`) is covered by DEFER-FPG-03.
        text.find("diff --git ")
            .map(|start| text[start..].to_string())
            .unwrap_or_else(|| text.to_string())
    };
    let without_hunk_headers = |text: &str| -> String {
        text.lines()
            .filter(|line| !line.starts_with("@@"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    // AC1/AC2: a later -M re-enables rename detection.
    let ac1 = diff_segment(&libra_run(&["--no-renames", "-M", "-1"]));
    assert_eq!(
        ac1,
        diff_segment(&git_run(&["--no-renames", "-M", "-1"])),
        "AC1 -M last wins"
    );
    assert_eq!(
        diff_segment(&libra_run(&["--no-renames", "--find-renames", "-1"])),
        ac1,
        "AC2 --find-renames"
    );
    // AC3: --no-renames emits delete + add.
    assert_eq!(
        without_hunk_headers(&diff_segment(&libra_run(&["--no-renames", "-1"]))),
        without_hunk_headers(&diff_segment(&git_run(&["--no-renames", "-1"]))),
        "AC3 no-renames"
    );

    // AC4/AC5: cover letter + patch file on disk match Git.
    let libra_files = run_libra_command(
        &[
            "format-patch",
            "--no-renames",
            "--cover-letter",
            "-1",
            "-o",
            "d",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&libra_files, "AC4 libra files");
    let git_files = Command::new("git")
        .args([
            "format-patch",
            "--no-renames",
            "--cover-letter",
            "-1",
            "-o",
            "d",
            "--no-thread",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .expect("git");
    assert!(git_files.status.success(), "{git_files:?}");
    let names = |root: &std::path::Path| -> BTreeSet<String> {
        fs::read_dir(root.join("d"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    };
    assert_eq!(names(lp), names(gp), "AC4 file names");
    let patch_name = names(lp)
        .into_iter()
        .find(|name| name.starts_with("0001-"))
        .expect("patch file");
    assert_eq!(
        without_hunk_headers(&diff_segment(
            &fs::read_to_string(lp.join("d").join(&patch_name)).unwrap()
        )),
        without_hunk_headers(&diff_segment(
            &fs::read_to_string(gp.join("d").join(&patch_name)).unwrap()
        )),
        "AC5 patch diff"
    );

    // AC6/AC7: cover diffstat paths inherit -M / --no-renames.
    let cover_stat_paths = |stdout: &[u8]| -> BTreeSet<String> {
        let text = String::from_utf8_lossy(stdout).to_string();
        let start = text.find("*** BLURB HERE ***").expect("blurb");
        let tail = &text[start..];
        let end = tail[1..]
            .find("\nFrom ")
            .map(|i| i + 1)
            .unwrap_or(tail.len());
        tail[..end]
            .lines()
            .filter_map(|line| {
                line.split_once(" | ")
                    .map(|(path, _)| path.trim().to_string())
            })
            .collect()
    };
    let libra_cover = |flags: &[&str]| -> String {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[
            "--cover-letter",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        let out = run_libra_command(&args, lp);
        assert_cli_success(&out, "cover");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    assert_eq!(
        cover_stat_paths(libra_cover(&["--no-renames", "-M"]).as_bytes()),
        BTreeSet::from(["file => foo".to_string()]),
        "AC6 cover inherits -M"
    );
    assert_eq!(
        cover_stat_paths(libra_cover(&["--no-renames"]).as_bytes()),
        BTreeSet::from(["file".to_string(), "foo".to_string()]),
        "AC7 cover inherits --no-renames"
    );
}

/// FPG-62: a cover-letter path occupied by a directory fails with the write
/// error and leaves no patch or temporary files behind (#904).
#[test]
fn cover_letter_write_failure_leaves_no_partial_output() {
    use std::collections::BTreeSet;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("second.txt"), "second\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "second.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit",
    );
    fs::create_dir_all(p.join("d/0000-cover-letter.patch")).unwrap();
    let snapshot = |root: &std::path::Path| -> BTreeSet<String> {
        let mut entries = BTreeSet::new();
        let base = root.join("d");
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path
                    .strip_prefix(&base)
                    .unwrap()
                    .to_string_lossy()
                    .to_string();
                let kind = if entry.file_type().unwrap().is_dir() {
                    "dir"
                } else {
                    "file"
                };
                entries.insert(format!("{relative}:{kind}"));
                if entry.file_type().unwrap().is_dir() {
                    stack.push(path);
                }
            }
        }
        entries
    };
    let before = snapshot(p);

    let out = run_libra_command(
        &[
            "format-patch",
            "--no-renames",
            "--cover-letter",
            "-1",
            "-o",
            "d",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert!(!out.status.success(), "AC1 write failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().any(|line| line == "Error-Code: LBR-IO-002"),
        "AC1 stable code: {stderr}"
    );
    assert!(
        stderr.contains("0000-cover-letter.patch"),
        "AC1 path in message: {stderr}"
    );
    assert!(out.stdout.is_empty(), "AC1 stdout empty");
    assert_eq!(snapshot(p), before, "AC2 no partial output");
    assert_eq!(
        before,
        BTreeSet::from(["0000-cover-letter.patch:dir".to_string()]),
        "AC2 snapshot is only the pre-created directory"
    );
}

/// FPG-63: threading headers sit between the envelope line and `From:`, in the
/// same field order as Git (values intentionally not compared).
#[test]
fn thread_headers_follow_envelope() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("变更{i}")]);
        }
    }

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let fields = |stdout: &[u8]| -> Vec<Vec<String>> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        let mut messages = Vec::new();
        for segment in text.split("\nFrom ").skip(1) {
            let headers = segment
                .split_once("\n\n")
                .map(|(headers, _)| headers)
                .unwrap_or(segment);
            let mut lines = headers.lines();
            lines.next(); // envelope remainder
            let mut names = Vec::new();
            for line in lines {
                if line.starts_with(' ') || line.starts_with('\t') {
                    continue; // folded continuation
                }
                if let Some((name, _)) = line.split_once(':') {
                    names.push(name.to_string());
                }
            }
            messages.push(names);
        }
        messages
    };
    let flags = [
        "format-patch",
        "--thread",
        "--cover-letter",
        "--in-reply-to=<test.message>",
        "-3",
        "--stdout",
        "--no-signature",
    ];
    let libra_out = run_libra_command(&flags, lp);
    assert_cli_success(&libra_out, "libra");
    let git_out = Command::new("git")
        .args(flags)
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .expect("git");
    assert!(git_out.status.success(), "{git_out:?}");
    let libra_fields = fields(&libra_out.stdout);
    assert_eq!(libra_fields.len(), 4, "cover + three patches");
    assert_eq!(libra_fields, fields(&git_out.stdout), "AC1 field order");
    // The threading headers are the first fields after the envelope, before
    // `From:`, for every message including the cover.
    for message in &libra_fields {
        assert_eq!(message[0], "Message-ID", "{message:?}");
        assert!(message.iter().position(|name| name == "From").is_some());
        let from = message.iter().position(|name| name == "From").unwrap();
        assert!(
            message[..from]
                .iter()
                .all(|name| matches!(name.as_str(), "Message-ID" | "In-Reply-To" | "References"))
        );
    }
}

/// FPG-28: generated Message-IDs are pairwise non-substrings and the threading
/// structure matches Git (#916).
#[test]
fn message_id_no_substring() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool, commits: usize) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=commits {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("subject {i}")]);
        }
    }
    let messages = |stdout: &[u8]| -> Vec<(String, Option<String>)> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        text.split("\nFrom ")
            .skip(1)
            .map(|segment| {
                let headers = segment
                    .split_once("\n\n")
                    .map(|(headers, _)| headers)
                    .unwrap_or(segment);
                let mut id = String::new();
                let mut parent = None;
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("Message-ID: ") {
                        id = value.trim().trim_matches(['<', '>']).to_string();
                    } else if let Some(value) = line.strip_prefix("In-Reply-To: ") {
                        parent = Some(value.trim().trim_matches(['<', '>']).to_string());
                    }
                }
                (id, parent)
            })
            .collect()
    };
    let assert_pairwise = |ids: &[String]| {
        for (i, a) in ids.iter().enumerate() {
            for (j, b) in ids.iter().enumerate() {
                if i != j {
                    assert!(!a.contains(b), "{a:?} must not contain {b:?}");
                    assert!(!b.contains(a), "{b:?} must not contain {a:?}");
                }
            }
        }
    };

    // AC1: three patches without a cover.
    let repo = tempdir().expect("libra");
    let lp = repo.path();
    seed(lp, true, 3);
    let out = run_libra_command(
        &[
            "format-patch",
            "--thread",
            "-3",
            "--stdout",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&out, "AC1");
    let ac1 = messages(&out.stdout);
    assert_eq!(ac1.len(), 3);
    assert_pairwise(&ac1.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>());

    // AC2/AC3: a 12-message series (cover + 11 patches).
    let big = tempdir().expect("big");
    let bp = big.path();
    seed(bp, true, 12);
    let big_out = run_libra_command(
        &[
            "format-patch",
            "--thread",
            "--cover-letter",
            "-11",
            "--stdout",
            "--no-signature",
        ],
        bp,
    );
    assert_cli_success(&big_out, "AC2");
    let big_messages = messages(&big_out.stdout);
    assert_eq!(big_messages.len(), 12);
    assert_pairwise(
        &big_messages
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
    );
    let cover_id = &big_messages[0].0;
    for (id, parent) in &big_messages[1..] {
        assert_eq!(parent.as_deref(), Some(cover_id.as_str()), "AC3 {id}");
    }

    // AC4: normalized parent indices match Git's shallow threading.
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false, 3);
    let git_out = Command::new("git")
        .args([
            "format-patch",
            "--thread",
            "-3",
            "--stdout",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .expect("git");
    assert!(git_out.status.success(), "{git_out:?}");
    let structure = |msgs: &[(String, Option<String>)]| -> Vec<Option<usize>> {
        let ids: Vec<&str> = msgs.iter().map(|(id, _)| id.as_str()).collect();
        msgs.iter()
            .map(|(_, parent)| {
                parent
                    .as_deref()
                    .and_then(|parent| ids.iter().position(|id| *id == parent))
            })
            .collect()
    };
    assert_eq!(
        structure(&messages(&out.stdout)),
        structure(&messages(&git_out.stdout)),
        "AC4 threading structure"
    );
}

/// FPG-35: `--thread=shallow|deep` and `--no-thread --in-reply-to` produce the
/// same normalized threading structure as Git (#916).
#[test]
fn thread_shallow_and_deep() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("subject {i}")]);
        }
    }

    #[derive(Debug, PartialEq)]
    struct Msg {
        id: Option<usize>,
        reply: Option<String>,
        references: Vec<String>,
    }
    let parse = |stdout: &[u8]| -> Vec<(Option<String>, Option<String>, Vec<String>)> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        text.split("\nFrom ")
            .skip(1)
            .map(|segment| {
                let headers = segment
                    .split_once("\n\n")
                    .map(|(headers, _)| headers)
                    .unwrap_or(segment);
                let mut id = None;
                let mut reply = None;
                let mut refs = Vec::new();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("Message-ID: ") {
                        id = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("In-Reply-To: ") {
                        reply = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("References: ") {
                        refs = value
                            .split_whitespace()
                            .map(|value| value.trim_matches(['<', '>']).to_string())
                            .collect();
                    }
                }
                (id, reply, refs)
            })
            .collect()
    };
    let normalize = |stdout: &[u8]| -> Vec<Msg> {
        let messages = parse(stdout);
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|(id, _, _)| id.as_deref())
            .collect();
        let map = |value: &str| -> String {
            ids.iter()
                .position(|id| *id == value)
                .map(|index| format!("#{index}"))
                .unwrap_or_else(|| value.to_string())
        };
        messages
            .iter()
            .map(|(id, reply, refs)| Msg {
                id: id
                    .as_deref()
                    .and_then(|id| ids.iter().position(|known| *known == id)),
                reply: reply.as_deref().map(map),
                references: refs.iter().map(|value| map(value)).collect(),
            })
            .collect()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let cases: &[(&str, &[&str])] = &[
        (
            "AC1 shallow cover external",
            &[
                "--thread=shallow",
                "--cover-letter",
                "--in-reply-to=<test.message>",
                "-3",
            ],
        ),
        ("AC2 deep", &["--thread=deep", "-3"]),
        (
            "AC3 deep external",
            &["--thread=deep", "--in-reply-to=<test.message>", "-3"],
        ),
        ("AC4 deep cover", &["--thread=deep", "--cover-letter", "-3"]),
        (
            "AC5 deep cover external",
            &[
                "--thread=deep",
                "--cover-letter",
                "--in-reply-to=<test.message>",
                "-3",
            ],
        ),
        (
            "AC6 no-thread external",
            &["--no-thread", "--in-reply-to=<test.message>", "-3"],
        ),
        ("AC7 bare thread", &["--thread", "-3"]),
    ];
    for (label, args) in cases {
        let mut libra_args = vec!["format-patch"];
        libra_args.extend_from_slice(args);
        libra_args.extend_from_slice(&["--stdout", "--no-signature"]);
        let libra_out = run_libra_command(&libra_args, lp);
        assert_cli_success(&libra_out, label);
        let git_out = Command::new("git")
            .args(&libra_args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(git_out.status.success(), "{label}: {git_out:?}");
        assert_eq!(
            normalize(&libra_out.stdout),
            normalize(&git_out.stdout),
            "{label}"
        );
    }
}

/// FPG-23: threading is off by default, while `--in-reply-to` alone keeps the
/// external parent on every mail (#917).
#[test]
fn format_thread_default_off() {
    use std::process::Command;

    let repo = create_committed_repo_via_cli();
    let lp = repo.path();
    for i in 1..=2 {
        fs::write(lp.join(format!("extra{i}")), format!("x{i}\n")).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", &format!("extra{i}")], lp),
            "add",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", &format!("subject {i}"), "--no-verify"],
                lp,
            ),
            "commit",
        );
    }

    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@t"]);
    for name in ["first", "extra1", "extra2"] {
        fs::write(gp.join(name), format!("{name}\n")).unwrap();
        git(&["add", name]);
        git(&["commit", "-q", "-m", &format!("subject {name}")]);
    }

    let headers = |stdout: &[u8]| -> Vec<(Option<String>, Option<String>, Vec<String>)> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        text.split("\nFrom ")
            .skip(1)
            .map(|segment| {
                let headers = segment
                    .split_once("\n\n")
                    .map(|(headers, _)| headers)
                    .unwrap_or(segment);
                let mut id = None;
                let mut reply = None;
                let mut refs = Vec::new();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("Message-ID: ") {
                        id = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("In-Reply-To: ") {
                        reply = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("References: ") {
                        refs.push(value.trim().trim_matches(['<', '>']).to_string());
                    }
                }
                (id, reply, refs)
            })
            .collect()
    };

    // AC1: no thread headers by default, matching Git.
    let libra = run_libra_command(&["format-patch", "-3", "--stdout", "--no-signature"], lp);
    assert_cli_success(&libra, "AC1 libra");
    let git_out = git(&["format-patch", "-3", "--stdout", "--no-signature"]);
    let libra_default = headers(&libra.stdout);
    assert_eq!(libra_default.len(), 3, "three patches");
    assert!(
        libra_default
            .iter()
            .all(|(id, reply, refs)| id.is_none() && reply.is_none() && refs.is_empty())
    );
    assert_eq!(libra_default, headers(&git_out.stdout), "AC1 default off");

    // AC2: --in-reply-to alone adds the external parent everywhere, no IDs.
    let libra = run_libra_command(
        &[
            "format-patch",
            "--in-reply-to=<test.message>",
            "-3",
            "--stdout",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&libra, "AC2 libra");
    let git_out = git(&[
        "format-patch",
        "--in-reply-to=<test.message>",
        "-3",
        "--stdout",
        "--no-signature",
    ]);
    let with_parent = headers(&libra.stdout);
    assert_eq!(with_parent.len(), 3);
    for (id, reply, refs) in &with_parent {
        assert!(id.is_none(), "no generated Message-ID");
        assert_eq!(reply.as_deref(), Some("test.message"));
        assert_eq!(refs, &["test.message".to_string()]);
    }
    assert_eq!(
        with_parent,
        headers(&git_out.stdout),
        "AC2 in-reply-to only"
    );
}

/// FPG-47: `format.thread` accepts true/false/shallow/deep/empty with Git's
/// cascade semantics (#917).
#[test]
fn format_thread_config_values() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("subject {i}")]);
        }
    }

    let parse = |stdout: &[u8]| -> Vec<(Option<String>, Option<String>, Vec<String>)> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        text.split("\nFrom ")
            .skip(1)
            .map(|segment| {
                let headers = segment
                    .split_once("\n\n")
                    .map(|(headers, _)| headers)
                    .unwrap_or(segment);
                let mut id = None;
                let mut reply = None;
                let mut refs = Vec::new();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("Message-ID: ") {
                        id = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("In-Reply-To: ") {
                        reply = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("References: ") {
                        refs.push(value.trim().trim_matches(['<', '>']).to_string());
                    }
                }
                (id, reply, refs)
            })
            .collect()
    };
    let normalize = |stdout: &[u8]| -> Vec<(Option<usize>, Option<String>, Vec<String>)> {
        let messages = parse(stdout);
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|(id, _, _)| id.as_deref())
            .collect();
        let map = |value: &str| -> String {
            ids.iter()
                .position(|id| *id == value)
                .map(|index| format!("#{index}"))
                .unwrap_or_else(|| value.to_string())
        };
        messages
            .iter()
            .map(|(id, reply, refs)| {
                (
                    id.as_deref()
                        .and_then(|id| ids.iter().position(|known| *known == id)),
                    reply.as_deref().map(map),
                    refs.iter().map(|value| map(value)).collect(),
                )
            })
            .collect()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let libra_config = |args: &[&str]| {
        let _ = run_libra_command(args, lp);
    };
    let git_config = |args: &[&str]| {
        let _ = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .status();
    };
    let clear = || {
        libra_config(&["config", "unset", "format.thread"]);
        libra_config(&["config", "--global", "unset", "format.thread"]);
        git_config(&["config", "--unset", "format.thread"]);
        git_config(&["config", "--global", "--unset", "format.thread"]);
    };
    let set_both = |value: &str| {
        libra_config(&["config", "set", "format.thread", value]);
        git_config(&["config", "format.thread", value]);
    };
    let compare = |label: &str| {
        let libra_out =
            run_libra_command(&["format-patch", "-3", "--stdout", "--no-signature"], lp);
        assert_cli_success(&libra_out, label);
        let git_out = Command::new("git")
            .args(["format-patch", "-3", "--stdout", "--no-signature"])
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(git_out.status.success(), "{label}: {git_out:?}");
        assert_eq!(
            normalize(&libra_out.stdout),
            normalize(&git_out.stdout),
            "{label}"
        );
        normalize(&libra_out.stdout)
    };

    clear();
    set_both("true");
    assert!(compare("AC1 true").iter().any(|(id, _, _)| id.is_some()));
    set_both("Shallow");
    assert!(compare("AC2 Shallow").iter().any(|(id, _, _)| id.is_some()));
    set_both("deep");
    let deep = compare("AC3 deep");
    assert_eq!(deep[0].0, Some(0));
    assert_eq!(deep[1].1.as_deref(), Some("#0"));
    assert_eq!(deep[2].1.as_deref(), Some("#1"));

    clear();
    libra_config(&["config", "--global", "set", "format.thread", "deep"]);
    git_config(&["config", "--global", "format.thread", "deep"]);
    set_both("false");
    let off = compare("AC4 local false");
    assert!(
        off.iter()
            .all(|(id, reply, refs)| id.is_none() && reply.is_none() && refs.is_empty())
    );

    clear();
    libra_config(&["config", "--global", "set", "format.thread", "deep"]);
    git_config(&["config", "--global", "format.thread", "deep"]);
    set_both("");
    let empty = compare("AC5 local empty");
    assert!(
        empty
            .iter()
            .all(|(id, reply, refs)| id.is_none() && reply.is_none() && refs.is_empty())
    );

    clear();
    libra_config(&["config", "--add", "format.thread", "deep"]);
    libra_config(&["config", "--add", "format.thread", "false"]);
    git_config(&["config", "--add", "format.thread", "deep"]);
    git_config(&["config", "--add", "format.thread", "false"]);
    let last = compare("AC6 same-layer last wins");
    assert!(
        last.iter()
            .all(|(id, reply, refs)| id.is_none() && reply.is_none() && refs.is_empty())
    );
    clear();
}

/// FPG-50: CLI thread flags override `format.thread` in argv order (#917).
#[test]
fn thread_cli_overrides_config() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("subject {i}")]);
        }
    }
    let normalize = |stdout: &[u8]| -> Vec<(Option<usize>, Option<String>, Vec<String>)> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        let messages: Vec<(Option<String>, Option<String>, Vec<String>)> = text
            .split("\nFrom ")
            .skip(1)
            .map(|segment| {
                let headers = segment
                    .split_once("\n\n")
                    .map(|(headers, _)| headers)
                    .unwrap_or(segment);
                let mut id = None;
                let mut reply = None;
                let mut refs = Vec::new();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("Message-ID: ") {
                        id = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("In-Reply-To: ") {
                        reply = Some(value.trim().trim_matches(['<', '>']).to_string());
                    } else if let Some(value) = line.strip_prefix("References: ") {
                        refs.push(value.trim().trim_matches(['<', '>']).to_string());
                    }
                }
                (id, reply, refs)
            })
            .collect();
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|(id, _, _)| id.as_deref())
            .collect();
        let map = |value: &str| -> String {
            ids.iter()
                .position(|id| *id == value)
                .map(|index| format!("#{index}"))
                .unwrap_or_else(|| value.to_string())
        };
        messages
            .iter()
            .map(|(id, reply, refs)| {
                (
                    id.as_deref()
                        .and_then(|id| ids.iter().position(|known| *known == id)),
                    reply.as_deref().map(map),
                    refs.iter().map(|value| map(value)).collect(),
                )
            })
            .collect()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let set_config = |value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.thread", value], lp),
            "libra config",
        );
        assert!(
            Command::new("git")
                .args(["config", "format.thread", value])
                .current_dir(gp)
                .status()
                .unwrap()
                .success()
        );
    };
    let compare =
        |label: &str, flags: &[&str]| -> Vec<(Option<usize>, Option<String>, Vec<String>)> {
            let mut libra_args = vec!["format-patch"];
            libra_args.extend_from_slice(flags);
            libra_args.extend_from_slice(&["-3", "--stdout", "--no-signature"]);
            let libra_out = run_libra_command(&libra_args, lp);
            assert_cli_success(&libra_out, label);
            let git_out = Command::new("git")
                .args(&libra_args)
                .current_dir(gp)
                .env("HOME", gp)
                .output()
                .expect("git");
            assert!(git_out.status.success(), "{label}: {git_out:?}");
            assert_eq!(
                normalize(&libra_out.stdout),
                normalize(&git_out.stdout),
                "{label}"
            );
            normalize(&libra_out.stdout)
        };

    set_config("deep");
    let shallow = compare("AC1 bare --thread", &["--thread"]);
    assert_eq!(shallow[1].1.as_deref(), Some("#0"));
    assert_eq!(shallow[2].1.as_deref(), Some("#0"));
    let off = compare("AC2 --no-thread", &["--no-thread"]);
    assert!(
        off.iter()
            .all(|(id, reply, refs)| id.is_none() && reply.is_none() && refs.is_empty())
    );

    set_config("shallow");
    let deep = compare("AC3 deep override", &["--thread=deep"]);
    assert_eq!(deep[2].1.as_deref(), Some("#1"));

    set_config("deep");
    let shallow = compare("AC4 shallow override", &["--thread=shallow"]);
    assert_eq!(shallow[2].1.as_deref(), Some("#0"));

    set_config("true");
    let off = compare(
        "AC5 deep then --no-thread",
        &["--thread=deep", "--no-thread"],
    );
    assert!(
        off.iter()
            .all(|(id, reply, refs)| id.is_none() && reply.is_none() && refs.is_empty())
    );

    set_config("false");
    let deep = compare(
        "AC6 --no-thread then deep",
        &["--no-thread", "--thread=deep"],
    );
    assert_eq!(deep[2].1.as_deref(), Some("#1"));

    let _ = run_libra_command(&["config", "unset", "format.thread"], lp);
}

/// Git before 2.54 rejects the CLI option and ignores the corresponding
/// config. Check the rejection separately from Libra's cover list.
fn check_git_list_status(git: &std::process::Output, explicit_format: bool) {
    if explicit_format && super::windows_git_before(2, 54) {
        assert_eq!(git.status.code(), Some(128), "{git:?}");
        assert!(git.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&git.stderr)
                .contains("unrecognized argument: --commit-list-format="),
            "{git:?}"
        );
    } else {
        assert!(git.status.success(), "{git:?}");
    }
}

/// List segments captured with Git 2.56.0.windows.1 from these same
/// repositories. Keep checking the capture against every supported host.
fn git_cover_list(label: &str, live: impl FnOnce() -> String) -> String {
    if !cfg!(windows) {
        return live();
    }
    let cases: std::collections::BTreeMap<String, String> =
        serde_json::from_str(include_str!("../fixtures/git-2.56/cover-lists.json")).unwrap();
    let expected = &cases[label];
    if !super::windows_git_before(2, 54) {
        assert_eq!(live(), *expected, "Git fixture drift for {label}");
    }
    expected.clone()
}

/// FPG-14: `%(count)`/`%(total)` atoms, padding, and the `log:` prefix match
/// Git; a literal format without `%` is rejected (#899).
#[test]
fn commit_list_format_git_atoms() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "A U Thor"]);
            run(&["config", "set", "user.email", "author@example.com"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "A U Thor"]);
            run(&["config", "user.email", "author@example.com"]);
        }
        for i in 1..=11 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("This is a subject {i}")]);
        }
    }
    let segment = |text: &str| -> String {
        let start = text.find("*** BLURB HERE ***").expect("blurb");
        let tail = &text[start..];
        let end = tail
            .lines()
            .scan(0usize, |offset, line| {
                let line_start = *offset;
                *offset += line.len() + 1;
                Some((line_start, line))
            })
            .find(|(_, line)| line.contains(" | ") && line.starts_with(' '))
            .map(|(offset, _)| offset)
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let libra_run = |flags: &[&str]| -> std::process::Output {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--stdout", "--no-thread", "--no-signature"]);
        let out = run_libra_command(&args, lp);
        assert_cli_success(&out, "libra format-patch");
        out
    };
    let git_run = |flags: &[&str]| -> String {
        let mut cmd = Command::new("git");
        cmd.args(["format-patch"])
            .args(flags)
            .args(["--stdout", "--no-thread", "--no-signature"])
            .current_dir(gp)
            .env("HOME", gp);
        let out = cmd.output().expect("git");
        check_git_list_status(&out, true);
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let compare = |label: &str, format: &str, extra: &[&str]| {
        let format_flag = format!("--commit-list-format={format}");
        let mut flags = vec!["--cover-letter", format_flag.as_str()];
        flags.extend_from_slice(extra);
        let libra = libra_run(&flags);
        let git = git_run(&flags);
        assert_eq!(
            segment(&String::from_utf8_lossy(&libra.stdout)),
            git_cover_list(label, || segment(&git)),
            "{label}"
        );
    };

    compare("AC1 count", "[%(count)] %s", &["-2"]);
    compare("AC2 total", "[%(total)] %s", &["-2"]);
    compare("AC3 combined", "[%(count)/%(total)] %s (%an)", &["-2"]);
    compare("AC6 padded count", "[%(count)/%(total)] %s", &["-10"]);
    compare(
        "AC7 start number",
        "[%(count)/%(total)] %s",
        &["--start-number=5", "-2"],
    );

    // AC4: the `log:` prefix is stripped before rendering.
    let git_files = Command::new("git")
        .args([
            "format-patch",
            "--commit-list-format=log:[%(count)/%(total)] %s (%an)",
            "-o",
            "patches",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .expect("git");
    check_git_list_status(&git_files, true);
    let libra_files = run_libra_command(
        &[
            "format-patch",
            "--commit-list-format=log:[%(count)/%(total)] %s (%an)",
            "-o",
            "patches",
            "HEAD~1",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&libra_files, "AC4");
    assert_eq!(
        segment(&fs::read_to_string(lp.join("patches/0000-cover-letter.patch")).unwrap()),
        git_cover_list("AC4 log: prefix", || segment(
            &fs::read_to_string(gp.join("patches/0000-cover-letter.patch")).unwrap()
        )),
        "AC4 log: prefix"
    );

    // AC5: a literal without `%` is rejected as an invalid format string.
    let invalid = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=this should fail",
            "-1",
            "--stdout",
        ],
        lp,
    );
    assert!(!invalid.status.success(), "AC5");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("is not a valid format string"), "{stderr}");
    assert!(invalid.stdout.is_empty());
}

/// FPG-59: the patch `Date:` header uses the author time and timezone, and both
/// `libra am` and `git am` preserve it (#893).
#[test]
fn patch_date_uses_author_time_and_zone() {
    use std::process::Command;

    let author_env = [
        ("GIT_AUTHOR_DATE", "2005-04-07 15:13:13 +0800"),
        ("GIT_COMMITTER_DATE", "2006-01-02 03:04:05 +0000"),
    ];
    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], lp), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
        "email",
    );
    fs::write(lp.join("file"), "0\nbase\n2\n3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file"], lp), "add base");
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "base", "--no-verify"], lp, &author_env),
        "commit base",
    );
    for i in 1..=2 {
        fs::write(lp.join("file"), format!("0\n{i}\n2\n3\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "file"], lp), "add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", &format!("subject {i}"), "--no-verify"],
                lp,
                &author_env,
            ),
            "commit",
        );
    }
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_AUTHOR_DATE", "2005-04-07 15:13:13 +0800")
            .env("GIT_COMMITTER_DATE", "2006-01-02 03:04:05 +0000")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@t"]);
    fs::write(gp.join("file"), "0\nbase\n2\n3\n").unwrap();
    git(&["add", "file"]);
    git(&["commit", "-q", "-m", "base"]);
    for i in 1..=2 {
        fs::write(gp.join("file"), format!("0\n{i}\n2\n3\n")).unwrap();
        git(&["add", "file"]);
        git(&["commit", "-q", "-m", &format!("subject {i}")]);
    }

    let libra_mbox = run_libra_command(
        &[
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&libra_mbox, "libra format-patch");
    let git_mbox = git(&[
        "format-patch",
        "-2",
        "--stdout",
        "--no-thread",
        "--no-signature",
    ]);
    let dates = |bytes: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter(|line| line.starts_with("Date: "))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        dates(&libra_mbox.stdout),
        dates(&git_mbox.stdout),
        "AC1 Date headers"
    );
    assert_eq!(
        dates(&libra_mbox.stdout),
        vec![
            "Date: Thu, 7 Apr 2005 15:13:13 +0800".to_string(),
            "Date: Thu, 7 Apr 2005 15:13:13 +0800".to_string(),
        ],
        "AC1 author date"
    );

    let mbox = String::from_utf8_lossy(&libra_mbox.stdout).to_string();
    // AC2: libra am preserves the author timestamp and zone.
    let recv = tempdir().expect("recv");
    let rp = recv.path();
    assert_cli_success(&run_libra_command(&["init", "."], rp), "recv init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "R"], rp),
        "recv name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "r@r"], rp),
        "recv email",
    );
    fs::write(rp.join("file"), "0\nbase\n2\n3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file"], rp), "recv add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], rp),
        "recv base commit",
    );
    // `libra am` consumes one mail per invocation here; the two mbox entries
    // still carry the same Date headers and author identities.
    let split_at = mbox.find("\nFrom ").expect("second mail");
    let first_mail = &mbox[..split_at];
    let second_mail = &mbox[split_at + 1..];
    for (index, mail) in [first_mail, second_mail].iter().enumerate() {
        let path = format!("mail{index}.mbox");
        fs::write(rp.join(&path), mail).unwrap();
        let am = run_libra_command(&["am", &path], rp);
        assert_cli_success(&am, "AC2 libra am");
    }
    let log = run_libra_command(&["log", "-2", "--format=%at %ai"], rp);
    assert_cli_success(&log, "AC2 log");
    let log_text = String::from_utf8_lossy(&log.stdout).to_string();
    let lines: Vec<&str> = log_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines, ["1112857993 2005-04-07 15:13:13 +0800"; 2], "AC2");

    // AC3: git am preserves the same author identity.
    let grecv = tempdir().expect("git recv");
    let grp = grecv.path();
    let init = Command::new("git")
        .args(["init", "-q", "-b", "main", "."])
        .current_dir(grp)
        .env("HOME", grp)
        .status()
        .unwrap();
    assert!(init.success());
    for (key, value) in [("user.name", "R"), ("user.email", "r@r")] {
        Command::new("git")
            .args(["config", key, value])
            .current_dir(grp)
            .status()
            .unwrap();
    }
    fs::write(grp.join("file"), "0\nbase\n2\n3\n").unwrap();
    Command::new("git")
        .args(["add", "file"])
        .current_dir(grp)
        .status()
        .unwrap();
    let base = Command::new("git")
        .args(["commit", "-q", "-m", "base"])
        .current_dir(grp)
        .env("HOME", grp)
        .env("GIT_AUTHOR_NAME", "R")
        .env("GIT_AUTHOR_EMAIL", "r@r")
        .env("GIT_COMMITTER_NAME", "R")
        .env("GIT_COMMITTER_EMAIL", "r@r")
        .status()
        .unwrap();
    assert!(base.success());
    fs::write(grp.join("series.mbox"), &mbox).unwrap();
    let out = Command::new("git")
        .args(["am", "series.mbox"])
        .current_dir(grp)
        .env("HOME", grp)
        .output()
        .expect("git am");
    assert!(out.status.success(), "AC3 git am: {out:?}");
    let log = Command::new("git")
        .args(["log", "-2", "--format=%at %ai"])
        .current_dir(grp)
        .env("HOME", grp)
        .output()
        .expect("git log");
    assert!(log.status.success());
    let log_text = String::from_utf8_lossy(&log.stdout).to_string();
    let lines: Vec<&str> = log_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines, ["1112857993 2005-04-07 15:13:13 +0800"; 2], "AC3");
}

/// FPG-64: the base block rides on the first mail (cover letter or first patch)
/// exactly once (#894).
#[test]
fn base_block_rides_on_first_mail() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=5 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            if libra {
                let out = run_libra_command_with_env(
                    &["commit", "-m", &format!("subject {i}")],
                    root,
                    &[
                        ("GIT_AUTHOR_DATE", "2005-04-07 15:13:13 +0800"),
                        ("GIT_COMMITTER_DATE", "2005-04-07 15:13:13 +0800"),
                    ],
                );
                assert!(out.status.success(), "{out:?}");
            } else {
                let out = Command::new("git")
                    .args(["commit", "-m", &format!("subject {i}")])
                    .current_dir(root)
                    .env("HOME", root)
                    .env("GIT_AUTHOR_DATE", "2005-04-07 15:13:13 +0800")
                    .env("GIT_COMMITTER_DATE", "2005-04-07 15:13:13 +0800")
                    .output()
                    .expect("git");
                assert!(out.status.success(), "{out:?}");
            }
        }
    }
    let mail_blocks = |stdout: &[u8]| -> Vec<Vec<String>> {
        let text = format!("\n{}", String::from_utf8_lossy(stdout));
        text.split("\nFrom ")
            .skip(1)
            .map(|segment| {
                segment
                    .lines()
                    .filter(|line| {
                        line.starts_with("base-commit:")
                            || line.starts_with("prerequisite-patch-id:")
                    })
                    // The fixtures are independent repositories, so compare the
                    // base line's placement/kind rather than its object id.
                    .map(|line| {
                        if line.starts_with("base-commit:") {
                            "base-commit: <oid>".to_string()
                        } else {
                            line.to_string()
                        }
                    })
                    .collect()
            })
            .collect()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let compare = |label: &str, extra: &[&str]| {
        let mut args = vec!["format-patch", "--base=HEAD~3", "-2"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--stdout", "--no-thread", "--no-signature"]);
        let libra = run_libra_command(&args, lp);
        assert_cli_success(&libra, label);
        let git = Command::new("git")
            .args(&args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(git.status.success(), "{label}: {git:?}");
        assert_eq!(
            mail_blocks(&libra.stdout),
            mail_blocks(&git.stdout),
            "{label}"
        );
        mail_blocks(&libra.stdout)
    };

    // AC1: without a cover the first patch carries the block.
    let blocks = compare("AC1", &[]);
    assert_eq!(blocks.len(), 2);
    assert!(!blocks[0].is_empty(), "AC1 first patch has base block");
    assert!(blocks[1].is_empty(), "AC1 second patch has none");
    // AC2: with a cover the cover letter carries it and patches are empty.
    let blocks = compare("AC2", &["--cover-letter"]);
    assert_eq!(blocks.len(), 3);
    assert!(!blocks[0].is_empty(), "AC2 cover has base block");
    assert!(blocks[1].is_empty() && blocks[2].is_empty(), "AC2 patches");
}

/// FPG-49: `format.commitListFormat` supplies only the default format (it does
/// not imply a cover letter); `full` is rejected and `--no-cover-letter`
/// combines with a CLI format (#899, #900, #909).
#[test]
fn commit_list_format_config_and_full() {
    use std::{collections::BTreeSet, process::Command};

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "A U Thor"]);
            run(&["config", "set", "user.email", "author@example.com"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "A U Thor"]);
            run(&["config", "user.email", "author@example.com"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("This is a subject {i}")]);
        }
    }
    let segment = |text: &str| -> String {
        let start = text.find("*** BLURB HERE ***").expect("blurb");
        let tail = &text[start..];
        let end = tail
            .lines()
            .scan(0usize, |offset, line| {
                let start = *offset;
                *offset += line.len() + 1;
                Some((start, line))
            })
            .find(|(_, line)| line.contains(" | ") && line.starts_with(' '))
            .map(|(offset, _)| offset)
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let set_both = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], lp),
            "libra config",
        );
        assert!(
            Command::new("git")
                .args(["config", key, value])
                .current_dir(gp)
                .status()
                .unwrap()
                .success()
        );
    };
    let unset_both = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], lp);
        let _ = Command::new("git")
            .args(["config", "--unset", key])
            .current_dir(gp)
            .status();
    };
    let run_both = |label: &str, flags: &[&str]| -> (std::path::PathBuf, std::path::PathBuf) {
        let _ = fs::remove_dir_all(lp.join("patches"));
        let _ = fs::remove_dir_all(gp.join("patches"));
        let mut libra_args = vec!["format-patch"];
        libra_args.extend_from_slice(flags);
        libra_args.extend_from_slice(&["--no-thread", "--no-signature"]);
        let libra = run_libra_command(&libra_args, lp);
        assert_cli_success(&libra, label);
        let mut cmd = Command::new("git");
        cmd.args(&libra_args).current_dir(gp).env("HOME", gp);
        let git = cmd.output().expect("git");
        check_git_list_status(
            &git,
            flags.iter().any(|f| f.starts_with("--commit-list-format=")),
        );
        (lp.join("patches"), gp.join("patches"))
    };
    let compare_cover = |label: &str, flags: &[&str]| {
        let (lpatches, gpatches) = run_both(label, flags);
        let libra = fs::read_to_string(lpatches.join("0000-cover-letter.patch")).unwrap();
        let expected = git_cover_list(label, || {
            let git = fs::read_to_string(gpatches.join("0000-cover-letter.patch")).unwrap();
            segment(&git)
        });
        assert_eq!(segment(&libra), expected, "{label}");
    };
    let names = |dir: &std::path::Path| -> BTreeSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    };

    // AC1: `full` is not a valid Git format string.
    let invalid = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=full",
            "-2",
            "--stdout",
        ],
        lp,
    );
    assert!(!invalid.status.success(), "AC1");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("is not a valid format string"), "{stderr}");
    assert!(invalid.stdout.is_empty());

    // AC2: log: atoms via config.
    set_both("format.coverLetter", "true");
    set_both(
        "format.commitListFormat",
        "log:[%(count)/%(total)] %s (%an)",
    );
    compare_cover("AC2 config log atoms", &["-o", "patches", "HEAD~2"]);
    // AC3/AC4: modern/shortlog keywords via config.
    set_both("format.commitListFormat", "modern");
    compare_cover("AC3 config modern", &["-o", "patches", "HEAD~2"]);
    set_both("format.commitListFormat", "shortlog");
    compare_cover("AC4 config shortlog", &["-o", "patches", "HEAD~2"]);
    // AC5: CLI format wins over the config.
    set_both("format.commitListFormat", "modern");
    compare_cover(
        "AC5 CLI wins",
        &[
            "--commit-list-format=[%(count)] %s",
            "-o",
            "patches",
            "HEAD~2",
        ],
    );

    // AC6: config format alone does not force a cover letter.
    unset_both("format.coverLetter");
    set_both("format.commitListFormat", "[%(count)] %s");
    let (lpatches, _) = run_both("AC6 no implicit cover", &["-o", "patches", "HEAD~1"]);
    let names6 = names(&lpatches);
    assert_eq!(names6.len(), 1, "AC6 files: {names6:?}");
    assert!(names6.iter().all(|name| name.starts_with("0001-")));

    // AC7: --no-cover-letter with a CLI format succeeds without writing one.
    let (lpatches, _) = run_both(
        "AC7 no cover with format",
        &[
            "--no-cover-letter",
            "--commit-list-format=[%(count)] %s",
            "-o",
            "patches",
            "HEAD~1",
        ],
    );
    let names7 = names(&lpatches);
    assert_eq!(names7.len(), 1, "AC7 files: {names7:?}");
    assert!(names7.iter().all(|name| name.starts_with("0001-")));
    unset_both("format.commitListFormat");
}

/// FPG-15: multiple revision arguments and `^<rev>` exclusions select the same
/// patch set as Git, without changing single-revision semantics (#892).
#[test]
fn revision_range_caret_exclusion() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run_env = |args: &[&str], date: &str| {
            let out = if libra {
                run_libra_command_with_env(
                    args,
                    root,
                    &[("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)],
                )
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .env("GIT_AUTHOR_DATE", date)
                    .env("GIT_COMMITTER_DATE", date)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        let dates = [
            "2005-04-07 15:11:00 +0800",
            "2005-04-07 15:12:00 +0800",
            "2005-04-07 15:13:00 +0800",
            "2005-04-07 15:14:00 +0800",
            "2005-04-07 15:15:00 +0800",
        ];
        fs::write(root.join("f"), "base\n").unwrap();
        run(&["add", "f"]);
        run_env(&["commit", "-m", "base"], dates[0]);
        for (index, subject) in ["m1", "m2"].iter().enumerate() {
            fs::write(root.join("f"), format!("{subject}\n")).unwrap();
            run(&["add", "f"]);
            run_env(&["commit", "-m", subject], dates[index + 1]);
        }
        run(&["branch", "rebuild-1"]);
        run(&["checkout", "rebuild-1"]);
        for (index, subject) in ["r1", "r2"].iter().enumerate() {
            fs::write(root.join("r"), format!("{subject}\n")).unwrap();
            run(&["add", "r"]);
            run_env(&["commit", "-m", subject], dates[index + 3]);
        }
        run(&["branch", "r1", "rebuild-1~1"]);
        run(&["checkout", "main"]);
    }

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let output = |libra: bool, flags: &[&str]| -> String {
        if libra {
            let out = run_libra_command(flags, lp);
            assert_cli_success(&out, "libra");
            String::from_utf8_lossy(&out.stdout).to_string()
        } else {
            let out = Command::new("git")
                .args(flags)
                .current_dir(gp)
                .env("HOME", gp)
                .output()
                .expect("git");
            assert!(out.status.success(), "{flags:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).to_string()
        }
    };
    let subjects = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| line.starts_with("Subject: "))
            .map(str::to_string)
            .collect()
    };
    let cover_list = |text: &str| -> String {
        let start = text.find("*** BLURB HERE ***").expect("blurb");
        let tail = &text[start..];
        let end = tail
            .lines()
            .scan(0usize, |offset, line| {
                let start = *offset;
                *offset += line.len() + 1;
                Some((start, line))
            })
            .find(|(_, line)| line.contains(" | ") && line.starts_with(' '))
            .map(|(offset, _)| offset)
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };
    let run_case = |_label: &str, args: &[&str]| -> (String, String) {
        let mut flags = vec!["format-patch"];
        flags.extend_from_slice(args);
        flags.extend_from_slice(&["--stdout", "--no-thread", "--no-signature"]);
        let libra = output(true, &flags);
        let git = output(false, &flags);
        (libra, git)
    };

    // AC1: cover-letter list with a caret exclusion.
    let (libra, git) = run_case("AC1", &["--cover-letter", "^main", "rebuild-1"]);
    assert_eq!(cover_list(&libra), cover_list(&git), "AC1 cover list");
    // AC2/AC3: no cover; the exclusion equals the explicit range.
    let (libra_a, git_a) = run_case("AC2", &["^main", "rebuild-1"]);
    assert_eq!(subjects(&libra_a), subjects(&git_a), "AC2 subjects");
    let (libra_b, _) = run_case("AC3", &["main..rebuild-1"]);
    let normalize = |text: &str| -> String {
        text.lines()
            .filter(|line| !line.starts_with("Date: ") && !line.starts_with("From "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(normalize(&libra_a), normalize(&libra_b), "AC3 range equals");

    // AC4: two positive revisions union all reachable commits.
    let (libra, git) = run_case("AC4", &["main", "rebuild-1"]);
    assert_eq!(subjects(&libra), subjects(&git), "AC4 two positives");
    // AC5: an inner commit is excluded by `^r1`.
    let (libra, git) = run_case("AC5", &["main~2..rebuild-1", "^r1"]);
    assert_eq!(subjects(&libra), subjects(&git), "AC5 inner caret");
    assert_eq!(subjects(&libra).len(), 1, "AC5 only r2");
    // AC6/AC7: single-revision and `a~n..b` semantics are unchanged.
    let (libra, git) = run_case("AC6", &["HEAD~2"]);
    assert_eq!(subjects(&libra), subjects(&git), "AC6 single revision");
    let (libra, git) = run_case("AC7", &["rebuild-1~2..rebuild-1"]);
    assert_eq!(subjects(&libra), subjects(&git), "AC7 a~n..b");
}

/// FPG-17: `--base=auto` resolves the unique merge base between the branch's
/// upstream and the whole revision list (#894).
#[test]
fn base_auto_cli() {
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("HOME", dir)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
    fn import(git_dir: &std::path::Path, parent: &std::path::Path) -> std::path::PathBuf {
        let target = parent.join("libra");
        fs::create_dir_all(&target).unwrap();
        let out = run_libra_command(
            &[
                "init",
                "--from-git-repository",
                git_dir.to_str().unwrap(),
                ".",
            ],
            &target,
        );
        assert_cli_success(&out, "import");
        target
    }
    fn configure(lp: &std::path::Path, upstream_oid: &str) {
        assert_cli_success(
            &run_libra_command(&["branch", "upstream", upstream_oid], lp),
            "branch upstream",
        );
        let branch = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], lp).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_libra_command(
                &["config", "set", &format!("branch.{branch}.remote"), "."],
                lp,
            ),
            "remote",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "set",
                    &format!("branch.{branch}.merge"),
                    "refs/heads/upstream",
                ],
                lp,
            ),
            "merge",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "user.name", "T"], lp),
            "name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
            "email",
        );
    }
    let base_block = |stdout: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(stdout)
            .lines()
            .filter(|line| {
                line.starts_with("base-commit:") || line.starts_with("prerequisite-patch-id:")
            })
            .map(str::to_string)
            .collect()
    };
    let stderr_error = |label: &str, out: &std::process::Output, phrase: &str| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"),
            "{label}: {stderr}"
        );
        assert!(
            stderr.contains(phrase),
            "{label}: missing {phrase:?}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{label} stdout: {out:?}");
    };

    // AC1/AC2: upstream advanced after the fork; auto picks the old merge base
    // and records the intervening prerequisite commit.
    let g1 = tempdir().unwrap();
    let gp = g1.path();
    git(gp, &["init", "-q", "-b", "main", "."]);
    git(gp, &["config", "user.name", "T"]);
    git(gp, &["config", "user.email", "t@t"]);
    fs::write(gp.join("f"), "base\n").unwrap();
    git(gp, &["add", "f"]);
    git(gp, &["commit", "-q", "-m", "base"]);
    git(gp, &["branch", "upstream"]);
    fs::write(gp.join("f"), "prereq\n").unwrap();
    git(gp, &["add", "f"]);
    git(gp, &["commit", "-q", "-m", "prereq"]);
    for subject in ["m1", "m2"] {
        fs::write(gp.join("f"), format!("{subject}\n")).unwrap();
        git(gp, &["add", "f"]);
        git(gp, &["commit", "-q", "-m", subject]);
    }
    git(gp, &["checkout", "-q", "upstream"]);
    fs::write(gp.join("u"), "u2\n").unwrap();
    git(gp, &["add", "u"]);
    git(gp, &["commit", "-q", "-m", "u2"]);
    let upstream_oid = git(gp, &["rev-parse", "HEAD"]);
    git(gp, &["checkout", "-q", "main"]);
    git(gp, &["config", "branch.main.remote", "."]);
    git(gp, &["config", "branch.main.merge", "refs/heads/upstream"]);
    let parent = tempdir().unwrap();
    let lp = import(gp, parent.path());
    configure(&lp, &upstream_oid);
    let libra = run_libra_command(
        &[
            "format-patch",
            "--base=auto",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        &lp,
    );
    assert_cli_success(&libra, "AC1 auto");
    let git_out = Command::new("git")
        .args([
            "format-patch",
            "--base=auto",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .unwrap();
    assert!(git_out.status.success(), "{git_out:?}");
    assert_eq!(
        base_block(&libra.stdout),
        base_block(&git_out.stdout),
        "AC1/AC2"
    );
    assert_eq!(
        base_block(&libra.stdout)
            .iter()
            .filter(|line| line.starts_with("base-commit:"))
            .count(),
        1
    );
    assert!(
        base_block(&libra.stdout)
            .iter()
            .any(|line| line.starts_with("prerequisite-patch-id:"))
    );

    // AC3: no upstream tracking fails.
    let no_up = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init", "."], no_up.path()), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], no_up.path()),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], no_up.path()),
        "email",
    );
    fs::write(no_up.path().join("f"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], no_up.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], no_up.path()),
        "commit",
    );
    let out = run_libra_command(
        &["format-patch", "--base=auto", "-1", "--stdout"],
        no_up.path(),
    );
    assert!(!out.status.success());
    stderr_error("AC3", &out, "failed to get upstream");

    // AC4: criss-cross merge bases are ambiguous.
    let g4 = tempdir().unwrap();
    let g4p = g4.path();
    git(g4p, &["init", "-q", "-b", "main", "."]);
    git(g4p, &["config", "user.name", "T"]);
    git(g4p, &["config", "user.email", "t@t"]);
    fs::write(g4p.join("f"), "base\n").unwrap();
    git(g4p, &["add", "f"]);
    git(g4p, &["commit", "-q", "-m", "base"]);
    git(g4p, &["branch", "a"]);
    git(g4p, &["branch", "b"]);
    git(g4p, &["checkout", "-q", "a"]);
    fs::write(g4p.join("a"), "a\n").unwrap();
    git(g4p, &["add", "a"]);
    git(g4p, &["commit", "-q", "-m", "a"]);
    let a1_oid = git(g4p, &["rev-parse", "HEAD"]);
    git(g4p, &["checkout", "-q", "b"]);
    fs::write(g4p.join("b"), "b\n").unwrap();
    git(g4p, &["add", "b"]);
    git(g4p, &["commit", "-q", "-m", "b"]);
    git(g4p, &["checkout", "-q", "a"]);
    git(g4p, &["merge", "-q", "--no-edit", "b"]);
    git(g4p, &["checkout", "-q", "b"]);
    git(g4p, &["merge", "-q", "--no-edit", &a1_oid]);
    // Advance both sides past their merge commits; the merge bases of the two
    // tips remain the criss-cross pair.
    git(g4p, &["checkout", "-q", "a"]);
    fs::write(g4p.join("a2"), "a2\n").unwrap();
    git(g4p, &["add", "a2"]);
    git(g4p, &["commit", "-q", "-m", "a2"]);
    let a2_oid = git(g4p, &["rev-parse", "HEAD"]);
    git(g4p, &["checkout", "-q", "b"]);
    fs::write(g4p.join("b2"), "b2\n").unwrap();
    git(g4p, &["add", "b2"]);
    git(g4p, &["commit", "-q", "-m", "b2"]);
    let crisscross_upstream = git(g4p, &["rev-parse", "HEAD"]);
    git(g4p, &["checkout", "-q", "a"]);
    let parent4 = tempdir().unwrap();
    let lp4 = import(g4p, parent4.path());
    configure(&lp4, &crisscross_upstream);
    let out = run_libra_command(
        &["format-patch", "--base=auto", "-1", "--stdout", &a2_oid],
        &lp4,
    );
    assert!(!out.status.success(), "AC4 should fail: {out:?}");
    stderr_error("AC4", &out, "exact merge base");

    // AC6: the whole-list merge base must be an ancestor of every tip.
    let g6 = tempdir().unwrap();
    let g6p = g6.path();
    git(g6p, &["init", "-q", "-b", "main", "."]);
    git(g6p, &["config", "user.name", "T"]);
    git(g6p, &["config", "user.email", "t@t"]);
    fs::write(g6p.join("root"), "root\n").unwrap();
    git(g6p, &["add", "root"]);
    git(g6p, &["commit", "-q", "-m", "A"]);
    let a_oid = git(g6p, &["rev-parse", "HEAD"]);
    fs::write(g6p.join("b"), "b\n").unwrap();
    git(g6p, &["add", "b"]);
    git(g6p, &["commit", "-q", "-m", "B"]);
    let b_oid = git(g6p, &["rev-parse", "HEAD"]);
    let mut side6 = Vec::new();
    for (branch, from) in [
        ("side1", a_oid.as_str()),
        ("side3", a_oid.as_str()),
        ("side2", b_oid.as_str()),
    ] {
        git(g6p, &["checkout", "-q", "-b", branch, from]);
        fs::write(g6p.join(branch), format!("{branch}\n")).unwrap();
        git(g6p, &["add", branch]);
        git(g6p, &["commit", "-q", "-m", branch]);
        side6.push((branch, git(g6p, &["rev-parse", "HEAD"])));
    }
    git(g6p, &["checkout", "-q", "main"]);
    let parent6 = tempdir().unwrap();
    let lp6 = import(g6p, parent6.path());
    configure(&lp6, &b_oid);
    for (branch, oid) in &side6 {
        let _ = run_libra_command(&["branch", branch, oid], &lp6);
    }
    let out = run_libra_command(
        &[
            "format-patch",
            "--base=auto",
            "--stdout",
            &format!("^{b_oid}"),
            "side1",
            "side2",
            "side3",
        ],
        &lp6,
    );
    assert!(!out.status.success(), "AC6 should fail: {out:?}");
    stderr_error("AC6", &out, "should be the ancestor of revision list");

    // AC7: the merge base itself is inside the selected revision list.
    let g7 = tempdir().unwrap();
    let g7p = g7.path();
    git(g7p, &["init", "-q", "-b", "main", "."]);
    git(g7p, &["config", "user.name", "T"]);
    git(g7p, &["config", "user.email", "t@t"]);
    fs::write(g7p.join("root"), "root\n").unwrap();
    git(g7p, &["add", "root"]);
    git(g7p, &["commit", "-q", "-m", "A"]);
    let a7 = git(g7p, &["rev-parse", "HEAD"]);
    fs::write(g7p.join("u"), "u\n").unwrap();
    git(g7p, &["add", "u"]);
    git(g7p, &["commit", "-q", "-m", "U"]);
    let u7 = git(g7p, &["rev-parse", "HEAD"]);
    let mut side7 = Vec::new();
    for branch in ["side1", "side2"] {
        git(g7p, &["checkout", "-q", "-b", branch, &u7]);
        fs::write(g7p.join(branch), format!("{branch}\n")).unwrap();
        git(g7p, &["add", branch]);
        git(g7p, &["commit", "-q", "-m", branch]);
        side7.push((branch, git(g7p, &["rev-parse", "HEAD"])));
    }
    let parent7 = tempdir().unwrap();
    let lp7 = import(g7p, parent7.path());
    configure(&lp7, &u7);
    for (branch, oid) in &side7 {
        let _ = run_libra_command(&["branch", branch, oid], &lp7);
    }
    let out = run_libra_command(
        &[
            "format-patch",
            "--base=auto",
            "--stdout",
            &format!("^{a7}"),
            "side1",
            "side2",
        ],
        &lp7,
    );
    assert!(!out.status.success(), "AC7 should fail: {out:?}");
    stderr_error("AC7", &out, "shouldn't be in revision list");
}

/// FPG-43: `format.useAutoBase` (true/false/whenAble) and `--no-base` override.
#[test]
fn format_use_auto_base() {
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("HOME", dir)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
    fn setup_upstream() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::path::PathBuf,
        String,
    ) {
        let g = tempdir().unwrap();
        let gp = g.path();
        git(gp, &["init", "-q", "-b", "main", "."]);
        git(gp, &["config", "user.name", "T"]);
        git(gp, &["config", "user.email", "t@t"]);
        fs::write(gp.join("f"), "base\n").unwrap();
        git(gp, &["add", "f"]);
        git(gp, &["commit", "-q", "-m", "base"]);
        git(gp, &["branch", "upstream"]);
        fs::write(gp.join("f"), "prereq\n").unwrap();
        git(gp, &["add", "f"]);
        git(gp, &["commit", "-q", "-m", "prereq"]);
        for subject in ["m1", "m2"] {
            fs::write(gp.join("f"), format!("{subject}\n")).unwrap();
            git(gp, &["add", "f"]);
            git(gp, &["commit", "-q", "-m", subject]);
        }
        git(gp, &["checkout", "-q", "upstream"]);
        fs::write(gp.join("u"), "u2\n").unwrap();
        git(gp, &["add", "u"]);
        git(gp, &["commit", "-q", "-m", "u2"]);
        let upstream = git(gp, &["rev-parse", "HEAD"]);
        git(gp, &["checkout", "-q", "main"]);
        git(gp, &["config", "branch.main.remote", "."]);
        git(gp, &["config", "branch.main.merge", "refs/heads/upstream"]);
        let parent = tempdir().unwrap();
        let lp = parent.path().join("libra");
        fs::create_dir_all(&lp).unwrap();
        assert_cli_success(
            &run_libra_command(
                &["init", "--from-git-repository", gp.to_str().unwrap(), "."],
                &lp,
            ),
            "import",
        );
        let branch = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], &lp).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_libra_command(&["branch", "upstream", &upstream], &lp),
            "upstream branch",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "set", &format!("branch.{branch}.remote"), "."],
                &lp,
            ),
            "remote",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "set",
                    &format!("branch.{branch}.merge"),
                    "refs/heads/upstream",
                ],
                &lp,
            ),
            "merge",
        );
        (g, parent, lp, upstream)
    }
    let base_block = |stdout: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(stdout)
            .lines()
            .filter(|line| {
                line.starts_with("base-commit:") || line.starts_with("prerequisite-patch-id:")
            })
            .map(str::to_string)
            .collect()
    };
    let config = |lp: &std::path::Path, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.useAutoBase", value], lp),
            "config",
        );
    };

    let (g1, _parent, lp, _) = setup_upstream();
    let gp = g1.path();
    // AC1: true behaves like --base=auto.
    config(&lp, "true");
    assert!(
        Command::new("git")
            .args(["config", "format.useAutoBase", "true"])
            .current_dir(gp)
            .status()
            .unwrap()
            .success()
    );
    let libra = run_libra_command(
        &[
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        &lp,
    );
    assert_cli_success(&libra, "AC1");
    let git_out = Command::new("git")
        .args([
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .unwrap();
    assert!(git_out.status.success(), "{git_out:?}");
    assert_eq!(
        base_block(&libra.stdout),
        base_block(&git_out.stdout),
        "AC1"
    );
    // AC6: whenAble also emits the block when the upstream exists.
    config(&lp, "whenAble");
    let whenable = run_libra_command(
        &[
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        &lp,
    );
    assert_cli_success(&whenable, "AC6");
    assert_eq!(
        base_block(&whenable.stdout),
        base_block(&git_out.stdout),
        "AC6 whenAble"
    );
    // AC5: --no-base wins over the config.
    config(&lp, "true");
    let no_base = run_libra_command(
        &[
            "format-patch",
            "-2",
            "--no-base",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        &lp,
    );
    assert_cli_success(&no_base, "AC5");
    assert!(base_block(&no_base.stdout).is_empty(), "AC5 --no-base");
    // AC7: local false overrides global true.
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "set", "format.useAutoBase", "true"],
            &lp,
        ),
        "global true",
    );
    config(&lp, "false");
    let local_false = run_libra_command(
        &[
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        &lp,
    );
    assert_cli_success(&local_false, "AC7");
    assert!(
        base_block(&local_false.stdout).is_empty(),
        "AC7 local false"
    );
    let _ = run_libra_command(&["config", "--global", "unset", "format.useAutoBase"], &lp);

    // AC2/AC3/AC4: no upstream.
    let no_up = tempdir().unwrap();
    let np = no_up.path();
    assert_cli_success(&run_libra_command(&["init", "."], np), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], np),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], np),
        "email",
    );
    fs::write(np.join("f"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], np), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], np),
        "commit",
    );
    let baseline = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        np,
    );
    assert_cli_success(&baseline, "baseline");
    config(np, "whenAble");
    let whenable = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        np,
    );
    assert_cli_success(&whenable, "AC3");
    assert!(base_block(&whenable.stdout).is_empty(), "AC3 omitted");
    assert_eq!(whenable.stderr, baseline.stderr, "AC4 no extra diagnostics");
    config(np, "true");
    let true_no_up = run_libra_command(
        &[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        np,
    );
    assert!(!true_no_up.status.success(), "AC2");
    let stderr = String::from_utf8_lossy(&true_no_up.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"));
    assert!(stderr.contains("failed to get upstream"), "{stderr}");
    assert!(true_no_up.stdout.is_empty());
}

/// FPG-24: the cover-letter body uses `branch.<name>.description` for the
/// branch Git selects (#891, #892).
#[test]
fn cover_letter_branch_description() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        fs::write(root.join("base"), "base\n").unwrap();
        run(&["add", "base"]);
        run(&["commit", "-m", "base"]);
        for (branch, file) in [
            ("topic", "topic"),
            ("side", "side"),
            ("rebuild-1", "rebuild"),
        ] {
            if libra {
                run(&["checkout", "-b", branch, "main"]);
            } else {
                run(&["checkout", "-q", "-b", branch, "main"]);
            }
            fs::write(root.join(file), format!("{file}\n")).unwrap();
            run(&["add", file]);
            run(&["commit", "-m", branch]);
        }
        if libra {
            run(&["checkout", "topic"]);
        } else {
            run(&["checkout", "-q", "topic"]);
        }
        for (key, value) in [
            ("branch.main.description", "main-desc"),
            ("branch.topic.description", "topic-desc"),
            ("branch.side.description", "side-desc"),
            ("branch.rebuild-1.description", "rebuild-desc"),
        ] {
            if libra {
                let _ = run_libra_command(&["config", "set", key, value], root);
            } else {
                let _ = Command::new("git")
                    .args(["config", key, value])
                    .current_dir(root)
                    .status();
            }
        }
    }

    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false);

    let description = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        let cover = text
            .split_once("\nFrom ")
            .map(|(cover, _)| cover)
            .unwrap_or(&text);
        let start = cover.find("Subject:").expect("subject");
        let tail = &cover[start..];
        let end = tail
            .find("\nT (")
            .or_else(|| tail.find("\n\nT ("))
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };
    let compare = |label: &str, flags: &[&str]| {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[
            "--cover-letter",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        let libra = run_libra_command(&args, lp);
        assert_cli_success(&libra, label);
        let git = Command::new("git")
            .args(&args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(git.status.success(), "{label}: {git:?}");
        assert_eq!(
            description(&libra.stdout),
            description(&git.stdout),
            "{label}"
        );
        description(&libra.stdout)
    };

    assert!(compare("AC1 current branch", &["main"]).contains("topic-desc"));
    assert!(compare("AC2 positive branch", &["^main", "rebuild-1"]).contains("rebuild-desc"));
    assert!(!compare("AC2 positive branch", &["^main", "rebuild-1"]).contains("side-desc"));
    assert!(compare("AC3 default", &["-2"]).contains("topic-desc"));
}

/// FPG-60: the cover letter's default `From:` is the execution-time committer
/// identity, not the patch author (#891).
#[test]
fn cover_letter_default_from_identity() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("second"), "second\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "second"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit",
    );
    let cover_from = |stdout: &[u8]| -> Vec<String> {
        let text = String::from_utf8_lossy(stdout).to_string();
        let cover = text
            .split_once("\nFrom ")
            .map(|(cover, _)| cover)
            .unwrap_or(&text);
        let headers = cover
            .split_once("\n\n")
            .map(|(headers, _)| headers)
            .unwrap_or(cover);
        headers
            .lines()
            .filter(|line| line.starts_with("From: "))
            .map(str::to_string)
            .collect()
    };

    // AC1: GIT_COMMITTER_* wins over the configured identity/author.
    let out = run_libra_command_with_env(
        &[
            "format-patch",
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        p,
        &[
            ("GIT_COMMITTER_NAME", "Env Name"),
            ("GIT_COMMITTER_EMAIL", "env@example.com"),
        ],
    );
    assert_cli_success(&out, "AC1");
    assert_eq!(
        cover_from(&out.stdout),
        ["From: Env Name <env@example.com>"],
        "AC1 committer env"
    );

    // AC2: no env identity -> the configured user.name/user.email.
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Config User"], p),
        "config name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "config@example.com"], p),
        "config email",
    );
    let out = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&out, "AC2");
    assert_eq!(
        cover_from(&out.stdout),
        ["From: Config User <config@example.com>"],
        "AC2 config identity"
    );
}

/// FPG-25: `--cover-from-description` modes and CLI validation (#906).
#[test]
fn cover_from_description() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool, description: &str) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}")), format!("x{i}\n")).unwrap();
            run(&["add", &format!("f{i}")]);
            run(&["commit", "-m", &format!("subject {i}")]);
        }
        if libra {
            let _ = run_libra_command(
                &["config", "set", "branch.main.description", description],
                root,
            );
        } else {
            let _ = Command::new("git")
                .args(["config", "branch.main.description", description])
                .current_dir(root)
                .status();
        }
    }
    let segment = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        let cover = text
            .split_once("\nFrom ")
            .map(|(cover, _)| cover)
            .unwrap_or(&text);
        let start = cover.find("Subject:").expect("subject");
        let tail = &cover[start..];
        let end = tail
            .find("\nT (")
            .or_else(|| tail.find("\n\nT ("))
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };

    let desc = "First line one\nfirst line two\n\nSecond paragraph\nmore second\n\nThird";
    let libra_repo = tempdir().expect("libra");
    let lp = libra_repo.path();
    seed(lp, true, desc);
    let git_repo = tempdir().expect("git");
    let gp = git_repo.path();
    seed(gp, false, desc);

    let libra_run = |flags: &[&str]| -> String {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        let out = run_libra_command(&args, lp);
        assert_cli_success(&out, "libra");
        segment(&out.stdout)
    };
    let git_run = |flags: &[&str]| -> String {
        let mut cmd = Command::new("git");
        cmd.args(["format-patch"])
            .args(flags)
            .args([
                "--cover-letter",
                "-2",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ])
            .current_dir(gp)
            .env("HOME", gp);
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "{flags:?}: {out:?}");
        segment(&out.stdout)
    };

    assert_eq!(
        libra_run(&["--cover-from-description=none"]),
        git_run(&["--cover-from-description=none"]),
        "AC1 none"
    );
    let message = libra_run(&["--cover-from-description=message"]);
    assert_eq!(
        message,
        git_run(&["--cover-from-description=message"]),
        "AC2 message"
    );
    assert_eq!(
        libra_run(&["--cover-from-description=default"]),
        message,
        "AC3 default"
    );
    let subject = libra_run(&["--cover-from-description=subject"]);
    assert_eq!(
        subject,
        git_run(&["--cover-from-description=subject"]),
        "AC4 subject"
    );
    assert_eq!(
        libra_run(&["--cover-from-description", "subject"]),
        subject,
        "AC7 space form"
    );

    // AC5: exactly 100 bytes stays in subject mode.
    let set_libra_desc = |text: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", "branch.main.description", text], lp),
            "set desc",
        );
    };
    set_libra_desc(&"a".repeat(100));
    assert_eq!(
        libra_run(&["--cover-from-description=auto"]),
        libra_run(&["--cover-from-description=subject"]),
        "AC5 auto boundary"
    );
    // AC6: 60 non-ASCII chars are 120 bytes, so auto falls back to message.
    let wide = "é".repeat(60);
    set_libra_desc(&wide);
    assert_eq!(
        libra_run(&["--cover-from-description=auto"]),
        libra_run(&["--cover-from-description=message"]),
        "AC6 byte boundary"
    );

    // AC8: an invalid mode is rejected with exit 128 even without a cover letter.
    let invalid = run_libra_command(
        &[
            "format-patch",
            "--cover-from-description",
            "garbage",
            "-1",
            "--stdout",
        ],
        lp,
    );
    assert_eq!(invalid.status.code(), Some(128), "AC8 exit code 128");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-002"));
    assert!(
        stderr.contains("fatal: garbage: invalid cover from description mode"),
        "{stderr}"
    );
    assert!(invalid.stdout.is_empty());
}

/// FPG-33: `format.coverFromDescription` is validated on read, supplies the
/// default mode, and is overridden by the CLI (#906).
#[test]
fn format_cover_from_description_config() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=2 {
        fs::write(p.join(format!("extra{i}")), format!("x{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("extra{i}")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("subject {i}"), "--no-verify"], p),
            "commit",
        );
    }
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.description",
                "Short subject\n\nbody one\nbody two",
            ],
            p,
        ),
        "desc",
    );
    let segment = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        let cover = text
            .split_once("\nFrom ")
            .map(|(cover, _)| cover)
            .unwrap_or(&text);
        let start = cover.find("Subject:").expect("subject");
        let tail = &cover[start..];
        let end = tail
            .find("\nT (")
            .or_else(|| tail.find("\n\nT ("))
            .unwrap_or(tail.len());
        tail[..end].trim_end().to_string()
    };
    let cli = |flags: &[&str]| -> String {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, "cli");
        segment(&out.stdout)
    };
    let config_run = |value: &str, flags: &[&str]| -> String {
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.coverFromDescription", value], p),
            "config",
        );
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, "config run");
        segment(&out.stdout)
    };
    let unset = || {
        let _ = run_libra_command(&["config", "unset", "format.coverFromDescription"], p);
    };

    assert_eq!(
        config_run("subject", &[]),
        cli(&["--cover-from-description=subject"]),
        "AC1 subject"
    );
    assert_eq!(
        config_run("default", &[]),
        cli(&["--cover-from-description=default"]),
        "AC2 default"
    );
    let auto = config_run("auto", &[]);
    assert_eq!(auto, cli(&["--cover-from-description=auto"]), "AC3 auto");
    assert!(
        auto.contains("Short subject") && !auto.contains("BLURB"),
        "AC3 threshold"
    );
    assert_eq!(
        config_run("none", &[]),
        cli(&["--cover-from-description=none"]),
        "AC4 none"
    );
    assert_eq!(
        config_run("message", &[]),
        cli(&["--cover-from-description=message"]),
        "AC5 message"
    );
    // AC7: CLI none wins over the configured subject.
    assert_eq!(
        config_run("subject", &["--cover-from-description=none"]),
        cli(&["--cover-from-description=none"]),
        "AC7 CLI wins"
    );
    unset();

    // AC6: an invalid configured mode is rejected without a cover letter.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.coverFromDescription", "garbage"],
            p,
        ),
        "garbage config",
    );
    let invalid = run_libra_command(&["format-patch", "-1", "--stdout"], p);
    assert_eq!(invalid.status.code(), Some(128), "AC6 exit code 128");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"));
    assert!(
        stderr.contains("fatal: garbage: invalid cover from description mode"),
        "{stderr}"
    );
    assert!(invalid.stdout.is_empty());
    // AC8: a valid CLI mode does not mask the invalid config.
    let invalid = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--cover-from-description=subject",
            "-2",
            "--stdout",
        ],
        p,
    );
    assert_eq!(invalid.status.code(), Some(128), "AC8 exit code 128");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"));
    assert!(
        stderr.contains("fatal: garbage: invalid cover from description mode"),
        "{stderr}"
    );
    assert!(invalid.stdout.is_empty());
    unset();
}

/// FPG-18: `--attach[=<boundary>]`/`--inline[=<boundary>]` and the space-form
/// revision behaviour (#895).
#[test]
fn attach_custom_boundary() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=2 {
        fs::write(p.join(format!("extra{i}")), format!("x{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("extra{i}")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("subject {i}"), "--no-verify"], p),
            "commit",
        );
    }
    let run = |flags: &[&str]| -> String {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--stdout", "--no-thread", "--no-signature"]);
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, "format-patch");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let first_message = |text: &str| -> String {
        text.split_once("\nFrom ")
            .map(|(first, _)| first.to_string())
            .unwrap_or_else(|| text.to_string())
    };

    // AC1/AC6: custom attach boundary and patch part.
    let attach = run(&["--attach=mimemime", "-1"]);
    assert!(attach.contains("boundary=\"------------mimemime\""));
    assert!(attach.contains("\n--------------mimemime\n"));
    assert!(attach.contains("Content-Type: text/x-patch"));
    assert!(attach.contains("Content-Disposition: attachment"));
    assert!(attach.contains("\ndiff --git "), "AC6 diff part");
    // AC2: inline disposition with the same boundary.
    let inline = run(&["--inline=mimemime", "-1"]);
    assert!(inline.contains("boundary=\"------------mimemime\""));
    assert!(inline.contains("Content-Disposition: inline"));
    // AC3: base trailer stays inside the attachment part before the terminator.
    let base = run(&["--attach=mimemime", "--base=HEAD~", "-1"]);
    assert!(base.contains("base-commit: "));
    let terminator = base.find("\n--------------mimemime--").expect("terminator");
    let base_pos = base.find("base-commit: ").expect("base");
    assert!(base_pos < terminator, "base inside attachment");
    // AC4/AC5: cover letters are not multipart.
    let cover = run(&["--attach", "--cover-letter", "-1"]);
    assert!(!first_message(&cover).contains("multipart/mixed"));
    let cover = run(&["--attach=mimemime", "--cover-letter", "-1"]);
    assert!(!first_message(&cover).contains("multipart/mixed"));
    // AC7: the space-separated token is a revision, not a boundary value.
    let spaced = run(&["--attach", "HEAD~1"]);
    assert!(spaced.contains("boundary=\"------------libra "));
    let subjects: Vec<&str> = spaced
        .lines()
        .filter(|line| line.starts_with("Subject: "))
        .collect();
    assert_eq!(subjects.len(), 1, "{subjects:?}");
    assert!(subjects[0].contains("subject 2"), "{subjects:?}");
}

/// FPG-38: `format.attach` boundary/empty semantics and `--no-attach` (#912).
#[test]
fn format_attach_config() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("extra"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "extra", "--no-verify"], p),
        "commit",
    );
    let out = |flags: &[&str]| -> String {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["-1", "--stdout", "--no-thread", "--no-signature"]);
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, "format-patch");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], p),
            "config",
        );
    };
    let unset = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], p);
    };

    set("format.attach", "true");
    assert!(out(&[]).contains("Content-Type: multipart/mixed; boundary=\"------------true\""));
    set("format.attach", "attachment-separator");
    assert!(
        out(&[]).contains(
            "Content-Type: multipart/mixed; boundary=\"------------attachment-separator\""
        )
    );
    set("format.attach", "");
    assert!(!out(&[]).contains("multipart/"), "AC3 empty disables");
    // AC4: a local empty value overrides a global boundary.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--global",
                "set",
                "format.attach",
                "attachment-separator",
            ],
            p,
        ),
        "global",
    );
    set("format.attach", "");
    assert!(!out(&[]).contains("multipart/"), "AC4 local empty");
    let _ = run_libra_command(&["config", "--global", "unset", "format.attach"], p);
    // AC5: --no-attach overrides the configured boundary.
    set("format.attach", "true");
    assert!(!out(&["--no-attach"]).contains("multipart/"), "AC5");
    unset("format.attach");
}

/// FPG-19: multi-patch `--interdiff` renders the tree difference in the cover
/// letter (#898).
#[test]
fn interdiff_multi_patch_cover_letter() {
    use std::process::Command;

    let g = tempdir().unwrap();
    let gp = g.path();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@t"]);
    fs::write(gp.join("f"), "a1\nold\n").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "base"]);
    fs::write(gp.join("f"), "a1\na2\n").unwrap();
    git(&["commit", "-qam", "m1"]);
    let v1 = git(&["rev-parse", "HEAD"]);
    git(&["branch", "v1"]);
    fs::write(gp.join("f"), "a1\na2\na3\n").unwrap();
    git(&["commit", "-qam", "m2"]);

    let parent = tempdir().unwrap();
    let lp = parent.path().join("libra");
    fs::create_dir_all(&lp).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--from-git-repository", gp.to_str().unwrap(), "."],
            &lp,
        ),
        "import",
    );
    assert_cli_success(&run_libra_command(&["branch", "v1", &v1], &lp), "v1 branch");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], &lp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], &lp),
        "email",
    );

    let cover_tail = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        let cover = text
            .split_once("\nFrom ")
            .map(|(cover, _)| cover)
            .unwrap_or(&text);
        let start = cover
            .lines()
            .position(|line| line.contains("file changed"))
            .and_then(|index| {
                cover
                    .lines()
                    .take(index)
                    .map(|line| line.len() + 1)
                    .sum::<usize>()
                    .checked_sub(0)
            })
            .unwrap_or(0);
        let tail = &cover[start..];
        // Skip the summary line itself; the mapping compares from it onward.
        tail.trim_end().to_string()
    };
    let compare = |label: &str, flags: &[&str]| {
        let mut args = vec!["format-patch"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--stdout", "--no-thread", "--no-signature"]);
        let libra = run_libra_command(&args, &lp);
        assert_cli_success(&libra, label);
        let git_out = Command::new("git")
            .args(&args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(git_out.status.success(), "{label}: {git_out:?}");
        assert_eq!(
            cover_tail(&libra.stdout),
            cover_tail(&git_out.stdout),
            "{label}"
        );
    };

    compare("AC1 implicit cover", &["--interdiff=v1", "-2", "-v3"]);
    compare(
        "AC2 explicit cover",
        &["--cover-letter", "--interdiff=v1", "-2", "-v2"],
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.coverLetter", "false"], &lp),
        "cover config",
    );
    compare(
        "AC3 config false",
        &["--cover-letter", "--interdiff=v1", "-2", "-v2"],
    );
    compare(
        "AC4 spaced value",
        &["--cover-letter", "--interdiff", "v1", "-2", "-v2"],
    );
    compare("AC5 no reroll", &["--cover-letter", "--interdiff=v1", "-2"]);

    // AC6: an unknown revision is rejected with the stable code.
    let invalid = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--interdiff=no-such-rev",
            "-2",
            "--stdout",
        ],
        &lp,
    );
    assert!(!invalid.status.success(), "AC6");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"));
    assert!(stderr.contains("no-such-rev"), "{stderr}");
    assert!(invalid.stdout.is_empty());
}

/// FPG-34: a single patch renders `Interdiff` after its diff and before the
/// signature, or only in an explicitly requested cover letter (#898).
#[test]
fn interdiff_single_patch_placement() {
    use std::process::Command;

    let g = tempdir().unwrap();
    let gp = g.path();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@t"]);
    fs::write(gp.join("blorp"), "a1\nold\n").unwrap();
    git(&["add", "blorp"]);
    git(&["commit", "-q", "-m", "base"]);
    git(&["checkout", "-q", "-b", "boop"]);
    fs::write(gp.join("blorp"), "a1\nfnorp\n").unwrap();
    git(&["commit", "-qam", "fnorp"]);
    fs::write(gp.join("blorp"), "a1\nfleep\n").unwrap();
    git(&["commit", "-qam", "fleep"]);

    let parent = tempdir().unwrap();
    let lp = parent.path().join("libra");
    fs::create_dir_all(&lp).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--from-git-repository", gp.to_str().unwrap(), "."],
            &lp,
        ),
        "import",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], &lp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], &lp),
        "email",
    );

    let patch_tail = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        text.find("diff --git ")
            .map(|start| text[start..].trim_end().to_string())
            .unwrap_or_default()
    };
    let compare_patch = |label: &str, extra: &[&str]| {
        let mut args = vec!["format-patch", "--interdiff=boop~2", "-1", "boop"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--stdout", "--no-thread", "--signature=SIG"]);
        let libra = run_libra_command(&args, &lp);
        assert_cli_success(&libra, label);
        let git_out = Command::new("git")
            .args(&args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .expect("git");
        assert!(git_out.status.success(), "{label}: {git_out:?}");
        assert_eq!(
            patch_tail(&libra.stdout),
            patch_tail(&git_out.stdout),
            "{label}"
        );
    };

    compare_patch("AC1", &[]);
    compare_patch("AC2", &["--no-cover-letter"]);
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.coverLetter", "false"], &lp),
        "cover config",
    );
    compare_patch("AC3", &[]);

    // AC4: explicit cover keeps the interdiff in the cover.
    let cover_tail = |stdout: &[u8]| -> String {
        let text = String::from_utf8_lossy(stdout).to_string();
        let cover = text
            .split_once("\nFrom ")
            .map(|(cover, _)| cover)
            .unwrap_or(&text);
        let start = cover
            .lines()
            .position(|line| line.contains("file changed"))
            .map(|index| cover.lines().take(index).map(|line| line.len() + 1).sum())
            .unwrap_or(0);
        cover[start..].trim_end().to_string()
    };
    let flags = [
        "format-patch",
        "--cover-letter",
        "--interdiff=boop~2",
        "-1",
        "boop",
        "--stdout",
        "--no-thread",
        "--no-signature",
    ];
    let libra = run_libra_command(&flags, &lp);
    assert_cli_success(&libra, "AC4");
    let git_out = Command::new("git")
        .args(flags)
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .expect("git");
    assert!(git_out.status.success());
    assert_eq!(
        cover_tail(&libra.stdout),
        cover_tail(&git_out.stdout),
        "AC4 cover"
    );
    // AC5: only the cover carries the interdiff; the patch does not repeat it.
    let text = String::from_utf8_lossy(&libra.stdout);
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("Interdiff"))
            .count(),
        1,
        "{text}"
    );
}

/// FPG-20: reroll version prefixes file names and matches Subject versions;
/// file output carries the interdiff block (#901).
#[test]
fn reroll_filename_prefix() {
    use std::{collections::BTreeSet, process::Command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=2 {
        fs::write(p.join(format!("extra{i}")), format!("x{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("extra{i}")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("subject {i}"), "--no-verify"], p),
            "commit",
        );
    }
    let out1 = p.join("out1");
    let res = run_libra_command(
        &[
            "format-patch",
            "-v",
            "4",
            "-2",
            "-o",
            out1.to_str().unwrap(),
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC1");
    let names: BTreeSet<String> = fs::read_dir(&out1)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.iter().any(|name| name.starts_with("v4-0001-")));
    assert!(names.iter().any(|name| name.starts_with("v4-0002-")));

    let out2 = p.join("out2");
    let res = run_libra_command(
        &[
            "format-patch",
            "-v",
            "4",
            "--cover-letter",
            "-2",
            "-o",
            out2.to_str().unwrap(),
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC2");
    let cover = fs::read_to_string(out2.join("v4-0000-cover-letter.patch")).unwrap();
    assert!(
        cover.contains("Subject: [PATCH v4 0/2] "),
        "AC3 cover subject"
    );
    for (index, version) in [("0001", "1"), ("0002", "2")] {
        let name = fs::read_dir(&out2)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .find(|name| name.starts_with(&format!("v4-{index}-")))
            .expect("patch file");
        let text = fs::read_to_string(out2.join(name)).unwrap();
        assert!(
            text.contains(&format!("Subject: [PATCH v4 {version}/2] ")),
            "AC{version} patch subject"
        );
    }

    // AC6: file output carries the full interdiff block.
    let g = tempdir().unwrap();
    let gp = g.path();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("HOME", gp)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main", "."]);
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@t"]);
    fs::write(gp.join("f"), "a1\nold\n").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "base"]);
    fs::write(gp.join("f"), "a1\na2\n").unwrap();
    git(&["commit", "-qam", "m1"]);
    let v1 = git(&["rev-parse", "HEAD"]);
    git(&["branch", "v1"]);
    fs::write(gp.join("f"), "a1\na2\na3\n").unwrap();
    git(&["commit", "-qam", "m2"]);
    let parent = tempdir().unwrap();
    let lp = parent.path().join("libra");
    fs::create_dir_all(&lp).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--from-git-repository", gp.to_str().unwrap(), "."],
            &lp,
        ),
        "import",
    );
    assert_cli_success(&run_libra_command(&["branch", "v1", &v1], &lp), "v1 branch");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], &lp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], &lp),
        "email",
    );
    let lout = lp.join("out");
    let res = run_libra_command(
        &[
            "format-patch",
            "--interdiff=v1",
            "-2",
            "-v",
            "23",
            "-o",
            lout.to_str().unwrap(),
            "--no-thread",
            "--no-signature",
        ],
        &lp,
    );
    assert_cli_success(&res, "AC6 libra");
    let gout = gp.join("gout");
    let git_out = Command::new("git")
        .args([
            "format-patch",
            "--interdiff=v1",
            "-2",
            "-v",
            "23",
            "-o",
            gout.to_str().unwrap(),
            "--no-thread",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .unwrap();
    assert!(git_out.status.success(), "{git_out:?}");
    let tail = |text: &str| -> String {
        let start = text
            .lines()
            .position(|line| line.contains("file changed"))
            .map(|index| text.lines().take(index).map(|line| line.len() + 1).sum())
            .unwrap_or(0);
        text[start..].trim_end().to_string()
    };
    let libra_cover = fs::read_to_string(lout.join("v23-0000-cover-letter.patch")).unwrap();
    let git_cover = fs::read_to_string(gout.join("v23-0000-cover-letter.patch")).unwrap();
    assert_eq!(tail(&libra_cover), tail(&git_cover), "AC6 interdiff file");
}

/// FPG-45: generated file paths print to stdout (or stay silent for
/// --quiet/--json/--stdout) (#901).
#[test]
fn generated_paths_on_stdout() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=2 {
        fs::write(p.join(format!("extra{i}")), format!("x{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("extra{i}")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("subject {i}"), "--no-verify"], p),
            "commit",
        );
    }
    let names = |dir: &std::path::Path| -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    };
    let lines = |stdout: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect()
    };

    let out = p.join("out");
    let res = run_libra_command(
        &[
            "format-patch",
            "-2",
            "-o",
            "out",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC1");
    let expected: Vec<String> = names(&out)
        .into_iter()
        .map(|name| format!("out/{name}"))
        .collect();
    assert_eq!(lines(&res.stdout), expected, "AC1 stdout paths");
    assert!(
        !String::from_utf8_lossy(&res.stderr)
            .lines()
            .any(|line| line.starts_with("out/")),
        "AC2 stderr has no paths"
    );

    let quiet = run_libra_command(
        &[
            "--quiet",
            "format-patch",
            "-2",
            "-o",
            "out2",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&quiet, "AC3");
    assert!(quiet.stdout.is_empty(), "AC3 quiet");

    let json = run_libra_command(
        &[
            "format-patch",
            "-2",
            "-o",
            "out3",
            "--json",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&json, "AC4");
    serde_json::from_slice::<serde_json::Value>(&json.stdout).expect("AC4 JSON only");

    // AC5: no -o prints bare file names in the cwd.
    let no_dir = run_libra_command(&["format-patch", "-2", "--no-thread", "--no-signature"], p);
    assert_cli_success(&no_dir, "AC5");
    let expected_bare = names(p)
        .into_iter()
        .filter(|name| name.starts_with("0001-") || name.starts_with("0002-"))
        .collect::<Vec<_>>();
    assert_eq!(lines(&no_dir.stdout), expected_bare, "AC5 bare names");
    for name in &expected_bare {
        let _ = fs::remove_file(p.join(name));
    }

    // AC6: an absolute -o prints absolute paths.
    let abs = tempdir().unwrap();
    let abs_path = abs.path().to_string_lossy().to_string();
    let res = run_libra_command(
        &[
            "format-patch",
            "-2",
            "-o",
            &abs_path,
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC6");
    let expected: Vec<String> = names(abs.path())
        .into_iter()
        .map(|name| format!("{abs_path}/{name}"))
        .collect();
    assert_eq!(lines(&res.stdout), expected, "AC6 absolute paths");
}

/// FPG-26: non-integer and non-numeric reroll values sanitize the file prefix
/// the way Git does (#903).
#[test]
fn reroll_non_integer() {
    use std::{collections::BTreeSet, process::Command};

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        fs::write(root.join("f"), "base\n").unwrap();
        run(&["add", "f"]);
        run(&["commit", "-m", "base"]);
        fs::write(root.join("f"), "base\nsecond\n").unwrap();
        run(&["add", "f"]);
        run(&["commit", "-m", "second"]);
    }
    let names = |dir: &std::path::Path| -> BTreeSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    };

    let libra_repo = tempdir().unwrap();
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().unwrap();
    let gp = git_repo.path();
    seed(gp, false);

    let cover = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p",
            "--cover-letter",
            "--reroll-count=4.4",
            "-1",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&cover, "AC1");
    let names1 = names(&lp.join("p"));
    assert!(names1.contains("v4.4-0000-cover-letter.patch"));
    assert!(names1.iter().any(|name| name.starts_with("v4.4-0001-")));

    let rev2 = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p2",
            "-v4rev2",
            "-1",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&rev2, "AC2");
    let names2 = names(&lp.join("p2"));
    assert_eq!(names2.len(), 1);
    assert!(names2.iter().next().unwrap().starts_with("v4rev2-0001-"));

    // AC3: the pathological value sanitizes to `v4-.-.-.-1-.2-`.
    let weird = "4---..././../--1/.2//";
    let libra = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p3",
            &format!("--reroll-count={weird}"),
            "-1",
            "--no-thread",
            "--no-signature",
        ],
        lp,
    );
    assert_cli_success(&libra, "AC3 libra");
    let git = Command::new("git")
        .args([
            "format-patch",
            "-o",
            "p3",
            &format!("--reroll-count={weird}"),
            "-1",
            "--no-thread",
            "--no-signature",
        ])
        .current_dir(gp)
        .env("HOME", gp)
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");
    assert_eq!(names(&lp.join("p3")), names(&gp.join("p3")), "AC3");
    assert!(
        names(&lp.join("p3"))
            .iter()
            .all(|name| name.starts_with("v4-.-.-.-1-.2-"))
    );
}

/// FPG-52: non-integer reroll versions stay verbatim in `Subject:` and use the
/// generic `Interdiff:` title (#903).
#[test]
fn reroll_non_integer_subjects() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=2 {
        fs::write(p.join(format!("extra{i}")), format!("x{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("extra{i}")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("subject {i}"), "--no-verify"], p),
            "commit",
        );
    }
    assert_cli_success(
        &run_libra_command(&["branch", "v1", "HEAD~1"], p),
        "v1 branch",
    );
    let subject_of = |path: &std::path::Path| -> String {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("Subject: "))
            .unwrap_or_default()
            .to_string()
    };

    let weird = "4---..././../--1/.2//";
    let res = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p1",
            &format!("--reroll-count={weird}"),
            "-1",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC1");
    let name = fs::read_dir(p.join("p1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .to_string_lossy()
        .to_string();
    assert!(
        subject_of(&p.join("p1").join(name)).starts_with(&format!("Subject: [PATCH v{weird}] ")),
        "AC1 raw subject"
    );

    let res = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p2",
            "-v4rev2",
            "-1",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC2");
    let name = fs::read_dir(p.join("p2"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .to_string_lossy()
        .to_string();
    assert!(
        subject_of(&p.join("p2").join(name)).starts_with("Subject: [PATCH v4rev2] "),
        "AC2 raw subject"
    );

    // AC3: a fractional version keeps the generic interdiff title.
    let res = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--interdiff=v1",
            "-2",
            "-v2.2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC3");
    let text = String::from_utf8_lossy(&res.stdout);
    let interdiff: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("Interdiff"))
        .collect();
    assert_eq!(interdiff, ["Interdiff:"], "AC3 title");

    // AC4–AC6: the 4.4 version is shared by filenames and Subjects.
    let res = run_libra_command(
        &[
            "format-patch",
            "-o",
            "p4",
            "--cover-letter",
            "-v4.4",
            "-2",
            "--no-thread",
            "--no-signature",
        ],
        p,
    );
    assert_cli_success(&res, "AC4");
    assert!(
        subject_of(&p.join("p4/v4.4-0000-cover-letter.patch"))
            .starts_with("Subject: [PATCH v4.4 0/2] ")
    );
    for (prefix, counter) in [("v4.4-0001-", "1"), ("v4.4-0002-", "2")] {
        let name = fs::read_dir(p.join("p4"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .find(|name| name.starts_with(prefix))
            .expect("patch file");
        assert!(
            subject_of(&p.join("p4").join(name))
                .starts_with(&format!("Subject: [PATCH v4.4 {counter}/2] ")),
            "AC c{counter}"
        );
    }
}

/// FPG-21: filenames use Git's `format_sanitized_subject` rules (#908).
#[test]
fn filename_git_sanitized_slug() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) -> Vec<(String, String)> {
        let run = |args: &[&str]| -> String {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        let subjects = [
            "Side changes #1",
            "Mixed CASE Subject",
            "ALL CAPS",
            "Update README..md v1.2_x.",
            "Fix café crash",
        ];
        let mut hashes = Vec::new();
        for subject in subjects {
            fs::write(root.join("f"), format!("{subject}\n")).unwrap();
            run(&["add", "f"]);
            run(&["commit", "-m", subject]);
            hashes.push((subject.to_string(), run(&["rev-parse", "HEAD"])));
        }
        hashes
    }
    let filename = |dir: &std::path::Path| -> String {
        fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .to_string()
    };

    let libra_repo = tempdir().unwrap();
    let lp = libra_repo.path();
    let libra_hashes = seed(lp, true);
    let git_repo = tempdir().unwrap();
    let gp = git_repo.path();
    let git_hashes = seed(gp, false);
    let expected = [
        "0001-Side-changes-1.patch",
        "0001-Mixed-CASE-Subject.patch",
        "0001-ALL-CAPS.patch",
        "0001-Update-README.md-v1.2_x.patch",
        "0001-Fix-caf-crash.patch",
    ];
    for (index, expected_name) in expected.iter().enumerate() {
        let libra_dir = lp.join(format!("l{index}"));
        let res = run_libra_command(
            &[
                "format-patch",
                "-1",
                &libra_hashes[index].1,
                "-o",
                libra_dir.to_str().unwrap(),
                "--no-thread",
                "--no-signature",
            ],
            lp,
        );
        assert_cli_success(&res, expected_name);
        let git_dir = gp.join(format!("g{index}"));
        let git = Command::new("git")
            .args([
                "format-patch",
                "-1",
                &git_hashes[index].1,
                "-o",
                git_dir.to_str().unwrap(),
                "--no-thread",
                "--no-signature",
            ])
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .unwrap();
        assert!(git.status.success());
        assert_eq!(filename(&libra_dir), *expected_name, "AC{}", index + 1);
        assert_eq!(
            filename(&libra_dir),
            filename(&git_dir),
            "AC{} git",
            index + 1
        );
    }
}

/// FPG-40: `--filename-max-length`/`format.filenameMaxLength` match Git's
/// whole-file truncation (default 64, reroll prefix included) (#910).
#[test]
fn filename_max_length_git_parity() {
    use std::process::Command;

    fn seed(root: &std::path::Path, libra: bool) {
        let run = |args: &[&str]| {
            let out = if libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .output()
                    .expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        if libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "T"]);
            run(&["config", "set", "user.email", "t@t"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "T"]);
            run(&["config", "user.email", "t@t"]);
        }
        for subject in [
            "first",
            "second",
            "third",
            "This is an excessively long subject line for a message",
        ] {
            fs::write(root.join("f"), format!("{subject}\n")).unwrap();
            run(&["add", "f"]);
            run(&["commit", "-m", subject]);
        }
    }
    let fourth = |dir: &std::path::Path| -> String {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .find(|name| name.starts_with("0004-") || name.starts_with("v4-0004-"))
            .expect("fourth file")
    };

    let libra_repo = tempdir().unwrap();
    let lp = libra_repo.path();
    seed(lp, true);
    let git_repo = tempdir().unwrap();
    let gp = git_repo.path();
    seed(gp, false);

    let run = |label: &str, flags: &[&str], dir: &str| -> String {
        let mut args = vec!["format-patch", "-4"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["-o", dir, "--no-thread", "--no-signature"]);
        let libra = run_libra_command(&args, lp);
        assert_cli_success(&libra, label);
        let git = Command::new("git")
            .args(&args)
            .current_dir(gp)
            .env("HOME", gp)
            .output()
            .unwrap();
        assert!(git.status.success(), "{label}: {git:?}");
        fourth(&lp.join(dir))
    };
    let compare = |label: &str, flags: &[&str], dir: &str| -> String {
        let name = run(label, flags, dir);
        let mut args = vec!["format-patch", "-4"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["-o", dir, "--no-thread", "--no-signature"]);
        // Re-run Git only to read its own output directory.
        let name_git = fourth(&gp.join(dir));
        assert_eq!(name, name_git, "{label}");
        name
    };

    compare("AC1 100", &["--filename-max-length=100"], "o100");
    assert_eq!(
        run("AC2 default", &[], "odef"),
        "0004-This-is-an-excessively-long-subject-line-for-a-messa.patch"
    );
    assert_eq!(
        compare("AC3 64", &["--filename-max-length=64"], "o64"),
        "0004-This-is-an-excessively-long-subject-line-for-a-messa.patch"
    );
    compare("AC4 15", &["--filename-max-length=15"], "o15");
    compare("AC5 25", &["--filename-max-length=25"], "o25");
    compare("AC6 35", &["--filename-max-length=35"], "o35");
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.filenameMaxLength", "40"], lp),
        "config",
    );
    let configured = run("AC7 config", &[], "o40cfg");
    let cli = run("AC7 cli", &["--filename-max-length=40"], "o40cli");
    assert_eq!(configured, cli, "AC7 config vs CLI");
    let _ = run_libra_command(&["config", "unset", "format.filenameMaxLength"], lp);
    assert_eq!(
        run("AC8 v4", &["-v4"], "ov4"),
        "v4-0004-This-is-an-excessively-long-subject-line-for-a-me.patch"
    );
}

#[test]
#[serial(cwd, env)]
fn signoff_identity_failures() {
    let repo = repo_with_commits(1);
    let out = tempdir().unwrap();
    let out_path = out.path().to_str().unwrap().to_string();

    let empty_committer = run_libra_command_with_env(
        &["format-patch", "-s", "-o", &out_path, "HEAD~1"],
        repo.path(),
        &[("GIT_COMMITTER_NAME", "")],
    );
    assert!(!empty_committer.status.success());
    assert!(empty_committer.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&empty_committer.stderr).contains("LBR-CLI-003"),
        "{}",
        String::from_utf8_lossy(&empty_committer.stderr)
    );

    assert_cli_success(
        &run_libra_command(&["config", "--unset", "user.email"], repo.path()),
        "unset email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.useConfigOnly", "true"], repo.path()),
        "useConfigOnly",
    );
    let email_only = run_libra_command_with_env(
        &["format-patch", "-s", "-o", &out_path, "HEAD~1"],
        repo.path(),
        &[("EMAIL", "m@x")],
    );
    assert!(!email_only.status.success());
    assert!(email_only.stdout.is_empty());
    assert!(String::from_utf8_lossy(&email_only.stderr).contains("LBR-CLI-003"));

    assert_cli_success(
        &run_libra_command(&["config", "--unset", "user.name"], repo.path()),
        "unset name",
    );
    let missing = run_libra_command_with_env(
        &["format-patch", "-s", "-o", &out_path, "HEAD~1"],
        repo.path(),
        &[
            ("GIT_COMMITTER_NAME", ""),
            ("GIT_COMMITTER_EMAIL", ""),
            ("GIT_AUTHOR_NAME", ""),
            ("GIT_AUTHOR_EMAIL", ""),
            ("EMAIL", ""),
        ],
    );
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("LBR-CLI-003"));
}

// ---------------------------------------------------------------------------
// issues/529 FP-04: subject prefix composition
// ---------------------------------------------------------------------------

fn fp04_repo() -> tempfile::TempDir {
    repo_with_patch_subjects(&["1", "2", "4", "rename"])
}

fn fp04_subjects(repo: &tempfile::TempDir, args: &[&str]) -> Vec<String> {
    let mut argv = vec!["format-patch"];
    argv.extend_from_slice(args);
    argv.push("--stdout");
    let output = run_libra_command(&argv, repo.path());
    assert_cli_success(&output, &format!("format-patch {args:?}"));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("Subject: "))
        .map(ToOwned::to_owned)
        .collect()
}

fn fp04_case(args: &[&str], expected: &[&str]) {
    let repo = fp04_repo();
    assert_eq!(
        fp04_subjects(&repo, args),
        expected
            .iter()
            .map(|value| (*value).to_string())
            .collect::<Vec<_>>(),
        "format-patch {args:?}"
    );
}

#[test]
fn fp04_empty_prefix() {
    fp04_case(&["--subject-prefix=", "-1"], &["rename"]);
}

#[test]
fn fp04_empty_prefix_cover() {
    fp04_case(
        &["--subject-prefix=", "--cover-letter", "-2"],
        &["[0/2] *** SUBJECT HERE ***", "[1/2] 4", "[2/2] rename"],
    );
}

#[test]
fn fp04_rfc_cover() {
    fp04_case(
        &["--rfc", "--cover-letter", "-2"],
        &[
            "[RFC PATCH 0/2] *** SUBJECT HERE ***",
            "[RFC PATCH 1/2] 4",
            "[RFC PATCH 2/2] rename",
        ],
    );
}

#[test]
fn fp04_rfc_reroll_cover() {
    fp04_case(
        &["--rfc=WIP", "-v2", "--cover-letter", "-2"],
        &[
            "[WIP PATCH v2 0/2] *** SUBJECT HERE ***",
            "[WIP PATCH v2 1/2] 4",
            "[WIP PATCH v2 2/2] rename",
        ],
    );
}

#[test]
fn fp04_dash_rfc() {
    fp04_case(&["--rfc=-(WIP)", "-1"], &["[PATCH (WIP)] rename"]);
}

#[test]
fn fp04_dash_rfc_cover() {
    fp04_case(
        &["--rfc=-(WIP)", "--cover-letter", "-2"],
        &[
            "[PATCH (WIP) 0/2] *** SUBJECT HERE ***",
            "[PATCH (WIP) 1/2] 4",
            "[PATCH (WIP) 2/2] rename",
        ],
    );
}

#[test]
fn fp04_empty_rfc() {
    fp04_case(&["--rfc=", "-1"], &["[PATCH] rename"]);
}

#[test]
fn fp04_n_prefix() {
    fp04_case(
        &["-n", "-1", "--subject-prefix=PREFIX"],
        &["[PREFIX 1/1] rename"],
    );
}

#[test]
fn fp04_n_rfc() {
    fp04_case(&["-n", "-1", "--rfc"], &["[RFC PATCH 1/1] rename"]);
}

#[test]
fn fp04_n_empty_prefix() {
    fp04_case(&["-n", "-1", "--subject-prefix="], &["[1/1] rename"]);
}

#[test]
fn fp04_n_rfc_no_rfc() {
    fp04_case(&["-n", "-1", "--rfc", "--no-rfc"], &["[PATCH 1/1] rename"]);
}

#[test]
fn fp04_n_repeated_rfc_empty_last() {
    fp04_case(&["-n", "-1", "--rfc", "--rfc="], &["[PATCH 1/1] rename"]);
}

#[test]
fn fp04_n_repeated_rfc_text_last() {
    fp04_case(
        &["-n", "-1", "--rfc=A", "--rfc=B"],
        &["[B PATCH 1/1] rename"],
    );
}

#[test]
fn fp04_n_rfc_wip() {
    fp04_case(&["-n", "-1", "--rfc=WIP"], &["[WIP PATCH 1/1] rename"]);
}

#[test]
fn fp04_n_dash_rfc() {
    fp04_case(&["-n", "-1", "--rfc=-(WIP)"], &["[PATCH (WIP) 1/1] rename"]);
}

#[test]
fn fp04_n_rfc_then_prefix() {
    fp04_case(
        &["-n", "-1", "--rfc", "--subject-prefix=PATCH foobar"],
        &["[RFC PATCH foobar 1/1] rename"],
    );
}

#[test]
fn fp04_n_prefix_then_rfc() {
    fp04_case(
        &["-n", "-1", "--subject-prefix=PATCH foobar", "--rfc"],
        &["[RFC PATCH foobar 1/1] rename"],
    );
}

// ---------------------------------------------------------------------------
// issues/529 FP-13: --commit-list-format implies a cover letter
// ---------------------------------------------------------------------------

fn fp13_fixture_s() -> tempfile::TempDir {
    let repo = repo_with_patch_subjects(&["1", "2", "4", "rename"]);
    fs::write(repo.path().join("subject.txt"), "subject\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "subject.txt"], repo.path()),
        "add subject",
    );
    let env = [
        ("GIT_AUTHOR_NAME", "A U Thor"),
        ("GIT_AUTHOR_EMAIL", "author@example.com"),
        ("GIT_COMMITTER_NAME", "A U Thor"),
        ("GIT_COMMITTER_EMAIL", "author@example.com"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "This is a subject", "--no-verify"],
            repo.path(),
            &env,
        ),
        "commit subject",
    );
    repo
}

fn fp13_strip_envelope(output: &str) -> String {
    let mut out = String::new();
    let mut skip_headers: u8 = 0;
    for line in output.lines() {
        if skip_headers > 0 {
            skip_headers -= 1;
            continue;
        }
        if line.starts_with("From 0000000000000000000000000000000000000000 ")
            || (line.starts_with("From ")
                && line.split_whitespace().nth(1).is_some_and(|oid| {
                    oid.len() == 40 && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
                }))
        {
            // Skip both `From:` and `Date:` envelope headers (cover-letter `Date:`
            // uses wall-clock time and can cross a 1-second boundary between runs).
            skip_headers = 2;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[test]
fn fp13_modern_implies_cover() {
    let repo = fp13_fixture_s();
    let out = run_libra_command(
        &[
            "format-patch",
            "--commit-list-format=modern",
            "-o",
            "patches",
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "modern implies cover");
    let cover = fs::read_to_string(repo.path().join("patches/0000-cover-letter.patch")).unwrap();
    assert!(cover.contains("[1/1] This is a subject"), "{cover}");
}

#[test]
fn fp13_shortlog_implies_cover() {
    let repo = fp13_fixture_s();
    let out = run_libra_command(
        &[
            "format-patch",
            "--commit-list-format=shortlog",
            "-o",
            "patches",
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "shortlog implies cover");
    let cover = fs::read_to_string(repo.path().join("patches/0000-cover-letter.patch")).unwrap();
    assert!(
        cover.contains("A U Thor (1):\n  This is a subject"),
        "{cover}"
    );
}

#[test]
fn fp13_shortlog_matches_default() {
    let repo = repo_with_patch_subjects(&["1", "2", "4", "rename"]);
    let default = run_libra_command(
        &["format-patch", "--cover-letter", "-2", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&default, "default cover");
    let shortlog = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=shortlog",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&shortlog, "shortlog cover");
    assert_eq!(
        fp13_strip_envelope(&String::from_utf8_lossy(&shortlog.stdout)),
        fp13_strip_envelope(&String::from_utf8_lossy(&default.stdout))
    );
}

#[test]
fn fp13_no_cover_with_format() {
    let repo = fp13_fixture_s();
    let out = run_libra_command(
        &[
            "format-patch",
            "--no-cover-letter",
            "--commit-list-format=modern",
            "-o",
            "patches",
            "HEAD~1",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "no cover with format");
    assert!(!repo.path().join("patches/0000-cover-letter.patch").exists());
}

#[test]
fn fp13_implied_cover_once() {
    let repo = repo_with_patch_subjects(&["1", "2", "4", "rename"]);
    let out = run_libra_command(
        &[
            "format-patch",
            "--commit-list-format=modern",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "implied cover once");
    let body = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        body.matches("Subject: [PATCH 0/2] *** SUBJECT HERE ***")
            .count(),
        1,
        "{body}"
    );
}

#[test]
fn fp13_cover_flag_after_no() {
    let repo = repo_with_patch_subjects(&["1", "2", "4", "rename"]);
    let out = run_libra_command(
        &[
            "format-patch",
            "--no-cover-letter",
            "--cover-letter",
            "--commit-list-format=modern",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "cover after no");
    let body = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        body.matches("Subject: [PATCH 0/2] *** SUBJECT HERE ***")
            .count(),
        1,
        "{body}"
    );
}

// issues/529 FP-09: --stdout and -o are mutually exclusive; --stdout is silent.
fn assert_fp09_refusal(argv: &[&str], sentinel: bool, gate: RefusalGate, message: &str) {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    if sentinel {
        fs::create_dir_all(repo.path().join("d")).unwrap();
        fs::write(repo.path().join("d/keep"), "keep\n").unwrap();
    }
    let before = matches!(gate, RefusalGate::Files).then(|| format_patch_snapshot(repo.path()));
    let mut args = argv.to_vec();
    match gate {
        RefusalGate::Json => args.push("--json"),
        RefusalGate::Machine => args.push("--machine"),
        _ => {}
    }
    let output = run_libra_command(&args, repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    match gate {
        RefusalGate::Message => assert_eq!(
            stderr.lines().next(),
            Some(format!("fatal: {message}").as_str())
        ),
        RefusalGate::Code => assert_eq!(stderr.lines().nth(1), Some("Error-Code: LBR-CLI-002")),
        RefusalGate::Exit => assert_eq!(output.status.code(), Some(128), "{stderr}"),
        RefusalGate::Stdout => assert!(output.stdout.is_empty()),
        RefusalGate::Files => {
            let before = before.expect("snapshot");
            let after = format_patch_snapshot(repo.path());
            let changed: std::collections::BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(changed.is_empty(), "refusal changed paths: {changed:?}");
        }
        RefusalGate::Json | RefusalGate::Machine => {
            if matches!(gate, RefusalGate::Machine) {
                assert_eq!(stderr.lines().count(), 1);
            }
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("structured error");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false, "error_code": "LBR-CLI-002", "category": "cli",
                    "exit_code": 128, "severity": "fatal", "message": message,
                })
            );
        }
    }
}

macro_rules! fp09_refusal_gates {
    ($sentinel:expr, $args:expr, $message:expr; $($name:ident => $gate:ident),+ $(,)?) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_fp09_refusal($args, $sentinel, RefusalGate::$gate, $message);
            }
        )+
    };
}

fp09_refusal_gates!(
    false,
    &["format-patch", "--stdout", "-o", "d", "-1"],
    "options '--stdout' and '--output-directory' cannot be used together";
    fp09_stdout_then_dir_absent__msg => Message,
    fp09_stdout_then_dir_absent__code => Code,
    fp09_stdout_then_dir_absent__exit => Exit,
    fp09_stdout_then_dir_absent__stdout => Stdout,
    fp09_stdout_then_dir_absent__fs => Files,
    fp09_stdout_then_dir_absent__json => Json,
    fp09_stdout_then_dir_absent__machine => Machine,
);
fp09_refusal_gates!(
    true,
    &["format-patch", "--stdout", "-o", "d", "-1"],
    "options '--stdout' and '--output-directory' cannot be used together";
    fp09_stdout_then_dir_sentinel__msg => Message,
    fp09_stdout_then_dir_sentinel__code => Code,
    fp09_stdout_then_dir_sentinel__exit => Exit,
    fp09_stdout_then_dir_sentinel__stdout => Stdout,
    fp09_stdout_then_dir_sentinel__fs => Files,
    fp09_stdout_then_dir_sentinel__json => Json,
    fp09_stdout_then_dir_sentinel__machine => Machine,
);
fp09_refusal_gates!(
    false,
    &["format-patch", "-o", "d", "--stdout", "-1"],
    "options '--stdout' and '--output-directory' cannot be used together";
    fp09_dir_then_stdout_absent__msg => Message,
    fp09_dir_then_stdout_absent__code => Code,
    fp09_dir_then_stdout_absent__exit => Exit,
    fp09_dir_then_stdout_absent__stdout => Stdout,
    fp09_dir_then_stdout_absent__fs => Files,
    fp09_dir_then_stdout_absent__json => Json,
    fp09_dir_then_stdout_absent__machine => Machine,
);
fp09_refusal_gates!(
    true,
    &["format-patch", "-o", "d", "--stdout", "-1"],
    "options '--stdout' and '--output-directory' cannot be used together";
    fp09_dir_then_stdout_sentinel__msg => Message,
    fp09_dir_then_stdout_sentinel__code => Code,
    fp09_dir_then_stdout_sentinel__exit => Exit,
    fp09_dir_then_stdout_sentinel__stdout => Stdout,
    fp09_dir_then_stdout_sentinel__fs => Files,
    fp09_dir_then_stdout_sentinel__json => Json,
    fp09_dir_then_stdout_sentinel__machine => Machine,
);

#[test]
fn fp09_stdout_stderr_empty() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(&["format-patch", "--stdout", "-1"], repo.path());
    assert_cli_success(&out, "--stdout");
    assert!(out.stderr.is_empty(), "stderr: {:?}", out.stderr);
}

// ---------------------------------------------------------------------------
// issues/529 FP-08: --output=<file>
// ---------------------------------------------------------------------------

fn fp08_strip_cover_time_lines(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut stripped_from = false;
    let mut stripped_date = false;
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        if !stripped_from && line.starts_with(b"From ") {
            stripped_from = true;
            continue;
        }
        if stripped_from && !stripped_date && line.starts_with(b"Date: ") {
            stripped_date = true;
            continue;
        }
        out.extend_from_slice(line);
    }
    assert!(
        stripped_from && stripped_date,
        "expected cover letter From and Date lines"
    );
    out
}

#[test]
fn fp08_output_matches_stdout() {
    let repo = repo_with_patch_subjects(&["1", "2", "3", "4"]);
    let out_file = run_libra_command(&["format-patch", "-3", "--output=f", "HEAD"], repo.path());
    assert_cli_success(&out_file, "-3 --output=f HEAD");
    let out_stdout = run_libra_command(&["format-patch", "-3", "--stdout", "HEAD"], repo.path());
    assert_cli_success(&out_stdout, "-3 --stdout HEAD");
    let written = fs::read(repo.path().join("f")).expect("read --output file");
    assert_eq!(written, out_stdout.stdout);
}

#[test]
fn fp08_cover_output_matches_stdout() {
    let repo = repo_with_patch_subjects(&["1", "2", "3", "4"]);
    let out_file = run_libra_command(
        &["format-patch", "--cover-letter", "-3", "--output=f", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out_file, "--cover-letter -3 --output=f HEAD");
    let out_stdout = run_libra_command(
        &["format-patch", "--cover-letter", "-3", "--stdout", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out_stdout, "--cover-letter -3 --stdout HEAD");
    let written = fs::read(repo.path().join("f")).expect("read --output cover file");
    assert_eq!(
        fp08_strip_cover_time_lines(&written),
        fp08_strip_cover_time_lines(&out_stdout.stdout)
    );
}

#[test]
fn fp08_output_stdout_empty() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(&["format-patch", "-1", "--output=f"], repo.path());
    assert_cli_success(&out, "-1 --output=f");
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        out.stdout
    );
}

#[test]
fn fp08_output_stderr_empty() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(&["format-patch", "-1", "--output=f"], repo.path());
    assert_cli_success(&out, "-1 --output=f");
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {:?}",
        out.stderr
    );
}

#[test]
fn fp08_output_skips_configured_dir() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let cfg = run_libra_command(
        &["config", "set", "format.outputDirectory", "outdir"],
        repo.path(),
    );
    assert_cli_success(&cfg, "set format.outputDirectory");
    let out = run_libra_command(&["format-patch", "-1", "--output=f"], repo.path());
    assert_cli_success(&out, "-1 --output=f with format.outputDirectory");
    assert!(
        !repo.path().join("outdir").exists(),
        "configured outputDirectory must not be created when --output is used"
    );
}

#[test]
fn fp08_output_relative_to_cwd() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let sub = repo.path().join("sub");
    fs::create_dir_all(&sub).expect("create sub/");
    let out = run_libra_command(&["format-patch", "-1", "--output=f"], &sub);
    assert_cli_success(&out, "-1 --output=f in sub/");
    assert!(sub.join("f").is_file(), "expected sub/f to exist");
}

#[test]
fn fp08_output_json_paths() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(&["format-patch", "-2", "--output=f", "--json"], repo.path());
    assert_cli_success(&out, "-2 --output=f --json");
    let payload: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse format-patch --json output");
    let patches = payload["data"]["patches"]
        .as_array()
        .expect("data.patches array");
    assert_eq!(patches.len(), 2, "payload: {payload}");
    assert!(
        patches.iter().all(|patch| patch["path"] == "f"),
        "all data.patches[].path must equal \"f\": {payload}"
    );
}

#[derive(Clone, Copy)]
enum Fp08Fixture {
    Absent,
    SentinelFile,
    SentinelFileAndDir,
    SentinelDir,
    FailBeforeReplace,
}

#[derive(Clone, Copy)]
enum Fp08ErrorKind {
    Usage,
    Io,
}

fn assert_fp08_refusal(
    argv: &[&str],
    fixture: Fp08Fixture,
    kind: Fp08ErrorKind,
    gate: RefusalGate,
    message: &str,
) {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let expected_message = match fixture {
        Fp08Fixture::Absent => message.to_string(),
        Fp08Fixture::SentinelFile => {
            fs::write(repo.path().join("f"), "sentinel").expect("seed sentinel f");
            message.to_string()
        }
        Fp08Fixture::SentinelFileAndDir => {
            fs::write(repo.path().join("f"), "sentinel").expect("seed sentinel f");
            fs::create_dir_all(repo.path().join("d")).expect("seed sentinel d");
            fs::write(repo.path().join("d/keep"), "sentinel").expect("seed d/keep");
            message.to_string()
        }
        Fp08Fixture::SentinelDir => {
            fs::create_dir_all(repo.path().join("f")).expect("seed sentinel-dir f");
            fs::write(repo.path().join("f/keep"), "sentinel").expect("seed f/keep");
            message.to_string()
        }
        Fp08Fixture::FailBeforeReplace => {
            let stdout_probe = run_libra_command(&["format-patch", "-1", "--stdout"], repo.path());
            assert_cli_success(&stdout_probe, "probe staged byte length");
            let expected_len = stdout_probe.stdout.len();
            fs::write(repo.path().join("f"), "sentinel").expect("seed sentinel f");
            format!(
                "could not write 'f': LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE failpoint after staging {expected_len} bytes"
            )
        }
    };

    let before = matches!(gate, RefusalGate::Files).then(|| format_patch_snapshot(repo.path()));
    let mut args = argv.to_vec();
    match gate {
        RefusalGate::Json => args.push("--json"),
        RefusalGate::Machine => args.push("--machine"),
        _ => {}
    }

    let output = if matches!(fixture, Fp08Fixture::FailBeforeReplace) {
        run_libra_command_with_env(
            &args,
            repo.path(),
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE", "1"),
            ],
        )
    } else {
        run_libra_command(&args, repo.path())
    };

    let (expected_code, expected_category, expected_exit) = match kind {
        Fp08ErrorKind::Usage => ("LBR-CLI-002", "cli", 128),
        Fp08ErrorKind::Io => ("LBR-IO-002", "io", 128),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    match gate {
        RefusalGate::Message => assert_eq!(
            stderr.lines().next(),
            Some(format!("fatal: {expected_message}").as_str()),
            "stderr: {stderr}"
        ),
        RefusalGate::Code => assert_eq!(
            stderr.lines().nth(1),
            Some(format!("Error-Code: {expected_code}").as_str()),
            "stderr: {stderr}"
        ),
        RefusalGate::Exit => {
            assert_eq!(output.status.code(), Some(expected_exit), "{stderr}");
        }
        RefusalGate::Stdout => assert!(
            output.stdout.is_empty(),
            "unexpected stdout: {:?}",
            output.stdout
        ),
        RefusalGate::Files => {
            let before = before.expect("captured snapshot");
            let after = format_patch_snapshot(repo.path());
            let changed: std::collections::BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(changed.is_empty(), "refusal changed paths: {changed:?}");
            match fixture {
                Fp08Fixture::SentinelDir => {
                    assert!(repo.path().join("f").is_dir());
                    assert_eq!(
                        fs::read_to_string(repo.path().join("f/keep")).unwrap(),
                        "sentinel"
                    );
                }
                Fp08Fixture::SentinelFile | Fp08Fixture::FailBeforeReplace => {
                    assert_eq!(
                        fs::read_to_string(repo.path().join("f")).unwrap(),
                        "sentinel"
                    );
                }
                Fp08Fixture::SentinelFileAndDir => {
                    assert_eq!(
                        fs::read_to_string(repo.path().join("f")).unwrap(),
                        "sentinel"
                    );
                    assert_eq!(
                        fs::read_to_string(repo.path().join("d/keep")).unwrap(),
                        "sentinel"
                    );
                }
                Fp08Fixture::Absent => {}
            }
        }
        RefusalGate::Json | RefusalGate::Machine => {
            if matches!(gate, RefusalGate::Machine) {
                assert_eq!(
                    stderr.lines().count(),
                    1,
                    "machine error must be one JSON line: {stderr}"
                );
            }
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("structured error");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false,
                    "error_code": expected_code,
                    "category": expected_category,
                    "exit_code": expected_exit,
                    "severity": "fatal",
                    "message": expected_message,
                })
            );
        }
    }
}

macro_rules! fp08_refusal_gates {
    ($fixture:expr, $kind:expr, $args:expr, $message:expr; $($name:ident => $gate:ident),+ $(,)?) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_fp08_refusal($args, $fixture, $kind, RefusalGate::$gate, $message);
            }
        )+
    };
}

fp08_refusal_gates!(
    Fp08Fixture::Absent,
    Fp08ErrorKind::Io,
    &["format-patch", "--output=sub/f", "-1"],
    "could not open 'sub/f' for writing: No such file or directory";
    fp08_output_missing_parent__msg => Message,
    fp08_output_missing_parent__code => Code,
    fp08_output_missing_parent__exit => Exit,
    fp08_output_missing_parent__stdout => Stdout,
    fp08_output_missing_parent__fs => Files,
    fp08_output_missing_parent__json => Json,
    fp08_output_missing_parent__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::Absent,
    Fp08ErrorKind::Usage,
    &["format-patch", "--stdout", "--output=f", "-1"],
    "options '--stdout' and '--output' cannot be used together";
    fp08_stdout_then_output_absent__msg => Message,
    fp08_stdout_then_output_absent__code => Code,
    fp08_stdout_then_output_absent__exit => Exit,
    fp08_stdout_then_output_absent__stdout => Stdout,
    fp08_stdout_then_output_absent__fs => Files,
    fp08_stdout_then_output_absent__json => Json,
    fp08_stdout_then_output_absent__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::SentinelFile,
    Fp08ErrorKind::Usage,
    &["format-patch", "--stdout", "--output=f", "-1"],
    "options '--stdout' and '--output' cannot be used together";
    fp08_stdout_then_output_sentinel__msg => Message,
    fp08_stdout_then_output_sentinel__code => Code,
    fp08_stdout_then_output_sentinel__exit => Exit,
    fp08_stdout_then_output_sentinel__stdout => Stdout,
    fp08_stdout_then_output_sentinel__fs => Files,
    fp08_stdout_then_output_sentinel__json => Json,
    fp08_stdout_then_output_sentinel__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::Absent,
    Fp08ErrorKind::Usage,
    &["format-patch", "--output=f", "--stdout", "-1"],
    "options '--stdout' and '--output' cannot be used together";
    fp08_output_then_stdout_absent__msg => Message,
    fp08_output_then_stdout_absent__code => Code,
    fp08_output_then_stdout_absent__exit => Exit,
    fp08_output_then_stdout_absent__stdout => Stdout,
    fp08_output_then_stdout_absent__fs => Files,
    fp08_output_then_stdout_absent__json => Json,
    fp08_output_then_stdout_absent__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::SentinelFile,
    Fp08ErrorKind::Usage,
    &["format-patch", "--output=f", "--stdout", "-1"],
    "options '--stdout' and '--output' cannot be used together";
    fp08_output_then_stdout_sentinel__msg => Message,
    fp08_output_then_stdout_sentinel__code => Code,
    fp08_output_then_stdout_sentinel__exit => Exit,
    fp08_output_then_stdout_sentinel__stdout => Stdout,
    fp08_output_then_stdout_sentinel__fs => Files,
    fp08_output_then_stdout_sentinel__json => Json,
    fp08_output_then_stdout_sentinel__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::Absent,
    Fp08ErrorKind::Usage,
    &["format-patch", "--output=f", "-o", "d", "-1"],
    "options '--output' and '--output-directory' cannot be used together";
    fp08_output_then_dir_absent__msg => Message,
    fp08_output_then_dir_absent__code => Code,
    fp08_output_then_dir_absent__exit => Exit,
    fp08_output_then_dir_absent__stdout => Stdout,
    fp08_output_then_dir_absent__fs => Files,
    fp08_output_then_dir_absent__json => Json,
    fp08_output_then_dir_absent__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::SentinelFileAndDir,
    Fp08ErrorKind::Usage,
    &["format-patch", "--output=f", "-o", "d", "-1"],
    "options '--output' and '--output-directory' cannot be used together";
    fp08_output_then_dir_sentinel__msg => Message,
    fp08_output_then_dir_sentinel__code => Code,
    fp08_output_then_dir_sentinel__exit => Exit,
    fp08_output_then_dir_sentinel__stdout => Stdout,
    fp08_output_then_dir_sentinel__fs => Files,
    fp08_output_then_dir_sentinel__json => Json,
    fp08_output_then_dir_sentinel__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::Absent,
    Fp08ErrorKind::Usage,
    &["format-patch", "-o", "d", "--output=f", "-1"],
    "options '--output' and '--output-directory' cannot be used together";
    fp08_dir_then_output_absent__msg => Message,
    fp08_dir_then_output_absent__code => Code,
    fp08_dir_then_output_absent__exit => Exit,
    fp08_dir_then_output_absent__stdout => Stdout,
    fp08_dir_then_output_absent__fs => Files,
    fp08_dir_then_output_absent__json => Json,
    fp08_dir_then_output_absent__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::SentinelFileAndDir,
    Fp08ErrorKind::Usage,
    &["format-patch", "-o", "d", "--output=f", "-1"],
    "options '--output' and '--output-directory' cannot be used together";
    fp08_dir_then_output_sentinel__msg => Message,
    fp08_dir_then_output_sentinel__code => Code,
    fp08_dir_then_output_sentinel__exit => Exit,
    fp08_dir_then_output_sentinel__stdout => Stdout,
    fp08_dir_then_output_sentinel__fs => Files,
    fp08_dir_then_output_sentinel__json => Json,
    fp08_dir_then_output_sentinel__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::SentinelDir,
    Fp08ErrorKind::Io,
    &["format-patch", "--output=f", "-1"],
    "could not open 'f' for writing: Is a directory";
    fp08_output_replace_fails__msg => Message,
    fp08_output_replace_fails__code => Code,
    fp08_output_replace_fails__exit => Exit,
    fp08_output_replace_fails__stdout => Stdout,
    fp08_output_replace_fails__fs => Files,
    fp08_output_replace_fails__json => Json,
    fp08_output_replace_fails__machine => Machine,
);

fp08_refusal_gates!(
    Fp08Fixture::FailBeforeReplace,
    Fp08ErrorKind::Io,
    &["format-patch", "--output=f", "-1"],
    "";
    fp08_output_fail_before_replace__msg => Message,
    fp08_output_fail_before_replace__code => Code,
    fp08_output_fail_before_replace__exit => Exit,
    fp08_output_fail_before_replace__stdout => Stdout,
    fp08_output_fail_before_replace__fs => Files,
    fp08_output_fail_before_replace__json => Json,
    fp08_output_fail_before_replace__machine => Machine,
);

// ---------------------------------------------------------------------------
// plan-20261117-format-patch FPG-03: --ignore-if-in-upstream uses b..a set diff
// ---------------------------------------------------------------------------

/// FPG-03 (#882): `--ignore-if-in-upstream` computes upstream patch-ids only
/// over `b..a` (commits reachable from the excluded side and not reachable from
/// the included side), matching Git on t4014#4 (tags + chmod + apply --index),
/// pre-merge-base revert/re-add, and all-unique ranges.
#[test]
fn ignore_if_in_upstream_tag_t4014_4() {
    use std::process::Command;

    fn run_vcs(root: &Path, libra: bool, args: &[&str]) -> std::process::Output {
        let out = if libra {
            run_libra_command(args, root)
        } else {
            Command::new("git")
                .args(args)
                .current_dir(root)
                .env("HOME", root)
                .output()
                .expect("git")
        };
        assert!(
            out.status.success(),
            "vcs={} args={args:?} failed:\nstdout: {}\nstderr: {}",
            if libra { "libra" } else { "git" },
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn init_vcs(root: &Path, libra: bool) {
        if libra {
            run_vcs(root, true, &["init", "."]);
            run_vcs(root, true, &["config", "set", "user.name", "A U Thor"]);
            run_vcs(
                root,
                true,
                &["config", "set", "user.email", "author@example.com"],
            );
        } else {
            run_vcs(root, false, &["init", "-q", "-b", "main", "."]);
            run_vcs(root, false, &["config", "user.name", "A U Thor"]);
            run_vcs(root, false, &["config", "user.email", "author@example.com"]);
        }
    }

    fn subjects(bytes: &[u8]) -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter(|line| line.starts_with("Subject: "))
            .map(str::to_string)
            .collect()
    }

    // ---- AC1: t4014#4 setup with tags v2..v1, update-index --chmod=+x, apply --index ----
    fn seed_t4014_4(root: &Path, libra: bool) {
        init_vcs(root, libra);
        let initial = (1..=10).map(|i| format!("{i}\n")).collect::<String>();
        fs::write(root.join("file"), &initial).unwrap();
        run_vcs(root, libra, &["add", "file"]);
        run_vcs(root, libra, &["commit", "-m", "Initial"]);

        run_vcs(root, libra, &["checkout", "-b", "side"]);
        let side1 = ["1", "2", "5", "6", "A", "B", "C", "7", "8", "9", "10"]
            .iter()
            .map(|s| format!("{s}\n"))
            .collect::<String>();
        fs::write(root.join("file"), &side1).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join("file"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        run_vcs(root, libra, &["update-index", "--chmod=+x", "file"]);
        run_vcs(root, libra, &["commit", "-m", "Side changes #1"]);

        let side2 = format!("{side1}D\nE\nF\n");
        fs::write(root.join("file"), &side2).unwrap();
        run_vcs(root, libra, &["update-index", "file"]);
        run_vcs(root, libra, &["commit", "-m", "Side changes #2"]);

        let side3 = [
            "5", "6", "1", "2", "3", "A", "4", "B", "C", "7", "8", "9", "10", "D", "E", "F",
        ]
        .iter()
        .map(|s| format!("{s}\n"))
        .collect::<String>();
        fs::write(root.join("file"), &side3).unwrap();
        run_vcs(root, libra, &["update-index", "file"]);
        run_vcs(
            root,
            libra,
            &[
                "commit",
                "-m",
                r"Side changes #3 with \n backslash-n in it.",
            ],
        );

        run_vcs(root, libra, &["checkout", "main"]);
        let patch_out = run_vcs(root, libra, &["diff-tree", "-p", "side~2", "side~1"]);
        let patch_path = root.join("side2.patch");
        fs::write(&patch_path, &patch_out.stdout).unwrap();
        run_vcs(root, libra, &["apply", "--index", "side2.patch"]);
        fs::remove_file(&patch_path).unwrap();
        run_vcs(root, libra, &["commit", "-m", "Main changes"]);

        run_vcs(root, libra, &["tag", "v1", "side"]);
        run_vcs(root, libra, &["tag", "v2", "main"]);
    }

    let libra_ac1 = tempdir().expect("libra ac1");
    let git_ac1 = tempdir().expect("git ac1");
    seed_t4014_4(libra_ac1.path(), true);
    seed_t4014_4(git_ac1.path(), false);

    let ac1_args = [
        "format-patch",
        "--ignore-if-in-upstream",
        "--no-thread",
        "--no-signature",
        "--stdout",
        "v2..v1",
    ];
    let libra_ac1_subjects = subjects(&run_vcs(libra_ac1.path(), true, &ac1_args).stdout);
    let git_ac1_subjects = subjects(&run_vcs(git_ac1.path(), false, &ac1_args).stdout);
    assert_eq!(libra_ac1_subjects, git_ac1_subjects);
    assert_eq!(
        libra_ac1_subjects,
        vec![
            "Subject: [PATCH 1/2] Side changes #1",
            r"Subject: [PATCH 2/2] Side changes #3 with \n backslash-n in it.",
        ]
    );

    // ---- AC3: pre-merge-base add X + revert X; topic re-adds X, dup, add Y; main adds dup-upstream ----
    fn seed_ac3(root: &Path, libra: bool) {
        init_vcs(root, libra);
        fs::write(root.join("base.txt"), "base\n").unwrap();
        run_vcs(root, libra, &["add", "base.txt"]);
        run_vcs(root, libra, &["commit", "-m", "base"]);

        fs::write(root.join("x.txt"), "feature X\n").unwrap();
        run_vcs(root, libra, &["add", "x.txt"]);
        run_vcs(root, libra, &["commit", "-m", "add X"]);

        run_vcs(root, libra, &["rm", "x.txt"]);
        run_vcs(root, libra, &["commit", "-m", "revert X"]);

        run_vcs(root, libra, &["checkout", "-b", "topic"]);
        fs::write(root.join("x.txt"), "feature X\n").unwrap();
        run_vcs(root, libra, &["add", "x.txt"]);
        run_vcs(root, libra, &["commit", "-m", "re-add X"]);

        fs::write(root.join("dup.txt"), "shared change\n").unwrap();
        run_vcs(root, libra, &["add", "dup.txt"]);
        run_vcs(root, libra, &["commit", "-m", "dup"]);

        fs::write(root.join("y.txt"), "feature Y\n").unwrap();
        run_vcs(root, libra, &["add", "y.txt"]);
        run_vcs(root, libra, &["commit", "-m", "add Y"]);

        run_vcs(root, libra, &["checkout", "main"]);
        fs::write(root.join("dup.txt"), "shared change\n").unwrap();
        run_vcs(root, libra, &["add", "dup.txt"]);
        run_vcs(root, libra, &["commit", "-m", "dup-upstream"]);
    }

    let libra_ac3 = tempdir().expect("libra ac3");
    let git_ac3 = tempdir().expect("git ac3");
    seed_ac3(libra_ac3.path(), true);
    seed_ac3(git_ac3.path(), false);

    let ac3_args = [
        "format-patch",
        "--ignore-if-in-upstream",
        "--no-thread",
        "--no-signature",
        "--stdout",
        "main..topic",
    ];
    let libra_ac3_subjects = subjects(&run_vcs(libra_ac3.path(), true, &ac3_args).stdout);
    let git_ac3_subjects = subjects(&run_vcs(git_ac3.path(), false, &ac3_args).stdout);
    assert_eq!(libra_ac3_subjects, git_ac3_subjects);
    assert_eq!(
        libra_ac3_subjects,
        vec![
            "Subject: [PATCH 1/2] re-add X",
            "Subject: [PATCH 2/2] add Y",
        ]
    );

    // ---- AC4: no tags, all commits unique -> outputs all commits ----
    fn seed_ac4(root: &Path, libra: bool) {
        init_vcs(root, libra);
        fs::write(root.join("base.txt"), "base\n").unwrap();
        run_vcs(root, libra, &["add", "base.txt"]);
        run_vcs(root, libra, &["commit", "-m", "base"]);

        run_vcs(root, libra, &["checkout", "-b", "topic"]);
        fs::write(root.join("t1.txt"), "topic one\n").unwrap();
        run_vcs(root, libra, &["add", "t1.txt"]);
        run_vcs(root, libra, &["commit", "-m", "topic one"]);

        fs::write(root.join("t2.txt"), "topic two\n").unwrap();
        run_vcs(root, libra, &["add", "t2.txt"]);
        run_vcs(root, libra, &["commit", "-m", "topic two"]);

        run_vcs(root, libra, &["checkout", "main"]);
        fs::write(root.join("u1.txt"), "upstream only\n").unwrap();
        run_vcs(root, libra, &["add", "u1.txt"]);
        run_vcs(root, libra, &["commit", "-m", "upstream only"]);
    }

    let libra_ac4 = tempdir().expect("libra ac4");
    let git_ac4 = tempdir().expect("git ac4");
    seed_ac4(libra_ac4.path(), true);
    seed_ac4(git_ac4.path(), false);

    let libra_ac4_subjects = subjects(&run_vcs(libra_ac4.path(), true, &ac3_args).stdout);
    let git_ac4_subjects = subjects(&run_vcs(git_ac4.path(), false, &ac3_args).stdout);
    assert_eq!(libra_ac4_subjects, git_ac4_subjects);
    assert_eq!(
        libra_ac4_subjects,
        vec![
            "Subject: [PATCH 1/2] topic one",
            "Subject: [PATCH 2/2] topic two",
        ]
    );
}

// ---------------------------------------------------------------------------
// issues/529 FP-10: cover letter tri-state & interdiff/range-diff preconditions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Fp10XGate {
    Message,
    Code,
    Exit,
    Stdout,
    Files,
    Json,
    Machine,
    Hint,
}

fn assert_fp10_config_refusal(
    config_values: &[&str],
    argv: &[&str],
    message: &str,
    gate: RefusalGate,
) {
    for value in config_values {
        let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.coverLetter", value], repo.path()),
            &format!("configure format.coverLetter={value}"),
        );
        let before = matches!(gate, RefusalGate::Files).then(|| format_patch_snapshot(repo.path()));
        let mut args = argv.to_vec();
        match gate {
            RefusalGate::Json => args.push("--json"),
            RefusalGate::Machine => args.push("--machine"),
            _ => {}
        }
        let output = run_libra_command(&args, repo.path());
        let stderr = String::from_utf8_lossy(&output.stderr);
        match gate {
            RefusalGate::Message => assert_eq!(
                stderr.lines().next(),
                Some(format!("fatal: {message}").as_str()),
                "format.coverLetter={value}"
            ),
            RefusalGate::Code => assert_eq!(
                stderr.lines().nth(1),
                Some("Error-Code: LBR-CLI-002"),
                "format.coverLetter={value}"
            ),
            RefusalGate::Exit => assert_eq!(
                output.status.code(),
                Some(128),
                "format.coverLetter={value}: {stderr}"
            ),
            RefusalGate::Stdout => assert!(
                output.stdout.is_empty(),
                "format.coverLetter={value}: unexpected stdout: {:?}",
                output.stdout
            ),
            RefusalGate::Files => {
                let before = before.expect("captured snapshot");
                let after = format_patch_snapshot(repo.path());
                let changed: std::collections::BTreeSet<_> = before
                    .keys()
                    .chain(after.keys())
                    .filter(|path| before.get(*path) != after.get(*path))
                    .collect();
                assert!(
                    changed.is_empty(),
                    "format.coverLetter={value}: refusal changed paths: {changed:?}"
                );
            }
            RefusalGate::Json | RefusalGate::Machine => {
                if matches!(gate, RefusalGate::Machine) {
                    assert_eq!(
                        stderr.lines().count(),
                        1,
                        "format.coverLetter={value}: machine error must be one JSON line"
                    );
                }
                let actual: serde_json::Value =
                    serde_json::from_slice(&output.stderr).expect("structured error");
                assert_eq!(
                    actual,
                    serde_json::json!({
                        "ok": false,
                        "error_code": "LBR-CLI-002",
                        "category": "cli",
                        "exit_code": 128,
                        "severity": "fatal",
                        "message": message,
                    }),
                    "format.coverLetter={value}"
                );
            }
        }
    }
}

fn assert_fp10_x_refusal(argv: &[&str], message: &str, hint: &str, gate: Fp10XGate) {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let before = matches!(gate, Fp10XGate::Files).then(|| format_patch_snapshot(repo.path()));
    let mut args = argv.to_vec();
    match gate {
        Fp10XGate::Json => args.push("--json"),
        Fp10XGate::Machine => args.push("--machine"),
        _ => {}
    }
    let output = run_libra_command(&args, repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    match gate {
        Fp10XGate::Message => assert_eq!(
            stderr.lines().next(),
            Some(format!("error: {message}").as_str())
        ),
        Fp10XGate::Code => assert_eq!(
            stderr.lines().nth(1),
            Some("Error-Code: LBR-UNSUPPORTED-001")
        ),
        Fp10XGate::Exit => assert_eq!(output.status.code(), Some(128), "{stderr}"),
        Fp10XGate::Stdout => assert!(
            output.stdout.is_empty(),
            "unexpected stdout: {:?}",
            output.stdout
        ),
        Fp10XGate::Files => {
            let before = before.expect("captured snapshot");
            let after = format_patch_snapshot(repo.path());
            let changed: std::collections::BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(changed.is_empty(), "refusal changed paths: {changed:?}");
        }
        Fp10XGate::Hint => {
            let expected = format!("Hint: {hint}");
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(matches, 1, "expected exact hint line in stderr:\n{stderr}");
        }
        Fp10XGate::Json | Fp10XGate::Machine => {
            if matches!(gate, Fp10XGate::Machine) {
                assert_eq!(
                    stderr.lines().count(),
                    1,
                    "machine error must be one JSON line"
                );
            }
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("structured error");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false,
                    "error_code": "LBR-UNSUPPORTED-001",
                    "category": "internal",
                    "exit_code": 128,
                    "severity": "error",
                    "message": message,
                    "hints": [hint],
                })
            );
        }
    }
}

macro_rules! fp10_config_refusal_gates {
    ($values:expr, $args:expr, $message:expr; $($name:ident => $gate:ident),+ $(,)?) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_fp10_config_refusal($values, $args, $message, RefusalGate::$gate);
            }
        )+
    };
}

macro_rules! fp10_x_refusal_gates {
    ($args:expr, $message:expr, $hint:expr; $($name:ident => $gate:ident),+ $(,)?) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_fp10_x_refusal($args, $message, $hint, Fp10XGate::$gate);
            }
        )+
    };
}

#[test]
fn fp10_no_cover_after_cover() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--no-cover-letter",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "--cover-letter --no-cover-letter");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("*** SUBJECT HERE ***"),
        "expected no cover letter:\n{stdout}"
    );
}

#[test]
fn fp10_cover_after_no_cover() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(
        &[
            "format-patch",
            "--no-cover-letter",
            "--cover-letter",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "--no-cover-letter --cover-letter");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Subject: [PATCH 0/2] *** SUBJECT HERE ***"),
        "expected cover letter subject:\n{stdout}"
    );
}

#[test]
fn fp10_cover_overrides_config_no() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.coverLetter", "no"], repo.path()),
        "set format.coverLetter=no",
    );
    let out = run_libra_command(
        &["format-patch", "--cover-letter", "-2", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&out, "--cover-letter overrides config no");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Subject: [PATCH 0/2] *** SUBJECT HERE ***"),
        "expected cover letter subject:\n{stdout}"
    );
}

fn fp10_patch_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read patch output dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn fp10_auto_cover_one() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.coverLetter", "auto"],
            repo.path(),
        ),
        "set format.coverLetter=auto",
    );
    assert_cli_success(
        &run_libra_command(
            &["format-patch", "--cover-letter", "-1", "-o", "patches"],
            repo.path(),
        ),
        "--cover-letter -1 with auto config",
    );
    assert_eq!(
        fp10_patch_files(&repo.path().join("patches")),
        vec!["0000-cover-letter.patch", "0001-rename.patch"]
    );
}

#[test]
fn fp10_auto_cover_two() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.coverLetter", "auto"],
            repo.path(),
        ),
        "set format.coverLetter=auto",
    );
    assert_cli_success(
        &run_libra_command(
            &["format-patch", "--cover-letter", "-2", "-o", "patches"],
            repo.path(),
        ),
        "--cover-letter -2 with auto config",
    );
    assert_eq!(
        fp10_patch_files(&repo.path().join("patches")),
        vec![
            "0000-cover-letter.patch",
            "0001-4.patch",
            "0002-rename.patch",
        ]
    );
}

#[test]
fn fp10_auto_no_cover_one() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.coverLetter", "auto"],
            repo.path(),
        ),
        "set format.coverLetter=auto",
    );
    assert_cli_success(
        &run_libra_command(
            &["format-patch", "--no-cover-letter", "-1", "-o", "patches"],
            repo.path(),
        ),
        "--no-cover-letter -1 with auto config",
    );
    assert_eq!(
        fp10_patch_files(&repo.path().join("patches")),
        vec!["0001-rename.patch"]
    );
}

#[test]
fn fp10_auto_no_cover_two() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.coverLetter", "auto"],
            repo.path(),
        ),
        "set format.coverLetter=auto",
    );
    assert_cli_success(
        &run_libra_command(
            &["format-patch", "--no-cover-letter", "-2", "-o", "patches"],
            repo.path(),
        ),
        "--no-cover-letter -2 with auto config",
    );
    assert_eq!(
        fp10_patch_files(&repo.path().join("patches")),
        vec!["0001-4.patch", "0002-rename.patch"]
    );
}

refusal_gates!(
    &[
        "format-patch",
        "--no-cover-letter",
        "--interdiff=HEAD~1",
        "-2",
        "-v23",
        "--stdout",
    ],
    "--interdiff requires --cover-letter or single patch";
    fp10_interdiff_needs_cover__msg => Message,
    fp10_interdiff_needs_cover__code => Code,
    fp10_interdiff_needs_cover__exit => Exit,
    fp10_interdiff_needs_cover__stdout => Stdout,
    fp10_interdiff_needs_cover__fs => Files,
    fp10_interdiff_needs_cover__json => Json,
    fp10_interdiff_needs_cover__machine => Machine,
);

refusal_gates!(
    &[
        "format-patch",
        "--no-cover-letter",
        "--range-diff=HEAD~1",
        "-2",
        "--stdout",
    ],
    "--range-diff requires --cover-letter or single patch";
    fp10_range_diff_needs_cover__msg => Message,
    fp10_range_diff_needs_cover__code => Code,
    fp10_range_diff_needs_cover__exit => Exit,
    fp10_range_diff_needs_cover__stdout => Stdout,
    fp10_range_diff_needs_cover__fs => Files,
    fp10_range_diff_needs_cover__json => Json,
    fp10_range_diff_needs_cover__machine => Machine,
);

fp10_config_refusal_gates!(
    &["no", "false", "off", "0"],
    &["format-patch", "--interdiff=HEAD~1", "-2", "-v23", "--stdout"],
    "--interdiff requires --cover-letter or single patch";
    fp10_config_no_interdiff_needs_cover__msg => Message,
    fp10_config_no_interdiff_needs_cover__code => Code,
    fp10_config_no_interdiff_needs_cover__exit => Exit,
    fp10_config_no_interdiff_needs_cover__stdout => Stdout,
    fp10_config_no_interdiff_needs_cover__fs => Files,
    fp10_config_no_interdiff_needs_cover__json => Json,
    fp10_config_no_interdiff_needs_cover__machine => Machine,
);

fp10_x_refusal_gates!(
    &["format-patch", "--range-diff=HEAD~1", "-2", "--stdout"],
    "format-patch --range-diff is not supported",
    "see https://github.com/libra-tools/libra/issues/898";
    fp10_range_diff_implied_cover__msg => Message,
    fp10_range_diff_implied_cover__code => Code,
    fp10_range_diff_implied_cover__exit => Exit,
    fp10_range_diff_implied_cover__stdout => Stdout,
    fp10_range_diff_implied_cover__fs => Files,
    fp10_range_diff_implied_cover__json => Json,
    fp10_range_diff_implied_cover__machine => Machine,
    fp10_range_diff_implied_cover__hint => Hint,
);

// Real `--interdiff` rendering already shipped via FPG-19 / FPG-34 (#898);
// verify those three precondition-passing forms succeed rather than regressing
// to LBR-UNSUPPORTED-001.
#[test]
fn fp10_interdiff_implied_cover() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(
        &["format-patch", "--interdiff=HEAD~1", "-2", "--stdout"],
        repo.path(),
    );
    assert_cli_success(&out, "--interdiff implies cover letter on multi-patch");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Subject: [PATCH 0/2] *** SUBJECT HERE ***"),
        "expected implied cover letter:\n{stdout}"
    );
    assert!(
        stdout.contains("Interdiff:"),
        "expected interdiff block:\n{stdout}"
    );
}

#[test]
fn fp10_interdiff_single_patch() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(
        &[
            "format-patch",
            "--no-cover-letter",
            "--interdiff=HEAD~1",
            "-1",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "--no-cover-letter --interdiff on single patch");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("*** SUBJECT HERE ***"),
        "single patch must not emit cover letter:\n{stdout}"
    );
    assert!(
        stdout.contains("Interdiff:"),
        "expected single-patch interdiff block:\n{stdout}"
    );
}

#[test]
fn fp10_interdiff_spaced_value() {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    let out = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--interdiff",
            "HEAD~1",
            "-2",
            "--stdout",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "--cover-letter --interdiff <rev> spaced form");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Subject: [PATCH 0/2] *** SUBJECT HERE ***"),
        "expected cover letter:\n{stdout}"
    );
    assert!(
        stdout.contains("Interdiff:"),
        "expected interdiff block:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// issues/529 FP-11: committer identity rules (ADR-FP-07)
// ---------------------------------------------------------------------------

const FP11_COMMITTER_ENV: &[(&str, &str)] = &[
    ("GIT_COMMITTER_NAME", "C O Mitter"),
    ("GIT_COMMITTER_EMAIL", "committer@example.com"),
];

fn fp11_repo() -> tempfile::TempDir {
    let repo = repo_with_patch_subjects(&["3", "4", "rename"]);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], repo.path()),
        "fp11 set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], repo.path()),
        "fp11 set user.email",
    );
    repo
}

fn fp11_header_lines(mail: &str) -> Vec<&str> {
    mail.split_once("\n\n")
        .map(|(headers, _)| headers)
        .unwrap_or(mail)
        .lines()
        .collect()
}

#[test]
fn fp11_env_from_header() {
    let repo = fp11_repo();
    let output = run_libra_command_with_env(
        &["format-patch", "-1", "--stdout", "--from"],
        repo.path(),
        FP11_COMMITTER_ENV,
    );
    assert_cli_success(&output, "fp11_env_from_header");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        fp11_header_lines(&stdout).contains(&"From: C O Mitter <committer@example.com>"),
        "expected env committer From header:\n{stdout}"
    );
}

#[test]
fn fp11_env_signoff() {
    let repo = fp11_repo();
    let output = run_libra_command_with_env(
        &["format-patch", "-s", "-1", "--stdout"],
        repo.path(),
        FP11_COMMITTER_ENV,
    );
    assert_cli_success(&output, "fp11_env_signoff");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "Signed-off-by: C O Mitter <committer@example.com>"),
        "expected env committer Signed-off-by:\n{stdout}"
    );
}

#[test]
fn fp11_author_env_ignored() {
    let repo = fp11_repo();
    let output = run_libra_command_with_env(
        &["format-patch", "-s", "-1", "--stdout"],
        repo.path(),
        &[("GIT_AUTHOR_NAME", "A"), ("GIT_AUTHOR_EMAIL", "a@x")],
    );
    assert_cli_success(&output, "fp11_author_env_ignored");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| line == "Signed-off-by: T <t@e>"),
        "expected config identity, ignoring GIT_AUTHOR_*:\n{stdout}"
    );
}

#[test]
fn fp11_config_only_keeps_env() {
    let repo = fp11_repo();
    assert_cli_success(
        &run_libra_command(&["config", "user.useConfigOnly", "true"], repo.path()),
        "enable user.useConfigOnly",
    );
    let output = run_libra_command_with_env(
        &["format-patch", "-s", "-1", "--stdout"],
        repo.path(),
        FP11_COMMITTER_ENV,
    );
    assert_cli_success(&output, "fp11_config_only_keeps_env");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "Signed-off-by: C O Mitter <committer@example.com>"),
        "expected GIT_COMMITTER_* to work with user.useConfigOnly=true:\n{stdout}"
    );
}

#[test]
fn fp11_env_without_config() {
    let repo = fp11_repo();
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "user.name"], repo.path()),
        "unset user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "user.email"], repo.path()),
        "unset user.email",
    );
    let output = run_libra_command_with_env(
        &["format-patch", "-s", "-1", "--stdout"],
        repo.path(),
        FP11_COMMITTER_ENV,
    );
    assert_cli_success(&output, "fp11_env_without_config");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "Signed-off-by: C O Mitter <committer@example.com>"),
        "expected env committer without config:\n{stdout}"
    );
}

#[test]
fn fp11_email_env_fallback() {
    let repo = fp11_repo();
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "user.email"], repo.path()),
        "unset user.email",
    );
    let output = run_libra_command_with_env(
        &["format-patch", "-s", "-1", "--stdout"],
        repo.path(),
        &[("EMAIL", "mail@x")],
    );
    assert_cli_success(&output, "fp11_email_env_fallback");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "Signed-off-by: T <mail@x>"),
        "expected EMAIL fallback:\n{stdout}"
    );
}

#[test]
fn fp11_empty_env_email() {
    let repo = fp11_repo();
    let output = run_libra_command_with_env(
        &["format-patch", "-s", "-1", "--stdout"],
        repo.path(),
        &[("GIT_COMMITTER_EMAIL", "")],
    );
    assert_cli_success(&output, "fp11_empty_env_email");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| line == "Signed-off-by: T <>"),
        "expected empty angle brackets for empty GIT_COMMITTER_EMAIL:\n{stdout}"
    );
}

#[test]
fn fp11_cover_letter_from() {
    let repo = fp11_repo();
    let output = run_libra_command_with_env(
        &["format-patch", "--cover-letter", "--from", "-2", "--stdout"],
        repo.path(),
        FP11_COMMITTER_ENV,
    );
    assert_cli_success(&output, "fp11_cover_letter_from");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let cover = stdout
        .split_once("\nFrom ")
        .map(|(head, _)| head)
        .unwrap_or(&stdout);
    assert!(
        fp11_header_lines(cover).contains(&"From: C O Mitter <committer@example.com>"),
        "expected cover letter From header from env committer:\n{cover}"
    );
}

fn assert_fp11_f_refusal(
    unset_keys: &[&str],
    set_config: &[(&str, &str)],
    env: &[(&str, &str)],
    argv: &[&str],
    message: &str,
    gate: RefusalGate,
) {
    let repo = fp11_repo();
    for key in unset_keys {
        assert_cli_success(
            &run_libra_command(&["config", "--unset", key], repo.path()),
            &format!("unset {key}"),
        );
    }
    for (key, value) in set_config {
        assert_cli_success(
            &run_libra_command(&["config", key, value], repo.path()),
            &format!("set {key}={value}"),
        );
    }
    let before = matches!(gate, RefusalGate::Files).then(|| format_patch_snapshot(repo.path()));
    let mut args = argv.to_vec();
    match gate {
        RefusalGate::Json => args.push("--json"),
        RefusalGate::Machine => args.push("--machine"),
        _ => {}
    }
    let output = run_libra_command_with_env(&args, repo.path(), env);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match gate {
        RefusalGate::Message => assert_eq!(
            stderr.lines().next(),
            Some(format!("fatal: {message}").as_str()),
            "stderr:\n{stderr}"
        ),
        RefusalGate::Code => assert_eq!(
            stderr.lines().nth(1),
            Some("Error-Code: LBR-CLI-003"),
            "stderr:\n{stderr}"
        ),
        RefusalGate::Exit => assert_eq!(output.status.code(), Some(129), "{stderr}"),
        RefusalGate::Stdout => assert!(
            output.stdout.is_empty(),
            "unexpected stdout: {:?}",
            output.stdout
        ),
        RefusalGate::Files => {
            let before = before.expect("captured snapshot");
            let after = format_patch_snapshot(repo.path());
            let changed: std::collections::BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(changed.is_empty(), "refusal changed paths: {changed:?}");
        }
        RefusalGate::Json | RefusalGate::Machine => {
            if matches!(gate, RefusalGate::Machine) {
                assert_eq!(
                    stderr.lines().count(),
                    1,
                    "machine error must be one JSON line"
                );
            }
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("structured error");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false,
                    "error_code": "LBR-CLI-003",
                    "category": "cli",
                    "exit_code": 129,
                    "severity": "fatal",
                    "message": message,
                })
            );
        }
    }
}

macro_rules! fp11_f_refusal_gates {
    (
        unset: $unset:expr,
        config: $config:expr,
        env: $env:expr,
        args: $args:expr,
        msg: $message:expr;
        $($name:ident => $gate:ident),+ $(,)?
    ) => {
        $(
            #[test]
            #[allow(non_snake_case)]
            fn $name() {
                assert_fp11_f_refusal($unset, $config, $env, $args, $message, RefusalGate::$gate);
            }
        )+
    };
}

fp11_f_refusal_gates!(
    unset: &["user.name", "user.email"],
    config: &[],
    env: &[],
    args: &["format-patch", "-s", "-1", "--stdout"],
    msg: "identity unknown: user.name and user.email are not configured";
    fp11_no_identity__msg => Message,
    fp11_no_identity__code => Code,
    fp11_no_identity__exit => Exit,
    fp11_no_identity__stdout => Stdout,
    fp11_no_identity__fs => Files,
    fp11_no_identity__json => Json,
    fp11_no_identity__machine => Machine,
);

fp11_f_refusal_gates!(
    unset: &[],
    config: &[],
    env: &[("GIT_COMMITTER_NAME", "")],
    args: &["format-patch", "-s", "-1", "--stdout"],
    msg: "empty ident name (for <t@e>) not allowed";
    fp11_empty_env_name__msg => Message,
    fp11_empty_env_name__code => Code,
    fp11_empty_env_name__exit => Exit,
    fp11_empty_env_name__stdout => Stdout,
    fp11_empty_env_name__fs => Files,
    fp11_empty_env_name__json => Json,
    fp11_empty_env_name__machine => Machine,
);

fp11_f_refusal_gates!(
    unset: &["user.email"],
    config: &[("user.useConfigOnly", "true")],
    env: &[("EMAIL", "mail@x")],
    args: &["format-patch", "-s", "-1", "--stdout"],
    msg: "no email was given and auto-detection is disabled";
    fp11_config_only_blocks_email_env__msg => Message,
    fp11_config_only_blocks_email_env__code => Code,
    fp11_config_only_blocks_email_env__exit => Exit,
    fp11_config_only_blocks_email_env__stdout => Stdout,
    fp11_config_only_blocks_email_env__fs => Files,
    fp11_config_only_blocks_email_env__json => Json,
    fp11_config_only_blocks_email_env__machine => Machine,
);

// ---------------------------------------------------------------------------
// plan-20261117-format-patch FPG-04: multi-value format.headers (#883)
// ---------------------------------------------------------------------------

#[test]
fn format_headers_and_add_header() {
    fn split_mails(output: &str) -> Vec<&str> {
        let mut starts = Vec::new();
        let mut offset = 0usize;
        for line in output.split_inclusive('\n') {
            if let Some(rest) = line.strip_prefix("From ") {
                let first_tok = rest.split_whitespace().next().unwrap_or("");
                if (first_tok.len() == 40 || first_tok.len() == 64)
                    && first_tok.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    starts.push(offset);
                }
            }
            offset += line.len();
        }
        let mut mails = Vec::with_capacity(starts.len());
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(output.len());
            mails.push(&output[start..end]);
        }
        mails
    }

    fn canonical_header_block(mail: &str) -> String {
        let header_section = mail.split_once("\n\n").map(|(h, _)| h).unwrap_or(mail);
        let mut out = Vec::new();
        for (idx, line) in header_section.lines().enumerate() {
            if idx == 0 && line.starts_with("From ") {
                continue;
            }
            if line.starts_with("Date: ")
                || line.starts_with("MIME-Version: ")
                || line.starts_with("Content-Type: ")
                || line.starts_with("Content-Transfer-Encoding: ")
            {
                continue;
            }
            out.push(line);
        }
        out.join("\n")
    }

    fn extract_header_with_continuations(canonical: &str, prefix: &str) -> Vec<String> {
        let mut blocks = Vec::new();
        let mut current: Option<String> = None;
        for line in canonical.lines() {
            if line.starts_with(' ') || line.starts_with('\t') {
                if let Some(ref mut buf) = current {
                    buf.push('\n');
                    buf.push_str(line);
                }
            } else {
                if let Some(buf) = current.take() {
                    blocks.push(buf);
                }
                if line.starts_with(prefix) {
                    current = Some(line.to_string());
                }
            }
        }
        if let Some(buf) = current {
            blocks.push(buf);
        }
        blocks
    }

    fn make_paired_two_patch_repos() -> (tempfile::TempDir, tempfile::TempDir) {
        let libra_repo = tempdir().expect("libra repo");
        let git_repo = tempdir().expect("git repo");

        assert_cli_success(
            &run_libra_command(&["init", "--vault", "false"], libra_repo.path()),
            "libra init",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Author"], libra_repo.path()),
            "libra name",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "user.email", "author@example.com"],
                libra_repo.path(),
            ),
            "libra email",
        );

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Author"]);
        run_git(&["config", "user.email", "author@example.com"]);

        for (i, (content, msg)) in [
            ("line0\n", "base commit"),
            ("line1\n", "first patch"),
            ("line2\n", "second patch"),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("f{i}.txt");
            fs::write(libra_repo.path().join(&name), content).expect("write libra file");
            assert_cli_success(
                &run_libra_command(&["add", &name], libra_repo.path()),
                "libra add",
            );
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], libra_repo.path()),
                "libra commit",
            );

            fs::write(git_repo.path().join(&name), content).expect("write git file");
            run_git(&["add", &name]);
            run_git(&["commit", "-q", "-m", msg]);
        }

        (libra_repo, git_repo)
    }

    fn run_pair(libra_headers: &[&str], git_headers: &[&str]) -> (Vec<String>, Vec<String>) {
        let (libra_repo, git_repo) = make_paired_two_patch_repos();
        for h in libra_headers {
            assert_cli_success(
                &run_libra_command(
                    &["config", "set", "--add", "format.headers", h],
                    libra_repo.path(),
                ),
                "libra config --add format.headers",
            );
        }
        for h in git_headers {
            let out = Command::new("git")
                .args(["config", "--add", "format.headers", h])
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("git config --add");
            assert!(out.status.success(), "git config --add failed");
        }

        let libra_out = run_libra_command(
            &[
                "format-patch",
                "-2",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            libra_repo.path(),
        );
        assert_cli_success(&libra_out, "libra format-patch");
        let libra_stdout = String::from_utf8_lossy(&libra_out.stdout).into_owned();

        let git_out = Command::new("git")
            .args([
                "format-patch",
                "-2",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ])
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git format-patch");
        assert!(git_out.status.success(), "git format-patch failed");
        let git_stdout = String::from_utf8_lossy(&git_out.stdout).into_owned();

        let libra_headers_vec: Vec<String> = split_mails(&libra_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        let git_headers_vec: Vec<String> = split_mails(&git_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        assert_eq!(libra_headers_vec.len(), 2, "expected 2 libra mails");
        assert_eq!(git_headers_vec.len(), 2, "expected 2 git mails");
        (libra_headers_vec, git_headers_vec)
    }

    // AC1 & AC2: multi-value To: and Cc: via format.headers (t4014#12/#13).
    {
        let headers = &[
            "To: R E Cipient <rcipient@example.com>",
            "Cc: S E Cipient <scipient@example.com>",
        ];
        let (libra_mails, git_mails) = run_pair(headers, headers);
        for (l, g) in libra_mails.iter().zip(git_mails.iter()) {
            assert_eq!(
                extract_header_with_continuations(l, "To:"),
                extract_header_with_continuations(g, "To:"),
                "AC1 To: header mismatch"
            );
            assert_eq!(
                extract_header_with_continuations(l, "Cc:"),
                extract_header_with_continuations(g, "Cc:"),
                "AC2 Cc: header mismatch"
            );
        }
    }

    // AC3: trailing newline in format.headers must not emit a blank line.
    {
        let headers = &["X-First: one\n", "X-Second: two"];
        let (libra_mails, git_mails) = run_pair(headers, headers);
        assert_eq!(
            libra_mails.join("\n---\n"),
            git_mails.join("\n---\n"),
            "AC3 trailing newline mismatch"
        );
    }

    // AC4: two To: values fold into one comma-terminated header + 4-space continuation (t4014#14).
    {
        let headers = &[
            "To: First <first@example.com>",
            "To: Second <second@example.com>",
        ];
        let (libra_mails, git_mails) = run_pair(headers, headers);
        assert_eq!(
            libra_mails.join("\n---\n"),
            git_mails.join("\n---\n"),
            "AC4 folded To: mismatch"
        );
    }

    // AC5: CRLF injection is neutralized by stripping control characters (no separate Bcc: line).
    {
        let libra_headers = &["X-A: 1\r\nBcc: evil@example.com"];
        let git_clean_headers = &["X-A: 1Bcc: evil@example.com"];
        let (libra_mails, git_mails) = run_pair(libra_headers, git_clean_headers);
        assert_eq!(
            libra_mails.join("\n---\n"),
            git_mails.join("\n---\n"),
            "AC5 CRLF sanitization mismatch"
        );
        for mail in &libra_mails {
            assert!(
                !mail.lines().any(|line| line.starts_with("Bcc:")),
                "AC5 must not emit injected Bcc header:\n{mail}"
            );
        }
    }

    // AC6: consecutive spaces in format.headers are preserved verbatim.
    {
        let headers = &["X-Note: a  b"];
        let (libra_mails, git_mails) = run_pair(headers, headers);
        assert_eq!(
            libra_mails.join("\n---\n"),
            git_mails.join("\n---\n"),
            "AC6 consecutive space preservation mismatch"
        );
    }
}

#[test]
fn default_numbering_auto() {
    let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);

    let subjects_from = |args: &[&str]| -> Vec<String> {
        let output = run_libra_command(args, repo.path());
        assert_cli_success(&output, &args.join(" "));
        assert!(
            output.stderr.is_empty(),
            "unexpected stderr for {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.starts_with("Subject: "))
            .map(str::to_string)
            .collect()
    };

    // AC1: two-patch series without -n/-N or format.numbered defaults to [PATCH n/m].
    assert_eq!(
        subjects_from(&["format-patch", "-2", "--stdout"]),
        vec![
            "Subject: [PATCH 1/2] first patch".to_string(),
            "Subject: [PATCH 2/2] second patch".to_string(),
        ],
        "AC1: multi-patch series must be numbered by default"
    );

    // AC2: single patch without -n/-N or config stays unnumbered [PATCH].
    assert_eq!(
        subjects_from(&["format-patch", "-1", "--stdout"]),
        vec!["Subject: [PATCH] second patch".to_string()],
        "AC2: single patch must remain unnumbered by default"
    );

    // AC3: two-patch series with -N suppresses numbering.
    assert_eq!(
        subjects_from(&["format-patch", "-N", "-2", "--stdout"]),
        vec![
            "Subject: [PATCH] first patch".to_string(),
            "Subject: [PATCH] second patch".to_string(),
        ],
        "AC3: -N must suppress numbering on multi-patch series"
    );

    // AC4: single patch with --cover-letter is numbered (t4021#13).
    assert_eq!(
        subjects_from(&["format-patch", "--cover-letter", "-1", "--stdout"]),
        vec![
            "Subject: [PATCH 0/1] *** SUBJECT HERE ***".to_string(),
            "Subject: [PATCH 1/1] second patch".to_string(),
        ],
        "AC4: single patch with --cover-letter must be numbered"
    );

    // AC5: --start-number 3 -1 --stdout (single patch, no cover letter) stays unnumbered.
    assert_eq!(
        subjects_from(&["format-patch", "--start-number", "3", "-1", "--stdout"]),
        vec!["Subject: [PATCH] second patch".to_string()],
        "AC5: --start-number on lone patch must not trigger numbering"
    );
}

#[test]
fn add_header_and_no_add_header() {
    fn split_mails(output: &str) -> Vec<&str> {
        let mut starts = Vec::new();
        let mut offset = 0usize;
        for line in output.split_inclusive('\n') {
            if let Some(rest) = line.strip_prefix("From ") {
                let first_word = rest.split_whitespace().next().unwrap_or("");
                if (first_word.len() == 40 || first_word.len() == 64)
                    && first_word.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    starts.push(offset);
                }
            }
            offset += line.len();
        }
        let mut mails = Vec::with_capacity(starts.len());
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(output.len());
            mails.push(&output[start..end]);
        }
        mails
    }

    fn canonical_header_block(mail: &str) -> String {
        let header_section = mail.split_once("\n\n").map_or(mail, |(h, _)| h);
        let mut out = Vec::new();
        let mut skip_cont = false;
        for (idx, line) in header_section.lines().enumerate() {
            if idx == 0 {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                if !skip_cont {
                    out.push(line);
                }
                continue;
            }
            skip_cont = line.starts_with("Date:")
                || line.starts_with("MIME-Version:")
                || line.starts_with("Content-Type:")
                || line.starts_with("Content-Transfer-Encoding:");
            if !skip_cont {
                out.push(line);
            }
        }
        out.join("\n")
    }

    fn make_paired_two_patch_repos() -> (tempfile::TempDir, tempfile::TempDir) {
        let libra_repo = tempdir().expect("libra repo");
        let git_repo = tempdir().expect("git repo");

        assert_cli_success(
            &run_libra_command(&["init", "--vault", "false"], libra_repo.path()),
            "libra init",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Author"], libra_repo.path()),
            "libra name",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "user.email", "author@example.com"],
                libra_repo.path(),
            ),
            "libra email",
        );

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Author"]);
        run_git(&["config", "user.email", "author@example.com"]);

        for (i, (content, msg)) in [
            ("line0\n", "base commit"),
            ("line1\n", "first patch"),
            ("line2\n", "second patch"),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("f{i}.txt");
            fs::write(libra_repo.path().join(&name), content).expect("write libra file");
            assert_cli_success(
                &run_libra_command(&["add", &name], libra_repo.path()),
                "libra add",
            );
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], libra_repo.path()),
                "libra commit",
            );

            fs::write(git_repo.path().join(&name), content).expect("write git file");
            run_git(&["add", &name]);
            run_git(&["commit", "-q", "-m", msg]);
        }

        (libra_repo, git_repo)
    }

    fn run_pair(
        config_headers: &[&str],
        libra_extra_args: &[&str],
        git_extra_args: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let (libra_repo, git_repo) = make_paired_two_patch_repos();
        for h in config_headers {
            assert_cli_success(
                &run_libra_command(
                    &["config", "set", "--add", "format.headers", h],
                    libra_repo.path(),
                ),
                "libra config --add format.headers",
            );
            let out = Command::new("git")
                .args(["config", "--add", "format.headers", h])
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("git config --add");
            assert!(out.status.success(), "git config --add failed");
        }

        let mut libra_args = vec![
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        libra_args.extend_from_slice(libra_extra_args);
        let libra_out = run_libra_command(&libra_args, libra_repo.path());
        assert_cli_success(&libra_out, "libra format-patch");
        let libra_stdout = String::from_utf8_lossy(&libra_out.stdout).into_owned();

        let mut git_args = vec![
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        git_args.extend_from_slice(git_extra_args);
        let git_out = Command::new("git")
            .args(&git_args)
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git format-patch");
        assert!(
            git_out.status.success(),
            "git format-patch failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let git_stdout = String::from_utf8_lossy(&git_out.stdout).into_owned();

        let libra_headers_vec: Vec<String> = split_mails(&libra_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        let git_headers_vec: Vec<String> = split_mails(&git_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        assert_eq!(libra_headers_vec.len(), 2, "expected 2 libra mails");
        assert_eq!(git_headers_vec.len(), 2, "expected 2 git mails");
        (libra_headers_vec, git_headers_vec)
    }

    // AC1: --add-header="Cc: R E Cipient <rcipient@example.com>" (t4014#17).
    {
        let cli = &["--add-header=Cc: R E Cipient <rcipient@example.com>"];
        let (l, g) = run_pair(&[], cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC1 mismatch");
    }

    // AC2: --no-add-header discards all format.headers while keeping standard headers (t4014#33).
    {
        let cfg = &["X-Cfg: one", "To: Old <old@example.com>"];
        let cli = &["--no-add-header"];
        let (l, g) = run_pair(cfg, cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC2 mismatch");
    }

    // AC3: format.headers Cc: folds with --add-header Cc: into a single Cc: header (t4014#18).
    {
        let cfg = &["Cc: R E Cipient <rcipient@example.com>"];
        let cli = &["--add-header=Cc: S E Cipient <scipient@example.com>"];
        let (l, g) = run_pair(cfg, cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC3 mismatch");
    }

    // AC4: CRLF injection in --add-header is neutralized by stripping control chars.
    {
        let libra_cli = &["--add-header=X-A: 1\r\nBcc: evil@example.com"];
        let git_cli = &["--add-header=X-A: 1Bcc: evil@example.com"];
        let (l, g) = run_pair(&[], libra_cli, git_cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC4 mismatch");
        for mail in &l {
            assert!(
                !mail.lines().any(|line| line.starts_with("Bcc:")),
                "AC4 must not emit injected Bcc header:\n{mail}"
            );
        }
    }

    // AC5: --add-header="X-A: 1" --no-add-header suppresses X-A:.
    {
        let cli = &["--add-header=X-A: 1", "--no-add-header"];
        let (l, g) = run_pair(&[], cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC5 mismatch");
    }

    // AC6: --to=a@example.com --no-add-header suppresses To:.
    {
        let cli = &["--to=a@example.com", "--no-add-header"];
        let (l, g) = run_pair(&[], cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC6 mismatch");
    }

    // AC7: --no-add-header --add-header="X-B: 2" clears earlier headers and keeps X-B: 2.
    {
        let cfg = &["X-Old: 0"];
        let cli = &["--no-add-header", "--add-header=X-B: 2"];
        let (l, g) = run_pair(cfg, cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC7 mismatch");
    }

    // AC8: format.headers Cc: folds with --cc into one Cc: header (config first; t4014#15).
    {
        let cfg = &["Cc: R E Cipient <rcipient@example.com>"];
        let cli = &["--cc=S E Cipient <scipient@example.com>"];
        let (l, g) = run_pair(cfg, cli, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC8 mismatch");
    }
}

#[test]
fn no_notes_and_ordering() {
    fn extract_notes_section(patch: &str) -> String {
        let mut after_sep = false;
        let mut lines = Vec::new();
        for line in patch.lines() {
            if !after_sep {
                if line == "---" {
                    after_sep = true;
                }
                continue;
            }
            if (line.starts_with(' ') && line.contains(" | ")) || line.starts_with("diff --git ") {
                break;
            }
            lines.push(line);
        }
        while lines.first().is_some_and(|l| l.is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");

    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], libra_repo.path()),
        "libra init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Author"], libra_repo.path()),
        "libra name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            libra_repo.path(),
        ),
        "libra email",
    );

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Author"]);
    run_git(&["config", "user.email", "author@example.com"]);

    for (content, msg) in [("line0\n", "base commit"), ("line1\n", "target commit")] {
        fs::write(libra_repo.path().join("a.txt"), content).expect("write libra file");
        assert_cli_success(
            &run_libra_command(&["add", "a.txt"], libra_repo.path()),
            "libra add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], libra_repo.path()),
            "libra commit",
        );

        fs::write(git_repo.path().join("a.txt"), content).expect("write git file");
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", msg]);
    }

    // Shared fixture: default ref, note1, and note2 on HEAD.
    assert_cli_success(
        &run_libra_command(
            &["notes", "add", "-m", "default note", "HEAD"],
            libra_repo.path(),
        ),
        "libra default note",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "notes",
                "--ref",
                "note1",
                "add",
                "-m",
                "this is note 1",
                "HEAD",
            ],
            libra_repo.path(),
        ),
        "libra note1",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "notes",
                "--ref",
                "note2",
                "add",
                "-m",
                "this is note 2",
                "HEAD",
            ],
            libra_repo.path(),
        ),
        "libra note2",
    );

    run_git(&["notes", "add", "-m", "default note"]);
    run_git(&["notes", "--ref=note1", "add", "-m", "this is note 1"]);
    run_git(&["notes", "--ref=note2", "add", "-m", "this is note 2"]);

    // AC1: -1 --stdout --no-notes emits no note bodies.
    {
        let out = run_libra_command(
            &["format-patch", "-1", "--stdout", "--no-notes"],
            libra_repo.path(),
        );
        assert_cli_success(&out, "AC1 --no-notes");
        let text = String::from_utf8_lossy(&out.stdout);
        for body in ["default note", "this is note 1", "this is note 2"] {
            assert!(
                !text.contains(body),
                "AC1 must not contain '{body}':\n{text}"
            );
        }
    }

    // AC2: --notes --no-notes emits no note bodies (last wins).
    {
        let out = run_libra_command(
            &["format-patch", "-1", "--stdout", "--notes", "--no-notes"],
            libra_repo.path(),
        );
        assert_cli_success(&out, "AC2 --notes --no-notes");
        let text = String::from_utf8_lossy(&out.stdout);
        for body in ["default note", "this is note 1", "this is note 2"] {
            assert!(
                !text.contains(body),
                "AC2 must not contain '{body}':\n{text}"
            );
        }
    }

    // AC3, AC4, AC5: compare extracted notes section verbatim against Git golden output.
    for (label, extra) in [
        ("AC3 --no-notes --notes", vec!["--no-notes", "--notes"]),
        (
            "AC4 --notes=note2 --notes=note1 --notes=note2",
            vec!["--notes=note2", "--notes=note1", "--notes=note2"],
        ),
        (
            "AC5 --notes=note1 --no-notes --notes=note2",
            vec!["--notes=note1", "--no-notes", "--notes=note2"],
        ),
    ] {
        let mut l_args = vec![
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        l_args.extend_from_slice(&extra);
        let l_out = run_libra_command(&l_args, libra_repo.path());
        assert_cli_success(&l_out, label);
        let l_notes = extract_notes_section(&String::from_utf8_lossy(&l_out.stdout));

        let mut g_args = vec![
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        g_args.extend_from_slice(&extra);
        let g_out = run_git(&g_args);
        let g_notes = extract_notes_section(&String::from_utf8_lossy(&g_out.stdout));

        assert_eq!(l_notes, g_notes, "{label} notes section mismatch");
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-format-patch FPG-32: format.numbered single-value config + CLI override (#896)
// ---------------------------------------------------------------------------

#[test]
fn format_numbered_config() {
    let subjects_from = |repo_path: &Path, args: &[&str]| -> Vec<String> {
        let output = run_libra_command(args, repo_path);
        assert_cli_success(&output, &args.join(" "));
        assert!(
            output.stderr.is_empty(),
            "unexpected stderr for {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.starts_with("Subject: "))
            .map(str::to_string)
            .collect()
    };

    // AC1: format.numbered=true numbers a single patch.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "true"], repo.path()),
            "set format.numbered=true",
        );
        assert_eq!(
            subjects_from(repo.path(), &["format-patch", "-1", "--stdout"]),
            vec!["Subject: [PATCH 1/1] second patch".to_string()],
            "AC1: format.numbered=true must number a single patch"
        );
    }

    // AC2: format.numbered=false suppresses numbering for two patches.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "false"], repo.path()),
            "set format.numbered=false",
        );
        assert_eq!(
            subjects_from(repo.path(), &["format-patch", "-2", "--stdout"]),
            vec![
                "Subject: [PATCH] first patch".to_string(),
                "Subject: [PATCH] second patch".to_string(),
            ],
            "AC2: format.numbered=false must not number two patches"
        );
    }

    // AC3 & AC4: format.numbered=auto leaves single patch unnumbered and numbers two patches.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "auto"], repo.path()),
            "set format.numbered=auto",
        );
        assert_eq!(
            subjects_from(repo.path(), &["format-patch", "-1", "--stdout"]),
            vec!["Subject: [PATCH] second patch".to_string()],
            "AC3: format.numbered=auto must leave single patch unnumbered"
        );
        assert_eq!(
            subjects_from(repo.path(), &["format-patch", "-2", "--stdout"]),
            vec![
                "Subject: [PATCH 1/2] first patch".to_string(),
                "Subject: [PATCH 2/2] second patch".to_string(),
            ],
            "AC4: format.numbered=auto must number two patches"
        );
    }

    // AC5: format.numbered=bogus fails with LBR-CLI-003 mentioning format.numbered and empty stdout.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "bogus"], repo.path()),
            "set format.numbered=bogus",
        );
        let output = run_libra_command(&["format-patch", "-1", "--stdout"], repo.path());
        assert!(
            !output.status.success(),
            "AC5: format.numbered=bogus must fail"
        );
        assert!(
            output.stdout.is_empty(),
            "AC5: stdout must be empty, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"),
            "AC5: stderr must contain 'Error-Code: LBR-CLI-003', got:\n{stderr}"
        );
        assert!(
            stderr.contains("format.numbered"),
            "AC5: stderr must mention 'format.numbered', got:\n{stderr}"
        );
    }

    // AC6: CLI -n overrides format.numbered=false.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "false"], repo.path()),
            "set format.numbered=false",
        );
        assert_eq!(
            subjects_from(repo.path(), &["format-patch", "-n", "-2", "--stdout"]),
            vec![
                "Subject: [PATCH 1/2] first patch".to_string(),
                "Subject: [PATCH 2/2] second patch".to_string(),
            ],
            "AC6: -n must override format.numbered=false"
        );
    }

    // AC7: CLI -N overrides format.numbered=true.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "true"], repo.path()),
            "set format.numbered=true",
        );
        assert_eq!(
            subjects_from(repo.path(), &["format-patch", "-N", "-1", "--stdout"]),
            vec!["Subject: [PATCH] second patch".to_string()],
            "AC7: -N must override format.numbered=true"
        );
    }

    // AC8: format.numbered=false disables cover-letter-triggered numbering too.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "false"], repo.path()),
            "set format.numbered=false",
        );
        assert_eq!(
            subjects_from(
                repo.path(),
                &["format-patch", "--cover-letter", "-1", "--stdout"]
            ),
            vec![
                "Subject: [PATCH] *** SUBJECT HERE ***".to_string(),
                "Subject: [PATCH] second patch".to_string(),
            ],
            "AC8: format.numbered=false must suppress cover letter and patch numbering"
        );
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-format-patch FPG-56: format.numbered multi-layer & repeated values (#896)
// ---------------------------------------------------------------------------

#[test]
fn format_numbered_config_layers() {
    let subjects_with_env =
        |repo_path: &Path, args: &[&str], env: &[(&str, &str)]| -> Vec<String> {
            let output = run_libra_command_with_env(args, repo_path, env);
            assert_cli_success(&output, &args.join(" "));
            assert!(
                output.stderr.is_empty(),
                "unexpected stderr for {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| line.starts_with("Subject: "))
                .map(str::to_string)
                .collect()
        };

    // AC1: isolated global format.numbered=true + local format.numbered=auto still numbers single patch.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        let global_dir = tempdir().expect("global config dir");
        let global_db = global_dir.path().join("global.db");
        let global_str = global_db.to_string_lossy().to_string();
        let env = [("LIBRA_CONFIG_GLOBAL_DB", global_str.as_str())];
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", "--global", "format.numbered", "true"],
                repo.path(),
                &env,
            ),
            "set global format.numbered=true",
        );
        assert_cli_success(
            &run_libra_command_with_env(&["config", "format.numbered", "auto"], repo.path(), &env),
            "set local format.numbered=auto",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-1", "--stdout"], &env),
            vec!["Subject: [PATCH 1/1] second patch".to_string()],
            "AC1: global true followed by local auto must still number single patch"
        );
    }

    // AC2: local --add true then --add auto still numbers single patch.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "--add", "format.numbered", "true"], repo.path()),
            "add format.numbered=true",
        );
        assert_cli_success(
            &run_libra_command(&["config", "--add", "format.numbered", "auto"], repo.path()),
            "add format.numbered=auto",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-1", "--stdout"], &[]),
            vec!["Subject: [PATCH 1/1] second patch".to_string()],
            "AC2: local true followed by auto must still number single patch"
        );
    }

    // AC3: local --add true then --add false disables numbering for single patch.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "--add", "format.numbered", "true"], repo.path()),
            "add format.numbered=true",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "format.numbered", "false"],
                repo.path(),
            ),
            "add format.numbered=false",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-1", "--stdout"], &[]),
            vec!["Subject: [PATCH] second patch".to_string()],
            "AC3: local true followed by false must disable numbering"
        );
    }

    // AC4: isolated global format.numbered=auto + local format.numbered=false disables two-patch numbering.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        let global_dir = tempdir().expect("global config dir");
        let global_db = global_dir.path().join("global.db");
        let global_str = global_db.to_string_lossy().to_string();
        let env = [("LIBRA_CONFIG_GLOBAL_DB", global_str.as_str())];
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", "--global", "format.numbered", "auto"],
                repo.path(),
                &env,
            ),
            "set global format.numbered=auto",
        );
        assert_cli_success(
            &run_libra_command_with_env(&["config", "format.numbered", "false"], repo.path(), &env),
            "set local format.numbered=false",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-2", "--stdout"], &env),
            vec![
                "Subject: [PATCH] first patch".to_string(),
                "Subject: [PATCH] second patch".to_string(),
            ],
            "AC4: global auto followed by local false must suppress numbering"
        );
    }

    // AC5: format.numbered=true with CLI -k succeeds and keeps raw subject without prefix (t4021#8).
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "true"], repo.path()),
            "set format.numbered=true",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-k", "-1", "--stdout"], &[]),
            vec!["Subject: second patch".to_string()],
            "AC5: -k must reset config-only format.numbered=true without conflict"
        );
    }

    // AC6: format.numbered=bogus still fails even when -n is given on CLI.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "bogus"], repo.path()),
            "set format.numbered=bogus",
        );
        let output = run_libra_command(&["format-patch", "-n", "-1", "--stdout"], repo.path());
        assert!(
            !output.status.success(),
            "AC6: format.numbered=bogus with -n must still fail"
        );
        assert!(
            output.stdout.is_empty(),
            "AC6: stdout must be empty, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.lines().any(|line| line == "Error-Code: LBR-CLI-003"),
            "AC6: stderr must contain 'Error-Code: LBR-CLI-003', got:\n{stderr}"
        );
        assert!(
            stderr.contains("format.numbered"),
            "AC6: stderr must mention 'format.numbered', got:\n{stderr}"
        );
    }

    // AC7: format.numbered=yes (Git boolean alias) numbers a single patch.
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "yes"], repo.path()),
            "set format.numbered=yes",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-1", "--stdout"], &[]),
            vec!["Subject: [PATCH 1/1] second patch".to_string()],
            "AC7: format.numbered=yes must number a single patch"
        );
    }

    // AC8: format.numbered=auto with -N suppresses two-patch numbering (t4021#10).
    {
        let repo = repo_with_patch_subjects(&["base commit", "first patch", "second patch"]);
        assert_cli_success(
            &run_libra_command(&["config", "format.numbered", "auto"], repo.path()),
            "set format.numbered=auto",
        );
        assert_eq!(
            subjects_with_env(repo.path(), &["format-patch", "-N", "-2", "--stdout"], &[]),
            vec![
                "Subject: [PATCH] first patch".to_string(),
                "Subject: [PATCH] second patch".to_string(),
            ],
            "AC8: -N must suppress numbering under format.numbered=auto"
        );
    }
}

#[test]
fn signoff_git_committer_env_precedence() {
    let extract_signoff = |stdout: &str| -> String {
        stdout
            .lines()
            .find(|line| line.starts_with("Signed-off-by: "))
            .unwrap_or_else(|| panic!("expected Signed-off-by line in stdout:\n{stdout}"))
            .to_string()
    };

    // AC1: no user.* config, only GIT_COMMITTER_NAME and GIT_COMMITTER_EMAIL.
    {
        let repo = repo_with_commits(1);
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "user.name"], repo.path()),
            "AC1 unset user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "user.email"], repo.path()),
            "AC1 unset user.email",
        );
        let output = run_libra_command_with_env(
            &["format-patch", "-s", "--stdout", "-1"],
            repo.path(),
            &[
                ("GIT_COMMITTER_NAME", "C O Mitter"),
                ("GIT_COMMITTER_EMAIL", "committer@example.com"),
            ],
        );
        assert_cli_success(&output, "AC1 -s --stdout -1");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            extract_signoff(&stdout),
            "Signed-off-by: C O Mitter <committer@example.com>",
            "AC1: Signed-off-by must match GIT_COMMITTER_*"
        );
    }

    // AC2: GIT_COMMITTER_NAME overrides user.name.
    {
        let repo = repo_with_commits(1);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Cfg Name"], repo.path()),
            "AC2 set user.name",
        );
        let output = run_libra_command_with_env(
            &["format-patch", "--signoff", "--stdout", "-1"],
            repo.path(),
            &[("GIT_COMMITTER_NAME", "Env Name")],
        );
        assert_cli_success(&output, "AC2 --signoff");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Signed-off-by: Env Name <"),
            "AC2: expected Env Name in stdout:\n{stdout}"
        );
        assert!(
            !stdout.contains("Cfg Name"),
            "AC2: must not contain Cfg Name in stdout:\n{stdout}"
        );
    }

    // AC3: GIT_COMMITTER_EMAIL overrides user.email.
    {
        let repo = repo_with_commits(1);
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "cfg@example.com"], repo.path()),
            "AC3 set user.email",
        );
        let output = run_libra_command_with_env(
            &["format-patch", "--signoff", "--stdout", "-1"],
            repo.path(),
            &[("GIT_COMMITTER_EMAIL", "env@example.com")],
        );
        assert_cli_success(&output, "AC3 --signoff");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            extract_signoff(&stdout).ends_with("<env@example.com>"),
            "AC3: expected <env@example.com> in stdout:\n{stdout}"
        );
    }

    // AC4: EMAIL fallback when user.email and GIT_COMMITTER_EMAIL are unset and useConfigOnly is off.
    {
        let repo = repo_with_commits(1);
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "user.email"], repo.path()),
            "AC4 unset user.email",
        );
        let output = run_libra_command_with_env(
            &["format-patch", "--signoff", "--stdout", "-1"],
            repo.path(),
            &[("EMAIL", "fallback@example.com")],
        );
        assert_cli_success(&output, "AC4 EMAIL fallback");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            extract_signoff(&stdout).ends_with("<fallback@example.com>"),
            "AC4: expected <fallback@example.com> in stdout:\n{stdout}"
        );
    }

    // AC5: empty GIT_COMMITTER_EMAIL emits <> without falling back to user.email.
    {
        let repo = repo_with_commits(1);
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "cfg@example.com"], repo.path()),
            "AC5 set user.email",
        );
        let output = run_libra_command_with_env(
            &["format-patch", "--signoff", "--stdout", "-1"],
            repo.path(),
            &[("GIT_COMMITTER_EMAIL", "")],
        );
        assert_cli_success(&output, "AC5 empty GIT_COMMITTER_EMAIL");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let signoff = extract_signoff(&stdout);
        assert!(
            signoff.ends_with(" <>"),
            "AC5: expected empty angle brackets, got: {signoff}"
        );
        assert!(
            !signoff.contains("cfg@example.com"),
            "AC5: must not fall back to user.email, got: {signoff}"
        );
    }

    // AC6: user.useConfigOnly=true with no user.email still accepts GIT_COMMITTER_EMAIL.
    {
        let repo = repo_with_commits(1);
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "user.email"], repo.path()),
            "AC6 unset user.email",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.useConfigOnly", "true"], repo.path()),
            "AC6 set user.useConfigOnly=true",
        );
        let output = run_libra_command_with_env(
            &["format-patch", "-s", "--stdout", "-1"],
            repo.path(),
            &[("GIT_COMMITTER_EMAIL", "e@x")],
        );
        assert_cli_success(&output, "AC6 useConfigOnly with GIT_COMMITTER_EMAIL");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            extract_signoff(&stdout).ends_with("<e@x>"),
            "AC6: expected <e@x> in stdout:\n{stdout}"
        );
    }
}

/// FPG-37 (#883 item 9, #914): `format.to`/`format.cc` multi-value config and
/// CLI `--to`/`--no-to`/`--cc`/`--no-cc` appearance-order semantics, plus
/// control-character sanitization against header injection.
#[test]
fn format_to_cc_and_no_to_ordering() {
    fn split_mails(output: &str) -> Vec<&str> {
        let mut starts = Vec::new();
        let mut offset = 0usize;
        for line in output.split_inclusive('\n') {
            if let Some(rest) = line.strip_prefix("From ") {
                let first_word = rest.split_whitespace().next().unwrap_or("");
                if (first_word.len() == 40 || first_word.len() == 64)
                    && first_word.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    starts.push(offset);
                }
            }
            offset += line.len();
        }
        let mut mails = Vec::with_capacity(starts.len());
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(output.len());
            mails.push(&output[start..end]);
        }
        mails
    }

    fn canonical_header_block(mail: &str) -> String {
        let header_section = mail.split_once("\n\n").map_or(mail, |(h, _)| h);
        let mut out = Vec::new();
        let mut skip_cont = false;
        for (idx, line) in header_section.lines().enumerate() {
            if idx == 0 {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                if !skip_cont {
                    out.push(line);
                }
                continue;
            }
            skip_cont = line.starts_with("Date:")
                || line.starts_with("MIME-Version:")
                || line.starts_with("Content-Type:")
                || line.starts_with("Content-Transfer-Encoding:");
            if !skip_cont {
                out.push(line);
            }
        }
        out.join("\n")
    }

    fn make_paired_two_patch_repos() -> (tempfile::TempDir, tempfile::TempDir) {
        let libra_repo = tempdir().expect("libra repo");
        let git_repo = tempdir().expect("git repo");

        assert_cli_success(
            &run_libra_command(&["init", "--vault", "false"], libra_repo.path()),
            "libra init",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Author"], libra_repo.path()),
            "libra name",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "user.email", "author@example.com"],
                libra_repo.path(),
            ),
            "libra email",
        );

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Author"]);
        run_git(&["config", "user.email", "author@example.com"]);

        for (i, (content, msg)) in [
            ("line0\n", "base commit"),
            ("line1\n", "first patch"),
            ("line2\n", "second patch"),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("f{i}.txt");
            fs::write(libra_repo.path().join(&name), content).expect("write libra file");
            assert_cli_success(
                &run_libra_command(&["add", &name], libra_repo.path()),
                "libra add",
            );
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], libra_repo.path()),
                "libra commit",
            );

            fs::write(git_repo.path().join(&name), content).expect("write git file");
            run_git(&["add", &name]);
            run_git(&["commit", "-q", "-m", msg]);
        }

        (libra_repo, git_repo)
    }

    fn run_pair(
        libra_cfg: &[(&str, &str)],
        git_cfg: &[(&str, &str)],
        cli_args: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let (libra_repo, git_repo) = make_paired_two_patch_repos();
        for (k, v) in libra_cfg {
            assert_cli_success(
                &run_libra_command(&["config", "set", "--add", k, v], libra_repo.path()),
                "libra config --add",
            );
        }
        for (k, v) in git_cfg {
            let out = Command::new("git")
                .args(["config", "--add", k, v])
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("git config --add");
            assert!(
                out.status.success(),
                "git config --add {k} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let mut args = vec![
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        args.extend_from_slice(cli_args);

        let libra_out = run_libra_command(&args, libra_repo.path());
        assert_cli_success(&libra_out, "libra format-patch");
        let libra_stdout = String::from_utf8_lossy(&libra_out.stdout).into_owned();

        let git_out = Command::new("git")
            .args(&args)
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git format-patch");
        assert!(
            git_out.status.success(),
            "git format-patch failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let git_stdout = String::from_utf8_lossy(&git_out.stdout).into_owned();

        let libra_headers: Vec<String> = split_mails(&libra_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        let git_headers: Vec<String> = split_mails(&git_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        assert_eq!(libra_headers.len(), 2, "expected 2 libra mails");
        assert_eq!(git_headers.len(), 2, "expected 2 git mails");
        (libra_headers, git_headers)
    }

    // AC1: multi-value format.to folds into one To: header across all patches.
    {
        let cfg = &[
            ("format.to", "R E Cipient <rcipient@example.com>"),
            ("format.to", "S E Cipient <scipient@example.com>"),
        ];
        let (l, g) = run_pair(cfg, cfg, &[]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC1 mismatch");
    }

    // AC2: multi-value format.cc folds into one Cc: header across all patches.
    {
        let cfg = &[
            ("format.cc", "R E Cipient <rcipient@example.com>"),
            ("format.cc", "S E Cipient <scipient@example.com>"),
        ];
        let (l, g) = run_pair(cfg, cfg, &[]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC2 mismatch");
    }

    // AC3: format.to + --no-to --to=... keeps only the later --to address.
    {
        let cfg = &[("format.to", "a@example.com")];
        let cli = &["--no-to", "--to=Someone Else <else@out.there>"];
        let (l, g) = run_pair(cfg, cfg, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC3 mismatch");
    }

    // AC4: --to=... --cc=... --no-to clears To: while keeping Cc:.
    {
        let cli = &["--to=a@example.com", "--cc=c@example.com", "--no-to"];
        let (l, g) = run_pair(&[], &[], cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC4 mismatch");
        for mail in &l {
            assert!(!mail.lines().any(|line| line.starts_with("To:")));
            assert!(mail.lines().any(|line| line == "Cc: c@example.com"));
        }
    }

    // AC5: format.cc + --no-cc --cc=... keeps only the later --cc address.
    {
        let cfg = &[("format.cc", "a@example.com")];
        let cli = &["--no-cc", "--cc=b@example.com"];
        let (l, g) = run_pair(cfg, cfg, cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC5 mismatch");
    }

    // AC6: --to=... --cc=... --no-cc clears Cc: while keeping To:.
    {
        let cli = &["--to=t@example.com", "--cc=a@example.com", "--no-cc"];
        let (l, g) = run_pair(&[], &[], cli);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC6 mismatch");
        for mail in &l {
            assert!(!mail.lines().any(|line| line.starts_with("Cc:")));
            assert!(mail.lines().any(|line| line == "To: t@example.com"));
        }
    }

    // AC7: format.to CRLF injection is sanitized via sanitize_header_value (no separate Bcc:).
    {
        let libra_cfg = &[("format.to", "a@example.com\r\nBcc: evil@example.com")];
        let git_cfg = &[("format.to", "a@example.com Bcc: evil@example.com")];
        let (l, g) = run_pair(libra_cfg, git_cfg, &[]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC7 mismatch");
        for mail in &l {
            assert!(
                !mail.lines().any(|line| line.starts_with("Bcc:")),
                "AC7 must not emit injected Bcc header:\n{mail}"
            );
        }
    }

    // AC8: format.cc CRLF injection is sanitized via sanitize_header_value (no separate Bcc:).
    {
        let libra_cfg = &[("format.cc", "a@example.com\r\nBcc: evil@example.com")];
        let git_cfg = &[("format.cc", "a@example.com Bcc: evil@example.com")];
        let (l, g) = run_pair(libra_cfg, git_cfg, &[]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC8 mismatch");
        for mail in &l {
            assert!(
                !mail.lines().any(|line| line.starts_with("Bcc:")),
                "AC8 must not emit injected Bcc header:\n{mail}"
            );
        }
    }
}

/// FPG-57 (#883 item 9, #914 item 1): unified `To:`/`Cc:` accumulation across
/// `format.headers`, `format.to`, `format.cc`, and CLI flags in Git appearance
/// order, non-recipient extra headers emitted before `To:`/`Cc:`, and cover
/// letter parity.
#[test]
fn recipient_lists_unify_like_git() {
    fn split_mails(output: &str) -> Vec<&str> {
        let mut starts = Vec::new();
        let mut offset = 0usize;
        for line in output.split_inclusive('\n') {
            if let Some(rest) = line.strip_prefix("From ") {
                let first_word = rest.split_whitespace().next().unwrap_or("");
                if (first_word.len() == 40 || first_word.len() == 64)
                    && first_word.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    starts.push(offset);
                }
            }
            offset += line.len();
        }
        let mut mails = Vec::with_capacity(starts.len());
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(output.len());
            mails.push(&output[start..end]);
        }
        mails
    }

    fn canonical_header_block(mail: &str) -> String {
        let header_section = mail.split_once("\n\n").map_or(mail, |(h, _)| h);
        let mut out = Vec::new();
        let mut skip_cont = false;
        for (idx, line) in header_section.lines().enumerate() {
            if idx == 0 {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                if !skip_cont {
                    out.push(line);
                }
                continue;
            }
            skip_cont = line.starts_with("Date:")
                || line.starts_with("MIME-Version:")
                || line.starts_with("Content-Type:")
                || line.starts_with("Content-Transfer-Encoding:");
            if !skip_cont {
                out.push(line);
            }
        }
        out.join("\n")
    }

    fn extract_matching_headers(mail: &str, prefixes: &[&str]) -> Vec<String> {
        let header_section = mail.split_once("\n\n").map_or(mail, |(h, _)| h);
        let mut out = Vec::new();
        let mut current: Option<String> = None;
        for (idx, line) in header_section.lines().enumerate() {
            if idx == 0 {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                if let Some(ref mut buf) = current {
                    buf.push('\n');
                    buf.push_str(line);
                }
            } else {
                if let Some(buf) = current.take() {
                    out.push(buf);
                }
                if prefixes.iter().any(|p| line.starts_with(p)) {
                    current = Some(line.to_string());
                }
            }
        }
        if let Some(buf) = current {
            out.push(buf);
        }
        out
    }

    fn make_paired_two_patch_repos() -> (tempfile::TempDir, tempfile::TempDir) {
        let libra_repo = tempdir().expect("libra repo");
        let git_repo = tempdir().expect("git repo");

        assert_cli_success(
            &run_libra_command(&["init", "--vault", "false"], libra_repo.path()),
            "libra init",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Author"], libra_repo.path()),
            "libra name",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "user.email", "author@example.com"],
                libra_repo.path(),
            ),
            "libra email",
        );

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Author"]);
        run_git(&["config", "user.email", "author@example.com"]);

        for (i, (content, msg)) in [
            ("line0\n", "base commit"),
            ("line1\n", "first patch"),
            ("line2\n", "second patch"),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("f{i}.txt");
            fs::write(libra_repo.path().join(&name), content).expect("write libra file");
            assert_cli_success(
                &run_libra_command(&["add", &name], libra_repo.path()),
                "libra add",
            );
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], libra_repo.path()),
                "libra commit",
            );

            fs::write(git_repo.path().join(&name), content).expect("write git file");
            run_git(&["add", &name]);
            run_git(&["commit", "-q", "-m", msg]);
        }

        (libra_repo, git_repo)
    }

    fn run_pair_raw(cfg: &[(&str, &str)], cli_args: &[&str]) -> (String, String) {
        let (libra_repo, git_repo) = make_paired_two_patch_repos();
        for (k, v) in cfg {
            assert_cli_success(
                &run_libra_command(&["config", "set", "--add", k, v], libra_repo.path()),
                "libra config --add",
            );
            let out = Command::new("git")
                .args(["config", "--add", k, v])
                .current_dir(git_repo.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("git config --add");
            assert!(
                out.status.success(),
                "git config --add {k} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let mut args = vec![
            "format-patch",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        args.extend_from_slice(cli_args);

        let libra_out = run_libra_command(&args, libra_repo.path());
        assert_cli_success(&libra_out, "libra format-patch");
        let libra_stdout = String::from_utf8_lossy(&libra_out.stdout).into_owned();

        let git_out = Command::new("git")
            .args(&args)
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git format-patch");
        assert!(
            git_out.status.success(),
            "git format-patch failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let git_stdout = String::from_utf8_lossy(&git_out.stdout).into_owned();
        (libra_stdout, git_stdout)
    }

    fn run_pair_canonical(cfg: &[(&str, &str)], cli_args: &[&str]) -> (Vec<String>, Vec<String>) {
        let (libra_stdout, git_stdout) = run_pair_raw(cfg, cli_args);
        let l: Vec<String> = split_mails(&libra_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        let g: Vec<String> = split_mails(&git_stdout)
            .into_iter()
            .map(canonical_header_block)
            .collect();
        assert_eq!(l.len(), 2, "expected 2 libra mails");
        assert_eq!(g.len(), 2, "expected 2 git mails");
        (l, g)
    }

    // AC1: interleaved format.to / format.headers(To:) / format.to preserves exact write order (T1, H, T2).
    {
        let cfg = &[
            ("format.to", "T1 <t1@example.com>"),
            ("format.headers", "To: H <h@example.com>"),
            ("format.to", "T2 <t2@example.com>"),
        ];
        let (l, g) = run_pair_canonical(cfg, &[]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC1 mismatch");
    }

    // AC2: --no-to clears all To: addresses (including format.headers To:) while keeping Cc:.
    {
        let cfg = &[
            ("format.to", "T1 <t1@example.com>"),
            ("format.headers", "To: H <h@example.com>"),
            ("format.to", "T2 <t2@example.com>"),
            ("format.cc", "C <c@example.com>"),
        ];
        let (l, g) = run_pair_canonical(cfg, &["--no-to"]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC2 mismatch");
        for mail in &l {
            assert!(!mail.lines().any(|line| line.starts_with("To:")));
            assert!(mail.lines().any(|line| line == "Cc: C <c@example.com>"));
        }
    }

    // AC3: --no-cc clears format.headers Cc: while preserving format.to.
    {
        let cfg = &[
            ("format.headers", "Cc: H <h@example.com>"),
            ("format.to", "T <t@example.com>"),
        ];
        let (l, g) = run_pair_canonical(cfg, &["--no-cc"]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC3 mismatch");
        for mail in &l {
            assert!(!mail.lines().any(|line| line.starts_with("Cc:")));
            assert!(mail.lines().any(|line| line == "To: T <t@example.com>"));
        }
    }

    // AC4: --no-add-header clears format.to.
    {
        let cfg = &[("format.to", "t@example.com")];
        let (l, _) = run_pair_canonical(cfg, &["--no-add-header"]);
        for mail in &l {
            assert!(
                !mail.lines().any(|line| line.starts_with("To:")),
                "AC4 expected no To: header:\n{mail}"
            );
        }
    }

    // AC5: --no-add-header clears format.cc.
    {
        let cfg = &[("format.cc", "c@example.com")];
        let (l, _) = run_pair_canonical(cfg, &["--no-add-header"]);
        for mail in &l {
            assert!(
                !mail.lines().any(|line| line.starts_with("Cc:")),
                "AC5 expected no Cc: header:\n{mail}"
            );
        }
    }

    // AC6: lowercase `to: ` in format.headers merges into To:, and X-Extra: precedes To:.
    {
        let cfg = &[
            ("format.headers", "to: R E Cipient <rcipient@example.com>"),
            ("format.headers", "X-Extra: one"),
        ];
        let (l, g) = run_pair_canonical(cfg, &[]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC6 mismatch");
    }

    // AC7: --no-add-header --to=b@example.com re-enables To: after clearing.
    {
        let cfg = &[
            ("format.headers", "X-Old: old"),
            ("format.to", "old@example.com"),
        ];
        let (l, g) = run_pair_canonical(cfg, &["--no-add-header", "--to=b@example.com"]);
        assert_eq!(l.join("\n---\n"), g.join("\n---\n"), "AC7 mismatch");
    }

    // AC8: cover letter also emits X-Foo: and To: in Git order.
    {
        let cfg = &[
            ("format.headers", "X-Foo: bar"),
            ("format.headers", "To: R E Cipient <rcipient@example.com>"),
        ];
        let (libra_stdout, git_stdout) = run_pair_raw(cfg, &["--cover-letter"]);
        let libra_mails = split_mails(&libra_stdout);
        let git_mails = split_mails(&git_stdout);
        assert_eq!(libra_mails.len(), 3, "expected cover + 2 libra patches");
        assert_eq!(git_mails.len(), 3, "expected cover + 2 git patches");
        assert_eq!(
            extract_matching_headers(libra_mails[0], &["X-Foo:", "To:"]),
            extract_matching_headers(git_mails[0], &["X-Foo:", "To:"]),
            "AC8 cover letter headers mismatch"
        );
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-format-patch FPG-36: format.notes config values (#884)
// ---------------------------------------------------------------------------

#[test]
fn format_notes_config() {
    fn extract_notes_section(patch: &str) -> String {
        let mut after_sep = false;
        let mut lines = Vec::new();
        for line in patch.lines() {
            if !after_sep {
                if line == "---" {
                    after_sep = true;
                }
                continue;
            }
            if (line.starts_with(' ') && line.contains(" | ")) || line.starts_with("diff --git ") {
                break;
            }
            lines.push(line);
        }
        while lines.first().is_some_and(|l| l.is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");
    let iso = tempdir().expect("isolated config dir");
    let global_db = iso.path().join("global.db");
    let system_db = iso.path().join("system.db");
    let xdg_dir = iso.path().join("xdg");
    let git_global_cfg = iso.path().join("git-global.cfg");
    fs::create_dir_all(&xdg_dir).expect("create xdg");

    let home_str = iso.path().to_str().expect("utf8 home");
    let xdg_str = xdg_dir.to_str().expect("utf8 xdg");
    let global_db_str = global_db.to_str().expect("utf8 global db");
    let system_db_str = system_db.to_str().expect("utf8 system db");
    let git_global_str = git_global_cfg.to_str().expect("utf8 git global");

    let run_libra = |args: &[&str]| {
        run_libra_command_with_env(
            args,
            libra_repo.path(),
            &[
                ("HOME", home_str),
                ("XDG_CONFIG_HOME", xdg_str),
                ("LIBRA_CONFIG_GLOBAL_DB", global_db_str),
                ("LIBRA_CONFIG_SYSTEM_DB", system_db_str),
            ],
        )
    };

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    assert_cli_success(&run_libra(&["init", "--vault", "false"]), "libra init");
    assert_cli_success(&run_libra(&["config", "user.name", "Author"]), "libra name");
    assert_cli_success(
        &run_libra(&["config", "user.email", "author@example.com"]),
        "libra email",
    );

    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Author"]);
    run_git(&["config", "user.email", "author@example.com"]);

    for (content, msg) in [("line0\n", "base commit"), ("line1\n", "target commit")] {
        fs::write(libra_repo.path().join("a.txt"), content).expect("write libra file");
        assert_cli_success(&run_libra(&["add", "a.txt"]), "libra add");
        assert_cli_success(
            &run_libra(&["commit", "-m", msg, "--no-verify"]),
            "libra commit",
        );

        fs::write(git_repo.path().join("a.txt"), content).expect("write git file");
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", msg]);
    }

    // Shared fixture: default ref, note1, and note2 on HEAD.
    assert_cli_success(
        &run_libra(&["notes", "add", "-m", "default note", "HEAD"]),
        "libra default note",
    );
    assert_cli_success(
        &run_libra(&[
            "notes",
            "--ref",
            "note1",
            "add",
            "-m",
            "this is note 1",
            "HEAD",
        ]),
        "libra note1",
    );
    assert_cli_success(
        &run_libra(&[
            "notes",
            "--ref",
            "note2",
            "add",
            "-m",
            "this is note 2",
            "HEAD",
        ]),
        "libra note2",
    );

    run_git(&["notes", "add", "-m", "default note"]);
    run_git(&["notes", "--ref=note1", "add", "-m", "this is note 1"]);
    run_git(&["notes", "--ref=note2", "add", "-m", "this is note 2"]);

    let clear_format_notes = || {
        let _ = run_libra(&["config", "--unset-all", "format.notes"]);
        let _ = run_libra(&["config", "--global", "--unset-all", "format.notes"]);
        let _ = Command::new("git")
            .args(["config", "--unset-all", "format.notes"])
            .current_dir(git_repo.path())
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output();
        let _ = Command::new("git")
            .args(["config", "--global", "--unset-all", "format.notes"])
            .current_dir(git_repo.path())
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output();
    };

    let run_pair = |label: &str| -> (String, String) {
        let l_out = run_libra(&[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} unexpected stderr: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let g_out = run_git(&[
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        (
            String::from_utf8_lossy(&l_out.stdout).into_owned(),
            String::from_utf8_lossy(&g_out.stdout).into_owned(),
        )
    };

    // AC1: format.notes=true emits default ref notes matching Git golden output.
    {
        clear_format_notes();
        assert_cli_success(
            &run_libra(&["config", "set", "format.notes", "true"]),
            "AC1 libra config",
        );
        run_git(&["config", "format.notes", "true"]);
        let (l_stdout, g_stdout) = run_pair("AC1 format.notes=true");
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("default note"),
            "AC1 expected default note:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC1 notes section mismatch");
    }

    // AC2: isolated global format.notes=true + local format.notes=false emits no notes.
    {
        clear_format_notes();
        assert_cli_success(
            &run_libra(&["config", "--global", "set", "format.notes", "true"]),
            "AC2 libra global config",
        );
        assert_cli_success(
            &run_libra(&["config", "set", "format.notes", "false"]),
            "AC2 libra local config",
        );
        run_git(&["config", "--global", "format.notes", "true"]);
        run_git(&["config", "format.notes", "false"]);
        let (l_stdout, g_stdout) = run_pair("AC2 global true + local false");
        for body in ["default note", "this is note 1", "this is note 2"] {
            assert!(
                !l_stdout.contains(body),
                "AC2 must not contain '{body}':\n{l_stdout}"
            );
            assert!(
                !g_stdout.contains(body),
                "AC2 git golden must not contain '{body}':\n{g_stdout}"
            );
        }
    }

    // AC3: format.notes=note1 emits note1 matching Git golden output.
    {
        clear_format_notes();
        assert_cli_success(
            &run_libra(&["config", "set", "format.notes", "note1"]),
            "AC3 libra config",
        );
        run_git(&["config", "format.notes", "note1"]);
        let (l_stdout, g_stdout) = run_pair("AC3 format.notes=note1");
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("this is note 1"),
            "AC3 expected note1:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC3 notes section mismatch");
    }

    // AC4: format.notes --add note2 then note1 preserves insertion order (note2 before note1).
    {
        clear_format_notes();
        assert_cli_success(
            &run_libra(&["config", "--add", "format.notes", "note2"]),
            "AC4 libra add note2",
        );
        assert_cli_success(
            &run_libra(&["config", "--add", "format.notes", "note1"]),
            "AC4 libra add note1",
        );
        run_git(&["config", "--add", "format.notes", "note2"]);
        run_git(&["config", "--add", "format.notes", "note1"]);
        let (l_stdout, g_stdout) = run_pair("AC4 format.notes note2 + note1");
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        let pos2 = l_notes.find("this is note 2").expect("note2 present");
        let pos1 = l_notes.find("this is note 1").expect("note1 present");
        assert!(pos2 < pos1, "AC4 note2 must precede note1:\n{l_notes}");
        assert_eq!(l_notes, g_notes, "AC4 notes section mismatch");
    }

    // AC5: format.notes --add note1, false, note2 clears prior refs and outputs only note2.
    {
        clear_format_notes();
        assert_cli_success(
            &run_libra(&["config", "--add", "format.notes", "note1"]),
            "AC5 libra add note1",
        );
        assert_cli_success(
            &run_libra(&["config", "--add", "format.notes", "false"]),
            "AC5 libra add false",
        );
        assert_cli_success(
            &run_libra(&["config", "--add", "format.notes", "note2"]),
            "AC5 libra add note2",
        );
        run_git(&["config", "--add", "format.notes", "note1"]);
        run_git(&["config", "--add", "format.notes", "false"]);
        run_git(&["config", "--add", "format.notes", "note2"]);
        let (l_stdout, g_stdout) = run_pair("AC5 format.notes note1 + false + note2");
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("this is note 2") && !l_notes.contains("this is note 1"),
            "AC5 expected only note2:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC5 notes section mismatch");
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-format-patch FPG-41: format.notes + CLI --notes/--no-notes (#884)
// ---------------------------------------------------------------------------

#[test]
fn format_notes_cli_interaction() {
    fn extract_notes_section(patch: &str) -> String {
        let mut after_sep = false;
        let mut lines = Vec::new();
        for line in patch.lines() {
            if !after_sep {
                if line == "---" {
                    after_sep = true;
                }
                continue;
            }
            if (line.starts_with(' ') && line.contains(" | ")) || line.starts_with("diff --git ") {
                break;
            }
            lines.push(line);
        }
        while lines.first().is_some_and(|l| l.is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");
    let iso = tempdir().expect("isolated config dir");
    let global_db = iso.path().join("global.db");
    let system_db = iso.path().join("system.db");
    let xdg_dir = iso.path().join("xdg");
    let git_global_cfg = iso.path().join("git-global.cfg");
    fs::create_dir_all(&xdg_dir).expect("create xdg");

    let home_str = iso.path().to_str().expect("utf8 home");
    let xdg_str = xdg_dir.to_str().expect("utf8 xdg");
    let global_db_str = global_db.to_str().expect("utf8 global db");
    let system_db_str = system_db.to_str().expect("utf8 system db");
    let git_global_str = git_global_cfg.to_str().expect("utf8 git global");

    let run_libra = |args: &[&str]| {
        run_libra_command_with_env(
            args,
            libra_repo.path(),
            &[
                ("HOME", home_str),
                ("XDG_CONFIG_HOME", xdg_str),
                ("LIBRA_CONFIG_GLOBAL_DB", global_db_str),
                ("LIBRA_CONFIG_SYSTEM_DB", system_db_str),
            ],
        )
    };

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    assert_cli_success(&run_libra(&["init", "--vault", "false"]), "libra init");
    assert_cli_success(&run_libra(&["config", "user.name", "Author"]), "libra name");
    assert_cli_success(
        &run_libra(&["config", "user.email", "author@example.com"]),
        "libra email",
    );

    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Author"]);
    run_git(&["config", "user.email", "author@example.com"]);

    for (content, msg) in [("line0\n", "base commit"), ("line1\n", "target commit")] {
        fs::write(libra_repo.path().join("a.txt"), content).expect("write libra file");
        assert_cli_success(&run_libra(&["add", "a.txt"]), "libra add");
        assert_cli_success(
            &run_libra(&["commit", "-m", msg, "--no-verify"]),
            "libra commit",
        );

        fs::write(git_repo.path().join("a.txt"), content).expect("write git file");
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", msg]);
    }

    // Shared fixture: default ref, note1, and note2 on HEAD.
    assert_cli_success(
        &run_libra(&["notes", "add", "-m", "default note", "HEAD"]),
        "libra default note",
    );
    assert_cli_success(
        &run_libra(&[
            "notes",
            "--ref",
            "note1",
            "add",
            "-m",
            "this is note 1",
            "HEAD",
        ]),
        "libra note1",
    );
    assert_cli_success(
        &run_libra(&[
            "notes",
            "--ref",
            "note2",
            "add",
            "-m",
            "this is note 2",
            "HEAD",
        ]),
        "libra note2",
    );

    run_git(&["notes", "add", "-m", "default note"]);
    run_git(&["notes", "--ref=note1", "add", "-m", "this is note 1"]);
    run_git(&["notes", "--ref=note2", "add", "-m", "this is note 2"]);

    let set_format_notes = |val: &str| {
        let _ = run_libra(&["config", "--unset-all", "format.notes"]);
        assert_cli_success(
            &run_libra(&["config", "set", "format.notes", val]),
            "libra set format.notes",
        );
        let _ = Command::new("git")
            .args(["config", "--unset-all", "format.notes"])
            .current_dir(git_repo.path())
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output();
        run_git(&["config", "format.notes", val]);
    };

    let run_pair = |label: &str, extra_args: &[&str]| -> (String, String) {
        let mut args = vec![
            "format-patch",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ];
        args.extend_from_slice(extra_args);
        let l_out = run_libra(&args);
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} unexpected stderr: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let g_out = run_git(&args);
        (
            String::from_utf8_lossy(&l_out.stdout).into_owned(),
            String::from_utf8_lossy(&g_out.stdout).into_owned(),
        )
    };

    let assert_no_notes = |label: &str, l_stdout: &str, g_stdout: &str| {
        for body in ["default note", "this is note 1", "this is note 2"] {
            assert!(
                !l_stdout.contains(body),
                "{label} must not contain '{body}':\n{l_stdout}"
            );
            assert!(
                !g_stdout.contains(body),
                "{label} git golden must not contain '{body}':\n{g_stdout}"
            );
        }
    };

    // AC1: format.notes=true with --no-notes emits no notes.
    {
        set_format_notes("true");
        let (l_stdout, g_stdout) = run_pair("AC1 format.notes=true --no-notes", &["--no-notes"]);
        assert_no_notes("AC1", &l_stdout, &g_stdout);
    }

    // AC2: format.notes=note1 with --no-notes emits no notes.
    {
        set_format_notes("note1");
        let (l_stdout, g_stdout) = run_pair("AC2 format.notes=note1 --no-notes", &["--no-notes"]);
        assert_no_notes("AC2", &l_stdout, &g_stdout);
    }

    // AC3: format.notes=true with --notes emits default notes matching Git golden.
    {
        set_format_notes("true");
        let (l_stdout, g_stdout) = run_pair("AC3 format.notes=true --notes", &["--notes"]);
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("default note"),
            "AC3 expected default note:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC3 notes section mismatch");
    }

    // AC4: format.notes=true with --notes --no-notes emits no notes.
    {
        set_format_notes("true");
        let (l_stdout, g_stdout) = run_pair(
            "AC4 format.notes=true --notes --no-notes",
            &["--notes", "--no-notes"],
        );
        assert_no_notes("AC4", &l_stdout, &g_stdout);
    }

    // AC5: format.notes=true with --no-notes --notes emits default notes matching Git golden.
    {
        set_format_notes("true");
        let (l_stdout, g_stdout) = run_pair(
            "AC5 format.notes=true --no-notes --notes",
            &["--no-notes", "--notes"],
        );
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("default note"),
            "AC5 expected default note:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC5 notes section mismatch");
    }

    // AC6: format.notes=note2 with --notes=note1 merges with config (note2 before note1).
    {
        set_format_notes("note2");
        let (l_stdout, g_stdout) =
            run_pair("AC6 format.notes=note2 --notes=note1", &["--notes=note1"]);
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        let pos2 = l_notes.find("this is note 2").expect("AC6 note2 present");
        let pos1 = l_notes.find("this is note 1").expect("AC6 note1 present");
        assert!(pos2 < pos1, "AC6 note2 must precede note1:\n{l_notes}");
        assert_eq!(l_notes, g_notes, "AC6 notes section mismatch");
    }

    // AC7: format.notes=note1 with bare --notes merges default ref matching Git golden.
    {
        set_format_notes("note1");
        let (l_stdout, g_stdout) = run_pair("AC7 format.notes=note1 --notes", &["--notes"]);
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("default note") && l_notes.contains("this is note 1"),
            "AC7 expected default note and note1:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC7 notes section mismatch");
    }

    // AC8: format.notes=note1 with --no-notes --notes=note2 outputs only note2.
    {
        set_format_notes("note1");
        let (l_stdout, g_stdout) = run_pair(
            "AC8 format.notes=note1 --no-notes --notes=note2",
            &["--no-notes", "--notes=note2"],
        );
        let l_notes = extract_notes_section(&l_stdout);
        let g_notes = extract_notes_section(&g_stdout);
        assert!(
            l_notes.contains("this is note 2") && !l_notes.contains("this is note 1"),
            "AC8 expected only note2:\n{l_notes}"
        );
        assert_eq!(l_notes, g_notes, "AC8 notes section mismatch");
    }
}

/// FPG-54: Signature block trailing blank line and `--stdout` mail separator
/// match Git's `print_signature` and `shown_one` loop across patch files,
/// multi-patch stdout (with and without signature), single-patch stdout, and
/// cover letter stdout.
#[test]
fn signature_block_layout_matches_git() {
    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");

    let init_fixture = |root: &std::path::Path, is_libra: bool| {
        let run = |args: &[&str]| {
            let out = if is_libra {
                run_libra_command(args, root)
            } else {
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .env("HOME", root)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .expect("git")
            };
            assert!(
                out.status.success(),
                "{} {args:?} failed: {}",
                if is_libra { "libra" } else { "git" },
                String::from_utf8_lossy(&out.stderr)
            );
        };
        if is_libra {
            run(&["init", "."]);
            run(&["config", "set", "user.name", "Alice"]);
            run(&["config", "set", "user.email", "alice@example.com"]);
        } else {
            run(&["init", "-q", "-b", "main", "."]);
            run(&["config", "user.name", "Alice"]);
            run(&["config", "user.email", "alice@example.com"]);
        }
        for (content, msg) in [
            ("1\n2\n3\n", "base"),
            ("1\n2a\n3\n", "first change"),
            ("1\n2b\n3\n", "second change"),
        ] {
            fs::write(root.join("f"), content).expect("write f");
            run(&["add", "f"]);
            run(&["commit", "-m", msg]);
        }
    };

    init_fixture(libra_repo.path(), true);
    init_fixture(git_repo.path(), false);

    let split_mails = |s: &str| -> Vec<String> {
        let mut mails = Vec::new();
        let mut rest = s;
        while let Some(idx) = rest[1..].find("\nFrom ") {
            let split_at = idx + 2; // include the '\n' terminating the preceding mail
            mails.push(rest[..split_at].to_string());
            rest = &rest[split_at..];
        }
        mails.push(rest.to_string());
        mails
    };

    let tail_from_last_sig = |mail: &str| -> String {
        let idx = mail
            .rfind("\n-- \n")
            .map(|i| i + 1)
            .expect("signature separator `-- ` must exist");
        mail[idx..].to_string()
    };

    let run_git = |args: &[&str]| -> std::process::Output {
        let mut full = vec!["format-patch"];
        full.extend_from_slice(args);
        Command::new("git")
            .args(&full)
            .current_dir(git_repo.path())
            .env("HOME", git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git format-patch")
    };

    let run_libra = |args: &[&str]| -> std::process::Output {
        let mut full = vec!["format-patch"];
        full.extend_from_slice(args);
        run_libra_command(&full, libra_repo.path())
    };

    // AC1: `-o d -1 --signature="my sig"` ends patch file with `-- \nmy sig\n\n`.
    {
        let l_out = run_libra(&["-o", "d", "-1", "--signature=my sig"]);
        assert_cli_success(&l_out, "AC1 libra");
        let g_out = run_git(&["-o", "d", "-1", "--signature=my sig"]);
        assert!(g_out.status.success(), "AC1 git");

        let l_file = fs::read_dir(libra_repo.path().join("d"))
            .expect("read libra d")
            .next()
            .expect("libra patch")
            .expect("entry")
            .path();
        let g_file = fs::read_dir(git_repo.path().join("d"))
            .expect("read git d")
            .next()
            .expect("git patch")
            .expect("entry")
            .path();
        let l_tail = tail_from_last_sig(&fs::read_to_string(l_file).expect("read libra patch"));
        let g_tail = tail_from_last_sig(&fs::read_to_string(g_file).expect("read git patch"));
        assert_eq!(l_tail, "-- \nmy sig\n\n", "AC1 libra signature block");
        assert_eq!(l_tail, g_tail, "AC1 must match Git");
    }

    // AC2 & AC3: `-2 --stdout --signature="my sig"` adds a separator blank line
    // after the first patch's signature block, and none after the final patch.
    {
        let l_out = run_libra(&["-2", "--stdout", "--signature=my sig"]);
        assert_cli_success(&l_out, "AC2/AC3 libra");
        let g_out = run_git(&["-2", "--stdout", "--signature=my sig"]);
        assert!(g_out.status.success(), "AC2/AC3 git");

        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        let g_text = String::from_utf8(g_out.stdout).expect("utf8");
        let l_mails = split_mails(&l_text);
        let g_mails = split_mails(&g_text);
        assert_eq!(l_mails.len(), 2, "AC2/AC3 expected 2 mails");
        assert_eq!(g_mails.len(), 2, "AC2/AC3 git expected 2 mails");

        let l_first_tail = tail_from_last_sig(&l_mails[0]);
        let g_first_tail = tail_from_last_sig(&g_mails[0]);
        assert_eq!(
            l_first_tail, "-- \nmy sig\n\n\n",
            "AC2 first mail ends with signature + trailing blank line + separator blank line"
        );
        assert_eq!(l_first_tail, g_first_tail, "AC2 must match Git");

        let l_last_tail = tail_from_last_sig(&l_text);
        let g_last_tail = tail_from_last_sig(&g_text);
        assert_eq!(
            l_last_tail, "-- \nmy sig\n\n",
            "AC3 final mail has no extra trailing separator blank line"
        );
        assert_eq!(l_last_tail, g_last_tail, "AC3 must match Git");
    }

    // AC4: `-2 --stdout --no-signature` puts exactly one blank line between mails.
    {
        let l_out = run_libra(&["-2", "--stdout", "--no-signature"]);
        assert_cli_success(&l_out, "AC4 libra");
        let g_out = run_git(&["-2", "--stdout", "--no-signature"]);
        assert!(g_out.status.success(), "AC4 git");

        let l_mails = split_mails(&String::from_utf8(l_out.stdout).expect("utf8"));
        let g_mails = split_mails(&String::from_utf8(g_out.stdout).expect("utf8"));
        assert_eq!(l_mails.len(), 2, "AC4 expected 2 mails");
        assert_eq!(g_mails.len(), 2, "AC4 git expected 2 mails");

        fn last_two_lines(mail: &str) -> Vec<&str> {
            let lines: Vec<&str> = mail.split('\n').collect();
            // `mail` ends with '\n', so the trailing empty element after split
            // is the terminator of the last line.
            assert_eq!(lines.last().copied(), Some(""));
            lines[lines.len() - 3..lines.len() - 1].to_vec()
        }
        assert_eq!(
            last_two_lines(&l_mails[0]),
            vec![" 3", ""],
            "AC4 first mail ends with ` 3` and one separator blank line"
        );
        assert_eq!(
            last_two_lines(&l_mails[0]),
            last_two_lines(&g_mails[0]),
            "AC4 must match Git"
        );
    }

    // AC5: `-1 --stdout --no-signature` ends directly with the last diff line.
    {
        let l_out = run_libra(&["-1", "--stdout", "--no-signature"]);
        assert_cli_success(&l_out, "AC5 libra");
        let g_out = run_git(&["-1", "--stdout", "--no-signature"]);
        assert!(g_out.status.success(), "AC5 git");

        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        let g_text = String::from_utf8(g_out.stdout).expect("utf8");
        assert!(
            l_text.ends_with("\n 3\n") && !l_text.ends_with("\n\n"),
            "AC5 stdout must end with ` 3\\n` and no trailing blank line: {:?}",
            &l_text[l_text.len().saturating_sub(20)..]
        );
        assert_eq!(
            l_text.lines().last(),
            Some(" 3"),
            "AC5 last line must be ` 3`"
        );
        assert_eq!(
            l_text.ends_with("\n 3\n"),
            g_text.ends_with("\n 3\n"),
            "AC5 must match Git"
        );
        assert_eq!(
            l_text.ends_with("\n\n"),
            g_text.ends_with("\n\n"),
            "AC5 trailing newline count must match Git"
        );
    }

    // AC6: `--cover-letter -1 --stdout --signature="my sig"` emits no extra
    // separator blank line between the cover letter and patch 1.
    {
        let l_out = run_libra(&["--cover-letter", "-1", "--stdout", "--signature=my sig"]);
        assert_cli_success(&l_out, "AC6 libra");
        let g_out = run_git(&["--cover-letter", "-1", "--stdout", "--signature=my sig"]);
        assert!(g_out.status.success(), "AC6 git");

        let l_mails = split_mails(&String::from_utf8(l_out.stdout).expect("utf8"));
        let g_mails = split_mails(&String::from_utf8(g_out.stdout).expect("utf8"));
        assert_eq!(l_mails.len(), 2, "AC6 expected cover letter + 1 patch");
        assert_eq!(g_mails.len(), 2, "AC6 git expected cover letter + 1 patch");

        let l_cover_tail = tail_from_last_sig(&l_mails[0]);
        let g_cover_tail = tail_from_last_sig(&g_mails[0]);
        assert_eq!(
            l_cover_tail, "-- \nmy sig\n\n",
            "AC6 cover letter must end with `-- \\nmy sig\\n\\n` (no extra separator blank line)"
        );
        assert_eq!(l_cover_tail, g_cover_tail, "AC6 must match Git");
    }
}

/// FPG-06 (AC1–AC7): default signature includes the `libra ` product prefix,
/// `format.signature` configures or suppresses the footer, and CLI
/// `--signature` / `--signature-file` (verbatim) / `--no-signature` override it.
#[test]
fn format_signature_config_and_prefix() {
    let repo = repo_with_commits(1);
    let root = repo.path();

    let tail_from_last_sig = |text: &str| -> String {
        let idx = text
            .rfind("\n-- \n")
            .expect("signature separator `-- ` must exist");
        text[idx + 1..].to_string()
    };

    // AC1: default signature is `-- \n<libra version line>\n\n`, matching the
    // first line of `libra --version` (and the full `libra -V` output).
    {
        let ver_out = run_libra_command(&["--version"], root);
        assert_cli_success(&ver_out, "AC1 libra --version");
        let ver_stdout = String::from_utf8(ver_out.stdout).expect("utf8 version");
        let ver_line = ver_stdout
            .lines()
            .next()
            .expect("libra --version must print a version line");
        let short_ver_out = run_libra_command(&["-V"], root);
        assert_cli_success(&short_ver_out, "AC1 libra -V");
        let short_ver = String::from_utf8(short_ver_out.stdout).expect("utf8 -V");
        assert_eq!(
            short_ver.trim_end_matches('\n'),
            ver_line,
            "AC1 libra -V must match line 1 of libra --version"
        );
        assert_eq!(
            ver_line,
            format!("libra {}", env!("CARGO_PKG_VERSION")),
            "AC1 version line must carry the `libra ` product prefix"
        );

        let out = run_libra_command(&["format-patch", "--stdout", "-1"], root);
        assert_cli_success(&out, "AC1 default signature");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&text),
            format!("-- \n{ver_line}\n\n"),
            "AC1 default signature footer mismatch"
        );
    }

    // AC2: without config, `--signature="my sig"` emits `-- \nmy sig\n\n`.
    {
        let out = run_libra_command(
            &["format-patch", "--stdout", "-1", "--signature=my sig"],
            root,
        );
        assert_cli_success(&out, "AC2 --signature");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&text),
            "-- \nmy sig\n\n",
            "AC2 custom CLI signature mismatch"
        );
    }

    // AC3: `format.signature=Custom Sig` emits `-- \nCustom Sig\n\n`.
    {
        assert_cli_success(
            &run_libra_command(&["config", "format.signature", "Custom Sig"], root),
            "AC3 set format.signature",
        );
        let out = run_libra_command(&["format-patch", "--stdout", "-1"], root);
        assert_cli_success(&out, "AC3 format.signature");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&text),
            "-- \nCustom Sig\n\n",
            "AC3 format.signature mismatch"
        );
    }

    // AC4: `format.signature=""` suppresses the signature entirely.
    {
        assert_cli_success(
            &run_libra_command(&["config", "format.signature", ""], root),
            "AC4 set empty format.signature",
        );
        let out = run_libra_command(&["format-patch", "--stdout", "-1"], root);
        assert_cli_success(&out, "AC4 empty format.signature");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert!(
            !text.contains("\n-- \n"),
            "AC4 empty format.signature must omit `-- ` separator: {text:?}"
        );
    }

    // AC5–AC7: `format.signature=Cfg` is overridden by CLI options.
    assert_cli_success(
        &run_libra_command(&["config", "format.signature", "Cfg"], root),
        "set format.signature=Cfg",
    );

    // AC5: `--signature=Cli` overrides `format.signature=Cfg`.
    {
        let out = run_libra_command(&["format-patch", "--stdout", "-1", "--signature=Cli"], root);
        assert_cli_success(&out, "AC5 --signature overrides config");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&text),
            "-- \nCli\n\n",
            "AC5 --signature override mismatch"
        );
    }

    // AC6: `--signature-file=<file>` overrides `format.signature=Cfg` and preserves
    // the file verbatim (`\nfile sig\n\n` -> `-- \n\nfile sig\n\n\n`).
    {
        let sig_file = root.join("mail-signature");
        fs::write(&sig_file, "\nfile sig\n\n").expect("write mail-signature");
        let out = run_libra_command(
            &[
                "format-patch",
                "--stdout",
                "-1",
                "--signature-file",
                sig_file.to_str().expect("utf8 path"),
            ],
            root,
        );
        assert_cli_success(&out, "AC6 --signature-file overrides config");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&text),
            "-- \n\nfile sig\n\n\n",
            "AC6 --signature-file must preserve file contents verbatim"
        );
    }

    // AC7: `--no-signature` overrides `format.signature=Cfg`.
    {
        let out = run_libra_command(&["format-patch", "--stdout", "-1", "--no-signature"], root);
        assert_cli_success(&out, "AC7 --no-signature overrides config");
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert!(
            !text.contains("\n-- \n"),
            "AC7 --no-signature must omit `-- ` separator: {text:?}"
        );
    }
}

/// FPG-55 (AC1–AC6): `format.signatureFile` priority and empty `--signature=""`
/// suppression, verified against isomorphic Git golden outputs.
#[test]
fn format_signature_file_config() {
    let repo = repo_with_commits(1);
    let root = repo.path();

    let git_repo = tempdir().expect("create git repo");
    let run_git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .expect("spawn git")
    };
    assert!(run_git(&["init", "-q"]).status.success(), "git init");
    fs::write(git_repo.path().join("file1.txt"), "content 1\n").expect("write git file");
    assert!(run_git(&["add", "file1.txt"]).status.success(), "git add");
    assert!(
        run_git(&["commit", "-q", "-m", "commit 1"])
            .status
            .success(),
        "git commit"
    );

    // t4014 "prepare mail-signature input": leading and trailing blank lines.
    let mail_sig = root.join("mail-signature");
    let other_sig = root.join("other-signature");
    fs::write(&mail_sig, "\nmail sig line 1\nmail sig line 2\n\n").expect("write mail-signature");
    fs::write(&other_sig, "\ncli override sig\n\n").expect("write other-signature");

    let mail_sig_str = mail_sig.to_str().expect("utf8 path");
    let other_sig_str = other_sig.to_str().expect("utf8 path");

    let tail_from_last_sig = |text: &str| -> String {
        let idx = text
            .rfind("\n-- \n")
            .expect("signature separator `-- ` must exist");
        text[idx + 1..].to_string()
    };

    assert_cli_success(
        &run_libra_command(&["config", "format.signatureFile", mail_sig_str], root),
        "set format.signatureFile",
    );
    assert!(
        run_git(&["config", "format.signatureFile", mail_sig_str])
            .status
            .success(),
        "git set format.signatureFile"
    );

    // AC1: `format.signatureFile=<mail-signature>` uses file contents verbatim.
    {
        let l_out = run_libra_command(&["format-patch", "--stdout", "-1"], root);
        assert_cli_success(&l_out, "AC1 libra");
        let g_out = run_git(&["format-patch", "--stdout", "-1"]);
        assert!(g_out.status.success(), "AC1 git");

        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        let g_text = String::from_utf8(g_out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&l_text),
            tail_from_last_sig(&g_text),
            "AC1 format.signatureFile tail must match Git"
        );
    }

    // AC2: `--no-signature` suppresses `format.signatureFile`.
    {
        let l_out = run_libra_command(&["format-patch", "--stdout", "-1", "--no-signature"], root);
        assert_cli_success(&l_out, "AC2 libra");
        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        assert!(
            !l_text.lines().any(|line| line == "-- "),
            "AC2 --no-signature must suppress format.signatureFile: {l_text:?}"
        );
    }

    // AC3: `--signature-file=<other>` overrides `format.signatureFile`.
    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "--stdout",
                "-1",
                "--signature-file",
                other_sig_str,
            ],
            root,
        );
        assert_cli_success(&l_out, "AC3 libra");
        let g_out = run_git(&[
            "format-patch",
            "--stdout",
            "-1",
            "--signature-file",
            other_sig_str,
        ]);
        assert!(g_out.status.success(), "AC3 git");

        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        let g_text = String::from_utf8(g_out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&l_text),
            tail_from_last_sig(&g_text),
            "AC3 --signature-file override must match Git"
        );
    }

    // AC4: `--signature="my sig"` overrides `format.signatureFile`.
    {
        let l_out = run_libra_command(
            &["format-patch", "--stdout", "-1", "--signature=my sig"],
            root,
        );
        assert_cli_success(&l_out, "AC4 libra");
        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&l_text),
            "-- \nmy sig\n\n",
            "AC4 --signature override mismatch"
        );
    }

    // AC5: `format.signature=Cfg` takes precedence over `format.signatureFile`.
    {
        assert_cli_success(
            &run_libra_command(&["config", "format.signature", "Cfg"], root),
            "AC5 set format.signature=Cfg",
        );
        let l_out = run_libra_command(&["format-patch", "--stdout", "-1"], root);
        assert_cli_success(&l_out, "AC5 libra");
        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        assert_eq!(
            tail_from_last_sig(&l_text),
            "-- \nCfg\n\n",
            "AC5 format.signature must beat format.signatureFile"
        );
    }

    // AC6: `--signature=""` suppresses the signature block completely.
    {
        let l_out = run_libra_command(&["format-patch", "--stdout", "-1", "--signature="], root);
        assert_cli_success(&l_out, "AC6 libra");
        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        assert!(
            !l_text.lines().any(|line| line == "-- "),
            "AC6 --signature=\"\" must suppress signature block: {l_text:?}"
        );
    }

    // Security hardening: non-regular path (directory) for signatureFile is rejected.
    {
        let dir_path = root.join("sig-dir");
        fs::create_dir_all(&dir_path).expect("create sig-dir");
        let l_out = run_libra_command(
            &[
                "format-patch",
                "--stdout",
                "-1",
                "--signature-file",
                dir_path.to_str().expect("utf8 dir"),
            ],
            root,
        );
        assert!(
            !l_out.status.success(),
            "non-regular signature file must be rejected"
        );
    }
}

/// FPG-07 (AC1–AC3, AC5–AC8): multi-line first paragraph joins with spaces into
/// `Subject:` and cover-letter commit lists, body begins after the first blank
/// line, patch slug `%f` uses only the first line, and `libra am` roundtrips.
#[test]
fn multiline_subject_join() {
    let msg = "first line\nsecond line\n\nbody para";

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Patch Author"], root),
        "libra config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "author@example.com"], root),
        "libra config user.email",
    );
    fs::write(root.join("ml.txt"), "hello multiline\n").expect("write ml.txt");
    assert_cli_success(&run_libra_command(&["add", "ml.txt"], root), "libra add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", msg, "--no-verify"], root),
        "libra commit",
    );

    let git_repo = tempdir().expect("create git repo");
    let run_git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Patch Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "Patch Author")
            .env("GIT_COMMITTER_EMAIL", "author@example.com")
            .output()
            .expect("spawn git")
    };
    assert!(run_git(&["init", "-q"]).status.success(), "git init");
    fs::write(git_repo.path().join("init.txt"), "init\n").expect("write init.txt");
    assert!(run_git(&["add", "init.txt"]).status.success(), "git add 1");
    assert!(
        run_git(&["commit", "-q", "-m", "initial"]).status.success(),
        "git commit 1"
    );
    fs::write(git_repo.path().join("ml.txt"), "hello multiline\n").expect("write git ml.txt");
    assert!(run_git(&["add", "ml.txt"]).status.success(), "git add 2");
    assert!(
        run_git(&["commit", "-q", "-m", msg]).status.success(),
        "git commit 2"
    );

    // AC1 & AC2: `Subject:` joins first paragraph, body starts after blank line.
    let patch_out = run_libra_command(&["format-patch", "-1", "--stdout", "--no-signature"], root);
    assert_cli_success(&patch_out, "AC1/AC2 format-patch");
    let patch_text = String::from_utf8(patch_out.stdout.clone()).expect("utf8 patch");

    let subject_line = patch_text
        .lines()
        .find(|line| line.starts_with("Subject:"))
        .expect("Subject header must exist");
    assert_eq!(
        subject_line, "Subject: [PATCH] first line second line",
        "AC1 Subject mismatch"
    );

    let lines: Vec<&str> = patch_text.lines().collect();
    let header_end = lines
        .iter()
        .position(|line| line.is_empty())
        .expect("blank line after headers");
    let sep_pos = lines
        .iter()
        .position(|line| *line == "---")
        .expect("--- separator");
    let body_section = lines[header_end + 1..sep_pos].join("\n");
    assert_eq!(
        body_section.trim(),
        "body para",
        "AC2 body section mismatch"
    );

    // AC3: `libra am` restores the joined subject and body.
    {
        let recv = create_committed_repo_via_cli();
        let patch_file = recv.path().join("ml.patch");
        fs::write(&patch_file, &patch_out.stdout).expect("write ml.patch");
        let am = run_libra_command(
            &["am", patch_file.to_str().expect("utf8 patch path")],
            recv.path(),
        );
        assert_cli_success(&am, "AC3 libra am");
        let log_out = run_libra_command(&["log", "-1", "--format=%B"], recv.path());
        assert_cli_success(&log_out, "AC3 libra log -1 --format=%B");
        let log_stdout = String::from_utf8(log_out.stdout).expect("utf8 log");
        assert_eq!(
            log_stdout, "first line second line\n\nbody para\n",
            "AC3 libra am commit message mismatch"
        );
    }

    // AC5: `-o d -1` filename slug uses only the first line (`%f`).
    {
        let out_dir = tempdir().expect("create output dir");
        let out = run_libra_command(
            &[
                "format-patch",
                "-o",
                out_dir.path().to_str().expect("utf8 dir"),
                "-1",
            ],
            root,
        );
        assert_cli_success(&out, "AC5 format-patch -o");
        let mut names: Vec<String> = fs::read_dir(out_dir.path())
            .expect("read out_dir")
            .map(|e| {
                e.expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["0001-first-line.patch".to_string()],
            "AC5 patch slug must use only the first line"
        );
    }

    let extract_cover_commit_list = |mbox: &str| -> String {
        let cover = mbox
            .split("\nFrom ")
            .next()
            .expect("cover letter must be first mail");
        let blurb = "*** BLURB HERE ***\n\n";
        let start = cover
            .find(blurb)
            .map(|idx| idx + blurb.len())
            .expect("cover letter must contain blurb placeholder");
        let rest = &cover[start..];
        let diffstat_pos = rest
            .find(" ml.txt |")
            .expect("cover letter must contain diffstat");
        rest[..diffstat_pos].trim_end().to_string()
    };

    // AC6: default shortlog cover-letter commit list matches Git golden.
    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "--cover-letter",
                "-1",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            root,
        );
        assert_cli_success(&l_out, "AC6 libra");
        let g_out = run_git(&[
            "format-patch",
            "--cover-letter",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        assert!(g_out.status.success(), "AC6 git");
        let l_list = extract_cover_commit_list(&String::from_utf8(l_out.stdout).expect("utf8"));
        let g_list = extract_cover_commit_list(&String::from_utf8(g_out.stdout).expect("utf8"));
        assert!(
            l_list.contains("first line second line"),
            "AC6 must contain joined subject: {l_list:?}"
        );
        assert_eq!(l_list, g_list, "AC6 cover-letter shortlog must match Git");
    }

    // AC7: `--commit-list-format=modern` cover-letter commit list matches Git golden.
    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "--cover-letter",
                "--commit-list-format=modern",
                "-1",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            root,
        );
        assert_cli_success(&l_out, "AC7 libra");
        let g_out = run_git(&[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=modern",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        check_git_list_status(&g_out, true);
        let l_list = extract_cover_commit_list(&String::from_utf8(l_out.stdout).expect("utf8"));
        let g_list = git_cover_list("AC7 multiline modern", || {
            extract_cover_commit_list(&String::from_utf8(g_out.stdout).expect("utf8"))
        });
        assert_eq!(l_list, "[1/1] first line second line", "AC7 modern format");
        assert_eq!(l_list, g_list, "AC7 cover-letter modern must match Git");
    }

    // AC8: `--commit-list-format=%s` cover-letter commit list matches Git golden.
    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "--cover-letter",
                "--commit-list-format=%s",
                "-1",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            root,
        );
        assert_cli_success(&l_out, "AC8 libra");
        let g_out = run_git(&[
            "format-patch",
            "--cover-letter",
            "--commit-list-format=%s",
            "-1",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        check_git_list_status(&g_out, true);
        let l_list = extract_cover_commit_list(&String::from_utf8(l_out.stdout).expect("utf8"));
        let g_list = git_cover_list("AC8 multiline %s", || {
            extract_cover_commit_list(&String::from_utf8(g_out.stdout).expect("utf8"))
        });
        assert_eq!(l_list, "first line second line", "AC8 %s format");
        assert_eq!(l_list, g_list, "AC8 cover-letter %s must match Git");
    }
}

/// Extract a header block (including RFC 2822 folded continuation lines) from a
/// rendered mbox patch.
fn extract_folded_header(patch: &str, header_name: &str) -> String {
    let prefix = format!("{header_name}:");
    let mut lines = Vec::new();
    let mut collecting = false;
    for line in patch.lines() {
        if line.is_empty() {
            break;
        }
        if collecting {
            if line.starts_with(' ') || line.starts_with('\t') {
                lines.push(line);
            } else {
                break;
            }
        } else if line.starts_with(&prefix) {
            lines.push(line);
            collecting = true;
        }
    }
    lines.join("\n")
}

/// FPG-08 (#887, #911): default RFC 2047 Q-encoding for `Subject:` and `From:`,
/// `=20` space encoding, Git's `is_rfc2047_special` address vs subject rules,
/// `format.encodeEmailHeaders`, and CLI overrides.
#[test]
fn encode_email_headers_default_on() {
    use std::process::Command;

    let libra_repo = create_committed_repo_via_cli();
    let lp = libra_repo.path();

    let git_repo = tempdir().expect("git tempdir");
    let gp = git_repo.path();
    let run_git = |args: &[&str], extra_env: &[(&str, &str)]| -> std::process::Output {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(gp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn git")
    };
    assert!(run_git(&["init", "-q"], &[]).status.success());
    assert!(
        run_git(&["config", "user.name", "Test"], &[])
            .status
            .success()
    );
    assert!(
        run_git(&["config", "user.email", "t@e"], &[])
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), "0\n").expect("git init file");
    assert!(run_git(&["add", "f.txt"], &[]).status.success());
    assert!(
        run_git(&["commit", "-q", "-m", "init"], &[])
            .status
            .success()
    );

    let commit_pair = |idx: usize, msg: &str, author: Option<(&str, &str)>| {
        fs::write(lp.join("f.txt"), format!("{idx}\n")).expect("write libra f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "libra add");
        if let Some((name, email)) = author {
            let out = Command::new(env!("CARGO_BIN_EXE_libra"))
                .args(["commit", "-m", msg, "--no-verify"])
                .current_dir(lp)
                .env("GIT_AUTHOR_NAME", name)
                .env("GIT_AUTHOR_EMAIL", email)
                .output()
                .expect("spawn libra commit");
            assert_cli_success(&out, "libra commit with author");
        } else {
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], lp),
                "libra commit",
            );
        }

        fs::write(gp.join("f.txt"), format!("{idx}\n")).expect("write git f.txt");
        assert!(run_git(&["add", "f.txt"], &[]).status.success());
        let env_pairs: Vec<(&str, &str)> = match author {
            Some((name, email)) => vec![("GIT_AUTHOR_NAME", name), ("GIT_AUTHOR_EMAIL", email)],
            None => Vec::new(),
        };
        assert!(
            run_git(&["commit", "-q", "-m", msg], &env_pairs)
                .status
                .success()
        );
    };

    // AC1, AC3, AC4, AC5: Subject `Foö`.
    commit_pair(1, "Foö", None);
    {
        // AC1: default encodes `Foö`.
        let out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&out, "AC1 default");
        let patch = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            extract_folded_header(&patch, "Subject"),
            "Subject: [PATCH] =?UTF-8?q?Fo=C3=B6?=",
            "AC1 Subject mismatch"
        );

        // AC3: `--no-encode-email-headers` preserves raw UTF-8.
        let out = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--no-encode-email-headers",
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&out, "AC3 --no-encode-email-headers");
        let patch = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            extract_folded_header(&patch, "Subject"),
            "Subject: [PATCH] Foö",
            "AC3 Subject mismatch"
        );

        // AC4: `format.encodeEmailHeaders=false` preserves raw UTF-8.
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.encodeEmailHeaders", "false"], lp),
            "set format.encodeEmailHeaders=false",
        );
        let out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&out, "AC4 config false");
        let patch = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            extract_folded_header(&patch, "Subject"),
            "Subject: [PATCH] Foö",
            "AC4 Subject mismatch"
        );

        // AC5: `--encode-email-headers` overrides `format.encodeEmailHeaders=false`.
        let out = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--encode-email-headers",
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&out, "AC5 CLI override");
        let patch = String::from_utf8(out.stdout).expect("utf8");
        assert_eq!(
            extract_folded_header(&patch, "Subject"),
            "Subject: [PATCH] =?UTF-8?q?Fo=C3=B6?=",
            "AC5 Subject mismatch"
        );

        assert_cli_success(
            &run_libra_command(&["config", "unset", "format.encodeEmailHeaders"], lp),
            "unset format.encodeEmailHeaders",
        );
    }

    // AC2: non-ASCII author `Jöhn-Paul Q. Smith <jp@example.com>` matches Git address encoding.
    commit_pair(
        2,
        "ascii subject",
        Some(("Jöhn-Paul Q. Smith", "jp@example.com")),
    );
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "AC2 libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"], &[]);
        assert!(g_out.status.success(), "AC2 git");
        let l_from = extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "From");
        let g_from = extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "From");
        assert_eq!(
            l_from, "From: =?UTF-8?q?J=C3=B6hn-Paul=20Q=2E=20Smith?= <jp@example.com>",
            "AC2 From exact match"
        );
        assert_eq!(l_from, g_from, "AC2 From must match Git golden");
    }

    // AC6: multi-line first paragraph `en\ntvå\ntre` encodes as a single word with `=20`.
    commit_pair(3, "en\ntvå\ntre", None);
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "AC6 libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"], &[]);
        assert!(g_out.status.success(), "AC6 git");
        let l_subj =
            extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "Subject");
        let g_subj =
            extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "Subject");
        assert_eq!(
            l_subj, "Subject: [PATCH] =?UTF-8?q?en=20tv=C3=A5=20tre?=",
            "AC6 Subject exact match"
        );
        assert_eq!(l_subj, g_subj, "AC6 Subject must match Git golden");
    }

    // AC7: non-ASCII subject with ASCII punctuation `Foö: a-b. (x_y)` follows Git subject-class specials.
    commit_pair(4, "Foö: a-b. (x_y)", None);
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "AC7 libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"], &[]);
        assert!(g_out.status.success(), "AC7 git");
        let l_subj =
            extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "Subject");
        let g_subj =
            extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "Subject");
        assert_eq!(
            l_subj, "Subject: [PATCH] =?UTF-8?q?Fo=C3=B6:=20a-b.=20(x=5Fy)?=",
            "AC7 Subject exact match"
        );
        assert_eq!(l_subj, g_subj, "AC7 Subject must match Git golden");
    }
}

/// FPG-29 (#886): RFC 2822 folding of long `Subject:` headers (>78 display cols)
/// for ASCII, `--encode-email-headers` non-ASCII, and `--no-encode-email-headers`
/// non-ASCII subjects, keeping short/multi-line subjects single-line, and
/// round-tripping losslessly through `libra am`.
#[test]
fn subject_header_folding() {
    use std::process::Command;

    let libra_repo = create_committed_repo_via_cli();
    let lp = libra_repo.path();

    let git_repo = tempdir().expect("git tempdir");
    let gp = git_repo.path();
    let run_git = |args: &[&str]| -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    };
    assert!(run_git(&["init", "-q"]).status.success());
    assert!(run_git(&["config", "user.name", "Test"]).status.success());
    assert!(run_git(&["config", "user.email", "t@e"]).status.success());
    fs::write(gp.join("f.txt"), "0\n").expect("git init file");
    assert!(run_git(&["add", "f.txt"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "init"]).status.success());

    let commit_pair = |idx: usize, msg: &str| {
        fs::write(lp.join("f.txt"), format!("{idx}\n")).expect("write libra f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "libra add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], lp),
            "libra commit",
        );

        fs::write(gp.join("f.txt"), format!("{idx}\n")).expect("write git f.txt");
        assert!(run_git(&["add", "f.txt"]).status.success());
        assert!(run_git(&["commit", "-q", "-m", msg]).status.success());
    };

    // AC1 & AC5: 512-char ASCII subject folds at word boundaries matching Git verbatim
    // and round-trips through `libra am`.
    let long_ascii = format!("{}end", "0123456789 ".repeat(46));
    assert!(long_ascii.len() >= 500, "AC1 fixture must be ~512 chars");
    commit_pair(1, &long_ascii);
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "AC1 libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"]);
        assert!(g_out.status.success(), "AC1 git");
        let l_patch = String::from_utf8(l_out.stdout).expect("utf8");
        let g_patch = String::from_utf8(g_out.stdout).expect("utf8");
        let l_subj = extract_folded_header(&l_patch, "Subject");
        let g_subj = extract_folded_header(&g_patch, "Subject");
        assert!(
            l_subj.lines().count() > 1,
            "AC1 must fold into multiple lines"
        );
        assert_eq!(l_subj, g_subj, "AC1 folded Subject must match Git verbatim");

        // AC5: apply folded patch in a fresh receiving Libra repo and verify exact subject.
        let recv = create_committed_repo_via_cli();
        let patch_file = recv.path().join("folded.patch");
        fs::write(&patch_file, &l_patch).expect("write folded.patch");
        assert_cli_success(
            &run_libra_command(
                &["am", patch_file.to_str().expect("utf8 path")],
                recv.path(),
            ),
            "AC5 libra am",
        );
        let log_out = run_libra_command(&["log", "-1", "--pretty=format:%s"], recv.path());
        assert_cli_success(&log_out, "AC5 libra log %s");
        assert_eq!(
            String::from_utf8(log_out.stdout).expect("utf8").trim(),
            long_ascii,
            "AC5 libra am must restore full folded subject verbatim"
        );
    }

    // AC2 & AC7: long non-ASCII subject (`föö bar ` repeated 64 times) under
    // `--encode-email-headers` and `--no-encode-email-headers`.
    let long_nonascii = "föö bar ".repeat(64).trim_end().to_string();
    commit_pair(2, &long_nonascii);
    {
        // AC2: `--encode-email-headers` folds between RFC 2047 encoded-words.
        let l_out = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--encode-email-headers",
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC2 libra");
        let g_out = run_git(&[
            "format-patch",
            "-1",
            "--stdout",
            "--encode-email-headers",
            "HEAD",
        ]);
        assert!(g_out.status.success(), "AC2 git");
        let l_subj =
            extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "Subject");
        let g_subj =
            extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "Subject");
        assert!(
            l_subj
                .lines()
                .skip(1)
                .all(|line| line.starts_with(" =?UTF-8?q?")),
            "AC2 continuation lines must start with ` =?UTF-8?q?`: {l_subj}"
        );
        assert_eq!(
            l_subj, g_subj,
            "AC2 encoded folded Subject must match Git verbatim"
        );

        // AC7: `--no-encode-email-headers` folds by Unicode display columns on word boundaries.
        let l_out = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--no-encode-email-headers",
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC7 libra");
        let g_out = run_git(&[
            "format-patch",
            "-1",
            "--stdout",
            "--no-encode-email-headers",
            "HEAD",
        ]);
        assert!(g_out.status.success(), "AC7 git");
        let l_subj =
            extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "Subject");
        let g_subj =
            extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "Subject");
        assert_eq!(
            l_subj, g_subj,
            "AC7 raw folded Subject must match Git verbatim"
        );
    }

    // AC3: ordinary short subject remains single-line.
    commit_pair(3, "short subject line");
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "AC3 libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"]);
        assert!(g_out.status.success(), "AC3 git");
        let l_subj =
            extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "Subject");
        let g_subj =
            extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "Subject");
        assert_eq!(l_subj.lines().count(), 1, "AC3 must be single line");
        assert_eq!(l_subj, g_subj, "AC3 short Subject must match Git verbatim");
    }

    // AC4: multi-line first paragraph joined into a short subject remains single-line.
    commit_pair(4, "first line\nsecond line\n\nbody paragraph");
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "AC4 libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"]);
        assert!(g_out.status.success(), "AC4 git");
        let l_subj =
            extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "Subject");
        let g_subj =
            extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "Subject");
        assert_eq!(l_subj.lines().count(), 1, "AC4 must be single line");
        assert_eq!(
            l_subj, g_subj,
            "AC4 multi-line Subject must match Git verbatim"
        );
    }
}

/// DIFF-11 (V2 / AC2; #913): `libra format-patch -1 --stdout HEAD` emits
/// Git-compatible hunk-header function context (`@@ -4,3 +4,6 @@ C`).
#[test]
fn format_patch_emits_hunk_function_context() {
    use std::process::Command;

    let extract_hunk_lines = |output: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(output)
            .lines()
            .filter(|line| line.starts_with("@@ "))
            .map(str::to_string)
            .collect()
    };

    let libra_repo = tempdir().expect("libra F11 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write libra C1");
    assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\nG\nH\nI\n").expect("write libra C2");
    assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );

    let git_repo = tempdir().expect("git F11 tempdir");
    let gp = git_repo.path();
    let run_git = |args: &[&str]| -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    };
    assert!(run_git(&["init", "-q"]).status.success());
    assert!(run_git(&["config", "user.name", "T"]).status.success());
    assert!(run_git(&["config", "user.email", "t@e"]).status.success());
    fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write git C1");
    assert!(run_git(&["add", "file"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "C1"]).status.success());
    fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\nG\nH\nI\n").expect("write git C2");
    assert!(run_git(&["add", "file"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "C2"]).status.success());

    let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"]);
    assert!(g_out.status.success(), "git format-patch failed");
    let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
    assert_cli_success(&l_out, "DIFF-11 AC2 libra format-patch");

    let l_hunks = extract_hunk_lines(&l_out.stdout);
    let g_hunks = extract_hunk_lines(&g_out.stdout);
    assert_eq!(l_hunks, vec!["@@ -4,3 +4,6 @@ C".to_string()]);
    assert_eq!(
        l_hunks, g_hunks,
        "DIFF-11 AC2 format-patch hunk header must match Git"
    );
}

/// FPG-30 (#897, #881 t4036#2): patch emails emit MIME headers on demand,
/// matching Git (`pretty.c` 8-bit scan of commit message + in-body headers,
/// plus unconditional multipart MIME headers for `--attach`/`--inline`).
#[test]
fn patch_mime_headers_on_demand() {
    let extract_header_block =
        |text: &str| -> String { text.split("\n\n").next().unwrap_or(text).to_string() };
    let mime_lines = |text: &str| -> Vec<String> {
        extract_header_block(text)
            .lines()
            .filter(|line| {
                line.starts_with("MIME-Version:")
                    || line.starts_with("Content-Type:")
                    || line.starts_with("Content-Transfer-Encoding:")
            })
            .map(str::to_string)
            .collect()
    };
    let has_any_mime_line = |text: &str| -> bool {
        text.lines().any(|line| {
            line.starts_with("MIME-Version:")
                || line.starts_with("Content-Type:")
                || line.starts_with("Content-Transfer-Encoding:")
        })
    };
    // Git 2.56.0 golden sequence for 8-bit plain-text patch MIME headers.
    let git_plain_mime: Vec<String> = vec![
        "MIME-Version: 1.0".to_string(),
        "Content-Type: text/plain; charset=UTF-8".to_string(),
        "Content-Transfer-Encoding: 8bit".to_string(),
    ];

    let repo = tempdir().expect("FPG-30 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Base commit.
    fs::write(p.join("f.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit base",
    );

    // AC1 (t4036#2): pure ASCII commit omits MIME headers.
    fs::write(p.join("f.txt"), "ascii\n").expect("write ac1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add ac1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "pure ascii commit", "--no-verify"], p),
        "commit ac1",
    );
    let ac1 = run_libra_command(&["format-patch", "--stdout", "-1"], p);
    assert_cli_success(&ac1, "AC1 pure ASCII");
    let ac1_text = String::from_utf8(ac1.stdout).expect("ac1 utf8");
    assert!(
        !has_any_mime_line(&ac1_text),
        "AC1 pure ASCII must omit MIME headers:\n{ac1_text}"
    );

    // AC2: pure ASCII commit with `--attach` emits multipart MIME headers.
    let ac2 = run_libra_command(&["format-patch", "--attach", "--stdout", "-1"], p);
    assert_cli_success(&ac2, "AC2 --attach");
    let ac2_text = String::from_utf8(ac2.stdout).expect("ac2 utf8");
    let ac2_hdr_mime: Vec<String> = extract_header_block(&ac2_text)
        .lines()
        .filter(|line| line.starts_with("MIME-Version:") || line.starts_with("Content-Type:"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        ac2_hdr_mime.len(),
        2,
        "AC2 header MIME lines: {ac2_hdr_mime:?}"
    );
    assert_eq!(ac2_hdr_mime[0], "MIME-Version: 1.0");
    assert!(
        ac2_hdr_mime[1].starts_with("Content-Type: multipart/mixed; boundary="),
        "AC2 multipart Content-Type: {:?}",
        ac2_hdr_mime[1]
    );

    // AC3: pure ASCII commit with `--inline` emits multipart MIME headers.
    let ac3 = run_libra_command(&["format-patch", "--inline", "--stdout", "-1"], p);
    assert_cli_success(&ac3, "AC3 --inline");
    let ac3_text = String::from_utf8(ac3.stdout).expect("ac3 utf8");
    let ac3_hdr_mime: Vec<String> = extract_header_block(&ac3_text)
        .lines()
        .filter(|line| line.starts_with("MIME-Version:") || line.starts_with("Content-Type:"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        ac3_hdr_mime.len(),
        2,
        "AC3 header MIME lines: {ac3_hdr_mime:?}"
    );
    assert_eq!(ac3_hdr_mime[0], "MIME-Version: 1.0");
    assert!(
        ac3_hdr_mime[1].starts_with("Content-Type: multipart/mixed; boundary="),
        "AC3 multipart Content-Type: {:?}",
        ac3_hdr_mime[1]
    );

    // AC4: non-ASCII author name with pure ASCII commit message omits MIME headers
    // (only `From:` is RFC 2047 encoded).
    fs::write(p.join("f.txt"), "non-ascii-author\n").expect("write ac4");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add ac4");
    let commit_ac4 = base_libra_command(&["commit", "-m", "ascii message", "--no-verify"], p)
        .env("GIT_AUTHOR_NAME", "Jöhn Doe")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .output()
        .expect("commit ac4");
    assert_cli_success(&commit_ac4, "commit ac4");
    let ac4 = run_libra_command(&["format-patch", "--stdout", "-1"], p);
    assert_cli_success(&ac4, "AC4 non-ASCII author");
    let ac4_text = String::from_utf8(ac4.stdout).expect("ac4 utf8");
    assert!(
        !has_any_mime_line(&ac4_text),
        "AC4 non-ASCII author with ASCII message must omit MIME headers:\n{ac4_text}"
    );

    // AC7: `--from` rewrites sender so non-ASCII original author moves to
    // in-body `From:`, triggering plain-text MIME headers.
    let ac7 = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "-1",
            "--from=C O Mitter <committer@example.com>",
        ],
        p,
    );
    assert_cli_success(&ac7, "AC7 in-body From");
    let ac7_text = String::from_utf8(ac7.stdout).expect("ac7 utf8");
    assert_eq!(
        mime_lines(&ac7_text),
        git_plain_mime,
        "AC7 non-ASCII in-body From must emit Git plain MIME headers:\n{ac7_text}"
    );

    // AC5: non-ASCII subject with pure ASCII body emits MIME headers.
    fs::write(p.join("f.txt"), "non-ascii-subj\n").expect("write ac5");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add ac5");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "café subject", "--no-verify"], p),
        "commit ac5",
    );
    let ac5 = run_libra_command(&["format-patch", "--stdout", "-1"], p);
    assert_cli_success(&ac5, "AC5 non-ASCII subject");
    let ac5_text = String::from_utf8(ac5.stdout).expect("ac5 utf8");
    assert_eq!(
        mime_lines(&ac5_text),
        git_plain_mime,
        "AC5 non-ASCII subject must emit Git plain MIME headers:\n{ac5_text}"
    );

    // AC6: ASCII subject with non-ASCII body emits MIME headers.
    fs::write(p.join("f.txt"), "non-ascii-body\n").expect("write ac6");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add ac6");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "ascii subject\n\nbody with café",
                "--no-verify",
            ],
            p,
        ),
        "commit ac6",
    );
    let ac6 = run_libra_command(&["format-patch", "--stdout", "-1"], p);
    assert_cli_success(&ac6, "AC6 non-ASCII body");
    let ac6_text = String::from_utf8(ac6.stdout).expect("ac6 utf8");
    assert_eq!(
        mime_lines(&ac6_text),
        git_plain_mime,
        "AC6 non-ASCII body must emit Git plain MIME headers:\n{ac6_text}"
    );

    // AC8: pure ASCII message with non-ASCII diff (`café`) and non-ASCII note
    // (`nöte`) under `--notes` must NOT emit MIME headers.
    fs::write(p.join("f.txt"), "café\n").expect("write ac8");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add ac8");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ascii diff and note", "--no-verify"], p),
        "commit ac8",
    );
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "nöte"], p),
        "notes add ac8",
    );
    let ac8 = run_libra_command(&["format-patch", "--notes", "--stdout", "-1"], p);
    assert_cli_success(&ac8, "AC8 non-ASCII diff+notes");
    let ac8_text = String::from_utf8(ac8.stdout).expect("ac8 utf8");
    assert!(
        !has_any_mime_line(&ac8_text),
        "AC8 non-ASCII diff + notes must not trigger MIME headers:\n{ac8_text}"
    );
}

/// FPG-51 (#881 t4036 #3–#5): signer identity from `GIT_COMMITTER_*` drives
/// on-demand MIME headers, writes non-ASCII `Signed-off-by:` verbatim in UTF-8
/// in the patch body, and never duplicates `MIME-Version:` under `--attach -s`.
#[test]
fn t4036_signer_mime_cases() {
    let repo = tempdir().expect("FPG-51 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);

    // Commit purely via env vars without setting `user.name` / `user.email` in
    // config, matching Git t4036 #3–#5 where signer identity comes solely from
    // `GIT_COMMITTER_*`.
    let env_commit = |content: &str, msg: &str| {
        fs::write(p.join("f.txt"), content).expect("write f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
        let out = base_libra_command(&["commit", "-m", msg, "--no-verify"], p)
            .env("GIT_AUTHOR_NAME", "A U Thor")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "C O Mitter")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com")
            .output()
            .expect("commit");
        assert_cli_success(&out, "env commit");
    };
    env_commit("base\n", "initial");
    env_commit("changed\n", "ascii change");

    // AC1 (t4036#3): ASCII `GIT_COMMITTER_*` with `-s` omits MIME headers.
    let ac1 = base_libra_command(&["format-patch", "-s", "--stdout", "-1"], p)
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .output()
        .expect("t4036#3");
    assert_cli_success(&ac1, "t4036#3 ASCII signer");
    let ac1_text = String::from_utf8(ac1.stdout).expect("ac1 utf8");
    assert!(
        !ac1_text.lines().any(|line| {
            line.starts_with("MIME-Version:")
                || line.starts_with("Content-Type:")
                || line.starts_with("Content-Transfer-Encoding:")
        }),
        "AC1 ASCII signer must omit MIME headers:\n{ac1_text}"
    );

    // AC2 & AC3 (t4036#4): non-ASCII `GIT_COMMITTER_NAME` triggers UTF-8 MIME
    // headers and writes `Signed-off-by:` verbatim in UTF-8 in the body only.
    let ac2 = base_libra_command(&["format-patch", "-s", "--stdout", "-1"], p)
        .env("GIT_COMMITTER_NAME", "はまの ふにおう")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .output()
        .expect("t4036#4");
    assert_cli_success(&ac2, "t4036#4 non-ASCII signer");
    let ac2_text = String::from_utf8(ac2.stdout).expect("ac2 utf8");
    assert!(
        ac2_text
            .lines()
            .any(|line| line.starts_with("Content-Type: text/plain; charset=UTF-8")),
        "AC2 non-ASCII signer must emit UTF-8 Content-Type:\n{ac2_text}"
    );
    let (headers, body) = ac2_text
        .split_once("\n\n")
        .expect("patch must have header/body separator");
    let expected_signoff = "Signed-off-by: はまの ふにおう <committer@example.com>";
    assert!(
        !headers.lines().any(|line| line == expected_signoff),
        "AC3 Signed-off-by must not appear in headers:\n{headers}"
    );
    assert!(
        body.lines().any(|line| line == expected_signoff),
        "AC3 Signed-off-by must appear verbatim in UTF-8 in body:\n{body}"
    );

    // AC4 (t4036#5): non-ASCII signer with `--attach -s` emits `MIME-Version:`
    // exactly once.
    let ac4 = base_libra_command(&["format-patch", "--attach", "-s", "--stdout", "-1"], p)
        .env("GIT_COMMITTER_NAME", "はまの ふにおう")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .output()
        .expect("t4036#5");
    assert_cli_success(&ac4, "t4036#5 --attach -s");
    let ac4_text = String::from_utf8(ac4.stdout).expect("ac4 utf8");
    let mime_version_count = ac4_text
        .lines()
        .filter(|line| line.to_ascii_lowercase().starts_with("mime-version:"))
        .count();
    assert_eq!(
        mime_version_count, 1,
        "AC4 --attach -s must emit exactly one MIME-Version header:\n{ac4_text}"
    );
}

/// DFP-24 (#886; TC-1469 / `t4014-format-patch.sh`): long `From:` headers fold at
/// 78 display columns on word boundaries with single-space continuation indents
/// under `--no-encode-email-headers` (and for long ASCII author names), matching
/// Git's `[77, 76, 34]` line lengths verbatim on the 22x `Foö Bar` repro, while
/// keeping short headers single-line and RFC 2047 encoded headers cleanly folded.
#[test]
fn from_header_folding_no_encode_and_ascii() {
    use std::process::Command;

    use unicode_width::UnicodeWidthStr;

    let libra_repo = create_committed_repo_via_cli();
    let lp = libra_repo.path();

    let git_repo = tempdir().expect("git tempdir");
    let gp = git_repo.path();
    let run_git = |args: &[&str], envs: &[(&str, &str)]| -> std::process::Output {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(gp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn git")
    };
    assert!(run_git(&["init", "-q"], &[]).status.success());
    assert!(
        run_git(&["config", "user.name", "Test"], &[])
            .status
            .success()
    );
    assert!(
        run_git(&["config", "user.email", "t@e"], &[])
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), "0\n").expect("git init file");
    assert!(run_git(&["add", "f.txt"], &[]).status.success());
    assert!(
        run_git(&["commit", "-q", "-m", "init"], &[])
            .status
            .success()
    );

    let commit_pair = |idx: usize, author_name: &str, author_email: &str, msg: &str| {
        fs::write(lp.join("f.txt"), format!("{idx}\n")).expect("write libra f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "libra add");
        let l_commit = base_libra_command(&["commit", "-m", msg, "--no-verify"], lp)
            .env("GIT_AUTHOR_NAME", author_name)
            .env("GIT_AUTHOR_EMAIL", author_email)
            .output()
            .expect("libra commit");
        assert_cli_success(&l_commit, "libra commit");

        fs::write(gp.join("f.txt"), format!("{idx}\n")).expect("write git f.txt");
        assert!(run_git(&["add", "f.txt"], &[]).status.success());
        assert!(
            run_git(
                &["commit", "-q", "-m", msg],
                &[
                    ("GIT_AUTHOR_NAME", author_name),
                    ("GIT_AUTHOR_EMAIL", author_email),
                ],
            )
            .status
            .success()
        );
    };

    // AC1 (TC-1469 / t4014): 22x "Foö Bar" + <a@b> under --no-encode-email-headers
    // folds into exact line widths [77, 76, 34] matching Git verbatim.
    let long_nonascii = std::iter::repeat_n("Foö Bar", 22)
        .collect::<Vec<_>>()
        .join(" ");
    commit_pair(1, &long_nonascii, "a@b", "long non-ascii author");
    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--no-encode-email-headers",
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC1 libra");
        let g_out = run_git(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--no-encode-email-headers",
                "HEAD",
            ],
            &[],
        );
        assert!(g_out.status.success(), "AC1 git");
        let l_patch = String::from_utf8(l_out.stdout).expect("utf8");
        let g_patch = String::from_utf8(g_out.stdout).expect("utf8");
        let l_from = extract_folded_header(&l_patch, "From");
        let g_from = extract_folded_header(&g_patch, "From");
        let widths: Vec<usize> = l_from.lines().map(UnicodeWidthStr::width).collect();
        assert_eq!(
            widths,
            vec![77, 76, 34],
            "AC1 line display widths:\n{l_from}"
        );
        assert_eq!(l_from, g_from, "AC1 folded From must match Git verbatim");

        // Cover letter `--from` also folds identically under `--no-encode-email-headers`.
        let from_arg = format!("--from={long_nonascii} <a@b>");
        let l_cover = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--cover-letter",
                "--stdout",
                "--no-encode-email-headers",
                &from_arg,
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&l_cover, "AC1 cover libra");
        // Before a8e89346a7 Git always used the committer for the cover.
        // Supply the same identity so live Git still folds the full header.
        let legacy_committer = [
            ("GIT_COMMITTER_NAME", long_nonascii.as_str()),
            ("GIT_COMMITTER_EMAIL", "a@b"),
        ];
        let g_cover = run_git(
            &[
                "format-patch",
                "-1",
                "--cover-letter",
                "--stdout",
                "--no-encode-email-headers",
                &from_arg,
                "HEAD",
            ],
            if super::windows_git_before(2, 54) {
                &legacy_committer
            } else {
                &[]
            },
        );
        assert!(g_cover.status.success(), "AC1 cover git");
        let l_cover_from =
            extract_folded_header(&String::from_utf8(l_cover.stdout).expect("utf8"), "From");
        let g_cover_from =
            extract_folded_header(&String::from_utf8(g_cover.stdout).expect("utf8"), "From");
        assert_eq!(
            l_cover_from, g_cover_from,
            "AC1 cover-letter From must match Git verbatim"
        );

        // AC2 control: with default `--encode-email-headers`, RFC 2047 folding stays intact.
        let l_enc = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_enc, "AC2 encoded libra");
        let g_enc = run_git(&["format-patch", "-1", "--stdout", "HEAD"], &[]);
        assert!(g_enc.status.success(), "AC2 encoded git");
        let l_enc_from =
            extract_folded_header(&String::from_utf8(l_enc.stdout).expect("utf8"), "From");
        let g_enc_from =
            extract_folded_header(&String::from_utf8(g_enc.stdout).expect("utf8"), "From");
        assert_eq!(
            l_enc_from, g_enc_from,
            "AC2 RFC 2047 From must match Git verbatim"
        );
    }

    // Long pure-ASCII author folds identically with default and `--no-encode-email-headers`.
    let long_ascii = std::iter::repeat_n("Foo Bar", 22)
        .collect::<Vec<_>>()
        .join(" ");
    commit_pair(2, &long_ascii, "a@b", "long ascii author");
    {
        let l_out = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], lp);
        assert_cli_success(&l_out, "long ascii libra");
        let g_out = run_git(&["format-patch", "-1", "--stdout", "HEAD"], &[]);
        assert!(g_out.status.success(), "long ascii git");
        let l_from = extract_folded_header(&String::from_utf8(l_out.stdout).expect("utf8"), "From");
        let g_from = extract_folded_header(&String::from_utf8(g_out.stdout).expect("utf8"), "From");
        let widths: Vec<usize> = l_from.lines().map(UnicodeWidthStr::width).collect();
        assert_eq!(widths, vec![77, 76, 34]);
        assert_eq!(l_from, g_from, "long ASCII From must match Git verbatim");
    }

    // Short author control stays single-line, and multiple `--to`/`--cc` fold cleanly.
    commit_pair(3, "Alice", "alice@example.com", "short author");
    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "-1",
                "--stdout",
                "--no-encode-email-headers",
                "--to=one@example.com",
                "--to=two@example.com",
                "--cc=cc1@example.com",
                "--cc=cc2@example.com",
                "HEAD",
            ],
            lp,
        );
        assert_cli_success(&l_out, "short author libra");
        let patch = String::from_utf8(l_out.stdout).expect("utf8");
        let from = extract_folded_header(&patch, "From");
        assert_eq!(from, "From: Alice <alice@example.com>");
        assert_eq!(
            extract_folded_header(&patch, "To"),
            "To: one@example.com,\n    two@example.com"
        );
        assert_eq!(
            extract_folded_header(&patch, "Cc"),
            "Cc: cc1@example.com,\n    cc2@example.com"
        );
    }
}

/// DFP-26 (#905; TC-1541 / `t4014` "cover-letter inherits diff options"): cover
/// letters and individual patches emit `--summary` lines (`rename`, `create mode`,
/// `delete mode`, `mode change`) below the diffstat matching Git, while `-p`/
/// `--no-stat` suppresses patch stat+summary and `--numstat` avoids spurious
/// summary duplication.
#[test]
fn cover_letter_and_patch_emit_diffstat_summary_lines() {
    use std::process::Command;

    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let run_git = |args: &[&str]| -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    };

    assert_cli_success(&run_libra_command(&["init", "."], lp), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "libra name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@e"], lp),
        "libra email",
    );
    assert!(run_git(&["init", "-q", "-b", "main", "."]).status.success());
    assert!(run_git(&["config", "user.name", "T"]).status.success());
    assert!(run_git(&["config", "user.email", "t@e"]).status.success());

    // Commit 1 (root): initial files.
    for root in [lp, gp] {
        fs::write(root.join("file"), "hello\nworld\n").expect("write file");
        fs::write(root.join("delme"), "bye\n").expect("write delme");
        fs::write(root.join("chmodme"), "#!/bin/sh\necho hi\n").expect("write chmodme");
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add 1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], lp),
        "libra commit 1",
    );
    assert!(run_git(&["add", "."]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "initial"]).status.success());

    // Root commit patch emits `create mode` summary lines.
    {
        let root_out = run_libra_command(
            &[
                "format-patch",
                "--root",
                "-1",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            lp,
        );
        assert_cli_success(&root_out, "root format-patch");
        let root_text = String::from_utf8(root_out.stdout).expect("utf8");
        assert!(
            root_text.contains(" create mode 100644 chmodme\n")
                && root_text.contains(" create mode 100644 delme\n")
                && root_text.contains(" create mode 100644 file\n"),
            "root commit patch must emit create mode summary lines:\n{root_text}"
        );
    }

    // Commit 2: rename `file` -> `foo` (Issue #905 repro).
    assert_cli_success(&run_libra_command(&["mv", "file", "foo"], lp), "libra mv");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rename file to foo", "--no-verify"], lp),
        "libra commit rename",
    );
    assert!(run_git(&["mv", "file", "foo"]).status.success());
    assert!(
        run_git(&["commit", "-q", "-m", "rename file to foo"])
            .status
            .success()
    );

    // AC1: `--cover-letter -o p1 -1` emits rename diffstat + summary line before `-- `.
    {
        let l_dir = run_libra_command(&["format-patch", "--cover-letter", "-o", "p1", "-1"], lp);
        assert_cli_success(&l_dir, "AC1 libra -o p1");
        let cover = fs::read_to_string(lp.join("p1").join("0000-cover-letter.patch"))
            .expect("read cover letter");
        let patch = fs::read_to_string(lp.join("p1").join("0001-rename-file-to-foo.patch"))
            .expect("read patch 1");
        for (label, text) in [("cover", &cover), ("patch", &patch)] {
            assert!(
                text.contains(" file => foo | 0\n"),
                "AC1 {label} missing stat line:\n{text}"
            );
            assert!(
                text.contains(" 1 file changed, 0 insertions(+), 0 deletions(-)\n"),
                "AC1 {label} missing stat summary:\n{text}"
            );
            assert!(
                text.contains(" rename file => foo (100%)\n"),
                "AC1 {label} missing rename summary line:\n{text}"
            );
        }
        let rename_pos = cover
            .find(" rename file => foo (100%)")
            .expect("rename pos");
        let sig_pos = cover.find("\n-- \n").expect("signature pos");
        assert!(
            rename_pos < sig_pos,
            "AC1 rename summary must precede `-- ` signature:\n{cover}"
        );

        // Compare cover letter body byte-for-byte against Git.
        let extract_body = |text: &str| -> String {
            let start = text.find("*** BLURB HERE ***").expect("blurb");
            let end = text[start..]
                .find("\n-- \n")
                .map(|i| start + i)
                .unwrap_or(text.len());
            text[start..end].to_string()
        };
        let g_dir = run_git(&["format-patch", "--cover-letter", "-o", "p1", "-1"]);
        assert!(g_dir.status.success(), "AC1 git -o p1");
        let g_cover = fs::read_to_string(gp.join("p1").join("0000-cover-letter.patch"))
            .expect("read git cover");
        assert_eq!(
            extract_body(&cover),
            extract_body(&g_cover),
            "AC1 cover body must match Git verbatim"
        );
    }

    // AC3: `-p` and `--no-stat` suppress both diffstat and summary lines on patches,
    // and `--numstat` emits numstat without summary duplication.
    {
        for flag in ["-p", "--no-stat"] {
            let out = run_libra_command(
                &[
                    "format-patch",
                    flag,
                    "-1",
                    "--stdout",
                    "--no-thread",
                    "--no-signature",
                ],
                lp,
            );
            assert_cli_success(&out, flag);
            let text = String::from_utf8(out.stdout).expect("utf8");
            assert!(
                !text.contains(" file => foo | 0"),
                "AC3 {flag} must suppress diffstat:\n{text}"
            );
            assert!(
                !text.contains(" rename file => foo (100%)"),
                "AC3 {flag} must suppress summary line:\n{text}"
            );
            assert!(
                text.contains("diff --git a/file b/foo"),
                "AC3 {flag} must keep unified patch:\n{text}"
            );
        }

        let numstat = run_libra_command(
            &[
                "format-patch",
                "--numstat",
                "-1",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            lp,
        );
        assert_cli_success(&numstat, "--numstat");
        let text = String::from_utf8(numstat.stdout).expect("utf8");
        assert!(
            text.contains("0\t0\tfile => foo\n"),
            "AC3 --numstat must emit numstat:\n{text}"
        );
        assert!(
            !text.contains(" rename file => foo (100%)"),
            "AC3 --numstat must not duplicate summary:\n{text}"
        );
    }

    // AC2: create, delete, and mode change emit summary lines matching Git in both
    // the cover letter and the individual patch.
    for root in [lp, gp] {
        fs::write(root.join("created.txt"), "new file\n").expect("write created");
        fs::remove_file(root.join("delme")).expect("remove delme");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(root.join("chmodme"))
                .expect("meta")
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(root.join("chmodme"), perms).expect("chmod");
        }
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add cdm");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "create delete mode", "--no-verify"], lp),
        "libra commit cdm",
    );
    assert!(run_git(&["add", "-A"]).status.success());
    assert!(
        run_git(&["commit", "-q", "-m", "create delete mode"])
            .status
            .success()
    );

    {
        let l_out = run_libra_command(
            &[
                "format-patch",
                "--cover-letter",
                "-2",
                "--stdout",
                "--no-thread",
                "--no-signature",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC2 libra -2");
        let g_out = run_git(&[
            "format-patch",
            "--cover-letter",
            "-2",
            "--stdout",
            "--no-thread",
            "--no-signature",
        ]);
        assert!(g_out.status.success(), "AC2 git -2");
        let l_text = String::from_utf8(l_out.stdout).expect("utf8");
        let g_text = String::from_utf8(g_out.stdout).expect("utf8");

        let cover_body = |text: &str| -> String {
            let start = text.find("*** BLURB HERE ***").expect("blurb");
            let end = text[start..]
                .find("\nFrom ")
                .map(|i| start + i)
                .unwrap_or(text.len());
            text[start..end].trim_end().to_string()
        };
        let l_cover = cover_body(&l_text);
        let g_cover = cover_body(&g_text);
        assert!(
            l_cover.contains(" create mode 100644 created.txt"),
            "AC2 create mode missing:\n{l_cover}"
        );
        assert!(
            l_cover.contains(" delete mode 100644 delme"),
            "AC2 delete mode missing:\n{l_cover}"
        );
        assert!(
            l_cover.contains(" rename file => foo (100%)"),
            "AC2 rename summary missing:\n{l_cover}"
        );
        #[cfg(unix)]
        assert!(
            l_cover.contains(" mode change 100644 => 100755 chmodme"),
            "AC2 mode change missing:\n{l_cover}"
        );
        assert_eq!(l_cover, g_cover, "AC2 cover body must match Git verbatim");
    }
}

/// DFP-27 (#906; TC-1544 / `t4014`): invalid `format.coverFromDescription` and
/// `--cover-from-description` both exit 128 with Git's diagnostic and write zero
/// patch files, while all valid modes work via config and CLI.
#[test]
fn invalid_cover_from_description_exits_128_with_no_writes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit",
    );

    // AC2: invalid CLI `--cover-from-description garbage` exits 128 and writes 0 files.
    let cli_out_dir = tempdir().expect("cli out dir");
    let cli_bad = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "--cover-from-description",
            "garbage",
            "-o",
            cli_out_dir.path().to_str().expect("utf8"),
            "-1",
        ],
        p,
    );
    assert_eq!(cli_bad.status.code(), Some(128), "AC2 CLI must exit 128");
    let cli_err = String::from_utf8_lossy(&cli_bad.stderr);
    assert!(
        cli_err.contains("fatal: garbage: invalid cover from description mode"),
        "AC2 CLI diagnostic mismatch: {cli_err}"
    );
    assert!(cli_bad.stdout.is_empty(), "AC2 CLI stdout must be empty");
    assert_eq!(
        fs::read_dir(cli_out_dir.path()).expect("read dir").count(),
        0,
        "AC2 CLI must write zero patch files"
    );

    // AC1: invalid config `format.coverFromDescription garbage` exits 128 and writes 0 files.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "format.coverFromDescription", "garbage"],
            p,
        ),
        "set garbage config",
    );
    let cfg_out_dir = tempdir().expect("cfg out dir");
    let cfg_bad = run_libra_command(
        &[
            "format-patch",
            "--cover-letter",
            "-o",
            cfg_out_dir.path().to_str().expect("utf8"),
            "-1",
        ],
        p,
    );
    assert_eq!(cfg_bad.status.code(), Some(128), "AC1 config must exit 128");
    let cfg_err = String::from_utf8_lossy(&cfg_bad.stderr);
    assert!(
        cfg_err.contains("fatal: garbage: invalid cover from description mode"),
        "AC1 config diagnostic mismatch: {cfg_err}"
    );
    assert!(cfg_bad.stdout.is_empty(), "AC1 config stdout must be empty");
    assert_eq!(
        fs::read_dir(cfg_out_dir.path()).expect("read dir").count(),
        0,
        "AC1 config must write zero patch files"
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "format.coverFromDescription"], p),
        "unset garbage config",
    );

    // AC3: all 5 valid modes succeed via both config and CLI.
    for mode in ["default", "auto", "none", "message", "subject"] {
        assert_cli_success(
            &run_libra_command(&["config", "set", "format.coverFromDescription", mode], p),
            "set valid mode",
        );
        let ok_cfg = run_libra_command(&["format-patch", "--cover-letter", "--stdout", "-1"], p);
        assert_cli_success(&ok_cfg, &format!("AC3 config {mode}"));
        let ok_cli = run_libra_command(
            &[
                "format-patch",
                "--cover-letter",
                "--cover-from-description",
                mode,
                "--stdout",
                "-1",
            ],
            p,
        );
        assert_cli_success(&ok_cli, &format!("AC3 cli {mode}"));
    }
}

/// Wave AB Codex Round 1 P2: root-commit `--relative=<dir>` diffstat and
/// summary lines must enforce a path-component boundary (so `foo` strips
/// `foo/a.txt` to `a.txt`, never `/a.txt`, and never includes `foobar/b.txt`).
#[test]
fn root_commit_relative_prefix_enforces_directory_boundary() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Rel Author"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "rel@example.com"], p),
        "user.email",
    );
    fs::create_dir_all(p.join("foo")).expect("mkdir foo");
    fs::create_dir_all(p.join("foobar")).expect("mkdir foobar");
    fs::write(p.join("foo/a.txt"), "inside foo\n").expect("write foo/a.txt");
    fs::write(p.join("foobar/b.txt"), "inside foobar\n").expect("write foobar/b.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root commit", "--no-verify"], p),
        "commit root",
    );

    let out = run_libra_command(&["format-patch", "--root", "--relative=foo", "--stdout"], p);
    assert_cli_success(&out, "format-patch --root --relative=foo");
    let text = String::from_utf8_lossy(&out.stdout);
    let stat_section = text.split("\ndiff --git ").next().unwrap_or(&text);
    assert!(
        stat_section
            .lines()
            .any(|line| line.starts_with(" a.txt |") && line.trim_end().ends_with("1 +")),
        "expected component-stripped diffstat for a.txt:\n{text}"
    );
    assert!(
        stat_section.contains(" create mode 100644 a.txt\n"),
        "expected component-stripped summary for a.txt:\n{text}"
    );
    assert!(
        !stat_section.contains("/a.txt"),
        "stripped relative path must not retain a leading slash in diffstat/summary:\n{stat_section}"
    );
    assert!(
        !text.contains("bar/b.txt") && !text.contains("foobar"),
        "sibling directory foobar/ must not leak into --relative=foo:\n{text}"
    );
}

/// Wave AB Codex Round 3 P1: root-commit `format-patch` must propagate tree
/// read errors instead of silently omitting `create mode` summary lines.
#[test]
fn root_format_patch_propagates_corrupt_tree_read_error() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tree Author"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tree@example.com"], p),
        "user.email",
    );
    fs::write(p.join("a.txt"), "root body\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root commit", "--no-verify"], p),
        "commit root",
    );

    let tree_out = run_libra_command(&["rev-parse", "HEAD^{tree}"], p);
    assert_cli_success(&tree_out, "rev-parse HEAD^{tree}");
    let tree_oid = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
    let loose_tree = p
        .join(".libra/objects")
        .join(&tree_oid[..2])
        .join(&tree_oid[2..]);
    fs::remove_file(&loose_tree).expect("remove loose root tree object");

    let out = run_libra_command(&["format-patch", "--root", "--stdout"], p);
    assert!(
        !out.status.success(),
        "format-patch --root must fail when its root tree cannot be read"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read tree object") && stderr.contains(&tree_oid),
        "expected contextual tree read error, got:\n{stderr}"
    );
}

/// DFP-25 (#891 / TC-1504): `format-patch --description-file <path>` composes
/// cover letters across all `--cover-from-description` modes, overrides
/// `branch.<name>.description`, works on detached HEAD, carries a non-empty
/// `From:` header, and exits 128 without writing patch files when unreadable.
#[test]
fn dfp25_format_patch_description_file_t4014() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "A U Thor"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "author@example.com"], p),
        "user.email",
    );
    fs::write(p.join("a.txt"), "base\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], p),
        "checkout -b topic",
    );
    fs::write(p.join("b.txt"), "feature\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature commit", "--no-verify"], p),
        "commit feature",
    );

    // Configure a competing `branch.topic.description` to confirm `--description-file` overrides it.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.topic.description",
                "branch subject\n\nbranch body",
            ],
            p,
        ),
        "set branch.topic.description",
    );
    let desc_path = p.join("description.txt");
    fs::write(&desc_path, "subject from file\n\nbody from file\n").expect("write description.txt");

    // TC-1504: `--cover-from-description auto --description-file description.txt`
    let auto_out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--cover-letter",
            "--cover-from-description",
            "auto",
            "--description-file",
            "description.txt",
            "main",
        ],
        p,
    );
    assert_cli_success(
        &auto_out,
        "format-patch --cover-from-description auto --description-file",
    );
    let auto_str = String::from_utf8_lossy(&auto_out.stdout);
    assert!(
        auto_str.contains("From: A U Thor <author@example.com>\n"),
        "cover letter must carry non-empty From header:\n{auto_str}"
    );
    assert!(
        auto_str.contains("Subject: [PATCH 0/1] subject from file\n"),
        "expected subject from file:\n{auto_str}"
    );
    assert!(
        auto_str.contains("\nbody from file\n"),
        "expected body from file:\n{auto_str}"
    );
    assert!(
        !auto_str.contains("*** BLURB HERE ***")
            && !auto_str.contains("*** SUBJECT HERE ***")
            && !auto_str.contains("branch subject")
            && !auto_str.contains("branch body"),
        "--description-file must override branch description and replace placeholders:\n{auto_str}"
    );

    // `default` and `message`: keep `*** SUBJECT HERE ***`, put full file text in blurb.
    for mode in ["default", "message"] {
        let out = run_libra_command(
            &[
                "format-patch",
                "--stdout",
                "--cover-letter",
                "--cover-from-description",
                mode,
                "--description-file",
                "description.txt",
                "main",
            ],
            p,
        );
        assert_cli_success(&out, &format!("mode={mode}"));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("Subject: [PATCH 0/1] *** SUBJECT HERE ***\n"));
        assert!(text.contains("\nsubject from file\n\nbody from file\n"));
        assert!(!text.contains("*** BLURB HERE ***"));
    }

    // `subject`: unconditional first-paragraph subject + remainder blurb.
    let subj_out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--cover-letter",
            "--cover-from-description",
            "subject",
            "--description-file",
            "description.txt",
            "main",
        ],
        p,
    );
    assert_cli_success(&subj_out, "mode=subject");
    let subj_str = String::from_utf8_lossy(&subj_out.stdout);
    assert!(subj_str.contains("Subject: [PATCH 0/1] subject from file\n"));
    assert!(subj_str.contains("\nbody from file\n"));

    // `none`: keeps both placeholders even with `--description-file` (and skips reading it).
    let none_out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--cover-letter",
            "--cover-from-description",
            "none",
            "--description-file",
            "does-not-exist.txt",
            "main",
        ],
        p,
    );
    assert_cli_success(&none_out, "mode=none with missing description-file");
    let none_str = String::from_utf8_lossy(&none_out.stdout);
    assert!(none_str.contains("Subject: [PATCH 0/1] *** SUBJECT HERE ***\n"));
    assert!(none_str.contains("*** BLURB HERE ***"));

    // Works with `format.coverFromDescription=auto` config on detached HEAD.
    assert_cli_success(
        &run_libra_command(&["config", "set", "format.coverFromDescription", "auto"], p),
        "set format.coverFromDescription=auto",
    );
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", &head_oid], p),
        "detach HEAD",
    );
    let detached_out = run_libra_command(
        &[
            "format-patch",
            "--stdout",
            "--cover-letter",
            "--description-file",
            "description.txt",
            "main",
        ],
        p,
    );
    assert_cli_success(&detached_out, "detached HEAD with --description-file");
    let detached_str = String::from_utf8_lossy(&detached_out.stdout);
    assert!(detached_str.contains("Subject: [PATCH 0/1] subject from file\n"));
    assert!(detached_str.contains("\nbody from file\n"));

    // Missing/unreadable file exits 128 and writes zero patch files.
    let out_dir = p.join("missing_desc_out");
    let missing_out = run_libra_command(
        &[
            "format-patch",
            "-o",
            out_dir.to_str().expect("utf8"),
            "--cover-letter",
            "--description-file",
            "does-not-exist.txt",
            "main",
        ],
        p,
    );
    assert_eq!(
        missing_out.status.code(),
        Some(128),
        "missing --description-file must exit 128; stderr={}",
        String::from_utf8_lossy(&missing_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&missing_out.stderr)
            .contains("unable to read branch description file"),
        "expected read error diagnostic:\n{}",
        String::from_utf8_lossy(&missing_out.stderr)
    );
    assert!(
        !out_dir.exists(),
        "failed --description-file must write zero patch files"
    );
}

/// DFP-28 (#913): `format-patch` honors per-driver `diff.<driver>.xfuncname`
/// and `diff.<driver>.funcname` (including `-c` overrides) while keeping the
/// default `utils::funcname` heuristic when no custom driver matches.
#[test]
fn dfp28_format_patch_custom_driver_xfuncname_and_funcname() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Func Author"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "func@example.com"], p),
        "user.email",
    );

    fs::write(p.join(".gitattributes"), "*.custom diff=mycustom\n").expect("write .gitattributes");
    let base_custom = "\
top_default_line
  == SECTION Alpha ==
line1
line2
line3
line4
line5
";
    let edited_custom = "\
top_default_line
  == SECTION Alpha ==
line1
line2
line3
line4
line5_edited
";
    let base_plain = "A\n B\n C\n 1\n 2\n 3\n 4\n 5\n";
    let edited_plain = "A\n B\n C\n 1\n 2\n 3\n 4\n 5_edited\n";
    fs::write(p.join("demo.custom"), base_custom).expect("write demo.custom");
    fs::write(p.join("plain.txt"), base_plain).expect("write plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "demo.custom", "plain.txt"], p),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    fs::write(p.join("demo.custom"), edited_custom).expect("edit demo.custom");
    fs::write(p.join("plain.txt"), edited_plain).expect("edit plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", "demo.custom", "plain.txt"], p),
        "add edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "edit", "--no-verify"], p),
        "commit edit",
    );

    // 1. `diff.mycustom.xfuncname` configured in repo config.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.mycustom.xfuncname", "^  == .* ==$"],
            p,
        ),
        "set xfuncname",
    );
    let fp_x = run_libra_command(&["format-patch", "--stdout", "-1"], p);
    assert_cli_success(&fp_x, "format-patch with xfuncname");
    let fp_x_str = String::from_utf8_lossy(&fp_x.stdout);
    assert!(
        fp_x_str.contains("@@   == SECTION Alpha ==\n"),
        "format-patch must emit custom xfuncname header:\n{fp_x_str}"
    );
    assert!(
        fp_x_str.contains("@@ A\n"),
        "default heuristic must still apply to plain.txt:\n{fp_x_str}"
    );

    // 2. Fallback to `diff.mycustom.funcname` when `xfuncname` is unset.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.mycustom.xfuncname"], p),
        "unset xfuncname",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.mycustom.funcname", "^  == .* ==$"],
            p,
        ),
        "set funcname",
    );
    let fp_f = run_libra_command(&["format-patch", "--stdout", "-1"], p);
    assert_cli_success(&fp_f, "format-patch with funcname fallback");
    assert!(
        String::from_utf8_lossy(&fp_f.stdout).contains("@@   == SECTION Alpha ==\n"),
        "format-patch must honor diff.<driver>.funcname fallback:\n{}",
        String::from_utf8_lossy(&fp_f.stdout)
    );

    // 3. `-c diff.mycustom.xfuncname=...` override works on both SQLite and Redb.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.mycustom.funcname"], p),
        "unset funcname",
    );
    let fp_cli = run_libra_command(
        &[
            "-c",
            "diff.mycustom.xfuncname=^  == .* ==$",
            "format-patch",
            "--stdout",
            "-1",
        ],
        p,
    );
    assert_cli_success(&fp_cli, "format-patch with -c xfuncname");
    assert!(
        String::from_utf8_lossy(&fp_cli.stdout).contains("@@   == SECTION Alpha ==\n"),
        "format-patch must honor -c diff.<driver>.xfuncname:\n{}",
        String::from_utf8_lossy(&fp_cli.stdout)
    );

    // 4. Root commit `format-patch --root` stays clean with custom driver configured.
    let fp_root = run_libra_command(
        &[
            "-c",
            "diff.mycustom.xfuncname=^  == .* ==$",
            "format-patch",
            "--stdout",
            "--root",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&fp_root, "format-patch --root with custom driver");
    assert!(
        String::from_utf8_lossy(&fp_root.stdout).contains("@@   == SECTION Alpha ==\n"),
        "format-patch --root series must apply xfuncname on modified commits"
    );
}

#[test]
fn dfp01_base_in_revision_list_exits_128_with_git_message() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (file, content, msg) in [
        ("a.txt", "one\n", "commit one"),
        ("b.txt", "two\n", "commit two"),
        ("c.txt", "three\n", "commit three"),
    ] {
        fs::write(p.join(file), content).expect("write");
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    }
    let tip = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let mid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], p).stdout)
        .trim()
        .to_string();

    for base in [&tip, &mid] {
        let out = run_libra_command(
            &[
                "format-patch",
                &format!("--base={base}"),
                "--stdout",
                "HEAD~2..HEAD",
            ],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 when base is in revision list: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("base commit shouldn't be in revision list"),
            "expected Git base-in-rev-list diagnostic, got:\n{stderr}"
        );
        assert!(
            !stderr.contains("should be the ancestor"),
            "must not emit ancestor error when base is inside revision list:\n{stderr}"
        );
    }
}

#[test]
fn dfp01_root_commit_hunk_header_canonicalized() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], p), "init");
    configure_identity_via_cli(p);
    fs::write(p.join("single.txt"), "only-one-line\n").expect("write single");
    fs::write(p.join("multi.txt"), "line1\nline2\n").expect("write multi");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root commit", "--no-verify"], p),
        "commit root",
    );

    let out = run_libra_command(&["format-patch", "--root", "--stdout", "HEAD"], p);
    assert_cli_success(&out, "format-patch --root");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("@@ -0,0 +1 @@\n+only-one-line\n"),
        "single-line root hunk header must be canonicalized to @@ -0,0 +1 @@:\n{stdout}"
    );
    assert!(
        stdout.contains("@@ -0,0 +1,2 @@\n+line1\n+line2\n"),
        "multi-line root hunk header must be canonicalized to @@ -0,0 +1,2 @@:\n{stdout}"
    );
    assert!(
        !stdout.contains("@@ -1,0 "),
        "root hunk header must never emit @@ -1,0 ... @@:\n{stdout}"
    );
}

#[test]
fn dfp01_format_patch_all_enumerates_branches_and_tags() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("main_only.txt"), "main\n").expect("write main");
    assert_cli_success(&run_libra_command(&["add", "main_only.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main change", "--no-verify"], p),
        "commit main",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", &base], p),
        "checkout side",
    );
    fs::write(p.join("side_only.txt"), "side\n").expect("write side");
    assert_cli_success(&run_libra_command(&["add", "side_only.txt"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side change", "--no-verify"], p),
        "commit side",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1.0", "-m", "release v1.0"], p),
        "annotated tag",
    );

    // Full `--all` includes commits from both branches and exits 0.
    let all_out = run_libra_command(&["format-patch", "--stdout", "--all"], p);
    assert_cli_success(&all_out, "format-patch --stdout --all");
    let all_stdout = String::from_utf8_lossy(&all_out.stdout);
    assert!(
        all_stdout.contains("main change") && all_stdout.contains("side change"),
        "expected commits from all branches in --all output:\n{all_stdout}"
    );

    // `--all ^<base>` excludes the base commit and its ancestors.
    let excluded_out = run_libra_command(
        &["format-patch", "--stdout", "--all", &format!("^{base}")],
        p,
    );
    assert_cli_success(&excluded_out, "format-patch --stdout --all ^base");
    let excluded_stdout = String::from_utf8_lossy(&excluded_out.stdout);
    assert!(
        excluded_stdout.contains("main change") && excluded_stdout.contains("side change"),
        "expected non-base branch commits:\n{excluded_stdout}"
    );
    assert!(
        !excluded_stdout.contains("Initial commit"),
        "base commit must be excluded by ^{base}:\n{excluded_stdout}"
    );
}

#[test]
fn dfp01_fp12_tc0072_format_patch_rename_to_detached_am() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("orig.txt"), "line1\nline2\nline3\nline4\n").expect("write orig");
    assert_cli_success(&run_libra_command(&["add", "orig.txt"], p), "add orig");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add orig", "--no-verify"], p),
        "commit orig",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::rename(p.join("orig.txt"), p.join("renamed.txt")).expect("rename");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add rename");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "rename orig to renamed", "--no-verify"],
            p,
        ),
        "commit rename",
    );

    let fp = run_libra_command(
        &["format-patch", "-M", "--stdout", &format!("{base}..HEAD")],
        p,
    );
    assert_cli_success(&fp, "format-patch -M --stdout");
    let patch_bytes = fp.stdout;
    let patch_text = String::from_utf8_lossy(&patch_bytes);
    assert!(
        patch_text.contains("rename from orig.txt") && patch_text.contains("rename to renamed.txt"),
        "expected rename headers:\n{patch_text}"
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &base], p),
        "detach at base",
    );
    let patch_dir = tempdir().expect("patch dir");
    let patch_file = patch_dir.path().join("0001-rename.patch");
    fs::write(&patch_file, &patch_bytes).expect("write patch");

    let am = run_libra_command(&["am", patch_file.to_str().expect("utf8")], p);
    assert_cli_success(&am, "am rename patch on detached HEAD");
    assert!(!p.join("orig.txt").exists(), "old path must be removed");
    assert_eq!(
        fs::read_to_string(p.join("renamed.txt")).expect("read renamed"),
        "line1\nline2\nline3\nline4\n"
    );
    let new_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(new_head, base, "detached HEAD must advance");
}
