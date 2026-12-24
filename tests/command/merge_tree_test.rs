//! Tests for `libra merge-tree`.

use std::{fs, path::Path};

use super::*;

fn commit_file(repo: &Path, path: &str, content: &str, message: &str) {
    let full = repo.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(full, content).expect("write worktree file");
    let add = run_libra_command(&["add", path], repo);
    assert_cli_success(&add, &format!("add {path}"));
    let commit = run_libra_command(&["commit", "-m", message, "--no-verify"], repo);
    assert_cli_success(&commit, &format!("commit {message}"));
}

fn snapshot_worktree_and_index(repo: &Path) -> (Option<Vec<u8>>, Vec<u8>, Vec<u8>) {
    let index_bytes = fs::read(repo.join(".libra/index")).ok();
    let status = run_libra_command(&["status", "--porcelain"], repo);
    assert_cli_success(&status, "status snapshot");
    let refs = run_libra_command(&["show-ref"], repo);
    assert_cli_success(&refs, "show-ref snapshot");
    (index_bytes, status.stdout, refs.stdout)
}

fn assert_worktree_index_and_refs_unchanged(
    repo: &Path,
    before: &(Option<Vec<u8>>, Vec<u8>, Vec<u8>),
    context: &str,
) {
    let after = snapshot_worktree_and_index(repo);
    assert_eq!(
        before.0, after.0,
        "{context}: .libra/index must remain untouched"
    );
    assert_eq!(
        before.1, after.1,
        "{context}: status/worktree must remain untouched"
    );
    assert_eq!(before.2, after.2, "{context}: refs must remain untouched");
}

fn rev_parse_oid(repo: &Path, rev: &str) -> String {
    let out = run_libra_command(&["rev-parse", rev], repo);
    assert_cli_success(&out, &format!("rev-parse {rev}"));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup_divergent_clean_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let base_p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ours"], base_p),
        "create ours",
    );
    commit_file(base_p, "ours.txt", "from ours\n", "ours change");

    assert_cli_success(
        &run_libra_command(&["switch", "main"], base_p),
        "back to main",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "theirs"], base_p),
        "create theirs",
    );
    commit_file(base_p, "theirs.txt", "from theirs\n", "theirs change");

    assert_cli_success(
        &run_libra_command(&["switch", "main"], base_p),
        "switch back to main",
    );
    repo
}

#[test]
fn merge_tree_clean_merge_prints_tree_and_preserves_index_and_worktree() {
    let repo = setup_divergent_clean_repo();
    let p = repo.path();

    // Dirty the working tree intentionally to verify merge-tree ignores & preserves it.
    fs::write(p.join("tracked.txt"), "uncommitted local edit\n").expect("dirty worktree");
    fs::write(p.join("untracked.tmp"), "keep me\n").expect("write untracked");
    let before = snapshot_worktree_and_index(p);

    let out = run_libra_command(&["merge-tree", "ours", "theirs"], p);
    assert_cli_success(&out, "merge-tree clean merge");

    let tree_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        tree_oid.len() == 40 || tree_oid.len() == 64,
        "expected valid object id on stdout, got '{tree_oid}'"
    );

    let ls = run_libra_command(&["ls-tree", &tree_oid], p);
    assert_cli_success(&ls, "ls-tree merged tree");
    let ls_text = String::from_utf8_lossy(&ls.stdout);
    assert!(ls_text.contains("ours.txt"), "missing ours.txt: {ls_text}");
    assert!(
        ls_text.contains("theirs.txt"),
        "missing theirs.txt: {ls_text}"
    );
    assert!(
        ls_text.contains("tracked.txt"),
        "missing tracked.txt: {ls_text}"
    );

    assert_eq!(
        fs::read_to_string(p.join("tracked.txt")).expect("read dirty file"),
        "uncommitted local edit\n"
    );
    assert!(
        !p.join("ours.txt").exists(),
        "ours.txt must not be checked out"
    );
    assert!(
        !p.join("theirs.txt").exists(),
        "theirs.txt must not be checked out"
    );
    assert_worktree_index_and_refs_unchanged(p, &before, "clean merge-tree");
}

