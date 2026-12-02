mod matrix_alignment_support;

use std::{fs, process::Command};

use matrix_alignment_support::{
    assert_contains, cli_commands, command_development_public_commands,
    command_development_unpublished_docs, compatibility_commands, declared_cargo_targets,
    declared_features, plan_features, plan_test_targets, quarantine_tests, read_repo_file,
    repo_root,
};

#[test]
fn compatibility_matrix_matches_cli_commands() {
    let cli = cli_commands();
    let compat = compatibility_commands();
    let missing = cli.difference(&compat).cloned().collect::<Vec<_>>();
    let extra = compat.difference(&cli).cloned().collect::<Vec<_>>();

    assert!(
        missing.is_empty() && extra.is_empty(),
        "COMPATIBILITY.md top-level command matrix is out of sync with src/cli.rs::Commands.\nmissing from COMPATIBILITY.md: {missing:?}\nlisted in COMPATIBILITY.md but absent from src/cli.rs::Commands: {extra:?}"
    );
}

#[test]
fn send_email_policy_is_explicit_and_non_sending() {
    assert!(
        !cli_commands().contains("send-email"),
        "P2-04 / D19 requires send-email to remain absent until a reviewed transport RFC lands"
    );

    let outside_repo = tempfile::tempdir().expect("create no-repository send-email test directory");
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["send-email", "--dry-run", "0001-example.patch"])
        .current_dir(outside_repo.path())
        .output()
        .expect("run libra send-email negative-path guard");
    assert_eq!(
        output.status.code(),
        Some(129),
        "an absent send-email command must use the stable CLI-error exit"
    );
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &diagnostic,
        "'send-email' is not a libra command",
        "send-email runtime rejection",
    );
    assert_contains(
        &diagnostic,
        "LBR-CLI-001",
        "send-email stable runtime error code",
    );

    let compat = read_repo_file("COMPATIBILITY.md");
    assert_contains(
        &compat,
        "| send-email | unsupported | P2-04 / D19 policy:",
        "COMPATIBILITY.md absent-command matrix",
    );
    assert_contains(
        &compat,
        "never reads `sendemail.*` configuration, SMTP credentials, or contacts a mail server",
        "COMPATIBILITY.md no-network boundary",
    );

    let user_doc = read_repo_file("docs/commands/send-email.md");
    for needle in [
        "Libra does not implement SMTP",
        "git send-email --dry-run",
        "LBR-CLI-001",
    ] {
        assert_contains(&user_doc, needle, "docs/commands/send-email.md");
    }

    let zh_user_doc = read_repo_file("docs/commands/zh-CN/send-email.md");
    for needle in [
        "Libra 不实现 SMTP 投递",
        "git send-email --dry-run",
        "LBR-CLI-001",
    ] {
        assert_contains(&zh_user_doc, needle, "docs/commands/zh-CN/send-email.md");
    }

    let development_doc = read_repo_file("docs/development/commands/send-email.md");
    assert_contains(
        &development_doc,
        "No `Commands::SendEmail` variant",
        "docs/development/commands/send-email.md",
    );
    assert_contains(
        &read_repo_file("docs/development/commands/_compatibility.md"),
        "### D19：`send-email` SMTP 传输",
        "send-email governance decision",
    );
}

#[test]
fn command_development_readme_matches_public_cli_surface() {
    let cli = cli_commands();
    let compat = compatibility_commands();
    let public_docs = command_development_public_commands();
    let unpublished_docs = command_development_unpublished_docs();

    let missing_from_docs = cli.difference(&public_docs).cloned().collect::<Vec<_>>();
    let extra_in_docs = public_docs.difference(&cli).cloned().collect::<Vec<_>>();
    let unpublished_but_public = unpublished_docs
        .intersection(&cli)
        .cloned()
        .collect::<Vec<_>>();
    let unpublished_but_compatible = unpublished_docs
        .intersection(&compat)
        .cloned()
        .collect::<Vec<_>>();

    assert!(
        missing_from_docs.is_empty()
            && extra_in_docs.is_empty()
            && unpublished_but_public.is_empty()
            && unpublished_but_compatible.is_empty(),
        "docs/development/commands/README.md command tables are out of sync with src/cli.rs::Commands and COMPATIBILITY.md.\nmissing public docs: {missing_from_docs:?}\nextra public docs: {extra_in_docs:?}\nunpublished docs exposed in CLI: {unpublished_but_public:?}\nunpublished docs exposed in COMPATIBILITY.md: {unpublished_but_compatible:?}"
    );

    for command in public_docs.union(&unpublished_docs) {
        // agent/code development docs live under docs/development/tracing/ since the
        // 932c3a0 reorganization; their README rows link there instead of this directory.
        let relative = if command == "agent" || command == "code" {
            format!("docs/development/tracing/{command}.md")
        } else {
            format!("docs/development/commands/{command}.md")
        };
        let path = repo_root().join(&relative);
        assert!(
            path.is_file(),
            "command development README links to missing document: {}",
            path.display()
        );
    }
}

#[test]
fn integration_test_plan_references_existing_targets_and_features() {
    let repo = repo_root();
    let cargo_targets = declared_cargo_targets();
    let missing_targets = plan_test_targets()
        .into_iter()
        .filter(|target| {
            !repo.join(format!("tests/{target}.rs")).is_file() && !cargo_targets.contains(target)
        })
        .collect::<Vec<_>>();
    let features = declared_features();
    let missing_features = plan_features()
        .into_iter()
        .filter(|feature| !features.contains(feature))
        .collect::<Vec<_>>();

    assert!(
        missing_targets.is_empty() && missing_features.is_empty(),
        "integration-test-plan.md references unknown targets or features\nunknown targets: {missing_targets:?}\nunknown features: {missing_features:?}"
    );

    for test in quarantine_tests() {
        let (target, test_fn) = test
            .split_once("::")
            .unwrap_or_else(|| panic!("quarantine test must use target::fn: {test}"));
        let path = repo.join(format!("tests/{target}.rs"));
        assert!(path.is_file(), "quarantine target file is missing: {test}");
        let body = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("read {}: {error}", path.display());
        });
        assert!(
            body.contains(&format!("fn {test_fn}")),
            "quarantine test function is missing: {test}"
        );
    }
}

