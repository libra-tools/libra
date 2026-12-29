#[path = "../helpers/gc14.rs"]
mod gc14;

use std::{ffi::OsStr, fs, io};

use gc14::Gc14TestEnv;

#[test]
fn sqr92_empty_cwd() -> io::Result<()> {
    let env = Gc14TestEnv::new()?;
    for arg in ["--version", "-V", "version", "help"] {
        assert!(env.probe_cwd.read_dir()?.next().is_none());
        let output = env.probe(&[arg])?;
        assert!(output.status.success(), "{arg}: {output:?}");
        assert!(!output.stdout.is_empty());
        assert!(env.probe_cwd.read_dir()?.next().is_none(), "{arg}");
    }
    Ok(())
}

#[test]
fn sqr92_no_checkout() -> io::Result<()> {
    let env = Gc14TestEnv::new()?;
    let missing = env.root().join("nonexistent");
    let mut command = env.command(&env.probe_cwd, &["status"]);
    command.env("HOME", &missing).env("USERPROFILE", &missing);
    assert_eq!(command.get_current_dir(), Some(env.probe_cwd.as_path()));
    let output = command.output()?;
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .to_lowercase()
            .contains("repository"),
        "{output:?}"
    );
    assert!(!missing.try_exists()?);
    assert!(env.probe_cwd.read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn sqr92_reject_public_home() -> io::Result<()> {
    let env = Gc14TestEnv::new()?;
    let poison = env.root().join("not-a-directory");
    fs::write(&poison, b"untouched")?;
    let mut command = env.command(&env.probe_cwd, &["version"]);
    command
        .env("HOME", &poison)
        .env("LIBRA_CONFIG_GLOBAL_DB", &poison)
        .env("SQR92_HOST_ONLY", "poison");
    env.apply_isolated_env(&mut command);
    let vars: std::collections::HashMap<_, _> = command.get_envs().collect();
    assert_eq!(vars[OsStr::new("HOME")], Some(env.home.as_os_str()));
    assert_eq!(
        vars[OsStr::new("LIBRA_CONFIG_GLOBAL_DB")],
        Some(env.global_config_db.as_os_str())
    );
    assert!(!vars.contains_key(OsStr::new("SQR92_HOST_ONLY")));
    let output = command.output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, gc14::run_probe(&["version"]).stdout);
    assert_eq!(fs::read(&poison)?, b"untouched");
    Ok(())
}
