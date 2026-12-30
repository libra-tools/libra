//! Integration tests for `libra var`.

use regex::Regex;

use super::*;

const TX: &str = "Asia/Shanghai";

fn init_identity_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "C O Mitter"], repo.path()),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "c@d"], repo.path()),
        "config user.email",
    );
    repo
}

fn ident_regex(prefix: &str) -> Regex {
    Regex::new(&format!(r"^{prefix} <[^>]+> \d+ \+0800\n$")).expect("ident regex")
}

#[test]
fn var_committer_ident_uses_committer_env() {
    let repo = init_identity_repo();
    let run = |pairs: &[(&'static str, &'static str)]| {
        let mut envs = vec![("TZ", TX)];
        envs.extend_from_slice(pairs);
        let out = run_libra_command_with_env(&["var", "GIT_COMMITTER_IDENT"], repo.path(), &envs);
        assert_cli_success(&out, "libra var GIT_COMMITTER_IDENT");
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1: the committer-side name wins over the author side.
    let text = run(&[
        ("GIT_COMMITTER_NAME", "C O Mitter"),
        ("GIT_AUTHOR_NAME", "A U Thor"),
    ]);
    assert!(ident_regex("C O Mitter").is_match(&text), "AC1: {text}");

    // AC2: the committer-side email wins over the author side.
    let text = run(&[("GIT_COMMITTER_EMAIL", "c@d"), ("GIT_AUTHOR_EMAIL", "a@b")]);
    assert!(
        Regex::new(r"^C O Mitter <c@d> \d+ \+0800\n$")
            .expect("AC2 regex")
            .is_match(&text),
        "AC2: {text}"
    );

    // AC3: GIT_COMMITTER_DATE is honored verbatim.
    let text = run(&[("GIT_COMMITTER_DATE", "1700000000 -0700")]);
    assert_eq!(text, "C O Mitter <c@d> 1700000000 -0700\n", "AC3");

    // AC4: an invalid committer date is a usage error.
    let out = run_libra_command_with_env(
        &["var", "GIT_COMMITTER_IDENT"],
        repo.path(),
        &[("TZ", TX), ("GIT_COMMITTER_DATE", "garbage")],
    );
    assert!(!out.status.success(), "AC4 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC4 code"
    );

    // AC5: only the committer-side date is validated.
    let text = run(&[
        ("GIT_COMMITTER_DATE", "1700000000 -0700"),
        ("GIT_AUTHOR_DATE", "garbage"),
    ]);
    assert_eq!(text, "C O Mitter <c@d> 1700000000 -0700\n", "AC5");

    // AC6: Libra's cross-role fallback.
    let text = run(&[("GIT_AUTHOR_NAME", "A U Thor")]);
    assert!(ident_regex("A U Thor").is_match(&text), "AC6: {text}");

    // AC7: EMAIL is consulted before the configured email.
    let text = run(&[("EMAIL", "e@f")]);
    assert!(
        Regex::new(r"^C O Mitter <e@f> \d+ \+0800\n$")
            .expect("AC7 regex")
            .is_match(&text),
        "AC7: {text}"
    );

    // AC8: user.useConfigOnly suppresses only the identity env vars.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "user.useConfigOnly", "true"],
            repo.path(),
        ),
        "AC8 config",
    );
    let text = run(&[
        ("GIT_COMMITTER_NAME", "C O Mitter"),
        ("GIT_COMMITTER_DATE", "1700000000 -0700"),
    ]);
    assert_eq!(text, "C O Mitter <c@d> 1700000000 -0700\n", "AC8");
    let _ = run_libra_command(
        &["config", "set", "user.useConfigOnly", "false"],
        repo.path(),
    );
}

#[test]
fn var_author_ident_uses_author_env() {
    let repo = init_identity_repo();
    let run = |pairs: &[(&'static str, &'static str)]| {
        let mut envs = vec![("TZ", TX)];
        envs.extend_from_slice(pairs);
        let out = run_libra_command_with_env(&["var", "GIT_AUTHOR_IDENT"], repo.path(), &envs);
        assert_cli_success(&out, "libra var GIT_AUTHOR_IDENT");
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1: the author-side name wins over the committer side.
    let text = run(&[
        ("GIT_AUTHOR_NAME", "A U Thor"),
        ("GIT_COMMITTER_NAME", "C O Mitter"),
    ]);
    assert!(ident_regex("A U Thor").is_match(&text), "AC1: {text}");

    // AC2: the author-side email wins over the committer side.
    let text = run(&[("GIT_AUTHOR_EMAIL", "a@b"), ("GIT_COMMITTER_EMAIL", "c@d")]);
    assert!(
        Regex::new(r"^C O Mitter <a@b> \d+ \+0800\n$")
            .expect("AC2 regex")
            .is_match(&text),
        "AC2: {text}"
    );

    // AC3: GIT_AUTHOR_DATE is honored verbatim.
    let text = run(&[("GIT_AUTHOR_DATE", "1700000000 +0800")]);
    assert_eq!(text, "C O Mitter <c@d> 1700000000 +0800\n", "AC3");

    // AC4: an invalid author date is a usage error.
    let out = run_libra_command_with_env(
        &["var", "GIT_AUTHOR_IDENT"],
        repo.path(),
        &[("TZ", TX), ("GIT_AUTHOR_DATE", "garbage")],
    );
    assert!(!out.status.success(), "AC4 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC4 code"
    );

    // AC5: only the author-side date is validated.
    let text = run(&[
        ("GIT_AUTHOR_DATE", "1700000000 +0800"),
        ("GIT_COMMITTER_DATE", "garbage"),
    ]);
    assert_eq!(text, "C O Mitter <c@d> 1700000000 +0800\n", "AC5");

    // AC6: Libra's cross-role fallback.
    let text = run(&[("GIT_COMMITTER_NAME", "C O Mitter")]);
    assert!(ident_regex("C O Mitter").is_match(&text), "AC6: {text}");

    // AC7: EMAIL is consulted before the configured email.
    let text = run(&[("EMAIL", "e@f")]);
    assert!(
        Regex::new(r"^C O Mitter <e@f> \d+ \+0800\n$")
            .expect("AC7 regex")
            .is_match(&text),
        "AC7: {text}"
    );

    // AC8: user.useConfigOnly suppresses only the identity env vars.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "user.useConfigOnly", "true"],
            repo.path(),
        ),
        "AC8 config",
    );
    let text = run(&[
        ("GIT_AUTHOR_NAME", "A U Thor"),
        ("GIT_AUTHOR_DATE", "1700000000 +0800"),
    ]);
    assert_eq!(text, "C O Mitter <c@d> 1700000000 +0800\n", "AC8");
}

