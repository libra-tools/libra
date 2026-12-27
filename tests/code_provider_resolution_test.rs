//! RC-16: `libra code` provider/boot flags are no longer a public surface.

use std::process::Command;

fn isolated_cmd(cwd: &std::path::Path, home: &std::path::Path) -> Command {
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system-config.db");
    std::fs::create_dir_all(&config_home).expect("create isolated config dir");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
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
    let dir = tempfile::tempdir().expect("tempdir for isolated code provider resolution");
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

fn diag_of(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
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
        diag.contains("not a libra command") || diag.contains("removed") || diag.contains("agent"),
        "{context} must refuse the retired Code CLI: {diag}"
    );
}

#[test]
fn libra_code_provider_flags_are_unknown() {
    let output = run(&["code", "--port", "0"]);
    assert_unknown_code(&output, "libra code --port");
}

#[test]
fn libra_code_resume_is_unknown() {
    let output = run(&["code", "--resume"]);
    assert_unknown_code(&output, "libra code --resume");
}
