//! Integration tests for hidden `libra upload-pack` (`I1048-08`) and
//! `ext::` + `--namespace` roundtrip / TC-2198 verification (`I1048-07`).

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tempfile::tempdir;

use super::{
    assert_cli_success, base_libra_command, run_libra_command, run_libra_command_with_env,
};
#[cfg(feature = "storage-sqlite")]
use super::{create_committed_sqlite_repo_via_cli, init_sqlite_repo_via_cli};

fn pkt_line(payload: &str) -> Vec<u8> {
    let len = payload.len() + 4;
    let mut out = format!("{len:04x}").into_bytes();
    out.extend_from_slice(payload.as_bytes());
    out
}

fn run_libra_bytes_with_env(
    args: &[&str],
    cwd: &Path,
    stdin_bytes: &[u8],
    extra_env: &[(&str, &str)],
) -> Output {
    let mut cmd = base_libra_command(args, cwd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn libra");
    {
        let mut pipe = child.stdin.take().expect("stdin pipe");
        let _ = pipe.write_all(stdin_bytes);
    }
    child.wait_with_output().expect("wait libra")
}

/// Parse leading pkt-lines up to the first `0000` flush packet, returning
/// `(lines, rest_after_flush)`.
fn parse_pkt_section(bytes: &[u8]) -> (Vec<String>, &[u8]) {
    let mut pos = 0usize;
    let mut lines = Vec::new();
    while pos + 4 <= bytes.len() {
        let len_hex = std::str::from_utf8(&bytes[pos..pos + 4]).expect("pkt len hex");
        let len = usize::from_str_radix(len_hex, 16).expect("valid pkt len");
        pos += 4;
        if len == 0 {
            return (lines, &bytes[pos..]);
        }
        assert!(len >= 4 && pos + (len - 4) <= bytes.len(), "truncated pkt");
        let payload = &bytes[pos..pos + (len - 4)];
        pos += len - 4;
        lines.push(String::from_utf8_lossy(payload).to_string());
    }
    panic!("missing flush packet in pkt-line stream");
}

/// Extract `(oid, refname)` pairs from a v0/v1 upload-pack advertisement,
/// stripping NUL capabilities on the first line.
fn parse_advertised_refs(lines: &[String]) -> Vec<(String, String)> {
    lines
        .iter()
        .map(|line| {
            let trimmed = line.trim_end_matches('\n');
            let before_nul = trimmed.split('\0').next().unwrap_or(trimmed);
            let (oid, name) = before_nul
                .split_once(' ')
                .expect("oid <space> refname in advertisement");
            (oid.to_string(), name.to_string())
        })
        .collect()
}

#[cfg(feature = "storage-sqlite")]
fn new_empty_sqlite_target_dir(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    fs::create_dir_all(&dir).expect("create target dir");
    init_sqlite_repo_via_cli(&dir);
    dir
}

/// Build an `ext::` URL invoking the compiled `libra` binary directly, escaping
/// any spaces in its path with `% ` per `git-remote-ext`.
#[cfg(feature = "storage-sqlite")]
fn ext_libra_url(extra_args: &str, repo_arg: &str) -> String {
    let bin = env!("CARGO_BIN_EXE_libra").replace(' ', "% ");
    let escaped_repo = repo_arg.replace(' ', "% ");
    if extra_args.is_empty() {
        format!("ext::{bin} %s {escaped_repo}")
    } else {
        format!("ext::{bin} {extra_args} %s {escaped_repo}")
    }
}

#[cfg(feature = "storage-sqlite")]
fn push_into_namespace(
    src_repo: &Path,
    target_rel: &str,
    ns: &str,
    extra_push_args: &[&str],
) -> Output {
    let url = ext_libra_url(&format!("--namespace={ns}"), target_rel);
    let mut args = vec!["push", &url];
    args.extend_from_slice(extra_push_args);
    run_libra_command_with_env(&args, src_repo, &[("GIT_ALLOW_PROTOCOL", "ext")])
}

// ============================================================================
// I1048-08: hidden Libra `upload-pack` stdio server
// ============================================================================

#[test]
fn upload_pack_hidden_command_registered() {
    let dir = tempdir().expect("tempdir");
    let out = run_libra_command(&["--help"], dir.path());
    assert_cli_success(&out, "libra --help");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("upload-pack"),
        "hidden plumbing command `upload-pack` must not appear in user `--help`:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_advertisement_namespace() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();

    // Create an annotated tag on HEAD.
    let tag_out = run_libra_command(&["tag", "-a", "-m", "v1 msg", "v1"], src.path());
    assert_cli_success(&tag_out, "create annotated tag v1");
    let tag_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/tags/v1"], src.path()).stdout,
    )
    .trim()
    .to_string();

    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();

    // Push main and tags into namespace `team-a`, and also main into `team-b`.
    let p1 = push_into_namespace(src.path(), &target_str, "team-a", &["main"]);
    assert_cli_success(&p1, "push main to team-a");
    let p2 = push_into_namespace(src.path(), &target_str, "team-a", &["--tags"]);
    assert_cli_success(&p2, "push tags to team-a");
    let p3 = push_into_namespace(src.path(), &target_str, "team-b", &["main"]);
    assert_cli_success(&p3, "push main to team-b");

    // Run `upload-pack` with `--namespace=team-a` from outside any repo.
    let out = run_libra_bytes_with_env(
        &["--namespace=team-a", "upload-pack", &target_str],
        root.path(),
        b"0000",
        &[],
    );
    assert_cli_success(&out, "upload-pack --namespace=team-a");
    let (lines, rest) = parse_pkt_section(&out.stdout);
    assert!(rest.is_empty(), "expected no bytes after flush");
    let refs = parse_advertised_refs(&lines);

    assert!(
        refs.contains(&(main_oid.clone(), "refs/heads/main".to_string())),
        "expected stripped refs/heads/main, got {refs:?}"
    );
    assert!(
        refs.contains(&(tag_oid, "refs/tags/v1".to_string())),
        "expected stripped refs/tags/v1, got {refs:?}"
    );
    assert!(
        refs.contains(&(main_oid, "refs/tags/v1^{}".to_string())),
        "expected peeled refs/tags/v1^{{}}, got {refs:?}"
    );
    assert!(
        refs.iter()
            .all(|(_, name)| !name.starts_with("refs/namespaces/")),
        "namespaced advertisement must strip refs/namespaces/ prefix: {refs:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_advertisement_full_namespaced_refs() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();

    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();
    let p = push_into_namespace(src.path(), &target_str, "team-a", &["main"]);
    assert_cli_success(&p, "push main into team-a");

    // Unnamespaced upload-pack must preserve full `refs/namespaces/team-a/refs/heads/main`.
    let out = run_libra_bytes_with_env(&["upload-pack", &target_str], root.path(), b"0000", &[]);
    assert_cli_success(&out, "unnamespaced upload-pack");
    let (lines, _) = parse_pkt_section(&out.stdout);
    let refs = parse_advertised_refs(&lines);
    assert!(
        refs.contains(&(
            main_oid.clone(),
            "refs/namespaces/team-a/refs/heads/main".to_string()
        )),
        "expected full namespaced ref in unnamespaced advertisement, got {refs:?}"
    );

    // Explicit `--namespace=""` clears `GIT_NAMESPACE` and shows the same full ref.
    let out_cleared = run_libra_bytes_with_env(
        &["--namespace=", "upload-pack", &target_str],
        root.path(),
        b"0000",
        &[("GIT_NAMESPACE", "team-a")],
    );
    assert_cli_success(&out_cleared, "upload-pack --namespace=''");
    let (cleared_lines, _) = parse_pkt_section(&out_cleared.stdout);
    let cleared_refs = parse_advertised_refs(&cleared_lines);
    assert!(
        cleared_refs.contains(&(
            main_oid,
            "refs/namespaces/team-a/refs/heads/main".to_string()
        )),
        "expected full namespaced ref when --namespace='' clears GIT_NAMESPACE: {cleared_refs:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_advertisement_empty_namespace() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();

    // Populate a DIFFERENT namespace so the repo is non-empty overall.
    let p = push_into_namespace(src.path(), &target_str, "other", &["main"]);
    assert_cli_success(&p, "push into other namespace");

    let out = run_libra_bytes_with_env(
        &["--namespace=empty-ns", "upload-pack", &target_str],
        root.path(),
        b"0000",
        &[],
    );
    assert_cli_success(&out, "upload-pack --namespace=empty-ns");
    let (lines, rest) = parse_pkt_section(&out.stdout);
    assert!(rest.is_empty());
    assert_eq!(
        lines.len(),
        1,
        "empty namespace must emit one capability line"
    );

    // Compare structural parity against Git's empty-namespace advertisement.
    let git_bare = root.path().join("git-empty.git");
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&git_bare)
            .status()
            .expect("git init")
            .success()
    );
    let mut git_child = Command::new("git")
        .args(["--namespace=empty-ns", "upload-pack"])
        .arg(&git_bare)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git upload-pack");
    {
        let mut pipe = git_child.stdin.take().expect("git stdin");
        let _ = pipe.write_all(b"0000");
    }
    let git_out = git_child.wait_with_output().expect("wait git upload-pack");
    assert!(git_out.status.success());
    let (git_lines, _) = parse_pkt_section(&git_out.stdout);

    let libra_refs = parse_advertised_refs(&lines);
    let git_refs = parse_advertised_refs(&git_lines);
    assert_eq!(
        libra_refs, git_refs,
        "empty namespace advertisement ref tuple must match Git's `0000... capabilities^{{}}`"
    );
    assert_eq!(
        libra_refs[0],
        ("0".repeat(40), "capabilities^{}".to_string())
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_fetch_pack_protocol() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();

    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();
    let p = push_into_namespace(src.path(), &target_str, "ns1", &["main"]);
    assert_cli_success(&p, "push into ns1");

    // Send a plain v0/v1 want + flush + done request (no sideband -> raw PACK).
    let mut req = Vec::new();
    req.extend_from_slice(&pkt_line(&format!("want {main_oid}\n")));
    req.extend_from_slice(b"0000");
    req.extend_from_slice(&pkt_line("done\n"));

    let out = run_libra_bytes_with_env(
        &["--namespace=ns1", "upload-pack", &target_str],
        root.path(),
        &req,
        &[],
    );
    assert_cli_success(&out, "upload-pack want/done exchange");

    // Strip advertisement section up to first flush.
    let (_ad_lines, after_ad) = parse_pkt_section(&out.stdout);
    // Next pkt-line must be `0008NAK\n`, followed by raw `PACK` bytes.
    assert!(
        after_ad.starts_with(b"0008NAK\nPACK"),
        "expected `0008NAK\\nPACK...`, got prefix {:?}",
        &after_ad[..after_ad.len().min(32)]
    );
    let pack_bytes = &after_ad[8..];

    // Pipe the returned pack directly into real `git index-pack --stdin`.
    let verify_repo = root.path().join("verify.git");
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&verify_repo)
            .status()
            .expect("git init verify.git")
            .success()
    );
    let mut idx_child = Command::new("git")
        .args(["index-pack", "--stdin"])
        .current_dir(&verify_repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git index-pack");
    {
        let mut pipe = idx_child.stdin.take().expect("index-pack stdin");
        pipe.write_all(pack_bytes).expect("write pack bytes");
    }
    let idx_out = idx_child.wait_with_output().expect("wait git index-pack");
    assert!(
        idx_out.status.success(),
        "git index-pack --stdin failed: {}",
        String::from_utf8_lossy(&idx_out.stderr)
    );

    // Confirm the commit object unpacked into Git's object database is valid!
    let cat = Command::new("git")
        .args(["cat-file", "-t", &main_oid])
        .current_dir(&verify_repo)
        .output()
        .expect("git cat-file -t");
    assert!(cat.status.success());
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "commit");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_advertisement_disconnect_read_only() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();
    let p = push_into_namespace(src.path(), &target_str, "ro", &["main"]);
    assert_cli_success(&p, "push into ro");

    let before_ls = run_libra_command(&["ls-remote", &target_str], root.path());
    assert_cli_success(&before_ls, "ls-remote before");

    // Immediate EOF after advertisement (0 stdin bytes).
    let out_eof = run_libra_bytes_with_env(
        &["--namespace=ro", "upload-pack", &target_str],
        root.path(),
        b"",
        &[],
    );
    assert_cli_success(&out_eof, "upload-pack immediate EOF");
    let (lines, rest) = parse_pkt_section(&out_eof.stdout);
    assert!(!lines.is_empty());
    assert!(rest.is_empty());

    // Empty flush-pkt after advertisement.
    let out_flush = run_libra_bytes_with_env(
        &["--namespace=ro", "upload-pack", &target_str],
        root.path(),
        b"0000",
        &[],
    );
    assert_cli_success(&out_flush, "upload-pack empty flush");

    let after_ls = run_libra_command(&["ls-remote", &target_str], root.path());
    assert_cli_success(&after_ls, "ls-remote after");
    assert_eq!(before_ls.stdout, after_ls.stdout);
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_reloads_refs_per_process() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();

    // First process: namespace `live` is empty.
    let out1 = run_libra_bytes_with_env(
        &["--namespace=live", "upload-pack", &target_str],
        root.path(),
        b"0000",
        &[],
    );
    assert_cli_success(&out1, "first upload-pack");
    let (lines1, _) = parse_pkt_section(&out1.stdout);
    assert_eq!(parse_advertised_refs(&lines1)[0].1, "capabilities^{}");

    // Write a new ref into namespace `live` after the first advertisement.
    let p = push_into_namespace(src.path(), &target_str, "live", &["main"]);
    assert_cli_success(&p, "push into live");
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();

    // Second process must reload refs and immediately advertise the new branch.
    let out2 = run_libra_bytes_with_env(
        &["--namespace=live", "upload-pack", &target_str],
        root.path(),
        b"0000",
        &[],
    );
    assert_cli_success(&out2, "second upload-pack");
    let (lines2, _) = parse_pkt_section(&out2.stdout);
    let refs2 = parse_advertised_refs(&lines2);
    assert!(
        refs2.contains(&(main_oid, "refs/heads/main".to_string())),
        "second process must see newly written ref: {refs2:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_rejects_malformed_request() {
    let root = tempdir().expect("tempdir");
    let src = create_committed_sqlite_repo_via_cli();
    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();
    let p = push_into_namespace(src.path(), &target_str, "ns", &["main"]);
    assert_cli_success(&p, "push into ns");

    // 1. Corrupt pkt-line length prefix.
    let out_bad_pkt = run_libra_bytes_with_env(
        &["--namespace=ns", "upload-pack", &target_str],
        root.path(),
        b"zzzzbad",
        &[],
    );
    assert_eq!(out_bad_pkt.status.code(), Some(128));
    let (_ad, after_ad) = parse_pkt_section(&out_bad_pkt.stdout);
    assert!(
        after_ad.is_empty(),
        "malformed request must not write non-protocol text to stdout: {:?}",
        String::from_utf8_lossy(after_ad)
    );

    // 2. Requesting an OID not advertised in this namespace.
    let fake_oid = "1".repeat(40);
    let mut bad_want = Vec::new();
    bad_want.extend_from_slice(&pkt_line(&format!("want {fake_oid}\n")));
    bad_want.extend_from_slice(b"0000");
    bad_want.extend_from_slice(&pkt_line("done\n"));
    let out_unadv = run_libra_bytes_with_env(
        &["--namespace=ns", "upload-pack", &target_str],
        root.path(),
        &bad_want,
        &[],
    );
    assert_eq!(out_unadv.status.code(), Some(128));
    let (_ad2, after_ad2) = parse_pkt_section(&out_unadv.stdout);
    assert!(
        after_ad2.is_empty(),
        "unadvertised want must not write non-protocol text to stdout"
    );
}