#[test]
fn docs_consistency_covers_code_command_router_contracts() {
    let code_doc = read_repo_file("docs/commands/code.md");
    let code_control_doc = read_repo_file("docs/commands/code-control.md");
    let zh_code_doc = read_repo_file("docs/commands/zh-CN/code.md");
    let workflow = read_repo_file(".github/workflows/base.yml");
    let compatibility = read_repo_file("COMPATIBILITY.md");
    let development_readme = read_repo_file("docs/development/commands/README.md");

    for (path, body) in [
        ("docs/commands/code.md", &code_doc),
        ("docs/commands/code-control.md", &code_control_doc),
        ("docs/commands/zh-CN/code.md", &zh_code_doc),
    ] {
        assert!(
            body.contains("## Examples") || body.contains("## Common Commands"),
            "{path} must keep an Examples / Common Commands heading"
        );
        assert!(
            !body.contains("/api/code"),
            "{path} must not document a live /api/code surface"
        );
    }
    assert_contains(&code_doc, "has been removed", "docs/commands/code.md");
    assert_contains(&code_doc, "libra agent", "docs/commands/code.md");
    assert_contains(
        &code_control_doc,
        "is now gone",
        "docs/commands/code-control.md",
    );

    assert!(
        !compatibility
            .lines()
            .any(|line| line.starts_with("| code |")),
        "COMPATIBILITY.md must not keep a live top-level `code` row"
    );
    assert!(
        !development_readme.contains("[`code`]("),
        "docs/development/commands/README.md must not list `code` as a public command"
    );

    assert_contains(
        &workflow,
        "Check Rustdoc intra-doc links",
        ".github/workflows/base.yml",
    );
    assert_contains(
        &workflow,
        "RUSTDOCFLAGS=\"-D rustdoc::broken_intra_doc_links\" cargo doc --no-deps --all-features",
        ".github/workflows/base.yml",
    );
    assert!(
        !workflow.contains("paths-ignore:"),
        ".github/workflows/base.yml must run the compatibility guards for workflow and command-documentation-only pull requests",
    );
}

#[test]
fn w203_revision_receipt_and_network_boundary_stay_aligned() {
    // RC-23: executor SCC (code.rs / web / runtime / workspace_snapshot)
    // is gone. Keep the surviving docs + session JSONL pins; do not
    // `read_repo_file` deleted sources.
    for gone in [
        "src/command/code.rs",
        "src/internal/ai/runtime/phase1.rs",
        "src/internal/ai/workspace_snapshot.rs",
        "src/internal/ai/web/sse_wire.rs",
        "src/internal/ai/web/web_admission.rs",
        "src/internal/ai/web/code_ui.rs",
        "src/internal/ai/web/headless.rs",
        "crates/libra-ai/src/runtime/phase1.rs",
        "crates/libra-ai/src/workspace_snapshot.rs",
        "crates/libra-ai/src/web/sse_wire.rs",
        "crates/libra-ai/src/web/web_admission.rs",
        "crates/libra-ai/src/web/code_ui.rs",
        "crates/libra-ai/src/web/headless.rs",
        "tests/ai_code_ui_wire_test.rs",
        "tests/ai_code_ui_headless_test.rs",
        "tests/code_ui_scenarios.rs",
    ] {
        assert!(
            !repo_root().join(gone).exists(),
            "{gone} must stay deleted after RC-23"
        );
    }

    let code_doc = read_repo_file("docs/commands/code.md");
    let zh_code_doc = read_repo_file("docs/commands/zh-CN/code.md");
    let error_codes = read_repo_file("docs/error-codes.md");
    let jsonl = read_repo_file("crates/libra-ai/src/session/jsonl.rs");
    let compatibility = read_repo_file("COMPATIBILITY.md");

    for (path, body) in [
        ("docs/commands/code.md", &code_doc),
        ("docs/commands/zh-CN/code.md", &zh_code_doc),
    ] {
        assert!(
            body.contains("## Examples") || body.contains("## Common Commands"),
            "{path} must keep an Examples heading after the public Code CLI was removed"
        );
        assert!(
            !body.contains("/api/code")
                && !body.contains("PLAN_EXECUTION_NOT_AVAILABLE")
                && !body.contains("intent_revision"),
            "{path} must not keep a live Code product contract"
        );
    }
    assert_contains(&code_doc, "has been removed", "docs/commands/code.md");
    assert_contains(&zh_code_doc, "已移除", "docs/commands/zh-CN/code.md");

    assert_contains(
        &jsonl,
        "pub sidecar_digest: String",
        "digest-only IntentRevisionRecovery schema",
    );
    assert_contains(
        &jsonl,
        "intent_revision_consumption: Option<IntentRevisionConsumption>",
        "additive consumption receipt schema",
    );
    for needle in [
        "file.try_lock()",
        "options.custom_flags(libc::O_NOFOLLOW)",
        "code_workflow_append_lock_path_matches_file",
        "latest_recoverable_intent_revision_attempt_before_claim",
        "validated_intent_revision_consumption_receipts(replay)",
        "struct ValidatedIntentRevisionReceiptIndex",
        "fn source_terminals(",
        "fn exact_source_terminal(",
        "fn receipts(",
        "fn exact_receipt_for_source(",
        "fn committed_consumer_status(",
        "fn claimed_intent_revision_consumer_status(",
    ] {
        assert_contains(&jsonl, needle, "W2-03 crash-recovery authority");
    }

    assert!(
        !compatibility
            .lines()
            .any(|line| line.starts_with("| code |")),
        "COMPATIBILITY.md must not keep a public `| code |` row after the Code CLI was removed"
    );

    for (needle, description) in [
        (
            "| `PLAN_EXECUTION_NOT_AVAILABLE` | `409` |",
            "docs/error-codes.md public 409 row",
        ),
        (
            "| `PHASE1_WORKSPACE_CHANGED` | `409` |",
            "docs/error-codes.md drift row",
        ),
        (
            "| `PLAN_REVISION_NOTE_REQUIRED` | `400` |",
            "docs/error-codes.md revision-note row",
        ),
        (
            "| `SESSION_BUSY` | `409` |",
            "docs/error-codes.md revision admission row",
        ),
        (
            "| `INVALID_QUERY_PARAM` | `400` |",
            "docs/error-codes.md revision size row",
        ),
    ] {
        assert_contains(&error_codes, needle, description);
    }
}