#[test]
fn merge_tree_quiet_clean_writes_no_objects() {
    let repo = setup_divergent_clean_repo();
    let p = repo.path();
    let before_state = snapshot_worktree_and_index(p);
    let before_objects = count_objects_snapshot(p);

    // Run quiet first so object deduplication cannot hide an unintended write.
    let quiet = run_libra_command(
        &["merge-tree", "--write-tree", "--quiet", "ours", "theirs"],
        p,
    );
    assert_cli_success(&quiet, "quiet clean merge-tree");
    assert_eq!(quiet.stdout, b"", "quiet clean stdout must be empty");
    assert_eq!(quiet.stderr, b"", "quiet clean stderr must be empty");
    assert_no_objects_written(p, &before_objects, "quiet clean merge-tree");

    let before_control = count_objects_snapshot(p);
    let control = run_libra_command(&["merge-tree", "--write-tree", "ours", "theirs"], p);
    assert_cli_success(&control, "non-quiet clean control");
    assert!(control.stderr.is_empty(), "clean control stderr");
    let tree_oid = String::from_utf8_lossy(&control.stdout).trim().to_string();
    assert!(
        tree_oid.len() == 40 || tree_oid.len() == 64,
        "non-quiet control must print a tree OID: {tree_oid:?}"
    );
    let persisted = run_libra_command(&["ls-tree", &tree_oid], p);
    assert_cli_success(&persisted, "non-quiet control must persist its tree");
    assert_ne!(
        before_control,
        count_objects_snapshot(p),
        "non-quiet clean control must retain its object-writing behavior"
    );
    assert_worktree_index_and_refs_unchanged(p, &before_state, "quiet clean merge-tree");
}

#[test]
fn merge_tree_quiet_conflict_writes_no_objects() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file(
        p,
        "conflict.txt",
        "line1\nbase\nline3\n",
        "add quiet conflict base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "quiet-b1"], p),
        "create quiet b1",
    );
    commit_file(
        p,
        "conflict.txt",
        "line1\nbranch1\nline3\n",
        "quiet edit on b1",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "quiet-b2"], p),
        "create quiet b2",
    );
    commit_file(
        p,
        "conflict.txt",
        "line1\nbranch2\nline3\n",
        "quiet edit on b2",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    let before_state = snapshot_worktree_and_index(p);
    let before_objects = count_objects_snapshot(p);
    let quiet = run_libra_command(
        &[
            "merge-tree",
            "--write-tree",
            "--quiet",
            "quiet-b1",
            "quiet-b2",
        ],
        p,
    );
    assert_eq!(quiet.status.code(), Some(1), "quiet conflict exit code");
    assert_eq!(quiet.stdout, b"", "quiet conflict stdout must be empty");
    assert_eq!(quiet.stderr, b"", "quiet conflict stderr must be empty");
    assert_no_objects_written(p, &before_objects, "quiet conflicted merge-tree");

    let before_control = count_objects_snapshot(p);
    let control = run_libra_command(&["merge-tree", "--write-tree", "quiet-b1", "quiet-b2"], p);
    assert_eq!(control.status.code(), Some(1), "non-quiet conflict control");
    assert!(control.stderr.is_empty(), "conflict control stderr");
    let control_stdout = String::from_utf8_lossy(&control.stdout);
    assert!(
        control_stdout.contains("CONFLICT (content): Merge conflict in conflict.txt"),
        "non-quiet control must retain conflict output: {control_stdout}"
    );
    assert_ne!(
        before_control,
        count_objects_snapshot(p),
        "non-quiet conflict control must retain its object-writing behavior"
    );
    assert_worktree_index_and_refs_unchanged(p, &before_state, "quiet conflicted merge-tree");
}

