//! Tests for `count-objects`: plain/verbose/human output, JSON envelope,
//! repository forms, error exits, zero-write guarantee, pack fields,
//! prune-packable, garbage diagnostics, and alternates.

use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use sha2::{Digest, Sha256};

use super::*;

fn expected_alternate_path(path: &Path) -> String {
    #[cfg(windows)]
    let normalized = libra_core::utils::util::normalize_canonical_path(path.to_path_buf());
    #[cfg(windows)]
    {
        libra_core::utils::index_path::normalize(&normalized.to_string_lossy()).into_owned()
    }
    #[cfg(not(windows))]
    {
        path.display().to_string()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ObjectSnapshotEntry {
    rel_path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
    mode: u32,
    sha256: [u8; 32],
}

fn object_snapshot(repo: &Path) -> Vec<ObjectSnapshotEntry> {
    let base = repo.join(".libra").join("objects");
    object_files(repo)
        .into_iter()
        .map(|rel_path| {
            let full = base.join(&rel_path);
            let meta = fs::symlink_metadata(&full).expect("stat object");
            let bytes = fs::read(&full).expect("read object");
            let digest: [u8; 32] = Sha256::digest(&bytes).into();
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode()
            };
            #[cfg(not(unix))]
            let mode = 0;
            ObjectSnapshotEntry {
                rel_path,
                len: meta.len(),
                mtime: meta.modified().ok(),
                mode,
                sha256: digest,
            }
        })
        .collect()
}

#[cfg(unix)]
struct ModeGuard {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

#[cfg(unix)]
fn is_root_user() -> bool {
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Every file under `.libra/objects`, sorted (relative paths).
fn object_files(repo: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                out.push(path.strip_prefix(base).expect("under base").to_path_buf());
            }
        }
    }
    let base = repo.join(".libra").join("objects");
    let mut out = Vec::new();
    walk(&base, &base, &mut out);
    out.sort();
    out
}

fn object_bytes(repo: &Path) -> u64 {
    object_files(repo)
        .iter()
        .map(|rel| {
            fs::metadata(repo.join(".libra").join("objects").join(rel))
                .unwrap()
                .len()
        })
        .sum()
}

fn count_output(repo: &Path, args: &[&str]) -> String {
    let mut argv = vec!["count-objects"];
    argv.extend_from_slice(args);
    let out = run_libra_command(&argv, repo);
    assert_cli_success(&out, "count-objects should succeed");
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn count_verbose_field(output: &str, field: &str) -> u64 {
    output
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{field}: ")))
        .unwrap_or_else(|| panic!("missing field {field} in:\n{output}"))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("field {field} not numeric: {e}"))
}

fn committed_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit base",
    );
    repo
}

#[test]
fn count_objects_plain_matches_loose_inventory() {
    // F1: empty repository reports 0 objects, 0 kilobytes.
    let empty = tempdir().expect("empty repo");
    init_repo_via_cli(empty.path());
    assert_eq!(count_output(empty.path(), &[]), "0 objects, 0 kilobytes\n");

    let repo = committed_repo();
    let base_loose = object_files(repo.path()).len() as u64;

    // L2: uppercase hex loose name is counted; L3..L6 non-loose entries are ignored.
    let objects = repo.path().join(".libra").join("objects");
    fs::create_dir_all(objects.join("AB")).expect("uppercase shard");
    fs::write(
        objects
            .join("AB")
            .join("0123456789ABCDEF0123456789ABCDEF012345"),
        b"u",
    )
    .expect("uppercase loose object");
    fs::create_dir_all(objects.join("zz")).expect("non-hex top dir");
    fs::write(
        objects
            .join("zz")
            .join("0123456789abcdef0123456789abcdef012345"),
        b"z",
    )
    .expect("ignored non-hex shard file");
    fs::write(objects.join("AB").join("not-a-valid-oid"), b"bad").expect("invalid loose name");
    fs::create_dir_all(
        objects
            .join("AB")
            .join("fedcba9876543210fedcba9876543210fedcba"),
    )
    .expect("dir inside shard");
    fs::write(objects.join("tmp_obj_leftover"), b"leftover").expect("root leftover");

    let output = count_output(repo.path(), &[]);
    let count: u64 = output
        .split_whitespace()
        .next()
        .expect("count word")
        .parse()
        .expect("numeric count");
    assert_eq!(
        count,
        base_loose + 1,
        "plain count must include valid uppercase hex loose object and ignore L3-L6 entries"
    );
    assert!(
        output.contains("kilobytes"),
        "plain size is in kilobytes: {output}"
    );

    // L8: repack without -d still keeps loose copies counted.
    assert_cli_success(&run_libra_command(&["repack"], repo.path()), "repack");
    let after_repack = count_output(repo.path(), &[]);
    let after_count: u64 = after_repack
        .split_whitespace()
        .next()
        .expect("count word")
        .parse()
        .expect("numeric count");
    assert!(
        after_count > base_loose,
        "repack without -d keeps loose copies counted: {after_count}"
    );
}