#[test]
fn web_build_job_enforces_ignored_static_export_lifecycle() {
    // plan-20260920 RC-30: the `web-check`/`compat-web-check` job was removed
    // with the Code UI surface, so the guard now pins the removal instead of
    // the retired static-export lifecycle.
    let workflow = read_repo_file(".github/workflows/base.yml");
    for forbidden in [
        "compat-web-check",
        "test -f web/out/index.html",
        "git ls-files --error-unmatch -- web/out",
        "git check-ignore -q web/out/index.html",
    ] {
        assert!(
            !workflow.contains(forbidden),
            ".github/workflows/base.yml must not keep the removed web-check step: {forbidden}"
        );
    }
    assert!(
        !repo_root().join("scripts").exists(),
        "scripts directory should be removed"
    );
}

#[test]
fn lfs_compatibility_docs_use_current_attributes_filename() {
    for path in [
        "COMPATIBILITY.md",
        "docs/development/commands/_compatibility.md",
        "docs/development/commands/_compatibility.md",
    ] {
        let body = read_repo_file(path);
        assert!(
            body.contains(".libra_attributes"),
            "{path} must mention the current Libra attributes filename"
        );
        assert!(
            !body.contains(".libraattributes"),
            "{path} must not mention the retired .libraattributes spelling"
        );
    }
}

#[test]
fn compatibility_governance_roadmap_marks_current_surfaces_without_batch_status() {
    let governance = read_repo_file("docs/development/commands/_compatibility.md");

    for row in [
        "| merge | partial | partial | fast-forward, single-head three-way, and multi-head octopus merge supported; `-s ours`, `-X ours/theirs`, unrelated-history opt-in, and CLI/config merge shortlogs supported; other strategies/options deferred |",
        "| pull | partial | partial | fetch + fast-forward/three-way merge supported; `pull.rebase`/`branch.<name>.rebase`/`pull.ff` defaults are config-aware with local/global decryption, system-scope skip, and explicit unsupported diagnostics for interactive/rebase-merges modes; advanced strategy flags still partial |",
        "| push | partial | partial | branch/tag update, multi-refspec, delete, `--tags`, and `--mirror` supported; local file remote rejected intentionally |",
        "| checkout | partial | partial | visible branch compatibility surface including worktree-scoped `checkout -` previous-target toggling shared with `switch -`, `-b`/`-B <branch> [<start-point>]` symbolic-HEAD branch creation, `--orphan <branch>` unborn root branch creation (start-point currently rejected), plus explicit `checkout -- <path>` restoration alias; prefer `switch` / `restore` |",
    ] {
        assert!(
            governance.contains(row),
            "compatibility governance roadmap must retain completed row: {row}"
        );
    }

    // Match batch IDs as tokens, including in C7-C9 ranges. AC7 is an acceptance criterion.
    for token in governance.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        assert!(
            !matches!(token, "C7" | "C8" | "C9"),
            "governance roadmap must not retain batch status marker: {token}"
        );
    }
    for removed in ["批次状态", "C7-C9 后续补录"] {
        assert!(
            !governance.contains(removed),
            "governance roadmap must not retain batch status marker: {removed}"
        );
    }
}
// A successful Cargo process can select zero tests. Exercise the workflow's
// actual shell step with a private stub rather than accepting its exit alone.

