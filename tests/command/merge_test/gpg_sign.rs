//! End-to-end coverage for vault-signed merge commits.

use std::path::Path;

use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, commit_file, configure_identity_via_cli, create_committed_repo_via_cli,
    head_commit, init_repo_via_cli, run_libra_command, run_libra_command_with_stdin,
};
#[cfg(unix)]
use super::{parse_cli_error_stderr, run_libra_command_with_env};

fn divergent_merge_repo(with_vault_key: bool) -> TempDir {
    let repo = tempdir().expect("create merge signing repository");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], path),
        "initialize merge signing repository",
    );
    configure_identity_via_cli(path);
    if with_vault_key {
        assert_cli_success(
            &run_libra_command(&["config", "generate-gpg-key"], path),
            "generate repository vault signing key",
        );
    }
    commit_file(path, "base.txt", "base\n", "base");
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature branch",
    );
    commit_file(path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "return to main branch",
    );
    commit_file(path, "main.txt", "main\n", "main change");
    repo
}

fn raw_head_commit(repo: &Path) -> String {
    let output = run_libra_command_with_stdin(&["cat-file", "--batch"], repo, "HEAD\n");
    assert_cli_success(&output, "read raw HEAD commit");
    String::from_utf8(output.stdout).expect("commit object must be utf-8")
}

fn assert_head_is_signed(repo: &Path, context: &str) {
    let raw = raw_head_commit(repo);
    assert!(
        raw.contains("-----BEGIN PGP SIGNATURE-----"),
        "{context} must create a vault-signed merge commit: {raw}"
    );
}

#[test]
fn merge_gpg_sign_automatic_merge_is_signed() {
    let repo = divergent_merge_repo(true);
    assert_cli_success(
        &run_libra_command(&["merge", "-S", "feature"], repo.path()),
        "merge -S feature",
    );
    assert_head_is_signed(repo.path(), "automatic merge");
}

#[test]
fn merge_gpg_sign_continue_keeps_explicit_signing() {
    let repo = divergent_merge_repo(true);
    assert_cli_success(
        &run_libra_command(&["merge", "-S", "--no-commit", "feature"], repo.path()),
        "start signed no-commit merge",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], repo.path()),
        "continue signed merge",
    );
    assert_head_is_signed(repo.path(), "continued merge");
}

#[test]
fn merge_gpg_sign_ours_strategy_is_signed() {
    let repo = divergent_merge_repo(true);
    assert_cli_success(
        &run_libra_command(&["merge", "-S", "-s", "ours", "feature"], repo.path()),
        "merge -S -s ours feature",
    );
    assert_head_is_signed(repo.path(), "ours merge");
}

#[test]
fn merge_gpg_sign_octopus_merge_is_signed() {
    let repo = divergent_merge_repo(true);
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "second"], path),
        "create second octopus branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "second"], path),
        "checkout second octopus branch",
    );
    commit_file(path, "second.txt", "second\n", "second change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "return to octopus main branch",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "-S", "feature", "second"], path),
        "signed octopus merge",
    );
    assert_head_is_signed(path, "octopus merge");
}

#[test]
fn merge_gpg_sign_no_gpg_sign_overrides_every_config_default() {
    let repo = divergent_merge_repo(true);
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], path),
        "force signing through commit.gpgSign",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-gpg-sign", "feature"], path),
        "merge with signing explicitly disabled",
    );
    let raw = raw_head_commit(path);
    assert!(
        !raw.contains("-----BEGIN PGP SIGNATURE-----"),
        "--no-gpg-sign must override commit.gpgSign: {raw}"
    );
}

#[test]
fn merge_gpg_sign_config_priority_matches_commit() {
    let force = divergent_merge_repo(true);
    let force_path = force.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], force_path),
        "disable vault default",
    );
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], force_path),
        "force signing through commit.gpgSign",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], force_path),
        "merge with commit.gpgSign=true",
    );
    assert_head_is_signed(force_path, "commit.gpgSign=true merge");

    let fallback = divergent_merge_repo(true);
    let fallback_path = fallback.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], fallback_path),
        "enable the vault signing fallback",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], fallback_path),
        "merge with the vault signing fallback",
    );
    assert_head_is_signed(fallback_path, "vault.signing fallback merge");

    let disable = divergent_merge_repo(true);
    let disable_path = disable.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], disable_path),
        "enable vault default",
    );
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "false"], disable_path),
        "disable signing through commit.gpgSign",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], disable_path),
        "merge with commit.gpgSign=false",
    );
    let raw = raw_head_commit(disable_path);
    assert!(
        !raw.contains("-----BEGIN PGP SIGNATURE-----"),
        "commit.gpgSign=false must override vault.signing: {raw}"
    );
}

#[test]
fn merge_gpg_sign_failure_keeps_head_unchanged() {
    let repo = divergent_merge_repo(false);
    let path = repo.path();
    let before = head_commit(path);
    let output = run_libra_command(&["merge", "-S", "feature"], path);
    assert!(
        !output.status.success(),
        "-S must fail when the vault has no unseal key"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unseal key"),
        "the signing failure must explain how the vault is unavailable: {stderr}"
    );
    assert_eq!(
        head_commit(path),
        before,
        "a signing failure must not create or move to a merge commit"
    );
}

// ---------------------------------------------------------------------------
// plan-20260921 VG-05: `merge --verify-signatures` must use the local
// allowlist — an imported key verifies, a key this repository never imported
// does not.
// ---------------------------------------------------------------------------

const MERGE_GPG_FIXTURE_SECRET: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/data/fake-gpg/protected-secret.asc"
);
const MERGE_GPG_FIXTURE_PASSPHRASE: &str = "libra-test-fixture-passphrase";

/// Import the shared fixture certificate over whatever key the repository
/// generated at init time.
fn import_merge_fixture_key(repo: &Path) {
    let passfile = repo.join("merge-fixture-pass.txt");
    std::fs::write(&passfile, MERGE_GPG_FIXTURE_PASSPHRASE).unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "import-gpg-key",
                "--file",
                MERGE_GPG_FIXTURE_SECRET,
                "--passphrase-file",
                &passfile.to_string_lossy(),
                "--replace",
            ],
            repo,
        ),
        "import the fixture certificate",
    );
}

