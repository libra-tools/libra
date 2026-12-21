//! CF-14 / CF-22 / CF-94: `libra config --edit` editor round-trip.

use std::fs;

use serial_test::serial;
use tempfile::tempdir;

use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_env};

#[cfg(not(windows))]
fn editor_script(dir: &std::path::Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_str().unwrap().to_string()
}

#[cfg(windows)]
fn editor_script(dir: &std::path::Path, name: &str, powershell: &str) -> String {
    let path = dir.join(name).with_extension("cmd");
    let script = format!(
        "@echo off\r\nset \"LIBRA_EDIT_FILE=%~1\"\r\n\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -Command \"{powershell}\"\r\n"
    );
    fs::write(&path, script).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
#[serial(cwd, env)]
fn test_cf_94_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "--local", "a.b", "c"], &repo),
        "seed",
    );
    #[cfg(not(windows))]
    let script = editor_script(
        temp.path(),
        "bad-editor.sh",
        "printf '[a]\\nbad line\\n' > \"$1\"",
    );
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "bad-editor.sh",
        "[IO.File]::WriteAllText($env:LIBRA_EDIT_FILE, '[a]' + [string][char]10 + 'bad line' + [string][char]10)",
    );
    let out = run_libra_command_with_env(
        &["config", "--edit"],
        &repo,
        &[("GIT_EDITOR", script.as_str())],
    );
    assert!(!out.status.success(), "syntax error exits nonzero");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to parse edited config"), "{stderr}");
    let kept = stderr
        .split("edits kept at ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("temp path is reported");
    assert!(
        std::path::Path::new(kept).exists(),
        "kept temp file: {kept}"
    );
    assert!(
        fs::read_to_string(kept).unwrap().contains("bad line"),
        "kept edits are intact"
    );
    let listed = run_libra_command(&["config", "--local", "--list"], &repo);
    assert_cli_success(&listed, "list after failed edit");
    assert!(
        String::from_utf8_lossy(&listed.stdout)
            .lines()
            .any(|line| line == "a.b=c"),
        "syntax error keeps the seeded value"
    );
    let _ = fs::remove_file(kept);
}

#[test]
#[serial(cwd, env)]
fn test_config_edit_roundtrip_matrix() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "user.name", "Before"], &repo),
        "seed",
    );
    #[cfg(not(windows))]
    let script = editor_script(temp.path(), "edit.sh", "sed -i 's/Before/After/' \"$1\"");
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "edit.sh",
        "$p=$env:LIBRA_EDIT_FILE; $t=[IO.File]::ReadAllText($p); [IO.File]::WriteAllText($p, $t.Replace('Before','After'))",
    );
    let envs = [("GIT_EDITOR", script.as_str())];
    for args in [
        vec!["config", "--edit"],
        vec!["config", "-e"],
        vec!["config", "edit"],
    ] {
        let out = run_libra_command_with_env(&args, &repo, &envs);
        assert_cli_success(&out, &format!("{args:?}"));
    }
    let value = run_libra_command(&["config", "--local", "--get", "user.name"], &repo);
    assert_cli_success(&value, "get edited value");
    assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "After");

    let global = run_libra_command_with_env(&["config", "--global", "--edit"], &repo, &envs);
    assert_cli_success(&global, "--global --edit");
    let global_sub = run_libra_command_with_env(&["config", "edit", "--global"], &repo, &envs);
    assert_cli_success(&global_sub, "config edit --global");
}

