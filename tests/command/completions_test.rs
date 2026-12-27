//! Integration tests for `libra completions`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network, no repo).

use tempfile::tempdir;

use super::{parse_json_stdout, run_libra_command};

/// True only when `pwsh` both executes and exits cleanly (skipping unconfigured
/// version-manager shims such as `mise` under an isolated CI `HOME`).
fn pwsh_available() -> bool {
    std::process::Command::new("pwsh")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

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

fn completion_bash() -> std::process::Command {
    #[cfg(windows)]
    {
        // Resolve the Git for Windows executable explicitly. System32 can
        // otherwise select a shell that cannot open native drive paths.
        let (shell, _) = libra_core::utils::shell_cmd::git_posix_shell_invocation("")
            .expect("locate the Git shell");
        std::process::Command::new(std::path::Path::new(&shell).with_file_name("bash.exe"))
    }
    #[cfg(not(windows))]
    std::process::Command::new("bash")
}

#[test]
fn completions_static_grammar_shell_fixtures() {
    use std::process::Command;

    let dir = tempdir().unwrap();

    // Bash behavioral fixture (isolated --noprofile --norc).
    if completion_bash().arg("--version").output().is_ok() {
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
            script_path.to_string_lossy().replace('\\', "/")
        );
        let res = completion_bash()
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
    if pwsh_available() {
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
            script_path.to_string_lossy().replace('\\', "/")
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
    if completion_bash().arg("--version").output().is_ok() {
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
            script_path.to_string_lossy().replace('\\', "/")
        );
        let res = completion_bash()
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
    if pwsh_available() {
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
            script_path.to_string_lossy().replace('\\', "/")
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
    if completion_bash().arg("--version").output().is_ok() {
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
            script_path.to_string_lossy().replace('\\', "/")
        );
        let res = completion_bash()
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
    if pwsh_available() {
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
            script_path.to_string_lossy().replace('\\', "/")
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
            script_path.to_string_lossy().replace('\\', "/")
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
    if completion_bash().arg("--version").output().is_ok() {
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
        let res = completion_bash()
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
    if pwsh_available() {
        let probe = r#"
$ErrorActionPreference = 'Stop'
if ($IsWindows) {
    # OEM decoding can break escaped smart quotes in UTF-8 help. Set the
    # encoding on this child stream without changing the shared console.
    $info = [Diagnostics.ProcessStartInfo]::new('lba', 'completions powershell --bin-name lba')
    $info.RedirectStandardOutput = $true
    $info.StandardOutputEncoding = [Text.UTF8Encoding]::new($false, $true)
    $child = [Diagnostics.Process]::Start($info)
    try {
        $script = $child.StandardOutput.ReadToEnd()
        $child.WaitForExit()
        if ($child.ExitCode -ne 0) { throw "lba completions exited $($child.ExitCode)" }
    } finally {
        $child.Dispose()
    }
} else {
    $script = (& lba completions powershell --bin-name lba) -join "`n"
}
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
    if pwsh_available() {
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

// ============================================================================
// CP-07..CP-18: Dynamic completion integration tests & shell fixtures
// ============================================================================

/// Helper: invoke the compiled `libra` binary for a dynamic `COMPLETE=<shell>` callback
/// inside an isolated environment (clean HOME/XDG/global/system config, no inherited
/// `GIT_DIR`/`GIT_WORK_TREE`/`LIBRA_LOG_FILE`).
fn run_dynamic_complete_callback(
    shell: &str,
    words: &[&str],
    cursor_index: usize,
    cwd: &std::path::Path,
    isolated_home: &std::path::Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    use std::process::Command;

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.arg("--")
        .args(words)
        .current_dir(cwd)
        .env("COMPLETE", shell)
        .env("_CLAP_COMPLETE_INDEX", cursor_index.to_string())
        .env("_CLAP_IFS", "\n")
        .env("HOME", isolated_home)
        .env("XDG_CONFIG_HOME", isolated_home.join(".config"))
        .env("LIBRA_TEST_HOME", isolated_home)
        .env("CODEX_HOME", isolated_home.join(".codex"))
        .env("GROK_HOME", isolated_home.join(".grok"))
        .env("HERMES_HOME", isolated_home.join(".hermes"))
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            isolated_home.join("no-system-config.db"),
        )
        .env_remove("LIBRA_CONFIG_GLOBAL_DB")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("LIBRA_LOG_FILE")
        .env_remove("LIBRA_LOG")
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_TEST_COMPLETION_DELAY_MS")
        .env_remove("LIBRA_TEST_COMPLETION_DEADLINE_MS")
        .env("LIBRA_TEST", "1")
        .env("LIBRA_TEST_COMPLETION_DEADLINE_MS", "5000");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output()
        .expect("spawn libra dynamic completion callback")
}

/// Extract bare dynamic value candidates (stripping any `\t<help>` or `:<help>`
/// descriptions and excluding CLI option flags `-...` that `clap_complete` emits
/// alongside positional values when completing an empty token).
fn parse_dynamic_candidate_values(shell: &str, output: &std::process::Output) -> Vec<String> {
    assert_eq!(
        output.status.code(),
        Some(0),
        "dynamic completion ({shell}) must exit 0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "dynamic completion ({shell}) must keep stderr clean; got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| match shell {
            "fish" | "powershell" => line.split('\t').next().unwrap_or(line).to_string(),
            "zsh" => {
                // `clap_complete` escapes `:` in values as `\:` and separates help with `:`.
                let mut value = String::new();
                let mut chars = line.chars().peekable();
                while let Some(ch) = chars.next() {
                    if ch == '\\'
                        && let Some(&next) = chars.peek()
                        && matches!(next, ':' | '\\')
                    {
                        value.push(next);
                        chars.next();
                        continue;
                    }
                    if ch == ':' {
                        break;
                    }
                    value.push(ch);
                }
                value
            }
            _ => line.to_string(),
        })
        .filter(|value| !value.starts_with('-'))
        .collect()
}

/// Initialize a fresh isolated repository with one initial commit on `main`.
fn init_test_repo_with_commit(repo_dir: &std::path::Path, home_dir: &std::path::Path) {
    use std::process::Command;

    std::fs::create_dir_all(repo_dir).expect("create repo dir");
    std::fs::create_dir_all(home_dir).expect("create home dir");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(repo_dir)
            .env("HOME", home_dir)
            .env("XDG_CONFIG_HOME", home_dir.join(".config"))
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                home_dir.join("no-system-config.db"),
            )
            .env_remove("LIBRA_CONFIG_GLOBAL_DB")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run libra setup command");
        assert_eq!(
            out.status.code(),
            Some(0),
            "setup command `libra {}` failed:\nstdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run(&["init"]);
    run(&["config", "set", "user.name", "Test User"]);
    run(&["config", "set", "user.email", "test@example.com"]);
    std::fs::write(repo_dir.join("README.md"), "hello libra\n").expect("write README.md");
    run(&["add", "README.md"]);
    run(&["commit", "-m", "initial commit"]);
}

/// Recursively snapshot every file path and its exact bytes under `root` to verify zero writes.
fn snapshot_tree_bytes(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut map = std::collections::BTreeMap::new();
    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                out.insert(rel, Vec::new());
                walk(base, &path, out);
            } else if meta.is_file() {
                let bytes = std::fs::read(&path).unwrap_or_default();
                out.insert(rel, bytes);
            }
        }
    }
    walk(root, root, &mut map);
    map
}

fn open_test_capture_store_rw(
    storage: &std::path::Path,
) -> std::sync::Arc<dyn libra::storage::CaptureStore> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let backend =
            libra::storage::runtime::detect_repo_backend(storage).expect("detect repo backend");
        match backend {
            #[cfg(feature = "storage-sqlite")]
            libra::storage::StorageBackendKind::Sqlite => {
                let db_path = storage.join("private").join("capture.db");
                let store = if db_path.is_file() {
                    libra::storage::SqliteCaptureStore::open_read_write(&db_path)
                        .await
                        .expect("open sqlite capture store rw")
                } else {
                    libra::storage::SqliteCaptureStore::create(&db_path)
                        .await
                        .expect("create sqlite capture store")
                };
                std::sync::Arc::new(store) as std::sync::Arc<dyn libra::storage::CaptureStore>
            }
            #[cfg(feature = "storage-redb")]
            libra::storage::StorageBackendKind::Redb => {
                libra::storage::runtime::open_capture_store_read_write(
                    storage,
                    libra::storage::opener::RedbRepairContext::WriteCommand,
                )
                .await
                .expect("open redb capture store rw")
            }
            #[allow(unreachable_patterns)]
            other => panic!("unsupported backend for test capture store: {other:?}"),
        }
    })
}

fn run_async<F: std::future::Future>(fut: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(fut)
}

fn head_commit_hex(repo_dir: &std::path::Path, home_dir: &std::path::Path) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_dir)
        .env("HOME", home_dir)
        .env("XDG_CONFIG_HOME", home_dir.join(".config"))
        .output()
        .expect("rev-parse HEAD");
    assert_eq!(out.status.code(), Some(0));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

// ---------------------------------------------------------------------------
// CP-07: Opt-in dynamic completion & bounded read-only context
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_context_opt_in_flag_preserves_static_default_and_json() {
    let dir = tempdir().expect("tempdir");

    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let static_out = run_libra_command(&["completions", shell], dir.path());
        assert_eq!(static_out.status.code(), Some(0));
        let static_script = String::from_utf8(static_out.stdout).expect("utf8 static");
        assert!(
            !static_script.contains("COMPLETE="),
            "default static {shell} script must stay AOT without dynamic COMPLETE hook"
        );

        let dyn_out = run_libra_command(&["completions", shell, "--dynamic"], dir.path());
        assert_eq!(
            dyn_out.status.code(),
            Some(0),
            "`completions {shell} --dynamic` failed: {}",
            String::from_utf8_lossy(&dyn_out.stderr)
        );
        let dyn_script = String::from_utf8(dyn_out.stdout).expect("utf8 dynamic");
        assert!(
            dyn_script.contains("COMPLETE") && dyn_script.contains("libra"),
            "dynamic {shell} registration script must reference COMPLETE and libra:\n{dyn_script}"
        );

        // `--bin-name lba --dynamic` registers the alias cleanly.
        let alias_out = run_libra_command(
            &["completions", shell, "--dynamic", "--bin-name", "lba"],
            dir.path(),
        );
        assert_eq!(alias_out.status.code(), Some(0));
        let alias_script = String::from_utf8(alias_out.stdout).expect("utf8 dynamic alias");
        assert!(
            alias_script.contains("lba") && alias_script.contains("COMPLETE"),
            "dynamic {shell} alias script must bind lba:\n{alias_script}"
        );

        // `--json completions <shell> --dynamic` preserves `{ shell, script }` envelope.
        let json_out =
            run_libra_command(&["--json", "completions", shell, "--dynamic"], dir.path());
        assert_eq!(json_out.status.code(), Some(0));
        let json = parse_json_stdout(&json_out);
        let data = json["data"].as_object().expect("data object");
        assert_eq!(data.len(), 2, "JSON envelope must keep only shell & script");
        assert_eq!(data["shell"].as_str(), Some(shell));
        assert_eq!(data["script"].as_str(), Some(dyn_script.as_str()));
    }

    // Invalid `--bin-name` with `--dynamic` still exits 129.
    let bad = run_libra_command(
        &["completions", "bash", "--dynamic", "--bin-name", "bad;id"],
        dir.path(),
    );
    assert_eq!(bad.status.code(), Some(129));
}

#[test]
fn completions_dynamic_context_switch_all_five_shells_location_flags_and_normal_cli() {
    use std::process::Command;

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).expect("create outside dir");
    init_test_repo_with_commit(&repo, &home);

    for branch in ["feature/alpha", "feature/beta", "hotfix-1"] {
        let out = run_libra_command(&["branch", branch], &repo);
        assert_eq!(out.status.code(), Some(0));
    }

    // 1. All five shell protocols (`bash`, `zsh`, `fish`, `powershell`, `elvish`).
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = run_dynamic_complete_callback(
            shell,
            &["libra", "switch", "feature/"],
            2,
            &repo,
            &home,
            &[],
        );
        let vals = parse_dynamic_candidate_values(shell, &out);
        assert_eq!(
            vals,
            vec!["feature/alpha".to_string(), "feature/beta".to_string()],
            "shell `{shell}` protocol mismatch"
        );
    }

    // 2. Supported CLI location overrides from outside the repo: `-C`, `--git-dir`, `GIT_DIR`.
    let via_dash_c = run_dynamic_complete_callback(
        "bash",
        &["libra", "-C", repo.to_str().unwrap(), "switch", "hot"],
        4,
        &outside,
        &home,
        &[],
    );
    assert_eq!(
        parse_dynamic_candidate_values("bash", &via_dash_c),
        vec!["hotfix-1".to_string()]
    );

    let git_dir_path = repo.join(".libra");
    let via_git_dir = run_dynamic_complete_callback(
        "bash",
        &[
            "libra",
            "--git-dir",
            git_dir_path.to_str().unwrap(),
            "switch",
            "hot",
        ],
        4,
        &outside,
        &home,
        &[],
    );
    assert_eq!(
        parse_dynamic_candidate_values("bash", &via_git_dir),
        vec!["hotfix-1".to_string()]
    );

    let via_env_git_dir = run_dynamic_complete_callback(
        "bash",
        &["libra", "switch", "hot"],
        2,
        &outside,
        &home,
        &[("GIT_DIR", git_dir_path.to_str().unwrap())],
    );
    assert_eq!(
        parse_dynamic_candidate_values("bash", &via_env_git_dir),
        vec!["hotfix-1".to_string()]
    );

    // 3. Normal non-completion invocations retain unchanged behavior (including COMPLETE=0 / empty / unrecognized).
    for complete_val in [None, Some(""), Some("0"), Some("unrelated-value")] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(["branch", "--show-current"])
            .current_dir(&repo)
            .env("HOME", &home);
        if let Some(v) = complete_val {
            cmd.env("COMPLETE", v);
        } else {
            cmd.env_remove("COMPLETE");
        }
        let out = cmd.output().expect("normal libra invocation");
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "main");
    }
}

#[test]
fn completions_dynamic_context_zero_writes_fault_isolation_and_future_schema_fail_closed() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).expect("outside dir");
    init_test_repo_with_commit(&repo, &home);
    assert_eq!(
        run_libra_command(&["branch", "topic"], &repo).status.code(),
        Some(0)
    );

    // 1. Zero persistent writes inside `.libra` AND isolated `HOME` (even if LIBRA_LOG_FILE is set).
    let log_file = dir.path().join("should-not-be-created.log");
    let before_libra = snapshot_tree_bytes(&repo.join(".libra"));
    let before_home = snapshot_tree_bytes(&home);

    let out = run_dynamic_complete_callback(
        "bash",
        &["libra", "switch", "to"],
        2,
        &repo,
        &home,
        &[("LIBRA_LOG_FILE", log_file.to_str().unwrap())],
    );
    assert_eq!(
        parse_dynamic_candidate_values("bash", &out),
        vec!["topic".to_string()]
    );
    assert!(
        !log_file.exists(),
        "dynamic completion must intercept before tracing creates LIBRA_LOG_FILE"
    );
    assert_eq!(
        snapshot_tree_bytes(&repo.join(".libra")),
        before_libra,
        "dynamic completion must produce ZERO persistent writes inside .libra"
    );
    assert_eq!(
        snapshot_tree_bytes(&home),
        before_home,
        "dynamic completion must produce ZERO persistent writes under HOME/XDG"
    );

    // 2. Outside a repository: clean empty response with exit 0 & empty stderr.
    let out_no_repo =
        run_dynamic_complete_callback("bash", &["libra", "switch", ""], 2, &outside, &home, &[]);
    assert!(parse_dynamic_candidate_values("bash", &out_no_repo).is_empty());
    assert!(
        !outside.join(".libra").exists(),
        "outside-repo completion must not create .libra"
    );

    // 3. Corrupt storage files fail closed to empty candidates cleanly.
    let corrupt = dir.path().join("corrupt-repo");
    std::fs::create_dir_all(corrupt.join(".libra")).expect("corrupt .libra");
    std::fs::write(
        corrupt.join(".libra/libra.db"),
        b"not a valid sqlite database",
    )
    .expect("write corrupt db");
    let out_corrupt =
        run_dynamic_complete_callback("bash", &["libra", "switch", ""], 2, &corrupt, &home, &[]);
    assert!(parse_dynamic_candidate_values("bash", &out_corrupt).is_empty());

    // 4. Unsupported future schema version fails closed to empty candidates.
    #[cfg(not(feature = "storage-redb"))]
    {
        use sea_orm::{ConnectionTrait, Statement};
        let db_path = repo.join(".libra/libra.db");
        run_async(async {
            let conn = libra::internal::db::open_database_without_migrations(&db_path)
                .await
                .expect("open repo db");
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, '2099-01-01T00:00:00Z')",
                [9_999_999_999_i64.into(), "future_unsupported_schema".into()],
            ))
            .await
            .expect("insert future schema version");
            let _ = conn.close().await;
        });
        let out_future =
            run_dynamic_complete_callback("bash", &["libra", "switch", ""], 2, &repo, &home, &[]);
        assert!(
            parse_dynamic_candidate_values("bash", &out_future).is_empty(),
            "future SQLite schema version must fail closed to empty candidates"
        );
    }

    #[cfg(feature = "storage-redb")]
    {
        let manifest_path = repo.join(".libra/storage-format.json");
        if manifest_path.is_file() {
            let raw = std::fs::read_to_string(&manifest_path).expect("read manifest");
            let mut val: serde_json::Value = serde_json::from_str(&raw).expect("parse manifest");
            val["schema_version"] = serde_json::json!(999);
            std::fs::write(&manifest_path, serde_json::to_vec(&val).unwrap())
                .expect("write future manifest");
            let out_future = run_dynamic_complete_callback(
                "bash",
                &["libra", "switch", ""],
                2,
                &repo,
                &home,
                &[],
            );
            assert!(
                parse_dynamic_candidate_values("bash", &out_future).is_empty(),
                "future Redb storage-format.json schema_version must fail closed to empty candidates"
            );
        }
    }
}