#[test]
fn merge_tree_conflict_exits_one_and_supports_name_only_no_messages_nul_and_x_favor() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    commit_file(
        p,
        "conflict.txt",
        "line1\nbase\nline3\n",
        "add conflict base",
    );

    assert_cli_success(&run_libra_command(&["switch", "-c", "b1"], p), "create b1");
    commit_file(p, "conflict.txt", "line1\nbranch1\nline3\n", "edit on b1");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(&run_libra_command(&["switch", "-c", "b2"], p), "create b2");
    commit_file(p, "conflict.txt", "line1\nbranch2\nline3\n", "edit on b2");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let before = snapshot_worktree_and_index(p);

    // Default conflicted output: tree OID, stages, blank line, CONFLICT message, exit 1.
    let conflict_out = run_libra_command(&["merge-tree", "b1", "b2"], p);
    assert_eq!(
        conflict_out.status.code(),
        Some(1),
        "conflicted merge-tree must exit 1"
    );
    let stdout = String::from_utf8_lossy(&conflict_out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 6, "unexpected conflicted output: {stdout}");
    assert!(
        lines.iter().any(|l| l.contains(" 1\tconflict.txt")),
        "missing stage 1: {stdout}"
    );
    assert!(
        lines.iter().any(|l| l.contains(" 2\tconflict.txt")),
        "missing stage 2: {stdout}"
    );
    assert!(
        lines.iter().any(|l| l.contains(" 3\tconflict.txt")),
        "missing stage 3: {stdout}"
    );
    assert!(
        stdout.contains("CONFLICT (content): Merge conflict in conflict.txt"),
        "missing conflict message: {stdout}"
    );

    // Verify conflict markers were written into the merged tree's blob.
    let tree_oid = lines[0].trim();
    let blob_show = run_libra_command(&["cat-file", "-p", &format!("{tree_oid}:conflict.txt")], p);
    assert_cli_success(&blob_show, "cat-file conflicted blob");
    let blob_text = String::from_utf8_lossy(&blob_show.stdout);
    assert!(
        blob_text.contains("<<<<<<< b1"),
        "missing ours marker: {blob_text}"
    );
    assert!(
        blob_text.contains(">>>>>>> b2"),
        "missing theirs marker: {blob_text}"
    );

    // `--name-only` omits modes/oids/stages.
    let name_only = run_libra_command(&["merge-tree", "--name-only", "b1", "b2"], p);
    assert_eq!(name_only.status.code(), Some(1));
    let name_only_txt = String::from_utf8_lossy(&name_only.stdout);
    assert!(
        name_only_txt.contains("\nconflict.txt\n"),
        "{name_only_txt}"
    );
    assert!(!name_only_txt.contains("\tconflict.txt"), "{name_only_txt}");

    // `--no-messages` omits blank line and CONFLICT message text.
    let no_msg = run_libra_command(&["merge-tree", "--no-messages", "b1", "b2"], p);
    assert_eq!(no_msg.status.code(), Some(1));
    let no_msg_txt = String::from_utf8_lossy(&no_msg.stdout);
    assert!(!no_msg_txt.contains("CONFLICT"), "{no_msg_txt}");

    // `-z` NUL-delimited format (matches Git: tree\0paths\0\0num_paths\0path\0reason\0msg\n\0).
    let nul = run_libra_command(&["merge-tree", "-z", "--name-only", "b1", "b2"], p);
    assert_eq!(nul.status.code(), Some(1));
    let raw_bytes = &nul.stdout;
    let expected_suffix = [
        b"".as_slice(),
        b"conflict.txt",
        b"",
        b"1",
        b"conflict.txt",
        b"Auto-merging",
        b"Auto-merging conflict.txt\n",
        b"1",
        b"conflict.txt",
        b"CONFLICT (contents)",
        b"CONFLICT (content): Merge conflict in conflict.txt\n",
        b"",
    ]
    .join(&b"\0"[..]);
    assert!(
        raw_bytes.ends_with(&expected_suffix),
        "unexpected -z layout: {:?}",
        String::from_utf8_lossy(raw_bytes)
    );

    // `-X ours` resolves cleanly with exit 0.
    let x_ours = run_libra_command(&["merge-tree", "-X", "ours", "b1", "b2"], p);
    assert_cli_success(&x_ours, "merge-tree -X ours");
    let resolved_tree = String::from_utf8_lossy(&x_ours.stdout).trim().to_string();
    let resolved_blob = run_libra_command(
        &["cat-file", "-p", &format!("{resolved_tree}:conflict.txt")],
        p,
    );
    assert_cli_success(&resolved_blob, "cat-file -X ours blob");
    assert_eq!(
        String::from_utf8_lossy(&resolved_blob.stdout),
        "line1\nbranch1\nline3\n"
    );

    assert_worktree_index_and_refs_unchanged(p, &before, "conflicted merge-tree passes");
}

