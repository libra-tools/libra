//! Integration tests for hidden `receive-pack --namespace` plumbing (Issue #1048,
//! `I1048-06`).
//!
//! Uses `init_sqlite_repo_via_cli` / `create_committed_sqlite_repo_via_cli` so
//! SQLite-backed `namespace_reference` tests pass under both default SQLite and
//! `--features storage-redb`.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use bytes::BytesMut;
use libra::git_protocol::{add_pkt_line_string, read_pkt_line};
#[cfg(feature = "storage-sqlite")]
use libra::internal::{
    db::get_db_conn_instance_for_path,
    protocol::namespace::{
        cas_update_namespace_ref_with_conn, get_namespace_ref_with_conn, parse_namespace,
    },
};
use tempfile::TempDir;

use super::{
    assert_cli_success, create_committed_repo_via_cli, init_repo_via_cli, run_libra_command,
};
#[cfg(feature = "storage-sqlite")]
use super::{create_committed_sqlite_repo_via_cli, init_sqlite_repo_via_cli};

fn run_libra_with_stdin_bytes(cwd: &Path, args: &[&str], stdin_bytes: &[u8]) -> Output {
    let home = cwd.join(".libra-receive-pack-test-home");
    fs::create_dir_all(&home).expect("create isolated home");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command.args(args).current_dir(cwd).env_clear();
    super::apply_windows_runtime_env(&mut command);
    let mut child = command
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system-config.db"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra binary");
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(stdin_bytes).expect("write stdin bytes");
    }
    child.wait_with_output().expect("wait for libra child")
}

fn zero_sha1() -> String {
    "0".repeat(40)
}

fn build_pack_for_commits(source_repo: &Path, oids: &[&str]) -> Vec<u8> {
    let input = format!("{}\n", oids.join("\n"));
    let rev_list = run_libra_command(&["rev-list", "--objects", oids[0]], source_repo);
    assert_cli_success(&rev_list, "rev-list --objects");
    let mut object_input = String::from_utf8_lossy(&rev_list.stdout).into_owned();
    if object_input.trim().is_empty() {
        object_input = input;
    } else {
        for oid in oids {
            if !object_input.contains(oid) {
                object_input.push_str(oid);
                object_input.push('\n');
            }
        }
    }
    let packed = run_libra_with_stdin_bytes(
        source_repo,
        &["pack-objects", "--stdout"],
        object_input.as_bytes(),
    );
    assert_cli_success(&packed, "pack-objects --stdout");
    packed.stdout
}

fn decode_pkt_lines(raw: &[u8]) -> Vec<Vec<Vec<u8>>> {
    let mut buf = bytes::Bytes::copy_from_slice(raw);
    let mut sections = Vec::new();
    let mut current = Vec::new();
    while !buf.is_empty() {
        let (len, payload) = read_pkt_line(&mut buf).expect("valid pkt-line framing");
        if len == 0 {
            sections.push(std::mem::take(&mut current));
        } else {
            current.push(payload.to_vec());
        }
    }
    if !current.is_empty() {
        sections.push(current);
    }
    sections
}

#[cfg(feature = "storage-sqlite")]
fn make_second_commit(repo: &Path) -> String {
    fs::write(repo.join("second.txt"), "second commit payload\n").expect("write second.txt");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo),
        "add second.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second"], repo),
        "commit second",
    );
    String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string()
}

#[cfg(feature = "storage-sqlite")]
fn new_empty_sqlite_target() -> TempDir {
    let dir = tempfile::tempdir().expect("create target tempdir");
    init_sqlite_repo_via_cli(dir.path());
    dir
}

fn build_receive_pack_request(commands: &[(&str, &str, &str)], caps: &str, pack: &[u8]) -> Vec<u8> {
    let mut req = BytesMut::new();
    for (idx, (old, new, refname)) in commands.iter().enumerate() {
        if idx == 0 {
            add_pkt_line_string(&mut req, format!("{old} {new} {refname}\0{caps}\n"));
        } else {
            add_pkt_line_string(&mut req, format!("{old} {new} {refname}\n"));
        }
    }
    req.extend_from_slice(b"0000");
    req.extend_from_slice(pack);
    req.to_vec()
}