#[test]
fn completions_dynamic_context_deadline_large_repo_and_real_shell_fixtures() {
    use std::{process::Command, time::Instant};

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    assert_eq!(
        run_libra_command(&["branch", "release-1"], &repo)
            .status
            .code(),
        Some(0)
    );

    // 1. Process-level deadline enforcement: injected 1500 ms provider stall is cut off
    //    within the tightened 80 ms deadline and exits 0 with empty stdout/stderr.
    let start = Instant::now();
    let stalled = run_dynamic_complete_callback(
        "bash",
        &["libra", "switch", "rel"],
        2,
        &repo,
        &home,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_COMPLETION_DELAY_MS", "1500"),
            ("LIBRA_TEST_COMPLETION_DEADLINE_MS", "80"),
        ],
    );
    let elapsed = start.elapsed();
    assert!(
        parse_dynamic_candidate_values("bash", &stalled).is_empty(),
        "deadline expiry must yield clean empty candidates"
    );
    assert!(
        elapsed.as_millis() < 1200,
        "process deadline must terminate well before 1500 ms provider stall (took {} ms)",
        elapsed.as_millis()
    );

    // 2. Real bash and pwsh end-to-end dynamic registration + callback execution (including `lba`).
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");
    let libra_bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_libra"));
    let libra_link = bin_dir.join(if cfg!(windows) { "libra.exe" } else { "libra" });
    let lba_link = bin_dir.join(if cfg!(windows) { "lba.exe" } else { "lba" });
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&libra_bin, &libra_link).expect("symlink libra");
        std::os::unix::fs::symlink(&libra_bin, &lba_link).expect("symlink lba");
    }
    #[cfg(windows)]
    {
        std::fs::copy(&libra_bin, &libra_link).expect("copy libra");
        std::fs::copy(&libra_bin, &lba_link).expect("copy lba");
    }
    let path_env = {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin_dir.clone()];
        paths.extend(std::env::split_paths(&existing));
        std::env::join_paths(paths).expect("join PATH")
    };

    if Command::new("bash").arg("--version").output().is_ok() {
        let probe = r#"
set -eo pipefail
eval "$(libra completions bash --dynamic)"
eval "$(lba completions bash --dynamic --bin-name lba)"
COMP_WORDS=(libra switch rel)
COMP_CWORD=2
_clap_complete_libra libra "rel" "switch"
printf 'BASH_LIBRA:%s\n' "${COMPREPLY[*]}"
COMP_WORDS=(lba switch rel)
COMP_CWORD=2
_clap_complete_lba lba "rel" "switch"
printf 'BASH_LBA:%s\n' "${COMPREPLY[*]}"
"#;
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", probe])
            .current_dir(&repo)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("PATH", &path_env)
            .output()
            .expect("run bash dynamic fixture");
        assert!(
            res.status.success(),
            "bash dynamic fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(stdout.contains("BASH_LIBRA:release-1"), "stdout:\n{stdout}");
        assert!(stdout.contains("BASH_LBA:release-1"), "stdout:\n{stdout}");
    }

    if let Ok(pwsh_path_out) = Command::new("pwsh")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Process -Id $PID).Path",
        ])
        .output()
        && pwsh_path_out.status.success()
    {
        let pwsh_bin = String::from_utf8_lossy(&pwsh_path_out.stdout)
            .trim()
            .to_string();
        let probe = r#"
$ErrorActionPreference = 'Stop'
$s1 = (& libra completions powershell --dynamic) -join "`n"
Invoke-Expression $s1
$r1 = TabExpansion2 -inputScript 'libra switch rel' -cursorColumn 16
Write-Output ("PWSH_LIBRA:" + (($r1.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' '))
$s2 = (& lba completions powershell --dynamic --bin-name lba) -join "`n"
Invoke-Expression $s2
$r2 = TabExpansion2 -inputScript 'lba switch rel' -cursorColumn 14
Write-Output ("PWSH_LBA:" + (($r2.CompletionMatches | ForEach-Object { $_.CompletionText }) -join ' '))
"#;
        let res = Command::new(&pwsh_bin)
            .args(["-NoProfile", "-NonInteractive", "-Command", probe])
            .current_dir(&repo)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("PATH", &path_env)
            .output()
            .expect("run pwsh dynamic fixture");
        assert!(
            res.status.success(),
            "pwsh dynamic fixture failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(stdout.contains("PWSH_LIBRA:release-1"), "stdout:\n{stdout}");
        assert!(stdout.contains("PWSH_LBA:release-1"), "stdout:\n{stdout}");
    }

    // 3. Large repository performance (10,000+ branches): literal-prefix match beyond first 500
    //    unfiltered rows AND deterministic truncation to 500.
    #[cfg(not(feature = "storage-redb"))]
    {
        use sea_orm::{ConnectionTrait, Statement};
        let head_oid = head_commit_hex(&repo, &home);
        let db_path = repo.join(".libra/libra.db");
        run_async(async {
            let conn = libra::internal::db::open_database_without_migrations(&db_path)
                .await
                .expect("open repo db");
            conn.execute_unprepared("BEGIN TRANSACTION")
                .await
                .expect("begin tx");
            for i in 0..10_000usize {
                let name = format!("b-{i:05}");
                conn.execute_raw(Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    r#"INSERT INTO reference (name, kind, "commit", remote, worktree_id) VALUES (?, 'Branch', ?, NULL, NULL)"#,
                    [name.into(), head_oid.clone().into()],
                ))
                .await
                .expect("insert branch");
            }
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                r#"INSERT INTO reference (name, kind, "commit", remote, worktree_id) VALUES ('zzz_beyond_500', 'Branch', ?, NULL, NULL)"#,
                [head_oid.into()],
            ))
            .await
            .expect("insert zzz branch");
            conn.execute_unprepared("COMMIT").await.expect("commit tx");
            let _ = conn.close().await;
        });

        let unfiltered =
            run_dynamic_complete_callback("bash", &["libra", "switch", ""], 2, &repo, &home, &[]);
        let unfiltered_vals = parse_dynamic_candidate_values("bash", &unfiltered);
        assert_eq!(
            unfiltered_vals.len(),
            500,
            "must deterministically cap unfiltered results at 500"
        );
        assert_eq!(unfiltered_vals[0], "b-00000");
        assert_eq!(unfiltered_vals[499], "b-00499");

        let beyond = run_dynamic_complete_callback(
            "bash",
            &["libra", "switch", "zzz_"],
            2,
            &repo,
            &home,
            &[],
        );
        assert_eq!(
            parse_dynamic_candidate_values("bash", &beyond),
            vec!["zzz_beyond_500".to_string()],
            "prefix match beyond first 500 unfiltered rows must still be found"
        );
    }
}

// ---------------------------------------------------------------------------
// CP-08: Complete implemented reference-valued arguments
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_refs_classes_disambiguation_wildcards_ranges_and_creation() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    // Create local branches (including SQL LIKE wildcard characters and a branch/tag collision).
    for br in ["feat/ui", "100%done", "100Xdone", "a_b", "aXb", "release"] {
        assert_eq!(
            run_libra_command(&["branch", br], &repo).status.code(),
            Some(0)
        );
    }
    // Create tags (including `release` colliding with local branch `release`).
    for tag in ["v1.0", "release"] {
        assert_eq!(
            run_libra_command(&["tag", tag], &repo).status.code(),
            Some(0)
        );
    }
    // Seed remote-tracking branches via storage trait (works on both SQLite and Redb).
    run_async(async {
        let store = libra::storage::runtime::open_git_store_read_write(&repo.join(".libra"))
            .await
            .expect("open git store rw");
        for (remote, name) in [("origin", "main"), ("origin", "remote-only")] {
            store
                .update_ref_cas(
                    &libra::storage::RefKey::RemoteBranch {
                        remote: remote.to_string(),
                        name: name.to_string(),
                    },
                    None,
                    Some(&libra::storage::RefTarget::Direct(head_oid.clone())),
                    &[],
                )
                .await
                .expect("seed remote branch");
        }
    });

    // 1. Ref-class separation across commands.
    let switch_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "switch", ""], 2, &repo, &home, &[]),
    );
    assert!(switch_vals.contains(&"main".to_string()));
    assert!(switch_vals.contains(&"feat/ui".to_string()));
    assert!(switch_vals.contains(&"remote-only".to_string())); // unique DWIM
    assert!(!switch_vals.contains(&"v1.0".to_string())); // tags excluded from plain switch

    let switch_track = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "switch", "-t", "orig"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        switch_track,
        vec!["origin/main".to_string(), "origin/remote-only".to_string()]
    );

    let branch_del_remote = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "branch", "-r", "-d", "orig"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        branch_del_remote,
        vec!["origin/main".to_string(), "origin/remote-only".to_string()]
    );

    let tag_del = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "tag", "-d", ""], 3, &repo, &home, &[]),
    );
    assert_eq!(tag_del, vec!["release".to_string(), "v1.0".to_string()]);

    // Libra-only consumers: `metadata get --branch` (local only) vs `deps list --revision` (any commit-ish).
    let meta_branch = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "metadata", "get", "--branch", "v1"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        meta_branch.is_empty(),
        "metadata --branch must not suggest tags"
    );

    let deps_rev = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "deps", "list", "--revision", "v1"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(deps_rev, vec!["v1.0".to_string()]);

    // 2. Ambiguous short ref (`release` exists as both branch and tag) disambiguates cleanly.
    let show_rel = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "show", "rel"], 2, &repo, &home, &[]),
    );
    assert_eq!(
        show_rel,
        vec![
            "refs/heads/release".to_string(),
            "refs/tags/release".to_string()
        ],
        "ambiguous short ref must emit valid disambiguating full refs"
    );

    // 3. Literal prefix matching handles SQL LIKE wildcard characters `%` and `_` accurately.
    let pct = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "switch", "100%"], 2, &repo, &home, &[]),
    );
    assert_eq!(pct, vec!["100%done".to_string()]);

    let underscore = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "switch", "a_"], 2, &repo, &home, &[]),
    );
    assert_eq!(underscore, vec!["a_b".to_string()]);

    // 4. Range syntax preserved ONLY where handlers support ranges (`log`, not `switch`).
    let log_range = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "log", "main..feat/"],
            2,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(log_range, vec!["main..feat/ui".to_string()]);

    let switch_range = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "switch", "main..feat/"],
            2,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(switch_range.is_empty());

    // 5. Creation destinations do NOT suggest existing refs.
    for (words, idx) in [
        (&["libra", "switch", "-c", ""][..], 3usize),
        (&["libra", "branch", "ma"][..], 2),
        (&["libra", "branch", "-m", "main", "ma"][..], 4),
        (&["libra", "tag", ""][..], 2),
        (&["libra", "init", "-b", ""][..], 3),
    ] {
        let got = parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback("bash", words, idx, &repo, &home, &[]),
        );
        assert!(
            got.is_empty(),
            "creation destination {words:?} must not suggest existing refs, got {got:?}"
        );
    }
    // `libra branch ""` / `libra branch -m main ""` may emit `branch` subcommands
    // (`diff`, `reset`, `help`), never existing refs.
    for (words, idx) in [
        (&["libra", "branch", ""][..], 2usize),
        (&["libra", "branch", "-m", "main", ""][..], 4),
    ] {
        let branch_pos = parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback("bash", words, idx, &repo, &home, &[]),
        );
        assert!(
            !branch_pos
                .iter()
                .any(|v| v == "main" || v.starts_with("feat/") || v == "release" || v == "v1.0.0"),
            "creation destination {words:?} must never suggest existing refs, got {branch_pos:?}"
        );
    }

    // Creating a tag at pos 1 (`libra tag v2.0 <TAB>`) DOES suggest existing commit-ish targets.
    let tag_target = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "tag", "v2.0", "feat/"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(tag_target, vec!["feat/ui".to_string()]);
}

// ---------------------------------------------------------------------------
// CP-09: Configured remotes & supported local refspec contexts
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_remotes_refspecs_no_credentials_and_legacy_global_unchanged() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    assert_eq!(
        run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                "https://alice:SUPER_SECRET_TOKEN_99@invalid.example/org/repo.git",
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(
            &[
                "remote",
                "add",
                "upstream",
                "https://invalid.example/up.git"
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["config", "set", "remotes.all", "origin upstream"], &repo)
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["branch", "topic"], &repo).status.code(),
        Some(0)
    );

    // Seed cached remote-tracking branch for local-only refspec suggestions.
    run_async(async {
        let store = libra::storage::runtime::open_git_store_read_write(&repo.join(".libra"))
            .await
            .expect("open git store rw");
        store
            .update_ref_cas(
                &libra::storage::RefKey::RemoteBranch {
                    remote: "origin".to_string(),
                    name: "prod".to_string(),
                },
                None,
                Some(&libra::storage::RefTarget::Direct(head_oid)),
                &[],
            )
            .await
            .expect("seed origin/prod");
    });

    // 1. Assigned remote selectors return configured names and NEVER emit credential-bearing URLs.
    for (words, idx) in [
        (&["libra", "push", ""][..], 2usize),
        (&["libra", "fetch", ""][..], 2),
        (&["libra", "pull", ""][..], 2),
        (&["libra", "remote", "show", ""][..], 3),
        (&["libra", "ls-remote", ""][..], 2),
        (&["libra", "agent", "push", "--remote", ""][..], 4),
        (
            &["libra", "config", "generate-ssh-key", "--remote", ""][..],
            4,
        ),
    ] {
        let out = run_dynamic_complete_callback("fish", words, idx, &repo, &home, &[]);
        let raw_stdout = String::from_utf8_lossy(&out.stdout);
        let non_flag_lines: Vec<&str> = raw_stdout
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('-'))
            .collect();
        assert!(
            !raw_stdout.contains("SUPER_SECRET_TOKEN_99")
                && !raw_stdout.contains("example.com")
                && non_flag_lines
                    .iter()
                    .all(|l| !l.contains("https://") && !l.contains("://")),
            "remote completion must never emit credential-bearing URLs:\n{raw_stdout}"
        );
        let vals = parse_dynamic_candidate_values("fish", &out);
        assert_eq!(vals, vec!["origin".to_string(), "upstream".to_string()]);
    }

    // `remote update` also includes `remotes.<group>` group names.
    let update_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "remote", "update", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        update_vals,
        vec![
            "all".to_string(),
            "origin".to_string(),
            "upstream".to_string()
        ]
    );

    // 2. Local refspec contexts (zero network contact).
    let push_src = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "push", "origin", "to"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(push_src, vec!["topic".to_string()]);

    let push_dst = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "push", "origin", "topic:pr"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(push_dst, vec!["topic:prod".to_string()]);

    let fetch_src = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "fetch", "origin", "pr"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(fetch_src, vec!["prod".to_string()]);

    let fetch_multi = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "fetch", "-m", "origin", "up"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(fetch_multi, vec!["upstream".to_string()]);

    // Creation / unsupported remote positions return empty.
    for (words, idx) in [
        (&["libra", "remote", "add", ""][..], 3usize),
        (&["libra", "remote", "rename", "origin", ""][..], 4),
        (&["libra", "archive", "--remote", ""][..], 3),
    ] {
        let vals = parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback("bash", words, idx, &repo, &home, &[]),
        );
        assert!(
            vals.is_empty(),
            "{words:?} must not suggest existing remotes"
        );
    }

    // 3. Legacy-only global config (`$HOME/.libra/config.db`) is readable strictly read-only
    //    and remains byte-for-byte unchanged without creating `$XDG_CONFIG_HOME/libra`.
    let legacy_home = dir.path().join("legacy-home");
    let legacy_dot_libra = legacy_home.join(".libra");
    std::fs::create_dir_all(&legacy_dot_libra).expect("create legacy ~/.libra");
    let legacy_db = legacy_dot_libra.join("config.db");
    run_async(async {
        use sea_orm::ConnectionTrait;
        let conn = libra::internal::db::create_database(legacy_db.to_str().unwrap())
            .await
            .expect("create legacy global config db");
        conn.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS config_kv (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL, value TEXT NOT NULL, encrypted INTEGER NOT NULL DEFAULT 0); \
             INSERT INTO config_kv (key, value, encrypted) VALUES ('remote.legacy-global.url', 'https://user:SECRET@legacy.invalid/r.git', 0);",
        )
        .await
        .expect("seed legacy remote");
        // Drop schema_versions to simulate a pure pre-migration legacy global config DB.
        let _ = conn
            .execute_unprepared("DROP TABLE IF EXISTS schema_versions")
            .await;
        let _ = conn.close().await;
    });
    let before_legacy_bytes = std::fs::read(&legacy_db).expect("read legacy db before");
    let xdg_libra_dir = legacy_home.join(".config").join("libra");
    assert!(!xdg_libra_dir.exists());

    let out_legacy = run_dynamic_complete_callback(
        "bash",
        &["libra", "push", "legacy"],
        2,
        &repo,
        &legacy_home,
        &[],
    );
    assert_eq!(
        parse_dynamic_candidate_values("bash", &out_legacy),
        vec!["legacy-global".to_string()]
    );
    assert_eq!(
        std::fs::read(&legacy_db).expect("read legacy db after"),
        before_legacy_bytes,
        "legacy global config.db must remain byte-for-byte unchanged"
    );
    assert!(
        !xdg_libra_dir.exists(),
        "completion must never migrate or create XDG config directory"
    );
}

// ---------------------------------------------------------------------------
// CP-10: Registered worktree selectors
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_worktrees_scope_filters_and_whitespace_paths() {
    use std::process::Command;

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    let spaced_wt = dir.path().join("my spaced worktree");
    let locked_wt = dir.path().join("locked-wt");
    assert_eq!(
        run_libra_command(
            &[
                "worktree",
                "add",
                "wt-spaced",
                "--path",
                spaced_wt.to_str().unwrap(),
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(
            &[
                "worktree",
                "add",
                "wt-locked",
                "--path",
                locked_wt.to_str().unwrap(),
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["worktree", "lock", "wt-locked"], &repo)
            .status
            .code(),
        Some(0)
    );

    let canonical_spaced = libra::utils::util::normalize_canonical_path(
        std::fs::canonicalize(&spaced_wt).unwrap_or(spaced_wt.clone()),
    )
    .to_string_lossy()
    .into_owned();

    // Remove/move-source return registered linked worktrees (both names and paths).
    let remove_names = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "remove", "wt-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        remove_names,
        vec!["wt-locked".to_string(), "wt-spaced".to_string()]
    );

    let move_from_paths = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "move", "--from-path", ""],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        move_from_paths.contains(&canonical_spaced),
        "expected spaced worktree path `{canonical_spaced}` in {move_from_paths:?}"
    );

    // `lock` returns unlocked linked worktree; `unlock` returns locked linked worktree.
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "worktree", "lock", "wt-"],
                3,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["wt-spaced".to_string()]
    );
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "worktree", "unlock", "wt-"],
                3,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["wt-locked".to_string()]
    );

    // Linked-worktree discovery from inside `spaced_wt` sees the shared repository registry.
    let from_linked = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "wt", "remove", "wt-"],
            3,
            &spaced_wt,
            &home,
            &[],
        ),
    );
    assert_eq!(
        from_linked,
        vec!["wt-locked".to_string(), "wt-spaced".to_string()]
    );

    // `worktree add <new_name> <target_ref>` completes target refs, while `<new_name>` stays creation-only.
    assert!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "worktree", "add", "wt-"],
                3,
                &repo,
                &home,
                &[],
            ),
        )
        .is_empty()
    );
    let add_target = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "add", "wt-new", "ma"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(add_target, vec!["main".to_string()]);

    // Real bash fixture: spaced worktree path remains a single unsplit COMPREPLY entry.
    if Command::new("bash").arg("--version").output().is_ok() {
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let libra_bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_libra"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&libra_bin, bin_dir.join("libra")).expect("symlink libra");
        #[cfg(windows)]
        std::fs::copy(&libra_bin, bin_dir.join("libra.exe")).expect("copy libra");
        let path_env = {
            let existing = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin_dir];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).expect("join PATH")
        };
        let probe = format!(
            r#"
set -eo pipefail
eval "$(libra completions bash --dynamic)"
COMP_WORDS=(libra worktree remove --path "{}")
COMP_CWORD=4
_clap_complete_libra libra "{}" "--path"
printf 'COUNT:%d\n' "${{#COMPREPLY[@]}}"
for item in "${{COMPREPLY[@]}}"; do
    printf 'ITEM:%s\n' "$item"
done
"#,
            canonical_spaced, canonical_spaced
        );
        let res = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &probe])
            .current_dir(&repo)
            .env("HOME", &home)
            .env("PATH", &path_env)
            .output()
            .expect("run bash spaced worktree fixture");
        assert!(res.status.success());
        let stdout = String::from_utf8_lossy(&res.stdout);
        assert!(
            stdout.contains("COUNT:1") && stdout.contains(&format!("ITEM:{canonical_spaced}")),
            "spaced worktree path must survive bash insertion unsplit:\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// CP-11: Stash selectors
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_stash_selectors_order_and_privacy() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    // Empty stash storage yields no candidates.
    assert!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "stash", "pop", ""],
                3,
                &repo,
                &home,
                &[],
            ),
        )
        .is_empty()
    );

    // Create two stashes with sensitive file contents and sensitive stash messages.
    std::fs::write(repo.join("README.md"), "TOP_SECRET_FILE_BODY_1\n").expect("modify 1");
    assert_eq!(
        run_libra_command(&["stash", "push", "-m", "SENSITIVE_TOKEN_FIRST"], &repo)
            .status
            .code(),
        Some(0)
    );
    std::fs::write(repo.join("README.md"), "TOP_SECRET_FILE_BODY_2\n").expect("modify 2");
    assert_eq!(
        run_libra_command(&["stash", "push", "-m", "SENSITIVE_TOKEN_SECOND"], &repo)
            .status
            .code(),
        Some(0)
    );

    // Remove stash-stack.lock if created by push so we can prove completion never recreates it.
    let lock_file = repo.join(".libra/stash-stack.lock");
    let _ = std::fs::remove_file(&lock_file);

    for sub in ["pop", "apply", "drop", "show"] {
        let out = run_dynamic_complete_callback(
            "fish",
            &["libra", "stash", sub, ""],
            3,
            &repo,
            &home,
            &[],
        );
        let raw = String::from_utf8_lossy(&out.stdout);
        assert!(
            !raw.contains("TOP_SECRET_FILE_BODY") && !raw.contains("SENSITIVE_TOKEN"),
            "stash completion descriptions must never leak file contents or sensitive payloads:\n{raw}"
        );
        let vals = parse_dynamic_candidate_values("fish", &out);
        assert_eq!(
            vals,
            vec!["stash@{0}".to_string(), "stash@{1}".to_string()],
            "`stash {sub}` must return stash references in stack order"
        );
    }

    // `stash branch <new-branch> [<stash>]`: pos 0 is creation-only, pos 1 is stash selector.
    assert!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "stash", "branch", ""],
                3,
                &repo,
                &home,
                &[],
            ),
        )
        .is_empty()
    );
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "stash", "branch", "recovered", "stash@"],
                4,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["stash@{0}".to_string(), "stash@{1}".to_string()]
    );
    assert!(
        !lock_file.exists(),
        "read-only stash completion must never create stash-stack.lock"
    );
}

