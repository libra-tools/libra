//! Clean amend contracts for plan-20260708 P0-07.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tempfile::{TempDir, tempdir};

struct CliFixture {
    _temp: TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl CliFixture {
    fn new() -> Self {
        let temp = tempdir().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let home = root.join("home");
        let repo = root.join("repo");
        fs::create_dir_all(&home).expect("create isolated home");
        Self {
            _temp: temp,
            root,
            home,
            repo,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let config_home = self.home.join(".config");
        let global_db = self.home.join(".libra").join("config.db");
        let system_db = self.home.join(".libra").join("system-config.db");
        fs::create_dir_all(&config_home).expect("create isolated config dir");

        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LIBRA_TEST", "1")
            .env("LANG", "C")
            .env("LC_ALL", "C");
        if let Some(profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile_file);
        }
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().expect("spawn libra")
    }

    fn run_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(cwd, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn libra {}: {error}", args.join(" ")));
        if let Some(mut child_stdin) = child.stdin.take() {
            use std::io::Write;
            child_stdin
                .write_all(stdin.as_bytes())
                .expect("write stdin to libra");
        }
        child
            .wait_with_output()
            .unwrap_or_else(|error| panic!("wait for libra {} with stdin: {error}", args.join(" ")))
    }

    fn success(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "{} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn success_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &str) -> Output {
        let output = self.run_with_stdin(cwd, args, stdin);
        assert!(
            output.status.success(),
            "{} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn init_repo(&self) {
        fs::create_dir_all(&self.repo).expect("create repo dir");
        self.success(
            &self.root,
            &[
                "init",
                "--vault",
                "false",
                self.repo.to_str().expect("utf8 repo"),
            ],
        );
        self.success(&self.repo, &["config", "set", "user.name", "Amend Test"]);
        self.success(
            &self.repo,
            &["config", "set", "user.email", "amend@example.com"],
        );
    }

    fn rev_parse(&self, spec: &str) -> String {
        stdout_trim(&self.success(&self.repo, &["rev-parse", spec]))
    }

    fn cat_file(&self, spec: &str) -> String {
        String::from_utf8(self.success(&self.repo, &["cat-file", "-p", spec]).stdout)
            .expect("cat-file output is utf8")
    }
}

fn stdout_trim(output: &Output) -> String {
    String::from_utf8(output.stdout.clone())
        .expect("stdout is utf8")
        .trim()
        .to_string()
}

fn first_line_with<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.lines()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing {prefix:?} line in commit:\n{text}"))
}

fn signature_timestamp(line: &str) -> u64 {
    let (without_zone, _zone) = line
        .rsplit_once(' ')
        .unwrap_or_else(|| panic!("signature line has no timezone: {line}"));
    let (_identity, timestamp) = without_zone
        .rsplit_once(' ')
        .unwrap_or_else(|| panic!("signature line has no timestamp: {line}"));
    timestamp
        .parse()
        .unwrap_or_else(|error| panic!("invalid timestamp in {line}: {error}"))
}

fn rewrite_signature_timestamp(line: &str, timestamp: u64) -> String {
    let (without_zone, zone) = line
        .rsplit_once(' ')
        .unwrap_or_else(|| panic!("signature line has no timezone: {line}"));
    let (identity, _old_timestamp) = without_zone
        .rsplit_once(' ')
        .unwrap_or_else(|| panic!("signature line has no timestamp: {line}"));
    format!("{identity} {timestamp} {zone}")
}

#[test]
fn clean_amend_no_edit_rewrites_head_and_refreshes_committer_date() {
    let fixture = CliFixture::new();
    fixture.init_repo();

    fs::write(fixture.repo.join("file.txt"), "base\n").expect("write base file");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(
        &fixture.repo,
        &[
            "commit",
            "--no-gpg-sign",
            "--no-verify",
            "-m",
            "base message",
        ],
    );

    let base_raw = fixture.cat_file("HEAD");
    let tree_line = first_line_with(&base_raw, "tree ");
    let tree = tree_line.strip_prefix("tree ").expect("tree prefix");
    let author = first_line_with(&base_raw, "author ");
    let committer = first_line_with(&base_raw, "committer ");
    let future_timestamp = signature_timestamp(committer) + 3_600;
    let future_author = rewrite_signature_timestamp(author, future_timestamp);
    let future_committer = rewrite_signature_timestamp(committer, future_timestamp);
    let future_commit =
        format!("{tree_line}\n{future_author}\n{future_committer}\n\nbase message\n");

    let parent_output = fixture.success_with_stdin(
        &fixture.repo,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        &future_commit,
    );
    let parent_oid = stdout_trim(&parent_output);
    fixture.success(
        &fixture.repo,
        &["update-ref", "refs/heads/main", &parent_oid],
    );
    assert_eq!(fixture.rev_parse("HEAD"), parent_oid);

    let amend = fixture.success(
        &fixture.repo,
        &[
            "commit",
            "--amend",
            "--no-edit",
            "--no-gpg-sign",
            "--no-verify",
        ],
    );
    assert!(
        String::from_utf8_lossy(&amend.stdout).contains("[main "),
        "amend should print a real commit summary for the rewritten HEAD\nstdout:\n{}",
        String::from_utf8_lossy(&amend.stdout)
    );

    let amended_oid = fixture.rev_parse("HEAD");
    assert_ne!(
        amended_oid, parent_oid,
        "clean commit --amend --no-edit must rewrite HEAD, not report success for an unchanged ref"
    );

    let amended_raw = fixture.cat_file("HEAD");
    let amended_tree = first_line_with(&amended_raw, "tree ")
        .strip_prefix("tree ")
        .expect("tree prefix");
    assert_eq!(
        amended_tree, tree,
        "clean amend should preserve the unchanged tree"
    );
    assert_eq!(
        stdout_trim(&fixture.success(&fixture.repo, &["log", "--pretty=%P", "-1"])),
        "",
        "amending a root commit should keep the replacement commit root"
    );
    assert_eq!(
        stdout_trim(&fixture.success(&fixture.repo, &["log", "-1", "--format=%s"])),
        "base message",
        "--no-edit should preserve the original subject"
    );

    let amended_committer = first_line_with(&amended_raw, "committer ");
    assert!(
        signature_timestamp(amended_committer) > future_timestamp,
        "clean amend should refresh the committer date beyond the replaced commit\nparent: {future_committer}\namended: {amended_committer}"
    );
}

fn verify_head_gpgsig_with_vault_pubkey(fixture: &CliFixture) {
    use pgp::composed::{Deserializable, DetachedSignature, SignedPublicKey};

    let pubkey_out = fixture.success(&fixture.repo, &["config", "get", "vault.gpg.pubkey"]);
    let pubkey_armor = String::from_utf8(pubkey_out.stdout).expect("utf8 pubkey");
    let (pubkey, _) = SignedPublicKey::from_armor_single(pubkey_armor.as_bytes())
        .expect("parse vault.gpg.pubkey");

    let raw_out = fixture.success(&fixture.repo, &["cat-file", "commit", "HEAD"]);
    let raw_commit = String::from_utf8(raw_out.stdout).expect("utf8 commit");
    let (headers, body) = raw_commit
        .split_once("\n\n")
        .expect("commit object has headers and body");

    let mut unsigned_headers: Vec<&str> = Vec::new();
    let mut armor_lines: Vec<&str> = Vec::new();
    let mut in_gpgsig = false;
    for line in headers.lines() {
        if let Some(first) = line.strip_prefix("gpgsig ") {
            in_gpgsig = true;
            armor_lines.push(first);
        } else if in_gpgsig {
            if let Some(cont) = line.strip_prefix(' ') {
                armor_lines.push(cont);
            } else {
                in_gpgsig = false;
                unsigned_headers.push(line);
            }
        } else {
            unsigned_headers.push(line);
        }
    }
    assert!(
        !armor_lines.is_empty(),
        "expected gpgsig header in amended commit:\n{raw_commit}"
    );
    let armor = format!("{}\n", armor_lines.join("\n"));
    let payload = format!("{}\n\n{}", unsigned_headers.join("\n"), body);
    let (sig, _) =
        DetachedSignature::from_armor_single(armor.as_bytes()).expect("parse embedded gpgsig");
    let ok = sig.verify(&pubkey, payload.as_bytes()).is_ok()
        || pubkey
            .public_subkeys
            .iter()
            .any(|sub| sig.verify(sub, payload.as_bytes()).is_ok());
    assert!(
        ok,
        "amended commit gpgsig must verify against repository vault.gpg.pubkey"
    );
}

/// CS-04 AC1–AC4, AC8 (#770): `--amend` always drops the replaced commit's
/// `gpgsig` header and only re-signs when the current invocation's signing
/// decision is enabled (`-S`, `commit.gpgSign=true`, or `vault.signing=true`).
#[test]
fn amend_drops_old_gpgsig_unless_resigned() {
    let fixture = CliFixture::new();
    fs::create_dir_all(&fixture.repo).expect("create repo dir");
    fixture.success(
        &fixture.root,
        &["init", fixture.repo.to_str().expect("utf8 repo")],
    );
    fixture.success(&fixture.repo, &["config", "set", "user.name", "Amend Test"]);
    fixture.success(
        &fixture.repo,
        &["config", "set", "user.email", "amend@example.com"],
    );
    fixture.success(&fixture.repo, &["config", "set", "vault.signing", "true"]);

    fs::write(fixture.repo.join("file.txt"), "hello\n").expect("write file");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["commit", "-m", "initial signed"]);
    verify_head_gpgsig_with_vault_pubkey(&fixture);