#[test]
fn receive_pack_hidden_command_registered() {
    let cwd = tempfile::tempdir().expect("create tempdir");
    let help = run_libra_command(&["--help"], cwd.path());
    assert_cli_success(&help, "libra --help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        !help_text.contains("receive-pack"),
        "user-facing `libra --help` must not list hidden plumbing command receive-pack:\n{help_text}"
    );

    let sub_help = run_libra_command(&["receive-pack", "--help"], cwd.path());
    assert_cli_success(&sub_help, "libra receive-pack --help");
    let sub_text = String::from_utf8_lossy(&sub_help.stdout);
    assert!(
        sub_text.contains("DIRECTORY"),
        "receive-pack --help must describe DIRECTORY argument:\n{sub_text}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn receive_pack_namespace_advertisement() {
    let src = create_committed_sqlite_repo_via_cli();
    let oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();

    let target = new_empty_sqlite_target();
    let db_path = target.path().join(".libra").join("libra.db");
    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("open target sqlite db");
    let ns_alpha = parse_namespace("alpha").unwrap().unwrap();
    let ns_other = parse_namespace("other").unwrap().unwrap();
    cas_update_namespace_ref_with_conn(&conn, &ns_alpha, "refs/heads/main", None, Some(&oid))
        .await
        .expect("seed alpha main");
    cas_update_namespace_ref_with_conn(&conn, &ns_alpha, "refs/tags/v1", None, Some(&oid))
        .await
        .expect("seed alpha v1");
    cas_update_namespace_ref_with_conn(&conn, &ns_other, "refs/heads/secret", None, Some(&oid))
        .await
        .expect("seed other secret");
    drop(conn);

    // Discovery-only EOF: must advertise unprefixed refs for `alpha` only and
    // omit `atomic`.
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &[
            "--namespace=alpha",
            "receive-pack",
            target.path().to_str().unwrap(),
        ],
        b"",
    );
    assert_cli_success(&out, "receive-pack advertisement");
    let sections = decode_pkt_lines(&out.stdout);
    assert_eq!(
        sections.len(),
        1,
        "advertisement must end with one flush-pkt"
    );
    let lines: Vec<String> = sections[0]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "expected 2 refs in alpha namespace: {lines:?}"
    );
    assert!(
        lines[0].starts_with(&format!("{oid} refs/heads/main\0")),
        "first advertised line must strip namespace prefix: {:?}",
        lines[0]
    );
    assert!(
        !lines[0].contains("refs/namespaces/"),
        "advertisement must not expose namespace prefix: {:?}",
        lines[0]
    );
    assert!(
        !lines[0].contains("atomic"),
        "receive-pack must not advertise atomic: {:?}",
        lines[0]
    );
    assert_eq!(lines[1], format!("{oid} refs/tags/v1\n"));
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn receive_pack_branch_update_report_status() {
    let src = create_committed_sqlite_repo_via_cli();
    let oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();
    let pack = build_pack_for_commits(src.path(), &[&oid]);

    let target = new_empty_sqlite_target();
    let req = build_receive_pack_request(
        &[(&zero_sha1(), &oid, "refs/heads/main")],
        "report-status",
        &pack,
    );
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &[
            "--namespace=team/app",
            "receive-pack",
            target.path().to_str().unwrap(),
        ],
        &req,
    );
    assert_cli_success(&out, "receive-pack branch update");

    let sections = decode_pkt_lines(&out.stdout);
    assert_eq!(
        sections.len(),
        2,
        "expected advertisement section + report-status section"
    );
    let status_lines: Vec<String> = sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        status_lines,
        vec![
            "unpack ok\n".to_string(),
            "ok refs/heads/main\n".to_string()
        ],
        "report-status must report unpack ok and unprefixed ok refs/heads/main"
    );

    // Verify stored under `namespace_reference` and exposed by `ls-remote`.
    let db_path = target.path().join(".libra").join("libra.db");
    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("open target sqlite db");
    let ns = parse_namespace("team/app").unwrap().unwrap();
    let stored = get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
        .await
        .expect("read namespace_reference");
    assert_eq!(stored.as_deref(), Some(oid.as_str()));

    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], src.path());
    assert_cli_success(&ls, "ls-remote target");
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(
        ls_out.contains(&format!(
            "{oid}\trefs/namespaces/team/refs/namespaces/app/refs/heads/main"
        )),
        "ls-remote must show full namespaced refname:\n{ls_out}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn receive_pack_malformed_command_writes_no_refs() {
    let src = create_committed_sqlite_repo_via_cli();
    let oid1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();

    let target = new_empty_sqlite_target();
    let db_path = target.path().join(".libra").join("libra.db");
    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("open target db");
    let ns = parse_namespace("ns1").unwrap().unwrap();
    cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&oid1))
        .await
        .expect("seed existing ref");
    drop(conn);

    let mut bad_req = BytesMut::new();
    add_pkt_line_string(
        &mut bad_req,
        "not-even-three-fields\0report-status\n".to_string(),
    );
    bad_req.extend_from_slice(b"0000");

    let out = run_libra_with_stdin_bytes(
        src.path(),
        &[
            "--namespace=ns1",
            "receive-pack",
            target.path().to_str().unwrap(),
        ],
        &bad_req,
    );
    assert!(
        !out.status.success(),
        "malformed command must fail: status={:?}",
        out.status
    );

    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("reopen target db");
    let stored = get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
        .await
        .expect("read existing ref");
    assert_eq!(
        stored.as_deref(),
        Some(oid1.as_str()),
        "malformed command must leave every ref unchanged"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn receive_pack_stale_ref_cas() {
    let src = create_committed_sqlite_repo_via_cli();
    let oid1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();
    let oid2 = make_second_commit(src.path());
    let pack = build_pack_for_commits(src.path(), &[&oid2]);

    let target = new_empty_sqlite_target();
    let db_path = target.path().join(".libra").join("libra.db");
    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("open target db");
    let ns = parse_namespace("ns1").unwrap().unwrap();
    cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&oid1))
        .await
        .expect("seed existing ref");
    drop(conn);

    // Send a stale old OID (all zeros instead of oid1).
    let req = build_receive_pack_request(
        &[(&zero_sha1(), &oid2, "refs/heads/main")],
        "report-status",
        &pack,
    );
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &[
            "--namespace=ns1",
            "receive-pack",
            target.path().to_str().unwrap(),
        ],
        &req,
    );
    assert_cli_success(&out, "receive-pack stale CAS sends report-status");

    let sections = decode_pkt_lines(&out.stdout);
    assert_eq!(sections.len(), 2);
    let status_lines: Vec<String> = sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(status_lines[0], "unpack ok\n");
    assert!(
        status_lines[1].starts_with("ng refs/heads/main "),
        "stale old OID must return ng status for refs/heads/main, got: {status_lines:?}"
    );

    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("reopen target db");
    let stored = get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
        .await
        .expect("read ref after stale CAS");
    assert_eq!(
        stored.as_deref(),
        Some(oid1.as_str()),
        "stale CAS must preserve original ref value"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn receive_pack_rejects_bad_packet_without_ref_write() {
    let src = create_committed_sqlite_repo_via_cli();
    let oid1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();
    let oid2 = make_second_commit(src.path());

    let target = new_empty_sqlite_target();
    let db_path = target.path().join(".libra").join("libra.db");
    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("open target db");
    let ns = parse_namespace("ns1").unwrap().unwrap();
    cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&oid1))
        .await
        .expect("seed existing ref");
    drop(conn);

    // Valid command line followed by truncated / corrupt pack bytes.
    let req = build_receive_pack_request(
        &[(&oid1, &oid2, "refs/heads/main")],
        "report-status",
        b"PACK\x00\x00\x00\x02\x00\x00\x00\x01corrupt-payload",
    );
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &[
            "--namespace=ns1",
            "receive-pack",
            target.path().to_str().unwrap(),
        ],
        &req,
    );
    assert!(
        !out.status.success(),
        "corrupt pack must fail receive-pack: status={:?}",
        out.status
    );

    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("reopen target db");
    let stored = get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
        .await
        .expect("read ref after corrupt pack");
    assert_eq!(
        stored.as_deref(),
        Some(oid1.as_str()),
        "corrupt pack must leave every ref unchanged"
    );
}