mod sc01_support {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        process::{Command, Output},
    };

    use sha2::{Digest, Sha256};

    pub const SC01_ARGVS: &[&[&str]] = &[
        &["sparse-checkout", "init", "--no-cone"],
        &["sparse-checkout", "set", "a"],
        &["sparse-checkout", "--help"],
    ];

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum EntryKind {
        Dir,
        File(String),
        Symlink(PathBuf),
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SnapshotEntry {
        pub kind: EntryKind,
        pub mode: Option<u32>,
    }

    pub fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, SnapshotEntry> {
        let mut out = BTreeMap::new();
        if !root.exists() {
            return out;
        }
        collect_snapshot(root, root, &mut out);
        out
    }

    fn collect_snapshot(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, SnapshotEntry>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                Some(meta.permissions().mode() & 0o7777)
            };
            #[cfg(not(unix))]
            let mode = None;

            let kind = if meta.file_type().is_symlink() {
                EntryKind::Symlink(fs::read_link(&path).expect("read_link"))
            } else if meta.is_dir() {
                collect_snapshot(root, &path, out);
                EntryKind::Dir
            } else {
                let bytes = fs::read(&path).expect("read file for snapshot");
                let digest = format!("{:x}", Sha256::digest(&bytes));
                EntryKind::File(digest)
            };
            out.insert(rel, SnapshotEntry { kind, mode });
        }
    }

    pub struct ScFixture {
        _work_guard: tempfile::TempDir,
        _home_guard: tempfile::TempDir,
        pub work_dir: PathBuf,
        pub home_dir: PathBuf,
    }

    impl ScFixture {
        pub fn non_repo() -> Self {
            let work_guard = tempfile::tempdir().expect("create non-repo tempdir");
            let home_guard = tempfile::tempdir().expect("create isolated home tempdir");
            let work_dir = work_guard.path().to_path_buf();
            let home_dir = home_guard.path().to_path_buf();
            fs::write(work_dir.join("note.txt"), b"untouched\n").expect("seed non-repo file");
            Self {
                _work_guard: work_guard,
                _home_guard: home_guard,
                work_dir,
                home_dir,
            }
        }

        pub fn repo() -> Self {
            let work_guard = tempfile::tempdir().expect("create repo tempdir");
            let home_guard = tempfile::tempdir().expect("create isolated home tempdir");
            let work_dir = work_guard.path().to_path_buf();
            let home_dir = home_guard.path().to_path_buf();
            let fixture = Self {
                _work_guard: work_guard,
                _home_guard: home_guard,
                work_dir,
                home_dir,
            };

            let init = fixture.run(&["init"], false);
            assert!(
                init.status.success(),
                "init failed: {}",
                String::from_utf8_lossy(&init.stderr)
            );
            let cfg_name = fixture.run(&["config", "user.name", "SC Test"], false);
            assert!(cfg_name.status.success());
            let cfg_email = fixture.run(&["config", "user.email", "sc@example.test"], false);
            assert!(cfg_email.status.success());
            fs::write(fixture.work_dir.join("tracked.txt"), b"hello\n").expect("write tracked.txt");
            let add = fixture.run(&["add", "tracked.txt"], false);
            assert!(add.status.success());
            let commit = fixture.run(&["commit", "-m", "initial", "--no-verify"], false);
            assert!(
                commit.status.success(),
                "commit failed: {}",
                String::from_utf8_lossy(&commit.stderr)
            );
            fixture
        }

        pub fn run(&self, args: &[&str], fine_exit_codes: bool) -> Output {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
            cmd.args(args)
                .current_dir(&self.work_dir)
                .env_remove("LIBRA_FINE_EXIT_CODES")
                .env_remove("LIBRA_OUTPUT")
                .env_remove("NO_COLOR")
                .env_remove("CLICOLOR")
                .env_remove("CLICOLOR_FORCE")
                .env("HOME", &self.home_dir)
                .env("XDG_CONFIG_HOME", self.home_dir.join(".config"))
                .env("LIBRA_HOME", self.home_dir.join(".libra-home"))
                .env(
                    "LIBRA_CONFIG_GLOBAL_DB",
                    self.home_dir.join("global-config.db"),
                )
                .env(
                    "LIBRA_CONFIG_SYSTEM_DB",
                    self.home_dir.join("system-config.db"),
                );
            if fine_exit_codes {
                cmd.env("LIBRA_FINE_EXIT_CODES", "1");
            }
            cmd.output().expect("execute libra binary")
        }
    }

    pub fn prepend<'a>(prefix: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
        let mut out = Vec::with_capacity(rest.len() + 1);
        out.push(prefix);
        out.extend_from_slice(rest);
        out
    }

    pub fn parse_json_stderr(output: &Output) -> serde_json::Value {
        let stderr = String::from_utf8_lossy(&output.stderr);
        serde_json::from_str(stderr.trim())
            .unwrap_or_else(|err| panic!("expected JSON stderr, got error {err}: {stderr}"))
    }

    pub fn assert_declined_hit(output: &Output, label: &str) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(128),
            "{label}: expected exit 128, stderr={stderr}"
        );
        assert!(
            stderr.contains("LBR-UNSUPPORTED-001"),
            "{label}: expected LBR-UNSUPPORTED-001, stderr={stderr}"
        );
    }
}

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use sc01_support::{
    SC01_ARGVS, ScFixture, SnapshotEntry, assert_declined_hit, parse_json_stderr, prepend,
    snapshot_tree,
};

#[test]
fn sc01_a01() {
    let fixture = ScFixture::repo();
    let output = fixture.run(&["sparse-checkout", "init", "--no-cone"], false);
    assert_declined_hit(&output, "A01 in-repo init --no-cone");
}

#[test]
fn sc01_a02() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["sparse-checkout", "init", "--no-cone"], false);
    assert_declined_hit(&output, "A02 non-repo init --no-cone");
}

#[test]
fn sc01_a03() {
    let fixture = ScFixture::repo();
    let output = fixture.run(&["sparse-checkout", "set", "a"], false);
    assert_declined_hit(&output, "A03 in-repo set a");
}

#[test]
fn sc01_a04() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["sparse-checkout", "set", "a"], false);
    assert_declined_hit(&output, "A04 non-repo set a");
}

#[test]
fn sc01_a05() {
    let fixture = ScFixture::repo();
    let output = fixture.run(&["sparse-checkout", "--help"], false);
    assert_declined_hit(&output, "A05 in-repo --help");
}

#[test]
fn sc01_a06() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["sparse-checkout", "--help"], false);
    assert_declined_hit(&output, "A06 non-repo --help");
}

#[test]
fn sc01_a07() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, false);
            assert_eq!(
                output.status.code(),
                Some(128),
                "A07 default exit for {argv:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn sc01_a08() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, true);
            assert_eq!(
                output.status.code(),
                Some(8),
                "A08 fine exit for {argv:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn sc01_a09() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("LBR-UNSUPPORTED-001"),
                "A09 stderr missing LBR-UNSUPPORTED-001 for {argv:?}: {stderr}"
            );
        }
    }
}

#[test]
fn sc01_a10() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or_default();
            assert!(
                first_line.contains("D10"),
                "A10 main message must reference D10 for {argv:?}: {first_line}"
            );
        }
    }
}

#[test]
fn sc01_a11() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or_default().to_lowercase();
            assert!(
                first_line.contains("does not materialize"),
                "A11 main message must state non-materialization for {argv:?}: {first_line}"
            );
        }
    }
}

#[test]
fn sc01_a12() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or_default();
            assert!(
                !first_line.contains("is not a libra command"),
                "A12 main message must not use unknown-command wording for {argv:?}: {first_line}"
            );
        }
    }
}

#[test]
fn sc01_a13() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains("similar subcommand") && !stderr.contains("did you mean"),
                "A13 must not emit misleading sparse-view similarity hint for {argv:?}: {stderr}"
            );
        }
    }
}

#[test]
fn sc01_a14() {
    let fixture = ScFixture::non_repo();
    let before_work = snapshot_tree(&fixture.work_dir);
    let before_home = snapshot_tree(&fixture.home_dir);
    for argv in SC01_ARGVS {
        for fine in [false, true] {
            let _ = fixture.run(argv, fine);
            let _ = fixture.run(&prepend("--json", argv), fine);
            let _ = fixture.run(&prepend("--machine", argv), fine);
        }
    }
    assert_eq!(snapshot_tree(&fixture.work_dir), before_work);
    assert_eq!(snapshot_tree(&fixture.home_dir), before_home);
}

