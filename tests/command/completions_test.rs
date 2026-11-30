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