// ---------------------------------------------------------------------------
// CP-12: Contextual agent-name selectors
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_agents_distinguishes_supported_enabled_observed_and_no_exec() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    // Mark ONLY `claude-code` as installed on disk (without touching other agents).
    std::fs::create_dir_all(repo.join(".claude")).expect("create .claude");
    std::fs::write(
        repo.join(".claude/settings.json"),
        r#"{"hooks":{"SessionStart":[{"command":"libra hooks claude"}]}}"#,
    )
    .expect("write claude settings");

    // Seed an observed `opencode` session in the repo capture store.
    let capture_store = open_test_capture_store_rw(&repo.join(".libra"));
    run_async(async {
        capture_store
            .upsert_session(&libra::storage::AgentSessionRecord {
                session_id: "sess-obs-opencode".to_string(),
                agent_kind: libra::storage::CaptureAgentKind::Opencode,
                provider_session_id: "prov-oc-1".to_string(),
                thread_id: None,
                state: libra::storage::CaptureSessionState::Active,
                working_dir: repo.to_string_lossy().into_owned(),
                worktree_id: None,
                parent_commit: None,
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at: 1_700_000_000,
                last_event_at: 1_700_000_010,
                stopped_at: None,
                schema_version: 1,
                sync_revision: 1,
                repo_id: None,
                workspace_id: None,
                workspace_fence: None,
                scope_state: libra::storage::CaptureScopeState::LegacyUnknown,
            })
            .await
            .expect("seed observed opencode session");
    });

    // Place a poison `claude` executable on PATH to prove zero external binaries are executed.
    let poison_bin = dir.path().join("poison-bin");
    let poison_marker = dir.path().join("poison-executed");
    std::fs::create_dir_all(&poison_bin).expect("create poison-bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = poison_bin.join("claude");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch \"{}\"\n", poison_marker.display()),
        )
        .expect("write poison binary");
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }
    let poison_path = format!(
        "{}:{}",
        poison_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. `agent enable --agent` and positional alias `agent add` return all 6 supported slugs.
    let enable_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "enable", "--agent", ""],
            4,
            &repo,
            &home,
            &[("PATH", &poison_path)],
        ),
    );
    let add_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "add", ""],
            3,
            &repo,
            &home,
            &[("PATH", &poison_path)],
        ),
    );
    assert_eq!(enable_vals, add_vals);
    assert!(enable_vals.contains(&"claude-code".to_string()));
    assert!(enable_vals.contains(&"grok".to_string()));
    assert!(!enable_vals.contains(&"gemini".to_string()));

    // 2. `agent disable --agent` and alias `agent remove` return ONLY currently enabled `claude-code`.
    let disable_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "disable", "--agent", ""],
            4,
            &repo,
            &home,
            &[("PATH", &poison_path)],
        ),
    );
    let remove_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "remove", ""],
            3,
            &repo,
            &home,
            &[("PATH", &poison_path)],
        ),
    );
    assert_eq!(disable_vals, vec!["claude-code".to_string()]);
    assert_eq!(remove_vals, disable_vals);

    // 3. `agent session list --agent` returns observed `opencode`.
    let observed_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "session", "list", "--agent", ""],
            5,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(observed_vals, vec!["opencode".to_string()]);

    // 4. `agent import --agent` returns importable slugs (excludes `grok`).
    let import_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "import", "--agent", ""],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(import_vals.contains(&"claude-code".to_string()));
    assert!(!import_vals.contains(&"grok".to_string()));

    // 5. `review --agent` and `investigate start --agent` return launchable slugs.
    let review_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "review", "--agent", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        review_vals,
        vec![
            "claude-code".to_string(),
            "codex".to_string(),
            "opencode".to_string()
        ]
    );

    assert!(
        !poison_marker.exists(),
        "agent completion must never execute external agent binaries"
    );
}

// ---------------------------------------------------------------------------
// CP-13: Session selectors
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_sessions_scope_lifecycle_jsonl_and_redaction() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    let capture_store = open_test_capture_store_rw(&repo.join(".libra"));
    let make_sess = |id: &str,
                     state: libra::storage::CaptureSessionState,
                     scope_state: libra::storage::CaptureScopeState,
                     wt: Option<&str>| {
        let is_scoped = scope_state == libra::storage::CaptureScopeState::Scoped;
        libra::storage::AgentSessionRecord {
            session_id: id.to_string(),
            agent_kind: libra::storage::CaptureAgentKind::ClaudeCode,
            provider_session_id: format!("prov-{id}"),
            thread_id: None,
            state,
            working_dir: repo.to_string_lossy().into_owned(),
            worktree_id: if is_scoped {
                Some(wt.unwrap_or_default().to_string())
            } else {
                wt.map(str::to_string)
            },
            parent_commit: None,
            parent_session_id: None,
            metadata_json: r#"{"prompt":"PRIVATE_USER_PROMPT_DO_NOT_LEAK"}"#.to_string(),
            redaction_report: "{}".to_string(),
            started_at: 1_700_000_000,
            last_event_at: 1_700_000_100,
            stopped_at: None,
            schema_version: 1,
            sync_revision: 1,
            repo_id: is_scoped.then(|| "repo-scope-1".to_string()),
            workspace_id: is_scoped.then(|| "ws-scope-1".to_string()),
            workspace_fence: is_scoped.then_some(1),
            scope_state,
        }
    };

    run_async(async {
        for rec in [
            make_sess(
                "sess-active-main-full-id",
                libra::storage::CaptureSessionState::Active,
                libra::storage::CaptureScopeState::Scoped,
                None,
            ),
            make_sess(
                "sess-stopped-main-full-id",
                libra::storage::CaptureSessionState::Stopped,
                libra::storage::CaptureScopeState::Scoped,
                None,
            ),
            make_sess(
                "sess-active-foreign-wt",
                libra::storage::CaptureSessionState::Active,
                libra::storage::CaptureScopeState::Scoped,
                Some("wt-other-99"),
            ),
            make_sess(
                "sess-legacy-unscoped-id",
                libra::storage::CaptureSessionState::Active,
                libra::storage::CaptureScopeState::LegacyUnknown,
                None,
            ),
            make_sess(
                "sess-quarantined-id",
                libra::storage::CaptureSessionState::Quarantined,
                libra::storage::CaptureScopeState::Scoped,
                None,
            ),
        ] {
            capture_store
                .upsert_session(&rec)
                .await
                .expect("seed session");
        }
    });

    // Seed JSONL session directory for `agent session derive-tool-calls`.
    std::fs::create_dir_all(repo.join(".libra/sessions/agent/jsonl-session-alpha"))
        .expect("create jsonl session dir");

    // 1. `agent session show`, `agent graph`, `agent checkpoint list --session` see full IDs and redact metadata.
    for (words, idx) in [
        (&["libra", "agent", "session", "show", "sess-"][..], 4usize),
        (&["libra", "agent", "graph", "sess-"][..], 3),
        (
            &["libra", "agent", "checkpoint", "list", "--session", "sess-"][..],
            5,
        ),
    ] {
        let out = run_dynamic_complete_callback("fish", words, idx, &repo, &home, &[]);
        let raw = String::from_utf8_lossy(&out.stdout);
        assert!(
            !raw.contains("PRIVATE_USER_PROMPT_DO_NOT_LEAK"),
            "session help must never leak prompt/transcript payloads:\n{raw}"
        );
        let vals = parse_dynamic_candidate_values("fish", &out);
        assert!(vals.contains(&"sess-active-main-full-id".to_string()));
        assert!(vals.contains(&"sess-stopped-main-full-id".to_string()));
    }

    // 2. `agent session stop` enforces current-worktree `scoped` + active/pending/condensed eligibility.
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "agent", "session", "stop", "sess-"],
                4,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["sess-active-main-full-id".to_string()]
    );

    // 3. `agent session resume` enforces current-worktree `scoped` + `stopped` eligibility.
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "agent", "session", "resume", "sess-"],
                4,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["sess-stopped-main-full-id".to_string()]
    );

    // 4. `agent session derive-tool-calls` reads `<storage>/sessions/agent/` JSONL store.
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "agent", "session", "derive-tool-calls", "jsonl-"],
                4,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["jsonl-session-alpha".to_string()]
    );

    // 5. `worktree doctor <ws> --adopt-capture-session` returns ONLY `legacy_unknown` sessions.
    assert_eq!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &[
                    "libra",
                    "worktree",
                    "doctor",
                    "ws-1",
                    "--adopt-capture-session",
                    "sess-",
                ],
                5,
                &repo,
                &home,
                &[],
            ),
        ),
        vec!["sess-legacy-unscoped-id".to_string()]
    );
}

// ---------------------------------------------------------------------------
// CP-14: Checkpoint selectors
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_checkpoints_visibility_rewind_filter_and_no_payload_leak() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let capture_store = open_test_capture_store_rw(&repo.join(".libra"));
    run_async(async {
        capture_store
            .upsert_session(&libra::storage::AgentSessionRecord {
                session_id: "sess-ckpt-1".to_string(),
                agent_kind: libra::storage::CaptureAgentKind::ClaudeCode,
                provider_session_id: "prov-ckpt-1".to_string(),
                thread_id: None,
                state: libra::storage::CaptureSessionState::Active,
                working_dir: repo.to_string_lossy().into_owned(),
                worktree_id: None,
                parent_commit: Some(head_oid.clone()),
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at: 1_700_000_000,
                last_event_at: 1_700_000_010,
                stopped_at: None,
                schema_version: 1,
                sync_revision: 1,
                repo_id: None,
                workspace_id: None,
                workspace_fence: None,
                scope_state: libra::storage::CaptureScopeState::LegacyUnknown,
            })
            .await
            .expect("seed parent session");
        capture_store
            .upsert_checkpoint(&libra::storage::AgentCheckpointRecord {
                checkpoint_id: "ckpt-rewindable-01".to_string(),
                session_id: "sess-ckpt-1".to_string(),
                parent_checkpoint_id: None,
                scope: libra::storage::CaptureCheckpointScope::Committed,
                parent_commit: Some(head_oid.clone()),
                tree_oid: head_oid.clone(),
                metadata_blob_oid: head_oid.clone(),
                traces_commit: head_oid.clone(),
                tool_use_id: None,
                subagent_session_id: None,
                description: Some("UNTRUSTED_PROMPT_SECRET_1".to_string()),
                created_at: 1_700_000_020,
                sync_revision: 1,
            })
            .await
            .expect("seed rewindable checkpoint");
        capture_store
            .upsert_checkpoint(&libra::storage::AgentCheckpointRecord {
                checkpoint_id: "ckpt-unborn-02".to_string(),
                session_id: "sess-ckpt-1".to_string(),
                parent_checkpoint_id: None,
                scope: libra::storage::CaptureCheckpointScope::Temporary,
                parent_commit: None,
                tree_oid: head_oid.clone(),
                metadata_blob_oid: head_oid.clone(),
                traces_commit: head_oid,
                tool_use_id: None,
                subagent_session_id: None,
                description: Some("UNTRUSTED_PROMPT_SECRET_2".to_string()),
                created_at: 1_700_000_030,
                sync_revision: 1,
            })
            .await
            .expect("seed non-rewindable checkpoint");
    });

    let before_repo = snapshot_tree_bytes(&repo);

    for sub in ["show", "export"] {
        let out = run_dynamic_complete_callback(
            "fish",
            &["libra", "agent", "checkpoint", sub, "ckpt-"],
            4,
            &repo,
            &home,
            &[],
        );
        let raw = String::from_utf8_lossy(&out.stdout);
        assert!(
            !raw.contains("UNTRUSTED_PROMPT_SECRET"),
            "checkpoint completion must exclude description/prompt payloads:\n{raw}"
        );
        let vals = parse_dynamic_candidate_values("fish", &out);
        assert_eq!(
            vals,
            vec![
                "ckpt-rewindable-01".to_string(),
                "ckpt-unborn-02".to_string()
            ]
        );
    }

    // `checkpoint rewind` only suggests checkpoints with a valid `parent_commit`.
    let rewind_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "checkpoint", "rewind", "ckpt-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(rewind_vals, vec!["ckpt-rewindable-01".to_string()]);

    // Zero materialization or export writes occurred.
    assert_eq!(snapshot_tree_bytes(&repo), before_repo);
}

// ---------------------------------------------------------------------------
// CP-15: Workspace selectors (ordinary vs diagnostic doctor scope)
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_workspaces_ordinary_vs_doctor_scope_and_no_mutation() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    let current_repo_id = "repo-current-id-001";
    let foreign_repo_id = "repo-foreign-id-999";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    run_async(async {
        let state_store =
            libra::storage::runtime::open_git_state_store_read_write(&repo.join(".libra"))
                .await
                .expect("open git state store rw");
        let now = chrono::Utc::now().timestamp_millis();
        for (ws_id, rid, wt_id, path_suffix, state) in [
            (
                "ws-current-01",
                current_repo_id,
                Some("wt-cur-1"),
                "cur-ws",
                libra::storage::WorkspaceRecordState::Active,
            ),
            (
                "ws-foreign-99",
                foreign_repo_id,
                Some("wt-for-99"),
                "foreign-ws",
                libra::storage::WorkspaceRecordState::Orphaned,
            ),
        ] {
            state_store
                .acquire_workspace_lease(&libra::storage::WorkspaceRecordRow {
                    workspace_id: ws_id.to_string(),
                    repo_id: rid.to_string(),
                    kind: libra::storage::WorkspaceRecordKind::Linked,
                    worktree_id: wt_id.map(str::to_string),
                    path: dir.path().join(path_suffix).to_string_lossy().into_owned(),
                    owner_kind: libra::storage::WorkspaceRecordOwnerKind::Agent,
                    owner_id: Some("owner-1".to_string()),
                    task_id: None,
                    session_id: None,
                    base_commit: None,
                    branch: Some("main".to_string()),
                    state,
                    lease_owner: Some("proc-1".to_string()),
                    lease_fence: 1,
                    lease_expires_at: Some(now + 60_000),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .expect("seed workspace record");
        }
    });

    let before = snapshot_tree_bytes(&repo.join(".libra"));

    // Ordinary `agent workspace show` hides foreign-repo workspace records.
    let ordinary = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "workspace", "show", "ws-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(ordinary, vec!["ws-current-01".to_string()]);

    // Diagnostic `worktree doctor` (and `wt doctor` alias) exposes BOTH current and foreign-repo records.
    let doctor = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "doctor", "ws-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        doctor,
        vec!["ws-current-01".to_string(), "ws-foreign-99".to_string()]
    );

    let wt_alias_doctor = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "wt", "doctor", "ws-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(wt_alias_doctor, doctor);

    // Zero adoption/repair mutations.
    assert_eq!(snapshot_tree_bytes(&repo.join(".libra")), before);
}

// ---------------------------------------------------------------------------
// CP-16: Automation rule names
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_automation_rules_linked_worktree_overlay_and_malformed_config() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    let wt_dir = dir.path().join("linked-auto-wt");
    assert_eq!(
        run_libra_command(
            &[
                "worktree",
                "add",
                "wt-auto",
                "--path",
                wt_dir.to_str().unwrap(),
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );

    let marker = dir.path().join("rule-must-never-execute");
    let marker_toml = marker.display().to_string().replace('\\', "\\\\");
    std::fs::write(
        repo.join(".libra/automations.toml"),
        format!(
            r#"
[[rules]]
id = "lint-check"
enabled = true
[rules.trigger]
kind = "vcs"
event = "post_commit"
[rules.action]
kind = "shell"
command = "touch {} # SECRET_ACTION_TOKEN"

[[rules]]
id = "nightly-review"
enabled = false
[rules.trigger]
kind = "cron"
schedule = "0 0 * * *"
[rules.action]
kind = "prompt"
prompt = "PRIVATE_AUTOMATION_PROMPT"
"#,
            marker_toml
        ),
    )
    .expect("write common automations.toml");

    let out = run_dynamic_complete_callback(
        "fish",
        &["libra", "automation", "run", "--rule", ""],
        4,
        &repo,
        &home,
        &[],
    );
    let raw = String::from_utf8_lossy(&out.stdout);
    assert!(
        !raw.contains("SECRET_ACTION_TOKEN") && !raw.contains("PRIVATE_AUTOMATION_PROMPT"),
        "automation completion must never leak shell commands or prompts:\n{raw}"
    );
    assert_eq!(
        parse_dynamic_candidate_values("fish", &out),
        vec!["lint-check".to_string(), "nightly-review".to_string()]
    );
    assert!(
        !marker.exists(),
        "automation completion must never execute rules"
    );

    // Linked worktree without overlay inherits common automations.toml.
    let wt_inherited = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "automation", "run", "--rule", ""],
            4,
            &wt_dir,
            &home,
            &[],
        ),
    );
    assert_eq!(
        wt_inherited,
        vec!["lint-check".to_string(), "nightly-review".to_string()]
    );

    // Linked worktree overlay wins completely (whole-file overlay-wins, matching AutomationConfig).
    std::fs::write(
        wt_dir.join(".libra/automations.toml"),
        r#"
[[rules]]
id = "wt-only-rule"
enabled = true
[rules.trigger]
kind = "vcs"
event = "post_commit"
[rules.action]
kind = "shell"
command = "echo ok"
"#,
    )
    .expect("write linked worktree overlay automations.toml");
    let wt_overlay = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "automation", "run", "--rule", ""],
            4,
            &wt_dir,
            &home,
            &[],
        ),
    );
    assert_eq!(wt_overlay, vec!["wt-only-rule".to_string()]);

    // Malformed TOML fails closed cleanly to empty candidates.
    std::fs::write(
        wt_dir.join(".libra/automations.toml"),
        "[[rules\ninvalid = [",
    )
    .expect("write malformed automations.toml");
    assert!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "automation", "run", "--rule", ""],
                4,
                &wt_dir,
                &home,
                &[],
            ),
        )
        .is_empty()
    );
}

