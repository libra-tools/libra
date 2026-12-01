//! Integration tests for `libra completions`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network, no repo).

use tempfile::tempdir;

use super::{parse_json_stdout, run_libra_command};

/// Every supported shell should produce a non-empty completion script and
/// succeed even outside a repository.
#[test]
fn completions_generate_nonempty_scripts_for_every_shell() {
    let dir = tempdir().unwrap();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let result = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(
            result.status.code(),
            Some(0),
            "`completions {shell}` should succeed; stderr: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            !result.stdout.is_empty(),
            "`completions {shell}` should emit a non-empty script"
        );
    }
}

/// The bash script should mention the `libra` binary name.
#[test]
fn completions_bash_mentions_libra() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(result.status.code(), Some(0));
    let script = String::from_utf8_lossy(&result.stdout);
    assert!(
        script.contains("libra"),
        "bash completion script should mention `libra`"
    );
}

/// `--json completions <shell>` wraps the script in a `{ shell, script }`
/// envelope.
#[test]
fn completions_json_envelope() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["--json", "completions", "zsh"], dir.path());
    assert_eq!(result.status.code(), Some(0));
    let json = parse_json_stdout(&result);
    assert_eq!(json["data"]["shell"].as_str(), Some("zsh"));
    assert!(
        json["data"]["script"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "JSON envelope should carry a non-empty script"
    );
}

/// An unknown shell is a clap usage error (Git-style exit 129), not a panic.
#[test]
fn completions_unknown_shell_is_usage_error() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["completions", "tcsh"], dir.path());
    assert_eq!(result.status.code(), Some(129));
}

/// A missing shell argument is a clap usage error (Git-style exit 129).
#[test]
fn completions_missing_shell_is_usage_error() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["completions"], dir.path());
    assert_eq!(result.status.code(), Some(129));
}

// ============================================================================
// CP-01: Complete static grammar coverage & command-tree coverage guard
// ============================================================================

#[test]
fn completions_static_grammar_every_public_command_reachable() {
    let dir = tempdir().unwrap();
    let root = libra::cli::build_cli_command();
    let nodes = libra::internal::completion::static_metadata::collect_public_command_nodes(&root);
    assert!(
        !nodes.is_empty(),
        "compiled CLI tree must expose public command nodes"
    );

    let bash_out = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(bash_out.status.code(), Some(0));
    let bash = String::from_utf8(bash_out.stdout).expect("UTF-8 bash script");

    let zsh_out = run_libra_command(&["completions", "zsh"], dir.path());
    assert_eq!(zsh_out.status.code(), Some(0));
    let zsh = String::from_utf8(zsh_out.stdout).expect("UTF-8 zsh script");

    let fish_out = run_libra_command(&["completions", "fish"], dir.path());
    assert_eq!(fish_out.status.code(), Some(0));
    let fish = String::from_utf8(fish_out.stdout).expect("UTF-8 fish script");

    let ps_out = run_libra_command(&["completions", "powershell"], dir.path());
    assert_eq!(ps_out.status.code(), Some(0));
    let ps = String::from_utf8(ps_out.stdout).expect("UTF-8 powershell script");

    let elvish_out = run_libra_command(&["completions", "elvish"], dir.path());
    assert_eq!(elvish_out.status.code(), Some(0));
    let elvish = String::from_utf8(elvish_out.stdout).expect("UTF-8 elvish script");

    for node in &nodes {
        let leaf = node.path.last().expect("non-empty path");
        // clap_complete 4.6 encodes each command path in bash as
        // `libra__subcmd__<seg1>__subcmd__<seg2>)` with `-` normalized to `__subcmd__`.
        let bash_case = format!(
            "libra__subcmd__{})",
            node.path
                .iter()
                .map(|s| s.replace('-', "__subcmd__"))
                .collect::<Vec<_>>()
                .join("__subcmd__")
        );
        assert!(
            bash.contains(&bash_case),
            "bash completion missing public command path {:?} (expected case `{bash_case}`)",
            node.path
        );
        assert!(
            zsh.contains(leaf),
            "zsh completion missing public command `{leaf}` ({:?})",
            node.path
        );
        assert!(
            fish.contains(leaf),
            "fish completion missing public command `{leaf}` ({:?})",
            node.path
        );
        assert!(
            ps.contains(leaf),
            "powershell completion missing public command `{leaf}` ({:?})",
            node.path
        );
        assert!(
            elvish.contains(leaf),
            "elvish completion missing public command `{leaf}` ({:?})",
            node.path
        );
    }
}

#[test]
fn completions_static_grammar_flag_coverage_matches_compiled_tree() {
    let dir = tempdir().unwrap();
    let root = libra::cli::build_cli_command();
    let nodes = libra::internal::completion::static_metadata::collect_public_command_nodes(&root);
    let globals =
        libra::internal::completion::static_metadata::collect_public_global_long_flags(&root);

    let bash_out = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(bash_out.status.code(), Some(0));
    let bash = String::from_utf8(bash_out.stdout).expect("UTF-8 bash script");

    for global in &globals {
        let token = format!("--{global}");
        assert!(
            bash.contains(&token),
            "bash completion missing compiled global flag `{token}`"
        );
    }
    for node in &nodes {
        for flag in &node.long_flags {
            let token = format!("--{flag}");
            assert!(
                bash.contains(&token),
                "bash completion missing compiled flag `{token}` on {:?}",
                node.path
            );
        }
    }
    // Verify newly added / updated Tier-B flags are present across shells.
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(out.status.code(), Some(0));
        let script = String::from_utf8(out.stdout).expect("UTF-8 script");
        for needle in [
            "count-objects",
            "human-readable",
            "pathspec-from-file",
            "patch",
            "regexp",
        ] {
            assert!(
                script.contains(needle),
                "{shell} completion script missing expected token `{needle}`"
            );
        }
    }
}

#[test]
fn completions_static_grammar_alias_visibility_matches_contract() {
    let dir = tempdir().unwrap();
    let root = libra::cli::build_cli_command();
    let nodes = libra::internal::completion::static_metadata::collect_public_command_nodes(&root);

    let bash_out = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(bash_out.status.code(), Some(0));
    let bash = String::from_utf8(bash_out.stdout).expect("UTF-8 bash script");

    // Extract top-level `libra)` completion word list (`opts="..."`).
    let root_case = bash
        .split("libra)\n")
        .nth(1)
        .and_then(|rest| rest.split(";;").next())
        .expect("root `libra)` case in bash completion");
    let root_opts_line = root_case
        .lines()
        .find(|line| line.trim_start().starts_with("opts="))
        .expect("root opts= line in bash completion");

    for node in nodes.iter().filter(|n| n.path.len() == 1) {
        for visible in &node.visible_aliases {
            assert!(
                root_opts_line.contains(visible),
                "visible alias `{visible}` for {:?} must be advertised in root opts: {root_opts_line}",
                node.path
            );
        }
        for hidden in &node.hidden_aliases {
            // Clap does not advertise non-visible aliases in top-level static completions.
            let padded = format!(" {hidden} ");
            let quoted_end = format!(" {hidden}\"");
            assert!(
                !root_opts_line.contains(&padded) && !root_opts_line.contains(&quoted_end),
                "hidden alias `{hidden}` for {:?} must not leak into advertised root opts: {root_opts_line}",
                node.path
            );
        }
    }
}