#[test]
fn merge_verify_signatures_accepts_imported_key() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    import_merge_fixture_key(p);
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], p),
        "enable vault signing",
    );
    // `commit.gpgSign=true` forces the vault signing path explicitly (the
    // imported certificate is what signs).
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], p),
        "force signed commits",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "dev-imported"], p),
        "branch dev-imported",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "dev-imported"], p),
        "checkout dev-imported",
    );
    std::fs::write(p.join("imported.txt"), "imported\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "imported.txt"], p),
        "add imported.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "tip-signed-by-imported-key", "--no-verify"],
            p,
        ),
        "commit signed by the imported key",
    );
    // The tip must really carry a signature, otherwise the merge below would
    // pass for the wrong reason. `cat-file --batch` prints the raw object, which
    // keeps the `gpgsig` header (the pretty form drops it).
    let raw = run_libra_command_with_stdin(&["cat-file", "--batch"], p, "HEAD\n");
    assert_cli_success(&raw, "read the raw tip object");
    assert!(
        String::from_utf8_lossy(&raw.stdout).contains("-----BEGIN PGP SIGNATURE-----"),
        "the imported key must sign the tip: {}",
        String::from_utf8_lossy(&raw.stdout)
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--verify-signatures", "dev-imported"], p),
        "a tip signed by the imported key must be accepted",
    );
}

#[test]
fn merge_verify_signatures_rejects_foreign_key() {
    // A source repository whose active certificate this host never imports.
    let foreign = tempfile::tempdir().unwrap();
    let fp = foreign.path();
    init_repo_via_cli(fp);
    configure_identity_via_cli(fp);
    std::fs::write(fp.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], fp), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], fp),
        "base commit",
    );
    import_merge_fixture_key(fp);
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], fp),
        "enable signing in the foreign repository",
    );
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], fp),
        "force signed commits in the foreign repository",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "foreign"], fp),
        "branch foreign",
    );
    std::fs::write(fp.join("foreign.txt"), "foreign\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "foreign.txt"], fp),
        "add foreign.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "tip-signed-by-foreign-key", "--no-verify"],
            fp,
        ),
        "commit signed by the foreign key",
    );
    // `cat-file --batch` prints the raw object, which keeps the signature.
    let raw = run_libra_command_with_stdin(&["cat-file", "--batch"], fp, "HEAD\n");
    assert_cli_success(&raw, "read the raw foreign tip object");
    assert!(
        String::from_utf8_lossy(&raw.stdout).contains("-----BEGIN PGP SIGNATURE-----"),
        "the foreign tip must carry a signature: {}",
        String::from_utf8_lossy(&raw.stdout)
    );
    // Keep the source HEAD on its default branch so the clone below starts
    // there; `foreign` travels as a remote-tracking branch instead.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], fp),
        "checkout main",
    );

    // The host is an ordinary repository on its own key: the foreign tip
    // travels in over a remote and the certificate that signed it is never
    // imported here.
    let work = tempfile::tempdir().unwrap();
    let host = work.path().join("host");
    std::fs::create_dir_all(&host).unwrap();
    init_repo_via_cli(&host);
    configure_identity_via_cli(&host);
    std::fs::write(host.join("host.txt"), "host\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "host.txt"], &host),
        "add host.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "host-base", "--no-verify"], &host),
        "host base commit",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &fp.to_string_lossy()], &host),
        "add the foreign origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &host),
        "fetch the foreign branch",
    );
    let head_before = run_libra_command(&["rev-parse", "HEAD"], &host);
    let merge = run_libra_command(&["merge", "--verify-signatures", "origin/foreign"], &host);
    assert!(
        !merge.status.success(),
        "a tip signed by a key this repository never imported must be refused: {}",
        String::from_utf8_lossy(&merge.stdout)
    );
    let err = String::from_utf8_lossy(&merge.stderr);
    assert!(
        err.contains("has a bad GPG signature"),
        "the refusal must name the bad signature: {err}"
    );
    let head_after = run_libra_command(&["rev-parse", "HEAD"], &host);
    assert_eq!(
        String::from_utf8_lossy(&head_before.stdout).trim(),
        String::from_utf8_lossy(&head_after.stdout).trim(),
        "a refused merge must not move HEAD"
    );
}

#[test]
fn merge_default_unsigned_with_vault_key() {
    let repo = tempdir().expect("create fresh repo for CS-02a AC3");
    let path = repo.path();
    assert_cli_success(&run_libra_command(&["init"], path), "default libra init");
    configure_identity_via_cli(path);
    // Confirm the vault PGP key exists and `vault.signing` is unset.
    assert_cli_success(
        &run_libra_command(&["config", "get", "vault.gpg.pubkey"], path),
        "vault key must exist after default init",
    );
    let cfg = run_libra_command(&["config", "--list"], path);
    assert_cli_success(&cfg, "config --list");
    assert!(
        !String::from_utf8_lossy(&cfg.stdout)
            .lines()
            .any(|line| line.starts_with("vault.signing=")),
        "vault.signing must be unset on a fresh repo"
    );

    commit_file(path, "base.txt", "base\n", "base");
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature",
    );
    commit_file(path, "feature.txt", "feature\n", "feature commit");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "checkout main",
    );

    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "feature"], path),
        "merge --no-ff feature",
    );
    let raw = raw_head_commit(path);
    assert!(
        !raw.contains("gpgsig ") && !raw.contains("-----BEGIN PGP SIGNATURE-----"),
        "CS-02a AC3: default merge without signing config must not contain gpgsig: {raw}"
    );
}

