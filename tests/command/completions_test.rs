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