#[test]
fn var_list_orders_supported_variables() {
    let repo = init_identity_repo();
    // The identities stay first and in order; the remaining Git variables follow
    // in Git's order, followed by cascaded config `key=value` entries.
    let out = run_libra_command_with_env(&["var", "-l"], repo.path(), &[("TZ", TX)]);
    assert_cli_success(&out, "libra var -l");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 2, "line count: {text}");
    assert!(
        lines[0].starts_with("GIT_COMMITTER_IDENT=C O Mitter <c@d> "),
        "first line: {text}"
    );
    assert!(
        lines[1].starts_with("GIT_AUTHOR_IDENT=C O Mitter <c@d> "),
        "second line: {text}"
    );
    assert!(
        lines.iter().any(|line| line.starts_with("GIT_PAGER=")),
        "expected GIT_PAGER row: {text}"
    );
    assert!(
        lines.iter().any(|line| line.starts_with("GIT_SHELL_PATH=")),
        "expected GIT_SHELL_PATH row: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("GIT_CONFIG_SYSTEM=")),
        "expected GIT_CONFIG_SYSTEM row: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("GIT_CONFIG_GLOBAL=")),
        "expected GIT_CONFIG_GLOBAL row: {text}"
    );
    assert!(
        lines.contains(&"user.name=C O Mitter"),
        "expected cascaded config user.name row: {text}"
    );
    assert!(
        lines.contains(&"user.email=c@d"),
        "expected cascaded config user.email row: {text}"
    );
}

#[test]
fn var_rejects_unknown_and_missing_repo() {
    let repo = init_identity_repo();
    // AC3 (#995): unknown names, missing args, and `-l <name>` emit Git's exact
    // usage line on stderr and exit 129 (`LBR-CLI-002`).
    for argv in [
        &["var", "BOGUS"][..],
        &["var"][..],
        &["var", "-l", "GIT_PAGER"][..],
    ] {
        let out = run_libra_command(argv, repo.path());
        assert_eq!(out.status.code(), Some(129), "{argv:?} must exit 129");
        assert!(out.stdout.is_empty(), "{argv:?} stdout must be empty");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("usage: git var (-l | <variable>)"),
            "{argv:?} must print Git usage diagnostic: {stderr}"
        );
        assert!(
            !stderr.contains("unknown variable"),
            "{argv:?} must not print stale unknown-variable message: {stderr}"
        );
        assert!(
            stderr.contains("LBR-CLI-002"),
            "{argv:?} must preserve LBR-CLI-002: {stderr}"
        );
    }

    // AC5: the command requires a repository.
    let outside = tempdir().expect("failed to create empty directory");
    let out = run_libra_command(&["var", "GIT_COMMITTER_IDENT"], outside.path());
    assert!(!out.status.success(), "AC5 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-001"),
        "AC5 code"
    );
}

#[test]
fn var_json_and_missing_identity() {
    let repo = init_identity_repo();
    // AC6: the JSON envelope carries exactly {name, value}.
    let out = run_libra_command_with_env(
        &["--json", "var", "GIT_COMMITTER_IDENT"],
        repo.path(),
        &[("TZ", TX)],
    );
    assert_cli_success(&out, "AC6 libra --json var");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("AC6 JSON parses");
    assert_eq!(json["data"]["name"], "GIT_COMMITTER_IDENT", "AC6 name");
    assert!(
        ident_regex("C O Mitter").is_match(&format!(
            "{}\n",
            json["data"]["value"].as_str().unwrap_or("")
        )),
        "AC6 value: {json}"
    );

    // AC7: an unconfigured identity is a missing-credentials failure.
    let bare = tempdir().expect("failed to create repository root");
    init_repo_via_cli(bare.path());
    let out = run_libra_command(&["var", "GIT_COMMITTER_IDENT"], bare.path());
    assert!(!out.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-AUTH-001"),
        "AC7 code"
    );
}

#[test]
fn var_editor_variable() {
    let repo = init_identity_repo();
    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], repo.path()),
            "config set",
        );
    };
    let unset = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], repo.path());
    };
    let var = |envs: &[(&'static str, &'static str)]| {
        run_libra_command_with_env(&["var", "GIT_EDITOR"], repo.path(), envs)
    };

    // AC1: GIT_EDITOR wins over core.editor.
    set("core.editor", "emacs");
    let out = var(&[("GIT_EDITOR", "nano"), ("TERM", "xterm")]);
    assert_cli_success(&out, "AC1");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nano\n", "AC1");

    // AC2: core.editor is used when GIT_EDITOR is unset.
    let out = var(&[("TERM", "xterm")]);
    assert_cli_success(&out, "AC2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "emacs\n", "AC2");
    unset("core.editor");

    // AC3: VISUAL precedes EDITOR.
    let out = var(&[("TERM", "xterm"), ("VISUAL", "vim"), ("EDITOR", "ed")]);
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "vim\n", "AC3");

    // AC4: with nothing configured, a usable TERM falls back to vi.
    let out = var(&[("TERM", "xterm")]);
    assert_cli_success(&out, "AC4");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "vi\n", "AC4");

    // AC5/AC6: an unusable TERM exits 1 with empty stdout.
    for envs in [&[][..], &[("TERM", "dumb")][..]] {
        let out = var(envs);
        assert_eq!(out.status.code(), Some(1), "AC5/6 exit");
        assert!(out.stdout.is_empty(), "AC5/6 stdout");
    }
}