#[cfg(unix)]
fn require_merge_host_tool(tool: &str) {
    let ok = std::process::Command::new("sh")
        .args(["-c", &format!("command -v {tool} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "required host tool '{tool}' is not installed");
}

#[cfg(unix)]
#[cfg(feature = "storage-sqlite")]
async fn merge_capture_snap_if_sqlite(root: &Path) -> Option<super::super::snapshot::RepoSnapshot> {
    if root.join(".libra/libra.db").exists() {
        Some(
            super::super::snapshot::capture_snapshot(root)
                .await
                .expect("capture merge repo snapshot"),
        )
    } else {
        None
    }
}

#[cfg(unix)]
#[cfg(feature = "storage-sqlite")]
async fn merge_assert_snap_eq_if_sqlite(
    root: &Path,
    before: Option<&super::super::snapshot::RepoSnapshot>,
) {
    if let Some(before) = before {
        let after = super::super::snapshot::capture_snapshot(root)
            .await
            .expect("capture merge repo snapshot after");
        super::super::snapshot::assert_snap_eq(
            before,
            &after,
            &super::super::snapshot::SnapCompareOptions::failed_command("merge"),
        );
    }
}

#[cfg(unix)]
fn run_libra_stdin_bytes(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> std::process::Output {
    use std::io::Write;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system-config.db");
    std::fs::create_dir_all(&config_home).expect("mkdir isolated config home");
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn libra");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write stdin bytes");
    }
    child.wait_with_output().expect("wait libra")
}

#[cfg(unix)]
fn libra_hash_object_raw(repo: &Path, obj_type: &str, bytes: &[u8]) -> String {
    let out = run_libra_stdin_bytes(
        &["hash-object", "-w", "-t", obj_type, "--stdin"],
        repo,
        bytes,
    );
    assert_cli_success(&out, &format!("libra hash-object -w -t {obj_type}"));
    String::from_utf8(out.stdout)
        .expect("utf8 oid")
        .trim()
        .to_string()
}

#[cfg(unix)]
fn libra_cat_file_raw(repo: &Path, obj_type: &str, spec: &str) -> Vec<u8> {
    let out = run_libra_command(&["cat-file", obj_type, spec], repo);
    assert_cli_success(&out, &format!("libra cat-file {obj_type} {spec}"));
    out.stdout
}

#[cfg(unix)]
fn git_hash_object_raw(git_repo: &Path, git_home: &Path, obj_type: &str, bytes: &[u8]) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .args(["hash-object", "-w", "-t", obj_type, "--stdin"])
        .current_dir(git_repo)
        .env("HOME", git_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git hash-object");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bytes).expect("write git stdin bytes");
    }
    let out = child.wait_with_output().expect("wait git hash-object");
    assert!(
        out.status.success(),
        "git hash-object failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8 git oid")
        .trim()
        .to_string()
}

#[cfg(unix)]
fn assert_head_is_merge_commit(repo: &Path, context: &str) {
    let raw = String::from_utf8(libra_cat_file_raw(repo, "commit", "HEAD")).expect("utf8 commit");
    let parent_count = raw
        .split_once("\n\n")
        .map(|(h, _)| h)
        .unwrap_or(&raw)
        .lines()
        .filter(|l| l.starts_with("parent "))
        .count();
    assert!(
        parent_count >= 2,
        "{context}: expected merge commit with >=2 parents, got {parent_count}:\n{raw}"
    );
}

/// Seed a Libra repo (`--vault false`) with a `base` commit and a diverged
/// `main` commit; returns `(repo_dir, base_oid, main_oid)`.
#[cfg(unix)]
fn init_diverged_unsigned_merge_repo() -> (TempDir, String, String) {
    let repo = tempdir().expect("create merge verify repo");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], root),
        "init --vault false",
    );
    configure_identity_via_cli(root);
    commit_file(root, "base.txt", "base\n", "base commit");
    let base_oid = head_commit(root);
    commit_file(root, "main.txt", "main\n", "main diverged commit");
    let main_oid = head_commit(root);
    (repo, base_oid, main_oid)
}

/// Export `base_oid` (plus its tree and `base.txt` blob) from `libra_repo` into
/// a temp Git repo, create a signed commit on `branch_name` via real `git`,
/// and import the resulting blob/tree/commit objects + branch ref back into
/// `libra_repo`. Returns the new tip commit OID.
#[allow(clippy::too_many_arguments)]
#[cfg(unix)]
fn import_git_signed_branch(
    libra_repo: &Path,
    base_oid: &str,
    branch_name: &str,
    file_name: &str,
    file_content: &str,
    message: &str,
    git_configs: &[(&str, &str)],
    extra_env: &[(&str, &str)],
) -> String {
    let work = tempdir().expect("temp git import workdir");
    let git_repo = work.path().join("git-repo");
    let git_home = work.path().join("git-home");
    std::fs::create_dir_all(&git_repo).expect("mkdir git-repo");
    std::fs::create_dir_all(&git_home).expect("mkdir git-home");

    let run_git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &git_home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Author Name")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "Committer Name")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run_git(&["init", "-q"]);
    // Import base commit, base tree, and base.txt blob into git_repo.
    let base_commit_bytes = libra_cat_file_raw(libra_repo, "commit", base_oid);
    let base_tree_oid = String::from_utf8_lossy(&base_commit_bytes)
        .lines()
        .find_map(|l| l.strip_prefix("tree ").map(str::to_string))
        .expect("parse base tree oid");
    let base_blob_bytes = libra_cat_file_raw(libra_repo, "blob", &format!("{base_oid}:base.txt"));
    let base_tree_bytes = libra_cat_file_raw(libra_repo, "tree", &base_tree_oid);
    git_hash_object_raw(&git_repo, &git_home, "blob", &base_blob_bytes);
    git_hash_object_raw(&git_repo, &git_home, "tree", &base_tree_bytes);
    let imported_base = git_hash_object_raw(&git_repo, &git_home, "commit", &base_commit_bytes);
    assert_eq!(imported_base, base_oid, "base commit OID must match");

    run_git(&["checkout", "-q", "-B", branch_name, base_oid]);
    for (k, v) in git_configs {
        run_git(&["config", k, v]);
    }
    std::fs::write(git_repo.join(file_name), file_content).expect("write branch file");
    run_git(&["add", file_name]);
    run_git(&["commit", "-q", "-S", "-m", message]);

    let tip_oid = String::from_utf8(run_git(&["rev-parse", "HEAD"]).stdout)
        .expect("utf8 tip oid")
        .trim()
        .to_string();

    // Export all objects introduced since base_oid back into libra_repo.
    let rev_range = format!("{base_oid}..{tip_oid}");
    let objects_out = run_git(&["rev-list", "--objects", &rev_range]);
    let mut to_import: Vec<(String, String)> = Vec::new();
    for line in String::from_utf8_lossy(&objects_out.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        let obj_type = String::from_utf8(run_git(&["cat-file", "-t", oid]).stdout)
            .expect("utf8 type")
            .trim()
            .to_string();
        to_import.push((obj_type, oid.to_string()));
    }
    // Write blobs first, then trees, then commits so every reference exists.
    for target_type in ["blob", "tree", "commit"] {
        for (obj_type, oid) in &to_import {
            if obj_type == target_type {
                let raw = run_git(&["cat-file", obj_type, oid]).stdout;
                let written = libra_hash_object_raw(libra_repo, obj_type, &raw);
                assert_eq!(written, *oid, "imported {obj_type} OID mismatch");
            }
        }
    }

    let ref_name = format!("refs/heads/{branch_name}");
    assert_cli_success(
        &run_libra_command(&["update-ref", &ref_name, &tip_oid], libra_repo),
        &format!("update-ref {ref_name}"),
    );
    tip_oid
}