#[test]
fn sc01_a15() {
    let fixture = ScFixture::repo();
    let filter_wt_index_objects = |snap: BTreeMap<PathBuf, SnapshotEntry>| {
        snap.into_iter()
            .filter(|(rel, _)| {
                !rel.starts_with(Path::new(".libra"))
                    || rel == Path::new(".libra/index")
                    || rel.starts_with(Path::new(".libra/objects"))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = filter_wt_index_objects(snapshot_tree(&fixture.work_dir));
    for argv in SC01_ARGVS {
        let _ = fixture.run(argv, false);
        let _ = fixture.run(&prepend("--json", argv), false);
        let _ = fixture.run(&prepend("--machine", argv), false);
    }
    let after = filter_wt_index_objects(snapshot_tree(&fixture.work_dir));
    assert_eq!(after, before);
}

#[test]
fn sc01_a16() {
    let fixture = ScFixture::repo();
    let before_work = snapshot_tree(&fixture.work_dir);
    let before_home = snapshot_tree(&fixture.home_dir);
    for argv in SC01_ARGVS {
        let _ = fixture.run(argv, false);
        let _ = fixture.run(&prepend("--json", argv), false);
        let _ = fixture.run(&prepend("--machine", argv), false);
    }
    assert_eq!(
        snapshot_tree(&fixture.work_dir),
        before_work,
        "repo SQLite/WAL/SHM and config must remain byte-identical"
    );
    assert_eq!(
        snapshot_tree(&fixture.home_dir),
        before_home,
        "isolated global config DB must remain byte-identical"
    );
}

#[test]
fn sc01_a17() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let _ = fixture.run(argv, false);
            let _ = fixture.run(&prepend("--json", argv), false);
            let _ = fixture.run(&prepend("--machine", argv), false);
        }
        for forbidden in [
            ".libra/info/sparse-checkout",
            ".libra/sparse-checkout",
            ".git/info/sparse-checkout",
            "sparse-checkout",
        ] {
            assert!(
                !fixture.work_dir.join(forbidden).exists(),
                "A17 forbidden sparse state file created: {forbidden}"
            );
        }
    }
}

#[test]
fn sc01_a18() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--json", argv), false);
            let json = parse_json_stderr(&output);
            assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
        }
    }
}

#[test]
fn sc01_a19() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            for (fine, expected) in [(false, 128), (true, 8)] {
                let output = fixture.run(&prepend("--json", argv), fine);
                let json = parse_json_stderr(&output);
                assert_eq!(output.status.code(), Some(expected));
                assert_eq!(json["exit_code"], expected);
            }
        }
    }
}

#[test]
fn sc01_a20() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--machine", argv), false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1, "machine stderr must be 1 line");
            let json = parse_json_stderr(&output);
            assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
        }
    }
}

#[test]
fn sc01_a21() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            for (fine, expected) in [(false, 128), (true, 8)] {
                let output = fixture.run(&prepend("--machine", argv), fine);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(stderr.lines().count(), 1, "machine stderr must be 1 line");
                let json = parse_json_stderr(&output);
                assert_eq!(output.status.code(), Some(expected));
                assert_eq!(json["exit_code"], expected);
            }
        }
    }
}

#[test]
fn sc01_a22() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["name-rev"], false);
    assert_eq!(output.status.code(), Some(129));
}

#[test]
fn sc01_a23() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["name-rev"], true);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn sc01_a24() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["name-rev"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LBR-CLI-001"),
        "A24 expected LBR-CLI-001, got: {stderr}"
    );
}

#[test]
fn sc01_a25() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["code"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`libra code` was removed"),
        "A25 missing code removal hint: {stderr}"
    );
}

#[test]
fn sc01_a26() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["usage"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`libra usage` was removed"),
        "A26 missing usage removal hint: {stderr}"
    );
}

#[test]
fn sc01_a27() {
    let fixture = ScFixture::non_repo();
    let output = fixture.run(&["publish"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`libra publish` was removed"),
        "A27 missing publish removal hint: {stderr}"
    );
}

#[test]
fn sc01_a28() {
    let fixture = ScFixture::repo();
    for argv in [
        &["status", "sparse-checkout"][..],
        &["log", "--grep=sparse-checkout"][..],
        &["rev-parse", "sparse-checkout"][..],
    ] {
        let output = fixture.run(argv, false);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("LBR-UNSUPPORTED-001"),
            "A28 non-top-level token {argv:?} must not trigger declined branch: {stderr}"
        );
    }
}

fn sc05_hints_from_json(output: &std::process::Output) -> Vec<String> {
    let json = parse_json_stderr(output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    json["hints"]
        .as_array()
        .expect("SC-05 hints must be a JSON array")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("each SC-05 hint must be a string")
                .to_string()
        })
        .collect()
}

#[test]
fn sc05_a01() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--json", argv), false);
            let hints = sc05_hints_from_json(&output);
            assert!(
                !hints.is_empty(),
                "SC-05 A01 requires a first hint for {argv:?}"
            );
            assert!(
                hints[0].contains("libra sparse-view set 'src/**' 'docs/**'"),
                "SC-05 A01 first hint must provide sparse-view set with patterns: {}",
                hints[0]
            );
        }
    }
}

#[test]
fn sc05_a02() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--json", argv), false);
            let hints = sc05_hints_from_json(&output);
            let first = hints[0].to_lowercase();
            assert!(
                first.contains("saves view config")
                    && first.contains("display output only")
                    && first.contains("does not materialize"),
                "SC-05 A02 first hint must clarify saved view config, display-only filtering, and non-materialization: {}",
                hints[0]
            );
        }
    }
}

#[test]
fn sc05_a03() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--json", argv), false);
            let hints = sc05_hints_from_json(&output);
            assert!(
                hints.len() >= 2,
                "SC-05 A03 requires a second hint for {argv:?}"
            );
            assert!(
                hints[1].contains("libra update-index --skip-worktree <tracked-path>")
                    && hints[1].to_lowercase().contains("already-tracked"),
                "SC-05 A03 second hint must provide update-index --skip-worktree with tracked path: {}",
                hints[1]
            );
        }
    }
}