#[test]
fn var_sequence_editor_variable() {
    let repo = init_identity_repo();
    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], repo.path()),
            "config set",
        );
    };
    let unset = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], repo.path());
    };
    let var = |envs: &[(&'static str, &'static str)]| {
        run_libra_command_with_env(&["var", "GIT_SEQUENCE_EDITOR"], repo.path(), envs)
    };

    // AC1: GIT_SEQUENCE_EDITOR wins over sequence.editor.
    set("sequence.editor", "other");
    let out = var(&[("GIT_SEQUENCE_EDITOR", "seq"), ("TERM", "xterm")]);
    assert_cli_success(&out, "AC1");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "seq\n", "AC1");

    // AC2: sequence.editor is used when the variable is unset.
    let out = var(&[("TERM", "xterm")]);
    assert_cli_success(&out, "AC2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "other\n", "AC2");
    unset("sequence.editor");

    // AC3: the sequence chain falls back to the resolved editor.
    let out = var(&[("GIT_EDITOR", "nano"), ("TERM", "xterm")]);
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nano\n", "AC3");

    // AC4: neither configured and TERM is usable -> vi.
    let out = var(&[("TERM", "xterm")]);
    assert_cli_success(&out, "AC4");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "vi\n", "AC4");

    // AC5: no TERM -> exit 1, no output.
    let out = var(&[]);
    assert_eq!(out.status.code(), Some(1), "AC5 exit");
    assert!(out.stdout.is_empty(), "AC5 stdout");
}

#[test]
fn var_misc_variables_and_list_order() {
    let repo = init_identity_repo();
    let identity = super::gc14::repo_identity(repo.path()).expect("resolve GC-14 identity");
    let home = identity.home.clone();
    let xdg_config_home = identity.xdg_config_home.clone();
    let global_db = identity.global_config_db.clone();
    let system_db = identity.system_config_db.clone();
    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], repo.path()),
            "config set",
        );
    };

    // AC1 (PLM-11 / #995): GIT_PAGER > core.pager > PAGER > less, with
    // LIBRA_PAGER=never / empty / cat reporting `cat`.
    let out = run_libra_command(&["var", "GIT_PAGER"], repo.path());
    assert_cli_success(&out, "default GIT_PAGER");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "less\n", "default");

    let out = run_libra_command_with_env(&["var", "GIT_PAGER"], repo.path(), &[("PAGER", "more")]);
    assert_cli_success(&out, "PAGER fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "more\n", "PAGER");

    set("core.pager", "custom-pager");
    let out = run_libra_command_with_env(&["var", "GIT_PAGER"], repo.path(), &[("PAGER", "more")]);
    assert_cli_success(&out, "core.pager > PAGER");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "custom-pager\n",
        "core.pager beats PAGER"
    );

    let out = run_libra_command_with_env(
        &["var", "GIT_PAGER"],
        repo.path(),
        &[("TZ", TX), ("GIT_PAGER", "most"), ("PAGER", "more")],
    );
    assert_cli_success(&out, "GIT_PAGER > core.pager > PAGER");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "most\n",
        "GIT_PAGER beats core.pager and PAGER"
    );

    // Empty GIT_PAGER disables paging -> `cat` (does not fall through to core.pager).
    let out = run_libra_command_with_env(
        &["var", "GIT_PAGER"],
        repo.path(),
        &[("GIT_PAGER", ""), ("PAGER", "more")],
    );
    assert_cli_success(&out, "empty GIT_PAGER");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "cat\n",
        "empty GIT_PAGER -> cat"
    );

    // Empty core.pager disables paging -> `cat` (does not fall through to PAGER).
    set("core.pager", "");
    let out = run_libra_command_with_env(&["var", "GIT_PAGER"], repo.path(), &[("PAGER", "more")]);
    assert_cli_success(&out, "empty core.pager");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "cat\n",
        "empty core.pager -> cat"
    );
    let _ = run_libra_command(&["config", "unset", "core.pager"], repo.path());

    // CLI `-c core.pager=...` override works on both SQLite and Redb.
    let out = run_libra_command_with_env(
        &["-c", "core.pager=cli-pager", "var", "GIT_PAGER"],
        repo.path(),
        &[("PAGER", "more")],
    );
    assert_cli_success(&out, "-c core.pager");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "cli-pager\n",
        "-c core.pager"
    );

    // AC2: paging disabled via LIBRA_PAGER=never reports cat even when GIT_PAGER is set.
    let out = run_libra_command_with_env(
        &["var", "GIT_PAGER"],
        repo.path(),
        &[("TZ", TX), ("LIBRA_PAGER", "never"), ("GIT_PAGER", "most")],
    );
    assert_cli_success(&out, "AC2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "cat\n", "AC2");

    // AC3/AC4: init.defaultBranch is honored, else main.
    let out = run_libra_command(&["var", "GIT_DEFAULT_BRANCH"], repo.path());
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "main\n", "AC3");
    set("init.defaultBranch", "trunk");
    let out = run_libra_command(&["var", "GIT_DEFAULT_BRANCH"], repo.path());
    assert_cli_success(&out, "AC4");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "trunk\n", "AC4");
    let _ = run_libra_command(&["config", "unset", "init.defaultBranch"], repo.path());

    // AC5: core.attributesFile is expanded against HOME.
    set("core.attributesFile", "~/my_attrs");
    let out = run_libra_command(&["var", "GIT_ATTR_GLOBAL"], repo.path());
    assert_cli_success(&out, "AC5");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        home.join("my_attrs").display().to_string(),
        "AC5"
    );
    let _ = run_libra_command(&["config", "unset", "core.attributesFile"], repo.path());

    // AC6: without configuration the XDG default path is reported.
    let xdg = repo.path().join("xdg");
    let out = run_libra_command_with_env(
        &["var", "GIT_ATTR_GLOBAL"],
        repo.path(),
        &[("XDG_CONFIG_HOME", xdg.to_str().expect("utf8 xdg path"))],
    );
    assert_cli_success(&out, "AC6");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        xdg.join("git").join("attributes").display().to_string(),
        "AC6"
    );

    // AC7: there is no system attributes file, so the variable is unavailable.
    let out = run_libra_command(&["var", "GIT_ATTR_SYSTEM"], repo.path());
    assert_eq!(out.status.code(), Some(1), "AC7 exit");
    assert!(out.stdout.is_empty(), "AC7 stdout");

    // PLM-11 AC2: GIT_SHELL_PATH, GIT_CONFIG_SYSTEM, GIT_CONFIG_GLOBAL.
    let out = run_libra_command(&["var", "GIT_SHELL_PATH"], repo.path());
    assert_cli_success(&out, "GIT_SHELL_PATH");
    #[cfg(unix)]
    assert_eq!(String::from_utf8_lossy(&out.stdout), "/bin/sh\n");

    let out = run_libra_command(&["var", "GIT_CONFIG_SYSTEM"], repo.path());
    assert_cli_success(&out, "GIT_CONFIG_SYSTEM default");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        system_db.display().to_string()
    );

    let out = run_libra_command_with_env(
        &["var", "GIT_CONFIG_SYSTEM"],
        repo.path(),
        &[("GIT_CONFIG_NOSYSTEM", "1")],
    );
    assert_eq!(out.status.code(), Some(1), "GIT_CONFIG_NOSYSTEM exits 1");
    assert!(out.stdout.is_empty(), "GIT_CONFIG_NOSYSTEM empty stdout");

    let out = run_libra_command(&["var", "GIT_CONFIG_GLOBAL"], repo.path());
    assert_cli_success(&out, "GIT_CONFIG_GLOBAL default");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        global_db.display().to_string()
    );

    let out = run_libra_command_with_env(
        &["var", "GIT_CONFIG_GLOBAL"],
        repo.path(),
        &[("GIT_CONFIG_GLOBAL", "")],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "empty GIT_CONFIG_GLOBAL exits 1"
    );
    assert!(
        out.stdout.is_empty(),
        "empty GIT_CONFIG_GLOBAL empty stdout"
    );

    // AC8: `-l` lists every resolvable variable in Git's order followed by
    // cascaded config `key=value` entries.
    let out = run_libra_command_with_env(
        &["var", "-l"],
        repo.path(),
        &[
            ("TZ", TX),
            ("TERM", "xterm"),
            ("GIT_AUTHOR_DATE", "1700000000 +0000"),
            ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ],
    );
    assert_cli_success(&out, "AC8");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let expected_prefix = format!(
        "GIT_COMMITTER_IDENT=C O Mitter <c@d> 1700000000 +0000\n\
GIT_AUTHOR_IDENT=C O Mitter <c@d> 1700000000 +0000\n\
GIT_EDITOR=vi\n\
GIT_SEQUENCE_EDITOR=vi\n\
GIT_PAGER=less\n\
GIT_DEFAULT_BRANCH=main\n\
GIT_SHELL_PATH={}\n\
GIT_ATTR_GLOBAL={}\n\
GIT_CONFIG_SYSTEM={}\n\
GIT_CONFIG_GLOBAL={}\n",
        if cfg!(unix) {
            "/bin/sh".to_string()
        } else {
            std::env::var("COMSPEC").unwrap_or_else(|_| "sh".to_string())
        },
        xdg_config_home.join("git").join("attributes").display(),
        system_db.display(),
        global_db.display(),
    );
    assert!(
        text.starts_with(&expected_prefix),
        "AC8 prefix mismatch.\nExpected prefix:\n{expected_prefix}\nActual:\n{text}"
    );
    let config_tail = &text[expected_prefix.len()..];
    assert!(
        config_tail.lines().any(|l| l == "user.name=C O Mitter"),
        "AC8 missing user.name config row:\n{text}"
    );
    assert!(
        config_tail.lines().any(|l| l == "user.email=c@d"),
        "AC8 missing user.email config row:\n{text}"
    );
}