#[cfg(unix)]
fn create_tampered_branch_from(
    libra_repo: &Path,
    src_oid: &str,
    branch_name: &str,
    from: &str,
    to: &str,
) -> String {
    let raw = libra_cat_file_raw(libra_repo, "commit", src_oid);
    let text = String::from_utf8(raw).expect("utf8 commit");
    let tampered = text.replacen(from, to, 1);
    assert_ne!(tampered, text, "tamper must change commit body");
    let tampered_oid = libra_hash_object_raw(libra_repo, "commit", tampered.as_bytes());
    let ref_name = format!("refs/heads/{branch_name}");
    assert_cli_success(
        &run_libra_command(&["update-ref", &ref_name, &tampered_oid], libra_repo),
        &format!("update-ref {ref_name}"),
    );
    tampered_oid
}

#[cfg(unix)]
fn setup_gpg_trust_fixture() -> (TempDir, String, String, String) {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    require_merge_host_tool("gpg");
    require_merge_host_tool("git");

    let gnupg_dir = tempdir().expect("create gnupg tempdir");
    let gnupg = gnupg_dir.path();
    std::fs::set_permissions(gnupg, std::fs::Permissions::from_mode(0o700)).expect("chmod gnupg");
    std::fs::write(gnupg.join("gpg.conf"), "trust-model direct\n").expect("write gpg.conf");

    let gen_with_trust = |uid: &str, ownertrust: u8| -> String {
        let gen_out = std::process::Command::new("gpg")
            .args([
                "--batch",
                "--passphrase",
                "",
                "--quick-generate-key",
                uid,
                "default",
                "default",
                "never",
            ])
            .env("GNUPGHOME", gnupg)
            .output()
            .expect("gpg keygen");
        assert!(
            gen_out.status.success(),
            "gpg keygen {uid} failed: {}",
            String::from_utf8_lossy(&gen_out.stderr)
        );
        let fpr_out = std::process::Command::new("gpg")
            .args(["--with-colons", "--fingerprint", uid])
            .env("GNUPGHOME", gnupg)
            .output()
            .expect("gpg fingerprint");
        let fpr = String::from_utf8_lossy(&fpr_out.stdout)
            .lines()
            .find_map(|line| {
                let cols: Vec<&str> = line.split(':').collect();
                (cols.first() == Some(&"fpr") && cols.len() > 9).then(|| cols[9].to_string())
            })
            .expect("parse gpg fingerprint");
        let mut child = std::process::Command::new("gpg")
            .args(["--import-ownertrust"])
            .env("GNUPGHOME", gnupg)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn gpg import-ownertrust");
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(format!("{fpr}:{ownertrust}:\n").as_bytes())
                .expect("write ownertrust");
        }
        let res = child.wait_with_output().expect("wait import-ownertrust");
        assert!(res.status.success(), "gpg import-ownertrust failed");
        fpr
    };

    // 6 = ultimate, 4 = marginal, 2 = undefined (untrusted).
    let fpr_k = gen_with_trust("Key K <k@example.com>", 6);
    let fpr_m = gen_with_trust("Key M <m@example.com>", 4);
    let fpr_u = gen_with_trust("Key U <u@example.com>", 2);
    (gnupg_dir, fpr_k, fpr_m, fpr_u)
}

#[cfg(unix)]
fn generate_ssh_keypair(dir: &Path, name: &str) -> (std::path::PathBuf, String) {
    let priv_path = dir.join(name);
    let out = std::process::Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-f",
            priv_path.to_string_lossy().as_ref(),
        ])
        .output()
        .expect("spawn ssh-keygen");
    assert!(
        out.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_text = std::fs::read_to_string(dir.join(format!("{name}.pub")))
        .expect("read pubkey")
        .trim()
        .to_string();
    (priv_path, pub_text)
}