#[test]
fn upload_pack_command_doc_guard() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let user_en = root.join("docs/commands/upload-pack.md");
    let user_zh = root.join("docs/commands/zh-CN/upload-pack.md");
    let dev_cmd = root.join("docs/development/commands/upload-pack.md");
    let dev_internal = root.join("docs/development/internal/upload-pack.md");

    for path in [&user_en, &user_zh, &dev_cmd, &dev_internal] {
        assert!(path.exists(), "missing required doc {}", path.display());
    }

    let cmd_doc = fs::read_to_string(&dev_cmd).expect("read dev command doc");
    for needle in [
        "upload-pack",
        "--namespace",
        "namespace_reference",
        "side-band-64k",
    ] {
        assert!(
            cmd_doc.contains(needle),
            "{} missing required contract term '{needle}'",
            dev_cmd.display()
        );
    }

    let internal_doc = fs::read_to_string(&dev_internal).expect("read internal doc");
    for needle in ["capabilities^{}", "want", "encode_pack_stream", "只读"] {
        assert!(
            internal_doc.contains(needle),
            "{} missing required contract term '{needle}'",
            dev_internal.display()
        );
    }
}

#[test]
fn upload_pack_default_namespace_works_on_current_backend() {
    // Uses default backend (SQLite in default build, Redb under `--features storage-redb`).
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], &repo),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], &repo),
        "config user.email",
    );
    fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "hello.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init"], &repo),
        "commit",
    );
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    let repo_str = repo.to_string_lossy().to_string();
    let out = run_libra_bytes_with_env(&["upload-pack", &repo_str], root.path(), b"0000", &[]);
    assert_cli_success(&out, "upload-pack on default backend");
    let (lines, _) = parse_pkt_section(&out.stdout);
    let refs = parse_advertised_refs(&lines);
    assert!(
        refs.contains(&(head.clone(), "HEAD".to_string())),
        "expected HEAD in advertisement: {refs:?}"
    );
    assert!(
        refs.contains(&(head, "refs/heads/main".to_string())),
        "expected refs/heads/main in advertisement: {refs:?}"
    );
}