#[test]
fn receive_pack_command_doc_guard() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cmd_doc_path = root.join("docs/development/commands/receive-pack.md");
    let internal_doc_path = root.join("docs/development/internal/receive-pack.md");

    let cmd_doc = fs::read_to_string(&cmd_doc_path)
        .unwrap_or_else(|err| panic!("missing {}: {err}", cmd_doc_path.display()));
    for needle in [
        "receive-pack",
        "--namespace",
        "namespace_reference",
        "report-status",
        "atomic",
    ] {
        assert!(
            cmd_doc.contains(needle),
            "{} missing required contract term '{needle}'",
            cmd_doc_path.display()
        );
    }

    let internal_doc = fs::read_to_string(&internal_doc_path)
        .unwrap_or_else(|err| panic!("missing {}: {err}", internal_doc_path.display()));
    for needle in [
        "report-status",
        "pack-<checksum>.install.lock",
        "CAS",
        "libra gc",
    ] {
        assert!(
            internal_doc.contains(needle),
            "{} missing required contract term '{needle}'",
            internal_doc_path.display()
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn receive_pack_invalid_refname_writes_no_refs() {
    let src = create_committed_sqlite_repo_via_cli();
    let oid1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();
    let oid2 = make_second_commit(src.path());
    let pack = build_pack_for_commits(src.path(), &[&oid2]);

    let target = new_empty_sqlite_target();
    let db_path = target.path().join(".libra").join("libra.db");
    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("open target db");
    let ns = parse_namespace("ns1").unwrap().unwrap();
    cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&oid1))
        .await
        .expect("seed existing ref");
    drop(conn);

    // Batch with a valid ref AND an invalid refname: global preflight must
    // reject before writing ANY ref.
    let req = build_receive_pack_request(
        &[
            (&oid1, &oid2, "refs/heads/main"),
            (&zero_sha1(), &oid2, "refs/heads/bad..name"),
        ],
        "report-status",
        &pack,
    );
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &[
            "--namespace=ns1",
            "receive-pack",
            target.path().to_str().unwrap(),
        ],
        &req,
    );
    assert!(
        !out.status.success(),
        "invalid refname must fail receive-pack: status={:?}",
        out.status
    );

    let conn = get_db_conn_instance_for_path(&db_path)
        .await
        .expect("reopen target db");
    let stored = get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
        .await
        .expect("read ref after invalid refname");
    assert_eq!(
        stored.as_deref(),
        Some(oid1.as_str()),
        "invalid refname must leave every ref unchanged"
    );
}