// ---------------------------------------------------------------------------
// CP-17: Operation references
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_operations_index_order_restore_eligibility_and_redaction() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let repo_id = "repo-op-test-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    run_async(async {
        let state_store =
            libra::storage::runtime::open_git_state_store_read_write(&repo.join(".libra"))
                .await
                .expect("open git state store rw");
        let make_op =
            |id: &str, status: &str, restorable: bool, wt: Option<&str>, end_ts: i64, cmd: &str| {
                libra::storage::OperationRecord {
                    op_id: id.to_string(),
                    repo_id: repo_id.to_string(),
                    format_version: 2,
                    kind: "normal".to_string(),
                    status: status.to_string(),
                    command_name: Some(cmd.to_string()),
                    description: Some("SENSITIVE_OP_DESCRIPTION_DO_NOT_LEAK".to_string()),
                    args_digest: None,
                    actor: Some("SENSITIVE_ACTOR_EMAIL@example.com".to_string()),
                    worktree_id: wt.map(str::to_string),
                    scope_kind: libra::storage::OperationScopeKind::Main,
                    scope_provenance: libra::storage::OperationScopeProvenance::Declared,
                    pre_view_oid: head_oid.clone(),
                    post_view_oid: head_oid.clone(),
                    restores_op_id: None,
                    reverts_op_id: None,
                    predecessor_map_oid: None,
                    causal_context_id: None,
                    restorable,
                    control_slot: None,
                    claim_owner: None,
                    start_ts: end_ts - 10,
                    end_ts: Some(end_ts),
                }
            };

        state_store
            .append_operation_atomic(
                &make_op(
                    "op-0001-oldest",
                    "success",
                    true,
                    Some("main"),
                    1_000,
                    "commit",
                ),
                &[],
                None,
            )
            .await
            .expect("append op 1");
        state_store
            .append_operation_atomic(
                &make_op(
                    "op-0002-failed",
                    "failed",
                    false,
                    Some("main"),
                    2_000,
                    "merge",
                ),
                &["op-0001-oldest".to_string()],
                None,
            )
            .await
            .expect("append op 2");
        state_store
            .append_operation_atomic(
                &make_op(
                    "op-0003-newest",
                    "success",
                    true,
                    Some("main"),
                    3_000,
                    "branch",
                ),
                &["op-0002-failed".to_string()],
                None,
            )
            .await
            .expect("append op 3");
    });

    let before = snapshot_tree_bytes(&repo.join(".libra"));

    // 1. `op show` emits `@{0}`, `@{1}`, `@{2}` in newest-first order + full `op_id`s, with sensitive fields redacted.
    let show_out =
        run_dynamic_complete_callback("fish", &["libra", "op", "show", "@{"], 3, &repo, &home, &[]);
    let show_raw = String::from_utf8_lossy(&show_out.stdout);
    assert!(
        !show_raw.contains("SENSITIVE_OP_DESCRIPTION") && !show_raw.contains("SENSITIVE_ACTOR"),
        "op completion descriptions must exclude stored sensitive metadata:\n{show_raw}"
    );
    let show_indices = parse_dynamic_candidate_values("fish", &show_out);
    assert!(
        show_indices.len() >= 3
            && show_indices[0] == "@{0}"
            && show_indices[1] == "@{1}"
            && show_indices[2] == "@{2}",
        "expected canonical index ordering @{{0}}, @{{1}}, @{{2}}, got {show_indices:?}"
    );

    let show_ids = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "show", "op-000"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        show_ids,
        vec![
            "op-0003-newest".to_string(),
            "op-0002-failed".to_string(),
            "op-0001-oldest".to_string()
        ]
    );

    // 2. `op restore` filters out failed/non-restorable operations (`op-0002-failed`).
    let restore_ids = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "restore", "op-000"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        restore_ids,
        vec!["op-0003-newest".to_string(), "op-0001-oldest".to_string()]
    );

    // Zero restore or DB mutations occurred.
    assert_eq!(snapshot_tree_bytes(&repo.join(".libra")), before);
}

// ---------------------------------------------------------------------------
// CP-18: Existing layer names
// ---------------------------------------------------------------------------

#[test]
fn completions_dynamic_layers_worktree_scoped_and_creation_arg_preserved() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    let wt_dir = dir.path().join("linked-layer-wt");
    assert_eq!(
        run_libra_command(
            &[
                "worktree",
                "add",
                "wt-layers",
                "--path",
                wt_dir.to_str().unwrap(),
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );

    let layer_src = dir.path().join("layer-src");
    std::fs::create_dir_all(&layer_src).expect("layer-src dir");
    std::fs::write(layer_src.join("overlay.txt"), "overlay\n").expect("write overlay file");

    // Register layers in main worktree and a distinct layer in the linked worktree.
    assert_eq!(
        run_libra_command(
            &[
                "layer",
                "add",
                "base-layer",
                "--source",
                layer_src.to_str().unwrap()
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(
            &[
                "layer",
                "add",
                "dev-overlay",
                "--source",
                layer_src.to_str().unwrap(),
                "--disabled",
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(
            &[
                "layer",
                "add",
                "wt-only-layer",
                "--source",
                layer_src.to_str().unwrap()
            ],
            &wt_dir
        )
        .status
        .code(),
        Some(0)
    );

    let before_main = snapshot_tree_bytes(&repo);

    // Main worktree selectors see only main's layers.
    for (words, idx) in [
        (&["libra", "layer", "enable", ""][..], 3usize),
        (&["libra", "layer", "disable", ""][..], 3),
        (&["libra", "layer", "remove", ""][..], 3),
        (&["libra", "layer", "unapply", "--layer", ""][..], 4),
    ] {
        let vals = parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback("bash", words, idx, &repo, &home, &[]),
        );
        assert_eq!(
            vals,
            vec!["base-layer".to_string(), "dev-overlay".to_string()],
            "main worktree {words:?} must return scoped layers only"
        );
    }

    // Linked worktree sees ONLY its own scoped layer.
    let wt_vals = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "layer", "enable", ""],
            3,
            &wt_dir,
            &home,
            &[],
        ),
    );
    assert_eq!(wt_vals, vec!["wt-only-layer".to_string()]);

    // `layer add <name>` remains a creation arg (returns empty).
    assert!(
        parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "layer", "add", ""],
                3,
                &repo,
                &home,
                &[],
            ),
        )
        .is_empty()
    );

    // Zero layer materialization or cleanup occurred.
    assert_eq!(snapshot_tree_bytes(&repo), before_main);
    assert!(
        !repo.join("overlay.txt").exists(),
        "layer completion must never materialize layer files"
    );
}

// ---------------------------------------------------------------------------
// CP-19: Coverage ledger reconciliation guard (all compiled feature profiles)
// ---------------------------------------------------------------------------

fn feature_profile_active_in_current_build(profile: &str) -> bool {
    match profile {
        "default" => true,
        "fastcdc" => cfg!(feature = "fastcdc"),
        "unix" => cfg!(unix),
        "unix,worktree-fuse" => cfg!(all(unix, feature = "worktree-fuse")),
        "non-worktree-fuse" => !cfg!(all(unix, feature = "worktree-fuse")),
        _ => false,
    }
}

fn collect_live_cli_inventory(root: &clap::Command) -> Vec<(String, String, bool)> {
    // Returns (command_path, arg_id, is_hidden).
    let mut rows = Vec::new();

    for arg in root.get_arguments() {
        let id = arg.get_id().as_str();
        if matches!(id, "help" | "version") {
            continue;
        }
        rows.push(("(root)".to_string(), id.to_string(), arg.is_hide_set()));
    }

    fn walk(cmd: &clap::Command, prefix: &mut Vec<String>, out: &mut Vec<(String, String, bool)>) {
        let mut subs: Vec<&clap::Command> = cmd
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
            .collect();
        subs.sort_by_key(|sub| sub.get_name());
        for sub in subs {
            prefix.push(sub.get_name().to_string());
            let path = prefix.join(" ");
            let hidden = sub.is_hide_set();
            out.push((path.clone(), "-".to_string(), hidden));
            if !hidden {
                let mut args: Vec<&clap::Arg> = sub
                    .get_arguments()
                    .filter(|a| {
                        let id = a.get_id().as_str();
                        !matches!(id, "help" | "version") && !a.is_global_set()
                    })
                    .collect();
                args.sort_by_key(|a| a.get_id().as_str());
                for arg in args {
                    out.push((
                        path.clone(),
                        arg.get_id().as_str().to_string(),
                        arg.is_hide_set(),
                    ));
                }
                walk(sub, prefix, out);
            }
            prefix.pop();
        }
    }

    let mut prefix = Vec::new();
    walk(root, &mut prefix, &mut rows);
    rows
}

#[test]
fn completions_coverage_ledger_reconciled() {
    use std::collections::{HashMap, HashSet};

    use libra::internal::completion::{
        registry::{DYNAMIC_EXCLUDED_ARG_KEYS, registered_dynamic_entries},
        static_metadata::{
            SECRET_EXCLUDED_ARG_KEYS, StaticMetadataHint, registered_static_metadata,
        },
    };

    let tsv_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/development/plan/plan-20260923-coverage.tsv");
    let raw = std::fs::read_to_string(&tsv_path).expect("read coverage ledger TSV");

    let valid_static: HashSet<&str> = [
        "grammar",
        "fixed-values",
        "file",
        "directory",
        "free-text",
        "secret",
        "new-name",
        "hidden",
    ]
    .into_iter()
    .collect();
    let valid_dynamic: HashSet<&str> = [
        "existing-object",
        "reuse-provider",
        "not-applicable",
        "external-deferred",
    ]
    .into_iter()
    .collect();

    #[derive(Debug)]
    struct LedgerRow<'a> {
        feature_profile: &'a str,
        static_disp: &'a str,
        dynamic_disp: &'a str,
        owner: &'a str,
        status: &'a str,
        reason: &'a str,
    }

    let mut active_rows: HashMap<(String, String), LedgerRow<'_>> = HashMap::new();
    let mut seen_exact: HashSet<(String, String, String)> = HashSet::new();
    let mut total_rows = 0usize;

    for (line_no, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(
            cols.len(),
            13,
            "coverage ledger line {} must have 13 tab-separated columns, got {}",
            line_no + 1,
            cols.len()
        );
        let cmd_path = cols[0];
        let arg_id = cols[1];
        let feature_profile = cols[2];
        let static_disp = cols[5];
        let dynamic_disp = cols[6];
        let owner = cols[9];
        let status = cols[11];
        let reason = cols[12];

        assert!(
            valid_static.contains(static_disp),
            "invalid static_disposition '{static_disp}' at line {}",
            line_no + 1
        );
        assert!(
            valid_dynamic.contains(dynamic_disp),
            "invalid or unassigned dynamic_disposition '{dynamic_disp}' at line {}",
            line_no + 1
        );
        assert_eq!(
            status,
            "accepted",
            "CP-19 requires every ledger row to be accepted; line {} ({cmd_path} / {arg_id}) has status '{status}'",
            line_no + 1
        );
        assert!(
            !reason.trim().is_empty(),
            "missing reason at line {}",
            line_no + 1
        );
        assert!(
            seen_exact.insert((
                cmd_path.to_string(),
                arg_id.to_string(),
                feature_profile.to_string()
            )),
            "duplicate ledger row ({cmd_path}, {arg_id}, {feature_profile}) at line {}",
            line_no + 1
        );

        total_rows += 1;
        if feature_profile_active_in_current_build(feature_profile) {
            let prev = active_rows.insert(
                (cmd_path.to_string(), arg_id.to_string()),
                LedgerRow {
                    feature_profile,
                    static_disp,
                    dynamic_disp,
                    owner,
                    status,
                    reason,
                },
            );
            assert!(
                prev.is_none(),
                "overlapping active ledger rows for ({cmd_path}, {arg_id})"
            );
        }
    }

    assert!(
        total_rows > 1000,
        "reconciled coverage ledger must cover the full compiled CLI tree (got {total_rows} rows)"
    );

    // 1. Every live compiled CLI node & argument must appear in the active ledger, and every
    //    active ledger row must resolve in the live compiled tree (zero missing, zero stale).
    let root = libra::cli::build_cli_command();
    let live_inventory = collect_live_cli_inventory(&root);
    let mut live_keys: HashSet<(String, String)> = HashSet::new();

    for (cmd_path, arg_id, is_hidden) in &live_inventory {
        let key = (cmd_path.clone(), arg_id.clone());
        live_keys.insert(key.clone());
        let row = active_rows.get(&key).unwrap_or_else(|| {
            panic!("missing CP-19 ledger row for live compiled CLI item ({cmd_path}, {arg_id})")
        });
        if *is_hidden {
            assert_eq!(
                row.static_disp, "hidden",
                "hidden CLI item ({cmd_path}, {arg_id}) must have static_disposition=hidden"
            );
            assert_eq!(row.dynamic_disp, "not-applicable");
        } else {
            assert_ne!(
                row.static_disp, "hidden",
                "public CLI item ({cmd_path}, {arg_id}) must not be marked hidden"
            );
        }
    }

    let stale: Vec<_> = active_rows
        .iter()
        .filter(|(k, _)| !live_keys.contains(*k))
        .map(|((c, a), r)| format!("({c}, {a}, profile={})", r.feature_profile))
        .collect();
    assert!(
        stale.is_empty(),
        "CP-19 ledger contains stale/nonexistent CLI entries for active feature profile: {stale:?}"
    );

    // 2. Every registered dynamic provider entry must be accepted in the ledger with matching owner.
    for entry in registered_dynamic_entries() {
        let cmd_key = if entry.command_path.is_empty() {
            "(root)".to_string()
        } else {
            entry.command_path.to_string()
        };
        let row = active_rows
            .get(&(cmd_key.clone(), entry.arg_id.to_string()))
            .unwrap_or_else(|| {
                panic!(
                    "dynamic registry entry ({}, {}) missing from coverage ledger",
                    entry.command_path, entry.arg_id
                )
            });
        assert!(
            matches!(row.dynamic_disp, "existing-object" | "reuse-provider"),
            "dynamic registry entry ({}, {}) must be existing-object/reuse-provider in ledger, got {}",
            entry.command_path,
            entry.arg_id,
            row.dynamic_disp
        );
        assert_eq!(
            row.owner, entry.owner_card,
            "owner mismatch for ({}, {})",
            entry.command_path, entry.arg_id
        );
        assert_eq!(row.status, "accepted");
    }

    // 3. Every static metadata registration must reconcile with the ledger.
    for entry in registered_static_metadata() {
        let cmd_key = if entry.key.command_path.is_empty() {
            "(root)".to_string()
        } else {
            entry.key.command_path.to_string()
        };
        let arg_key = entry.key.arg_id.unwrap_or("-").to_string();
        if active_rows
            .get(&(cmd_key.clone(), "-".to_string()))
            .is_some_and(|node| node.static_disp == "hidden")
        {
            assert!(
                libra::internal::completion::static_metadata::find_command_by_path(
                    &root,
                    entry.key.command_path
                )
                .is_some(),
                "hidden command '{}' in static metadata must exist in live CLI tree",
                entry.key.command_path
            );
            continue;
        }
        let row = active_rows
            .get(&(cmd_key.clone(), arg_key.clone()))
            .unwrap_or_else(|| {
                panic!("static metadata key ({cmd_key}, {arg_key}) missing from coverage ledger")
            });
        let is_hidden_arg = live_inventory
            .iter()
            .find(|(c, a, _)| c == &cmd_key && a == &arg_key)
            .is_some_and(|(_, _, h)| *h);
        if is_hidden_arg {
            assert_eq!(row.static_disp, "hidden");
            continue;
        }
        match entry.hint {
            StaticMetadataHint::FixedValues(_) => assert_eq!(
                row.static_disp, "fixed-values",
                "fixed-values static metadata ({cmd_key}, {arg_key}) must match ledger"
            ),
            StaticMetadataHint::FilePath => assert_eq!(
                row.static_disp, "file",
                "file path static metadata ({cmd_key}, {arg_key}) must match ledger"
            ),
            StaticMetadataHint::DirPath => assert_eq!(
                row.static_disp, "directory",
                "dir path static metadata ({cmd_key}, {arg_key}) must match ledger"
            ),
            StaticMetadataHint::Grammar => assert_ne!(row.static_disp, "hidden"),
        }
    }

    // 4. Every secret and pure creation/dynamic-excluded key must remain dynamic=not-applicable.
    for excluded in SECRET_EXCLUDED_ARG_KEYS
        .iter()
        .chain(DYNAMIC_EXCLUDED_ARG_KEYS.iter())
    {
        let Some(arg_id) = excluded.arg_id else {
            continue;
        };
        let cmd_key = if excluded.command_path.is_empty() {
            "(root)".to_string()
        } else {
            excluded.command_path.to_string()
        };
        if let Some(row) = active_rows.get(&(cmd_key.clone(), arg_id.to_string())) {
            assert_eq!(
                row.dynamic_disp, "not-applicable",
                "excluded key ({cmd_key}, {arg_id}) must have dynamic=not-applicable in ledger"
            );
            assert!(!row.reason.is_empty());
        }
    }
}

#[cfg(feature = "storage-redb")]
fn init_redb_test_repo_with_commit(repo_dir: &std::path::Path, home_dir: &std::path::Path) {
    use std::process::Command;

    std::fs::create_dir_all(repo_dir).expect("create repo dir");
    std::fs::create_dir_all(home_dir).expect("create home dir");
    let run = |args: &[&str], set_redb_env: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(repo_dir)
            .env("HOME", home_dir)
            .env("XDG_CONFIG_HOME", home_dir.join(".config"))
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                home_dir.join("no-system-config.db"),
            )
            .env_remove("LIBRA_CONFIG_GLOBAL_DB")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        if set_redb_env {
            cmd.env(libra::storage::LIBRA_STORAGE_BACKEND_ENV, "redb");
        } else {
            cmd.env_remove(libra::storage::LIBRA_STORAGE_BACKEND_ENV);
        }
        let out = cmd.output().expect("run libra setup command");
        assert_eq!(
            out.status.code(),
            Some(0),
            "setup command `libra {}` failed:\nstdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run(&["init"], true);
    run(&["config", "set", "user.name", "Test User"], false);
    run(&["config", "set", "user.email", "test@example.com"], false);
    std::fs::write(repo_dir.join("README.md"), "hello redb libra\n").expect("write README.md");
    run(&["add", "README.md"], false);
    run(&["commit", "-m", "initial commit"], false);
}