/// PLM-11 (#995): `var -l` includes global + local + CLI `-c` config entries
/// and respects `--json`.
#[test]
fn var_list_includes_cascaded_config_and_json() {
    let repo = init_identity_repo();
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "custom.fromglobal", "gval"],
            repo.path(),
        ),
        "set global config",
    );
    assert_cli_success(
        &run_libra_command(&["config", "custom.fromlocal", "lval"], repo.path()),
        "set local config",
    );

    let out = run_libra_command(&["-c", "custom.fromcli=cval", "var", "-l"], repo.path());
    assert_cli_success(&out, "var -l cascaded");
    let text = String::from_utf8_lossy(&out.stdout);
    let g_idx = text
        .find("custom.fromglobal=gval\n")
        .expect("global config in var -l");
    let l_idx = text
        .find("custom.fromlocal=lval\n")
        .expect("local config in var -l");
    let c_idx = text
        .find("custom.fromcli=cval\n")
        .expect("cli -c config in var -l");
    assert!(
        g_idx < l_idx && l_idx < c_idx,
        "cascaded config order global < local < cli: {text}"
    );

    // JSON output carries `{name, value}` objects for both Git vars and config.
    let json_out = run_libra_command(
        &["--json", "-c", "core.pager=json-pager", "var", "GIT_PAGER"],
        repo.path(),
    );
    assert_cli_success(&json_out, "--json var GIT_PAGER");
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse --json var");
    assert_eq!(json["data"]["name"], "GIT_PAGER");
    assert_eq!(json["data"]["value"], "json-pager");
}

/// PLM-11 (#995 / TC-3592..3594 / t7006): spawning a configured `core.pager`
/// injects default `LESS=FRX` / `LV=-c` without overwriting caller env values.
#[cfg(unix)]
#[test]
fn var_pager_spawn_honors_core_pager_and_less_defaults() {
    let repo = init_identity_repo();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit",
    );

    let capture = p.join("pager_capture.txt");
    let pager_cmd = format!(
        "cat >/dev/null; printf 'LESS=%s LV=%s' \"$LESS\" \"$LV\" > \"{}\"",
        capture.display()
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.pager", &pager_cmd], p),
        "set core.pager",
    );

    // Unset LESS/LV -> defaults LESS=FRX LV=-c.
    let out = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[("LIBRA_PAGER", "always")],
    );
    assert_cli_success(&out, "show with core.pager");
    assert_eq!(
        std::fs::read_to_string(&capture).expect("read capture"),
        "LESS=FRX LV=-c"
    );

    // Explicit LESS/LV -> preserved verbatim.
    let out = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[("LIBRA_PAGER", "always"), ("LESS", "S"), ("LV", "-x")],
    );
    assert_cli_success(&out, "show with preset LESS/LV");
    assert_eq!(
        std::fs::read_to_string(&capture).expect("read capture"),
        "LESS=S LV=-x"
    );
}