#[test]
fn merge_tree_unrelated_histories_requires_allow_flag_and_supports_merge_base() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "create orphan branch",
    );
    commit_file(p, "orphan.txt", "unrelated\n", "orphan root");

    let denied = run_libra_command(&["merge-tree", "main", "orphan"], p);
    assert_eq!(
        denied.status.code(),
        Some(128),
        "unrelated histories without --allow-unrelated-histories must fail closed: {}",
        String::from_utf8_lossy(&denied.stderr)
    );

    let allowed = run_libra_command(
        &[
            "merge-tree",
            "--allow-unrelated-histories",
            "main",
            "orphan",
        ],
        p,
    );
    assert_cli_success(&allowed, "merge-tree --allow-unrelated-histories");
    let merged_tree = String::from_utf8_lossy(&allowed.stdout).trim().to_string();
    let ls = run_libra_command(&["ls-tree", &merged_tree], p);
    assert_cli_success(&ls, "ls-tree unrelated merge");
    let ls_text = String::from_utf8_lossy(&ls.stdout);
    assert!(ls_text.contains("tracked.txt"));
    assert!(ls_text.contains("orphan.txt"));

    // Explicit `--merge-base` override.
    let main_id = rev_parse_oid(p, "main");
    let explicit = run_libra_command(
        &[
            "merge-tree",
            "--write-tree",
            &format!("--merge-base={main_id}"),
            "main",
            "orphan",
        ],
        p,
    );
    assert_cli_success(&explicit, "merge-tree --merge-base");
    let exp_tree = String::from_utf8_lossy(&explicit.stdout).trim().to_string();
    let exp_ls = run_libra_command(&["ls-tree", &exp_tree], p);
    assert_cli_success(&exp_ls, "ls-tree explicit merge-base");
    assert!(String::from_utf8_lossy(&exp_ls.stdout).contains("orphan.txt"));
}

#[test]
fn merge_tree_stdin_and_trivial_merge_and_json() {
    let repo = setup_divergent_clean_repo();
    let p = repo.path();

    let base_id = rev_parse_oid(p, "main");
    let stdin_body = format!("ours theirs\n{base_id} -- ours theirs\n");
    let batch = run_libra_command_with_stdin(&["merge-tree", "--stdin"], p, &stdin_body);
    assert_cli_success(&batch, "merge-tree --stdin");
    assert!(
        batch.stdout.starts_with(b"1\0"),
        "expected NUL batch clean status header: {:?}",
        String::from_utf8_lossy(&batch.stdout)
    );
    let record_count = batch.stdout.windows(2).filter(|w| *w == b"\0\0").count();
    assert!(
        record_count >= 2,
        "expected two NUL-terminated batch records"
    );

    // `--trivial-merge` must write ZERO objects to object storage.
    let before_objs = count_objects_snapshot(p);
    let trivial = run_libra_command(
        &["merge-tree", "--trivial-merge", "main", "ours", "theirs"],
        p,
    );
    assert_cli_success(&trivial, "merge-tree --trivial-merge");
    let trivial_txt = String::from_utf8_lossy(&trivial.stdout);
    assert!(trivial_txt.contains("added in remote"), "{trivial_txt}");
    assert!(trivial_txt.contains("theirs.txt"), "{trivial_txt}");
    assert_no_objects_written(p, &before_objs, "trivial-merge must not write objects");

    // `--json` output envelope.
    let json_out = run_libra_command(&["--json", "merge-tree", "ours", "theirs"], p);
    assert_cli_success(&json_out, "merge-tree --json");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["data"]["mode"], "write-tree");
    assert_eq!(json["data"]["clean"], true);
    assert!(json["data"]["tree_oid"].as_str().is_some());
}