// ============================================================================
// I1048-07: `ext::` + `--namespace` roundtrip & TC-2198 verification
// ============================================================================

#[cfg(feature = "storage-sqlite")]
struct ExtNamespaceFixture {
    _root: tempfile::TempDir,
    pusher: PathBuf,
    #[cfg(unix)]
    pushee: PathBuf,
    main_oid: String,
    light_tag_oid: String,
    ann_tag_oid: String,
}

#[cfg(feature = "storage-sqlite")]
fn setup_ext_namespace_fixture() -> ExtNamespaceFixture {
    let root = tempdir().expect("tempdir");
    let pusher = root.path().join("pusher");
    let pushee = root.path().join("pushee");
    fs::create_dir_all(&pusher).unwrap();
    fs::create_dir_all(&pushee).unwrap();

    init_sqlite_repo_via_cli(&pusher);
    init_sqlite_repo_via_cli(&pushee);

    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], &pusher),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], &pusher),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "protocol.ext.allow", "always"], &pusher),
        "config protocol.ext.allow",
    );

    fs::write(pusher.join("file.txt"), "hello namespace\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file.txt"], &pusher), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], &pusher),
        "commit",
    );
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &pusher).stdout)
            .trim()
            .to_string();

    assert_cli_success(
        &run_libra_command(&["tag", "light-v1"], &pusher),
        "light tag",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "annotated v1", "ann-v1"], &pusher),
        "annotated tag",
    );
    let light_tag_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/tags/light-v1"], &pusher).stdout,
    )
    .trim()
    .to_string();
    let ann_tag_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/tags/ann-v1"], &pusher).stdout,
    )
    .trim()
    .to_string();

    let remote_url = ext_libra_url("--namespace=namespace", "../pushee");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "pushee-namespaced", &remote_url],
            &pusher,
        ),
        "remote add pushee-namespaced",
    );

    ExtNamespaceFixture {
        _root: root,
        pusher,
        #[cfg(unix)]
        pushee,
        main_oid,
        light_tag_oid,
        ann_tag_oid,
    }
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn push_issue1048_ext_namespace_branch() {
    let fx = setup_ext_namespace_fixture();
    let out = run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher);
    assert_cli_success(&out, "push main over ext:: with --namespace");

    let ls = run_libra_command(&["ls-remote", "../pushee"], &fx.pusher);
    assert_cli_success(&ls, "local ls-remote ../pushee");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    assert!(
        stdout.contains(&format!(
            "{}\trefs/namespaces/namespace/refs/heads/main",
            fx.main_oid
        )),
        "target must store refs/namespaces/namespace/refs/heads/main:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn push_issue1048_ext_namespace_tag() {
    let fx = setup_ext_namespace_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher),
        "push main",
    );
    let out = run_libra_command(&["push", "--tags", "pushee-namespaced"], &fx.pusher);
    assert_cli_success(&out, "push --tags over ext:: with --namespace");

    let ls = run_libra_command(&["ls-remote", "../pushee"], &fx.pusher);
    assert_cli_success(&ls, "local ls-remote ../pushee");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    assert!(
        stdout.contains(&format!(
            "{}\trefs/namespaces/namespace/refs/tags/light-v1",
            fx.light_tag_oid
        )),
        "missing namespaced lightweight tag:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "{}\trefs/namespaces/namespace/refs/tags/ann-v1",
            fx.ann_tag_oid
        )),
        "missing namespaced annotated tag:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn ls_remote_issue1048_ext_namespace_stripped() {
    let fx = setup_ext_namespace_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher),
        "push main",
    );

    let out = run_libra_command(&["ls-remote", "pushee-namespaced"], &fx.pusher);
    assert_cli_success(&out, "ls-remote pushee-namespaced");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        format!("{}\trefs/heads/main", fx.main_oid),
        "expected stripped refs/heads/main:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn ls_remote_issue1048_ext_namespace_env() {
    let fx = setup_ext_namespace_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher),
        "push main",
    );

    let flag_out = run_libra_command(&["ls-remote", "pushee-namespaced"], &fx.pusher);
    assert_cli_success(&flag_out, "ls-remote via --namespace=namespace");

    let env_url = ext_libra_url("", "../pushee");
    let env_out = run_libra_command_with_env(
        &["ls-remote", &env_url],
        &fx.pusher,
        &[("GIT_NAMESPACE", "namespace")],
    );
    assert_cli_success(&env_out, "ls-remote via GIT_NAMESPACE=namespace");
    assert_eq!(env_out.stdout, flag_out.stdout);
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn ls_remote_issue1048_ext_namespace_flag_overrides_env() {
    let fx = setup_ext_namespace_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher),
        "push main",
    );

    let out = run_libra_command_with_env(
        &["ls-remote", "pushee-namespaced"],
        &fx.pusher,
        &[("GIT_NAMESPACE", "garbage")],
    );
    assert_cli_success(&out, "ls-remote with --namespace overriding GIT_NAMESPACE");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), format!("{}\trefs/heads/main", fx.main_oid));
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn ls_remote_issue1048_ext_namespace_empty() {
    let fx = setup_ext_namespace_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher),
        "push main",
    );

    let missing_url = ext_libra_url("--namespace=missing", "../pushee");
    let out = run_libra_command(&["ls-remote", &missing_url], &fx.pusher);
    assert_cli_success(&out, "ls-remote with --namespace=missing");
    assert!(
        out.stdout.is_empty(),
        "empty namespace ls-remote must produce empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn ls_remote_issue1048_ext_roundtrip_no_namespace_full_namespaced_refs() {
    let fx = setup_ext_namespace_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "pushee-namespaced", "main"], &fx.pusher),
        "push main",
    );
    assert_cli_success(
        &run_libra_command(&["push", "--tags", "pushee-namespaced"], &fx.pusher),
        "push --tags",
    );

    let out = run_libra_command(&["ls-remote", "../pushee"], &fx.pusher);
    assert_cli_success(&out, "unnamespaced local ls-remote ../pushee");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "{}\trefs/namespaces/namespace/refs/heads/main",
            fx.main_oid
        )),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "{}\trefs/namespaces/namespace/refs/tags/light-v1",
            fx.light_tag_oid
        )),
        "stdout={stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "{}\trefs/namespaces/namespace/refs/tags/ann-v1",
            fx.ann_tag_oid
        )),
        "stdout={stdout}"
    );
}