/// Codex Round 1 P1 #2: `var -l` must redact plaintext credentials in all
/// config scopes AND CLI `-c` overrides across both text and `--json` output.
#[test]
fn var_list_redacts_plaintext_credentials_and_cli_overrides() {
    let repo = init_identity_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.origin.url",
                "https://alice:url-secret-123@example.com/org/repo.git",
            ],
            p,
        ),
        "set remote.origin.url",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "http.extraHeader",
                "Authorization: Bearer header-secret-456",
            ],
            p,
        ),
        "set http.extraHeader",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--plaintext",
                "custom.api_token",
                "plaintext-token-789",
            ],
            p,
        ),
        "set plaintext sensitive key",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--global",
                "set",
                "custom.note",
                "ghp_123456789012345678901234567890123456",
            ],
            p,
        ),
        "set global token value",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "http.proxy",
                "alice:proxy-secret-321@proxy.example.com:8080?token=proxy-q-secret#id_token=proxy-f-secret",
            ],
            p,
        ),
        "set http.proxy",
    );

    let cli_args = [
        "-c",
        "https.proxy=proxy.example:8080?access_token=short-secret&env=prod#refresh_token=short-frag",
        "-c",
        "remote.upstream.url=https://bob:cli-url-secret@example.com/upstream/repo.git?refresh_token=refresh-secret-123&id_token=id-secret-456&session_token=sess-q-secret&client_secret=cs-q-secret&custom_key=ck-q-secret&ref=main",
        "-c",
        "custom.callback=https://idp.example/callback#access_token=frag-access-secret&refresh_token=frag-refresh-secret&state=ok",
        "-c",
        "http.extraHeader=Authorization: Bearer cli-header-secret",
        "-c",
        "custom.cliheader=Authorization: Bearer cli-custom-secret",
        "-c",
        "custom.xauth=X-Auth-Token: opaque-xauth-secret",
        "-c",
        "custom.xaccess=X-Access-Token: opaque-xaccess-secret",
        "-c",
        "custom.xsess=X-Session-Token: opaque-xsess-secret",
        "-c",
        "custom.xcustomhdr=X-Service-Key: opaque-svc-key-secret",
        "-c",
        "custom.negotiate=Negotiate opaque-negotiate-ticket",
        "-c",
        "custom.oauth=OAuth oauth_signature=opaque-oauth-sig",
        "-c",
        "custom.dpop=DPoP opaque-dpop-proof",
        "-c",
        "custom.cligh=ghp_999999999999999999999999999999999999",
    ];
    let forbidden_secrets = [
        "url-secret-123",
        "header-secret-456",
        "plaintext-token-789",
        "ghp_123456789012345678901234567890123456",
        "proxy-secret-321",
        "proxy-q-secret",
        "proxy-f-secret",
        "short-secret",
        "short-frag",
        "cli-url-secret",
        "refresh-secret-123",
        "id-secret-456",
        "sess-q-secret",
        "cs-q-secret",
        "ck-q-secret",
        "frag-access-secret",
        "frag-refresh-secret",
        "cli-header-secret",
        "cli-custom-secret",
        "opaque-xauth-secret",
        "opaque-xaccess-secret",
        "opaque-xsess-secret",
        "opaque-svc-key-secret",
        "opaque-negotiate-ticket",
        "opaque-oauth-sig",
        "opaque-dpop-proof",
        "ghp_999999999999999999999999999999999999",
    ];

    let mut text_argv = cli_args.to_vec();
    text_argv.extend_from_slice(&["var", "-l"]);
    let text_out = run_libra_command(&text_argv, p);
    assert_cli_success(&text_out, "var -l text redaction");
    let text = String::from_utf8_lossy(&text_out.stdout);
    for secret in forbidden_secrets {
        assert!(
            !text.contains(secret),
            "text `var -l` leaked secret `{secret}`:\n{text}"
        );
    }
    assert!(
        text.lines()
            .any(|l| l == "remote.origin.url=https://example.com/org/repo.git"),
        "expected redacted origin URL:\n{text}"
    );
    assert!(
        text.lines().any(|l| {
            l == "remote.upstream.url=https://example.com/upstream/repo.git?refresh_token=<REDACTED>&id_token=<REDACTED>&session_token=<REDACTED>&client_secret=<REDACTED>&custom_key=<REDACTED>&ref=main"
        }),
        "expected redacted CLI upstream URL:\n{text}"
    );
    assert!(
        text.lines().any(|l| {
            l == "custom.callback=https://idp.example/callback#access_token=<REDACTED>&refresh_token=<REDACTED>&state=ok"
        }),
        "expected redacted URL fragment:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.xauth=<REDACTED>"),
        "expected redacted X-Auth-Token header:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.xaccess=<REDACTED>"),
        "expected redacted X-Access-Token header:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.xsess=<REDACTED>"),
        "expected redacted X-Session-Token header:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.xcustomhdr=<REDACTED>"),
        "expected redacted X-Service-Key header:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.negotiate=<REDACTED>"),
        "expected redacted Negotiate scheme:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.oauth=<REDACTED>"),
        "expected redacted OAuth scheme:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.dpop=<REDACTED>"),
        "expected redacted DPoP scheme:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "http.extraHeader=<REDACTED>"),
        "expected redacted http.extraHeader:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.api_token=<REDACTED>"),
        "expected redacted sensitive key:\n{text}"
    );
    assert!(
        text.lines().any(|l| {
            l == "http.proxy=proxy.example.com:8080?token=<REDACTED>#id_token=<REDACTED>"
        }),
        "expected redacted proxy userinfo, query, and fragment:\n{text}"
    );
    assert!(
        text.lines().any(|l| {
            l == "https.proxy=proxy.example:8080?access_token=<REDACTED>&env=prod#refresh_token=<REDACTED>"
        }),
        "expected redacted scheme-less proxy query and fragment:\n{text}"
    );
    assert!(
        text.lines().any(|l| l == "custom.cliheader=<REDACTED>"),
        "expected redacted CLI auth header:\n{text}"
    );
    assert!(
        text.lines().any(|l| l.starts_with("custom.note=<REDACTED")),
        "expected redacted global token:\n{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("custom.cligh=<REDACTED")),
        "expected redacted CLI token:\n{text}"
    );

    let mut json_argv = vec!["--json"];
    json_argv.extend_from_slice(&cli_args);
    json_argv.extend_from_slice(&["var", "-l"]);
    let json_out = run_libra_command(&json_argv, p);
    assert_cli_success(&json_out, "--json var -l redaction");
    let raw_json = String::from_utf8_lossy(&json_out.stdout);
    for secret in forbidden_secrets {
        assert!(
            !raw_json.contains(secret),
            "JSON `var -l` leaked secret `{secret}`:\n{raw_json}"
        );
    }
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse --json var -l");
    let items = json["data"].as_array().expect("data array");
    let find_values = |name: &str| -> Vec<&str> {
        items
            .iter()
            .filter(|entry| entry["name"].as_str() == Some(name))
            .filter_map(|entry| entry["value"].as_str())
            .collect()
    };
    assert_eq!(
        find_values("remote.origin.url"),
        vec!["https://example.com/org/repo.git"]
    );
    assert_eq!(
        find_values("remote.upstream.url"),
        vec![
            "https://example.com/upstream/repo.git?refresh_token=<REDACTED>&id_token=<REDACTED>&session_token=<REDACTED>&client_secret=<REDACTED>&custom_key=<REDACTED>&ref=main"
        ]
    );
    assert_eq!(
        find_values("custom.callback"),
        vec![
            "https://idp.example/callback#access_token=<REDACTED>&refresh_token=<REDACTED>&state=ok"
        ]
    );
    assert_eq!(find_values("custom.xauth"), vec!["<REDACTED>"]);
    assert_eq!(find_values("custom.xaccess"), vec!["<REDACTED>"]);
    assert_eq!(find_values("custom.xsess"), vec!["<REDACTED>"]);
    assert_eq!(find_values("custom.xcustomhdr"), vec!["<REDACTED>"]);
    assert_eq!(find_values("custom.negotiate"), vec!["<REDACTED>"]);
    assert_eq!(find_values("custom.oauth"), vec!["<REDACTED>"]);
    assert_eq!(find_values("custom.dpop"), vec!["<REDACTED>"]);
    assert_eq!(
        find_values("http.extraHeader"),
        vec!["<REDACTED>", "<REDACTED>"]
    );
    assert_eq!(find_values("custom.api_token"), vec!["<REDACTED>"]);
    assert_eq!(
        find_values("http.proxy"),
        vec!["proxy.example.com:8080?token=<REDACTED>#id_token=<REDACTED>"]
    );
    assert_eq!(
        find_values("https.proxy"),
        vec!["proxy.example:8080?access_token=<REDACTED>&env=prod#refresh_token=<REDACTED>"]
    );
    assert_eq!(find_values("custom.cliheader"), vec!["<REDACTED>"]);
}