#[cfg(feature = "storage-redb")]
#[test]
fn completions_dynamic_redb_bounded_refs_large_repo_dwim_notes_and_deadline() {
    use std::time::Instant;

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_redb_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let storage = repo.join(".libra");
    let layout = match libra::storage::manifest::detect_storage_authority(&storage)
        .expect("detect storage authority")
    {
        libra::storage::manifest::StorageAuthority::Manifest(layout) => layout,
        other => panic!("expected Redb manifest layout, got {other:?}"),
    };
    assert_eq!(layout.backend, libra::storage::StorageBackendKind::Redb);

    // Seed > 1,500 local branches, > 600 tags, > 1,060 remote branches across two remotes,
    // custom refs, and two distinct notes refs in single atomic transactions.
    run_async(async {
        use libra::storage::{GitStore as _, RefCasBatchOp, RefKey, RefTarget};

        let store = libra::storage::RedbGitStore::open_read_write(&layout.git_db_path)
            .expect("open redb git store rw");
        let target = RefTarget::Direct(head_oid.clone());
        let mut ops = Vec::with_capacity(3_300);
        for i in 0..1_500usize {
            ops.push(RefCasBatchOp {
                key: RefKey::LocalBranch {
                    name: format!("b-{i:05}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        ops.push(RefCasBatchOp {
            key: RefKey::LocalBranch {
                name: "zzz_beyond_500".to_string(),
            },
            expected: None,
            new_target: Some(target.clone()),
            reflogs: Vec::new(),
        });
        ops.push(RefCasBatchOp {
            key: RefKey::LocalBranch {
                name: "refs/custom/zzz_custom".to_string(),
            },
            expected: None,
            new_target: Some(target.clone()),
            reflogs: Vec::new(),
        });

        for i in 0..600usize {
            ops.push(RefCasBatchOp {
                key: RefKey::Tag {
                    name: format!("refs/tags/t-{i:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        ops.push(RefCasBatchOp {
            key: RefKey::Tag {
                name: "refs/tags/zzz_tag_beyond_500".to_string(),
            },
            expected: None,
            new_target: Some(target.clone()),
            reflogs: Vec::new(),
        });

        // Remote `origin` has > 1,050 branches so `scan_unique_dwim_remote_branches_bounded`
        // hits its per-remote bound and must point-verify `zzz_shared_beyond_cap` against
        // `upstream` to exclude the ambiguous collision while preserving unique DWIM branches.
        for i in 0..1_060usize {
            ops.push(RefCasBatchOp {
                key: RefKey::RemoteBranch {
                    remote: "origin".to_string(),
                    name: format!("rb-{i:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        for (remote, name) in [
            ("origin", "zzz_origin_unique"),
            ("origin", "zzz_shared_beyond_cap"),
            ("upstream", "zzz_upstream_unique"),
            ("upstream", "zzz_shared_beyond_cap"),
        ] {
            ops.push(RefCasBatchOp {
                key: RefKey::RemoteBranch {
                    remote: remote.to_string(),
                    name: name.to_string(),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }

        let outcome = store
            .update_refs_cas_batch_atomic(&ops)
            .await
            .expect("seed redb refs batch");
        assert_eq!(outcome, libra::storage::RefBatchCasOutcome::Applied);

        store
            .put_note("refs/notes/commits", &head_oid, &head_oid, true)
            .await
            .expect("seed commits note");
        store
            .put_note("refs/notes/review", &head_oid, &head_oid, true)
            .await
            .expect("seed review note");
    });

    let before = snapshot_tree_bytes(&storage);

    // 1. Unfiltered `switch ""` caps deterministically at 500 local branches.
    let unfiltered =
        run_dynamic_complete_callback("bash", &["libra", "switch", ""], 2, &repo, &home, &[]);
    let unfiltered_vals = parse_dynamic_candidate_values("bash", &unfiltered);
    assert_eq!(unfiltered_vals.len(), 500);
    assert_eq!(unfiltered_vals[0], "b-00000");
    assert_eq!(unfiltered_vals[499], "b-00499");

    // 2. Prefix match beyond row 500 finds local branch + unique DWIM remote branches and
    //    excludes `zzz_shared_beyond_cap` (which exists on both `origin` and `upstream`).
    let zzz_switch = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "switch", "zzz_"], 2, &repo, &home, &[]),
    );
    assert!(
        zzz_switch.contains(&"zzz_beyond_500".to_string()),
        "expected zzz_beyond_500 in {zzz_switch:?}"
    );
    assert!(
        zzz_switch.contains(&"zzz_origin_unique".to_string()),
        "expected zzz_origin_unique in {zzz_switch:?}"
    );
    assert!(
        zzz_switch.contains(&"zzz_upstream_unique".to_string()),
        "expected zzz_upstream_unique in {zzz_switch:?}"
    );
    assert!(
        !zzz_switch.contains(&"zzz_shared_beyond_cap".to_string()),
        "ambiguous remote branch across truncated remotes must be excluded: {zzz_switch:?}"
    );

    // 3. `load_refs_snapshot` (`log`), tags (`tag -d`), remote-tracking (`branch -d -r`),
    //    full refs (`update-ref`), and distinct notes refs (`notes --ref`).
    let zzz_log = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "log", "zzz_"], 2, &repo, &home, &[]),
    );
    assert!(zzz_log.contains(&"zzz_beyond_500".to_string()));
    assert!(zzz_log.contains(&"zzz_tag_beyond_500".to_string()));

    let zzz_tag = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "tag", "-d", "zzz_"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(zzz_tag, vec!["zzz_tag_beyond_500".to_string()]);

    let zzz_remote = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "branch", "-d", "-r", "origin/zzz_"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        zzz_remote,
        vec![
            "origin/zzz_origin_unique".to_string(),
            "origin/zzz_shared_beyond_cap".to_string(),
        ]
    );

    let full_ref = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "update-ref", "refs/heads/zzz_"],
            2,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(full_ref, vec!["refs/heads/zzz_beyond_500".to_string()]);

    let notes_refs = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(notes_refs.contains(&"commits".to_string()));
    assert!(notes_refs.contains(&"review".to_string()));

    // 4. Cooperative deadline expiry aborts synchronously with `Ok(None)` without background work.
    let ro = libra::storage::RedbGitStore::open_read_only(&layout.git_db_path)
        .expect("open redb git store ro");
    assert_eq!(
        ro.list_local_branches_prefix_bounded_sync("", 500, Instant::now())
            .expect("expired deadline query"),
        None,
        "expired deadline must return Ok(None) immediately"
    );

    assert_eq!(
        snapshot_tree_bytes(&storage),
        before,
        "Redb dynamic completion must remain strictly read-only"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn completions_dynamic_redb_multipage_prefix_sessions_checkpoints_and_workspaces() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_redb_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let current_repo_id = "repo-redb-multipage-001";
    let foreign_repo_id = "repo-redb-foreign-999";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    let storage = repo.join(".libra");
    let layout = match libra::storage::manifest::detect_storage_authority(&storage)
        .expect("detect storage authority")
    {
        libra::storage::manifest::StorageAuthority::Manifest(layout) => layout,
        other => panic!("expected Redb manifest layout, got {other:?}"),
    };

    // 1. Seed > 1,050 sessions (`> MAX_CANDIDATES * 2`) and > 1,050 checkpoints in a single
    //    atomic capture batch, placing target `zzz_*` records at the OLDEST timestamps so they
    //    sit past page 1 of `(started_at DESC, session_id ASC)` / `(created_at DESC, checkpoint_id ASC)`.
    run_async(async {
        use libra::storage::{
            AgentCheckpointRecord, AgentImportTombstoneRecord, AgentSessionRecord,
            CaptureAgentKind, CaptureBatchItem, CaptureBatchPayload, CaptureCheckpointScope,
            CaptureScopeState, CaptureSessionState,
        };

        let capture_store = libra::storage::runtime::open_capture_store_read_write(
            &storage,
            libra::storage::opener::RedbRepairContext::WriteCommand,
        )
        .await
        .expect("open redb capture store rw");

        let make_sess = |id: String, agent: CaptureAgentKind, started_at: i64| AgentSessionRecord {
            session_id: id.clone(),
            agent_kind: agent,
            provider_session_id: format!("prov-{id}"),
            thread_id: None,
            state: CaptureSessionState::Active,
            working_dir: repo.to_string_lossy().into_owned(),
            worktree_id: Some(String::new()),
            parent_commit: Some(head_oid.clone()),
            parent_session_id: None,
            metadata_json: "{}".to_string(),
            redaction_report: "{}".to_string(),
            started_at,
            last_event_at: started_at + 10,
            stopped_at: None,
            schema_version: 1,
            sync_revision: 1,
            repo_id: Some(current_repo_id.to_string()),
            workspace_id: Some("ws-0000".to_string()),
            workspace_fence: Some(1),
            scope_state: CaptureScopeState::Scoped,
        };

        let mut items = Vec::with_capacity(2_110);
        // Oldest target session (past first 1,050 newer sessions) with distinct agent kind.
        items.push(CaptureBatchItem {
            dedup_key: "seed:sess:zzz-old".to_string(),
            payload: CaptureBatchPayload::UpsertSession(make_sess(
                "sess-zzz-oldest".to_string(),
                CaptureAgentKind::Opencode,
                1_600_000_000,
            )),
        });
        items.push(CaptureBatchItem {
            dedup_key: "seed:sess:zzz-tomb".to_string(),
            payload: CaptureBatchPayload::UpsertSession(make_sess(
                "sess-zzz-tombstoned".to_string(),
                CaptureAgentKind::ClaudeCode,
                1_600_000_001,
            )),
        });
        for i in 0..1_050usize {
            let sid = format!("sess-pad-{i:04}");
            items.push(CaptureBatchItem {
                dedup_key: format!("seed:sess:pad:{i:04}"),
                payload: CaptureBatchPayload::UpsertSession(make_sess(
                    sid,
                    CaptureAgentKind::ClaudeCode,
                    1_700_000_000 + (i as i64),
                )),
            });
        }

        // Oldest target checkpoint (past first 1,050 newer checkpoints).
        let make_ckpt = |id: String, created_at: i64| AgentCheckpointRecord {
            checkpoint_id: id,
            session_id: "sess-pad-0000".to_string(),
            parent_checkpoint_id: None,
            scope: CaptureCheckpointScope::Committed,
            parent_commit: Some(head_oid.clone()),
            tree_oid: head_oid.clone(),
            metadata_blob_oid: head_oid.clone(),
            traces_commit: head_oid.clone(),
            tool_use_id: None,
            subagent_session_id: None,
            description: None,
            created_at,
            sync_revision: 1,
        };
        items.push(CaptureBatchItem {
            dedup_key: "seed:ckpt:zzz-old".to_string(),
            payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                "ckpt-zzz-oldest".to_string(),
                1_600_000_000,
            )),
        });
        for i in 0..1_050usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("seed:ckpt:pad:{i:04}"),
                payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                    format!("ckpt-pad-{i:04}"),
                    1_700_000_000 + (i as i64),
                )),
            });
        }

        capture_store
            .append_capture_batch(&items, None)
            .await
            .expect("seed capture batch");
        capture_store
            .put_import_tombstone(&AgentImportTombstoneRecord {
                tombstone_id: "tomb-zzz-1".to_string(),
                agent_kind: "claude_code".to_string(),
                provider_session_id: "prov-sess-zzz-tombstoned".to_string(),
                erased_session_id: "sess-zzz-tombstoned".to_string(),
                source_fingerprint: None,
                erased_at: 1_700_005_000,
            })
            .await
            .expect("seed import tombstone");
    });

    // 2. Seed > 1,050 workspace records (`ws-0000..ws-1049` + `ws-zzz-exact` + `ws-zzz-beyond` +
    //    foreign `ws-zzz-foreign`) inside a single checked Redb write transaction.
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                WorkspaceRecordKind, WorkspaceRecordOwnerKind, WorkspaceRecordRow,
                WorkspaceRecordState,
                codec::encode_versioned,
                git_state_store::redb::{
                    GIT_STATE_CODEC_VERSION, WORKSPACE_RECORD_TABLE,
                    WORKSPACES_BY_REPO_STATE_TABLE, WORKSPACES_BY_REPO_TABLE,
                },
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };

        let db = open_redb_writable(
            &layout.git_db_path,
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )
        .expect("open git.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Repository,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write");
        let now = chrono::Utc::now().timestamp_millis();
        {
            let mut ws_tbl = wtx
                .open_table(WORKSPACE_RECORD_TABLE)
                .expect("open workspace_record");
            let mut by_repo = wtx
                .open_table(WORKSPACES_BY_REPO_TABLE)
                .expect("open workspaces_by_repo");
            let mut by_repo_state = wtx
                .open_table(WORKSPACES_BY_REPO_STATE_TABLE)
                .expect("open workspaces_by_repo_state");

            let mut insert_ws = |ws_id: String, repo_id: &str, state: WorkspaceRecordState| {
                let row = WorkspaceRecordRow {
                    workspace_id: ws_id.clone(),
                    repo_id: repo_id.to_string(),
                    kind: WorkspaceRecordKind::Linked,
                    worktree_id: Some(format!("wt-{ws_id}")),
                    path: dir.path().join(&ws_id).to_string_lossy().into_owned(),
                    owner_kind: WorkspaceRecordOwnerKind::Agent,
                    owner_id: Some("owner-1".to_string()),
                    task_id: None,
                    session_id: None,
                    base_commit: None,
                    branch: Some("main".to_string()),
                    state,
                    lease_owner: Some("proc-1".to_string()),
                    lease_fence: 1,
                    lease_expires_at: Some(now + 60_000),
                    created_at: now,
                    updated_at: now,
                };
                let encoded =
                    encode_versioned(GIT_STATE_CODEC_VERSION, &row).expect("encode workspace");
                ws_tbl
                    .insert(ws_id.as_str(), encoded.as_slice())
                    .expect("insert workspace_record");
                by_repo
                    .insert((repo_id, ws_id.as_str()), ())
                    .expect("insert workspaces_by_repo");
                by_repo_state
                    .insert((repo_id, state.as_str(), ws_id.as_str()), ())
                    .expect("insert workspaces_by_repo_state");
            };

            for i in 0..1_050usize {
                insert_ws(
                    format!("ws-{i:04}"),
                    current_repo_id,
                    WorkspaceRecordState::Active,
                );
            }
            insert_ws(
                "ws-zzz-exact".to_string(),
                current_repo_id,
                WorkspaceRecordState::Active,
            );
            insert_ws(
                "ws-zzz-beyond".to_string(),
                current_repo_id,
                WorkspaceRecordState::Active,
            );
            insert_ws(
                "ws-zzz-foreign".to_string(),
                foreign_repo_id,
                WorkspaceRecordState::Orphaned,
            );
        }
        wtx.commit().expect("commit seeded workspaces");
    }

    let before = snapshot_tree_bytes(&storage);

    // Older session beyond page 1 is found by prefix on `agent session show`.
    let sess_show = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "session", "show", "sess-zzz-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        sess_show.contains(&"sess-zzz-oldest".to_string()),
        "older session beyond page 1 must be found: {sess_show:?}"
    );

    // `agent graph` finds older session beyond page 1 AND excludes erased import tombstone.
    let sess_graph = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "graph", "sess-zzz-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(sess_graph, vec!["sess-zzz-oldest".to_string()]);

    // Older checkpoint beyond page 1 is found by prefix on `agent checkpoint show`.
    let ckpt_show = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "checkpoint", "show", "ckpt-zzz-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(ckpt_show, vec!["ckpt-zzz-oldest".to_string()]);

    // Workspaces beyond page 1 (including exact-prefix match) are found by prefix on
    // `agent workspace show` (repo-scoped) and `worktree doctor` (cross-repo diagnostic).
    let ws_show = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "workspace", "show", "ws-zzz-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        ws_show,
        vec!["ws-zzz-beyond".to_string(), "ws-zzz-exact".to_string()]
    );

    let ws_exact = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "workspace", "show", "ws-zzz-exact"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(ws_exact, vec!["ws-zzz-exact".to_string()]);

    let ws_doctor = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "doctor", "ws-zzz-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        ws_doctor,
        vec![
            "ws-zzz-beyond".to_string(),
            "ws-zzz-exact".to_string(),
            "ws-zzz-foreign".to_string(),
        ]
    );

    assert_eq!(
        snapshot_tree_bytes(&storage),
        before,
        "Redb multi-page dynamic completion must remain strictly read-only"
    );
}

#[test]
fn completions_dynamic_notes_late_prefix_and_eligibility_before_cap() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);
    let storage = repo.join(".libra");

    let current_repo_id = "repo-elig-cap-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    // 1. Seed 520 distinct notes refs (`refs/notes/n-0000..n-0519`) + late `refs/notes/zzz_late_note`
    //    in one atomic batch and verify both short and full late-prefix completion on SQLite & Redb.
    run_async(async {
        use libra::storage::{NoteBatchOutcome, NoteCasOp};

        let git_store = libra::storage::runtime::open_git_store_read_write(&storage)
            .await
            .expect("open git store rw");
        let mut note_ops: Vec<(String, NoteCasOp)> = Vec::with_capacity(521);
        for i in 0..520usize {
            note_ops.push((
                format!("refs/notes/n-{i:04}"),
                NoteCasOp::InsertIfAbsent {
                    object: head_oid.clone(),
                    blob: head_oid.clone(),
                },
            ));
        }
        note_ops.push((
            "refs/notes/zzz_late_note".to_string(),
            NoteCasOp::InsertIfAbsent {
                object: head_oid.clone(),
                blob: head_oid.clone(),
            },
        ));
        let outcome = git_store
            .apply_multi_ref_notes_cas_batch(&note_ops)
            .await
            .expect("seed 521 distinct notes refs");
        assert!(matches!(outcome, NoteBatchOutcome::Applied { .. }));
    });

    let late_note_short = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "zzz_"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_note_short, vec!["zzz_late_note".to_string()]);

    let late_note_full = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "refs/notes/zzz_"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_note_full, vec!["refs/notes/zzz_late_note".to_string()]);

    // 2. Seed > 1,010 ineligible sessions (`stopped`) before 1 late eligible `active` session
    //    AND > 1,010 ineligible checkpoints (`parent_commit: None`) before 1 late rewindable
    //    checkpoint (all sharing prefix `elig-`) in one atomic capture batch.
    let capture_store = open_test_capture_store_rw(&storage);
    run_async(async {
        use libra::storage::{
            AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind, CaptureBatchItem,
            CaptureBatchPayload, CaptureCheckpointScope, CaptureScopeState, CaptureSessionState,
        };

        let make_sess =
            |id: String, state: CaptureSessionState, started_at: i64| AgentSessionRecord {
                session_id: id.clone(),
                agent_kind: CaptureAgentKind::ClaudeCode,
                provider_session_id: format!("prov-{id}"),
                thread_id: None,
                state,
                working_dir: repo.to_string_lossy().into_owned(),
                worktree_id: Some(String::new()),
                parent_commit: Some(head_oid.clone()),
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at,
                last_event_at: started_at + 10,
                stopped_at: (state == CaptureSessionState::Stopped).then_some(started_at + 10),
                schema_version: 1,
                sync_revision: 1,
                repo_id: Some(current_repo_id.to_string()),
                workspace_id: Some("ws-main".to_string()),
                workspace_fence: Some(1),
                scope_state: CaptureScopeState::Scoped,
            };

        let mut items = Vec::with_capacity(2_030);
        for i in 0..1_010usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("elig:sess:stopped:{i:04}"),
                payload: CaptureBatchPayload::UpsertSession(make_sess(
                    format!("elig-sess-{i:04}"),
                    CaptureSessionState::Stopped,
                    1_700_000_000 + (i as i64),
                )),
            });
        }
        items.push(CaptureBatchItem {
            dedup_key: "elig:sess:late-active".to_string(),
            payload: CaptureBatchPayload::UpsertSession(make_sess(
                "elig-sess-zzz-active".to_string(),
                CaptureSessionState::Active,
                1_600_000_000,
            )),
        });

        let make_ckpt =
            |id: String, parent_commit: Option<String>, created_at: i64| AgentCheckpointRecord {
                checkpoint_id: id,
                session_id: "elig-sess-0000".to_string(),
                parent_checkpoint_id: None,
                scope: CaptureCheckpointScope::Committed,
                parent_commit,
                tree_oid: head_oid.clone(),
                metadata_blob_oid: head_oid.clone(),
                traces_commit: head_oid.clone(),
                tool_use_id: None,
                subagent_session_id: None,
                description: None,
                created_at,
                sync_revision: 1,
            };
        for i in 0..1_010usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("elig:ckpt:unborn:{i:04}"),
                payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                    format!("elig-ckpt-{i:04}"),
                    None,
                    1_700_000_000 + (i as i64),
                )),
            });
        }
        items.push(CaptureBatchItem {
            dedup_key: "elig:ckpt:late-rewind".to_string(),
            payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                "elig-ckpt-zzz-rewindable".to_string(),
                Some(head_oid.clone()),
                1_600_000_000,
            )),
        });

        capture_store
            .append_capture_batch(&items, None)
            .await
            .expect("seed eligibility batch");
    });

    // `agent session stop` must find the late eligible active session despite > 1,000 stopped
    // sessions sharing the `elig-sess-` prefix.
    let stop_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "session", "stop", "elig-sess-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(stop_cands, vec!["elig-sess-zzz-active".to_string()]);

    // `agent checkpoint rewind` must find the late rewindable checkpoint despite > 1,000
    // non-rewindable checkpoints sharing the `elig-ckpt-` prefix.
    let rewind_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "checkpoint", "rewind", "elig-ckpt-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(rewind_cands, vec!["elig-ckpt-zzz-rewindable".to_string()]);
}

