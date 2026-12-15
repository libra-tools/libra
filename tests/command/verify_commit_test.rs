//! Integration tests for `libra verify-commit` (`CSN-10` / `#783`).

#[cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt};

use super::*;

#[cfg(unix)]
fn write_fake_gpg(dir: &std::path::Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, body).expect("write fake gpg");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake gpg");
    path.to_str().expect("utf8 path").to_string()
}

#[cfg(unix)]
#[test]
fn verify_commit_good_bad_unsigned_raw_verbose_and_json() {
    let work = tempdir().expect("work dir");
    let repo = work.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    let good_gpg = write_fake_gpg(
        work.path(),
        "good-gpg",
        "#!/bin/sh\n\
         case \"$*\" in\n\
         *--verify*)\n\
             echo '[GNUPG:] NEWSIG'\n\
             echo '[GNUPG:] GOODSIG 13B6F51ECDDE430D C O Mitter <committer@example.com>'\n\
             echo '[GNUPG:] VALIDSIG 13B6F51ECDDE430D13B6F51ECDDE430D13B6F51E 2020-01-01 1577836800 0 4 0 1 8 00 13B6F51ECDDE430D13B6F51ECDDE430D13B6F51E'\n\
             echo '[GNUPG:] TRUST_ULTIMATE 0 pgp'\n\
             echo 'gpg: Signature made Thu Jan  1 00:00:00 1970 UTC' >&2\n\
             echo 'gpg: Good signature from \"C O Mitter <committer@example.com>\" [ultimate]' >&2\n\
             exit 0\n\
             ;;\n\
         *)\n\
             echo '[GNUPG:] SIG_CREATED D 1 2 00 1234567890 13B6F51ECDDE430D' >&2\n\
             echo '-----BEGIN PGP SIGNATURE-----'\n\
             echo ''\n\
             echo 'fake-valid-sig'\n\
             echo '-----END PGP SIGNATURE-----'\n\
             exit 0\n\
             ;;\n\
         esac\n",
    );

    let bad_gpg = write_fake_gpg(
        work.path(),
        "bad-gpg",
        "#!/bin/sh\n\
         echo '[GNUPG:] NEWSIG'\n\
         echo '[GNUPG:] BADSIG 13B6F51ECDDE430D C O Mitter <committer@example.com>'\n\
         echo 'gpg: BAD signature from \"C O Mitter <committer@example.com>\"' >&2\n\
         exit 1\n",
    );

    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.program", &good_gpg], &repo),
        "set gpg.program",
    );

    // Commit 1: unsigned
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "--no-verify", "-m", "unsigned"],
            &repo,
        ),
        "commit unsigned",
    );
    // Commit 2: signed
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-S",
                "--allow-empty",
                "--no-verify",
                "-m",
                "signed-ok",
            ],
            &repo,
        ),
        "commit signed",
    );

    // 1. Good signature -> exit 0, GPG diagnostics on stderr, empty stdout.
    let ok = run_libra_command(&["verify-commit", "HEAD"], &repo);
    assert_cli_success(&ok, "verify-commit HEAD");
    assert!(ok.stdout.is_empty(), "non-verbose stdout must be empty");
    let ok_err = String::from_utf8_lossy(&ok.stderr);
    assert!(
        ok_err
            .contains("gpg: Good signature from \"C O Mitter <committer@example.com>\" [ultimate]"),
        "expected GPG diagnostic on stderr, got:\n{ok_err}"
    );

    // 2. `--raw` -> exit 0, raw `[GNUPG:]` lines on stderr.
    let raw = run_libra_command(&["verify-commit", "--raw", "HEAD"], &repo);
    assert_cli_success(&raw, "verify-commit --raw HEAD");
    assert!(raw.stdout.is_empty());
    let raw_err = String::from_utf8_lossy(&raw.stderr);
    assert!(
        raw_err.contains("[GNUPG:] GOODSIG 13B6F51ECDDE430D"),
        "expected raw GNUPG status on stderr, got:\n{raw_err}"
    );
    assert!(
        !raw_err.contains("gpg: Good signature"),
        "--raw must print status lines, not human gpg stderr"
    );

    // 3. `-v` / `--verbose` -> prints unsigned commit payload on stdout + GPG diagnostics on stderr.
    let verbose = run_libra_command(&["verify-commit", "-v", "HEAD"], &repo);
    assert_cli_success(&verbose, "verify-commit -v HEAD");
    let v_out = String::from_utf8_lossy(&verbose.stdout);
    assert!(
        v_out.starts_with("tree ") && v_out.contains("signed-ok") && !v_out.contains("gpgsig"),
        "-v must print unsigned commit payload without gpgsig header, got:\n{v_out}"
    );
    assert!(
        String::from_utf8_lossy(&verbose.stderr).contains("gpg: Good signature"),
        "-v must still write GPG output to stderr"
    );

    // 4. Unsigned commit -> exit 1, empty stdout & stderr (even with `-v`).
    let unsigned = run_libra_command(&["verify-commit", "-v", "HEAD~1"], &repo);
    assert_eq!(
        unsigned.status.code(),
        Some(1),
        "unsigned commit must exit 1"
    );
    assert!(unsigned.stdout.is_empty());
    assert!(unsigned.stderr.is_empty());

    // 5. Multiple commits (good + unsigned) -> exit 1, still outputs good commit's diagnostic.
    let mixed = run_libra_command(&["verify-commit", "HEAD", "HEAD~1"], &repo);
    assert_eq!(mixed.status.code(), Some(1), "mixed commits must exit 1");
    assert!(
        String::from_utf8_lossy(&mixed.stderr).contains("gpg: Good signature"),
        "mixed invocation must verify every listed commit"
    );

    // 6. Bad signature -> exit 1, bad diagnostic on stderr.
    let bad = run_libra_command(
        &[
            "-c",
            &format!("gpg.program={bad_gpg}"),
            "verify-commit",
            "HEAD",
        ],
        &repo,
    );
    assert_eq!(bad.status.code(), Some(1), "bad signature must exit 1");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("gpg: BAD signature"),
        "bad signature stderr must be shown"
    );

    // 7. Missing revision -> exit 1, `error: commit '...' not found.` on stderr.
    let missing = run_libra_command(&["verify-commit", "no-such-commit"], &repo);
    assert_eq!(missing.status.code(), Some(1), "missing commit must exit 1");
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("error: commit 'no-such-commit' not found."),
        "missing commit error: {}",
        String::from_utf8_lossy(&missing.stderr)
    );

    // 8. No commit arguments -> exit 129 (`LBR-CLI-002`).
    let no_args = run_libra_command(&["verify-commit"], &repo);
    assert_eq!(no_args.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&no_args.stderr).contains("LBR-CLI-002"));

    // 9. `--json` output on good commit (exit 0) and bad commit (exit 1).
    let json_ok = run_libra_command(&["--json", "verify-commit", "HEAD"], &repo);
    assert_cli_success(&json_ok, "--json verify-commit HEAD");
    let j: serde_json::Value = serde_json::from_slice(&json_ok.stdout).expect("valid JSON");
    assert_eq!(j["command"], "verify-commit");
    assert_eq!(j["data"]["verified"], true);
    assert_eq!(j["data"]["results"][0]["status"], "good");
    assert_eq!(
        j["data"]["results"][0]["signer"],
        "C O Mitter <committer@example.com>"
    );

    let json_bad = run_libra_command(&["--json", "verify-commit", "HEAD~1"], &repo);
    assert_eq!(json_bad.status.code(), Some(1));
    let jb: serde_json::Value = serde_json::from_slice(&json_bad.stdout).expect("valid JSON");
    assert_eq!(jb["data"]["verified"], false);
    assert_eq!(jb["data"]["results"][0]["status"], "unsigned");
}

#[test]
fn verify_commit_help_includes_examples_banner() {
    let work = tempdir().expect("work dir");
    let out = run_libra_command(&["verify-commit", "--help"], work.path());
    assert_cli_success(&out, "verify-commit --help");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "verify-commit --help must include EXAMPLES: banner, got:\n{stdout}"
    );
    assert!(
        stdout.contains("libra verify-commit HEAD"),
        "verify-commit --help must show realistic usage"
    );
}