fn new_empty_target() -> TempDir {
    let dir = tempfile::tempdir().expect("create target tempdir");
    init_repo_via_cli(dir.path());
    dir
}

fn rev_parse_oid(repo: &Path, spec: &str) -> String {
    let out = run_libra_command(&["rev-parse", spec], repo);
    assert_cli_success(&out, &format!("rev-parse {spec}"));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn make_commit_on_file(repo: &Path, filename: &str, content: &str, msg: &str) -> String {
    fs::write(repo.join(filename), content).expect("write commit file");
    assert_cli_success(
        &run_libra_command(&["add", filename], repo),
        &format!("add {filename}"),
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", msg, "--no-verify"], repo),
        &format!("commit {msg}"),
    );
    rev_parse_oid(repo, "HEAD")
}

#[test]
fn receive_pack_deny_deletes_enforced() {
    let src = create_committed_repo_via_cli();
    let oid = rev_parse_oid(src.path(), "HEAD");
    let pack = build_pack_for_commits(src.path(), &[&oid]);

    let target = new_empty_target();
    let create_req = build_receive_pack_request(
        &[(&zero_sha1(), &oid, "refs/heads/topic")],
        "report-status",
        &pack,
    );
    let create_out = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &create_req,
    );
    assert_cli_success(&create_out, "seed refs/heads/topic");
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/topic"), oid);

    // Enable `receive.denyDeletes` using mixed/lowercase key and Git bool `yes`.
    assert_cli_success(
        &run_libra_command(&["config", "receive.denydeletes", "yes"], target.path()),
        "set receive.denydeletes=yes",
    );

    let delete_req = build_receive_pack_request(
        &[(&oid, &zero_sha1(), "refs/heads/topic")],
        "report-status delete-refs",
        b"",
    );
    let delete_out = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &delete_req,
    );
    assert_cli_success(&delete_out, "receive-pack delete with denyDeletes=yes");
    let sections = decode_pkt_lines(&delete_out.stdout);
    assert_eq!(sections.len(), 2);
    let status_lines: Vec<String> = sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        status_lines,
        vec![
            "unpack ok\n".to_string(),
            "ng refs/heads/topic deletion prohibited\n".to_string(),
        ]
    );
    assert_eq!(
        rev_parse_oid(target.path(), "refs/heads/topic"),
        oid,
        "denied delete must leave refs/heads/topic intact"
    );

    // Disabling `receive.denyDeletes` permits deletion.
    assert_cli_success(
        &run_libra_command(&["config", "receive.denydeletes", "false"], target.path()),
        "set receive.denydeletes=false",
    );
    let allow_out = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &delete_req,
    );
    assert_cli_success(&allow_out, "receive-pack delete with denyDeletes=false");
    let allow_sections = decode_pkt_lines(&allow_out.stdout);
    let allow_lines: Vec<String> = allow_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        allow_lines,
        vec![
            "unpack ok\n".to_string(),
            "ok refs/heads/topic\n".to_string(),
        ]
    );
}