#[test]
fn count_objects_human_readable_boundaries() {
    let empty = tempdir().expect("empty repo");
    init_repo_via_cli(empty.path());
    assert_eq!(count_output(empty.path(), &["-H"]), "0 objects, 0 bytes\n");

    let repo = committed_repo();
    let output = count_output(repo.path(), &["-H"]);
    let trimmed = output.trim_end();
    assert!(
        trimmed.ends_with("bytes") || trimmed.ends_with("KiB"),
        "human-readable size unit: {output}"
    );
    let verbose = count_output(repo.path(), &["-vH"]);
    assert!(
        verbose.contains("size: "),
        "verbose -H keeps the size field"
    );
    assert!(
        verbose.contains("size-pack: 0 bytes"),
        "verbose -H renders zero pack size in bytes: {verbose}"
    );
}

#[test]
fn count_objects_is_read_only() {
    let repo = committed_repo();
    let before_files = object_files(repo.path());
    let before_bytes = object_bytes(repo.path());
    let before_snapshot = object_snapshot(repo.path());
    let before_count = count_output(repo.path(), &["-v"]);
    let before_ops = run_libra_command(&["--json", "op", "log"], repo.path());
    assert_cli_success(&before_ops, "op log before");
    let before_ops_len = parse_json_stdout(&before_ops)["data"]["entries"]
        .as_array()
        .map_or(0, Vec::len);

    let _ = count_output(repo.path(), &[]);
    let after_count = count_output(repo.path(), &["-v"]);
    let after_ops = run_libra_command(&["--json", "op", "log"], repo.path());
    assert_cli_success(&after_ops, "op log after");
    let after_ops_len = parse_json_stdout(&after_ops)["data"]["entries"]
        .as_array()
        .map_or(0, Vec::len);

    assert_eq!(
        before_files,
        object_files(repo.path()),
        "no new object files"
    );
    assert_eq!(
        before_bytes,
        object_bytes(repo.path()),
        "no object bytes added"
    );
    assert_eq!(
        before_snapshot,
        object_snapshot(repo.path()),
        "objects/ file hashes and metadata must remain identical"
    );
    assert_eq!(before_count, after_count, "count-objects -v is idempotent");
    assert_eq!(
        before_ops_len, after_ops_len,
        "count-objects must not append op log entries"
    );

    // M-GARBAGE G8 + fail-closed pack dir check:
    // Plain mode must NOT enumerate objects/pack; -v must fail closed with LBR-IO-001.
    #[cfg(unix)]
    if !is_root_user() {
        use std::os::unix::fs::PermissionsExt;
        let pack_dir = repo.path().join(".libra").join("objects").join("pack");
        fs::create_dir_all(&pack_dir).expect("create pack dir");
        let _guard = ModeGuard {
            path: pack_dir.clone(),
            mode: 0o755,
        };
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o000))
            .expect("chmod 000 pack dir");

        let plain = run_libra_command(&["count-objects"], repo.path());
        assert_cli_success(&plain, "plain count-objects must not read objects/pack");

        let verbose = run_libra_command(&["count-objects", "-v"], repo.path());
        assert!(
            !verbose.status.success(),
            "verbose count-objects must fail closed on unreadable objects/pack"
        );
        assert!(
            verbose.stdout.is_empty(),
            "fail-closed verbose must not print partial stdout"
        );
        let (_human, report) = parse_cli_error_stderr(&verbose.stderr);
        assert_eq!(report.error_code, "LBR-IO-001");
    }
}