#[test]
fn completions_static_grammar_feature_gated_visibility_matches_build() {
    let dir = tempdir().unwrap();
    let root = libra::cli::build_cli_command();
    let has_media =
        libra::internal::completion::static_metadata::find_command_by_path(&root, "media")
            .is_some();
    let has_umount = libra::internal::completion::static_metadata::find_command_by_path(
        &root,
        "worktree umount",
    )
    .is_some();

    let bash_out = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(bash_out.status.code(), Some(0));
    let bash = String::from_utf8(bash_out.stdout).expect("UTF-8 bash script");

    assert_eq!(
        bash.contains("libra__subcmd__media)"),
        has_media,
        "feature-gated `media` completion visibility must match compiled build (has_media={has_media})"
    );
    assert_eq!(
        bash.contains("libra__subcmd__worktree__subcmd__umount)"),
        has_umount,
        "platform-gated `worktree umount` completion visibility must match compiled build (has_umount={has_umount})"
    );
}

#[test]
fn completions_static_grammar_unknown_registration_key_fails_guard() {
    use libra::internal::completion::static_metadata::{
        StaticMetadataEntry, StaticMetadataHint, StaticMetadataKey, validate_registrations,
    };

    let root = libra::cli::build_cli_command();
    // Live registrations must pass.
    validate_registrations(
        &root,
        libra::internal::completion::static_metadata::registered_static_metadata(),
    )
    .expect("live static metadata registrations must validate cleanly");

    // Unknown command path must fail.
    let bad_cmd = [StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path: "definitely-not-a-command",
            arg_id: None,
        },
        hint: StaticMetadataHint::Grammar,
    }];
    assert!(
        validate_registrations(&root, &bad_cmd).is_err(),
        "unknown command path must fail the coverage guard"
    );

    // Known command path + unknown arg_id must fail.
    let bad_arg = [StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path: "count-objects",
            arg_id: Some("definitely_not_a_flag"),
        },
        hint: StaticMetadataHint::Grammar,
    }];
    assert!(
        validate_registrations(&root, &bad_arg).is_err(),
        "unknown arg_id must fail the coverage guard"
    );
}

#[test]
fn completions_static_grammar_cli_input_behavior_unchanged() {
    let dir = tempdir().unwrap();

    // JSON envelope contract unchanged.
    let json_out = run_libra_command(&["--json", "completions", "bash"], dir.path());
    assert_eq!(json_out.status.code(), Some(0));
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["data"]["shell"].as_str(), Some("bash"));
    assert!(
        json["data"]["script"]
            .as_str()
            .is_some_and(|s| s.contains("count-objects"))
    );

    // Invalid and missing shell keep exit 129.
    assert_eq!(
        run_libra_command(&["completions", "tcsh"], dir.path())
            .status
            .code(),
        Some(129)
    );
    assert_eq!(
        run_libra_command(&["completions"], dir.path())
            .status
            .code(),
        Some(129)
    );

    // Representative commands still accept their normal CLI flags.
    for argv in [
        &["count-objects", "--help"][..],
        &["restore", "--help"][..],
        &["grep", "--help"][..],
        &["add", "--help"][..],
    ] {
        let out = run_libra_command(argv, dir.path());
        assert_eq!(out.status.code(), Some(0), "command {argv:?} help failed");
    }
}