    // Unset vault.signing so signing is not active by default.
    fixture.success(&fixture.repo, &["config", "unset", "vault.signing"]);

    // AC1: unsigned amend drops old gpgsig.
    fixture.success(&fixture.repo, &["commit", "--amend", "-m", "x"]);
    let raw_ac1 = fixture.cat_file("HEAD");
    assert!(
        !raw_ac1.contains("\ngpgsig ") && !raw_ac1.starts_with("gpgsig "),
        "AC1: unsigned amend must drop old gpgsig:\n{raw_ac1}"
    );

    // Re-seed signed HEAD, then AC2: vault.signing=true with --no-gpg-sign drops old gpgsig.
    fixture.success(&fixture.repo, &["config", "set", "vault.signing", "true"]);
    fixture.success(&fixture.repo, &["commit", "--amend", "-m", "resigned"]);
    verify_head_gpgsig_with_vault_pubkey(&fixture);
    fixture.success(
        &fixture.repo,
        &["commit", "--amend", "--no-gpg-sign", "-m", "y"],
    );
    let raw_ac2 = fixture.cat_file("HEAD");
    assert!(
        !raw_ac2.contains("\ngpgsig ") && !raw_ac2.starts_with("gpgsig "),
        "AC2: --amend --no-gpg-sign must drop old gpgsig even with vault.signing=true:\n{raw_ac2}"
    );