/// Codex Round 1 P2 #6: `var -l` must fail closed on corrupt or unreadable
/// config scopes instead of returning a silent partial listing (SQLite & Redb).
#[test]
fn var_list_fails_closed_on_corrupt_or_unreadable_config_scope() {
    let repo = init_identity_repo();
    let p = repo.path();

    // Initialize a valid global config scope on whichever backend is compiled in.
    assert_cli_success(
        &run_libra_command(&["config", "--global", "custom.ok", "gval"], p),
        "init global config",
    );
    let ok_out = run_libra_command(&["var", "-l"], p);
    assert_cli_success(&ok_out, "var -l before corruption");
    assert!(String::from_utf8_lossy(&ok_out.stdout).contains("custom.ok=gval\n"));

    // Corrupt the active global config database file (Redb or SQLite).
    let global_dir = super::test_global_config_db(p)
        .parent()
        .expect("global config dir")
        .to_path_buf();
    let active_global_db = if global_dir.join("config.redb").exists() {
        global_dir.join("config.redb")
    } else {
        global_dir.join("config.db")
    };
    std::fs::write(&active_global_db, b"corrupt-global-config\x00\xff")
        .expect("corrupt active global config db");

    for argv in [&["var", "-l"][..], &["--json", "var", "-l"][..]] {
        let out = run_libra_command(argv, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{argv:?} must fail with exit 128 on corrupt global config: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{argv:?} must not emit partial stdout on corrupt global config: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-IO-001") && stderr.contains("global"),
            "{argv:?} stderr must identify global config read error: {stderr}"
        );
    }

    // Explicitly skipping global scope (`GIT_CONFIG_GLOBAL=""`) allows `var -l` to succeed.
    let skipped_global =
        run_libra_command_with_env(&["var", "-l"], p, &[("GIT_CONFIG_GLOBAL", "")]);
    assert_cli_success(&skipped_global, "var -l with empty GIT_CONFIG_GLOBAL");

    // Corrupting the system config file must also fail closed unless NOSYSTEM is set.
    let system_db = super::test_system_config_db(p);
    std::fs::write(&system_db, b"corrupt-system-config\x00\xff").expect("corrupt system db");
    let corrupt_sys = run_libra_command_with_env(&["var", "-l"], p, &[("GIT_CONFIG_GLOBAL", "")]);
    assert_eq!(
        corrupt_sys.status.code(),
        Some(128),
        "corrupt system config must fail closed: {}",
        String::from_utf8_lossy(&corrupt_sys.stderr)
    );
    assert!(
        corrupt_sys.stdout.is_empty(),
        "corrupt system config must not emit partial stdout"
    );
    assert!(
        String::from_utf8_lossy(&corrupt_sys.stderr).contains("LBR-IO-001"),
        "corrupt system config error code"
    );

    let skipped_both = run_libra_command_with_env(
        &["var", "-l"],
        p,
        &[("GIT_CONFIG_GLOBAL", ""), ("GIT_CONFIG_NOSYSTEM", "1")],
    );
    assert_cli_success(&skipped_both, "var -l with both optional scopes disabled");

    // Unix permission-denied check (skipped if running as root where mode 000 stays readable).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let repo2 = init_identity_repo();
        let p2 = repo2.path();
        assert_cli_success(
            &run_libra_command(&["config", "--global", "custom.perm", "val"], p2),
            "init global config for permission test",
        );
        let gdir2 = super::test_global_config_db(p2)
            .parent()
            .expect("global config dir")
            .to_path_buf();
        let gdb2 = if gdir2.join("config.redb").exists() {
            gdir2.join("config.redb")
        } else {
            gdir2.join("config.db")
        };
        std::fs::set_permissions(&gdb2, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000 global db");
        let unreadable = std::fs::File::open(&gdb2).is_err();
        if unreadable {
            let out = run_libra_command(&["var", "-l"], p2);
            assert_eq!(
                out.status.code(),
                Some(128),
                "unreadable global config must fail closed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stdout.is_empty());
            assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-IO-001"));
        }
        std::fs::set_permissions(&gdb2, std::fs::Permissions::from_mode(0o600))
            .expect("restore permissions for cleanup");
    }
}

/// Codex Round 1 P2 #5: `LIBRA_PAGER=always` must preserve resolved `cat` /
/// empty pager settings (`GIT_PAGER=cat`, `GIT_PAGER=""`, `core.pager=cat`,
/// `core.pager=""`) instead of replacing them with `less`, while still failing
/// on empty PATH when pager resolves to default `less`.
#[cfg(unix)]
#[test]
fn var_forced_pager_respects_cat_and_empty_git_pager() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_identity_repo();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit",
    );

    let trap_dir = tempdir().expect("trap bin dir");
    let marker = trap_dir.path().join("less_was_invoked");
    let trap_less = trap_dir.path().join("less");
    std::fs::write(
        &trap_less,
        format!("#!/bin/sh\ntouch \"{}\"\nexit 99\n", marker.display()),
    )
    .expect("write trap less");
    std::fs::set_permissions(&trap_less, std::fs::Permissions::from_mode(0o755))
        .expect("chmod trap less");
    let trap_path = format!("{}:/usr/bin:/bin", trap_dir.path().display());

    // GIT_PAGER=cat with LIBRA_PAGER=always -> stdout, must not spawn `less`.
    let out = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("GIT_PAGER", "cat"),
            ("PAGER", "less"),
            ("PATH", &trap_path),
        ],
    );
    assert_cli_success(&out, "show with LIBRA_PAGER=always and GIT_PAGER=cat");
    assert!(String::from_utf8_lossy(&out.stdout).contains("init"));
    assert!(!marker.exists(), "GIT_PAGER=cat must not fall back to less");

    // GIT_PAGER="" with LIBRA_PAGER=always -> stdout, must not spawn `less`.
    let out = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("GIT_PAGER", ""),
            ("PAGER", "less"),
            ("PATH", &trap_path),
        ],
    );
    assert_cli_success(&out, "show with LIBRA_PAGER=always and empty GIT_PAGER");
    assert!(String::from_utf8_lossy(&out.stdout).contains("init"));
    assert!(
        !marker.exists(),
        "empty GIT_PAGER must not fall back to less"
    );

    // core.pager=cat and core.pager="" with LIBRA_PAGER=always -> stdout.
    for val in ["cat", ""] {
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.pager", val], p),
            "set core.pager",
        );
        let out = run_libra_command_with_env(
            &["show", "--no-patch", "HEAD"],
            p,
            &[
                ("LIBRA_PAGER", "always"),
                ("PAGER", "less"),
                ("PATH", &trap_path),
            ],
        );
        assert_cli_success(&out, "show with core.pager disabling paging");
        assert!(String::from_utf8_lossy(&out.stdout).contains("init"));
        assert!(
            !marker.exists(),
            "core.pager={val:?} must not fall back to less"
        );
    }
    let _ = run_libra_command(&["config", "unset", "core.pager"], p);

    // When GIT_PAGER/PAGER/core.pager are all unset, LIBRA_PAGER=always still
    // resolves to `less` and fails closed on empty PATH.
    let empty_bin = tempdir().expect("empty bin dir");
    let out = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("PATH", empty_bin.path().to_str().expect("utf8 empty path")),
        ],
    );
    assert!(
        !out.status.success(),
        "forced default pager must fail on empty PATH"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to execute pager"),
        "expected pager spawn failure: {stderr}"
    );
    assert!(
        stderr.contains("LBR-IO-002"),
        "expected IoWriteFailed code: {stderr}"
    );

    // Worktree-scoped `core.pager=cat` has highest config precedence over local
    // `core.pager=less` in both async (`var GIT_PAGER`) and sync forced paging
    // (`LIBRA_PAGER=always show`).
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.pager", "less"], p),
        "set local core.pager=less",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--worktree", "set", "core.pager", "cat"], p),
        "set worktree core.pager=cat",
    );
    let var_wt = run_libra_command(&["var", "GIT_PAGER"], p);
    assert_cli_success(&var_wt, "var GIT_PAGER with worktree core.pager=cat");
    assert_eq!(
        String::from_utf8_lossy(&var_wt.stdout),
        "cat\n",
        "worktree core.pager=cat must override local core.pager=less in var GIT_PAGER"
    );
    let show_wt = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("PAGER", "less"),
            ("PATH", &trap_path),
        ],
    );
    assert_cli_success(
        &show_wt,
        "show with LIBRA_PAGER=always and worktree core.pager=cat",
    );
    assert!(String::from_utf8_lossy(&show_wt.stdout).contains("init"));
    assert!(
        !marker.exists(),
        "worktree core.pager=cat must prevent spawning less under LIBRA_PAGER=always"
    );
}