/// CS-03g AC1–AC5 (#783): `merge --verify-signatures` with `gpg.program=gpg`
/// admits ultimate (AC1), marginal (AC2), and Libra-signed external GPG commits
/// (AC5), and rejects untrusted (AC3) and tampered (AC4) tips with `LBR-REPO-003`
/// + V-6 SNAP-EQ.
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_with_gpg_program() {
    let (gnupg_dir, fpr_k, fpr_m, fpr_u) = setup_gpg_trust_fixture();
    let gnupg_str = gnupg_dir.path().to_string_lossy().into_owned();
    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.program", "gpg"], root),
        "set gpg.program=gpg",
    );

    let ok_oid = import_git_signed_branch(
        root,
        &base_oid,
        "ok",
        "ok.txt",
        "ok\n",
        "signed by K ultimate",
        &[("user.signingkey", &fpr_k)],
        &[("GNUPGHOME", &gnupg_str)],
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "marginal",
        "marginal.txt",
        "marginal\n",
        "signed by M marginal",
        &[("user.signingkey", &fpr_m)],
        &[("GNUPGHOME", &gnupg_str)],
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "untrusted",
        "untrusted.txt",
        "untrusted\n",
        "signed by U untrusted",
        &[("user.signingkey", &fpr_u)],
        &[("GNUPGHOME", &gnupg_str)],
    );
    create_tampered_branch_from(
        root,
        &ok_oid,
        "tampered",
        "signed by K ultimate",
        "tampered K message",
    );

    // Branch `ext`: signed directly by `libra commit -S` using `gpg.program=gpg` and K's fingerprint.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "ext", &base_oid], root),
        "checkout -b ext base",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.signingkey", &fpr_k], root),
        "set user.signingkey=K",
    );
    std::fs::write(root.join("ext.txt"), "ext\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "ext.txt"], root),
        "stage ext.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-S", "-m", "ext libra gpg commit"],
            root,
            &[("GNUPGHOME", &gnupg_str)],
        ),
        "libra commit -S on ext",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    assert_eq!(head_commit(root), main_oid);

    // AC3: untrusted tip fails with LBR-REPO-003 + untrusted diagnostic + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac3 = merge_capture_snap_if_sqlite(root).await;
    let ac3 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "untrusted"],
        root,
        &[("GNUPGHOME", &gnupg_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac3.status.success(), "AC3 untrusted merge must fail");
    assert_eq!(ac3.status.code(), Some(128));
    let (stderr_ac3, report_ac3) = parse_cli_error_stderr(&ac3.stderr);
    assert_eq!(
        report_ac3.error_code, "LBR-REPO-003",
        "AC3 expected LBR-REPO-003:\n{stderr_ac3}"
    );
    assert!(
        stderr_ac3.contains("has an untrusted GPG signature, allegedly by"),
        "AC3 untrusted must emit untrusted diagnostic:\n{stderr_ac3}"
    );
    assert!(
        !stderr_ac3.contains("has a bad GPG signature"),
        "AC3 untrusted must not be collapsed into bad signature:\n{stderr_ac3}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac3.as_ref()).await;

    // Also verify `--ff-only --verify-signatures` rejects untrusted BEFORE `--ff-only` refusal.
    let ac3_ff = run_libra_command_with_env(
        &["merge", "--ff-only", "--verify-signatures", "untrusted"],
        root,
        &[("GNUPGHOME", &gnupg_str)],
    );
    assert_eq!(ac3_ff.status.code(), Some(128));
    let stderr_ac3_ff = String::from_utf8_lossy(&ac3_ff.stderr);
    assert!(
        stderr_ac3_ff.contains("has an untrusted GPG signature, allegedly by"),
        "signature verification must precede --ff-only check:\n{stderr_ac3_ff}"
    );
    assert_eq!(head_commit(root), main_oid);

    // AC4: tampered tip fails with LBR-REPO-003 + bad diagnostic + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac4 = merge_capture_snap_if_sqlite(root).await;
    let ac4 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "tampered"],
        root,
        &[("GNUPGHOME", &gnupg_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac4.status.success(), "AC4 tampered merge must fail");
    assert_eq!(ac4.status.code(), Some(128));
    let (stderr_ac4, report_ac4) = parse_cli_error_stderr(&ac4.stderr);
    assert_eq!(
        report_ac4.error_code, "LBR-REPO-003",
        "AC4 expected LBR-REPO-003:\n{stderr_ac4}"
    );
    assert!(
        stderr_ac4.contains("has a bad GPG signature"),
        "AC4 tampered must emit bad GPG signature diagnostic:\n{stderr_ac4}"
    );
    assert!(
        !stderr_ac4.contains("has an untrusted GPG signature"),
        "AC4 tampered must not be mislabeled as untrusted:\n{stderr_ac4}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac4.as_ref()).await;

    // AC1: ultimate tip merges cleanly and announces good GPG signature.
    let ac1 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "ok"],
        root,
        &[("GNUPGHOME", &gnupg_str)],
    );
    assert_cli_success(&ac1, "AC1 merge --verify-signatures ok");
    assert!(
        String::from_utf8_lossy(&ac1.stdout).contains("has a good GPG signature by"),
        "AC1 stdout:\n{}",
        String::from_utf8_lossy(&ac1.stdout)
    );
    assert_head_is_merge_commit(root, "AC1 ok");

    // AC2: marginal tip merges cleanly.
    let ac2 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "marginal"],
        root,
        &[("GNUPGHOME", &gnupg_str)],
    );
    assert_cli_success(&ac2, "AC2 merge --verify-signatures marginal");
    assert!(
        String::from_utf8_lossy(&ac2.stdout).contains("has a good GPG signature by"),
        "AC2 stdout:\n{}",
        String::from_utf8_lossy(&ac2.stdout)
    );
    assert_head_is_merge_commit(root, "AC2 marginal");

    // AC5: Libra-signed external gpg commit merges cleanly.
    let ac5 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "ext"],
        root,
        &[("GNUPGHOME", &gnupg_str)],
    );
    assert_cli_success(&ac5, "AC5 merge --verify-signatures ext");
    assert!(
        String::from_utf8_lossy(&ac5.stdout).contains("has a good GPG signature by"),
        "AC5 stdout:\n{}",
        String::from_utf8_lossy(&ac5.stdout)
    );
    assert_head_is_merge_commit(root, "AC5 ext");
}