#[test]
fn receive_pack_deny_non_fast_forwards_enforced() {
    let src = create_committed_repo_via_cli();
    let commit_a = rev_parse_oid(src.path(), "HEAD");
    let commit_b = make_commit_on_file(src.path(), "b.txt", "b\n", "commit B");

    // Create a divergent branch from commit A with commit C.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "divergent", &commit_a], src.path()),
        "create divergent branch at A",
    );
    let commit_c = make_commit_on_file(src.path(), "c.txt", "c\n", "commit C");

    let target = new_empty_target();
    assert_cli_success(
        &run_libra_command(
            &["config", "receive.denyNonFastForwards", "true"],
            target.path(),
        ),
        "set receive.denyNonFastForwards=true",
    );

    // 1) Initial creation of refs/heads/topic at A succeeds.
    let pack_a = build_pack_for_commits(src.path(), &[&commit_a]);
    let req_create = build_receive_pack_request(
        &[(&zero_sha1(), &commit_a, "refs/heads/topic")],
        "report-status",
        &pack_a,
    );
    let out_create = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_create,
    );
    assert_cli_success(&out_create, "create topic at A");
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/topic"), commit_a);

    // 2) Fast-forward A -> B succeeds.
    let pack_b = build_pack_for_commits(src.path(), &[&commit_b]);
    let req_ff = build_receive_pack_request(
        &[(&commit_a, &commit_b, "refs/heads/topic")],
        "report-status",
        &pack_b,
    );
    let out_ff = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_ff,
    );
    assert_cli_success(&out_ff, "fast-forward A -> B");
    let ff_sections = decode_pkt_lines(&out_ff.stdout);
    let ff_lines: Vec<String> = ff_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        ff_lines,
        vec![
            "unpack ok\n".to_string(),
            "ok refs/heads/topic\n".to_string(),
        ]
    );
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/topic"), commit_b);

    // 3) Non-fast-forward B -> C is rejected.
    let pack_c = build_pack_for_commits(src.path(), &[&commit_c]);
    let req_nff = build_receive_pack_request(
        &[(&commit_b, &commit_c, "refs/heads/topic")],
        "report-status",
        &pack_c,
    );
    let out_nff = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_nff,
    );
    assert_cli_success(&out_nff, "receive-pack non-fast-forward report-status");
    let nff_sections = decode_pkt_lines(&out_nff.stdout);
    let nff_lines: Vec<String> = nff_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        nff_lines,
        vec![
            "unpack ok\n".to_string(),
            "ng refs/heads/topic non-fast-forward\n".to_string(),
        ]
    );
    assert_eq!(
        rev_parse_oid(target.path(), "refs/heads/topic"),
        commit_b,
        "non-fast-forward push must leave branch at commit B"
    );
}