/// End-to-end reproduction of TC-2198 (`t/t5509-fetch-push-namespaces.sh` #2)
/// on the Libra track: puts a `git` proxy script on `PATH` forwarding all args
/// to the compiled `libra` binary, configures the literal TC-2198 remote URL
/// `ext::git --namespace=namespace %s ../pushee`, runs push, `push --tags`,
/// `ls-remote` (flag, `GIT_NAMESPACE`, override, missing), `fetch` via `ext::`,
/// and unnamespaced `ls-remote ../pushee`.
#[cfg(all(unix, feature = "storage-sqlite"))]
#[test]
fn tc2198_t5509_libra_ext_namespace_push_tags_and_ls_remote_end_to_end() {
    use std::os::unix::fs::PermissionsExt;

    let fx = setup_ext_namespace_fixture();
    let proxy_dir = fx._root.path().join("bin");
    fs::create_dir_all(&proxy_dir).unwrap();
    let git_proxy = proxy_dir.join("git");
    let libra_bin = env!("CARGO_BIN_EXE_libra");
    fs::write(
        &git_proxy,
        format!("#!/bin/sh\nexec \"{libra_bin}\" \"$@\"\n"),
    )
    .unwrap();
    fs::set_permissions(&git_proxy, fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!(
        "{}:{}",
        proxy_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // Literal TC-2198 remote URL using `git` resolved via proxy PATH -> libra.
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "tc2198",
                "ext::git --namespace=namespace %s ../pushee",
            ],
            &fx.pusher,
        ),
        "remote add tc2198",
    );

    // 1. Push branch & tags through `ext::git --namespace=namespace %s ../pushee`.
    let push_main = run_libra_command_with_env(
        &["push", "tc2198", "main"],
        &fx.pusher,
        &[("PATH", &path_env)],
    );
    assert_cli_success(&push_main, "tc2198 push main");

    let push_tags = run_libra_command_with_env(
        &["push", "--tags", "tc2198"],
        &fx.pusher,
        &[("PATH", &path_env)],
    );
    assert_cli_success(&push_tags, "tc2198 push --tags");

    // 2. ls-remote via `ext::git --namespace=namespace %s ../pushee` strips prefix.
    let ls_ns =
        run_libra_command_with_env(&["ls-remote", "tc2198"], &fx.pusher, &[("PATH", &path_env)]);
    assert_cli_success(&ls_ns, "tc2198 ls-remote");
    let ls_ns_out = String::from_utf8_lossy(&ls_ns.stdout);
    assert!(ls_ns_out.contains(&format!("{}\trefs/heads/main", fx.main_oid)));
    assert!(ls_ns_out.contains(&format!("{}\trefs/tags/light-v1", fx.light_tag_oid)));
    assert!(ls_ns_out.contains(&format!("{}\trefs/tags/ann-v1", fx.ann_tag_oid)));
    assert!(!ls_ns_out.contains("refs/namespaces/"));

    // 3. Unnamespaced local ls-remote shows full `refs/namespaces/namespace/...`.
    let ls_un = run_libra_command(&["ls-remote", "../pushee"], &fx.pusher);
    assert_cli_success(&ls_un, "tc2198 unnamespaced ls-remote");
    let ls_un_out = String::from_utf8_lossy(&ls_un.stdout);
    assert!(ls_un_out.contains(&format!(
        "{}\trefs/namespaces/namespace/refs/heads/main",
        fx.main_oid
    )));
    assert!(ls_un_out.contains(&format!(
        "{}\trefs/namespaces/namespace/refs/tags/light-v1",
        fx.light_tag_oid
    )));
    assert!(ls_un_out.contains(&format!(
        "{}\trefs/namespaces/namespace/refs/tags/ann-v1",
        fx.ann_tag_oid
    )));

    // 4. Fresh puller fetches from `ext::git --namespace=namespace %s ../pushee` via Libra upload-pack.
    let puller = fx._root.path().join("puller");
    fs::create_dir_all(&puller).unwrap();
    init_sqlite_repo_via_cli(&puller);
    assert_cli_success(
        &run_libra_command(&["config", "protocol.ext.allow", "always"], &puller),
        "puller protocol.ext.allow",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                "ext::git --namespace=namespace %s ../pushee",
            ],
            &puller,
        ),
        "puller remote add",
    );
    let fetch = run_libra_command_with_env(&["fetch", "origin"], &puller, &[("PATH", &path_env)]);
    assert_cli_success(&fetch, "tc2198 fetch via Libra upload-pack");
    let fetched_main = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &puller).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(fetched_main, fx.main_oid);
    assert!(fx.pushee.exists(), "pushee repo preserved");
}