/// CS-03l AC1–AC4 (#783): `gpg.minTrustLevel` is parsed case-insensitively,
/// tightens the merge trust gate when above `marginal`, never relaxes the
/// built-in `marginal` floor when set to `undefined`, and rejects invalid
/// values with `invalid value for 'gpg.mintrustlevel'`.
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_min_trust_level() {
    let (gnupg_dir, fpr_k, fpr_m, fpr_u) = setup_gpg_trust_fixture();
    let gnupg_str = gnupg_dir.path().to_string_lossy().into_owned();
    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.program", "gpg"], root),
        "set gpg.program=gpg",
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "ok",
        "ok.txt",
        "ok\n",
        "signed by K ultimate",
        &[("user.signingkey", &fpr_k)],
        &[("GNUPGHOME", &gnupg_str)],
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "marginal",
        "marginal.txt",
        "marginal\n",
        "signed by M marginal",
        &[("user.signingkey", &fpr_m)],
        &[("GNUPGHOME", &gnupg_str)],
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "untrusted",
        "untrusted.txt",
        "untrusted\n",
        "signed by U untrusted",
        &[("user.signingkey", &fpr_u)],
        &[("GNUPGHOME", &gnupg_str)],
    );

    // AC4: `gpg.minTrustLevel=bogus` fails with Git-compatible message + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.minTrustLevel", "bogus"], root),
        "set gpg.minTrustLevel=bogus",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac4 = merge_capture_snap_if_sqlite(root).await;
    let ac4 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "ok"],
        root,
        &[("GNUPGHOME", &gnupg_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac4.status.success(), "AC4 bogus minTrustLevel must fail");
    let (stderr_ac4, report_ac4) = parse_cli_error_stderr(&ac4.stderr);
    assert!(
        stderr_ac4.contains("invalid value for 'gpg.mintrustlevel'"),
        "AC4 stderr must contain invalid value for 'gpg.mintrustlevel':\n{stderr_ac4}"
    );
    assert_eq!(report_ac4.error_code, "LBR-CLI-002");
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac4.as_ref()).await;

    // AC3: `gpg.minTrustLevel=undefined` still rejects untrusted (never relaxes marginal floor) + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.minTrustLevel", "undefined"], root),
        "set gpg.minTrustLevel=undefined",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac3 = merge_capture_snap_if_sqlite(root).await;
    let ac3 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "untrusted"],
        root,
        &[("GNUPGHOME", &gnupg_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !ac3.status.success(),
        "AC3 untrusted must still fail under undefined"
    );
    let (stderr_ac3, report_ac3) = parse_cli_error_stderr(&ac3.stderr);
    assert_eq!(
        report_ac3.error_code, "LBR-REPO-003",
        "AC3 expected LBR-REPO-003:\n{stderr_ac3}"
    );
    assert!(
        stderr_ac3.contains("has an untrusted GPG signature, allegedly by"),
        "AC3 untrusted under undefined must emit untrusted diagnostic:\n{stderr_ac3}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac3.as_ref()).await;

    // AC2: `gpg.minTrustLevel=Fully` (mixed case) rejects marginal with LBR-REPO-003 + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.minTrustLevel", "Fully"], root),
        "set gpg.minTrustLevel=Fully",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac2 = merge_capture_snap_if_sqlite(root).await;
    let ac2 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "marginal"],
        root,
        &[("GNUPGHOME", &gnupg_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac2.status.success(), "AC2 marginal must fail under Fully");
    let (stderr_ac2, report_ac2) = parse_cli_error_stderr(&ac2.stderr);
    assert_eq!(
        report_ac2.error_code, "LBR-REPO-003",
        "AC2 expected LBR-REPO-003:\n{stderr_ac2}"
    );
    assert!(
        stderr_ac2.contains("has an untrusted GPG signature, allegedly by"),
        "AC2 marginal under Fully must emit untrusted diagnostic:\n{stderr_ac2}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac2.as_ref()).await;

    // AC1: `gpg.minTrustLevel=Fully` admits ultimate tip `ok`.
    let ac1 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "ok"],
        root,
        &[("GNUPGHOME", &gnupg_str)],
    );
    assert_cli_success(&ac1, "AC1 merge --verify-signatures ok under Fully");
    assert!(
        String::from_utf8_lossy(&ac1.stdout).contains("has a good GPG signature by"),
        "AC1 stdout:\n{}",
        String::from_utf8_lossy(&ac1.stdout)
    );
    assert_head_is_merge_commit(root, "AC1 ok under Fully");
}

/// CS-03c AC6–AC8 (#787): `merge --verify-signatures` accepts SSH commits
/// signed by an allowed signer (AC6) and rejects tampered (AC7) and unknown
/// (AC8) SSH signers with `LBR-REPO-003` + V-6 SNAP-EQ.
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_with_ssh() {
    require_merge_host_tool("git");
    require_merge_host_tool("ssh-keygen");

    let ext = tempdir().expect("ssh merge fixture dir");
    let (key_a, pub_a) = generate_ssh_keypair(ext.path(), "key_a");
    let (key_b, _pub_b) = generate_ssh_keypair(ext.path(), "key_b");
    let allowed = ext.path().join("allowed_signers");
    std::fs::write(&allowed, format!("a@example.com {pub_a}\n")).expect("write allowed");

    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.allowedSignersFile",
                allowed.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set allowedSignersFile",
    );

    let a_oid = import_git_signed_branch(
        root,
        &base_oid,
        "branch-a",
        "a.txt",
        "a\n",
        "ssh signed by A",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_a.to_string_lossy().as_ref()),
        ],
        &[],
    );
    create_tampered_branch_from(
        root,
        &a_oid,
        "branch-tampered",
        "ssh signed by A",
        "tampered A",
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "branch-b",
        "b.txt",
        "b\n",
        "ssh signed by B",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_b.to_string_lossy().as_ref()),
        ],
        &[],
    );

    // AC7: tampered branch fails with LBR-REPO-003 + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac7 = merge_capture_snap_if_sqlite(root).await;
    let ac7 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "branch-tampered"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac7.status.success(), "AC7 tampered SSH merge must fail");
    let (stderr_ac7, report_ac7) = parse_cli_error_stderr(&ac7.stderr);
    assert_eq!(
        report_ac7.error_code, "LBR-REPO-003",
        "AC7 expected LBR-REPO-003:\n{stderr_ac7}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac7.as_ref()).await;

    // AC8: unknown signer B fails with LBR-REPO-003 + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac8 = merge_capture_snap_if_sqlite(root).await;
    let ac8 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "branch-b"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !ac8.status.success(),
        "AC8 unknown SSH signer merge must fail"
    );
    let (stderr_ac8, report_ac8) = parse_cli_error_stderr(&ac8.stderr);
    assert_eq!(
        report_ac8.error_code, "LBR-REPO-003",
        "AC8 expected LBR-REPO-003:\n{stderr_ac8}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac8.as_ref()).await;

    // AC6: allowed signer A merges cleanly.
    let ac6 = run_libra_command(&["merge", "--verify-signatures", "branch-a"], root);
    assert_cli_success(&ac6, "AC6 merge --verify-signatures branch-a");
    assert_head_is_merge_commit(root, "AC6 branch-a");
}