#[test]
fn sc05_a04() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--json", argv), false);
            let hints = sc05_hints_from_json(&output);
            let second = hints[1].to_lowercase();
            assert!(
                hints[1].contains("libra add --sparse <tracked-path>")
                    && second.contains("index-only")
                    && second.contains("untracked paths fail"),
                "SC-05 A04 second hint must provide add --sparse and index boundary: {}",
                hints[1]
            );
        }
    }
}

#[test]
fn sc05_a05() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let json_output = fixture.run(&prepend("--json", argv), false);
            let hints = sc05_hints_from_json(&json_output);
            assert!(
                hints.len() <= 2,
                "SC-05 A05 allows at most two hints, got {}: {hints:?}",
                hints.len()
            );

            let human_output = fixture.run(argv, false);
            let stderr = String::from_utf8_lossy(&human_output.stderr);
            let hint_lines = stderr
                .lines()
                .filter(|line| line.starts_with("Hint:"))
                .count();
            assert!(
                hint_lines <= 2,
                "SC-05 A05 human stderr allows at most two Hint lines, got {hint_lines}: {stderr}"
            );
        }
    }
}

#[test]
fn sc05_a06() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SC01_ARGVS {
            let output = fixture.run(&prepend("--json", argv), false);
            let hints = sc05_hints_from_json(&output);
            assert!(
                hints
                    .iter()
                    .any(|hint| hint.contains("docs/commands/sparse-checkout.md")),
                "SC-05 A06 hints must link to sparse policy documentation: {hints:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Issue #552 SM-01 & SM-05: top-level `submodule` D1 refusal + bounded hints
// ---------------------------------------------------------------------------

const SM01_ARGVS: &[&[&str]] = &[
    &["submodule", "status"],
    &["submodule", "update", "--init"],
    &["submodule", "--help"],
];

fn sm_run(fixture: &ScFixture, args: &[&str], fine_exit_codes: bool) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(&fixture.work_dir)
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .env_remove("LIBRA_OUTPUT")
        .env_remove("LIBRA_LOG_FILE")
        .env_remove("LIBRA_ERROR_JSON")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .env("HOME", &fixture.home_dir)
        .env("XDG_CONFIG_HOME", fixture.home_dir.join(".config"))
        .env("LIBRA_HOME", fixture.home_dir.join(".libra-home"))
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            fixture.home_dir.join("global-config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            fixture.home_dir.join("system-config.db"),
        );
    if fine_exit_codes {
        cmd.env("LIBRA_FINE_EXIT_CODES", "1");
    }
    cmd.output().expect("execute libra binary")
}

#[test]
fn sm01_a01() {
    let fixture = ScFixture::repo();
    let output = sm_run(&fixture, &["submodule", "status"], false);
    assert_declined_hit(&output, "SM-01 A01 in-repo status");
}

#[test]
fn sm01_a02() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["submodule", "status"], false);
    assert_declined_hit(&output, "SM-01 A02 non-repo status");
}

#[test]
fn sm01_a03() {
    let fixture = ScFixture::repo();
    let output = sm_run(&fixture, &["submodule", "update", "--init"], false);
    assert_declined_hit(&output, "SM-01 A03 in-repo update --init");
}

#[test]
fn sm01_a04() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["submodule", "update", "--init"], false);
    assert_declined_hit(&output, "SM-01 A04 non-repo update --init");
}

#[test]
fn sm01_a05() {
    let fixture = ScFixture::repo();
    let output = sm_run(&fixture, &["submodule", "--help"], false);
    assert_declined_hit(&output, "SM-01 A05 in-repo --help");
}

#[test]
fn sm01_a06() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["submodule", "--help"], false);
    assert_declined_hit(&output, "SM-01 A06 non-repo --help");
}

#[test]
fn sm01_a07() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--max-connections", "4", "submodule", "status"],
        false,
    );
    assert_declined_hit(&output, "SM-01 A07 --max-connections 4 submodule status");
}

#[test]
fn sm01_a08() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--max-connections=4", "submodule", "status"],
        false,
    );
    assert_declined_hit(&output, "SM-01 A08 --max-connections=4 submodule status");
}

#[test]
fn sm01_a09() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--progress", "text", "submodule", "status"],
        false,
    );
    assert_declined_hit(&output, "SM-01 A09 --progress text submodule status");
}

#[test]
fn sm01_a10() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["--progress=text", "submodule", "status"], false);
    assert_declined_hit(&output, "SM-01 A10 --progress=text submodule status");
}

#[test]
fn sm01_a11() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["--color", "submodule", "status"], false);
    assert_declined_hit(&output, "SM-01 A11 bare --color submodule status");
}

#[test]
fn sm01_a12() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["--color=never", "submodule", "status"], false);
    assert_declined_hit(&output, "SM-01 A12 --color=never submodule status");
}

#[test]
fn sm01_a13() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["--json", "submodule", "status"], false);
    assert_eq!(output.status.code(), Some(128));
    let json = parse_json_stderr(&output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    assert_eq!(json["exit_code"], 128);
}

#[test]
fn sm01_a14() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["--json=compact", "submodule", "status"], false);
    assert_eq!(output.status.code(), Some(128));
    let json = parse_json_stderr(&output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    assert_eq!(json["exit_code"], 128);
}

#[test]
fn sm01_a15() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["-J=ndjson", "submodule", "status"], false);
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.lines().count(), 1, "ndjson stderr must be 1 line");
    let json = parse_json_stderr(&output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    assert_eq!(json["exit_code"], 128);
}

#[test]
fn sm01_a16() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--color", "--machine", "submodule", "status"],
        false,
    );
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.lines().count(), 1, "machine stderr must be 1 line");
    let json = parse_json_stderr(&output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    assert_eq!(json["exit_code"], 128);
}