#[test]
fn count_objects_repository_forms() {
    let repo = committed_repo();

    // R2: Subdirectory gives the same census as the root.
    let sub = repo.path().join("sub");
    fs::create_dir_all(&sub).expect("create subdir");
    let root_out = count_output(repo.path(), &[]);
    let sub_out = count_output(&sub, &[]);
    assert_eq!(root_out, sub_out, "subdirectory census matches root");

    // R3: Bare repository exits 0.
    let bare = tempdir().expect("bare repo");
    assert_cli_success(
        &run_libra_command(&["init", "--bare"], bare.path()),
        "init bare",
    );
    assert_cli_success(
        &run_libra_command(&["count-objects", "-v"], bare.path()),
        "count-objects in bare repo",
    );

    // R4: Linked worktree reports the same shared object store as the main worktree.
    let wt_parent = tempdir().expect("worktree parent");
    let wt_path = wt_parent.path().join("linked");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt-linked",
                "--path",
                wt_path.to_str().expect("utf8 path"),
            ],
            repo.path(),
        ),
        "add linked worktree",
    );
    let main_after_wt = count_output(repo.path(), &[]);
    let wt_out = count_output(&wt_path, &[]);
    assert_eq!(
        main_after_wt, wt_out,
        "linked worktree census must match main worktree"
    );

    // R5: Tiered storage env pointing to unreachable endpoint still inspects only local tier.
    let tiered_out = run_libra_command_with_env(
        &["count-objects"],
        repo.path(),
        &[
            ("LIBRA_STORAGE_TYPE", "tiered"),
            ("LIBRA_STORAGE_ENDPOINT", "http://127.0.0.1:1"),
        ],
    );
    assert_cli_success(
        &tiered_out,
        "tiered count-objects must inspect local tier without hitting network",
    );
    assert_eq!(
        String::from_utf8_lossy(&tiered_out.stdout),
        main_after_wt,
        "tiered local census must match plain local census"
    );
}