#[test]
fn receive_pack_deny_current_branch_refuse_warn_and_ignore() {
    let target = create_committed_repo_via_cli();
    let base_oid = rev_parse_oid(target.path(), "HEAD");

    // Clone/create a second commit in `src` (target starts checked out on `main`).
    let src = create_committed_repo_via_cli();
    let oid_1 = rev_parse_oid(src.path(), "HEAD");
    let oid_2 = make_commit_on_file(src.path(), "w2.txt", "warn test 2\n", "w2");
    let oid_3 = make_commit_on_file(src.path(), "w3.txt", "warn test 3\n", "w3");

    // 1) Default / `refuse`: rejects updating checked-out `refs/heads/main`.
    let pack_1 = build_pack_for_commits(src.path(), &[&oid_1]);
    let req_refuse = build_receive_pack_request(
        &[(&base_oid, &oid_1, "refs/heads/main")],
        "report-status",
        &pack_1,
    );
    let out_refuse = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_refuse,
    );
    assert_cli_success(&out_refuse, "receive-pack denyCurrentBranch=refuse");
    let refuse_sections = decode_pkt_lines(&out_refuse.stdout);
    let refuse_lines: Vec<String> = refuse_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        refuse_lines,
        vec![
            "unpack ok\n".to_string(),
            "ng refs/heads/main branch is currently checked out\n".to_string(),
        ]
    );
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/main"), base_oid);

    // 2) `warn`: allows updating checked-out `refs/heads/main` and emits stderr warning.
    assert_cli_success(
        &run_libra_command(
            &["config", "receive.denyCurrentBranch", "warn"],
            target.path(),
        ),
        "set receive.denyCurrentBranch=warn",
    );
    let pack_2 = build_pack_for_commits(src.path(), &[&oid_2]);
    let req_warn = build_receive_pack_request(
        &[(&base_oid, &oid_2, "refs/heads/main")],
        "report-status",
        &pack_2,
    );
    let out_warn = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_warn,
    );
    assert_cli_success(&out_warn, "receive-pack denyCurrentBranch=warn");
    let warn_sections = decode_pkt_lines(&out_warn.stdout);
    let warn_lines: Vec<String> = warn_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        warn_lines,
        vec![
            "unpack ok\n".to_string(),
            "ok refs/heads/main\n".to_string()
        ]
    );
    let warn_stderr = String::from_utf8_lossy(&out_warn.stderr);
    assert!(
        warn_stderr.contains("warning: updating the current branch 'main'"),
        "expected stderr warning for denyCurrentBranch=warn, got:\n{warn_stderr}"
    );
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/main"), oid_2);

    // 3) `ignore`: allows updating checked-out `refs/heads/main` silently.
    assert_cli_success(
        &run_libra_command(
            &["config", "receive.denyCurrentBranch", "ignore"],
            target.path(),
        ),
        "set receive.denyCurrentBranch=ignore",
    );
    let pack_3 = build_pack_for_commits(src.path(), &[&oid_3]);
    let req_ignore = build_receive_pack_request(
        &[(&oid_2, &oid_3, "refs/heads/main")],
        "report-status",
        &pack_3,
    );
    let out_ignore = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_ignore,
    );
    assert_cli_success(&out_ignore, "receive-pack denyCurrentBranch=ignore");
    let ignore_sections = decode_pkt_lines(&out_ignore.stdout);
    let ignore_lines: Vec<String> = ignore_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        ignore_lines,
        vec![
            "unpack ok\n".to_string(),
            "ok refs/heads/main\n".to_string()
        ]
    );
    let ignore_stderr = String::from_utf8_lossy(&out_ignore.stderr);
    assert!(
        !ignore_stderr.contains("warning: updating the current branch"),
        "denyCurrentBranch=ignore must stay silent, got stderr:\n{ignore_stderr}"
    );
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/main"), oid_3);
}

#[test]
fn receive_pack_rejects_unsupported_default_ref_namespaces() {
    let src = create_committed_repo_via_cli();
    let oid = rev_parse_oid(src.path(), "HEAD");
    let pack = build_pack_for_commits(src.path(), &[&oid]);

    let target = new_empty_target();
    let req = build_receive_pack_request(
        &[
            (&zero_sha1(), &oid, "refs/heads/good"),
            (&zero_sha1(), &oid, "refs/notes/commits"),
            (&zero_sha1(), &oid, "refs/custom/foo"),
        ],
        "report-status",
        &pack,
    );
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req,
    );
    assert_cli_success(&out, "receive-pack mixed valid and unsupported namespaces");
    let sections = decode_pkt_lines(&out.stdout);
    assert_eq!(sections.len(), 2);
    let status_lines: Vec<String> = sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        status_lines,
        vec![
            "unpack ok\n".to_string(),
            "ok refs/heads/good\n".to_string(),
            "ng refs/notes/commits unsupported ref namespace\n".to_string(),
            "ng refs/custom/foo unsupported ref namespace\n".to_string(),
        ]
    );

    // Unsupported refs must NOT be stored or misclassified as branches.
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], src.path());
    assert_cli_success(&ls, "ls-remote target");
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(ls_out.contains("refs/heads/good"));
    assert!(
        !ls_out.contains("refs/notes/commits") && !ls_out.contains("refs/custom/foo"),
        "unsupported refs must not be stored in target:\n{ls_out}"
    );
}

