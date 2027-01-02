//! Shared synthetic request and isolated environment helpers.
#![allow(dead_code)]
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::{
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Write `probe`'s environment as `KEY=VALUE` lines for `--child-env`.
///
/// The caller builds `probe` from the crate's existing GC-14 identity. This
/// helper does not load `gc14.rs`; that file is already a module in every
/// suite that can prepare an identity, and a second `mod` fails
/// `clippy::duplicate_mod`.
pub fn write_child_env(cwd: &Path, file: &Path, probe: &Command) {
    fs::create_dir_all(cwd).expect("identity dir");
    let mut text = String::new();
    for (key, value) in probe.get_envs() {
        let value = value
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default();
        text.push_str(&format!("{}={value}\n", key.to_string_lossy()));
    }
    // SQR-104 witnesses SQLite capture even when this binary also compiles
    // redb. A dual build's fresh-repo default is redb unless stable-channel
    // is on, which would skip `libra.db` and the SQLite init witness hook.
    if !text
        .lines()
        .any(|line| line.starts_with("LIBRA_STORAGE_BACKEND="))
    {
        text.push_str("LIBRA_STORAGE_BACKEND=sqlite\n");
    }
    fs::write(file, text).expect("write child env");
}

pub fn read_child_env(file: &Path) -> Vec<(String, String)> {
    let text = fs::read_to_string(file).expect("read child env");
    let mut pairs = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("child env line {} is not KEY=VALUE", index + 1));
        pairs.push((key.to_string(), value.to_string()));
    }
    pairs
}

pub fn witness_request(
    parent: &Path,
    name: &str,
    operations: &[&str],
) -> libra::storage::capture_witness::WitnessRequest {
    libra::storage::capture_witness::WitnessRequest {
        contract: "capture-witness/request/v1".to_string(),
        synthetic: true,
        approval_id: "synthetic-approval-104".to_string(),
        owner: "owner-1".to_string(),
        operator: "operator-1".to_string(),
        custodian_name: "custodian-1".to_string(),
        purpose: "controlled-sqlite-capture".to_string(),
        copy_id: "copy-104".to_string(),
        repo_id: "repo-104".to_string(),
        target_parent: parent.display().to_string(),
        target_name: name.to_string(),
        kind: "new-target".to_string(),
        prior_head: None,
        valid_until_epoch_secs: None,
        valid_for_secs: Some(3600),
        receiver_id: "sqr55-library-precheck".to_string(),
        commands: Default::default(),
        operations: operations
            .iter()
            .map(|operation| (*operation).to_string())
            .collect(),
        storage_root: Some(parent.join(name).join(".libra").display().to_string()),
    }
}