#[test]
fn count_objects_error_exits() {
    let outside = tempdir().expect("outside repo");
    let out = run_libra_command(&["count-objects"], outside.path());
    assert_eq!(out.status.code(), Some(128), "outside repo exits 128");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001");

    let repo = committed_repo();
    let out = run_libra_command(&["count-objects", "foo"], repo.path());
    assert_eq!(out.status.code(), Some(129), "positional arg exits 129");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");

    let out = run_libra_command(&["count-objects", "--nope"], repo.path());
    assert_eq!(out.status.code(), Some(129), "unknown flag exits 129");

    // E4: Unreadable shard directory fails closed with LBR-IO-001 and empty stdout.
    #[cfg(unix)]
    if !is_root_user() {
        use std::os::unix::fs::PermissionsExt;
        let shard = repo.path().join(".libra").join("objects").join("aa");
        fs::create_dir_all(&shard).expect("create shard");
        let _guard = ModeGuard {
            path: shard.clone(),
            mode: 0o755,
        };
        fs::set_permissions(&shard, fs::Permissions::from_mode(0o000)).expect("chmod 000 shard");

        let out = run_libra_command(&["count-objects"], repo.path());
        assert!(!out.status.success(), "unreadable shard must fail closed");
        assert!(
            out.stdout.is_empty(),
            "unreadable shard must not emit partial counts to stdout"
        );
        let (_human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-IO-001");
    }
}

#[test]
fn count_objects_json_envelope() {
    let repo = committed_repo();
    for flag in ["--json", "--machine"] {
        let out = run_libra_command(&[flag, "count-objects"], repo.path());
        assert_cli_success(&out, "structured count-objects");
        let json = parse_json_stdout(&out);
        assert_eq!(json["command"], "count-objects");
        assert_eq!(json["data"]["verbose"], false);
        assert!(json["data"]["count"].is_u64());
        assert!(json["data"]["size_bytes"].is_u64());
        assert!(json["data"]["size_kib"].is_u64());
        assert!(
            json["data"].get("in_pack").is_none(),
            "plain JSON omits pack fields"
        );
    }
}

#[test]
fn count_objects_sha256_repository() {
    let repo = create_committed_repo_with_format("sha256");
    let output = count_output(repo.path(), &["-v"]);
    let count = count_verbose_field(&output, "count");
    assert!(
        count >= 3,
        "sha256 loose objects (62-char names) counted: {count}"
    );
}

#[test]
fn count_objects_verbose_field_order() {
    let repo = committed_repo();
    let output = count_output(repo.path(), &["-v"]);
    let keys: Vec<&str> = output
        .lines()
        .filter_map(|line| line.split(':').next())
        .filter(|k| !k.starts_with("warning"))
        .collect();
    assert_eq!(
        keys,
        vec![
            "count",
            "size",
            "in-pack",
            "packs",
            "size-pack",
            "prune-packable",
            "garbage",
            "size-garbage"
        ],
        "exact Git field names and order"
    );
}

#[test]
fn count_objects_verbose_pack_fields_and_prune_packable() {
    let repo = committed_repo();
    assert_cli_success(&run_libra_command(&["repack"], repo.path()), "repack");
    let output = count_output(repo.path(), &["-v"]);
    assert!(count_verbose_field(&output, "packs") >= 1, "pack counted");
    assert!(
        count_verbose_field(&output, "in-pack") > 0,
        "packed objects counted"
    );
    assert!(
        count_verbose_field(&output, "prune-packable") > 0,
        "loose copies also in a pack are prune-packable"
    );
    // Plain form must not open packs.
    let plain = count_output(repo.path(), &[]);
    assert_eq!(plain.lines().count(), 1);
}

#[test]
fn count_objects_verbose_does_not_build_idx() {
    let repo = committed_repo();
    assert_cli_success(&run_libra_command(&["repack"], repo.path()), "repack");
    let pack_dir = repo.path().join(".libra").join("objects").join("pack");
    let idx: Vec<PathBuf> = fs::read_dir(&pack_dir)
        .expect("pack dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "idx"))
        .collect();
    assert!(!idx.is_empty(), "repack produced an idx");
    for path in &idx {
        fs::remove_file(path).expect("remove idx");
    }

    let output = count_output(repo.path(), &["-v"]);
    assert!(
        count_verbose_field(&output, "packs") == 0,
        "idx-less pack is skipped, not rebuilt"
    );
    for path in &idx {
        assert!(
            !path.exists(),
            "count-objects must not recreate {}",
            path.display()
        );
    }
    assert!(
        count_verbose_field(&output, "garbage") >= 1,
        "idx-less pack is garbage"
    );
}

#[test]
fn count_objects_garbage_matrix() {
    let repo = committed_repo();
    let objects = repo.path().join(".libra").join("objects");
    fs::create_dir_all(objects.join("ab")).expect("shard");
    fs::write(objects.join("ab").join("badname"), b"x").expect("loose garbage");
    let pack_dir = objects.join("pack");
    fs::create_dir_all(&pack_dir).expect("pack dir");
    fs::write(pack_dir.join("junkfile"), b"x").expect("pack garbage");
    fs::write(pack_dir.join("pack-aaa.idx"), b"x").expect("idx-only group");

    let output = count_output(repo.path(), &["-v"]);
    assert!(
        count_verbose_field(&output, "garbage") >= 3,
        "garbage counted"
    );
    let raw = run_libra_command(&["count-objects", "-v"], repo.path());
    let stderr = String::from_utf8_lossy(&raw.stderr);
    assert!(
        stderr.contains("no corresponding .pack"),
        "idx-only reason: {stderr}"
    );

    let out = run_libra_command(&["--json", "count-objects", "-v"], repo.path());
    assert_cli_success(&out, "verbose json");
    let json = parse_json_stdout(&out);
    let reasons: Vec<&str> = json["data"]["garbage_entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|e| e["reason"].as_str().expect("reason"))
        .collect();
    assert!(reasons.contains(&"garbage found"));
    assert!(reasons.contains(&"no corresponding .pack"));
}

#[test]
fn count_objects_alternates_matrix() {
    // A1 + A5 + P5: single alternate with pack + pack garbage; alternate packs stay excluded from local totals.
    let repo = committed_repo();
    let alt = committed_repo();
    assert_cli_success(
        &run_libra_command(&["repack"], alt.path()),
        "repack alternate repo",
    );
    let alt_objects = alt.path().join(".libra").join("objects");
    fs::create_dir_all(alt_objects.join("pack")).expect("alt pack dir");
    fs::write(alt_objects.join("pack").join("junkfile"), b"x").expect("alt garbage");

    let info = repo.path().join(".libra").join("objects").join("info");
    fs::create_dir_all(&info).expect("info dir");
    fs::write(info.join("alternates"), alt_objects.display().to_string()).expect("alternates");

    let output = count_output(repo.path(), &["-v"]);
    assert!(output.contains("alternate: "), "alternate line: {output}");
    assert!(
        count_verbose_field(&output, "garbage") >= 1,
        "alternate pack garbage is counted"
    );
    // Local pack fields stay local even though the alternate has a pack.
    assert_eq!(count_verbose_field(&output, "in-pack"), 0);
    assert_eq!(count_verbose_field(&output, "packs"), 0);

    // A2: multiple direct alternates [A, B] where A -> [A1, A2] preserves exact DFS declaration order [A, A1, A2, B].
    let repo_order = committed_repo();
    let alt_a = committed_repo();
    let alt_a1 = committed_repo();
    let alt_a2 = committed_repo();
    let alt_b = committed_repo();
    let objs_a = alt_a.path().join(".libra/objects");
    let objs_a1 = alt_a1.path().join(".libra/objects");
    let objs_a2 = alt_a2.path().join(".libra/objects");
    let objs_b = alt_b.path().join(".libra/objects");
    fs::create_dir_all(objs_a.join("info")).unwrap();
    fs::write(
        objs_a.join("info/alternates"),
        format!("{}\n{}\n", objs_a1.display(), objs_a2.display()),
    )
    .unwrap();
    let repo_info = repo_order.path().join(".libra/objects/info");
    fs::create_dir_all(&repo_info).unwrap();
    fs::write(
        repo_info.join("alternates"),
        format!("{}\n{}\n", objs_a.display(), objs_b.display()),
    )
    .unwrap();

    let expected_order = vec![
        expected_alternate_path(&objs_a),
        expected_alternate_path(&objs_a1),
        expected_alternate_path(&objs_a2),
        expected_alternate_path(&objs_b),
    ];
    let text_order = count_output(repo_order.path(), &["-v"]);
    let actual_human_order: Vec<String> = text_order
        .lines()
        .filter_map(|l| l.strip_prefix("alternate: "))
        .map(str::to_string)
        .collect();
    assert_eq!(
        actual_human_order, expected_order,
        "A2 human alternate order must be [A, A1, A2, B]"
    );
    let json_order_out = run_libra_command(&["--json", "count-objects", "-v"], repo_order.path());
    assert_cli_success(&json_order_out, "A2 json alternates");
    let json_order = parse_json_stdout(&json_order_out);
    assert_eq!(
        json_order["data"]["alternates"],
        serde_json::json!(expected_order),
        "A2 JSON alternate order must be [A, A1, A2, B]"
    );

    // A3: cycle (A -> B -> A) and dangling/missing directory terminate cleanly and skip missing dirs.
    let repo_cycle = committed_repo();
    let cyc_a = committed_repo();
    let cyc_b = committed_repo();
    let cyc_a_objs = cyc_a.path().join(".libra/objects");
    let cyc_b_objs = cyc_b.path().join(".libra/objects");
    let missing_objs = repo_cycle.path().join("does-not-exist/objects");
    fs::create_dir_all(cyc_a_objs.join("info")).unwrap();
    fs::create_dir_all(cyc_b_objs.join("info")).unwrap();
    fs::write(
        cyc_a_objs.join("info/alternates"),
        format!("{}\n", cyc_b_objs.display()),
    )
    .unwrap();
    fs::write(
        cyc_b_objs.join("info/alternates"),
        format!("{}\n", cyc_a_objs.display()),
    )
    .unwrap();
    let cyc_info = repo_cycle.path().join(".libra/objects/info");
    fs::create_dir_all(&cyc_info).unwrap();
    fs::write(
        cyc_info.join("alternates"),
        format!("{}\n{}\n", missing_objs.display(), cyc_a_objs.display()),
    )
    .unwrap();
    let cyc_out = count_output(repo_cycle.path(), &["-v"]);
    let cyc_alts: Vec<String> = cyc_out
        .lines()
        .filter_map(|l| l.strip_prefix("alternate: "))
        .map(str::to_string)
        .collect();
    assert_eq!(
        cyc_alts,
        vec![
            expected_alternate_path(&cyc_a_objs),
            expected_alternate_path(&cyc_b_objs),
        ],
        "A3 must skip missing directory and terminate cycle without duplicates"
    );

    // A4 (Unix): raw non-UTF-8 byte path in objects/info/alternates -> C-style escaped in text, LBR-IO-001 in JSON.
    #[cfg(unix)]
    {
        use std::{
            ffi::OsString,
            os::unix::ffi::{OsStrExt, OsStringExt},
        };

        let repo_raw = committed_repo();
        let raw_parent = tempdir().expect("raw alt parent");
        let mut raw_name = b"alt-".to_vec();
        raw_name.push(0xff);
        let raw_alt_objs = raw_parent
            .path()
            .join(OsString::from_vec(raw_name))
            .join("objects");
        fs::create_dir_all(&raw_alt_objs).expect("create non-utf8 alternate objects dir");

        let raw_info = repo_raw.path().join(".libra/objects/info");
        fs::create_dir_all(&raw_info).unwrap();
        let mut raw_file_bytes = raw_alt_objs.as_os_str().as_bytes().to_vec();
        raw_file_bytes.push(b'\n');
        fs::write(raw_info.join("alternates"), &raw_file_bytes).unwrap();

        let text_raw = count_output(repo_raw.path(), &["-v"]);
        let alt_line = text_raw
            .lines()
            .find(|l| l.starts_with("alternate: "))
            .unwrap_or_else(|| panic!("expected alternate line in:\n{text_raw}"));
        assert!(
            alt_line.contains("\\377") && alt_line.starts_with("alternate: \""),
            "A4 human output must quote and octal-escape raw non-UTF-8 byte: {alt_line}"
        );

        let json_raw = run_libra_command(&["--json", "count-objects", "-v"], repo_raw.path());
        assert!(
            !json_raw.status.success(),
            "A4 JSON mode must reject non-UTF-8 alternate path"
        );
        let (_human, report) = parse_cli_error_stderr(&json_raw.stderr);
        assert_eq!(report.error_code, "LBR-IO-001");
    }
}

#[test]
fn count_objects_alternate_json_keeps_raw_space_path() {
    let repo = committed_repo();
    let root = tempdir().expect("alternate fixture root");
    let alternate = root.path().join("alternate repo");
    fs::create_dir_all(&alternate).expect("alternate repo dir");
    init_repo_via_cli(&alternate);
    let alternate_objects = alternate
        .join(".libra/objects")
        .canonicalize()
        .expect("alternate objects");
    let info = repo.path().join(".libra/objects/info");
    fs::create_dir_all(&info).expect("info dir");
    fs::write(
        info.join("alternates"),
        format!("{}\n", alternate_objects.display()),
    )
    .expect("alternates");
    let before = object_files(repo.path());
    let out = run_libra_command(&["--json", "count-objects", "-v"], repo.path());
    assert_cli_success(&out, "raw alternate JSON");
    let body = parse_json_stdout(&out);
    assert_eq!(
        body["data"]["alternates"],
        serde_json::json!([expected_alternate_path(&alternate_objects)])
    );
    #[cfg(unix)]
    {
        let text = count_output(repo.path(), &["-v"]);
        assert!(
            text.lines()
                .any(|line| line == format!("alternate: {}", alternate_objects.display())),
            "Git leaves ordinary spaces unquoted: {text}"
        );
    }
    assert_eq!(
        object_files(repo.path()),
        before,
        "census must remain read-only"
    );
}

#[test]
fn count_objects_garbage_truncation_starts_after_one_hundred() {
    let repo = committed_repo();
    let pack = repo.path().join(".libra/objects/pack");
    fs::create_dir_all(&pack).expect("pack fixture");
    for n in 0..100 {
        fs::write(pack.join(format!("garbage-{n}")), b"x").expect("garbage fixture");
    }
    let first = run_libra_command(&["--json", "count-objects", "-v"], repo.path());
    assert_cli_success(&first, "exactly one hundred details");
    let first = parse_json_stdout(&first);
    assert_eq!(first["data"]["garbage"], 100);
    assert_eq!(
        first["data"]["garbage_entries"].as_array().unwrap().len(),
        100
    );
    assert_eq!(first["data"]["garbage_entries_truncated"], false);
    fs::write(pack.join("garbage-100"), b"x").expect("one more fixture");
    let second = run_libra_command(&["--json", "count-objects", "-v"], repo.path());
    assert_cli_success(&second, "one hundred and one details");
    let second = parse_json_stdout(&second);
    assert_eq!(second["data"]["garbage"], 101);
    assert_eq!(
        second["data"]["garbage_entries"].as_array().unwrap().len(),
        100
    );
    assert_eq!(second["data"]["garbage_entries_truncated"], true);
}

#[test]
fn count_objects_skips_corrupt_index_pack_totals() {
    let repo = committed_repo();
    let pack = repo.path().join(".libra/objects/pack");
    fs::create_dir_all(&pack).expect("pack fixture");
    fs::write(pack.join("pack-corrupt.pack"), b"not a pack").expect("pack fixture");
    fs::write(pack.join("pack-corrupt.idx"), b"not an index").expect("index fixture");
    let out = run_libra_command(&["--json", "count-objects", "-v"], repo.path());
    assert_cli_success(&out, "bad index is skipped as documented");
    let body = parse_json_stdout(&out);
    assert_eq!(body["data"]["packs"], 0);
    assert_eq!(body["data"]["in_pack"], 0);
    assert_eq!(body["data"]["size_pack_bytes"], 0);
}

#[test]
fn count_objects_orphan_pack_sidecar_keeps_git_reason() {
    let repo = committed_repo();
    let pack = repo.path().join(".libra/objects/pack");
    fs::create_dir_all(&pack).expect("pack fixture");
    fs::write(pack.join("pack-orphan.keep"), b"fixture").expect("orphan sidecar");
    let out = run_libra_command(&["--json", "count-objects", "-v"], repo.path());
    assert_cli_success(&out, "orphan sidecar JSON");
    let body = parse_json_stdout(&out);
    assert_eq!(body["data"]["garbage"], 1);
    assert_eq!(
        body["data"]["garbage_entries"][0]["reason"],
        "no corresponding .idx or .pack"
    );
    let human = run_libra_command(&["count-objects", "-v"], repo.path());
    assert_cli_success(&human, "orphan sidecar warning");
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("warning: no corresponding .idx or .pack:")
            && stderr.contains("pack-orphan.keep"),
        "Git-compatible orphan warning: {stderr}"
    );
}