    // AC3: unset vault.signing + --amend -S signs the new payload.
    fixture.success(&fixture.repo, &["config", "unset", "vault.signing"]);
    fixture.success(&fixture.repo, &["commit", "--amend", "-S", "-m", "z"]);
    verify_head_gpgsig_with_vault_pubkey(&fixture);

    // AC4: commit.gpgSign=true + --amend signs the new payload.
    fixture.success(&fixture.repo, &["config", "set", "commit.gpgSign", "true"]);
    fixture.success(&fixture.repo, &["commit", "--amend", "-m", "w"]);
    verify_head_gpgsig_with_vault_pubkey(&fixture);

    // AC8: unset commit.gpgSign, set vault.signing=true + --amend signs the new payload.
    fixture.success(&fixture.repo, &["config", "unset", "commit.gpgSign"]);
    fixture.success(&fixture.repo, &["config", "set", "vault.signing", "true"]);
    fixture.success(&fixture.repo, &["commit", "--amend", "-m", "v"]);
    verify_head_gpgsig_with_vault_pubkey(&fixture);
}

/// CS-04 AC5–AC7 (#770): `--amend --no-edit --date=<newtick>` matches Git's
/// `t7501-commit-basic-functionality.sh` "amend commit to fix date" — only the
/// author timestamp/timezone changes, committer reflects current env, and all
/// other commit object bytes stay identical.
#[test]
fn amend_date_matches_t7501_fix_date() {
    let fixture = CliFixture::new();
    fixture.init_repo();

    fs::write(fixture.repo.join("a.txt"), "initial\n").expect("write a.txt");
    fixture.success(&fixture.repo, &["add", "a.txt"]);

    let init_commit = fixture
        .command(
            &fixture.repo,
            &["commit", "-m", "fix date base", "--no-verify"],
        )
        .env("GIT_AUTHOR_NAME", "Author Original")
        .env("GIT_AUTHOR_EMAIL", "author.orig@example.com")
        .env("GIT_AUTHOR_DATE", "1112911993 -0700")
        .env("GIT_COMMITTER_NAME", "Committer Initial")
        .env("GIT_COMMITTER_EMAIL", "committer.init@example.com")
        .env("GIT_COMMITTER_DATE", "1112912053 -0700")
        .output()
        .expect("initial commit");
    assert!(
        init_commit.status.success(),
        "initial commit failed: {}",
        String::from_utf8_lossy(&init_commit.stderr)
    );
    let raw_before = fixture.cat_file("HEAD");

    let new_tick = "1112912653 -0700";
    let amend = fixture
        .command(
            &fixture.repo,
            &[
                "commit",
                "--amend",
                "--no-edit",
                "--no-verify",
                "--date",
                new_tick,
            ],
        )
        // Supply a distinct GIT_AUTHOR_* to prove `--amend --date` keeps original author name/email.
        .env("GIT_AUTHOR_NAME", "Wrong Env Author")
        .env("GIT_AUTHOR_EMAIL", "wrong@example.com")
        .env("GIT_AUTHOR_DATE", "1112999999 +0000")
        .env("GIT_COMMITTER_NAME", "Committer Amended")
        .env("GIT_COMMITTER_EMAIL", "committer.amend@example.com")
        .env("GIT_COMMITTER_DATE", "1112912713 -0700")
        .output()
        .expect("amend commit with --date");
    assert!(
        amend.status.success(),
        "amend --no-edit --date failed: {}",
        String::from_utf8_lossy(&amend.stderr)
    );
    let raw_after = fixture.cat_file("HEAD");

    // AC5: author line keeps original name/email and replaces timestamp + tz with new_tick.
    assert_eq!(
        first_line_with(&raw_after, "author "),
        format!("author Author Original <author.orig@example.com> {new_tick}"),
        "AC5: author line mismatch\nbefore:\n{raw_before}\nafter:\n{raw_after}"
    );

    // AC6: committer line equals current fixed GIT_COMMITTER_*.
    assert_eq!(
        first_line_with(&raw_after, "committer "),
        "committer Committer Amended <committer.amend@example.com> 1112912713 -0700",
        "AC6: committer line mismatch\nafter:\n{raw_after}"
    );

    // AC7: commit objects minus author and committer lines are byte-for-byte identical.
    let strip_ident_lines = |raw: &str| -> String {
        raw.split_inclusive('\n')
            .filter(|line| !line.starts_with("author ") && !line.starts_with("committer "))
            .collect()
    };
    assert_eq!(
        strip_ident_lines(&raw_after),
        strip_ident_lines(&raw_before),
        "AC7: commit object outside author/committer lines must be byte-identical"
    );
}