#[test]
fn receive_pack_repairs_corrupt_existing_idx_and_preserves_preexisting_keep() {
    let src = create_committed_repo_via_cli();
    let oid = rev_parse_oid(src.path(), "HEAD");
    let pack = build_pack_for_commits(src.path(), &[&oid]);

    let target = new_empty_target();
    let req_first = build_receive_pack_request(
        &[(&zero_sha1(), &oid, "refs/heads/first")],
        "report-status",
        &pack,
    );
    let out_first = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_first,
    );
    assert_cli_success(&out_first, "first push installs pack + idx");

    let pack_dir = target.path().join(".libra").join("objects").join("pack");
    let idx_path = fs::read_dir(&pack_dir)
        .expect("read pack dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("idx"))
        .expect("published .idx file");
    let keep_path = idx_path.with_extension("keep");

    // Normal push must clean up its own temporary `.keep` pin on completion.
    assert!(
        !keep_path.exists(),
        "receive-pack must remove its own .keep pin after ref updates finish"
    );

    let original_idx = fs::read(&idx_path).expect("read original valid .idx");

    // Corrupt the existing `.idx` AND place a pre-existing `.keep` file.
    fs::write(&idx_path, b"corrupt-idx-bytes").expect("corrupt existing .idx");
    fs::write(&keep_path, b"pre-existing keep reason\n").expect("create pre-existing .keep");

    // Re-pushing the same pack to a new ref must validate & repair `.idx` AND
    // leave the pre-existing `.keep` file intact.
    let req_second = build_receive_pack_request(
        &[(&zero_sha1(), &oid, "refs/heads/repaired")],
        "report-status",
        &pack,
    );
    let out_second = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req_second,
    );
    assert_cli_success(&out_second, "second push repairs corrupt .idx");
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/repaired"), oid);

    let repaired_idx = fs::read(&idx_path).expect("read repaired .idx");
    assert_eq!(
        repaired_idx, original_idx,
        "corrupt existing .idx must be atomically replaced with freshly rebuilt index"
    );
    assert!(
        keep_path.is_file(),
        "pre-existing .keep file must NOT be deleted by receive-pack"
    );
    assert_eq!(
        fs::read(&keep_path).expect("read preserved .keep"),
        b"pre-existing keep reason\n"
    );
}

fn assert_df_branch_conflicts_on_target(src: &Path, oid: &str, pack: &[u8], target: &Path) {
    // 1) Seed `refs/heads/topic`, then push conflicting child `refs/heads/topic/sub`.
    let seed_topic = build_receive_pack_request(
        &[(&zero_sha1(), oid, "refs/heads/topic")],
        "report-status",
        pack,
    );
    let out_seed = run_libra_with_stdin_bytes(
        src,
        &["receive-pack", target.to_str().unwrap()],
        &seed_topic,
    );
    assert_cli_success(&out_seed, "seed refs/heads/topic");
    assert_eq!(rev_parse_oid(target, "refs/heads/topic"), oid);

    let push_child = build_receive_pack_request(
        &[(&zero_sha1(), oid, "refs/heads/topic/sub")],
        "report-status",
        pack,
    );
    let out_child = run_libra_with_stdin_bytes(
        src,
        &["receive-pack", target.to_str().unwrap()],
        &push_child,
    );
    assert_cli_success(&out_child, "receive-pack child D/F conflict");
    let child_sections = decode_pkt_lines(&out_child.stdout);
    assert_eq!(child_sections.len(), 2);
    let child_lines: Vec<String> = child_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        child_lines,
        vec![
            "unpack ok\n".to_string(),
            "ng refs/heads/topic/sub ref namespace conflict with 'topic'\n".to_string(),
        ]
    );
    assert_eq!(
        rev_parse_oid(target, "refs/heads/topic"),
        oid,
        "existing branch refs/heads/topic must remain intact"
    );
    let ls_child = run_libra_command(&["ls-remote", target.to_str().unwrap()], src);
    assert_cli_success(&ls_child, "ls-remote after child D/F conflict");
    let ls_child_out = String::from_utf8_lossy(&ls_child.stdout);
    assert!(
        !ls_child_out.contains("refs/heads/topic/sub"),
        "conflicting refs/heads/topic/sub must not be created:\n{ls_child_out}"
    );

    // 2) Seed `refs/heads/parent/child`, then push conflicting parent `refs/heads/parent`.
    let seed_nested = build_receive_pack_request(
        &[(&zero_sha1(), oid, "refs/heads/parent/child")],
        "report-status",
        pack,
    );
    let out_nested = run_libra_with_stdin_bytes(
        src,
        &["receive-pack", target.to_str().unwrap()],
        &seed_nested,
    );
    assert_cli_success(&out_nested, "seed refs/heads/parent/child");
    assert_eq!(rev_parse_oid(target, "refs/heads/parent/child"), oid);

    let push_parent = build_receive_pack_request(
        &[(&zero_sha1(), oid, "refs/heads/parent")],
        "report-status",
        pack,
    );
    let out_parent = run_libra_with_stdin_bytes(
        src,
        &["receive-pack", target.to_str().unwrap()],
        &push_parent,
    );
    assert_cli_success(&out_parent, "receive-pack parent D/F conflict");
    let parent_sections = decode_pkt_lines(&out_parent.stdout);
    assert_eq!(parent_sections.len(), 2);
    let parent_lines: Vec<String> = parent_sections[1]
        .iter()
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect();
    assert_eq!(
        parent_lines,
        vec![
            "unpack ok\n".to_string(),
            "ng refs/heads/parent ref namespace conflict with 'parent/child'\n".to_string(),
        ]
    );
    assert_eq!(
        rev_parse_oid(target, "refs/heads/parent/child"),
        oid,
        "existing branch refs/heads/parent/child must remain intact"
    );
    let ls_parent = run_libra_command(&["ls-remote", target.to_str().unwrap()], src);
    assert_cli_success(&ls_parent, "ls-remote after parent D/F conflict");
    let ls_parent_out = String::from_utf8_lossy(&ls_parent.stdout);
    assert!(
        !ls_parent_out
            .lines()
            .any(|line| line.ends_with("\trefs/heads/parent")),
        "conflicting refs/heads/parent must not be created:\n{ls_parent_out}"
    );
}