#[test]
#[serial(cwd, env)]
fn test_config_edit_tempfile_mode() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "init",
    );
    let log = temp.path().join("mode.log");
    let temp_log = temp.path().join("path.log");
    #[cfg(not(windows))]
    let script = editor_script(
        temp.path(),
        "mode.sh",
        &format!(
            "stat -c %a \"$1\" > {}; printf '%s' \"$1\" > {}; exit 0",
            log.display(),
            temp_log.display()
        ),
    );
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "mode.sh",
        "if ([IO.File]::Exists($env:LIBRA_EDIT_FILE)) { [IO.File]::WriteAllText($env:LIBRA_MODE_LOG, 'exists') } else { [IO.File]::WriteAllText($env:LIBRA_MODE_LOG, 'missing') }; [IO.File]::WriteAllText($env:LIBRA_TEMP_LOG, $env:LIBRA_EDIT_FILE)",
    );
    #[cfg(not(windows))]
    let envs = [("GIT_EDITOR", script.as_str())];
    #[cfg(windows)]
    let envs = [
        ("GIT_EDITOR", script.as_str()),
        ("LIBRA_MODE_LOG", log.to_str().unwrap()),
        ("LIBRA_TEMP_LOG", temp_log.to_str().unwrap()),
    ];
    let out = run_libra_command_with_env(&["config", "--edit"], &repo, &envs);
    assert_cli_success(&out, "edit");
    #[cfg(unix)]
    assert_eq!(fs::read_to_string(&log).unwrap().trim(), "600");
    #[cfg(windows)]
    assert_eq!(fs::read_to_string(&log).unwrap().trim(), "exists");
    let success_temp = fs::read_to_string(&temp_log).unwrap();
    assert!(
        !std::path::Path::new(&success_temp).exists(),
        "successful edit deletes {success_temp}"
    );

    let fail_log = temp.path().join("fail-path.log");
    #[cfg(not(windows))]
    let failing = editor_script(
        temp.path(),
        "fail.sh",
        &format!("printf '%s' \"$1\" > {}; exit 1", fail_log.display()),
    );
    #[cfg(windows)]
    let failing = editor_script(
        temp.path(),
        "fail.sh",
        "[IO.File]::WriteAllText($env:LIBRA_FAIL_LOG, $env:LIBRA_EDIT_FILE); exit 1",
    );
    #[cfg(not(windows))]
    let fail_envs = [("GIT_EDITOR", failing.as_str())];
    #[cfg(windows)]
    let fail_envs = [
        ("GIT_EDITOR", failing.as_str()),
        ("LIBRA_FAIL_LOG", fail_log.to_str().unwrap()),
    ];
    let out = run_libra_command_with_env(&["config", "--edit"], &repo, &fail_envs);
    assert!(!out.status.success(), "failing editor propagates");
    let failed_temp = fs::read_to_string(&fail_log).unwrap();
    assert!(
        !std::path::Path::new(&failed_temp).exists(),
        "failed editor deletes {failed_temp}"
    );
}

#[test]
#[serial(cwd, env)]
fn test_t1300_edit() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "init",
    );
    #[cfg(not(windows))]
    let script = editor_script(
        temp.path(),
        "add.sh",
        "printf '\\n[t1300]\\n\\tedit = works\\n' >> \"$1\"",
    );
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "add.sh",
        "$p=$env:LIBRA_EDIT_FILE; $nl=[string][char]10; [IO.File]::AppendAllText($p, $nl + '[t1300]' + $nl + [string][char]9 + 'edit = works' + $nl)",
    );
    let out = run_libra_command_with_env(
        &["config", "--edit"],
        &repo,
        &[("GIT_EDITOR", script.as_str())],
    );
    assert_cli_success(&out, "--edit works");
    let value = run_libra_command(&["config", "--local", "--get", "t1300.edit"], &repo);
    assert_cli_success(&value, "edited addition");
    assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "works");
}

#[test]
#[serial(cwd, env)]
fn test_cf_95_predicates() {
    const SENTINEL: &str = "cf95-encrypted-sentinel";
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--local",
                "--encrypt",
                "vault.env.CF95",
                SENTINEL,
            ],
            &repo,
        ),
        "encrypted seed",
    );
    let capture = temp.path().join("capture.log");
    #[cfg(not(windows))]
    let script = editor_script(
        temp.path(),
        "delete-placeholder.sh",
        &format!(
            "grep '<REDACTED>' \"$1\" > {}; grep -v '<REDACTED>' \"$1\" > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"",
            capture.display()
        ),
    );
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "delete-placeholder.sh",
        "$lines=[IO.File]::ReadAllLines($env:LIBRA_EDIT_FILE); $hit=[string[]]@(); $keep=[string[]]@(); foreach($line in $lines){if($line.Contains('REDACTED')){$hit+=$line}else{$keep+=$line}}; [IO.File]::WriteAllLines($env:LIBRA_CAPTURE,$hit); [IO.File]::WriteAllLines($env:LIBRA_EDIT_FILE,$keep)",
    );
    #[cfg(not(windows))]
    let envs = [("GIT_EDITOR", script.as_str())];
    #[cfg(windows)]
    let envs = [
        ("GIT_EDITOR", script.as_str()),
        ("LIBRA_CAPTURE", capture.to_str().unwrap()),
    ];
    let out = run_libra_command_with_env(&["config", "--edit"], &repo, &envs);
    assert_cli_success(&out, "edit with placeholder deletion");
    let captured = fs::read_to_string(&capture).unwrap();
    assert!(
        captured.contains("#"),
        "placeholder is a comment: {captured}"
    );
    assert!(
        captured.contains("<REDACTED>"),
        "placeholder exported: {captured}"
    );
    let reveal = run_libra_command(
        &["config", "get", "--local", "--reveal", "vault.env.CF95"],
        &repo,
    );
    assert_cli_success(&reveal, "reveal encrypted");
    assert_eq!(String::from_utf8_lossy(&reveal.stdout).trim(), SENTINEL);
}