#[cfg(feature = "storage-redb")]
#[test]
fn completions_dynamic_redb_operations_layers_config_dwim_cap_tag_dedup_and_tombstone_fail_closed()
{
    use std::{ops::ControlFlow, time::Instant};

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_redb_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let current_repo_id = "repo-redb-r2-all-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    let storage = repo.join(".libra");
    let layout = match libra::storage::manifest::detect_storage_authority(&storage)
        .expect("detect storage authority")
    {
        libra::storage::manifest::StorageAuthority::Manifest(layout) => layout,
        other => panic!("expected Redb manifest layout, got {other:?}"),
    };

    // 1. Seed 515 remotes (exceeding the 512-remote DWIM cap) where remote 0 and remote 514
    //    share `dwim_ambig_514`, plus 500 duplicate bare+canonical tags + 1 late tag.
    run_async(async {
        use libra::storage::{GitStore as _, RefCasBatchOp, RefKey, RefTarget};

        let store = libra::storage::RedbGitStore::open_read_write(&layout.git_db_path)
            .expect("open redb git store rw");
        let target = RefTarget::Direct(head_oid.clone());
        let mut ops = Vec::with_capacity(1_600);

        for r in 0..515usize {
            ops.push(RefCasBatchOp {
                key: RefKey::RemoteBranch {
                    remote: format!("rem-{r:04}"),
                    name: format!("branch-{r:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        ops.push(RefCasBatchOp {
            key: RefKey::RemoteBranch {
                remote: "rem-0000".to_string(),
                name: "dwim_ambig_514".to_string(),
            },
            expected: None,
            new_target: Some(target.clone()),
            reflogs: Vec::new(),
        });
        ops.push(RefCasBatchOp {
            key: RefKey::RemoteBranch {
                remote: "rem-0514".to_string(),
                name: "dwim_ambig_514".to_string(),
            },
            expected: None,
            new_target: Some(target.clone()),
            reflogs: Vec::new(),
        });

        // 498 tags stored in BOTH bare (`t-NNNN`) AND canonical (`refs/tags/t-NNNN`) forms +
        // 1 mixed-case bare tag (`Refs/Tags/mixed_tag`) + 1 bare late tag (`u-late-500`).
        // Because `'r' < 't' < 'u'`, raw key order places `Refs/Tags/mixed_tag` (1), then all 498
        // `refs/tags/t-*` (2..499), then all 498 duplicate bare `t-*` (500..997), and finally
        // `u-late-500` at raw row 998. A premature raw-row LIMIT (e.g. 508) would spend its cap
        // on duplicate `t-*` rows and omit `u-late-500`; deduplicating normalized short names
        // BEFORE capping returns all 500 distinct short names including `u-late-500`.
        for i in 0..498usize {
            ops.push(RefCasBatchOp {
                key: RefKey::Tag {
                    name: format!("t-{i:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
            ops.push(RefCasBatchOp {
                key: RefKey::Tag {
                    name: format!("refs/tags/t-{i:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        for name in ["Refs/Tags/mixed_tag", "u-late-500"] {
            ops.push(RefCasBatchOp {
                key: RefKey::Tag {
                    name: name.to_string(),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }

        let outcome = store
            .update_refs_cas_batch_atomic(&ops)
            .await
            .expect("seed dwim + dup tag batch");
        assert_eq!(outcome, libra::storage::RefBatchCasOutcome::Applied);
    });

    // Seed 498 bare+canonical notes alias pairs (`t-NNNN` + `refs/notes/t-NNNN`) +
    // `Refs/Notes/mixed_note` + bare `u-late-note-500` (998 raw rows -> 500 unique short names)
    // directly in `NOTES_TABLE` to prove Redb normalizes & deduplicates aliases before capping.
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                codec::encode_versioned,
                git_store::redb::{GIT_NOTES_CODEC_VERSION, NOTES_TABLE},
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };
        #[derive(serde::Serialize)]
        struct NoteVal {
            blob: String,
        }
        let note_bytes = encode_versioned(
            GIT_NOTES_CODEC_VERSION,
            &NoteVal {
                blob: head_oid.clone(),
            },
        )
        .expect("encode note");
        let db = open_redb_writable(
            &layout.git_db_path,
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )
        .expect("open git.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Repository,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write");
        {
            let mut tbl = wtx.open_table(NOTES_TABLE).expect("open notes table");
            for i in 0..498usize {
                let bare = format!("t-{i:04}");
                let canonical = format!("refs/notes/t-{i:04}");
                tbl.insert((bare.as_str(), head_oid.as_str()), note_bytes.as_slice())
                    .expect("insert bare note alias");
                tbl.insert(
                    (canonical.as_str(), head_oid.as_str()),
                    note_bytes.as_slice(),
                )
                .expect("insert canonical note alias");
            }
            for name in ["Refs/Notes/mixed_note", "u-late-note-500"] {
                tbl.insert((name, head_oid.as_str()), note_bytes.as_slice())
                    .expect("insert late/mixed note");
            }
        }
        wtx.commit().expect("commit seeded notes aliases");
    }

    // DWIM > 512 remotes must fail closed (suppress unverifiable candidates).
    {
        let ro = libra::storage::RedbGitStore::open_read_only(&layout.git_db_path)
            .expect("open redb git store ro");
        let dwim = ro
            .list_unique_dwim_remote_branches_bounded_sync(
                "dwim_ambig_",
                500,
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .expect("dwim query")
            .expect("within deadline");
        assert!(
            dwim.is_empty(),
            "DWIM must suppress candidates when > 512 remotes prevent establishing uniqueness: {dwim:?}"
        );
    }

    // Empty-prefix tag completion must deduplicate bare/canonical pairs before capping at 500
    // so `u-late-500` (raw row 998) is NOT dropped due to duplicate aliases consuming the limit.
    let all_tags = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "tag", "-d", ""], 3, &repo, &home, &[]),
    );
    assert_eq!(all_tags.len(), 500);
    assert!(
        all_tags.contains(&"u-late-500".to_string()),
        "Redb empty-prefix tag dedup before cap must include 500th distinct tag `u-late-500`"
    );

    // Empty-prefix notes completion must normalize & deduplicate bare/canonical aliases before
    // capping at 500 so `u-late-note-500` (raw row 998) is NOT dropped.
    let all_notes = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(all_notes.len(), 500);
    assert!(
        all_notes.contains(&"u-late-note-500".to_string()),
        "Redb empty-prefix notes alias dedup before cap must include 500th distinct ref `u-late-note-500`"
    );

    // 2. Seed > 550 operations (with `OPERATIONS_BY_REPO_TIME_TABLE`), > 600 materialized layer
    //    paths (with `LAYER_PATHS_BY_LAYER_TABLE`), and > 1,010 ineligible workspaces before 1
    //    adoptable active-lease workspace in one checked Redb write transaction!
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                LayerPathRecord, OperationRecord, OperationScopeKind, OperationScopeProvenance,
                WorkspaceRecordKind, WorkspaceRecordOwnerKind, WorkspaceRecordRow,
                WorkspaceRecordState,
                codec::encode_versioned,
                git_state_store::redb::{
                    GIT_STATE_CODEC_VERSION, LAYER_PATH_TABLE, LAYER_PATHS_BY_LAYER_TABLE,
                    OPERATION_HEAD_TABLE, OPERATION_PARENT_TABLE, OPERATION_TABLE,
                    OPERATIONS_BY_REPO_TIME_TABLE, WORKSPACE_RECORD_TABLE,
                    WORKSPACES_BY_REPO_STATE_TABLE, WORKSPACES_BY_REPO_TABLE,
                },
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };

        // Ensure RB-05 secondary indexes are initialized on git.redb first.
        let _init_state = libra::storage::RedbGitStateStore::open_read_write(&layout.git_db_path)
            .expect("init git state store");
        drop(_init_state);

        let db = open_redb_writable(
            &layout.git_db_path,
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )
        .expect("open git.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Repository,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write");
        let now = chrono::Utc::now().timestamp_millis();
        {
            let mut op_tbl = wtx.open_table(OPERATION_TABLE).expect("open operation");
            let mut op_idx = wtx
                .open_table(OPERATIONS_BY_REPO_TIME_TABLE)
                .expect("open operations_by_repo_time");
            let mut p_tbl = wtx
                .open_table(OPERATION_PARENT_TABLE)
                .expect("open operation_parent");
            let mut h_tbl = wtx
                .open_table(OPERATION_HEAD_TABLE)
                .expect("open operation_head");

            for i in 0..550usize {
                let op_id = format!("op-seq-{i:04}");
                let ts = 1_700_000_000 + (i as i64);
                let rec = OperationRecord {
                    op_id: op_id.clone(),
                    repo_id: current_repo_id.to_string(),
                    format_version: 2,
                    kind: "commit".to_string(),
                    status: "success".to_string(),
                    command_name: Some("commit".to_string()),
                    description: Some("SECRET_OP_DESC".to_string()),
                    args_digest: None,
                    actor: Some("SECRET_ACTOR".to_string()),
                    worktree_id: None,
                    scope_kind: OperationScopeKind::Main,
                    scope_provenance: OperationScopeProvenance::Declared,
                    pre_view_oid: head_oid.clone(),
                    post_view_oid: head_oid.clone(),
                    restores_op_id: None,
                    reverts_op_id: None,
                    predecessor_map_oid: None,
                    causal_context_id: None,
                    restorable: true,
                    control_slot: None,
                    claim_owner: None,
                    start_ts: ts,
                    end_ts: Some(ts + 1),
                };
                let bytes = encode_versioned(GIT_STATE_CODEC_VERSION, &rec).expect("encode op");
                op_tbl
                    .insert(op_id.as_str(), bytes.as_slice())
                    .expect("insert op");
                let end_ord = ((ts + 1) as u64) ^ (1u64 << 63);
                let start_ord = (ts as u64) ^ (1u64 << 63);
                op_idx
                    .insert(
                        (current_repo_id, 1u8, end_ord, start_ord, op_id.as_str()),
                        (),
                    )
                    .expect("insert op index");
            }
            // Attach a parent ONLY to newest op (`op-seq-0549`, i.e., `@{0}`).
            #[derive(serde::Serialize)]
            struct StrVal {
                value: String,
            }
            let p_bytes = encode_versioned(
                GIT_STATE_CODEC_VERSION,
                &StrVal {
                    value: "op-seq-0548".to_string(),
                },
            )
            .expect("encode parent");
            p_tbl
                .insert(("op-seq-0549", 0i64), p_bytes.as_slice())
                .expect("insert parent");
            h_tbl
                .insert((current_repo_id, "main", "op-seq-0549"), &[][..])
                .expect("insert op head");

            // Seed 600 materialized paths under `layer-heavy` + 1 under `layer-zzz-late`.
            let mut lp_tbl = wtx.open_table(LAYER_PATH_TABLE).expect("open layer_path");
            let mut lp_idx = wtx
                .open_table(LAYER_PATHS_BY_LAYER_TABLE)
                .expect("open layer_paths_by_layer");
            for i in 0..600usize {
                let p = format!("dir/file-{i:04}.txt");
                let rec = LayerPathRecord {
                    worktree_id: String::new(),
                    layer_name: "layer-heavy".to_string(),
                    path: p.clone(),
                    content_hash: head_oid.clone(),
                    materialized_at: "2026-12-05T00:00:00Z".to_string(),
                };
                let bytes =
                    encode_versioned(GIT_STATE_CODEC_VERSION, &rec).expect("encode layer path");
                lp_tbl
                    .insert(("", p.as_str()), bytes.as_slice())
                    .expect("insert layer path");
                lp_idx
                    .insert(("", "layer-heavy", p.as_str()), ())
                    .expect("insert layer path idx");
            }
            let late_lp = LayerPathRecord {
                worktree_id: String::new(),
                layer_name: "layer-zzz-late".to_string(),
                path: "zzz.txt".to_string(),
                content_hash: head_oid.clone(),
                materialized_at: "2026-12-05T00:00:00Z".to_string(),
            };
            let late_bytes =
                encode_versioned(GIT_STATE_CODEC_VERSION, &late_lp).expect("encode late lp");
            lp_tbl
                .insert(("", "zzz.txt"), late_bytes.as_slice())
                .expect("insert late layer path");
            lp_idx
                .insert(("", "layer-zzz-late", "zzz.txt"), ())
                .expect("insert late layer path idx");

            // Seed 1,010 released workspaces (`ws-adopt-0000..1009`) + 1 late active-lease
            // adoptable workspace (`ws-adopt-zzz-live`).
            let mut ws_tbl = wtx
                .open_table(WORKSPACE_RECORD_TABLE)
                .expect("open workspace_record");
            let mut by_repo = wtx
                .open_table(WORKSPACES_BY_REPO_TABLE)
                .expect("open workspaces_by_repo");
            let mut by_repo_state = wtx
                .open_table(WORKSPACES_BY_REPO_STATE_TABLE)
                .expect("open workspaces_by_repo_state");
            for i in 0..1_010usize {
                let ws_id = format!("ws-adopt-{i:04}");
                let row = WorkspaceRecordRow {
                    workspace_id: ws_id.clone(),
                    repo_id: current_repo_id.to_string(),
                    kind: WorkspaceRecordKind::Linked,
                    worktree_id: Some(format!("wt-{i:04}")),
                    path: dir.path().join(&ws_id).to_string_lossy().into_owned(),
                    owner_kind: WorkspaceRecordOwnerKind::Agent,
                    owner_id: None,
                    task_id: None,
                    session_id: None,
                    base_commit: None,
                    branch: Some("main".to_string()),
                    state: WorkspaceRecordState::Released,
                    lease_owner: None,
                    lease_fence: 0,
                    lease_expires_at: None,
                    created_at: now,
                    updated_at: now,
                };
                let encoded =
                    encode_versioned(GIT_STATE_CODEC_VERSION, &row).expect("encode released ws");
                ws_tbl
                    .insert(ws_id.as_str(), encoded.as_slice())
                    .expect("insert released ws");
                by_repo
                    .insert((current_repo_id, ws_id.as_str()), ())
                    .expect("insert ws by_repo");
                by_repo_state
                    .insert((current_repo_id, "released", ws_id.as_str()), ())
                    .expect("insert ws by_repo_state");
            }
            let live_ws = WorkspaceRecordRow {
                workspace_id: "ws-adopt-zzz-live".to_string(),
                repo_id: current_repo_id.to_string(),
                kind: WorkspaceRecordKind::Linked,
                worktree_id: Some("wt-live".to_string()),
                path: dir
                    .path()
                    .join("ws-adopt-zzz-live")
                    .to_string_lossy()
                    .into_owned(),
                owner_kind: WorkspaceRecordOwnerKind::Agent,
                owner_id: Some("owner-live".to_string()),
                task_id: None,
                session_id: None,
                base_commit: None,
                branch: Some("main".to_string()),
                state: WorkspaceRecordState::Active,
                lease_owner: Some("proc-live".to_string()),
                lease_fence: 1,
                lease_expires_at: Some(now + 120_000),
                created_at: now,
                updated_at: now,
            };
            let live_encoded =
                encode_versioned(GIT_STATE_CODEC_VERSION, &live_ws).expect("encode live ws");
            ws_tbl
                .insert("ws-adopt-zzz-live", live_encoded.as_slice())
                .expect("insert live ws");
            by_repo
                .insert((current_repo_id, "ws-adopt-zzz-live"), ())
                .expect("insert live ws by_repo");
            by_repo_state
                .insert((current_repo_id, "active", "ws-adopt-zzz-live"), ())
                .expect("insert live ws by_repo_state");
        }
        wtx.commit().expect("commit seeded ops/layers/workspaces");
    }

    // Verify bounded indexed operation history + targeted `--parent` lookup + deadline abort.
    let op_show = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "show", "op-seq-054"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        op_show.contains(&"op-seq-0549".to_string()),
        "newest op must be returned via indexed reverse scan: {op_show:?}"
    );
    let op_parents = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "revert", "@{0}", "--parent", ""],
            5,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(op_parents, vec!["op-seq-0548".to_string()]);

    // Verify `layer unapply --layer` finds `layer-zzz-late` via distinct layer-name index.
    let layer_unapply = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "layer", "unapply", "--layer", "layer-zzz"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(layer_unapply, vec!["layer-zzz-late".to_string()]);

    // Verify `worktree doctor --adopt-capture-session` finds `ws-adopt-zzz-live` past > 1,000
    // released workspaces sharing prefix `ws-adopt-`.
    let adopt_ws = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &[
                "libra",
                "worktree",
                "doctor",
                "--adopt-capture-session",
                "sess-1",
                "ws-adopt-",
            ],
            5,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(adopt_ws, vec!["ws-adopt-zzz-live".to_string()]);

    // Verify synchronous cooperative deadline expiry returns `Ok(None)` across GitStateStore
    // and ConfigStore bounded readers.
    let state_ro = libra::storage::RedbGitStateStore::open_read_only(&layout.git_db_path)
        .expect("open git state store ro");
    assert!(
        state_ro
            .load_operation_history_bounded_sync(
                current_repo_id,
                500,
                libra::storage::RedbCompletionOpFilter::Undo,
                "",
                None,
                Instant::now(),
            )
            .expect("expired op query")
            .is_none()
    );
    assert!(
        state_ro
            .list_worktree_layers_bounded_sync("", "", true, 500, Instant::now())
            .expect("expired layer query")
            .is_none()
    );

    let cfg_ro = libra::storage::RedbConfigStore::open_read_only(
        &layout.git_db_path,
        libra::internal::db::schema::DatabaseRole::Repository,
    )
    .expect("open config store ro");
    assert!(
        cfg_ro
            .scan_distinct_keys_by_prefix_sync("remote.", Instant::now(), |_| {
                ControlFlow::Continue(())
            })
            .expect("expired config prefix scan")
            .is_none()
    );

    // 3. Verify fail-closed tombstone behavior: corrupting `agent_import_tombstone` on a legacy
    //    pre-index capture DB (without `import_tombstones_by_session`) must return ZERO
    //    candidates for `agent graph` rather than resurfacing sessions.
    run_async(async {
        use libra::storage::{
            AgentSessionRecord, CaptureAgentKind, CaptureScopeState, CaptureSessionState,
        };
        let capture_store = libra::storage::runtime::open_capture_store_read_write(
            &storage,
            libra::storage::opener::RedbRepairContext::WriteCommand,
        )
        .await
        .expect("open capture store rw");
        capture_store
            .upsert_session(&AgentSessionRecord {
                session_id: "sess-must-not-resurface".to_string(),
                agent_kind: CaptureAgentKind::ClaudeCode,
                provider_session_id: "prov-resurface".to_string(),
                thread_id: None,
                state: CaptureSessionState::Active,
                working_dir: repo.to_string_lossy().into_owned(),
                worktree_id: Some(String::new()),
                parent_commit: Some(head_oid.clone()),
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at: 1_700_000_000,
                last_event_at: 1_700_000_010,
                stopped_at: None,
                schema_version: 1,
                sync_revision: 1,
                repo_id: Some(current_repo_id.to_string()),
                workspace_id: Some("ws-main".to_string()),
                workspace_fence: Some(1),
                scope_state: CaptureScopeState::Scoped,
            })
            .await
            .expect("seed session");
    });
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };
        const TOMBSTONE_TABLE: redb::TableDefinition<'static, &str, &[u8]> =
            redb::TableDefinition::new("agent_import_tombstone");
        const TOMBSTONE_BY_SESSION: redb::TableDefinition<'static, &str, &[u8]> =
            redb::TableDefinition::new("import_tombstones_by_session");
        let db = open_redb_writable(
            &layout.capture_db_path,
            DatabaseRole::Capture,
            RedbRepairContext::WriteCommand,
        )
        .expect("open capture.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Capture,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write capture");
        let _ = wtx.delete_table(TOMBSTONE_BY_SESSION);
        {
            let mut tbl = wtx
                .open_table(TOMBSTONE_TABLE)
                .expect("open tombstone table");
            tbl.insert("corrupt-tomb", b"not-a-valid-postcard-envelope".as_slice())
                .expect("insert corrupt tombstone bytes");
        }
        wtx.commit().expect("commit corrupt tombstone");
    }

    let graph_fail_closed = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "graph", "sess-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        graph_fail_closed.is_empty(),
        "corrupt tombstone table must fail closed to empty candidates for `agent graph`: {graph_fail_closed:?}"
    );

    // 4. Deleting BOTH `import_tombstones_by_session` AND `agent_import_tombstone` must also
    //    fail closed to ZERO candidates rather than resurfacing potentially tombstoned sessions.
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };
        const TOMBSTONE_TABLE: redb::TableDefinition<'static, &str, &[u8]> =
            redb::TableDefinition::new("agent_import_tombstone");
        const TOMBSTONE_BY_SESSION: redb::TableDefinition<'static, &str, &[u8]> =
            redb::TableDefinition::new("import_tombstones_by_session");
        let db = open_redb_writable(
            &layout.capture_db_path,
            DatabaseRole::Capture,
            RedbRepairContext::WriteCommand,
        )
        .expect("open capture.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Capture,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write capture");
        let _ = wtx.delete_table(TOMBSTONE_BY_SESSION);
        let _ = wtx.delete_table(TOMBSTONE_TABLE);
        wtx.commit().expect("commit both tombstone tables deleted");
    }
    let graph_both_missing = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "graph", "sess-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        graph_both_missing.is_empty(),
        "deleting both Redb tombstone tables must fail closed to empty candidates for `agent graph`: {graph_both_missing:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
fn init_sqlite_test_repo_with_commit(repo_dir: &std::path::Path, home_dir: &std::path::Path) {
    use std::process::Command;

    std::fs::create_dir_all(repo_dir).expect("create repo dir");
    std::fs::create_dir_all(home_dir).expect("create home dir");
    let run = |args: &[&str], set_sqlite_env: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(repo_dir)
            .env("HOME", home_dir)
            .env("XDG_CONFIG_HOME", home_dir.join(".config"))
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                home_dir.join("no-system-config.db"),
            )
            .env_remove("LIBRA_CONFIG_GLOBAL_DB")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        if set_sqlite_env {
            cmd.env(libra::storage::LIBRA_STORAGE_BACKEND_ENV, "sqlite");
        } else {
            cmd.env_remove(libra::storage::LIBRA_STORAGE_BACKEND_ENV);
        }
        let out = cmd.output().expect("run libra setup command");
        assert_eq!(
            out.status.code(),
            Some(0),
            "setup command `libra {}` failed:\nstdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run(&["init"], true);
    run(&["config", "set", "user.name", "Test User"], false);
    run(&["config", "set", "user.email", "test@example.com"], false);
    std::fs::write(repo_dir.join("README.md"), "hello sqlite libra\n").expect("write README.md");
    run(&["add", "README.md"], false);
    run(&["commit", "-m", "initial commit"], false);
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn completions_dynamic_sqlite_tombstone_fail_closed_duplicate_tags_case_sensitive_and_late_adoptable_workspace()
 {
    use sea_orm::{ConnectionTrait, Statement};

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_sqlite_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let current_repo_id = "repo-sqlite-r3-matrix-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    let db_path = repo.join(".libra/libra.db");
    let capture_path = repo.join(".libra/private/capture.db");
    let now_ms = chrono::Utc::now().timestamp_millis();

    // 1. Seed 498 bare+canonical duplicate tag pairs (`t-NNNN` & `refs/tags/t-NNNN`) +
    //    mixed-case bare `Refs/Tags/mixed_tag` + bare late tag `u-late-500` (998 raw rows where
    //    `u-late-500` is raw row 998 after `refs/tags/t-*` and duplicate `t-*` rows!), PLUS the
    //    exact same 998-row bare+canonical alias fixture for `notes` (`u-late-note-500`), PLUS
    //    1,010 released workspaces before 1 late active-lease adoptable workspace in SQLite.
    run_async(async {
        let conn = libra::internal::db::open_database_without_migrations(&db_path)
            .await
            .expect("open repo sqlite db");
        conn.execute_unprepared("BEGIN TRANSACTION")
            .await
            .expect("begin repo tx");

        for i in 0..498usize {
            let bare = format!("t-{i:04}");
            let canonical = format!("refs/tags/t-{i:04}");
            for name in [bare, canonical] {
                conn.execute_raw(Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    r#"INSERT INTO reference (name, kind, "commit", remote, worktree_id) VALUES (?, 'Tag', ?, NULL, NULL)"#,
                    [name.into(), head_oid.clone().into()],
                ))
                .await
                .expect("insert dup tag");
            }
            let bare_note = format!("t-{i:04}");
            let canonical_note = format!("refs/notes/t-{i:04}");
            for nref in [bare_note, canonical_note] {
                conn.execute_raw(Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?)",
                    [
                        nref.into(),
                        head_oid.clone().into(),
                        head_oid.clone().into(),
                    ],
                ))
                .await
                .expect("insert dup note");
            }
        }
        for name in ["Refs/Tags/mixed_tag", "u-late-500"] {
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                r#"INSERT INTO reference (name, kind, "commit", remote, worktree_id) VALUES (?, 'Tag', ?, NULL, NULL)"#,
                [name.into(), head_oid.clone().into()],
            ))
            .await
            .expect("insert late/mixed tag");
        }
        for nref in ["Refs/Notes/mixed_note", "u-late-note-500"] {
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?)",
                [
                    nref.into(),
                    head_oid.clone().into(),
                    head_oid.clone().into(),
                ],
            ))
            .await
            .expect("insert late/mixed note");
        }

        // 1,010 released workspaces sharing `ws-adopt-` prefix + 1 late active-lease adoptable workspace.
        for i in 0..1_010usize {
            let ws_id = format!("ws-adopt-{i:04}");
            let ws_path = dir.path().join(&ws_id).to_string_lossy().into_owned();
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO workspace_record \
                 (workspace_id, repo_id, kind, worktree_id, path, owner_kind, state, lease_owner, lease_fence, lease_expires_at, created_at, updated_at) \
                 VALUES (?, ?, 'linked', ?, ?, 'agent', 'released', NULL, 0, NULL, ?, ?)",
                [
                    ws_id.into(),
                    current_repo_id.into(),
                    format!("wt-{i:04}").into(),
                    ws_path.into(),
                    now_ms.into(),
                    now_ms.into(),
                ],
            ))
            .await
            .expect("insert released sqlite ws");
        }
        let live_path = dir
            .path()
            .join("ws-adopt-zzz-live")
            .to_string_lossy()
            .into_owned();
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO workspace_record \
             (workspace_id, repo_id, kind, worktree_id, path, owner_kind, state, lease_owner, lease_fence, lease_expires_at, created_at, updated_at) \
             VALUES ('ws-adopt-zzz-live', ?, 'linked', 'wt-live', ?, 'agent', 'active', 'proc-live', 1, ?, ?, ?)",
            [
                current_repo_id.into(),
                live_path.into(),
                (now_ms + 120_000).into(),
                now_ms.into(),
                now_ms.into(),
            ],
        ))
        .await
        .expect("insert live sqlite ws");

        conn.execute_unprepared("COMMIT")
            .await
            .expect("commit repo tx");
        let _ = conn.close().await;
    });

    // Empty-prefix SQLite tag completion must deduplicate bare/canonical aliases BEFORE LIMIT:
    // raw rows 2..499 are `refs/tags/t-*`, rows 500..997 are duplicate `t-*`, and `u-late-500`
    // is raw row 998. Only dedup-before-LIMIT returns all 500 distinct names including `u-late-500`!
    let all_tags = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "tag", "-d", ""], 3, &repo, &home, &[]),
    );
    assert_eq!(all_tags.len(), 500);
    assert!(
        all_tags.contains(&"u-late-500".to_string()),
        "SQLite empty-prefix tag dedup before LIMIT must include 500th distinct tag `u-late-500`"
    );
    assert!(
        all_tags.contains(&"Refs/Tags/mixed_tag".to_string()),
        "SQLite tag normalization must be case-sensitive and preserve literal `Refs/Tags/mixed_tag`"
    );

    // Empty-prefix SQLite notes completion must normalize & deduplicate aliases BEFORE LIMIT so
    // `u-late-note-500` (raw row 998) is NOT dropped!
    let all_notes = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(all_notes.len(), 500);
    assert!(
        all_notes.contains(&"u-late-note-500".to_string()),
        "SQLite empty-prefix notes alias dedup before LIMIT must include 500th distinct ref `u-late-note-500`"
    );

    let mixed_tag = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "tag", "-d", "Refs/"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(mixed_tag, vec!["Refs/Tags/mixed_tag".to_string()]);

    let mixed_note = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "Refs/"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(mixed_note, vec!["Refs/Notes/mixed_note".to_string()]);

    // SQLite `worktree doctor --adopt-capture-session` must find `ws-adopt-zzz-live` behind 1,010
    // released workspaces sharing `ws-adopt-`.
    let adopt_ws = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &[
                "libra",
                "worktree",
                "doctor",
                "--adopt-capture-session",
                "sess-1",
                "ws-adopt-",
            ],
            5,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(adopt_ws, vec!["ws-adopt-zzz-live".to_string()]);

    // 2. Explicit SQLite eligibility-before-cap for `agent session stop` (> 1,010 stopped sessions
    //    before 1 late active session) AND `agent checkpoint rewind` (> 1,010 non-rewindable
    //    checkpoints before 1 late rewindable checkpoint).
    run_async(async {
        use libra::storage::{
            AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind, CaptureBatchItem,
            CaptureBatchPayload, CaptureCheckpointScope, CaptureScopeState, CaptureSessionState,
            CaptureStore as _,
        };

        std::fs::create_dir_all(capture_path.parent().expect("private dir"))
            .expect("create private dir");
        let capture_store = libra::storage::SqliteCaptureStore::create(&capture_path)
            .await
            .expect("create sqlite capture store");

        let make_sess =
            |id: String, state: CaptureSessionState, started_at: i64| AgentSessionRecord {
                session_id: id.clone(),
                agent_kind: CaptureAgentKind::ClaudeCode,
                provider_session_id: format!("prov-sq-{id}"),
                thread_id: None,
                state,
                working_dir: repo.to_string_lossy().into_owned(),
                worktree_id: Some(String::new()),
                parent_commit: Some(head_oid.clone()),
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at,
                last_event_at: started_at + 10,
                stopped_at: (state == CaptureSessionState::Stopped).then_some(started_at + 10),
                schema_version: 1,
                sync_revision: 1,
                repo_id: Some(current_repo_id.to_string()),
                workspace_id: Some("ws-main".to_string()),
                workspace_fence: Some(1),
                scope_state: CaptureScopeState::Scoped,
            };
        let mut items = Vec::with_capacity(2_030);
        for i in 0..1_010usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("sq-elig:sess:stopped:{i:04}"),
                payload: CaptureBatchPayload::UpsertSession(make_sess(
                    format!("elig-sess-{i:04}"),
                    CaptureSessionState::Stopped,
                    1_700_000_000 + (i as i64),
                )),
            });
        }
        items.push(CaptureBatchItem {
            dedup_key: "sq-elig:sess:late-active".to_string(),
            payload: CaptureBatchPayload::UpsertSession(make_sess(
                "elig-sess-zzz-active".to_string(),
                CaptureSessionState::Active,
                1_600_000_000,
            )),
        });

        let make_ckpt =
            |id: String, parent_commit: Option<String>, created_at: i64| AgentCheckpointRecord {
                checkpoint_id: id,
                session_id: "elig-sess-0000".to_string(),
                parent_checkpoint_id: None,
                scope: CaptureCheckpointScope::Committed,
                parent_commit,
                tree_oid: head_oid.clone(),
                metadata_blob_oid: head_oid.clone(),
                traces_commit: head_oid.clone(),
                tool_use_id: None,
                subagent_session_id: None,
                description: None,
                created_at,
                sync_revision: 1,
            };
        for i in 0..1_010usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("sq-elig:ckpt:unborn:{i:04}"),
                payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                    format!("elig-ckpt-{i:04}"),
                    None,
                    1_700_000_000 + (i as i64),
                )),
            });
        }
        items.push(CaptureBatchItem {
            dedup_key: "sq-elig:ckpt:late-rewind".to_string(),
            payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                "elig-ckpt-zzz-rewindable".to_string(),
                Some(head_oid.clone()),
                1_600_000_000,
            )),
        });
        capture_store
            .append_capture_batch(&items, None)
            .await
            .expect("seed sqlite eligibility batch");
    });

    let sq_stop = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "session", "stop", "elig-sess-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(sq_stop, vec!["elig-sess-zzz-active".to_string()]);

    let sq_rewind = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "checkpoint", "rewind", "elig-ckpt-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(sq_rewind, vec!["elig-ckpt-zzz-rewindable".to_string()]);

    // 3. SQLite `agent graph` tombstone fail-closed for BOTH (a) missing `agent_import_tombstone`
    //    table when `schema_versions >= 2026071403` requires it AND (b) malformed table schema!
    run_async(async {
        let cap_conn = libra::internal::db::open_database_without_migrations(&capture_path)
            .await
            .expect("open capture sqlite db");
        cap_conn
            .execute_unprepared("DROP TABLE IF EXISTS agent_import_tombstone;")
            .await
            .expect("drop agent_import_tombstone");
        let _ = cap_conn.close().await;
    });
    let graph_missing_table = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "graph", "elig-sess-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        graph_missing_table.is_empty(),
        "SQLite `agent graph` must fail closed when `agent_import_tombstone` is missing on a schema that requires it: {graph_missing_table:?}"
    );

    run_async(async {
        let cap_conn = libra::internal::db::open_database_without_migrations(&capture_path)
            .await
            .expect("open capture sqlite db");
        cap_conn
            .execute_unprepared("CREATE TABLE agent_import_tombstone (broken INTEGER);")
            .await
            .expect("create malformed agent_import_tombstone");
        let _ = cap_conn.close().await;
    });
    let graph_malformed_table = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "graph", "elig-sess-"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        graph_malformed_table.is_empty(),
        "SQLite `agent graph` must fail closed when tombstone query fails: {graph_malformed_table:?}"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn completions_dynamic_redb_eligibility_before_cap_and_notes_late_and_short_prefix() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_redb_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let current_repo_id = "repo-redb-r3-matrix-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );
    let storage = repo.join(".libra");
    let layout = match libra::storage::manifest::detect_storage_authority(&storage)
        .expect("detect storage authority")
    {
        libra::storage::manifest::StorageAuthority::Manifest(layout) => layout,
        other => panic!("expected Redb manifest layout, got {other:?}"),
    };

    // 1. Seed 520 distinct canonical notes refs (`refs/notes/r-0000..r-0519`, saturating the
    //    canonical `"r"` prefix past 500!) + late `refs/notes/zzz_late_note` + bare `r-0000a`
    //    (sorts between `r-0000` and `r-0001` after normalization!) + bare `refs0_bare` (sorts
    //    past `"refs/notes0"`). Proves BOTH >500 late-prefix AND that a saturated canonical
    //    prefix `"r"` still merges lower-sorting bare candidates before truncation!
    run_async(async {
        use libra::storage::{GitStore as _, NoteBatchOutcome, NoteCasOp};

        let store = libra::storage::RedbGitStore::open_read_write(&layout.git_db_path)
            .expect("open redb git store rw");
        let mut ops: Vec<(String, NoteCasOp)> = Vec::with_capacity(522);
        for i in 0..520usize {
            ops.push((
                format!("refs/notes/r-{i:04}"),
                NoteCasOp::InsertIfAbsent {
                    object: head_oid.clone(),
                    blob: head_oid.clone(),
                },
            ));
        }
        ops.push((
            "refs/notes/zzz_late_note".to_string(),
            NoteCasOp::InsertIfAbsent {
                object: head_oid.clone(),
                blob: head_oid.clone(),
            },
        ));
        let outcome = store
            .apply_multi_ref_notes_cas_batch(&ops)
            .await
            .expect("seed 521 redb notes refs");
        assert!(matches!(outcome, NoteBatchOutcome::Applied { .. }));
    });
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                codec::encode_versioned,
                git_store::redb::{GIT_NOTES_CODEC_VERSION, NOTES_TABLE},
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };
        #[derive(serde::Serialize)]
        struct NoteVal {
            blob: String,
        }
        let db = open_redb_writable(
            &layout.git_db_path,
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )
        .expect("open git.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Repository,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write");
        {
            let mut tbl = wtx.open_table(NOTES_TABLE).expect("open notes table");
            let bytes = encode_versioned(
                GIT_NOTES_CODEC_VERSION,
                &NoteVal {
                    blob: head_oid.clone(),
                },
            )
            .expect("encode bare note");
            for bare in ["r-0000a", "refs0_bare"] {
                tbl.insert((bare, head_oid.as_str()), bytes.as_slice())
                    .expect("insert bare note");
            }
        }
        wtx.commit().expect("commit bare notes");
    }

    let late_short = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "zzz_"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_short, vec!["zzz_late_note".to_string()]);

    let late_full = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "refs/notes/zzz_"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_full, vec!["refs/notes/zzz_late_note".to_string()]);

    let overlap_r = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "r"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(overlap_r.len(), 500);
    assert!(
        overlap_r.contains(&"r-0000a".to_string()),
        "saturated canonical prefix `r` must still merge lower-sorting bare `r-0000a` before truncation: {overlap_r:?}"
    );
    let post_canonical_bare = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "notes", "--ref", "refs0"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(post_canonical_bare, vec!["refs0_bare".to_string()]);

    // 2. Seed Redb > 1,010 ineligible (`stopped`) sessions before 1 late eligible `active`
    //    session AND > 1,010 ineligible (`parent_commit: None`) checkpoints before 1 late
    //    rewindable checkpoint in one atomic capture batch.
    run_async(async {
        use libra::storage::{
            AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind, CaptureBatchItem,
            CaptureBatchPayload, CaptureCheckpointScope, CaptureScopeState, CaptureSessionState,
        };

        let capture_store = libra::storage::runtime::open_capture_store_read_write(
            &storage,
            libra::storage::opener::RedbRepairContext::WriteCommand,
        )
        .await
        .expect("open redb capture store rw");

        let make_sess =
            |id: String, state: CaptureSessionState, started_at: i64| AgentSessionRecord {
                session_id: id.clone(),
                agent_kind: CaptureAgentKind::ClaudeCode,
                provider_session_id: format!("prov-{id}"),
                thread_id: None,
                state,
                working_dir: repo.to_string_lossy().into_owned(),
                worktree_id: Some(String::new()),
                parent_commit: Some(head_oid.clone()),
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at,
                last_event_at: started_at + 10,
                stopped_at: (state == CaptureSessionState::Stopped).then_some(started_at + 10),
                schema_version: 1,
                sync_revision: 1,
                repo_id: Some(current_repo_id.to_string()),
                workspace_id: Some("ws-main".to_string()),
                workspace_fence: Some(1),
                scope_state: CaptureScopeState::Scoped,
            };

        let mut items = Vec::with_capacity(2_030);
        for i in 0..1_010usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("redb-elig:sess:stopped:{i:04}"),
                payload: CaptureBatchPayload::UpsertSession(make_sess(
                    format!("elig-sess-{i:04}"),
                    CaptureSessionState::Stopped,
                    1_700_000_000 + (i as i64),
                )),
            });
        }
        items.push(CaptureBatchItem {
            dedup_key: "redb-elig:sess:late-active".to_string(),
            payload: CaptureBatchPayload::UpsertSession(make_sess(
                "elig-sess-zzz-active".to_string(),
                CaptureSessionState::Active,
                1_600_000_000,
            )),
        });

        let make_ckpt =
            |id: String, parent_commit: Option<String>, created_at: i64| AgentCheckpointRecord {
                checkpoint_id: id,
                session_id: "elig-sess-0000".to_string(),
                parent_checkpoint_id: None,
                scope: CaptureCheckpointScope::Committed,
                parent_commit,
                tree_oid: head_oid.clone(),
                metadata_blob_oid: head_oid.clone(),
                traces_commit: head_oid.clone(),
                tool_use_id: None,
                subagent_session_id: None,
                description: None,
                created_at,
                sync_revision: 1,
            };
        for i in 0..1_010usize {
            items.push(CaptureBatchItem {
                dedup_key: format!("redb-elig:ckpt:unborn:{i:04}"),
                payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                    format!("elig-ckpt-{i:04}"),
                    None,
                    1_700_000_000 + (i as i64),
                )),
            });
        }
        items.push(CaptureBatchItem {
            dedup_key: "redb-elig:ckpt:late-rewind".to_string(),
            payload: CaptureBatchPayload::UpsertCheckpoint(make_ckpt(
                "elig-ckpt-zzz-rewindable".to_string(),
                Some(head_oid.clone()),
                1_600_000_000,
            )),
        });

        capture_store
            .append_capture_batch(&items, None)
            .await
            .expect("seed redb eligibility batch");
    });

    let stop_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "session", "stop", "elig-sess-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(stop_cands, vec!["elig-sess-zzz-active".to_string()]);

    let rewind_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "checkpoint", "rewind", "elig-ckpt-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(rewind_cands, vec!["elig-ckpt-zzz-rewindable".to_string()]);
}