#[test]
fn receive_pack_rejects_df_branch_namespace_conflicts_on_default_and_sqlite_backends() {
    let src = create_committed_repo_via_cli();
    let oid = rev_parse_oid(src.path(), "HEAD");
    let pack = build_pack_for_commits(src.path(), &[&oid]);

    // Default backend (SQLite in default builds; Redb under `--features storage-redb`).
    let default_target = new_empty_target();
    assert_df_branch_conflicts_on_target(src.path(), &oid, &pack, default_target.path());

    // Explicit SQLite target (ensures SQLite parity is verified even under `--features storage-redb`).
    #[cfg(feature = "storage-sqlite")]
    {
        let sqlite_target = new_empty_sqlite_target();
        assert_df_branch_conflicts_on_target(src.path(), &oid, &pack, sqlite_target.path());
    }
}

#[cfg(unix)]
#[test]
fn receive_pack_preexisting_staging_symlinks_not_followed_or_truncated() {
    use std::os::unix::fs::symlink;

    let src = create_committed_repo_via_cli();
    let oid = rev_parse_oid(src.path(), "HEAD");
    let pack = build_pack_for_commits(src.path(), &[&oid]);

    let target = new_empty_target();
    let pack_dir = target.path().join(".libra").join("objects").join("pack");
    fs::create_dir_all(&pack_dir).expect("create pack dir");

    let victim_dir = tempfile::tempdir().expect("create victim tempdir");
    let victim = victim_dir.path().join("victim.txt");
    let sentinel = b"receive-pack-victim-must-remain-untouched\n";
    fs::write(&victim, sentinel).expect("write victim file");

    // Pre-plant symlinks matching legacy staging naming patterns.
    symlink(
        &victim,
        pack_dir.join(".receive-pack-incoming-0-0.pack.tmp"),
    )
    .expect("create incoming pack symlink");
    symlink(&victim, pack_dir.join(".receive-pack-staging.idx.tmp"))
        .expect("create staging idx symlink");

    let req = build_receive_pack_request(
        &[(&zero_sha1(), &oid, "refs/heads/symlink-safe")],
        "report-status",
        &pack,
    );
    let out = run_libra_with_stdin_bytes(
        src.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &req,
    );
    assert_cli_success(&out, "receive-pack with pre-existing staging symlinks");
    assert_eq!(rev_parse_oid(target.path(), "refs/heads/symlink-safe"), oid);
    assert_eq!(
        fs::read(&victim).expect("victim file must remain intact"),
        sentinel,
        "receive-pack must never follow or truncate pre-existing staging symlinks"
    );
}