#[test]
#[serial(cwd, env)]
fn test_cf_97_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "init",
    );
    #[cfg(not(windows))]
    let script = editor_script(
        temp.path(),
        "core-editor.sh",
        r#"printf '\n[core "editor"]\n\tran = yes\n' >> "$1""#,
    );
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "core-editor.sh",
        "$p=$env:LIBRA_EDIT_FILE; $nl=[string][char]10; $q=[string][char]34; [IO.File]::AppendAllText($p, $nl + '[core ' + $q + 'editor' + $q + ']' + $nl + [string][char]9 + 'ran = yes' + $nl)",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.editor", &script], &repo),
        "set core.editor",
    );
    let out = run_libra_command_with_env(
        &["config", "--edit"],
        &repo,
        &[("GIT_EDITOR", "/definitely/missing-editor")],
    );
    assert_cli_success(&out, "core.editor takes precedence");
    let value = run_libra_command(&["config", "--local", "--get", "core.editor.ran"], &repo);
    assert_cli_success(&value, "core.editor script ran");
    assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "yes");

    // On Unix, `build_shell_command` looks up `sh` through PATH, so an
    // isolated PATH fails even while `core.editor` is set. Windows dispatches
    // through the system cmd.exe instead, so explicitly unset the configured
    // editor to exercise the same fail-closed no-editor path there.
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--unset", "core.editor"], &repo),
        "unset core.editor before missing-editor check",
    );
    let before = run_libra_command(&["config", "--local", "--list"], &repo);
    let missing = run_libra_command_with_env(
        &["config", "--edit"],
        &repo,
        &[
            ("GIT_EDITOR", ""),
            ("VISUAL", ""),
            ("EDITOR", ""),
            ("PATH", "/definitely/missing"),
        ],
    );
    assert!(!missing.status.success(), "no editor fails closed");
    let after = run_libra_command(&["config", "--local", "--list"], &repo);
    assert_eq!(before.stdout, after.stdout, "no editor writes nothing");
}

#[test]
#[serial(cwd, env)]
fn test_cf_96_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "init",
    );
    let cfg = repo.join("explicit.cfg");
    fs::write(&cfg, "[a]\nb = c\n").unwrap();
    #[cfg(not(windows))]
    let script = editor_script(temp.path(), "file-edit.sh", "sed -i 's/= c/= d/' \"$1\"");
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "file-edit.sh",
        "$p=$env:LIBRA_EDIT_FILE; $t=[IO.File]::ReadAllText($p); [IO.File]::WriteAllText($p, $t.Replace('= c','= d'))",
    );
    let out = run_libra_command_with_env(
        &["config", "--file", "explicit.cfg", "--edit"],
        &repo,
        &[("GIT_EDITOR", script.as_str())],
    );
    assert_cli_success(&out, "file edit");
    assert_eq!(fs::read_to_string(&cfg).unwrap(), "[a]\nb = d\n");

    let stdin = run_libra_command_with_env(
        &["config", "--file", "-", "--edit"],
        &repo,
        &[("GIT_EDITOR", script.as_str())],
    );
    assert!(!stdin.status.success());
    assert!(String::from_utf8_lossy(&stdin.stderr).contains("editing stdin is not supported"));
    let blob = run_libra_command_with_env(
        &["config", "--blob", "HEAD:explicit.cfg", "--edit"],
        &repo,
        &[("GIT_EDITOR", script.as_str())],
    );
    assert!(!blob.status.success());
    assert!(String::from_utf8_lossy(&blob.stderr).contains("editing blobs is not supported"));
}