#[cfg(feature = "storage-redb")]
#[test]
fn completions_dynamic_redb_empty_prefix_tag_merge_and_late_eligible_op_restore() {
    use libra::storage::{
        GitStore as _, OperationRecord, OperationScopeKind, OperationScopeProvenance,
        RefCasBatchOp, RefKey, RefTarget,
    };

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_redb_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let current_repo_id = "repo-redb-r5-tag-op-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    let storage = repo.join(".libra");
    let layout = match libra::storage::manifest::detect_storage_authority(&storage)
        .expect("detect storage authority")
    {
        libra::storage::manifest::StorageAuthority::Manifest(layout) => layout,
        other => panic!("expected Redb manifest layout, got {other:?}"),
    };

    // 1. Seed 520 canonical `refs/tags/z-0000..z-0519` rows (raw keys start with 'r') plus 1
    //    bare tag `s-early-bare` (raw key starts with 's', sorting AFTER `"refs/tags/"` in raw
    //    B-tree order, yet BEFORE `"z-0000"` after stripping `"refs/tags/"`). Empty-prefix tag
    //    completion MUST merge canonical and bare streams before capping so `s-early-bare` wins
    //    slot 0.
    run_async(async {
        let store = libra::storage::RedbGitStore::open_read_write(&layout.git_db_path)
            .expect("open redb git store rw");
        let target = RefTarget::Direct(head_oid.clone());
        let mut ops = Vec::with_capacity(521);
        for i in 0..520usize {
            ops.push(RefCasBatchOp {
                key: RefKey::Tag {
                    name: format!("refs/tags/z-{i:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        ops.push(RefCasBatchOp {
            key: RefKey::Tag {
                name: "s-early-bare".to_string(),
            },
            expected: None,
            new_target: Some(target.clone()),
            reflogs: Vec::new(),
        });
        // Also seed 520 canonical `refs/remotes/origin/z-0000..z-0519` rows + 1 bare
        // `s-early-bare-branch` (sorts AFTER `"refs/remotes/origin/"` in raw B-tree order, yet
        // BEFORE `"z-0000"` after normalization) to prove remote-branch stream merging before cap.
        for i in 0..520usize {
            ops.push(RefCasBatchOp {
                key: RefKey::RemoteBranch {
                    remote: "origin".to_string(),
                    name: format!("refs/remotes/origin/z-{i:04}"),
                },
                expected: None,
                new_target: Some(target.clone()),
                reflogs: Vec::new(),
            });
        }
        ops.push(RefCasBatchOp {
            key: RefKey::RemoteBranch {
                remote: "origin".to_string(),
                name: "s-early-bare-branch".to_string(),
            },
            expected: None,
            new_target: Some(target),
            reflogs: Vec::new(),
        });
        let outcome = store
            .update_refs_cas_batch_atomic(&ops)
            .await
            .expect("seed empty-prefix tags and remote branches");
        assert_eq!(outcome, libra::storage::RefBatchCasOutcome::Applied);
    });

    let empty_tags = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "tag", "-d", ""], 3, &repo, &home, &[]),
    );
    assert_eq!(empty_tags.len(), 500);
    assert_eq!(
        empty_tags.first().map(String::as_str),
        Some("s-early-bare"),
        "empty-prefix Redb tag completion must include lower-sorting bare tag after canonical merge: first 5 = {:?}",
        &empty_tags[..5.min(empty_tags.len())]
    );

    let empty_remote_branches = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "remote", "set-head", "origin", ""],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(empty_remote_branches.len(), 500);
    assert_eq!(
        empty_remote_branches.first().map(String::as_str),
        Some("s-early-bare-branch"),
        "empty-prefix Redb remote-branch completion must include lower-sorting bare branch after canonical merge: first 5 = {:?}",
        &empty_remote_branches[..5.min(empty_remote_branches.len())]
    );

    // 2. Seed 510 newest failed/non-restorable ops (`@{0}..@{509}`) ahead of 1 older succeeded
    //    restorable op at true canonical index `@{510}` with 510 padding parents plus the 511th
    //    parent `op-late-parent-511` so `--parent` prefix filtering past 500 is exercised too.
    run_async(async {
        let state_store = libra::storage::runtime::open_git_state_store_read_write(&storage)
            .await
            .expect("open redb git state store rw");
        let make_op = |id: String, status: &str, restorable: bool, end_ts: i64| OperationRecord {
            op_id: id,
            repo_id: current_repo_id.to_string(),
            format_version: 2,
            kind: "normal".to_string(),
            status: status.to_string(),
            command_name: Some("commit".to_string()),
            description: None,
            args_digest: None,
            actor: None,
            worktree_id: Some("main".to_string()),
            scope_kind: OperationScopeKind::Main,
            scope_provenance: OperationScopeProvenance::Declared,
            pre_view_oid: head_oid.clone(),
            post_view_oid: head_oid.clone(),
            restores_op_id: None,
            reverts_op_id: None,
            predecessor_map_oid: None,
            causal_context_id: None,
            restorable,
            control_slot: None,
            claim_owner: None,
            start_ts: end_ts - 1,
            end_ts: Some(end_ts),
        };

        state_store
            .append_operation_atomic(
                &make_op("op-late-parent-511".to_string(), "failed", false, 1_000),
                &[],
                None,
            )
            .await
            .expect("append late parent");
        let mut parents: Vec<String> = (0..510usize)
            .map(|i| format!("op-pad-parent-{i:04}"))
            .collect();
        parents.push("op-late-parent-511".to_string());
        state_store
            .append_operation_atomic(
                &make_op("op-late-restorable-510".to_string(), "success", true, 2_000),
                &parents,
                None,
            )
            .await
            .expect("append late restorable op");
        for i in 0..510usize {
            state_store
                .append_operation_atomic(
                    &make_op(
                        format!("op-newer-failed-{i:04}"),
                        "failed",
                        false,
                        10_000 + i as i64,
                    ),
                    &[],
                    None,
                )
                .await
                .expect("append newer failed op");
        }
    });

    let restore_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "restore", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        restore_cands.contains(&"@{510}".to_string())
            && restore_cands.contains(&"op-late-restorable-510".to_string()),
        "Redb `op restore` must evaluate eligibility before capping and preserve true @{{510}}: {restore_cands:?}"
    );

    let parent_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "revert", "@{510}", "--parent", "op-late-"],
            5,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        parent_cands,
        vec!["op-late-parent-511".to_string()],
        "Redb `op revert --parent` must apply typed prefix before capping at 500 parents"
    );

    // 3. Seed > 500 Redb config keys ahead of late matching remote and trusted RPC slug.
    {
        use libra::{
            internal::db::schema::DatabaseRole,
            storage::{
                codec::encode_versioned,
                meta::begin_checked_write_blocking,
                opener::{RedbRepairContext, open_redb_writable},
            },
        };
        const CONFIG_KV_BY_KEY_INDEX: redb::TableDefinition<'static, (&str, u64), &[u8]> =
            redb::TableDefinition::new("config_kv_by_key");
        let db = open_redb_writable(
            &layout.git_db_path,
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )
        .expect("open git.redb rw");
        let wtx = begin_checked_write_blocking(
            &db,
            DatabaseRole::Repository,
            std::time::Duration::from_secs(10),
        )
        .expect("begin checked write git.redb");
        {
            let mut idx = wtx
                .open_table(CONFIG_KV_BY_KEY_INDEX)
                .expect("open config_kv_by_key");
            let marker = encode_versioned(1u16, &()).expect("marker");
            for i in 0..510usize {
                let rkey = format!("remote.aaa-rem-{i:04}.url");
                idx.insert((rkey.as_str(), 10_000u64 + i as u64), marker.as_slice())
                    .expect("insert pad remote key");
                let akey = format!("agent.trust.aaa-rpc-{i:04}");
                idx.insert((akey.as_str(), 20_000u64 + i as u64), marker.as_slice())
                    .expect("insert pad rpc key");
            }
        }
        wtx.commit().expect("commit pad config keys");
    }
    assert_eq!(
        run_libra_command(
            &[
                "config",
                "set",
                "remote.zzz-late-remote.url",
                "https://example.invalid/late.git",
            ],
            &repo
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_libra_command(&["config", "set", "agent.trust.zzz-late-rpc", "1"], &repo)
            .status
            .code(),
        Some(0)
    );

    let late_remote = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "fetch", "zzz-"], 2, &repo, &home, &[]),
    );
    assert_eq!(late_remote, vec!["zzz-late-remote".to_string()]);

    let late_rpc = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "rpc", "invoke", "zzz-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_rpc, vec!["zzz-late-rpc".to_string()]);
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn completions_dynamic_sqlite_late_eligible_op_restore_and_revert_parent_past_cap() {
    use sea_orm::{ConnectionTrait, Statement};

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_sqlite_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    let current_repo_id = "repo-sqlite-r5-op-001";
    assert_eq!(
        run_libra_command(&["config", "set", "libra.repoid", current_repo_id], &repo)
            .status
            .code(),
        Some(0)
    );

    let db_path = repo.join(".libra/libra.db");
    run_async(async {
        let conn = libra::internal::db::open_database_without_migrations(&db_path)
            .await
            .expect("open repo sqlite db");
        conn.execute_unprepared("BEGIN TRANSACTION")
            .await
            .expect("begin tx");

        let insert_op = r#"
            INSERT INTO operation (
                op_id, repo_id, format_version, kind, status, command_name,
                worktree_id, scope_kind, scope_provenance,
                pre_view_oid, post_view_oid, restorable, start_ts, end_ts
            ) VALUES (?, ?, 2, 'normal', ?, 'commit', 'main', 'main', 'declared', ?, ?, ?, ?, ?)
        "#;
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            insert_op,
            [
                "op-late-parent-511".into(),
                current_repo_id.into(),
                "failed".into(),
                head_oid.clone().into(),
                head_oid.clone().into(),
                0i64.into(),
                999i64.into(),
                1_000i64.into(),
            ],
        ))
        .await
        .expect("insert late parent");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            insert_op,
            [
                "op-late-restorable-510".into(),
                current_repo_id.into(),
                "success".into(),
                head_oid.clone().into(),
                head_oid.clone().into(),
                1i64.into(),
                1_999i64.into(),
                2_000i64.into(),
            ],
        ))
        .await
        .expect("insert late restorable");
        for i in 0..510i64 {
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO operation_parent (op_id, parent_op_id, ordinal) VALUES (?, ?, ?)",
                [
                    "op-late-restorable-510".into(),
                    format!("op-pad-parent-{i:04}").into(),
                    i.into(),
                ],
            ))
            .await
            .expect("insert pad parent edge");
        }
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO operation_parent (op_id, parent_op_id, ordinal) VALUES (?, ?, 510)",
            ["op-late-restorable-510".into(), "op-late-parent-511".into()],
        ))
        .await
        .expect("insert late parent edge");

        for i in 0..510usize {
            let end_ts = 10_000i64 + (i as i64);
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                insert_op,
                [
                    format!("op-newer-failed-{i:04}").into(),
                    current_repo_id.into(),
                    "failed".into(),
                    head_oid.clone().into(),
                    head_oid.clone().into(),
                    0i64.into(),
                    (end_ts - 1).into(),
                    end_ts.into(),
                ],
            ))
            .await
            .expect("insert newer failed op");
        }

        // Also seed > 500 remotes and trusted RPC slugs ahead of late `zzz-*` targets.
        for i in 0..510usize {
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO config_kv (key, value, encrypted) VALUES (?, ?, 0)",
                [
                    format!("remote.aaa-rem-{i:04}.url").into(),
                    "https://example.invalid/pad.git".into(),
                ],
            ))
            .await
            .expect("insert pad remote");
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO config_kv (key, value, encrypted) VALUES (?, ?, 0)",
                [format!("agent.trust.aaa-rpc-{i:04}").into(), "1".into()],
            ))
            .await
            .expect("insert pad rpc");
        }
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO config_kv (key, value, encrypted) VALUES (?, ?, 0)",
            [
                "remote.zzz-late-remote.url".into(),
                "https://example.invalid/late.git".into(),
            ],
        ))
        .await
        .expect("insert late remote");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO config_kv (key, value, encrypted) VALUES (?, ?, 0)",
            ["agent.trust.zzz-late-rpc".into(), "1".into()],
        ))
        .await
        .expect("insert late rpc");

        conn.execute_unprepared("COMMIT")
            .await
            .expect("commit sqlite op fixture");
        let _ = conn.close().await;
    });

    // Verify capped `op show ""` preserves deterministic newest-first `@{0}..@{499}` order.
    let show_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "op", "show", ""], 3, &repo, &home, &[]),
    );
    let expected_show: Vec<String> = (0..500usize).map(|i| format!("@{{{i}}}")).collect();
    assert_eq!(
        show_cands, expected_show,
        "capped SQLite `op show` must return newest 500 entries in canonical history_index order"
    );

    let restore_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "restore", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        restore_cands.contains(&"@{510}".to_string())
            && restore_cands.contains(&"op-late-restorable-510".to_string()),
        "SQLite `op restore` must evaluate eligibility before capping and preserve true @{{510}}: {restore_cands:?}"
    );

    let parent_cands = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "op", "revert", "@{510}", "--parent", "op-late-"],
            5,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(
        parent_cands,
        vec!["op-late-parent-511".to_string()],
        "SQLite `op revert --parent` must apply typed prefix before capping at 500 parents"
    );

    let late_remote = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback("bash", &["libra", "fetch", "zzz-"], 2, &repo, &home, &[]),
    );
    assert_eq!(late_remote, vec!["zzz-late-remote".to_string()]);

    let late_rpc = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "rpc", "invoke", "zzz-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_rpc, vec!["zzz-late-rpc".to_string()]);
}