#[cfg(unix)]
pub fn oracle(root: &Path) -> String {
    let output = Command::new("/usr/bin/python3")
        .args([
            "-c",
            r#"
import os,sys,hashlib
root=os.fsencode(sys.argv[1])
rows=[]
for parent,dirs,files in os.walk(root):
 for name in dirs+files:
  p=os.path.join(parent,name)
  key=os.path.relpath(p,root).hex()
  target=''
  if os.path.islink(p):
   data=os.readlink(p)
   target=data.hex()
   kind='Symlink'
  elif os.path.isdir(p):
   rows.append(key+':Dir::0:\n')
   continue
  else:
   kind='File'
   data=open(p,'rb').read()
  rows.append(f'{key}:{kind}:{hashlib.sha256(data).hexdigest()}:{len(data)}:{target}\n')
print(hashlib.sha256(''.join(sorted(rows,key=lambda s:s.split(':')[0])).encode()).hexdigest())
"#,
        ])
        .arg(root)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[derive(Debug, serde::Deserialize)]
pub struct Run {
    pub digest: String,
    pub state: String,
    pub handover_events: Vec<String>,
}
fn launcher(dir: &Path, op: &str) -> Command {
    use sha2::{Digest, Sha256};
    let path = std::path::PathBuf::from(
        std::env::var_os("SQR104_WITNESS_BIN").expect("missing SQR104_WITNESS_BIN"),
    );
    let digest = std::env::var("SQR104_WITNESS_SHA256").expect("missing SQR104_WITNESS_SHA256");
    assert!(
        path.is_absolute() && path.is_file(),
        "invalid SQR104_WITNESS_BIN"
    );
    assert_eq!(
        hex::encode(Sha256::digest(fs::read(&path).unwrap())),
        digest,
        "mismatched SQR104_WITNESS_SHA256"
    );
    let mut cmd = Command::new(path);
    cmd.args([op, "--custodian"]).arg(dir);
    cmd
}
fn invoke<T: serde::de::DeserializeOwned>(cmd: &mut Command) -> Result<T, String> {
    invoke_timeout(cmd, Duration::from_secs(120))
}

fn invoke_timeout<T: serde::de::DeserializeOwned>(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<T, String> {
    #[cfg(unix)]
    {
        invoke_timeout_unix(cmd, timeout)
    }
    #[cfg(not(unix))]
    {
        let _ = timeout;
        invoke_blocking(cmd)
    }
}

#[cfg(unix)]
struct HelperCleanup {
    pgid: libc::pid_t,
    child: std::process::Child,
    active: bool,
}

#[cfg(unix)]
impl Drop for HelperCleanup {
    fn drop(&mut self) {
        if self.active {
            stop_helper_group(self.pgid, &mut self.child);
            self.active = false;
        }
    }
}

#[cfg(unix)]
impl HelperCleanup {
    fn disarm(&mut self) {
        self.active = false;
    }
}

#[cfg(all(unix, test))]
static FAIL_HELPER_PIPE_SETUP: AtomicBool = AtomicBool::new(false);

#[cfg(all(unix, test))]
static HELPER_LAST_PGID: AtomicI32 = AtomicI32::new(0);

#[cfg(all(unix, test))]
static HELPER_LAST_REAPED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
fn invoke_timeout_unix<T: serde::de::DeserializeOwned>(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<T, String> {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};

    cmd.process_group(0);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let pgid = child.id() as libc::pid_t;
    let mut cleanup = HelperCleanup {
        pgid,
        child,
        active: true,
    };
    let mut stdout = cleanup
        .child
        .stdout
        .take()
        .ok_or_else(|| "witness helper stdout was not piped".to_string())?;
    let mut stderr = cleanup
        .child
        .stderr
        .take()
        .ok_or_else(|| "witness helper stderr was not piped".to_string())?;
    set_pipe_nonblocking(stdout.as_raw_fd())?;
    set_pipe_nonblocking(stderr.as_raw_fd())?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut exited_at: Option<Instant> = None;
    let status = loop {
        let status = match cleanup.child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                stop_helper_group(pgid, &mut cleanup.child);
                cleanup.disarm();
                return Err(error.to_string());
            }
        };
        let stdout_open = read_ready_pipe(&mut stdout, &mut out)?;
        let stderr_open = read_ready_pipe(&mut stderr, &mut err)?;
        if let Some(status) = status {
            let since_exit = exited_at.get_or_insert_with(Instant::now);
            if !stdout_open && !stderr_open {
                cleanup.disarm();
                break status;
            }
            // The direct child is gone. An inherited writer must not keep the
            // helper blocked after a short grace.
            if since_exit.elapsed() >= Duration::from_millis(500) {
                stop_helper_group(pgid, &mut cleanup.child);
                cleanup.disarm();
                let _ = read_ready_pipe(&mut stdout, &mut out);
                let _ = read_ready_pipe(&mut stderr, &mut err);
                break status;
            }
        }
        if Instant::now() >= deadline {
            stop_helper_group(pgid, &mut cleanup.child);
            cleanup.disarm();
            let _ = read_ready_pipe(&mut stdout, &mut out);
            let _ = read_ready_pipe(&mut stderr, &mut err);
            return Err(helper_timeout_message(timeout));
        }
        thread::sleep(Duration::from_millis(10));
    };
    if !status.success() {
        return Err(String::from_utf8_lossy(&err).into_owned());
    }
    serde_json::from_slice(&out).map_err(|error| error.to_string())
}

#[cfg(unix)]
fn helper_timeout_message(timeout: Duration) -> String {
    if timeout == Duration::from_secs(120) {
        "witness helper timed out after 120s".to_string()
    } else {
        format!("witness helper timed out after {}ms", timeout.as_millis())
    }
}

#[cfg(unix)]
fn set_pipe_nonblocking(fd: std::os::fd::RawFd) -> Result<(), String> {
    #[cfg(test)]
    if FAIL_HELPER_PIPE_SETUP.load(Ordering::Relaxed) {
        return Err("injected witness helper pipe setup failure".to_string());
    }
    // SAFETY: `fd` is a pipe owned by the captured stdout or stderr handle.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err("witness helper could not read pipe flags".to_string());
    }
    // SAFETY: the same owned pipe descriptor is switched to nonblocking reads.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err("witness helper could not make a pipe nonblocking".to_string());
    }
    Ok(())
}

#[cfg(unix)]
fn read_ready_pipe(pipe: &mut impl Read, buf: &mut Vec<u8>) -> Result<bool, String> {
    let mut tmp = [0_u8; 8192];
    for _ in 0..8 {
        match pipe.read(&mut tmp) {
            Ok(0) => return Ok(false),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(true)
}

#[cfg(unix)]
fn stop_helper_group(pgid: libc::pid_t, child: &mut std::process::Child) {
    if pgid > 0 {
        // SAFETY: `pgid` is the process group created for this helper child.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let until = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                #[cfg(test)]
                {
                    HELPER_LAST_PGID.store(pgid, Ordering::Relaxed);
                    HELPER_LAST_REAPED.store(true, Ordering::Relaxed);
                }
                return;
            }
            Err(_) => {
                #[cfg(test)]
                {
                    HELPER_LAST_PGID.store(pgid, Ordering::Relaxed);
                    HELPER_LAST_REAPED.store(false, Ordering::Relaxed);
                }
                return;
            }
            Ok(None) if Instant::now() >= until => {
                let _ = child.try_wait();
                #[cfg(test)]
                {
                    HELPER_LAST_PGID.store(pgid, Ordering::Relaxed);
                    HELPER_LAST_REAPED.store(false, Ordering::Relaxed);
                }
                return;
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(not(unix))]
fn invoke_blocking<T: serde::de::DeserializeOwned>(cmd: &mut Command) -> Result<T, String> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "witness helper stdout was not piped".to_string())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "witness helper stderr was not piped".to_string())?;
    let stdout_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });
    let stderr_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.read_to_end(&mut buffer);
        buffer
    });
    let status = child.wait().map_err(|error| error.to_string())?;
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        return Err(String::from_utf8_lossy(&stderr).into_owned());
    }
    serde_json::from_slice(&stdout).map_err(|error| error.to_string())
}