#[test]
fn sm01_a17() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--color", "--json", "submodule", "status"],
        false,
    );
    assert_eq!(output.status.code(), Some(128));
    let json = parse_json_stderr(&output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    assert_eq!(json["exit_code"], 128);
}

#[test]
fn sm01_a18() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in [&["--", "submodule"][..], &["--", "submodule", "status"][..]] {
            let output = sm_run(&fixture, argv, false);
            assert_declined_hit(&output, &format!("SM-01 A18 {argv:?}"));
        }
    }
}

#[test]
fn sm01_a19() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, argv, true);
            assert_eq!(
                output.status.code(),
                Some(8),
                "SM-01 A19 fine exit for {argv:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn sm01_a20() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("LBR-UNSUPPORTED-001"),
                "SM-01 A20 stderr missing LBR-UNSUPPORTED-001 for {argv:?}: {stderr}"
            );
        }
    }
}

#[test]
fn sm01_a21() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or_default();
            assert!(
                first_line.contains("D1"),
                "SM-01 A21 main message must reference D1 for {argv:?}: {first_line}"
            );
        }
    }
}

#[test]
fn sm01_a22() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or_default().to_lowercase();
            assert!(
                first_line.contains("does not execute any submodule operation"),
                "SM-01 A22 main message must clarify no submodule operation is executed for {argv:?}: {first_line}"
            );
        }
    }
}

#[test]
fn sm01_a23() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or_default();
            assert!(
                !first_line.contains("is not a libra command"),
                "SM-01 A23 main message must not use unknown-command wording for {argv:?}: {first_line}"
            );
        }
    }
}

#[test]
fn sm01_a24() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, argv, false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains("similar subcommand") && !stderr.contains("did you mean"),
                "SM-01 A24 must not emit misleading similarity suggestion for {argv:?}: {stderr}"
            );
        }
    }
}

#[test]
fn sm01_a25() {
    let fixture = ScFixture::non_repo();
    let before_work = snapshot_tree(&fixture.work_dir);
    let before_home = snapshot_tree(&fixture.home_dir);
    for argv in SM01_ARGVS {
        for fine in [false, true] {
            let _ = sm_run(&fixture, argv, fine);
            let _ = sm_run(&fixture, &prepend("--json", argv), fine);
            let _ = sm_run(&fixture, &prepend("--machine", argv), fine);
        }
    }
    assert_eq!(snapshot_tree(&fixture.work_dir), before_work);
    assert_eq!(snapshot_tree(&fixture.home_dir), before_home);
}

#[test]
fn sm01_a26() {
    let fixture = ScFixture::repo();
    let filter_wt_index_objects = |snap: BTreeMap<PathBuf, SnapshotEntry>| {
        snap.into_iter()
            .filter(|(rel, _)| {
                !rel.starts_with(Path::new(".libra"))
                    || rel == Path::new(".libra/index")
                    || rel.starts_with(Path::new(".libra/objects"))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = filter_wt_index_objects(snapshot_tree(&fixture.work_dir));
    for argv in SM01_ARGVS {
        let _ = sm_run(&fixture, argv, false);
        let _ = sm_run(&fixture, &prepend("--json", argv), false);
        let _ = sm_run(&fixture, &prepend("--machine", argv), false);
    }
    let after = filter_wt_index_objects(snapshot_tree(&fixture.work_dir));
    assert_eq!(after, before);
}

#[test]
fn sm01_a27() {
    let fixture = ScFixture::repo();
    let before_work = snapshot_tree(&fixture.work_dir);
    let before_home = snapshot_tree(&fixture.home_dir);
    for argv in SM01_ARGVS {
        let _ = sm_run(&fixture, argv, false);
        let _ = sm_run(&fixture, &prepend("--json", argv), false);
        let _ = sm_run(&fixture, &prepend("--machine", argv), false);
    }
    assert_eq!(
        snapshot_tree(&fixture.work_dir),
        before_work,
        "repo SQLite/WAL/SHM and config must remain byte-identical"
    );
    assert_eq!(
        snapshot_tree(&fixture.home_dir),
        before_home,
        "isolated global config DB must remain byte-identical"
    );
}

#[test]
fn sm01_a28() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let _ = sm_run(&fixture, argv, false);
            let _ = sm_run(&fixture, &prepend("--json", argv), false);
            let _ = sm_run(&fixture, &prepend("--machine", argv), false);
        }
        for forbidden in [".gitmodules", ".libra/modules", ".git/modules"] {
            assert!(
                !fixture.work_dir.join(forbidden).exists(),
                "SM-01 A28 forbidden submodule artifact created: {forbidden}"
            );
        }
    }
}

#[test]
fn sm01_a29() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let json = parse_json_stderr(&output);
            assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
        }
    }
}

#[test]
fn sm01_a30() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            for (fine, expected) in [(false, 128), (true, 8)] {
                let output = sm_run(&fixture, &prepend("--json", argv), fine);
                let json = parse_json_stderr(&output);
                assert_eq!(output.status.code(), Some(expected));
                assert_eq!(json["exit_code"], expected);
            }
        }
    }
}

#[test]
fn sm01_a31() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--machine", argv), false);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1, "machine stderr must be 1 line");
            let json = parse_json_stderr(&output);
            assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
        }
    }
}

#[test]
fn sm01_a32() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            for (fine, expected) in [(false, 128), (true, 8)] {
                let output = sm_run(&fixture, &prepend("--machine", argv), fine);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(stderr.lines().count(), 1, "machine stderr must be 1 line");
                let json = parse_json_stderr(&output);
                assert_eq!(output.status.code(), Some(expected));
                assert_eq!(json["exit_code"], expected);
            }
        }
    }
}

#[test]
fn sm01_a33() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["name-rev"], false);
    assert_eq!(output.status.code(), Some(129));
}

#[test]
fn sm01_a34() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["name-rev"], true);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn sm01_a35() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["name-rev"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LBR-CLI-001"),
        "SM-01 A35 expected LBR-CLI-001, got: {stderr}"
    );
}

#[test]
fn sm01_a36() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["code"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`libra code` was removed"),
        "SM-01 A36 missing code removal hint: {stderr}"
    );
}