#[test]
fn completions_dynamic_stash_and_derived_session_prefix_filter_before_cap() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);
    let head_oid = head_commit_hex(&repo, &home);

    // 1. Write 2,050 valid stash reflog lines (exceeding the old 2,000-line early stop) and
    //    verify completing `stash@{2045` finds the exact late stash index.
    let stash_log = repo.join(".libra/logs/refs/stash");
    std::fs::create_dir_all(stash_log.parent().expect("stash log parent"))
        .expect("mkdir stash logs");
    let mut log_buf = String::with_capacity(2_050 * 140);
    for i in 0..2_050usize {
        log_buf.push_str(&format!(
            "{head_oid} {head_oid} Dev <dev@example.com> {} +0000\tWIP on main: entry-{i}\n",
            1_700_000_000 + i
        ));
    }
    std::fs::write(&stash_log, log_buf).expect("write 2050 stash lines");

    let late_stash = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "stash", "show", "stash@{2045"],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_stash, vec!["stash@{2045}".to_string()]);

    // 2. Create 2,050 derived session files plus `zzz-late-derived.json` and verify completing
    //    `agent session derive-tool-calls zzz-` finds `zzz-late-derived` regardless of `read_dir` order.
    let sessions_dir = repo.join(".libra/sessions/agent");
    std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions/agent");
    for i in 0..2_050usize {
        std::fs::write(sessions_dir.join(format!("aaa-sess-{i:04}.json")), "{}")
            .expect("write pad session file");
    }
    std::fs::write(sessions_dir.join("zzz-late-derived.json"), "{}")
        .expect("write late derived session file");

    let late_derived = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "agent", "session", "derive-tool-calls", "zzz-"],
            4,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(late_derived, vec!["zzz-late-derived".to_string()]);
}

#[test]
fn completions_dynamic_worktree_registry_size_bound_and_symlink_fail_closed() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    init_test_repo_with_commit(&repo, &home);

    let linked_dir = dir.path().join("linked-wt");
    std::fs::create_dir_all(&linked_dir).expect("create linked dir");
    let registry_path = repo.join(".libra/worktrees.json");

    let valid_json = serde_json::json!({
        "schema_version": 4,
        "epoch_counter": 2,
        "linked_history": "existed",
        "entries": [
            {
                "path": repo.to_string_lossy(),
                "is_main": true,
                "locked": false,
                "lock_reason": null,
                "state": "active",
                "epoch": 0
            },
            {
                "path": linked_dir.to_string_lossy(),
                "name": "wt-topic",
                "worktree_id": "wt-id-001",
                "is_main": false,
                "locked": false,
                "lock_reason": null,
                "state": "active",
                "epoch": 1
            }
        ]
    });
    let valid_bytes = serde_json::to_vec(&valid_json).expect("serialize valid worktrees.json");
    std::fs::write(&registry_path, &valid_bytes).expect("write valid worktrees.json");

    // Baseline: small valid registry completes the linked worktree name.
    let baseline = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "remove", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert_eq!(baseline, vec!["wt-topic".to_string()]);

    // Oversized (> 4 MiB) valid JSON must fail closed to zero candidates without reading
    // unbounded bytes into memory.
    let mut oversized = Vec::with_capacity(4 * 1024 * 1024 + valid_bytes.len() + 64);
    oversized.extend_from_slice(&valid_bytes);
    oversized.resize(4 * 1024 * 1024 + 128, b' ');
    std::fs::write(&registry_path, &oversized).expect("write oversized worktrees.json");

    let oversized_remove = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "remove", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        oversized_remove.is_empty(),
        "oversized worktrees.json (> 4 MiB) must fail closed for `worktree remove`: {oversized_remove:?}"
    );
    let oversized_repair = parse_dynamic_candidate_values(
        "bash",
        &run_dynamic_complete_callback(
            "bash",
            &["libra", "worktree", "repair", ""],
            3,
            &repo,
            &home,
            &[],
        ),
    );
    assert!(
        oversized_repair.is_empty(),
        "oversized worktrees.json (> 4 MiB) must fail closed for `worktree repair`: {oversized_repair:?}"
    );

    #[cfg(unix)]
    {
        let external = dir.path().join("external-worktrees.json");
        std::fs::write(&external, &valid_bytes).expect("write external registry");
        std::fs::remove_file(&registry_path).expect("remove oversized registry");
        std::os::unix::fs::symlink(&external, &registry_path).expect("symlink worktrees.json");
        let symlink_remove = parse_dynamic_candidate_values(
            "bash",
            &run_dynamic_complete_callback(
                "bash",
                &["libra", "worktree", "remove", ""],
                3,
                &repo,
                &home,
                &[],
            ),
        );
        assert!(
            symlink_remove.is_empty(),
            "symlink worktrees.json must fail closed: {symlink_remove:?}"
        );
    }
}