/// Parse sequential pkt-lines from `bytes` until raw `PACK` header starts (or EOF).
#[cfg(feature = "storage-sqlite")]
fn parse_pkt_lines_before_pack(bytes: &[u8]) -> (Vec<String>, &[u8]) {
    let mut pos = 0usize;
    let mut lines = Vec::new();
    while pos + 4 <= bytes.len() {
        if &bytes[pos..pos + 4] == b"PACK" {
            return (lines, &bytes[pos..]);
        }
        let len_hex = std::str::from_utf8(&bytes[pos..pos + 4]).expect("pkt len hex");
        let len = usize::from_str_radix(len_hex, 16).expect("valid pkt len");
        pos += 4;
        if len == 0 {
            continue;
        }
        assert!(len >= 4 && pos + (len - 4) <= bytes.len(), "truncated pkt");
        let payload = &bytes[pos..pos + (len - 4)];
        pos += len - 4;
        lines.push(String::from_utf8_lossy(payload).to_string());
    }
    (lines, &bytes[pos..])
}

/// Unpack raw pack bytes into a fresh bare Git repository via `git index-pack --stdin`.
#[cfg(feature = "storage-sqlite")]
fn unpack_into_bare_git_repo(parent: &Path, name: &str, pack_bytes: &[u8]) -> PathBuf {
    let verify_repo = parent.join(name);
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&verify_repo)
            .status()
            .expect("git init bare")
            .success()
    );
    let mut idx_child = Command::new("git")
        .args(["index-pack", "--stdin"])
        .current_dir(&verify_repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git index-pack");
    {
        let mut pipe = idx_child.stdin.take().expect("index-pack stdin");
        pipe.write_all(pack_bytes).expect("write pack bytes");
    }
    let idx_out = idx_child.wait_with_output().expect("wait git index-pack");
    assert!(
        idx_out.status.success(),
        "git index-pack --stdin failed: {}",
        String::from_utf8_lossy(&idx_out.stderr)
    );
    verify_repo
}

#[cfg(feature = "storage-sqlite")]
fn write_annotated_tag_object(
    repo: &Path,
    target_oid_hex: &str,
    target_type: git_internal::internal::object::types::ObjectType,
    tag_name: &str,
) -> String {
    use git_internal::{
        hash::HashKind,
        internal::object::{
            ObjectTrait,
            signature::{Signature, SignatureType},
            tag::Tag,
            types::ObjectType,
        },
    };
    git_internal::hash::set_hash_kind(HashKind::Sha1);
    let target_oid =
        libra::internal::object_format::parse_hex_for_kind(HashKind::Sha1, target_oid_hex)
            .expect("valid target oid");
    let tag = Tag::new(
        target_oid,
        target_type,
        tag_name.to_string(),
        Signature {
            signature_type: SignatureType::Tagger,
            name: "Tester".to_string(),
            email: "tester@example.com".to_string(),
            timestamp: 1_700_000_000,
            timezone: "+0000".to_string(),
        },
        format!("nested tag {tag_name}\n"),
    );
    let data = tag.to_data().expect("tag to_data");
    let storage =
        libra::utils::client_storage::ClientStorage::try_init_local(repo.join(".libra/objects"))
            .expect("open local objects");
    storage
        .put(&tag.id, &data, ObjectType::Tag)
        .expect("put tag object");
    tag.id.to_string()
}