#[test]
fn sm01_a37() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["usage"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`libra usage` was removed"),
        "SM-01 A37 missing usage removal hint: {stderr}"
    );
}

#[test]
fn sm01_a38() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(&fixture, &["publish"], false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`libra publish` was removed"),
        "SM-01 A38 missing publish removal hint: {stderr}"
    );
}

#[test]
fn sm01_a39() {
    let fixture = ScFixture::repo();
    for argv in [
        &["status", "submodule"][..],
        &["log", "--grep=submodule"][..],
        &["rev-parse", "submodule"][..],
    ] {
        let output = sm_run(&fixture, argv, false);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("LBR-UNSUPPORTED-001"),
            "SM-01 A39 non-top-level token {argv:?} must not trigger declined branch: {stderr}"
        );
    }
}

#[test]
fn sm01_a40() {
    let fixture = ScFixture::non_repo();
    for argv in [
        &["--progress", "submodule"][..],
        &["--progress", "submodule", "status"][..],
    ] {
        let output = sm_run(&fixture, argv, false);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("LBR-UNSUPPORTED-001"),
            "SM-01 A40 --progress value {argv:?} must not trigger declined branch: {stderr}"
        );
    }
}

#[test]
fn sm01_a41() {
    let fixture = ScFixture::non_repo();
    for argv in [
        &["--max-connections", "submodule"][..],
        &["--max-connections", "submodule", "status"][..],
    ] {
        let output = sm_run(&fixture, argv, false);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("LBR-UNSUPPORTED-001"),
            "SM-01 A41 --max-connections value {argv:?} must not trigger declined branch: {stderr}"
        );
    }
}

#[test]
fn sm01_a42() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--color", "--machine", "--no-such-global-flag"],
        false,
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.lines().count(),
        1,
        "SM-01 A42 --color must not swallow --machine on parse error: {stderr}"
    );
    let json = parse_json_stderr(&output);
    assert_eq!(json["ok"], false);
    assert!(json["error_code"].as_str().is_some());
}

#[test]
fn sm01_a43() {
    let fixture = ScFixture::non_repo();
    let output = sm_run(
        &fixture,
        &["--color", "--json", "--no-such-global-flag"],
        false,
    );
    assert!(!output.status.success());
    let json = parse_json_stderr(&output);
    assert_eq!(json["ok"], false);
    assert!(json["error_code"].as_str().is_some());
}

#[test]
fn sm01_a44() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            assert!(
                output.stdout.is_empty(),
                "SM-01 A44 error envelope must go to stderr, not stdout"
            );
            let json = parse_json_stderr(&output);
            assert_eq!(json["ok"], false);
            assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
            assert_eq!(json["exit_code"], 128);
            assert!(json["message"].as_str().is_some_and(|m| m.contains("D1")));
        }
    }
}

fn sm05_hints_from_json(output: &std::process::Output) -> Vec<String> {
    let json = parse_json_stderr(output);
    assert_eq!(json["error_code"], "LBR-UNSUPPORTED-001");
    json["hints"]
        .as_array()
        .expect("SM-05 hints must be a JSON array")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("each SM-05 hint must be a string")
                .to_string()
        })
        .collect()
}

#[test]
fn sm05_a01() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            assert!(!hints.is_empty(), "SM-05 A01 requires a first hint");
            let first = hints[0].to_lowercase();
            assert!(
                hints[0].contains("libra clone <submodule-url> <independent-dir>")
                    && first.contains("non-existent"),
                "SM-05 A01 first hint must give independent clone into non-existent directory: {}",
                hints[0]
            );
        }
    }
}

#[test]
fn sm05_a02() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            let first = hints[0].to_lowercase();
            assert!(
                first.contains("does not run parent submodule init/update"),
                "SM-05 A02 first hint must clarify it does not run parent submodule init/update: {}",
                hints[0]
            );
        }
    }
}

#[test]
fn sm05_a03() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            let first = hints[0].to_lowercase();
            assert!(
                first.contains("pin the parent gitlink"),
                "SM-05 A03 first hint must clarify it does not pin the parent gitlink: {}",
                hints[0]
            );
        }
    }
}

#[test]
fn sm05_a04() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            assert!(hints.len() >= 2, "SM-05 A04 requires a second hint");
            let second = hints[1].to_lowercase();
            assert!(
                second.contains("package manager") && second.contains("vendoring"),
                "SM-05 A04 second hint must mention package manager or vendoring: {}",
                hints[1]
            );
        }
    }
}

#[test]
fn sm05_a05() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            let second = hints[1].to_lowercase();
            assert!(
                second.contains("gitlink") && second.contains("preserved"),
                "SM-05 A05 second hint must state gitlink is preserved: {}",
                hints[1]
            );
        }
    }
}

#[test]
fn sm05_a06() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            let second = hints[1].to_lowercase();
            assert!(
                second.contains("not checked out"),
                "SM-05 A06 second hint must state gitlink is not checked out: {}",
                hints[1]
            );
        }
    }
}

#[test]
fn sm05_a07() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let json_output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&json_output);
            assert!(
                hints.len() <= 2,
                "SM-05 A07 allows at most two hints, got {}: {hints:?}",
                hints.len()
            );
            let human_output = sm_run(&fixture, argv, false);
            let stderr = String::from_utf8_lossy(&human_output.stderr);
            let hint_lines = stderr
                .lines()
                .filter(|line| line.starts_with("Hint:"))
                .count();
            assert!(
                hint_lines <= 2,
                "SM-05 A07 human stderr allows at most two Hint lines, got {hint_lines}: {stderr}"
            );
        }
    }
}

#[test]
fn sm05_a08() {
    for fixture in [ScFixture::repo(), ScFixture::non_repo()] {
        for argv in SM01_ARGVS {
            let output = sm_run(&fixture, &prepend("--json", argv), false);
            let hints = sm05_hints_from_json(&output);
            assert!(
                hints
                    .iter()
                    .any(|hint| hint.contains("docs/commands/submodule.md")),
                "SM-05 A08 hints must link to docs/commands/submodule.md: {hints:?}"
            );
        }
    }
}
