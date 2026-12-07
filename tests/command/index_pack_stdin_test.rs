use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use libra::utils::pager::LIBRA_TEST_ENV;
use serial_test::serial;
use tempfile::tempdir;

use super::{assert_cli_success, init_repo_via_cli, parse_cli_error_stderr, parse_json_stdout};

fn find_pack(prefix: &str) -> PathBuf {
    let packs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/packs");
    let mut matches = Vec::new();
    for entry in fs::read_dir(&packs_dir).expect("read packs dir failed") {
        let entry = entry.expect("dir entry error");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) && name.ends_with(".pack") {
            matches.push(entry.path());
        }
    }
    match matches.len() {
        0 => panic!("pack with prefix `{prefix}` not found in {:?}", packs_dir),
        1 => matches.remove(0),
        _ => panic!(
            "multiple packs with prefix `{prefix}` found in {:?}",
            packs_dir
        ),
    }
}

fn run_libra_command_with_stdin_bytes(args: &[&str], cwd: &Path, stdin_body: &[u8]) -> Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    fs::create_dir_all(&config_home).expect("failed to create isolated config directory");

    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(LIBRA_TEST_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute libra binary");

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_body)
            .expect("failed to write stdin to libra process");
    }

    child
        .wait_with_output()
        .expect("failed to collect libra command output")
}

#[test]
#[serial(cwd, env, hash_kind)]
fn index_pack_stdin_requires_explicit_output_path() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let pack_bytes = fs::read(find_pack("small-sha1")).expect("pack fixture should be readable");

    let output =
        run_libra_command_with_stdin_bytes(&["index-pack", "--stdin"], repo.path(), &pack_bytes);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(
        stderr,
        "fatal: index-pack --stdin requires -o <INDEX_FILE>\nError-Code: LBR-CLI-002"
    );
}

#[test]
#[serial(cwd, env, hash_kind)]
fn index_pack_stdin_writes_pack_and_index_and_reports_json_paths() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let pack_bytes = fs::read(find_pack("small-sha1")).expect("pack fixture should be readable");
    let output_dir = tempdir().unwrap();
    let index_path = output_dir.path().join("stdin-pack.idx");
    let pack_path = output_dir.path().join("stdin-pack.pack");

    let output = run_libra_command_with_stdin_bytes(
        &[
            "index-pack",
            "--stdin",
            "-o",
            index_path.to_str().unwrap(),
            "--json",
        ],
        repo.path(),
        &pack_bytes,
    );

    assert_cli_success(&output, "index-pack --stdin should succeed");
    assert_eq!(
        fs::read(&pack_path).expect("stdin pack should be persisted"),
        pack_bytes
    );
    assert!(index_path.exists(), "stdin index should be generated");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "index-pack");
    assert_eq!(
        json["data"]["pack_file"],
        pack_path.to_string_lossy().as_ref()
    );
    assert_eq!(
        json["data"]["index_file"],
        index_path.to_string_lossy().as_ref()
    );
    assert_eq!(json["data"]["index_version"], 1);
}