#[cfg(all(test, unix))]
#[test]
fn witness_helper_timeout_does_not_block_on_inherited_writer() {
    HELPER_LAST_REAPED.store(false, Ordering::Relaxed);
    HELPER_LAST_PGID.store(0, Ordering::Relaxed);
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("30");
    let started = Instant::now();
    let error = invoke_timeout::<serde_json::Value>(&mut cmd, Duration::from_secs(2))
        .expect_err("an inherited writer must time out");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "helper blocked for {elapsed:?}: {error}"
    );
    assert!(
        error.contains("timed out"),
        "timeout was not reported: {error}"
    );
    assert!(
        HELPER_LAST_REAPED.load(Ordering::Relaxed),
        "sleep was not reaped"
    );
    let pid = HELPER_LAST_PGID.load(Ordering::Relaxed);
    assert!(pid > 0, "missing sleeper pid");
    let until = Instant::now() + Duration::from_millis(500);
    loop {
        // SAFETY: `pid` is the helper child this test just asked to reap.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            Instant::now() < until,
            "sleeper {pid} was still alive after bounded cleanup"
        );
        // SAFETY: signal the process and, if it became its own group, the group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
        thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: the child was already reaped, so this wait must not find a zombie.
    let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    assert!(waited < 0, "sleeper {pid} was still waitable: {waited}");
}

#[cfg(all(test, unix))]
#[test]
fn witness_helper_pipe_setup_failure_reaps_the_child() {
    struct ClearPipeFail;
    impl Drop for ClearPipeFail {
        fn drop(&mut self) {
            FAIL_HELPER_PIPE_SETUP.store(false, Ordering::Relaxed);
        }
    }
    let _clear = ClearPipeFail;
    HELPER_LAST_REAPED.store(false, Ordering::Relaxed);
    HELPER_LAST_PGID.store(0, Ordering::Relaxed);
    FAIL_HELPER_PIPE_SETUP.store(true, Ordering::Relaxed);
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("30");
    let started = Instant::now();
    let error = invoke_timeout::<serde_json::Value>(&mut cmd, Duration::from_secs(5))
        .expect_err("pipe setup failure must return");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "pipe setup failure blocked for {elapsed:?}: {error}"
    );
    assert!(
        error.contains("injected witness helper pipe setup failure"),
        "{error}"
    );
    assert!(
        HELPER_LAST_REAPED.load(Ordering::Relaxed),
        "child was not reaped after pipe setup failure"
    );
    let pid = HELPER_LAST_PGID.load(Ordering::Relaxed);
    assert!(pid > 0, "missing child pid");
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "child {pid} survived pipe setup failure");
}
use libra::storage::capture_witness::{BeginOutcome, EndOutcome, FreezeOutcome, WitnessRequest};
pub fn begin(dir: &Path, spec: &WitnessRequest) -> Result<BeginOutcome, String> {
    let file = dir.with_extension("request");
    fs::write(&file, serde_json::to_vec(spec).unwrap()).unwrap();
    invoke(launcher(dir, "begin").arg("--request").arg(file))
}
pub fn serve_run(
    dir: &Path,
    id: &str,
    op: &str,
    argv: &[String],
    env: &[(String, String)],
    cwd: Option<&Path>,
) -> Result<Run, String> {
    let file = dir.with_extension("env");
    fs::write(
        &file,
        env.iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect::<String>(),
    )
    .unwrap();
    invoke(
        launcher(dir, "run")
            .args(["--id", id, "--operation", op, "--cwd"])
            .arg(cwd.unwrap())
            .arg("--child-env")
            .arg(file)
            .arg("--")
            .args(argv),
    )
}
pub fn freeze(dir: &Path, id: &str) -> Result<FreezeOutcome, String> {
    invoke(launcher(dir, "freeze").args(["--id", id]))
}
pub fn end(dir: &Path, id: &str) -> Result<EndOutcome, String> {
    invoke(launcher(dir, "end").args(["--id", id]))
}

pub fn repository_watermark(dir: &Path) {
    use std::io::Write;

    use sha2::{Digest, Sha256};
    let scope = hex::encode(Sha256::digest(b"repo-104\ncopy-104"));
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .create_new(true)
        .write(true)
        .open(dir.join(format!("{scope}.repository.watermark")))
        .unwrap()
        .write_all(b"0")
        .unwrap();
}