/// Codex Round 4 P1: pager resolution must fail closed (`LBR-IO-001`, exit 128)
/// on corrupt global or worktree config in both async (`var GIT_PAGER`) and
/// sync (`LIBRA_PAGER=always show`) paths instead of silently falling back.
#[cfg(unix)]
#[test]
fn var_pager_and_forced_paging_fail_closed_on_corrupt_config() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_identity_repo();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit",
    );

    let trap_dir = tempdir().expect("trap bin dir");
    let marker = trap_dir.path().join("less_was_invoked");
    let trap_less = trap_dir.path().join("less");
    std::fs::write(
        &trap_less,
        format!("#!/bin/sh\ntouch \"{}\"\nexit 99\n", marker.display()),
    )
    .expect("write trap less");
    std::fs::set_permissions(&trap_less, std::fs::Permissions::from_mode(0o755))
        .expect("chmod trap less");
    let trap_path = format!("{}:/usr/bin:/bin", trap_dir.path().display());

    // 1. Corrupt global config -> both `var GIT_PAGER` and forced `show` fail closed.
    assert_cli_success(
        &run_libra_command(&["config", "--global", "custom.ok", "v"], p),
        "seed global config",
    );
    let global_dir = super::test_global_config_db(p)
        .parent()
        .expect("global config dir")
        .to_path_buf();
    let active_global_db = if global_dir.join("config.redb").exists() {
        global_dir.join("config.redb")
    } else {
        global_dir.join("config.db")
    };
    std::fs::write(&active_global_db, b"corrupt-global-pager\x00\xff")
        .expect("corrupt global config db");

    let var_out = run_libra_command(&["var", "GIT_PAGER"], p);
    assert_eq!(
        var_out.status.code(),
        Some(128),
        "var GIT_PAGER must fail closed on corrupt global config: {}",
        String::from_utf8_lossy(&var_out.stderr)
    );
    assert!(var_out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&var_out.stderr).contains("LBR-IO-001"),
        "expected LBR-IO-001 in var GIT_PAGER stderr: {}",
        String::from_utf8_lossy(&var_out.stderr)
    );

    let show_out = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("PAGER", "less"),
            ("PATH", &trap_path),
        ],
    );
    assert_eq!(
        show_out.status.code(),
        Some(128),
        "forced paging must fail closed on corrupt global config: {}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&show_out.stderr).contains("LBR-IO-001"),
        "expected LBR-IO-001 in show stderr: {}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    assert!(
        !marker.exists(),
        "corrupt global config must not fall back to spawning less"
    );

    // Explicit GIT_PAGER=cat short-circuits before reading config.
    let override_out =
        run_libra_command_with_env(&["var", "GIT_PAGER"], p, &[("GIT_PAGER", "cat")]);
    assert_cli_success(&override_out, "GIT_PAGER env bypasses corrupt config");
    assert_eq!(String::from_utf8_lossy(&override_out.stdout), "cat\n");

    // 2. Corrupt worktree config (with global skipped) -> both paths fail closed too.
    assert_cli_success(
        &run_libra_command(&["config", "--worktree", "set", "core.pager", "cat"], p),
        "seed worktree config",
    );
    let wt_dir = p.join(".libra").join("config-worktree");
    let active_wt_db = if wt_dir.join("config.redb").exists() {
        wt_dir.join("config.redb")
    } else {
        wt_dir.join("config.db")
    };
    std::fs::write(&active_wt_db, b"corrupt-worktree-pager\x00\xff")
        .expect("corrupt worktree config db");

    let var_wt_err =
        run_libra_command_with_env(&["var", "GIT_PAGER"], p, &[("GIT_CONFIG_GLOBAL", "")]);
    assert_eq!(
        var_wt_err.status.code(),
        Some(128),
        "var GIT_PAGER must fail closed on corrupt worktree config: {}",
        String::from_utf8_lossy(&var_wt_err.stderr)
    );
    assert!(var_wt_err.stdout.is_empty());
    assert!(String::from_utf8_lossy(&var_wt_err.stderr).contains("LBR-IO-001"));

    let show_wt_err = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("GIT_CONFIG_GLOBAL", ""),
            ("PAGER", "less"),
            ("PATH", &trap_path),
        ],
    );
    assert_eq!(
        show_wt_err.status.code(),
        Some(128),
        "forced paging must fail closed on corrupt worktree config: {}",
        String::from_utf8_lossy(&show_wt_err.stderr)
    );
    assert!(String::from_utf8_lossy(&show_wt_err.stderr).contains("LBR-IO-001"));
    assert!(
        !marker.exists(),
        "corrupt worktree config must not fall back to spawning less"
    );

    // 3. Corrupt system config (with worktree removed & global skipped) -> both
    //    `var GIT_PAGER` and forced `show` fail closed with LBR-IO-001.
    let _ = std::fs::remove_dir_all(&wt_dir);
    let sys_dir = tempdir().expect("system config dir");
    let sys_db = sys_dir.path().join("config.db");
    let sys_db_str = sys_db.to_str().expect("utf8 system db path");
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--system", "set", "custom.ok", "v"],
            p,
            &[("LIBRA_CONFIG_SYSTEM_DB", sys_db_str)],
        ),
        "seed system config",
    );
    let active_sys_db = if sys_dir.path().join("config.redb").exists() {
        sys_dir.path().join("config.redb")
    } else {
        sys_db.clone()
    };
    std::fs::write(&active_sys_db, b"corrupt-system-pager\x00\xff")
        .expect("corrupt system config db");

    let var_sys_err = run_libra_command_with_env(
        &["var", "GIT_PAGER"],
        p,
        &[
            ("GIT_CONFIG_GLOBAL", ""),
            ("LIBRA_CONFIG_SYSTEM_DB", sys_db_str),
        ],
    );
    assert_eq!(
        var_sys_err.status.code(),
        Some(128),
        "var GIT_PAGER must fail closed on corrupt system config: {}",
        String::from_utf8_lossy(&var_sys_err.stderr)
    );
    assert!(var_sys_err.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&var_sys_err.stderr).contains("LBR-IO-001"),
        "expected LBR-IO-001 in var GIT_PAGER system error: {}",
        String::from_utf8_lossy(&var_sys_err.stderr)
    );

    let show_sys_err = run_libra_command_with_env(
        &["show", "--no-patch", "HEAD"],
        p,
        &[
            ("LIBRA_PAGER", "always"),
            ("GIT_CONFIG_GLOBAL", ""),
            ("LIBRA_CONFIG_SYSTEM_DB", sys_db_str),
            ("PAGER", "less"),
            ("PATH", &trap_path),
        ],
    );
    assert_eq!(
        show_sys_err.status.code(),
        Some(128),
        "forced paging must fail closed on corrupt system config: {}",
        String::from_utf8_lossy(&show_sys_err.stderr)
    );
    assert!(
        String::from_utf8_lossy(&show_sys_err.stderr).contains("LBR-IO-001"),
        "expected LBR-IO-001 in show system error: {}",
        String::from_utf8_lossy(&show_sys_err.stderr)
    );
    assert!(
        !marker.exists(),
        "corrupt system config must not fall back to spawning less"
    );

    // Explicitly disabling system scope (`GIT_CONFIG_NOSYSTEM=1`) skips the corrupt system DB.
    let var_nosys = run_libra_command_with_env(
        &["var", "GIT_PAGER"],
        p,
        &[
            ("GIT_CONFIG_GLOBAL", ""),
            ("LIBRA_CONFIG_SYSTEM_DB", sys_db_str),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ],
    );
    assert_cli_success(&var_nosys, "var GIT_PAGER with GIT_CONFIG_NOSYSTEM=1");
    assert_eq!(String::from_utf8_lossy(&var_nosys.stdout), "less\n");
}