#[test]
fn plm01_index_pack_fix_thin_requires_stdin() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let pack = find_pack("small-sha1");
    let out = super::run_libra_command(
        &["index-pack", "--fix-thin", pack.to_str().unwrap()],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "--fix-thin without --stdin must exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("requires '--stdin'"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn plm01_index_pack_stdin_fix_thin_completes_external_ref_delta_and_passes_verify_pack() {
    use git_internal::{hash::ObjectHash, internal::object::types::ObjectType};
    use libra_core::utils::thin_pack::{ThinPackEntry, delta_encode, encode_thin_pack};

    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    super::configure_identity_via_cli(root);

    // 1. Store the base blob in the repository object store (loose first, then also test packed).
    let base_bytes = b"The quick brown fox jumps over the lazy dog.\n".repeat(40);
    let mut derived_bytes = base_bytes.clone();
    derived_bytes.extend_from_slice(b"appended delta suffix line!\n");
    let mut chained_bytes = derived_bytes.clone();
    chained_bytes.extend_from_slice(b"second-hop transitive delta!\n");

    let base_out =
        run_libra_command_with_stdin_bytes(&["hash-object", "-w", "--stdin"], root, &base_bytes);
    assert_cli_success(&base_out, "hash-object -w base");
    let base_oid_str = String::from_utf8_lossy(&base_out.stdout).trim().to_string();
    let base_oid: ObjectHash = base_oid_str.parse().expect("parse base oid");

    let derived_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &derived_bytes);
    let chained_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &chained_bytes);

    // Build a genuine thin pack: `derived` is a REF_DELTA against external `base_oid`,
    // and `chained` is a transitive REF_DELTA against in-pack `derived_oid`.
    let delta1 = delta_encode(&base_bytes, &derived_bytes);
    let delta2 = delta_encode(&derived_bytes, &chained_bytes);
    let thin_pack = encode_thin_pack(&[
        ThinPackEntry {
            hash: derived_oid,
            obj_type: ObjectType::Blob,
            data: delta1,
            delta_base: Some(base_oid),
        },
        ThinPackEntry {
            hash: chained_oid,
            obj_type: ObjectType::Blob,
            data: delta2,
            delta_base: Some(derived_oid),
        },
    ])
    .expect("encode thin pack");

    // Without `--fix-thin`, indexing the thin pack fails (missing external base).
    let pack_dir = root.join(".libra/objects/pack");
    fs::create_dir_all(&pack_dir).unwrap();
    let no_fix_idx = pack_dir.join("nofix.idx");
    let no_fix = run_libra_command_with_stdin_bytes(
        &["index-pack", "--stdin", "-o", no_fix_idx.to_str().unwrap()],
        root,
        &thin_pack,
    );
    assert!(
        !no_fix.status.success(),
        "thin pack without --fix-thin must fail"
    );

    // With `--fix-thin`, external base is resolved from loose storage, appended to pack,
    // checksum recomputed, and valid `.idx` generated passing `verify-pack`.
    let fixed_idx = pack_dir.join("pack-fixed-loose.idx");
    let fixed_pack = pack_dir.join("pack-fixed-loose.pack");
    let fixed = run_libra_command_with_stdin_bytes(
        &[
            "index-pack",
            "--stdin",
            "--fix-thin",
            "--index-version=2",
            "-o",
            fixed_idx.to_str().unwrap(),
        ],
        root,
        &thin_pack,
    );
    assert_cli_success(&fixed, "index-pack --stdin --fix-thin (loose base)");
    assert!(fixed_pack.is_file(), "completed pack must exist");
    assert!(fixed_idx.is_file(), "completed idx must exist");
    assert!(
        fs::metadata(&fixed_pack).unwrap().len() > thin_pack.len() as u64,
        "completed pack must include appended base object"
    );

    let verify =
        super::run_libra_command(&["verify-pack", "-v", fixed_idx.to_str().unwrap()], root);
    assert_cli_success(&verify, "verify-pack on completed thin pack");
    let verify_out = String::from_utf8_lossy(&verify.stdout);
    assert!(
        verify_out.contains(&base_oid_str),
        "base in pack: {verify_out}"
    );
    assert!(
        verify_out.contains(&derived_oid.to_string()),
        "derived in pack: {verify_out}"
    );
    assert!(
        verify_out.contains(&chained_oid.to_string()),
        "chained in pack: {verify_out}"
    );

    // Resulting objects are readable via `cat-file -p`.
    let cat_chained = super::run_libra_command(&["cat-file", "-p", &chained_oid.to_string()], root);
    assert_cli_success(&cat_chained, "cat-file chained object from completed pack");
    assert_eq!(cat_chained.stdout, chained_bytes);

    // 2. Also test resolving the external base exclusively from an EXISTING pack
    // (remove the loose base object first!).
    let loose_base_path = root
        .join(".libra/objects")
        .join(&base_oid_str[..2])
        .join(&base_oid_str[2..]);
    fs::remove_file(&loose_base_path).expect("remove loose base so base lives only in pack");
    let fixed_idx2 = pack_dir.join("pack-fixed-packed.idx");
    let fixed2 = run_libra_command_with_stdin_bytes(
        &[
            "index-pack",
            "--stdin",
            "--fix-thin",
            "--index-version=2",
            "-o",
            fixed_idx2.to_str().unwrap(),
        ],
        root,
        &thin_pack,
    );
    assert_cli_success(&fixed2, "index-pack --stdin --fix-thin (packed base)");
    let verify2 = super::run_libra_command(&["verify-pack", fixed_idx2.to_str().unwrap()], root);
    assert_cli_success(&verify2, "verify-pack on pack-resolved completed thin pack");

    // 3. Unresolvable external base fails closed with exit 128 and leaves no partial pack/idx.
    let missing_repo = tempdir().unwrap();
    init_repo_via_cli(missing_repo.path());
    let missing_idx = missing_repo.path().join("bad-thin.idx");
    let missing_pack = missing_repo.path().join("bad-thin.pack");
    let fail = run_libra_command_with_stdin_bytes(
        &[
            "index-pack",
            "--stdin",
            "--fix-thin",
            "-o",
            missing_idx.to_str().unwrap(),
        ],
        missing_repo.path(),
        &thin_pack,
    );
    assert_eq!(
        fail.status.code(),
        Some(128),
        "missing external base must fail closed with exit 128: {}",
        String::from_utf8_lossy(&fail.stderr)
    );
    assert!(
        !missing_idx.exists(),
        "failed --fix-thin must not leave .idx"
    );
    assert!(
        !missing_pack.exists(),
        "failed --fix-thin must clean up derived .pack"
    );
}