#[test]
fn merge_tree_renormalize_strategy_option_and_config() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Commit historical CRLF `file.txt` BEFORE `.gitattributes` exists so raw CRLF bytes are stored.
    commit_file(
        p,
        "file.txt",
        "line1\r\nline2\r\nline3\r\nline4\r\nline5\r\n",
        "add crlf base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "theirs"], p),
        "create theirs",
    );
    commit_file(
        p,
        "file.txt",
        "line1\nline2\nline3\nline4\ntheirs-line5\n",
        "theirs lf + edit line5",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ours"], p),
        "create ours",
    );
    commit_file(
        p,
        "file.txt",
        "ours-line1\r\nline2\r\nline3\r\nline4\r\nline5\r\n",
        "ours edit line1 (still crlf)",
    );
    commit_file(
        p,
        ".gitattributes",
        "*.txt text\n",
        "add text attribute on ours",
    );

    // Force-switch back to `main` (which lacks `.gitattributes`, whereas `ours` tracks raw CRLF
    // alongside a newly added `*.txt text` rule) so `merge-tree` proves tree-based attributes.
    assert_cli_success(
        &run_libra_command(&["switch", "-f", "main"], p),
        "switch main",
    );
    let before = snapshot_worktree_and_index(p);

    // Without renormalization, CRLF vs LF touches every line and conflicts.
    let plain = run_libra_command(&["merge-tree", "ours", "theirs"], p);
    assert_eq!(plain.status.code(), Some(1), "default merge must conflict");

    // `-X renormalize` normalizes text/eol inputs cleanly via tree `.gitattributes`.
    let renorm = run_libra_command(&["merge-tree", "-X", "renormalize", "ours", "theirs"], p);
    assert_cli_success(&renorm, "merge-tree -X renormalize");
    let tree_oid = String::from_utf8_lossy(&renorm.stdout).trim().to_string();
    let merged_blob = run_libra_command(&["cat-file", "-p", &format!("{tree_oid}:file.txt")], p);
    assert_cli_success(&merged_blob, "cat-file renormalized blob");
    let merged_text = String::from_utf8_lossy(&merged_blob.stdout);
    assert!(merged_text.contains("ours-line1"), "{merged_text}");
    assert!(merged_text.contains("theirs-line5"), "{merged_text}");

    // `merge.renormalize=true` enables renormalization without `-X`, and `-X no-renormalize` overrides it.
    assert_cli_success(
        &run_libra_command(&["config", "merge.renormalize", "true"], p),
        "set merge.renormalize=true",
    );
    let cfg_renorm = run_libra_command(&["merge-tree", "ours", "theirs"], p);
    assert_cli_success(&cfg_renorm, "merge-tree honors merge.renormalize=true");

    let no_renorm = run_libra_command(&["merge-tree", "-X", "no-renormalize", "ours", "theirs"], p);
    assert_eq!(
        no_renorm.status.code(),
        Some(1),
        "-X no-renormalize must override merge.renormalize=true"
    );

    assert_worktree_index_and_refs_unchanged(p, &before, "renormalize merge-tree");
}

