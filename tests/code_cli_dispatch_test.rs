//! RC-13: `libra code` is no longer a public command. This target pins
//! the unknown-command / usage-error surface and keeps the leftover
//! capture-graph checks that still apply (`agent graph`).

use std::process::Command;

fn libra_bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra")
}

fn diag_of(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn isolated_cmd(cwd: &std::path::Path, home: &std::path::Path) -> Command {
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system-config.db");
    std::fs::create_dir_all(&config_home).expect("create isolated config dir");

    let mut cmd = Command::new(libra_bin());
    cmd.current_dir(cwd).env_clear();
    #[cfg(not(windows))]
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    #[cfg(windows)]
    for key in [
        "SYSTEMROOT",
        "SYSTEMDRIVE",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "PATH",
        "TEMP",
        "TMP",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    if let Some(parent) = cwd.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("LIBRA_TEST_HOME", home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LIBRA_TEST", "1")
        .env("LANG", "C")
        .env("LC_ALL", "C");
    cmd
}

fn run(args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().expect("tempdir for isolated code cli dispatch");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&home).expect("create isolated home");
    std::fs::create_dir_all(&repo).expect("create isolated repo dir");
    let init = isolated_cmd(&repo, &home)
        .args(["init", "--vault=false", "--quiet"])
        .output()
        .expect("failed to initialize isolated libra repo");
    assert!(
        init.status.success(),
        "isolated libra init failed: {}",
        diag_of(&init)
    );
    isolated_cmd(&repo, &home)
        .args(args)
        .output()
        .expect("failed to spawn libra")
}

fn assert_unknown_code(output: &std::process::Output, context: &str) {
    assert_ne!(
        output.status.code(),
        Some(0),
        "{context} must not succeed: {}",
        diag_of(output)
    );
    let diag = diag_of(output);
    assert!(
        !diag.contains("Web Code UI"),
        "{context} must not advertise the removed Web Code UI: {diag}"
    );
}

#[test]
fn libra_code_is_unknown() {
    let output = run(&["code"]);
    assert_unknown_code(&output, "libra code");
    let diag = diag_of(&output);
    assert!(
        diag.contains("libra agent") || diag.contains("not a libra command"),
        "unknown `code` should mention libra agent or unknown-command: {diag}"
    );
}

#[test]
fn libra_code_control_stdio_is_unknown() {
    let output = run(&["code", "--control", "stdio"]);
    assert_unknown_code(&output, "libra code --control stdio");
}

#[test]
fn libra_code_help_is_unknown() {
    let output = run(&["code", "--help"]);
    assert_unknown_code(&output, "libra code --help");
}

#[test]
fn code_control_command_removed() {
    let output = run(&["code-control"]);
    assert_unknown_code(&output, "libra code-control");
}

/// Aggregate RC-13 / leftover W5 surface: `code` is gone, `code-control`
/// stays gone, top-level `graph` is gone, `agent graph` keeps the W5-08
/// interactive refusal.
#[test]
fn breaking_code_surface_migration() {
    let code = run(&["code"]);
    assert_unknown_code(&code, "aggregate libra code");
    let code_diag = diag_of(&code);
    assert!(
        code_diag.contains("libra agent") || code_diag.contains("not a libra command"),
        "aggregate code refusal should mention libra agent: {code_diag}"
    );

    let help = run(&["--help"]);
    assert!(help.status.success(), "root --help should succeed");
    let help_diag = diag_of(&help);
    assert!(
        !help_diag.contains("code-control"),
        "root --help must not list removed code-control"
    );
    // Command Groups must not advertise the removed `code` token as its own
    // command. The word can still appear inside "Claude Code" on `agent`.
    assert!(
        !help_diag.contains(" AI And Automation       code,")
            && !help_diag.contains(" code, automation"),
        "root --help Command Groups must not list `code`: {help_diag}"
    );

    let graph_dir = tempfile::tempdir().expect("tempdir for aggregate graph probe");
    let graph_home = graph_dir.path().join("home");
    let graph_repo = graph_dir.path().join("repo");
    std::fs::create_dir_all(&graph_home).expect("create aggregate graph home");
    std::fs::create_dir_all(&graph_repo).expect("create aggregate graph repo");
    let top_level = isolated_cmd(&graph_repo, &graph_home)
        .args(["graph", "11111111-1111-4111-8111-111111111111"])
        .output()
        .expect("run aggregate top-level graph probe");
    let top_level_diag = diag_of(&top_level);
    assert_ne!(
        top_level.status.code(),
        Some(0),
        "top-level libra graph must not succeed; got:\n{top_level_diag}"
    );

    let bare = isolated_cmd(&graph_repo, &graph_home)
        .args(["agent", "graph", "11111111-1111-4111-8111-111111111111"])
        .output()
        .expect("run aggregate bare agent graph probe");
    let bare_diag = diag_of(&bare);
    assert!(
        bare_diag.contains("no longer opens an interactive TUI"),
        "bare agent graph must surface the W5-08 removal diagnostic; got:\n{bare_diag}"
    );
}