#[cfg(feature = "storage-sqlite")]
fn insert_sqlite_tag_ref(repo: &Path, tag_name: &str, target_oid_hex: &str) {
    use sea_orm::{ActiveModelTrait, Set};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let db_path = repo.join(".libra/libra.db");
        let conn = libra::internal::db::get_db_conn_instance_for_path(&db_path)
            .await
            .expect("open sqlite db");
        let active = libra::internal::model::reference::ActiveModel {
            name: Set(Some(tag_name.to_string())),
            kind: Set(libra::internal::model::reference::ConfigKind::Tag),
            commit: Set(Some(target_oid_hex.to_string())),
            remote: Set(None),
            worktree_id: Set(None),
            ..Default::default()
        };
        active.insert(&conn).await.expect("insert tag ref");
    });
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_namespaced_have_does_not_leak_other_namespace_objects() {
    let root = tempdir().expect("tempdir");

    // Source A: commit a1 -> commit a2 (pushed to `team-a`), then child commit b_child
    // on top of a2 (pushed ONLY to `team-b`).
    let src_a = create_committed_sqlite_repo_via_cli();
    let a1_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src_a.path()).stdout)
            .trim()
            .to_string();

    fs::write(src_a.path().join("a2.txt"), "team-a commit 2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a2.txt"], src_a.path()),
        "add a2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "a2"], src_a.path()),
        "commit a2",
    );
    let a2_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src_a.path()).stdout)
            .trim()
            .to_string();

    let target = new_empty_sqlite_target_dir(root.path(), "pushee");
    let target_str = target.to_string_lossy().to_string();
    assert_cli_success(
        &push_into_namespace(src_a.path(), &target_str, "team-a", &["main"]),
        "push a2 into team-a",
    );

    fs::write(src_a.path().join("b_child.txt"), "team-b secret child\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b_child.txt"], src_a.path()),
        "add b_child",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "b_child"], src_a.path()),
        "commit b_child",
    );
    let b_child_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src_a.path()).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &push_into_namespace(src_a.path(), &target_str, "team-b", &["main"]),
        "push b_child into team-b",
    );

    // Source C: completely independent commit pushed ONLY to `team-c`.
    let src_c = create_committed_sqlite_repo_via_cli();
    fs::write(src_c.path().join("secret_c.txt"), "team-c secret\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "secret_c.txt"], src_c.path()),
        "add secret_c",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1"], src_c.path()),
        "commit c1",
    );
    let c_unrelated_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src_c.path()).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &push_into_namespace(src_c.path(), &target_str, "team-c", &["main"]),
        "push c1 into team-c",
    );

    // 1. multi_ack_detailed in `team-a`:
    //    Round 1 probes `c_unrelated_oid` and `b_child_oid` (both exist in shared store,
    //    neither reachable from `team-a`) -> MUST receive only NAK (no ACK!).
    //    Round 2 sends `a1_oid` (reachable from `team-a`) -> MUST receive ACK common.
    let mut req_multi = Vec::new();
    req_multi.extend_from_slice(&pkt_line(&format!("want {a2_oid} multi_ack_detailed\n")));
    req_multi.extend_from_slice(b"0000");
    req_multi.extend_from_slice(&pkt_line(&format!("have {c_unrelated_oid}\n")));
    req_multi.extend_from_slice(&pkt_line(&format!("have {b_child_oid}\n")));
    req_multi.extend_from_slice(b"0000");
    req_multi.extend_from_slice(&pkt_line(&format!("have {a1_oid}\n")));
    req_multi.extend_from_slice(b"0000");
    req_multi.extend_from_slice(&pkt_line("done\n"));

    let out_multi = run_libra_bytes_with_env(
        &["--namespace=team-a", "upload-pack", &target_str],
        root.path(),
        &req_multi,
        &[],
    );
    assert_cli_success(&out_multi, "namespaced upload-pack multi_ack_detailed");
    let (_ad, after_ad) = parse_pkt_section(&out_multi.stdout);
    let (neg_lines, pack_bytes) = parse_pkt_lines_before_pack(after_ad);
    assert!(
        pack_bytes.starts_with(b"PACK"),
        "expected PACK stream after negotiation"
    );
    assert_eq!(
        neg_lines,
        vec![
            "NAK\n".to_string(),
            format!("ACK {a1_oid} common\n"),
            "NAK\n".to_string(),
            "NAK\n".to_string(),
        ],
        "namespaced upload-pack must not ACK cross-namespace OIDs while ACKing in-namespace haves: {neg_lines:?}"
    );

    // 2. Plain mode in `team-a` with `have b_child_oid` (descendant of a2 in `team-b`):
    //    Must emit NAK (not ACK) AND must NOT exclude a2 from the pack!
    let mut req_plain = Vec::new();
    req_plain.extend_from_slice(&pkt_line(&format!("want {a2_oid}\n")));
    req_plain.extend_from_slice(b"0000");
    req_plain.extend_from_slice(&pkt_line(&format!("have {b_child_oid}\n")));
    req_plain.extend_from_slice(&pkt_line("done\n"));

    let out_plain = run_libra_bytes_with_env(
        &["--namespace=team-a", "upload-pack", &target_str],
        root.path(),
        &req_plain,
        &[],
    );
    assert_cli_success(
        &out_plain,
        "namespaced upload-pack plain with other-ns have",
    );
    let (_ad2, after_ad2) = parse_pkt_section(&out_plain.stdout);
    assert!(
        after_ad2.starts_with(b"0008NAK\nPACK"),
        "other-namespace have must emit NAK (not ACK), got prefix {:?}",
        String::from_utf8_lossy(&after_ad2[..after_ad2.len().min(64)])
    );
    let verify_repo = unpack_into_bare_git_repo(root.path(), "verify-ns-pack.git", &after_ad2[8..]);
    let cat_a2 = Command::new("git")
        .args(["cat-file", "-t", &a2_oid])
        .current_dir(&verify_repo)
        .output()
        .expect("git cat-file a2");
    assert!(
        cat_a2.status.success() && String::from_utf8_lossy(&cat_a2.stdout).trim() == "commit",
        "other-namespace descendant have must not exclude team-a commit a2 from pack"
    );

    // 3. Unnamespaced upload-pack preserves normal global `have` ACK behavior.
    let mut req_unnamespaced = Vec::new();
    req_unnamespaced.extend_from_slice(&pkt_line(&format!("want {a2_oid} multi_ack_detailed\n")));
    req_unnamespaced.extend_from_slice(b"0000");
    req_unnamespaced.extend_from_slice(&pkt_line(&format!("have {c_unrelated_oid}\n")));
    req_unnamespaced.extend_from_slice(b"0000");
    req_unnamespaced.extend_from_slice(&pkt_line("done\n"));

    let out_un = run_libra_bytes_with_env(
        &["upload-pack", &target_str],
        root.path(),
        &req_unnamespaced,
        &[],
    );
    assert_cli_success(&out_un, "unnamespaced upload-pack multi_ack_detailed");
    let (_ad3, after_ad3) = parse_pkt_section(&out_un.stdout);
    let (un_neg_lines, _) = parse_pkt_lines_before_pack(after_ad3);
    assert!(
        un_neg_lines.contains(&format!("ACK {c_unrelated_oid} common\n")),
        "unnamespaced upload-pack should preserve normal ACK behavior: {un_neg_lines:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_include_tag_sends_full_nested_tag_chain() {
    use git_internal::internal::object::types::ObjectType;

    let root = tempdir().expect("tempdir");
    let repo = create_committed_sqlite_repo_via_cli();
    let commit_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();

    // Build nested annotated tag chain: outer -> inner -> commit.
    // Register ONLY `refs/tags/outer-nested` so `inner` has no ref of its own.
    let inner_oid =
        write_annotated_tag_object(repo.path(), &commit_oid, ObjectType::Commit, "inner");
    let outer_oid = write_annotated_tag_object(repo.path(), &inner_oid, ObjectType::Tag, "outer");
    insert_sqlite_tag_ref(repo.path(), "outer-nested", &outer_oid);

    let repo_str = repo.path().to_string_lossy().to_string();
    let mut req = Vec::new();
    req.extend_from_slice(&pkt_line(&format!("want {commit_oid} include-tag\n")));
    req.extend_from_slice(b"0000");
    req.extend_from_slice(&pkt_line("done\n"));

    let out = run_libra_bytes_with_env(&["upload-pack", &repo_str], root.path(), &req, &[]);
    assert_cli_success(&out, "upload-pack include-tag nested tag");

    let (ad_lines, after_ad) = parse_pkt_section(&out.stdout);
    let ad_refs = parse_advertised_refs(&ad_lines);
    assert!(
        ad_refs.contains(&(outer_oid.clone(), "refs/tags/outer-nested".to_string())),
        "expected outer tag advertised: {ad_refs:?}"
    );
    assert!(
        ad_refs.contains(&(commit_oid.clone(), "refs/tags/outer-nested^{}".to_string())),
        "expected peeled commit advertised: {ad_refs:?}"
    );

    assert!(
        after_ad.starts_with(b"0008NAK\nPACK"),
        "expected NAK + PACK, got {:?}",
        String::from_utf8_lossy(&after_ad[..after_ad.len().min(32)])
    );
    let verify_repo =
        unpack_into_bare_git_repo(root.path(), "verify-nested-tags.git", &after_ad[8..]);

    for (oid, expected_type) in [
        (&outer_oid, "tag"),
        (&inner_oid, "tag"),
        (&commit_oid, "commit"),
    ] {
        let cat = Command::new("git")
            .args(["cat-file", "-t", oid])
            .current_dir(&verify_repo)
            .output()
            .expect("git cat-file -t");
        assert!(
            cat.status.success(),
            "missing expected object {oid} ({expected_type}) in pack: {}",
            String::from_utf8_lossy(&cat.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), expected_type);
    }

    let fsck = Command::new("git")
        .args(["fsck", "--strict"])
        .current_dir(&verify_repo)
        .output()
        .expect("git fsck --strict");
    assert!(
        fsck.status.success(),
        "git fsck --strict failed on nested include-tag pack:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_issue1048_deep_tag_chain_fails_closed() {
    use git_internal::internal::object::types::ObjectType;

    let root = tempdir().expect("tempdir");
    let repo = create_committed_sqlite_repo_via_cli();
    let commit_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();

    // Build a 32-level nested annotated tag chain: t32 -> t31 -> ... -> t1 -> commit.
    let mut current_oid = commit_oid;
    let mut current_type = ObjectType::Commit;
    for depth in 1..=32 {
        current_oid = write_annotated_tag_object(
            repo.path(),
            &current_oid,
            current_type,
            &format!("deep-{depth}"),
        );
        current_type = ObjectType::Tag;
    }
    insert_sqlite_tag_ref(repo.path(), "deep-32", &current_oid);

    let repo_str = repo.path().to_string_lossy().to_string();
    let mut req = Vec::new();
    req.extend_from_slice(&pkt_line(&format!("want {current_oid}\n")));
    req.extend_from_slice(b"0000");
    req.extend_from_slice(&pkt_line("done\n"));

    let out = run_libra_bytes_with_env(&["upload-pack", &repo_str], root.path(), &req, &[]);
    assert_eq!(
        out.status.code(),
        Some(128),
        "32-level tag chain must fail closed with exit 128, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exceeded maximum peel depth"),
        "expected clear tag depth error on stderr, got: {stderr}"
    );
    assert!(
        !out.stdout.windows(4).any(|w| w == b"PACK"),
        "deep tag chain failure must not emit an incomplete pack"
    );
}