#[test]
fn merge_tree_directory_renames_modes_and_split() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    commit_file(p, "olddir/a.txt", "alpha line\nkeep\n", "add a");
    commit_file(p, "olddir/b.txt", "beta line\nkeep\n", "add b");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ours"], p),
        "create ours",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "olddir/a.txt", "olddir/b.txt"], p),
        "remove olddir files",
    );
    commit_file(p, "newdir/a.txt", "alpha line\nkeep\n", "move a to newdir");
    commit_file(p, "newdir/b.txt", "beta line\nkeep\n", "move b to newdir");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "theirs"], p),
        "create theirs",
    );
    commit_file(p, "olddir/added.txt", "newly added\n", "add under olddir");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    // 1. Default (`merge.directoryRenames` = conflict): relocates to `newdir/added.txt` and exits 1 with CONFLICT (file location).
    let default_out = run_libra_command(&["merge-tree", "ours", "theirs"], p);
    assert_eq!(
        default_out.status.code(),
        Some(1),
        "default conflict mode must exit 1: {}",
        String::from_utf8_lossy(&default_out.stdout)
    );
    let default_stdout = String::from_utf8_lossy(&default_out.stdout);
    assert!(
        default_stdout.contains("CONFLICT (file location)"),
        "expected file location conflict: {default_stdout}"
    );
    assert!(
        default_stdout.contains("newdir/added.txt"),
        "expected relocated path in conflict output: {default_stdout}"
    );
    let default_tree = default_stdout.lines().next().expect("tree oid").trim();
    let default_ls = run_libra_command(&["ls-tree", "-r", default_tree], p);
    assert_cli_success(&default_ls, "ls-tree default dir rename");
    let default_ls_txt = String::from_utf8_lossy(&default_ls.stdout);
    assert!(
        default_ls_txt.contains("newdir/added.txt"),
        "{default_ls_txt}"
    );
    assert!(
        !default_ls_txt.contains("olddir/added.txt"),
        "{default_ls_txt}"
    );

    // 2. `merge.directoryRenames=true`: clean exit 0, relocated to `newdir/added.txt`.
    let true_out = run_libra_command(
        &[
            "-c",
            "merge.directoryRenames=true",
            "merge-tree",
            "ours",
            "theirs",
        ],
        p,
    );
    assert_cli_success(&true_out, "directoryRenames=true");
    let true_tree = String::from_utf8_lossy(&true_out.stdout).trim().to_string();
    let true_ls = run_libra_command(&["ls-tree", "-r", &true_tree], p);
    assert_cli_success(&true_ls, "ls-tree dir rename true");
    let true_ls_txt = String::from_utf8_lossy(&true_ls.stdout);
    assert!(true_ls_txt.contains("newdir/added.txt"), "{true_ls_txt}");
    assert!(!true_ls_txt.contains("olddir/added.txt"), "{true_ls_txt}");

    // 3. `merge.directoryRenames=false`: clean exit 0, retains `olddir/added.txt`.
    let false_out = run_libra_command(
        &[
            "-c",
            "merge.directoryRenames=false",
            "merge-tree",
            "ours",
            "theirs",
        ],
        p,
    );
    assert_cli_success(&false_out, "directoryRenames=false");
    let false_tree = String::from_utf8_lossy(&false_out.stdout)
        .trim()
        .to_string();
    let false_ls = run_libra_command(&["ls-tree", "-r", &false_tree], p);
    assert_cli_success(&false_ls, "ls-tree dir rename false");
    let false_ls_txt = String::from_utf8_lossy(&false_ls.stdout);
    assert!(false_ls_txt.contains("olddir/added.txt"), "{false_ls_txt}");
    assert!(!false_ls_txt.contains("newdir/added.txt"), "{false_ls_txt}");

    // 4. Split directory rename (tied votes between dir1 and dir2): exits 1 with CONFLICT (directory rename split).
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "on main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ours_split"], p),
        "create ours_split",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "olddir/a.txt", "olddir/b.txt"], p),
        "remove olddir on split",
    );
    commit_file(p, "dir1/a.txt", "alpha line\nkeep\n", "move a to dir1");
    commit_file(p, "dir2/b.txt", "beta line\nkeep\n", "move b to dir2");

    let split_out = run_libra_command(
        &[
            "-c",
            "merge.directoryRenames=true",
            "merge-tree",
            "ours_split",
            "theirs",
        ],
        p,
    );
    assert_eq!(
        split_out.status.code(),
        Some(1),
        "split directory rename must exit 1: {}",
        String::from_utf8_lossy(&split_out.stdout)
    );
    let split_stdout = String::from_utf8_lossy(&split_out.stdout);
    assert!(
        split_stdout.contains("CONFLICT (directory rename split)"),
        "expected split message: {split_stdout}"
    );
}

#[test]
fn merge_tree_rename_detection_propagates_corrupt_blob_error() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    commit_file(
        p,
        "old.txt",
        "01\n02\n03\n04\n05\n06\n07\n08\n09\n10\n",
        "add rename source",
    );
    let old_blob_oid = rev_parse_oid(p, "main:old.txt");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ours"], p),
        "create ours",
    );
    assert_cli_success(&run_libra_command(&["rm", "old.txt"], p), "rm old.txt");
    commit_file(
        p,
        "new.txt",
        "01\n02\n03\n04\n05\n06\n07\n08\n09\nchanged-10\n",
        "inexact rename to new.txt",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "theirs"], p),
        "create theirs",
    );
    commit_file(p, "unrelated.txt", "unrelated\n", "unrelated edit");

    // Keep the source blob out of the current index and worktree so that
    // rename detection is the first operation that needs to read it.
    assert_cli_success(
        &run_libra_command(&["switch", "ours"], p),
        "checkout rename destination",
    );

    let obj_path = p
        .join(".libra/objects")
        .join(&old_blob_oid[..2])
        .join(&old_blob_oid[2..]);
    assert!(
        obj_path.is_file(),
        "expected loose blob object at {}",
        obj_path.display()
    );
    let mut perms = fs::metadata(&obj_path).expect("stat blob").permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&obj_path, perms).expect("chmod writable");
    fs::write(&obj_path, b"corrupt-zlib-garbage").expect("corrupt loose blob");

    let out = run_libra_command(&["merge-tree", "ours", "theirs"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "corrupt blob during rename detection must fail closed with exit 128: stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("rename detection") || stderr.contains("failed to read blob"),
        "expected rename detection read error detail on stderr: {stderr}"
    );
}