#[test]
#[serial(cwd, env)]
fn test_cf_98_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--global", "upgrade.mode", "auto"], &repo),
        "seed upgrade mode",
    );
    let capture = temp.path().join("capture.log");
    #[cfg(not(windows))]
    let cat = editor_script(
        temp.path(),
        "capture.sh",
        &format!("cat \"$1\" > {}", capture.display()),
    );
    #[cfg(windows)]
    let cat = editor_script(
        temp.path(),
        "capture.sh",
        "[IO.File]::Copy($env:LIBRA_EDIT_FILE, $env:LIBRA_CAPTURE, $true)",
    );
    #[cfg(not(windows))]
    let envs = [("GIT_EDITOR", cat.as_str())];
    #[cfg(windows)]
    let envs = [
        ("GIT_EDITOR", cat.as_str()),
        ("LIBRA_CAPTURE", capture.to_str().unwrap()),
    ];
    let out = run_libra_command_with_env(&["config", "--global", "--edit"], &repo, &envs);
    assert_cli_success(&out, "global edit");
    assert!(
        !fs::read_to_string(&capture)
            .unwrap()
            .contains("upgrade.mode")
    );

    #[cfg(not(windows))]
    let add = editor_script(
        temp.path(),
        "add-upgrade.sh",
        "printf '\\n[upgrade]\\n\\tmode = manual\\n' >> \"$1\"",
    );
    #[cfg(windows)]
    let add = editor_script(
        temp.path(),
        "add-upgrade.sh",
        "$nl=[string][char]10; [IO.File]::AppendAllText($env:LIBRA_EDIT_FILE, $nl + '[upgrade]' + $nl + [string][char]9 + 'mode = manual' + $nl)",
    );
    let rejected = run_libra_command_with_env(
        &["config", "--global", "--edit"],
        &repo,
        &[("GIT_EDITOR", add.as_str())],
    );
    assert!(!rejected.status.success(), "reserved edit rejected");
    let mode = run_libra_command(&["config", "get", "--global", "upgrade.mode"], &repo);
    assert_cli_success(&mode, "mode unchanged");
    assert_eq!(String::from_utf8_lossy(&mode.stdout).trim(), "auto");
}

#[test]
#[serial(cwd, env)]
fn test_cf_93_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], repo.as_path()),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "edit.change", "old"], repo.as_path()),
        "seed change",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "edit.remove", "gone"],
            repo.as_path(),
        ),
        "seed remove",
    );
    #[cfg(not(windows))]
    let script = editor_script(
        temp.path(),
        "writeback.sh",
        "sed -i 's/old/new/' \"$1\"; printf '\\n[edit]\\n\\tadded = yes\\n\\tmulti = one\\n\\tmulti = two\\n' >> \"$1\"; sed -i '/remove/d' \"$1\"",
    );
    #[cfg(windows)]
    let script = editor_script(
        temp.path(),
        "writeback.sh",
        "$p=$env:LIBRA_EDIT_FILE; $nl=[string][char]10; $t=[IO.File]::ReadAllText($p).Replace('old','new'); $t=$t + $nl + '[edit]' + $nl + [string][char]9 + 'added = yes' + $nl + [string][char]9 + 'multi = one' + $nl + [string][char]9 + 'multi = two' + $nl; $lines=$t -split '\\r?\\n'; $out=[string[]]@(); foreach($line in $lines){if(-not $line.Contains('remove')){$out+=$line}}; [IO.File]::WriteAllText($p, ($out -join $nl))",
    );
    let out = run_libra_command_with_env(
        &["config", "--edit"],
        repo.as_path(),
        &[("GIT_EDITOR", script.as_str())],
    );
    assert_cli_success(&out, "edit writeback");
    let changed = run_libra_command(
        &["config", "--local", "--get", "edit.change"],
        repo.as_path(),
    );
    assert_eq!(String::from_utf8_lossy(&changed.stdout).trim(), "new");
    let listed = run_libra_command(&["config", "--local", "--list"], repo.as_path());
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(text.contains("edit.added=yes"), "{text}");
    assert!(!text.contains("edit.remove"), "{text}");
    let multi = run_libra_command(&["config", "--get-all", "edit.multi"], repo.as_path());
    assert_eq!(String::from_utf8_lossy(&multi.stdout).trim(), "one\ntwo");
}