fn inspect_pack_objects_via_git(root: &Path, pack_bytes: &[u8]) -> Vec<(String, String)> {
    let bare = root.join(format!(
        "verify-pack-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&bare)
            .status()
            .expect("git init bare")
            .success()
    );
    let mut idx_child = Command::new("git")
        .args(["index-pack", "--stdin"])
        .current_dir(&bare)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git index-pack");
    {
        let mut pipe = idx_child.stdin.take().expect("index-pack stdin");
        pipe.write_all(pack_bytes).expect("write pack bytes");
    }
    let idx = idx_child.wait_with_output().expect("wait git index-pack");
    assert!(
        idx.status.success(),
        "git index-pack --stdin failed: stdout={} stderr={}",
        String::from_utf8_lossy(&idx.stdout),
        String::from_utf8_lossy(&idx.stderr)
    );
    let idx_path = fs::read_dir(bare.join("objects/pack"))
        .expect("read pack dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("idx"))
        .expect("generated pack .idx");
    let verified = Command::new("git")
        .args(["verify-pack", "-v"])
        .arg(&idx_path)
        .current_dir(&bare)
        .output()
        .expect("git verify-pack");
    assert!(
        verified.status.success(),
        "git verify-pack failed: stderr={}",
        String::from_utf8_lossy(&verified.stderr)
    );
    String::from_utf8_lossy(&verified.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let oid = parts.next()?;
            let kind = parts.next()?;
            if oid.len() == 40 && matches!(kind, "commit" | "tree" | "blob" | "tag") {
                Some((oid.to_string(), kind.to_string()))
            } else {
                None
            }
        })
        .collect()
}

fn verify_upload_pack_filter_policy(env: &[(&str, &str)]) {
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &repo, env),
        "init repo",
    );
    for (k, v) in [
        ("user.name", "Filter Test"),
        ("user.email", "filter@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &repo, env),
            k,
        );
    }
    fs::create_dir_all(repo.join("sub")).expect("mkdir sub");
    fs::write(repo.join("root.txt"), "root-file-data\n").expect("write root.txt");
    fs::write(repo.join("sub/nested.txt"), "nested-file-data\n").expect("write nested.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "root.txt", "sub/nested.txt"], &repo, env),
        "add files",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "initial", "--no-verify"], &repo, env),
        "commit initial",
    );

    let rev_parse = |spec: &str| -> String {
        let out = run_libra_command_with_env(&["rev-parse", spec], &repo, env);
        assert_cli_success(&out, spec);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let head_oid = rev_parse("HEAD");
    let root_blob_oid = rev_parse("HEAD:root.txt");
    let nested_blob_oid = rev_parse("HEAD:sub/nested.txt");
    let repo_str = repo.to_string_lossy().to_string();

    let build_req = |caps: &str, filters: &[&str]| -> Vec<u8> {
        let mut req = Vec::new();
        req.extend_from_slice(&pkt_line(&format!("want {head_oid} {caps}\n")));
        for spec in filters {
            req.extend_from_slice(&pkt_line(&format!("filter {spec}\n")));
        }
        req.extend_from_slice(b"0000");
        req.extend_from_slice(&pkt_line("done\n"));
        req
    };

    // 1. Default unconfigured: `filter` is NOT advertised and requests using `filter` fail closed.
    let adv_default =
        run_libra_bytes_with_env(&["upload-pack", &repo_str], root.path(), b"0000", env);
    assert_cli_success(&adv_default, "upload-pack adv default");
    let (lines_default, _) = parse_pkt_section(&adv_default.stdout);
    assert!(
        !lines_default[0]
            .split(['\0', ' ', '\n'])
            .any(|c| c == "filter"),
        "filter capability must NOT be advertised when uploadpack.allowfilter is unset: {:?}",
        lines_default[0]
    );

    let err_default = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["blob:none"]),
        env,
    );
    assert_eq!(err_default.status.code(), Some(128));

    // 2. Enable `uploadpack.allowfilter = true`: `filter` IS advertised.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "uploadpack.allowfilter", "true"],
            &repo,
            env,
        ),
        "enable allowfilter",
    );
    let adv_enabled =
        run_libra_bytes_with_env(&["upload-pack", &repo_str], root.path(), b"0000", env);
    assert_cli_success(&adv_enabled, "upload-pack adv enabled");
    let (lines_enabled, _) = parse_pkt_section(&adv_enabled.stdout);
    assert!(
        lines_enabled[0]
            .split(['\0', ' ', '\n'])
            .any(|c| c == "filter"),
        "expected `filter` capability when uploadpack.allowfilter=true: {:?}",
        lines_enabled[0]
    );

    // 3. `uploadpackfilter.allow = false` with `uploadpackfilter.blob:none.allow = true`.
    for (k, v) in [
        ("uploadpackfilter.allow", "false"),
        ("uploadpackfilter.blob:none.allow", "true"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &repo, env),
            k,
        );
    }

    let ok_blob_none = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["blob:none"]),
        env,
    );
    assert_cli_success(&ok_blob_none, "blob:none allowed");
    let (_, after_ad) = parse_pkt_section(&ok_blob_none.stdout);
    let nak_prefix = pkt_line("NAK\n");
    assert!(
        after_ad.starts_with(&nak_prefix),
        "expected NAK before pack"
    );
    let objs_blob_none = inspect_pack_objects_via_git(root.path(), &after_ad[nak_prefix.len()..]);
    assert!(
        objs_blob_none.iter().any(|(oid, _)| oid == &head_oid),
        "commit must be in pack"
    );
    assert!(
        !objs_blob_none.iter().any(|(_, kind)| kind == "blob"),
        "blob:none must exclude all blobs, got {objs_blob_none:?}"
    );

    let err_blob_limit = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["blob:limit=100"]),
        env,
    );
    assert_eq!(err_blob_limit.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&err_blob_limit.stderr).contains("not allowed"));

    // 4. `uploadpackfilter.allow = true` + `uploadpackfilter.tree.maxDepth = 1` + `combine` tests.
    for (k, v) in [
        ("uploadpackfilter.allow", "true"),
        ("uploadpackfilter.tree.maxDepth", "1"),
        ("uploadpackfilter.combine.allow", "true"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &repo, env),
            k,
        );
    }

    let ok_tree1 = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["tree:1"]),
        env,
    );
    assert_cli_success(&ok_tree1, "tree:1 allowed within maxDepth 1");
    let (_, after_tree1) = parse_pkt_section(&ok_tree1.stdout);
    let objs_tree1 = inspect_pack_objects_via_git(root.path(), &after_tree1[nak_prefix.len()..]);
    let tree_count = objs_tree1.iter().filter(|(_, kind)| kind == "tree").count();
    assert_eq!(tree_count, 1, "tree:1 keeps only root tree: {objs_tree1:?}");
    assert!(
        !objs_tree1
            .iter()
            .any(|(oid, _)| oid == &root_blob_oid || oid == &nested_blob_oid),
        "tree:1 must omit blobs"
    );

    let err_tree2 = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["tree:2"]),
        env,
    );
    assert_eq!(err_tree2.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&err_tree2.stderr).contains("exceeds maxDepth 1"));

    let err_combine_tree2 = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["combine:blob:none+tree:2"]),
        env,
    );
    assert_eq!(err_combine_tree2.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&err_combine_tree2.stderr).contains("exceeds maxDepth 1"));

    let ok_combine_tree1 = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["combine:blob:none+tree:1"]),
        env,
    );
    assert_cli_success(&ok_combine_tree1, "combine:blob:none+tree:1 allowed");

    // 5. `uploadpackfilter.combine.allow = false` rejects combine even when components are allowed.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "uploadpackfilter.combine.allow", "false"],
            &repo,
            env,
        ),
        "disable combine",
    );
    let err_combine_disabled = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["combine:blob:none+tree:1"]),
        env,
    );
    assert_eq!(err_combine_disabled.status.code(), Some(128));

    // 6. Multiple filter lines in one negotiation are rejected cleanly.
    let err_multi = run_libra_bytes_with_env(
        &["upload-pack", &repo_str],
        root.path(),
        &build_req("ofs-delta filter", &["blob:none", "tree:1"]),
        env,
    );
    assert_eq!(err_multi.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&err_multi.stderr).contains("multiple filter-specs"),
        "stderr={}",
        String::from_utf8_lossy(&err_multi.stderr)
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn upload_pack_filter_policy_sqlite() {
    verify_upload_pack_filter_policy(&[("LIBRA_STORAGE_BACKEND", "sqlite")]);
}

#[cfg(feature = "storage-redb")]
#[test]
fn upload_pack_filter_policy_redb() {
    verify_upload_pack_filter_policy(&[("LIBRA_STORAGE_BACKEND", "redb")]);
}
