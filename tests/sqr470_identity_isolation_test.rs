//! GC-14 regression tests. Only disposable stand-ins represent host state.
#[path = "helpers/gc14.rs"]
mod gc14;

use std::{collections::BTreeMap, env, ffi::OsStr, fs, io, path::Path, process::Command};

use gc14::Gc14TestEnv;

#[test]
fn hostile_parent_probes() -> io::Result<()> {
    // Re-exec this one test to avoid mutating process-wide environment in libtest.
    if env::var_os("SQR470_PROBE_CHILD").is_some() {
        for args in [
            &["--help"][..],
            &["--version"],
            &["version", "--build-options"],
        ] {
            let sandbox = Gc14TestEnv::new()?;
            let cmd = sandbox.command(&sandbox.probe_cwd, args);
            assert!(Path::new(cmd.get_program()).is_absolute());
            assert_eq!(cmd.get_current_dir(), Some(sandbox.probe_cwd.as_path()));
            let vars: BTreeMap<_, _> = cmd.get_envs().collect();
            for key in ["GIT_DIR", "LIBRA_HOME", "SSH_AUTH_SOCK"] {
                assert!(
                    !vars.contains_key(OsStr::new(key)),
                    "{key} leaked into probe"
                );
            }
            for key in [
                "HOME",
                "USERPROFILE",
                "APPDATA",
                "LOCALAPPDATA",
                "PROGRAMDATA",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "LIBRA_CONFIG_GLOBAL_DB",
                "LIBRA_CONFIG_SYSTEM_DB",
                "TMPDIR",
                "TMP",
                "TEMP",
            ] {
                let value = vars[OsStr::new(key)]
                    .ok_or_else(|| io::Error::other(format!("missing {key}")))?;
                assert!(
                    Path::new(value).starts_with(sandbox.root()),
                    "{key} outside sandbox"
                );
                assert!(!Path::new(value).starts_with(&sandbox.probe_cwd));
            }
            let out = sandbox.probe(args)?;
            assert!(out.status.success(), "{args:?}: {out:?}");
            assert!(!out.stdout.is_empty());
            assert!(sandbox.probe_cwd.read_dir()?.next().is_none());
        }
        return Ok(());
    }
    let host = tempfile::tempdir()?;
    for path in [".libra", ".config/libra", "readonly/.libra"] {
        fs::create_dir_all(host.path().join(path))?;
    }
    let marker = host.path().join("readonly/.libra/HEAD");
    fs::write(&marker, "ref: refs/heads/sentinel\n")?;
    for home in [Path::new("/var/empty/nonexistent"), host.path()] {
        let out = Command::new(env::current_exe()?)
            .args(["--exact", "hostile_parent_probes", "--nocapture"])
            .current_dir(host.path().join("readonly"))
            .env("SQR470_PROBE_CHILD", "1")
            .env("HOME", home)
            .env("LIBRA_CONFIG_GLOBAL_DB", "/var/empty/nonexistent.db")
            .env("LIBRA_CONFIG_SYSTEM_DB", host.path().join("system.db"))
            .env("XDG_CONFIG_HOME", host.path().join(".config"))
            .env("LIBRA_HOME", host.path().join(".libra"))
            .env("GIT_DIR", host.path().join("readonly/.libra"))
            .env("SSH_AUTH_SOCK", host.path().join("socket"))
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }
    assert_eq!(fs::read_to_string(marker)?, "ref: refs/heads/sentinel\n");
    for (dir, count) in [
        ("", 3),
        (".libra", 0),
        (".config", 1),
        (".config/libra", 0),
        ("readonly", 1),
        ("readonly/.libra", 1),
    ] {
        assert_eq!(host.path().join(dir).read_dir()?.count(), count, "{dir}");
    }
    Ok(())
}