/// CS-03h AC5–AC6 (#787): `merge --verify-signatures` evaluates SSH allowed
/// signers `valid-before`/`valid-after` at the commit's committer timestamp
/// (`c2019` admitted; `d2026` rejected with `LBR-REPO-003` + V-6 SNAP-EQ).
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_ssh_verify_time() {
    require_merge_host_tool("git");
    require_merge_host_tool("ssh-keygen");

    let ext = tempdir().expect("ssh verify-time fixture dir");
    let (key_c, pub_c) = generate_ssh_keypair(ext.path(), "key_c");
    let (key_d, pub_d) = generate_ssh_keypair(ext.path(), "key_d");
    let allowed = ext.path().join("allowed_signers");
    std::fs::write(
        &allowed,
        format!(
            "c@example.com valid-before=\"20200101\" {pub_c}\n\
             d@example.com valid-after=\"20300101\" {pub_d}\n"
        ),
    )
    .expect("write allowed");

    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.allowedSignersFile",
                allowed.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set allowedSignersFile",
    );

    import_git_signed_branch(
        root,
        &base_oid,
        "c2019",
        "c2019.txt",
        "c2019\n",
        "c2019 commit",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_c.to_string_lossy().as_ref()),
        ],
        &[
            ("GIT_AUTHOR_DATE", "2020-06-01T12:00:00Z"),
            ("GIT_COMMITTER_DATE", "2019-06-01T12:00:00Z"),
        ],
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "d2026",
        "d2026.txt",
        "d2026\n",
        "d2026 commit",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_d.to_string_lossy().as_ref()),
        ],
        &[
            ("GIT_AUTHOR_DATE", "2031-01-01T00:00:00Z"),
            ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z"),
        ],
    );

    // AC6: `d2026` (committer date before valid-after) fails with LBR-REPO-003 + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac6 = merge_capture_snap_if_sqlite(root).await;
    let ac6 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "d2026"],
        root,
        &[("TZ", "Asia/Shanghai"), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac6.status.success(), "AC6 d2026 merge must fail");
    let (stderr_ac6, report_ac6) = parse_cli_error_stderr(&ac6.stderr);
    assert_eq!(
        report_ac6.error_code, "LBR-REPO-003",
        "AC6 expected LBR-REPO-003:\n{stderr_ac6}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac6.as_ref()).await;

    // AC5: `c2019` (committer date before valid-before) merges cleanly.
    let ac5 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "c2019"],
        root,
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&ac5, "AC5 merge --verify-signatures c2019");
    assert_head_is_merge_commit(root, "AC5 c2019");
}

/// CS-03i AC3–AC5 (#787): `gpg.ssh.revocationFile` rejects a revoked SSH signer
/// with `LBR-REPO-003` + V-6 SNAP-EQ (AC3), and emits Git's missing-file
/// warning on stderr while proceeding with verification when the configured
/// path does not exist (AC4, AC5).
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_ssh_revocation() {
    require_merge_host_tool("git");
    require_merge_host_tool("ssh-keygen");

    let ext = tempdir().expect("ssh revocation fixture dir");
    let (key_r, pub_r) = generate_ssh_keypair(ext.path(), "key_r");
    let allowed = ext.path().join("allowed_signers");
    std::fs::write(&allowed, format!("r@example.com {pub_r}\n")).expect("write allowed");
    let rev_with_r = ext.path().join("rev-with-r");
    std::fs::write(&rev_with_r, format!("{pub_r}\n")).expect("write rev-with-r");
    let missing_rev = ext.path().join("missing-revocation-file");

    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.allowedSignersFile",
                allowed.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set allowedSignersFile",
    );

    import_git_signed_branch(
        root,
        &base_oid,
        "rsig",
        "r.txt",
        "r\n",
        "r signed commit",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_r.to_string_lossy().as_ref()),
        ],
        &[],
    );

    // AC3: rev-with-r rejects merge with LBR-REPO-003 + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.revocationFile",
                rev_with_r.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set rev-with-r",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac3 = merge_capture_snap_if_sqlite(root).await;
    let ac3 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "rsig"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac3.status.success(), "AC3 revoked signer merge must fail");
    let (stderr_ac3, report_ac3) = parse_cli_error_stderr(&ac3.stderr);
    assert_eq!(
        report_ac3.error_code, "LBR-REPO-003",
        "AC3 expected LBR-REPO-003:\n{stderr_ac3}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac3.as_ref()).await;

    // AC4 & AC5: missing revocation file warns on stderr and still creates merge commit.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.revocationFile",
                missing_rev.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set missing revocationFile",
    );
    let ac4_5 = run_libra_command(&["merge", "--verify-signatures", "rsig"], root);
    assert_cli_success(&ac4_5, "AC5 merge with missing revocationFile must succeed");
    let stderr = String::from_utf8_lossy(&ac4_5.stderr);
    assert!(
        stderr.contains("ssh signing revocation file configured but not found"),
        "AC4 stderr must warn about missing revocation file:\n{stderr}"
    );
    assert_head_is_merge_commit(root, "AC5 rsig with missing revocationFile");
}

/// CS-03k AC2–AC4 (#787): multi-principal SSH merge succeeds (`psig`), and
/// `gpg.minTrustLevel` applies uniformly to SSH signatures (`ultimate` rejects
/// SSH's `fully` trust with `LBR-REPO-003` + V-6 SNAP-EQ, while `fully` admits
/// `asig`).
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_ssh_trust_rules() {
    require_merge_host_tool("git");
    require_merge_host_tool("ssh-keygen");

    let ext = tempdir().expect("ssh trust-rules fixture dir");
    let (key_p, pub_p) = generate_ssh_keypair(ext.path(), "key_p");
    let (key_a, pub_a) = generate_ssh_keypair(ext.path(), "key_a");
    let allowed = ext.path().join("allowed_signers");
    std::fs::write(
        &allowed,
        format!(
            "p1 namespaces=\"other\" {pub_p}\n\
             p2 namespaces=\"git\" {pub_p}\n\
             a namespaces=\"git\" {pub_a}\n"
        ),
    )
    .expect("write allowed");

    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.allowedSignersFile",
                allowed.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set allowedSignersFile",
    );

    import_git_signed_branch(
        root,
        &base_oid,
        "psig",
        "p.txt",
        "p\n",
        "multi-principal P commit",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_p.to_string_lossy().as_ref()),
        ],
        &[],
    );
    import_git_signed_branch(
        root,
        &base_oid,
        "asig",
        "a.txt",
        "a\n",
        "single-principal A commit",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key_a.to_string_lossy().as_ref()),
        ],
        &[],
    );

    // AC3: `gpg.minTrustLevel=ultimate` rejects `asig` (SSH known signer is `fully` < `ultimate`) + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.minTrustLevel", "ultimate"], root),
        "set gpg.minTrustLevel=ultimate",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac3 = merge_capture_snap_if_sqlite(root).await;
    let ac3 = run_libra_command_with_env(
        &["merge", "--verify-signatures", "asig"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !ac3.status.success(),
        "AC3 ultimate must reject SSH fully trust"
    );
    let (stderr_ac3, report_ac3) = parse_cli_error_stderr(&ac3.stderr);
    assert_eq!(
        report_ac3.error_code, "LBR-REPO-003",
        "AC3 expected LBR-REPO-003:\n{stderr_ac3}"
    );
    assert_eq!(head_commit(root), main_oid);
    #[cfg(feature = "storage-sqlite")]
    merge_assert_snap_eq_if_sqlite(root, snap_ac3.as_ref()).await;

    // AC4: `gpg.minTrustLevel=fully` admits `asig`.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.minTrustLevel", "fully"], root),
        "set gpg.minTrustLevel=fully",
    );
    let ac4 = run_libra_command(&["merge", "--verify-signatures", "asig"], root);
    assert_cli_success(&ac4, "AC4 merge --verify-signatures asig under fully");
    assert_head_is_merge_commit(root, "AC4 asig under fully");

    // AC2: `psig` (multi-principal p1 other / p2 git) merges cleanly.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "gpg.minTrustLevel"], root),
        "unset gpg.minTrustLevel",
    );
    let ac2 = run_libra_command(&["merge", "--verify-signatures", "psig"], root);
    assert_cli_success(&ac2, "AC2 merge --verify-signatures psig");
    assert_head_is_merge_commit(root, "AC2 psig");
}