/// CS-20 AC1–AC5 (#779): `libra commit --amend` (including
/// `-a --reset-author --amend --no-edit` and `--amend -m x`) must leave the
/// index consistent with the new `HEAD` so `status --porcelain` is empty and
/// an immediate `libra switch` / `libra checkout` to another branch succeeds,
/// while a real unstaged edit on a conflicting path is still refused with the
/// pre-existing stable error code.
#[test]
fn amend_does_not_leave_index_dirty_for_checkout() {
    // Baseline error code measured on `switch.rs::plan_two_way_switch` for a
    // conflicting local modification on `f` (`StableErrorCode::ConflictOperationBlocked`).
    const EXPECTED_DIRTY_SWITCH_ERROR_CODE: &str = "LBR-CONFLICT-002";

    fn setup_two_branch_repo() -> CliFixture {
        let fixture = CliFixture::new();
        fixture.init_repo();

        fs::write(fixture.repo.join("f"), "base-f\n").expect("write f");
        fs::write(fixture.repo.join("g"), "base-g\n").expect("write g");
        fixture.success(&fixture.repo, &["add", "f", "g"]);
        fixture.success(
            &fixture.repo,
            &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
        );

        // Create branch `other` with different content in `f`.
        fixture.success(&fixture.repo, &["switch", "-c", "other"]);
        fs::write(fixture.repo.join("f"), "other-f\n").expect("write other f");
        fixture.success(&fixture.repo, &["add", "f"]);
        fixture.success(
            &fixture.repo,
            &["commit", "--no-gpg-sign", "--no-verify", "-m", "other f"],
        );

        // Return to `main` and make a commit changing `f` so `main` and `other`
        // diverge on `f`.
        fixture.success(&fixture.repo, &["switch", "main"]);
        fs::write(fixture.repo.join("f"), "main-f\n").expect("write main f");
        fixture.success(&fixture.repo, &["add", "f"]);
        fixture.success(
            &fixture.repo,
            &["commit", "--no-gpg-sign", "--no-verify", "-m", "main f"],
        );
        fixture
    }

    // AC1 & AC3: modify & stage `g`, run `commit -a --reset-author --amend --no-edit`,
    // then verify `status --porcelain` is empty and `switch other` succeeds.
    let f1 = setup_two_branch_repo();
    fs::write(f1.repo.join("g"), "amended-g-ac1\n").expect("modify g");
    f1.success(&f1.repo, &["add", "g"]);
    f1.success(
        &f1.repo,
        &[
            "commit",
            "-a",
            "--reset-author",
            "--amend",
            "--no-edit",
            "--no-gpg-sign",
            "--no-verify",
        ],
    );
    let status1 = stdout_trim(&f1.success(&f1.repo, &["status", "--porcelain"]));
    assert!(
        status1.is_empty(),
        "AC1: status --porcelain must be empty after -a --reset-author --amend --no-edit, got:\n{status1}"
    );
    f1.success(&f1.repo, &["switch", "other"]);
    assert_eq!(
        fs::read_to_string(f1.repo.join("f")).expect("read f on other"),
        "other-f\n",
        "AC3: switch other must check out other's content for f"
    );

    // AC2 & AC4: modify & stage `g`, run `commit --amend -m x`, verify
    // `status --porcelain` is empty and `checkout other` succeeds.
    let f2 = setup_two_branch_repo();
    fs::write(f2.repo.join("g"), "amended-g-ac2\n").expect("modify g");
    f2.success(&f2.repo, &["add", "g"]);
    f2.success(
        &f2.repo,
        &[
            "commit",
            "--amend",
            "-m",
            "x",
            "--no-gpg-sign",
            "--no-verify",
        ],
    );
    let status2 = stdout_trim(&f2.success(&f2.repo, &["status", "--porcelain"]));
    assert!(
        status2.is_empty(),
        "AC2: status --porcelain must be empty after --amend -m x, got:\n{status2}"
    );
    f2.success(&f2.repo, &["checkout", "other"]);
    assert_eq!(
        fs::read_to_string(f2.repo.join("f")).expect("read f after checkout other"),
        "other-f\n",
        "AC4: checkout other must check out other's content for f"
    );

    // AC5: real unstaged edit on conflicting file `f` must still fail
    // `libra switch other` with the unchanged stable error code.
    let f3 = setup_two_branch_repo();
    fs::write(f3.repo.join("g"), "amended-g-ac5\n").expect("modify g");
    f3.success(&f3.repo, &["add", "g"]);
    f3.success(
        &f3.repo,
        &[
            "commit",
            "--amend",
            "-m",
            "x",
            "--no-gpg-sign",
            "--no-verify",
        ],
    );
    fs::write(f3.repo.join("f"), "unstaged-dirty-f\n").expect("dirty f");
    let switch_fail = f3
        .command(&f3.repo, &["switch", "other"])
        .env("LIBRA_ERROR_JSON", "1")
        .output()
        .expect("run switch other with dirty f");
    assert!(
        !switch_fail.status.success(),
        "AC5: switch other must fail when f has a real unstaged modification"
    );
    let stderr_json = String::from_utf8_lossy(&switch_fail.stderr);
    let json_line = stderr_json
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or_else(|| panic!("AC5: expected JSON error line in stderr:\n{stderr_json}"));
    let parsed: serde_json::Value = serde_json::from_str(json_line)
        .unwrap_or_else(|e| panic!("AC5: expected valid JSON error line ({e}):\n{stderr_json}"));
    assert_eq!(
        parsed["error_code"].as_str(),
        Some(EXPECTED_DIRTY_SWITCH_ERROR_CODE),
        "AC5: dirty switch stable error_code mismatch:\n{stderr_json}"
    );
}