#[test]
fn repo_identity_is_private_and_persistent() -> io::Result<()> {
    let repo = tempfile::tempdir()?;
    for args in [
        &["init", "--vault=false"][..],
        &["config", "--global", "user.name", "GC14"],
        &["config", "--global", "--get", "user.name"],
    ] {
        let mut cmd = gc14::repo_command(repo.path(), args);
        for (key, value) in cmd.get_envs() {
            if matches!(
                key.to_str(),
                Some(
                    "HOME"
                        | "XDG_CONFIG_HOME"
                        | "XDG_CACHE_HOME"
                        | "XDG_DATA_HOME"
                        | "LIBRA_CONFIG_GLOBAL_DB"
                        | "LIBRA_CONFIG_SYSTEM_DB"
                )
            ) {
                let path =
                    Path::new(value.ok_or_else(|| io::Error::other("missing private path"))?);
                let dir = if path.extension().is_some() {
                    path.parent()
                        .ok_or_else(|| io::Error::other("missing database directory"))?
                } else {
                    path
                };
                assert!(!dir.canonicalize()?.starts_with(repo.path().canonicalize()?));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(dir.metadata()?.permissions().mode() & 0o777, 0o700);
                }
            }
        }
        let out = cmd.output()?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        if args.contains(&"--get") {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "GC14");
        }
    }
    assert!(!repo.path().join(".libra-test-home").try_exists()?);
    assert_eq!(repo.path().read_dir()?.count(), 1);
    Ok(())
}

#[test]
fn refuses_nonempty_probe_directory() -> io::Result<()> {
    let env = Gc14TestEnv::new()?;
    fs::write(env.probe_cwd.join("sentinel"), b"untouched")?;
    let result = env.probe(&["--help"]);
    assert!(matches!(result, Err(e) if e.to_string().contains("empty working directory")));
    Ok(())
}

#[test]
fn scoped_identity_lives_until_last_child_owner_drops() -> io::Result<()> {
    let repo = tempfile::tempdir()?;
    let guard = gc14::scoped_repo_identity(repo.path())?;
    let child = gc14::repo_identity(repo.path())?;
    assert!(std::sync::Arc::ptr_eq(&child, guard.env()));
    let home = child.home.clone();
    let mut cmd = guard.command(repo.path(), &["--version"]);
    drop(guard);
    assert!(gc14::try_existing_repo_identity(repo.path()).is_none());
    assert!(home.is_dir());
    assert!(cmd.output()?.status.success());
    drop(child);
    assert!(!home.try_exists()?);
    Ok(())
}

#[test]
fn fixture_exit_helper() -> io::Result<()> {
    let Ok(mode) = env::var("LIBRA_GC14_SUBPROCESS_HELPER") else {
        return Ok(());
    };
    let repo = env::current_dir()?;
    let legacy = gc14::repo_identity(&repo)?;
    assert!(legacy.home.is_dir());
    fs::write("legacy", legacy.home.as_os_str().to_str().unwrap())?;
    if mode == "panic" {
        let guard = gc14::scoped_repo_identity(&repo.join("other"))?;
        assert!(guard.env().home.is_dir());
        fs::write("guard", guard.env().home.as_os_str().to_str().unwrap())?;
        panic!("intentional GC-14 fixture panic");
    }
    Ok(())
}

fn verify_fixture_exit(mode: &str) -> io::Result<()> {
    let repo = tempfile::tempdir()?;
    fs::create_dir(repo.path().join("other"))?;
    let out = Command::new(env::current_exe()?)
        .args(["--exact", "fixture_exit_helper", "--nocapture"])
        .current_dir(repo.path())
        .env("HOME", repo.path())
        .env("LIBRA_GC14_SUBPROCESS_HELPER", mode)
        .output()?;
    assert_eq!(
        out.status.code(),
        Some(if mode == "panic" { 101 } else { 0 }),
        "{out:?}"
    );
    if mode == "panic" {
        assert!(String::from_utf8_lossy(&out.stderr).contains("intentional GC-14 fixture panic"));
    }
    for marker in if mode == "panic" {
        &["legacy", "guard"][..]
    } else {
        &["legacy"][..]
    } {
        let home = fs::read_to_string(repo.path().join(marker))?;
        assert!(!Path::new(&home).try_exists()?, "leaked {home}");
    }
    Ok(())
}

#[test]
fn fixture_cleanup_on_success() -> io::Result<()> {
    verify_fixture_exit("normal")
}

#[test]
fn fixture_cleanup_on_panic() -> io::Result<()> {
    verify_fixture_exit("panic")
}