/// Excessive candidate principals returned by `ssh-keygen -Y find-principals`
/// fail closed immediately before invoking `-Y verify`, bounding total work.
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_ssh_rejects_excessive_candidates() {
    use std::os::unix::fs::PermissionsExt;

    require_merge_host_tool("git");
    require_merge_host_tool("ssh-keygen");

    let ext = tempdir().expect("ssh flood fixture dir");
    let (key, pub_key) = generate_ssh_keypair(ext.path(), "key_flood");
    let allowed = ext.path().join("allowed_signers");
    std::fs::write(&allowed, format!("u0@example.com {pub_key}\n")).expect("write allowed");

    let verify_log = ext.path().join("verify_calls.log");
    let fake_ssh = ext.path().join("fake-ssh-keygen.sh");
    let script = format!(
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n\
           if [ \"$arg\" = \"find-principals\" ]; then\n\
             i=0\n\
             while [ \"$i\" -lt 65 ]; do\n\
               printf 'user%d@example.com\\n' \"$i\"\n\
               i=$((i + 1))\n\
             done\n\
             exit 0\n\
           fi\n\
           if [ \"$arg\" = \"verify\" ]; then\n\
             echo called >> \"{}\"\n\
             exit 1\n\
           fi\n\
         done\n\
         exit 1\n",
        verify_log.display()
    );
    std::fs::write(&fake_ssh, script).expect("write fake ssh-keygen");
    std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake ssh-keygen");

    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.allowedSignersFile",
                allowed.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set allowedSignersFile",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.program",
                fake_ssh.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set gpg.ssh.program",
    );

    import_git_signed_branch(
        root,
        &base_oid,
        "flood",
        "flood.txt",
        "flood\n",
        "flood commit",
        &[
            ("gpg.format", "ssh"),
            ("user.signingkey", key.to_string_lossy().as_ref()),
        ],
        &[],
    );

    let out = run_libra_command_with_env(
        &["merge", "--verify-signatures", "flood"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !out.status.success(),
        "excessive candidate principals must fail closed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("more than 64 candidate principals"),
        "expected candidate-cap diagnostic, got:\n{stderr}"
    );
    assert_eq!(head_commit(root), main_oid);
    assert!(
        !verify_log.exists(),
        "overflowing find-principals must fail before invoking -Y verify"
    );
}

/// Regression: external merge strategies (`-s <custom>`) must enforce
/// `--verify-signatures` and `merge.verifySignatures=true` before spawning the
/// external `git-merge-<name>` helper.
#[cfg(unix)]
#[tokio::test]
async fn merge_verify_signatures_blocks_external_strategy_on_unsigned_target() {
    use std::os::unix::fs::PermissionsExt;

    let (repo, base_oid, main_oid) = init_diverged_unsigned_merge_repo();
    let root = repo.path();

    // Create an unsigned side branch diverged from base.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "unsigned-side", &base_oid], root),
        "checkout unsigned-side",
    );
    std::fs::write(root.join("side.txt"), "side\n").expect("write side.txt");
    assert_cli_success(&run_libra_command(&["add", "side.txt"], root), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "unsigned side", "--no-gpg-sign"], root),
        "commit unsigned side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );

    let bin = tempdir().expect("external strategy bin dir");
    let canary = bin.path().join("strategy-invoked.marker");
    let script = bin.path().join("git-merge-customsig");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho invoked > \"{}\"\nexit 0\n",
            canary.display()
        ),
    )
    .expect("write external strategy");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod external strategy");

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let custom_path = format!("{}:{inherited_path}", bin.path().display());

    // 1. Explicit `--verify-signatures -s customsig` refuses unsigned target before spawning helper.
    let cli_out = run_libra_command_with_env(
        &[
            "merge",
            "--verify-signatures",
            "-s",
            "customsig",
            "unsigned-side",
        ],
        root,
        &[("PATH", &custom_path), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !cli_out.status.success(),
        "--verify-signatures with external strategy must reject unsigned target"
    );
    let (stderr_cli, report_cli) = parse_cli_error_stderr(&cli_out.stderr);
    assert_eq!(
        report_cli.error_code, "LBR-REPO-003",
        "expected LBR-REPO-003:\n{stderr_cli}"
    );
    assert_eq!(head_commit(root), main_oid);
    assert!(
        !canary.exists(),
        "external merge strategy must not be invoked when signature verification fails"
    );

    // 2. Config `merge.verifySignatures=true` with `-s customsig` also refuses before spawning helper.
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.verifySignatures", "true"], root),
        "set merge.verifySignatures=true",
    );
    let cfg_out = run_libra_command_with_env(
        &["merge", "-s", "customsig", "unsigned-side"],
        root,
        &[("PATH", &custom_path), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !cfg_out.status.success(),
        "merge.verifySignatures=true with external strategy must reject unsigned target"
    );
    let (stderr_cfg, report_cfg) = parse_cli_error_stderr(&cfg_out.stderr);
    assert_eq!(
        report_cfg.error_code, "LBR-REPO-003",
        "expected LBR-REPO-003:\n{stderr_cfg}"
    );
    assert_eq!(head_commit(root), main_oid);
    assert!(
        !canary.exists(),
        "external merge strategy must not be invoked when config verification fails"
    );
}