#[test]
fn completions_static_grammar_shell_fixtures() {
    use std::process::Command;

    let dir = tempdir().unwrap();

    // Bash behavioral fixture (isolated --noprofile --norc).
    if Command::new("bash").arg("--version").output().is_ok() {
        let bash_script_out = run_libra_command(&["completions", "bash"], dir.path());
        assert_eq!(bash_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra.bash");
        std::fs::write(&script_path, &bash_script_out.stdout).unwrap();

        let probe = format!(
            r#"
set -eo pipefail
source "{}"
COMP_WORDS=(libra count-)
COMP_CWORD=1
_libra libra "count-" "libra"
printf 'TOP:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra restore --p)
COMP_CWORD=2
_libra libra "--p" "restore"
printf 'RESTORE:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra worktree a)
COMP_CWORD=2
_libra libra "a" "worktree"
printf 'WORKTREE:%s\n' "${{COMPREPLY[*]}}"
"#,
            script_path.display()
        );
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run bash fixture");
        assert!(
            res.status.success(),
            "bash completion fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(stdout.contains("count-objects"), "bash stdout:\n{stdout}");
        assert!(stdout.contains("--patch"), "bash stdout:\n{stdout}");
        assert!(stdout.contains("add"), "bash stdout:\n{stdout}");
    }

    // PowerShell behavioral fixture (isolated -NoProfile -NonInteractive).
    if Command::new("pwsh").arg("--version").output().is_ok() {
        let ps_script_out = run_libra_command(&["completions", "powershell"], dir.path());
        assert_eq!(ps_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra.ps1");
        std::fs::write(&script_path, &ps_script_out.stdout).unwrap();

        let probe = format!(
            r#"
$ErrorActionPreference = 'Stop'
. "{}"
$r1 = TabExpansion2 -inputScript 'libra count-' -cursorColumn 12
Write-Output ("TOP:" + (($r1.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
$r2 = TabExpansion2 -inputScript 'libra restore --p' -cursorColumn 17
Write-Output ("RESTORE:" + (($r2.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
"#,
            script_path.display()
        );
        let res = Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run pwsh fixture");
        assert!(
            res.status.success(),
            "pwsh completion fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(stdout.contains("count-objects"), "pwsh stdout:\n{stdout}");
        assert!(stdout.contains("--patch"), "pwsh stdout:\n{stdout}");
    }
}

// ============================================================================
// CP-02: Complete static fixed-value suggestions
// ============================================================================

#[test]
fn completions_static_values_every_fixed_row_emits_expected_suggestions() {
    use libra::internal::completion::static_metadata::{
        apply_static_metadata, find_command_by_path, registered_fixed_value_entries,
    };

    let dir = tempdir().unwrap();
    let prepared = apply_static_metadata(libra::cli::build_cli_command())
        .expect("apply_static_metadata must succeed on live CLI tree");

    // 1. Every registered fixed-value row must attach the exact expected vocabulary.
    let mut row_count = 0usize;
    for (key, expected_values) in registered_fixed_value_entries() {
        row_count += 1;
        let arg_id = key.arg_id.expect("fixed value key must name an arg_id");
        let cmd = find_command_by_path(&prepared, key.command_path)
            .expect("fixed value command path must exist");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == arg_id)
            .expect("fixed value arg_id must exist");
        let actual: Vec<String> = arg
            .get_possible_values()
            .into_iter()
            .map(|pv| pv.get_name().to_string())
            .collect();
        let expected: Vec<String> = expected_values.iter().map(|v| (*v).to_string()).collect();
        assert_eq!(
            actual, expected,
            "attached possible values mismatch for `{}` / `{arg_id}`",
            key.command_path
        );
    }
    assert!(
        row_count >= 20,
        "expected comprehensive fixed-value coverage across core + Libra-only commands (got {row_count})"
    );

    // 2. Generated scripts for shells whose clap_complete 4.6 AOT backend emits
    //    static option-value tables (bash, zsh, fish) must contain representative
    //    fixed choices across core Git-compatible commands and Libra-only filters.
    for shell in ["bash", "zsh", "fish"] {
        let out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(out.status.code(), Some(0));
        let script = String::from_utf8(out.stdout).expect("UTF-8 completion script");
        for needle in [
            "diff3",
            "myersMinimal",
            "histogram",
            "blake3",
            "filesystem",
            "bool-or-str",
            "expiry-date",
            "octopus",
            "repository-v1",
            "committed-files-v1",
            "claude-code",
            "opencode",
            "hermes",
            "active",
            "stopped",
            "cache-evict",
            "weekly",
        ] {
            assert!(
                script.contains(needle),
                "{shell} completion script missing fixed-value suggestion `{needle}`"
            );
        }
    }

    // 3. PowerShell and Elvish AOT generators in clap_complete 4.6 emit
    //    subcommand + parameter names rather than per-option value tables;
    //    confirm both still generate cleanly with all fixed-value option flags.
    for shell in ["powershell", "elvish"] {
        let out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(out.status.code(), Some(0));
        let script = String::from_utf8(out.stdout).expect("UTF-8 completion script");
        for flag in [
            "--conflict",
            "--algorithm",
            "--object-format",
            "--ref-format",
            "--profile",
            "--capture-mode",
            "--state",
            "--agent",
            "--task",
            "--schedule",
        ] {
            assert!(
                script.contains(flag),
                "{shell} completion script missing fixed-value option flag `{flag}`"
            );
        }
    }
}

#[test]
fn completions_static_values_open_ended_params_retain_accepted_inputs() {
    let dir = tempdir().unwrap();

    // Completion-only fixed-value metadata must NEVER restrict live CLI parsing.
    let live = libra::cli::build_cli_command();
    for argv in [
        &["libra", "init", "--object-format", "SHA256"][..],
        &["libra", "agent", "enable", "--agent", "claude"][..],
        &["libra", "agent", "enable", "--agent", "claude_code"][..],
        &["libra", "agent", "disable", "--agent", "gemini"][..],
        &[
            "libra",
            "agent",
            "session",
            "list",
            "--state",
            "custom-state",
        ][..],
        &[
            "libra",
            "agent",
            "session",
            "list",
            "--agent",
            "claude_code",
        ][..],
        &["libra", "diff", "--color-moved=dimmed_zebra"][..],
        &[
            "libra",
            "maintenance",
            "register",
            "--schedule",
            "0 * * * *",
        ][..],
    ] {
        live.clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|err| {
                panic!("live CLI must still accept open-ended input {argv:?}: {err}")
            });
    }

    // End-to-end binary check: `init --object-format SHA256` succeeds cleanly.
    let init_dir = dir.path().join("upper-sha256");
    std::fs::create_dir_all(&init_dir).unwrap();
    let res = run_libra_command(&["init", "--object-format", "SHA256"], &init_dir);
    assert_eq!(
        res.status.code(),
        Some(0),
        "uppercase --object-format SHA256 must stay accepted; stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
}

#[test]
fn completions_static_values_secrets_have_no_enumerated_suggestions() {
    use libra::internal::completion::static_metadata::{
        SECRET_EXCLUDED_ARG_KEYS, StaticMetadataEntry, StaticMetadataHint, apply_static_metadata,
        find_command_by_path, validate_registrations,
    };

    let raw = libra::cli::build_cli_command();
    let prepared = apply_static_metadata(libra::cli::build_cli_command())
        .expect("apply_static_metadata must succeed");

    for key in SECRET_EXCLUDED_ARG_KEYS {
        let arg_id = key.arg_id.expect("secret key has arg_id");
        let cmd =
            find_command_by_path(&prepared, key.command_path).expect("secret command path exists");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == arg_id)
            .expect("secret arg_id exists");
        assert!(
            !arg.get_action().takes_values() || arg.get_possible_values().is_empty(),
            "secret value-taking arg `{arg_id}` on `{}` must have zero enumerated suggestions",
            key.command_path
        );

        // Guard must fail closed if someone attempts to attach FixedValues to a secret arg.
        let forbidden = [StaticMetadataEntry {
            key: key.clone(),
            hint: StaticMetadataHint::FixedValues(&["dummy"]),
        }];
        assert!(
            validate_registrations(&raw, &forbidden).is_err(),
            "guard must reject FixedValues on secret arg `{arg_id}` of `{}`",
            key.command_path
        );
    }
}

#[test]
fn completions_static_values_creation_names_not_populated_as_existing_selectors() {
    use libra::internal::completion::static_metadata::{
        CREATION_NAME_ARG_KEYS, StaticMetadataEntry, StaticMetadataHint, apply_static_metadata,
        find_command_by_path, validate_registrations,
    };

    let raw = libra::cli::build_cli_command();
    let prepared = apply_static_metadata(libra::cli::build_cli_command())
        .expect("apply_static_metadata must succeed");

    for key in CREATION_NAME_ARG_KEYS {
        let arg_id = key.arg_id.expect("creation-name key has arg_id");
        let cmd = find_command_by_path(&prepared, key.command_path)
            .expect("creation-name command path exists");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == arg_id)
            .expect("creation-name arg_id exists");
        assert!(
            arg.get_possible_values().is_empty(),
            "creation-name arg `{arg_id}` on `{}` must not have enumerated selectors",
            key.command_path
        );

        let forbidden = [StaticMetadataEntry {
            key: key.clone(),
            hint: StaticMetadataHint::FixedValues(&["existing"]),
        }];
        assert!(
            validate_registrations(&raw, &forbidden).is_err(),
            "guard must reject FixedValues on creation-name arg `{arg_id}` of `{}`",
            key.command_path
        );
    }
}

#[test]
fn completions_static_values_shell_fixtures() {
    use std::process::Command;

    let dir = tempdir().unwrap();

    // Bash behavioral fixture (isolated --noprofile --norc).
    if Command::new("bash").arg("--version").output().is_ok() {
        let bash_script_out = run_libra_command(&["completions", "bash"], dir.path());
        assert_eq!(bash_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra-values.bash");
        std::fs::write(&script_path, &bash_script_out.stdout).unwrap();

        let probe = format!(
            r#"
set -eo pipefail
source "{}"
COMP_WORDS=(libra restore --conflict "")
COMP_CWORD=3
_libra libra "" "--conflict"
printf 'CONFLICT:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra init --object-format "")
COMP_CWORD=3
_libra libra "" "--object-format"
printf 'OBJFMT:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra diff --algorithm "")
COMP_CWORD=3
_libra libra "" "--algorithm"
printf 'DIFFALG:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra agent session list --state "")
COMP_CWORD=5
_libra libra "" "--state"
printf 'SESSSTATE:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra agent enable --agent "")
COMP_CWORD=4
_libra libra "" "--agent"
printf 'AGENTENABLE:%s\n' "${{COMPREPLY[*]}}"
COMP_WORDS=(libra cloud snapshot --profile "")
COMP_CWORD=4
_libra libra "" "--profile"
printf 'CLOUDPROF:%s\n' "${{COMPREPLY[*]}}"
"#,
            script_path.display()
        );
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run bash fixed-value fixture");
        assert!(
            res.status.success(),
            "bash fixed-value fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("CONFLICT:") && stdout.contains("merge") && stdout.contains("diff3"),
            "bash conflict stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("OBJFMT:")
                && stdout.contains("sha1")
                && stdout.contains("sha256")
                && stdout.contains("blake3"),
            "bash object-format stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("DIFFALG:")
                && stdout.contains("myersMinimal")
                && stdout.contains("histogram"),
            "bash diff algorithm stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("SESSSTATE:")
                && stdout.contains("active")
                && stdout.contains("stopped"),
            "bash agent session state stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("AGENTENABLE:")
                && stdout.contains("claude-code")
                && stdout.contains("codex")
                && stdout.contains("opencode"),
            "bash agent enable stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("CLOUDPROF:")
                && stdout.contains("repository-v1")
                && stdout.contains("committed-files-v1"),
            "bash cloud profile stdout:\n{stdout}"
        );
    }

    // PowerShell behavioral fixture (isolated -NoProfile -NonInteractive).
    // Note: clap_complete 4.6's PowerShell AOT backend emits subcommand and
    // parameter-name completions rather than per-option value lists; verify
    // the script loads cleanly and completes the fixed-value option flags.
    if Command::new("pwsh").arg("--version").output().is_ok() {
        let ps_script_out = run_libra_command(&["completions", "powershell"], dir.path());
        assert_eq!(ps_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra-values.ps1");
        std::fs::write(&script_path, &ps_script_out.stdout).unwrap();

        let probe = format!(
            r#"
$ErrorActionPreference = 'Stop'
. "{}"
$r1 = TabExpansion2 -inputScript 'libra restore --con' -cursorColumn 19
Write-Output ("CONFLICT:" + (($r1.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
$r2 = TabExpansion2 -inputScript 'libra init --object-' -cursorColumn 20
Write-Output ("OBJFMT:" + (($r2.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
$r3 = TabExpansion2 -inputScript 'libra agent session list --st' -cursorColumn 29
Write-Output ("SESSSTATE:" + (($r3.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
$r4 = TabExpansion2 -inputScript 'libra cloud snapshot --pro' -cursorColumn 26
Write-Output ("CLOUDPROF:" + (($r4.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
"#,
            script_path.display()
        );
        let res = Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run pwsh fixed-value fixture");
        assert!(
            res.status.success(),
            "pwsh fixed-value fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("CONFLICT:") && stdout.contains("--conflict"),
            "pwsh conflict stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("OBJFMT:") && stdout.contains("--object-format"),
            "pwsh object-format stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("SESSSTATE:") && stdout.contains("--state"),
            "pwsh agent session state stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("CLOUDPROF:") && stdout.contains("--profile"),
            "pwsh cloud profile stdout:\n{stdout}"
        );
    }
}

// ============================================================================
// CP-03: Complete static filesystem hints
// ============================================================================

#[test]
fn completions_static_paths_every_file_row_has_file_hint() {
    use libra::internal::completion::static_metadata::{
        apply_static_metadata, find_command_by_path, registered_file_path_entries,
    };

    let dir = tempdir().unwrap();
    let prepared = apply_static_metadata(libra::cli::build_cli_command())
        .expect("apply_static_metadata must succeed on live CLI tree");

    let mut file_count = 0usize;
    for key in registered_file_path_entries() {
        file_count += 1;
        let arg_id = key.arg_id.expect("file path key must name an arg_id");
        let cmd = find_command_by_path(&prepared, key.command_path)
            .expect("file path command path must exist");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == arg_id)
            .expect("file path arg_id must exist");
        assert_eq!(
            arg.get_value_hint(),
            clap::ValueHint::FilePath,
            "expected FilePath hint for `{}` / `{arg_id}`",
            key.command_path
        );
    }
    assert!(
        file_count >= 60,
        "expected comprehensive file-hint coverage across core + extension commands (got {file_count})"
    );

    // Bash emits `compopt -o filenames` and newline-safe IFS for FilePath options.
    let bash_out = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(bash_out.status.code(), Some(0));
    let bash = String::from_utf8(bash_out.stdout).expect("UTF-8 bash script");
    assert!(
        bash.contains("compopt -o filenames"),
        "bash completion script must emit `compopt -o filenames` for file-hinted options"
    );
    assert!(
        bash.contains("IFS=$'\\n'"),
        "bash completion script must protect IFS for file-hinted options"
    );

    // Zsh emits `_files` for file-hinted arguments.
    let zsh_out = run_libra_command(&["completions", "zsh"], dir.path());
    assert_eq!(zsh_out.status.code(), Some(0));
    let zsh = String::from_utf8(zsh_out.stdout).expect("UTF-8 zsh script");
    assert!(
        zsh.contains("_files"),
        "zsh completion script must emit `_files` for file-hinted arguments"
    );

    // Fish emits `-r -F` for file-hinted options.
    let fish_out = run_libra_command(&["completions", "fish"], dir.path());
    assert_eq!(fish_out.status.code(), Some(0));
    let fish = String::from_utf8(fish_out.stdout).expect("UTF-8 fish script");
    assert!(
        fish.contains("-r -F"),
        "fish completion script must emit `-r -F` for file-hinted options"
    );

    // PowerShell and Elvish generate cleanly with representative file-taking flags.
    for shell in ["powershell", "elvish"] {
        let out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(out.status.code(), Some(0));
        let script = String::from_utf8(out.stdout).expect("UTF-8 completion script");
        for flag in [
            "--pathspec-from-file",
            "--output",
            "--signature-file",
            "--index-file",
            "--token-file",
        ] {
            assert!(
                script.contains(flag),
                "{shell} completion script missing file-taking option `{flag}`"
            );
        }
    }
}

#[test]
fn completions_static_paths_every_dir_row_has_dir_hint() {
    use libra::internal::completion::static_metadata::{
        apply_static_metadata, find_command_by_path, registered_dir_path_entries,
    };

    let dir = tempdir().unwrap();
    let prepared = apply_static_metadata(libra::cli::build_cli_command())
        .expect("apply_static_metadata must succeed on live CLI tree");

    let mut dir_count = 0usize;
    for key in registered_dir_path_entries() {
        dir_count += 1;
        let arg_id = key.arg_id.expect("dir path key must name an arg_id");
        let cmd = find_command_by_path(&prepared, key.command_path)
            .expect("dir path command path must exist");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == arg_id)
            .expect("dir path arg_id must exist");
        assert_eq!(
            arg.get_value_hint(),
            clap::ValueHint::DirPath,
            "expected DirPath hint for `{}` / `{arg_id}`",
            key.command_path
        );
    }
    assert!(
        dir_count >= 20,
        "expected comprehensive directory-hint coverage across core + extension commands (got {dir_count})"
    );

    // Bash emits `compopt -o plusdirs` for DirPath options.
    let bash_out = run_libra_command(&["completions", "bash"], dir.path());
    assert_eq!(bash_out.status.code(), Some(0));
    let bash = String::from_utf8(bash_out.stdout).expect("UTF-8 bash script");
    assert!(
        bash.contains("compopt -o plusdirs"),
        "bash completion script must emit `compopt -o plusdirs` for directory-hinted options"
    );

    // Zsh emits `_files -/` for directory-hinted arguments.
    let zsh_out = run_libra_command(&["completions", "zsh"], dir.path());
    assert_eq!(zsh_out.status.code(), Some(0));
    let zsh = String::from_utf8(zsh_out.stdout).expect("UTF-8 zsh script");
    assert!(
        zsh.contains("_files -/"),
        "zsh completion script must emit `_files -/` for directory-hinted arguments"
    );

    // Fish emits `__fish_complete_directories` for directory-hinted options.
    let fish_out = run_libra_command(&["completions", "fish"], dir.path());
    assert_eq!(fish_out.status.code(), Some(0));
    let fish = String::from_utf8(fish_out.stdout).expect("UTF-8 fish script");
    assert!(
        fish.contains("__fish_complete_directories"),
        "fish completion script must emit `__fish_complete_directories` for directory-hinted options"
    );

    // PowerShell and Elvish generate cleanly with representative directory-taking flags.
    for shell in ["powershell", "elvish"] {
        let out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(out.status.code(), Some(0));
        let script = String::from_utf8(out.stdout).expect("UTF-8 completion script");
        for flag in ["--template", "--output-directory", "--directory", "--dir"] {
            assert!(
                script.contains(flag),
                "{shell} completion script missing directory-taking option `{flag}`"
            );
        }
    }
}

#[test]
fn completions_static_paths_revision_and_freetext_do_not_acquire_path_only_semantics() {
    use libra::internal::completion::static_metadata::{
        NON_PATH_EXCLUDED_ARG_KEYS, StaticMetadataEntry, StaticMetadataHint, apply_static_metadata,
        find_command_by_path, validate_registrations,
    };

    let raw = libra::cli::build_cli_command();
    let prepared = apply_static_metadata(libra::cli::build_cli_command())
        .expect("apply_static_metadata must succeed");

    for key in NON_PATH_EXCLUDED_ARG_KEYS {
        let arg_id = key.arg_id.expect("non-path excluded key has arg_id");
        let cmd = find_command_by_path(&prepared, key.command_path)
            .expect("non-path excluded command path exists");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == arg_id)
            .expect("non-path excluded arg_id exists");
        assert!(
            !matches!(
                arg.get_value_hint(),
                clap::ValueHint::FilePath | clap::ValueHint::DirPath | clap::ValueHint::AnyPath
            ),
            "revision/free-text arg `{arg_id}` on `{}` must not acquire path-only hint (got {:?})",
            key.command_path,
            arg.get_value_hint()
        );

        for forbidden_hint in [StaticMetadataHint::FilePath, StaticMetadataHint::DirPath] {
            let forbidden = [StaticMetadataEntry {
                key: key.clone(),
                hint: forbidden_hint,
            }];
            assert!(
                validate_registrations(&raw, &forbidden).is_err(),
                "guard must reject path hint on revision/free-text arg `{arg_id}` of `{}`",
                key.command_path
            );
        }
    }

    // Live CLI still accepts revision expressions and free-text messages unchanged.
    for argv in [
        &["libra", "restore", "--source", "HEAD~2", "file.txt"][..],
        &["libra", "show", "HEAD^:src/main.rs"][..],
        &["libra", "commit", "-m", "non-path commit message"][..],
        &["libra", "grep", "-e", "fn\\s+main"][..],
    ] {
        raw.clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|err| panic!("live CLI must accept {argv:?}: {err}"));
    }
}

#[test]
fn completions_static_paths_quoted_paths_survive_shell_insertion() {
    use std::process::Command;

    let dir = tempdir().unwrap();
    let spaced_file = "my spaced file.txt";
    let quoted_file = "it's a file.txt";
    std::fs::write(dir.path().join(spaced_file), "hello\n").unwrap();
    std::fs::write(dir.path().join(quoted_file), "world\n").unwrap();
    std::fs::create_dir_all(dir.path().join("my spaced dir")).unwrap();

    // Bash behavioral fixture: FilePath options preserve spaces as single unsplit
    // COMPREPLY entries via IFS=$'\n' and `compopt -o filenames`.
    if Command::new("bash").arg("--version").output().is_ok() {
        let bash_script_out = run_libra_command(&["completions", "bash"], dir.path());
        assert_eq!(bash_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra-paths.bash");
        std::fs::write(&script_path, &bash_script_out.stdout).unwrap();

        let probe = format!(
            r#"
set -eo pipefail
source "{}"
# Stub compopt in non-interactive subshell while recording its arguments.
COMPOPT_LOG=""
compopt() {{ COMPOPT_LOG+="$*|"; }}

COMP_WORDS=(libra add --pathspec-from-file "my")
COMP_CWORD=3
_libra libra "my" "--pathspec-from-file"
printf 'SPACED_COUNT:%d\n' "${{#COMPREPLY[@]}}"
for item in "${{COMPREPLY[@]}}"; do
    printf 'SPACED_ITEM:%s\n' "$item"
done

COMP_WORDS=(libra add --pathspec-from-file "it")
COMP_CWORD=3
_libra libra "it" "--pathspec-from-file"
printf 'QUOTED_COUNT:%d\n' "${{#COMPREPLY[@]}}"
for item in "${{COMPREPLY[@]}}"; do
    printf 'QUOTED_ITEM:%s\n' "$item"
done

COMP_WORDS=(libra format-patch --output-directory "my")
COMP_CWORD=3
_libra libra "my" "--output-directory"
printf 'DIR_COUNT:%d\n' "${{#COMPREPLY[@]}}"
printf 'COMPOPT:%s\n' "$COMPOPT_LOG"
"#,
            script_path.display()
        );
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run bash quoted-path fixture");
        assert!(
            res.status.success(),
            "bash quoted-path fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("SPACED_ITEM:my spaced file.txt"),
            "spaced filename must remain a single unsplit entry:\n{stdout}"
        );
        assert!(
            stdout.contains("QUOTED_COUNT:1") && stdout.contains("QUOTED_ITEM:it's a file.txt"),
            "filename with quote must survive intact:\n{stdout}"
        );
        assert!(
            stdout.contains("DIR_COUNT:0") && stdout.contains("-o plusdirs"),
            "DirPath option must delegate to compopt -o plusdirs without duplicate file candidates:\n{stdout}"
        );
        assert!(
            stdout.contains("-o filenames"),
            "FilePath option must invoke compopt -o filenames:\n{stdout}"
        );
    }

    // PowerShell behavioral fixture (isolated -NoProfile -NonInteractive).
    if Command::new("pwsh").arg("--version").output().is_ok() {
        let ps_script_out = run_libra_command(&["completions", "powershell"], dir.path());
        assert_eq!(ps_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra-paths.ps1");
        std::fs::write(&script_path, &ps_script_out.stdout).unwrap();

        let probe = format!(
            r#"
$ErrorActionPreference = 'Stop'
. "{}"
$r1 = TabExpansion2 -inputScript 'libra add --pathspec-' -cursorColumn 21
Write-Output ("ADD_PSFF:" + (($r1.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
$r2 = TabExpansion2 -inputScript 'libra format-patch --output-d' -cursorColumn 29
Write-Output ("FP_OUTDIR:" + (($r2.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
$r3 = TabExpansion2 -inputScript 'libra apply --dir' -cursorColumn 17
Write-Output ("APPLY_DIR:" + (($r3.CompletionMatches | ForEach-Object {{ $_.CompletionText }}) -join ' '))
"#,
            script_path.display()
        );
        let res = Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run pwsh path-hints fixture");
        assert!(
            res.status.success(),
            "pwsh path-hints fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("ADD_PSFF:") && stdout.contains("--pathspec-from-file"),
            "pwsh add stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("FP_OUTDIR:") && stdout.contains("--output-directory"),
            "pwsh format-patch stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("APPLY_DIR:") && stdout.contains("--directory"),
            "pwsh apply stdout:\n{stdout}"
        );
    }
}

#[test]
fn completions_static_paths_after_double_dash_follow_consuming_grammar() {
    use std::process::Command;

    let dir = tempdir().unwrap();
    let live = libra::cli::build_cli_command();

    // Consuming command grammar: tokens after `--` are parsed as positional
    // pathspecs rather than flags, even when they start with `-`.
    for (argv, subcmd, arg_id, expected_first) in [
        (
            &["libra", "add", "--", "--weird-file"][..],
            "add",
            "pathspec",
            "--weird-file",
        ),
        (
            &["libra", "restore", "--", "--patch"][..],
            "restore",
            "pathspec",
            "--patch",
        ),
        (&["libra", "rm", "--", "-f"][..], "rm", "pathspec", "-f"),
        (
            &["libra", "diff", "HEAD", "--", "src/main.rs"][..],
            "diff",
            "after_dashdash",
            "src/main.rs",
        ),
        (
            &["libra", "checkout", "HEAD", "--", "README.md"][..],
            "checkout",
            "pathspec",
            "README.md",
        ),
    ] {
        let matches = live
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|err| panic!("failed parsing {argv:?}: {err}"));
        let (name, sub) = matches.subcommand().expect("subcommand parsed");
        assert_eq!(name, subcmd);
        let vals: Vec<&str> = sub
            .get_many::<String>(arg_id)
            .unwrap_or_else(|| panic!("expected `{arg_id}` values for {argv:?}"))
            .map(String::as_str)
            .collect();
        assert_eq!(vals, vec![expected_first], "post-`--` grammar for {argv:?}");
    }

    // Bash completion after `--` with a non-flag word does not offer flag
    // completions, letting `-o default` fall through to filesystem paths.
    if Command::new("bash").arg("--version").output().is_ok() {
        let bash_script_out = run_libra_command(&["completions", "bash"], dir.path());
        assert_eq!(bash_script_out.status.code(), Some(0));
        let script_path = dir.path().join("libra-ddash.bash");
        std::fs::write(&script_path, &bash_script_out.stdout).unwrap();

        let probe = format!(
            r#"
source "{}"
COMP_WORDS=(libra restore -- my)
COMP_CWORD=3
_libra libra "my" "--"
printf 'AFTER_DDASH_COUNT:%d\n' "${{#COMPREPLY[@]}}"
printf 'AFTER_DDASH_ITEMS:%s\n' "${{COMPREPLY[*]}}"
"#,
            script_path.display()
        );
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .expect("run bash post-double-dash fixture");
        assert!(
            res.status.success(),
            "bash post-double-dash fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("AFTER_DDASH_COUNT:0"),
            "non-flag word after `--` must not emit flags (falls back to bash -o default paths):\n{stdout}"
        );
    }
}

// ============================================================================
// CP-04: Support static completion for binary aliases (`--bin-name`)
// ============================================================================

#[test]
fn completions_static_alias_custom_names_register_requested_executable() {
    let dir = tempdir().unwrap();

    // Verify `lba` registration across all five supported shells.
    let expected_markers = [
        ("bash", ["_lba()", "complete -F _lba", " lba"]),
        ("zsh", ["#compdef lba", "_lba()", "compdef _lba lba"]),
        ("fish", ["-c lba ", "__fish_lba_using_subcommand", "-n "]),
        (
            "powershell",
            [
                "Register-ArgumentCompleter -Native -CommandName 'lba'",
                "'lba'",
                "'lba;completions'",
            ],
        ),
        (
            "elvish",
            [
                "edit:completion:arg-completer[lba]",
                "'lba'",
                "'lba;completions'",
            ],
        ),
    ];

    for (shell, markers) in expected_markers {
        let out = run_libra_command(&["completions", shell, "--bin-name", "lba"], dir.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "`completions {shell} --bin-name lba` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8(out.stdout).expect("UTF-8 completion script");
        for marker in markers {
            assert!(
                script.contains(marker),
                "{shell} script for `--bin-name lba` missing expected marker `{marker}`"
            );
        }
    }

    // Verify boundary-valid custom names: 1 char, mixed `_`/`-`/digits, and 64 chars.
    let max_name = "a".repeat(64);
    for custom in ["a", "libra_dev-2", max_name.as_str()] {
        let out = run_libra_command(&["completions", "bash", "--bin-name", custom], dir.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "`--bin-name {custom}` should succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8(out.stdout).expect("UTF-8 bash script");
        assert!(
            script.contains(&format!(" {custom}\n")) || script.contains(&format!(" {custom} ")),
            "bash script must register custom executable `{custom}`"
        );
    }
}

#[test]
fn completions_static_alias_invalid_binary_names_exit_129() {
    let dir = tempdir().unwrap();
    let overlong = "a".repeat(65);
    let invalid_names = [
        "",
        overlong.as_str(),
        "-lba",
        "lba;rm",
        "lba$(id)",
        "lba foo",
        "../lba",
        "lba.exe",
        "lba'quote",
        "lba\"quote",
        "lba\nnewline",
        "lba/sub",
        "lbaé",
    ];

    for bad in invalid_names {
        let arg = format!("--bin-name={bad}");
        let out = run_libra_command(&["completions", "bash", &arg], dir.path());
        assert_eq!(
            out.status.code(),
            Some(129),
            "invalid binary name {bad:?} must exit 129, got {:?}; stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn completions_static_alias_default_invocation_preserves_static_mode() {
    let dir = tempdir().unwrap();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let default_out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(default_out.status.code(), Some(0));

        let explicit_default =
            run_libra_command(&["completions", shell, "--bin-name", "libra"], dir.path());
        assert_eq!(explicit_default.status.code(), Some(0));

        assert_eq!(
            default_out.stdout, explicit_default.stdout,
            "default `completions {shell}` must match `--bin-name libra` byte-for-byte"
        );
    }
}

#[test]
fn completions_static_alias_json_preserves_shell_and_script_fields() {
    let dir = tempdir().unwrap();

    let raw_out = run_libra_command(&["completions", "bash", "--bin-name", "lba"], dir.path());
    assert_eq!(raw_out.status.code(), Some(0));
    let raw_script = String::from_utf8(raw_out.stdout).expect("UTF-8 bash script");

    let json_out = run_libra_command(
        &["--json", "completions", "bash", "--bin-name", "lba"],
        dir.path(),
    );
    assert_eq!(json_out.status.code(), Some(0));
    let json = parse_json_stdout(&json_out);

    let data = json["data"]
        .as_object()
        .expect("JSON completions response must have a `data` object");
    assert_eq!(
        data.len(),
        2,
        "JSON completions `data` must preserve only `shell` and `script` fields, got {data:?}"
    );
    assert_eq!(data["shell"].as_str(), Some("bash"));
    assert_eq!(data["script"].as_str(), Some(raw_script.as_str()));
}

#[test]
fn completions_static_alias_lba_invocation_completes_in_shells() {
    use std::process::Command;

    let dir = tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Create an actual `lba` executable alias pointing to the built `libra` binary.
    let libra_bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_libra"));
    let lba_name = if cfg!(windows) { "lba.exe" } else { "lba" };
    let lba_path = bin_dir.join(lba_name);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&libra_bin, &lba_path).expect("symlink lba -> libra");
    #[cfg(windows)]
    std::fs::copy(&libra_bin, &lba_path).expect("copy libra.exe -> lba.exe");

    let path_env = {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin_dir.clone()];
        paths.extend(std::env::split_paths(&existing));
        std::env::join_paths(paths).expect("join PATH")
    };

    // Actual `lba` invocation generates bash completion script cleanly.
    let lba_bash = Command::new(&lba_path)
        .args(["completions", "bash", "--bin-name", "lba"])
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("PATH", &path_env)
        .output()
        .expect("invoke lba completions bash");
    assert_eq!(
        lba_bash.status.code(),
        Some(0),
        "actual `lba completions bash --bin-name lba` failed: {}",
        String::from_utf8_lossy(&lba_bash.stderr)
    );
    let bash_script_path = dir.path().join("lba.bash");
    std::fs::write(&bash_script_path, &lba_bash.stdout).unwrap();

    // Bash runtime fixture: source `lba` script, verify `complete -p lba`,
    // and invoke `_lba` completion for subcommand, flag, fixed-value, and `--bin-name`.
    if Command::new("bash").arg("--version").output().is_ok() {
        let probe = r#"
set -eo pipefail
command -v lba >/dev/null
eval "$(lba completions bash --bin-name lba)"
printf 'COMPLETE_REG:%s\n' "$(complete -p lba)"

COMP_WORDS=(lba co)
COMP_CWORD=1
_lba lba "co" "lba"
printf 'SUBCMD:%s\n' "${COMPREPLY[*]}"

COMP_WORDS=(lba restore --pa)
COMP_CWORD=2
_lba lba "--pa" "restore"
printf 'FLAG:%s\n' "${COMPREPLY[*]}"

COMP_WORDS=(lba restore --conflict m)
COMP_CWORD=3
_lba lba "m" "--conflict"
printf 'FIXED:%s\n' "${COMPREPLY[*]}"

COMP_WORDS=(lba completions --bin)
COMP_CWORD=2
_lba lba "--bin" "completions"
printf 'BINFLAG:%s\n' "${COMPREPLY[*]}"
"#;
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("PATH", &path_env)
            .output()
            .expect("run bash lba completion fixture");
        assert!(
            res.status.success(),
            "bash lba fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("COMPLETE_REG:") && stdout.contains("_lba") && stdout.contains(" lba"),
            "bash `complete -p lba` must register `_lba`:\n{stdout}"
        );
        assert!(
            stdout.contains("SUBCMD:") && stdout.contains("count-objects"),
            "bash `lba co<TAB>` must complete `count-objects`:\n{stdout}"
        );
        assert!(
            stdout.contains("FLAG:") && stdout.contains("--patch"),
            "bash `lba restore --pa<TAB>` must complete `--patch`:\n{stdout}"
        );
        assert!(
            stdout.contains("FIXED:") && stdout.contains("merge"),
            "bash `lba restore --conflict m<TAB>` must complete `merge`:\n{stdout}"
        );
        assert!(
            stdout.contains("BINFLAG:") && stdout.contains("--bin-name"),
            "bash `lba completions --bin<TAB>` must complete `--bin-name`:\n{stdout}"
        );
    }

    // PowerShell runtime fixture (isolated -NoProfile -NonInteractive): invoke actual `lba`.
    if Command::new("pwsh").arg("--version").output().is_ok() {
        let probe = r#"
$ErrorActionPreference = 'Stop'
$script = (& lba completions powershell --bin-name lba) -join "`n"
Invoke-Expression $script
$r1 = TabExpansion2 -inputScript 'lba count-' -cursorColumn 10
Write-Output ("SUBCMD:" + (($r1.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' '))
$r2 = TabExpansion2 -inputScript 'lba restore --pa' -cursorColumn 16
Write-Output ("FLAG:" + (($r2.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' '))
$r3 = TabExpansion2 -inputScript 'lba completions --bin' -cursorColumn 21
Write-Output ("BINFLAG:" + (($r3.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' '))
"#;
        let res = Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", probe])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("PATH", &path_env)
            .output()
            .expect("run pwsh lba completion fixture");
        assert!(
            res.status.success(),
            "pwsh lba fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("SUBCMD:") && stdout.contains("count-objects"),
            "pwsh `lba count-` must complete `count-objects`:\n{stdout}"
        );
        assert!(
            stdout.contains("FLAG:") && stdout.contains("--patch"),
            "pwsh `lba restore --pa` must complete `--patch`:\n{stdout}"
        );
        assert!(
            stdout.contains("BINFLAG:") && stdout.contains("--bin-name"),
            "pwsh `lba completions --bin` must complete `--bin-name`:\n{stdout}"
        );
    }

    // Verify actual `lba` invocation succeeds for zsh, fish, and elvish too.
    for shell in ["zsh", "fish", "elvish"] {
        let out = Command::new(&lba_path)
            .args(["completions", shell, "--bin-name", "lba"])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("PATH", &path_env)
            .output()
            .expect("invoke lba completions");
        assert_eq!(
            out.status.code(),
            Some(0),
            "actual `lba completions {shell} --bin-name lba` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8(out.stdout).expect("UTF-8 script");
        assert!(
            script.contains("lba"),
            "{shell} script generated by `lba` must register `lba`"
        );
    }
}

// ---------------------------------------------------------------------------
// plan-20260923 CP-05: Static completion installation guidance in installers
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn cp05_run_posix_installer(
    work: &std::path::Path,
    extra_args: &[&str],
) -> (std::process::Output, std::path::PathBuf) {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let installer = repo.join("install.sh");
    let fake_bin = work.join("fake-bin");
    let home = work.join("home");
    let install_dir = home.join(".libra/bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake-bin");
    std::fs::create_dir_all(&install_dir).expect("create install_dir");

    let fake_libra = work.join("libra-fixture");
    std::fs::write(
        &fake_libra,
        "#!/bin/sh\nif [ \"${1:-}\" = \"--version\" ]; then printf 'libra 0.30.805\\n'; exit 0; fi\nprintf 'fixture libra\\n'\n",
    )
    .expect("write fake libra");
    let mut perms = std::fs::metadata(&fake_libra).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_libra, perms).unwrap();

    let fake_curl = fake_bin.join("curl");
    std::fs::write(
        &fake_curl,
        r#"#!/bin/sh
if [ "${1:-}" = "--version" ]; then printf 'curl 8.0.0 fixture\n'; exit 0; fi
url=
out=
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift 2 ;;
        http://*|https://*) url=$1; shift ;;
        *) shift ;;
    esac
done
case "$url" in
    *.sha256) exit 22 ;;
    '') exit 2 ;;
esac
cp "$FAKE_LIBRA_SOURCE" "$out"
"#,
    )
    .expect("write fake curl");
    let mut curl_perms = std::fs::metadata(&fake_curl).unwrap().permissions();
    curl_perms.set_mode(0o755);
    std::fs::set_permissions(&fake_curl, curl_perms).unwrap();

    let mut args = vec![
        installer.to_str().expect("utf8 installer"),
        "-v",
        "v0.30.805",
        "--no-modify-path",
    ];
    args.extend_from_slice(extra_args);

    let out = Command::new("sh")
        .args(&args)
        .env("HOME", &home)
        .env("LIBRA_HOME", home.join(".libra"))
        .env("LIBRA_INSTALL_DIR", &install_dir)
        .env("LIBRA_BASE_URL", "https://fixture.invalid/releases")
        .env("NO_COLOR", "1")
        .env("FAKE_LIBRA_SOURCE", &fake_libra)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", fake_bin.display()),
        )
        .output()
        .expect("run install.sh");

    (out, home)
}

#[test]
fn completions_install_guidance_posix_installer_prints_valid_instructions() {
    #[cfg(unix)]
    {
        use std::process::Command;

        let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let syntax = Command::new("sh")
            .args(["-n", repo.join("install.sh").to_str().unwrap()])
            .output()
            .expect("sh -n install.sh");
        assert!(
            syntax.status.success(),
            "install.sh failed POSIX syntax check: {}",
            String::from_utf8_lossy(&syntax.stderr)
        );

        let work = tempdir().expect("tempdir");
        let (out, _home) = cp05_run_posix_installer(work.path(), &[]);
        assert!(
            out.status.success(),
            "install.sh failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        for expected in [
            "shell completions (optional; printed only",
            "libra completions bash > \"$HOME/.local/share/bash-completion/completions/libra\"",
            "libra completions zsh > \"$HOME/.zsh/completions/_libra\"",
            "libra completions fish > \"$HOME/.config/fish/completions/libra.fish\"",
            "libra completions elvish > \"$HOME/.config/elvish/lib/libra.elv\"",
            "libra completions bash --bin-name lba > \"$HOME/.local/share/bash-completion/completions/lba\"",
            "libra completions zsh --bin-name lba > \"$HOME/.zsh/completions/_lba\"",
            "libra completions fish --bin-name lba > \"$HOME/.config/fish/completions/lba.fish\"",
            "libra completions elvish --bin-name lba > \"$HOME/.config/elvish/lib/lba.elv\"",
        ] {
            assert!(
                stdout.contains(expected),
                "install.sh output missing expected guidance `{expected}`:\n{stdout}"
            );
        }

        // Re-running on an already-installed version also prints completion guidance.
        let (rerun, _) = cp05_run_posix_installer(work.path(), &[]);
        assert!(rerun.status.success());
        assert!(
            String::from_utf8_lossy(&rerun.stdout).contains("libra completions bash"),
            "already-installed path should still print completion guidance"
        );

        // `--no-alias` omits lba alias completion commands while keeping libra guidance.
        let no_alias_work = tempdir().expect("tempdir no-alias");
        let (no_alias_out, _) = cp05_run_posix_installer(no_alias_work.path(), &["--no-alias"]);
        assert!(no_alias_out.status.success());
        let no_alias_stdout = String::from_utf8_lossy(&no_alias_out.stdout);
        assert!(no_alias_stdout.contains("libra completions bash >"));
        assert!(
            !no_alias_stdout.contains("--bin-name lba"),
            "--no-alias install should not print lba alias completion commands:\n{no_alias_stdout}"
        );
    }
}

#[test]
fn completions_install_guidance_posix_installer_writes_no_completion_or_startup_files() {
    #[cfg(unix)]
    {
        let work = tempdir().expect("tempdir");
        let (out, home) = cp05_run_posix_installer(work.path(), &[]);
        assert!(
            out.status.success(),
            "install.sh failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for forbidden in [
            ".bashrc",
            ".bash_profile",
            ".profile",
            ".zshrc",
            ".zshenv",
            ".local/share/bash-completion",
            ".zsh",
            ".config/fish",
            ".config/elvish",
        ] {
            assert!(
                !home.join(forbidden).exists(),
                "installer must not write completion or startup path `{forbidden}` under isolated HOME"
            );
        }
    }
}

#[test]
fn completions_install_guidance_windows_installer_prints_powershell_syntax_and_no_writes() {
    use std::process::Command;

    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = std::fs::read_to_string(repo.join("install.ps1")).expect("read install.ps1");

    assert!(
        script.contains("function Write-CompletionGuidance"),
        "install.ps1 must define Write-CompletionGuidance"
    );
    assert!(
        script.contains("Write-CompletionGuidance -IncludeLbaAlias $script:LbaAliasReady"),
        "install.ps1 must invoke Write-CompletionGuidance after Install-LbaAlias"
    );
    assert!(
        script.contains("libra completions powershell | Set-Content"),
        "install.ps1 must print PowerShell file-install guidance"
    );
    assert!(
        script.contains("libra completions powershell --bin-name lba | Set-Content"),
        "install.ps1 must print PowerShell lba alias guidance using --bin-name lba"
    );
    assert!(
        script.contains("not installed automatically"),
        "install.ps1 must state completions are not installed automatically"
    );
    // Keep Windows syntax separate from POSIX shell instructions.
    let guidance_start = script
        .find("function Write-CompletionGuidance")
        .expect("guidance start");
    let guidance_end = script[guidance_start..]
        .find("\n}")
        .map(|off| guidance_start + off + 2)
        .expect("guidance end");
    let guidance_body = &script[guidance_start..guidance_end];
    assert!(
        !guidance_body.contains("bash-completion") && !guidance_body.contains("config/fish"),
        "Windows installer guidance must keep POSIX shell syntax separate:\n{guidance_body}"
    );
    assert!(
        !guidance_body.contains("Add-Content") && !guidance_body.contains("Out-File"),
        "Write-CompletionGuidance must only print instructions, never write files:\n{guidance_body}"
    );

    // If PowerShell (`pwsh`) is installed on this host, validate `install.ps1` parses cleanly
    // AND execute `Write-CompletionGuidance` in an isolated temp HOME to verify zero writes.
    if Command::new("pwsh").arg("--version").output().is_ok() {
        let dir = tempdir().expect("tempdir pwsh");
        let ps_probe = format!(
            r#"
$ErrorActionPreference = 'Stop'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile('{}', [ref]$tokens, [ref]$errors)
if ($errors.Count -gt 0) {{
    $errors | ForEach-Object {{ Write-Error $_.Message }}
    exit 1
}}
function Write-Info([string]$Message) {{ Write-Output $Message }}
$fn = $ast.Find({{ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Write-CompletionGuidance' }}, $true)
if ($null -eq $fn) {{ throw 'Write-CompletionGuidance AST not found' }}
Invoke-Expression $fn.Extent.Text
Write-CompletionGuidance -IncludeLbaAlias $true
"#,
            repo.join("install.ps1").display()
        );
        let res = Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_probe])
            .env("HOME", dir.path())
            .output()
            .expect("run pwsh syntax and guidance check");
        assert!(
            res.status.success(),
            "pwsh check failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(stdout.contains("libra completions powershell | Set-Content"));
        assert!(stdout.contains("libra completions powershell --bin-name lba | Set-Content"));
        assert!(
            !dir.path().join(".config/libra").exists(),
            "Write-CompletionGuidance must not create .config/libra completion files"
        );
        assert!(
            !dir.path()
                .join(".config/powershell/Microsoft.PowerShell_profile.ps1")
                .exists(),
            "Write-CompletionGuidance must not write PowerShell $PROFILE"
        );
    }
}

#[test]
fn completions_install_guidance_alias_instructions_use_delivered_bin_name_option() {
    let dir = tempdir().expect("tempdir");
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = run_libra_command(&["completions", shell, "--bin-name", "lba"], dir.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "guidance command `libra completions {shell} --bin-name lba` must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8(out.stdout).expect("UTF-8 script");
        assert!(
            script.contains("lba"),
            "generated {shell} completion script must bind `lba`"
        );
    }
}
