//! Local push target for `push` to a local Libra repository (issues/480 HP-07).
//!
//! Unlike the network transports, the target is opened BY PATH (no process cwd
//! switch, per GC-HP-03), objects are written to the target's own object store,
//! and each ref update is compare-and-swap guarded inside a single metadata
//! transaction. A rejected update (checked-out branch, non-fast-forward without
//! force) leaves the target untouched.

use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::{object::types::ObjectType, pack::entry::Entry},
};
use libra_core::{
    internal::{
        branch::Branch,
        config::ConfigKv,
        db::write_transaction,
        model::reference,
        reflog::{Reflog, ReflogAction, ReflogContext},
    },
    utils::{client_storage::ClientStorage, util::try_get_storage_path},
};
#[allow(unused_imports)]
use sea_orm::ConnectionTrait;
#[allow(unused_imports)]
use sea_orm::entity::prelude::*;
use serde::Serialize;
use sha1::{Digest as Sha1Digest, Sha1};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PushRefUpdateKind {
    Update,
    Delete,
}

#[derive(Debug, Clone, Serialize)]
pub struct PushRefUpdate {
    pub kind: PushRefUpdateKind,
    pub local_ref: String,
    pub remote_ref: String,
    pub old_oid: Option<String>,
    pub new_oid: String,
    pub forced: bool,
}

/// Signed push certificate payload supplied alongside a local or stdio push.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct LocalPushCert {
    /// Unsigned certificate header + command lines (`certificate version 0.1\n...`).
    pub cert_body: String,
    /// Armored PGP signature block (`-----BEGIN PGP SIGNATURE-----...`).
    pub signature: String,
    /// Nonce extracted from the certificate `nonce <val>` header, if any.
    pub nonce: Option<String>,
    /// Server-advertised nonce that the client was expected to echo, if any.
    pub advertised_nonce: Option<String>,
}

/// Verified push-certificate attributes exported as `GIT_PUSH_CERT*` env vars
/// to target-side receive hooks (`pre-receive`, `update`, `post-receive`).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushCertHookEnv {
    pub cert_oid: String,
    pub signer: String,
    pub key: String,
    pub status: String,
    pub nonce: String,
    pub nonce_status: String,
    pub nonce_slop: Option<i64>,
}

impl PushCertHookEnv {
    pub(crate) fn apply_to_command(&self, cmd: &mut Command) {
        cmd.env("GIT_PUSH_CERT", &self.cert_oid)
            .env("GIT_PUSH_CERT_SIGNER", &self.signer)
            .env("GIT_PUSH_CERT_KEY", &self.key)
            .env("GIT_PUSH_CERT_STATUS", &self.status)
            .env("GIT_PUSH_CERT_NONCE", &self.nonce)
            .env("GIT_PUSH_CERT_NONCE_STATUS", &self.nonce_status);
        if let Some(slop) = self.nonce_slop {
            cmd.env("GIT_PUSH_CERT_NONCE_SLOP", slop.to_string());
        }
    }
}

/// Compute RFC 2104 HMAC-SHA1 and return 40 lowercase hex characters.
fn hmac_sha1_hex(key: &[u8], msg: &[u8]) -> String {
    const BLOCK_LEN: usize = 64;
    let mut k = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        let digest = Sha1::digest(key);
        k[..digest.len()].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];
    for i in 0..BLOCK_LEN {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha1::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha1::new();
    outer.update(opad);
    outer.update(inner_digest);
    let digest = outer.finalize();
    let mut hex = String::with_capacity(40);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Generate a Git-compatible `push-cert` nonce (`<unix_ts>-<hmac_sha1_hex>`)
/// from `receive.certNonceSeed` and the target repository path.
#[doc(hidden)]
pub fn generate_cert_nonce(seed: &str, repo_path: &Path, now_secs: u64) -> String {
    let payload = format!("{}:{now_secs}", repo_path.display());
    let mac = hmac_sha1_hex(seed.as_bytes(), payload.as_bytes());
    format!("{now_secs}-{mac}")
}

/// Validate a push-certificate nonce against the server's `receive.certNonceSeed`
/// and optional `receive.certNonceSlop` (matching Git `receive-pack.c::check_nonce`).
pub(crate) fn check_cert_nonce(
    seed: Option<&str>,
    slop_secs: Option<u64>,
    repo_path: &Path,
    expected_nonce: Option<&str>,
    got_nonce: Option<&str>,
    now_secs: u64,
) -> (String, Option<i64>) {
    let Some(seed) = seed else {
        return if got_nonce.is_some_and(|n| !n.is_empty()) {
            ("UNSOLICITED".to_string(), None)
        } else {
            ("MISSING".to_string(), None)
        };
    };
    let Some(got) = got_nonce.filter(|n| !n.is_empty()) else {
        return ("MISSING".to_string(), None);
    };
    if expected_nonce == Some(got) {
        return ("OK".to_string(), None);
    }
    if let Some((ts_str, _)) = got.split_once('-')
        && let Ok(ts) = ts_str.parse::<u64>()
        && generate_cert_nonce(seed, repo_path, ts) == got
    {
        let delta = (now_secs as i64).saturating_sub(ts as i64).abs();
        if delta == 0 {
            return ("OK".to_string(), None);
        }
        if slop_secs.is_some_and(|max_slop| (delta as u64) <= max_slop) {
            return ("SLOP".to_string(), Some(delta));
        }
    }
    ("BAD".to_string(), None)
}

/// Store the full push certificate (`cert_body + signature`) as a Blob in
/// `objects_dir`, returning its hex OID for `GIT_PUSH_CERT`.
pub(crate) fn store_push_cert_blob(
    storage: &ClientStorage,
    hash_kind: HashKind,
    raw_cert: &str,
) -> Result<String, String> {
    git_internal::hash::set_hash_kind(hash_kind);
    let data = raw_cert.as_bytes();
    let oid = ObjectHash::from_type_and_data(ObjectType::Blob, data);
    storage
        .put(&oid, data, ObjectType::Blob)
        .map_err(|e| format!("failed to store push certificate blob {oid}: {e}"))?;
    Ok(oid.to_string())
}

/// Verify a detached OpenPGP signature over `cert_body` using `gpg.program`
/// (defaulting to `gpg`), returning `(status_char, signer, key)`.
pub(crate) fn verify_push_cert_signature(
    cert_body: &str,
    signature: &str,
    gpg_program: Option<&str>,
) -> (String, String, String) {
    if signature.trim().is_empty() {
        return ("N".to_string(), String::new(), String::new());
    }
    let Ok(mut sig_file) = tempfile::NamedTempFile::new() else {
        return ("E".to_string(), String::new(), String::new());
    };
    if sig_file.write_all(signature.as_bytes()).is_err() || sig_file.flush().is_err() {
        return ("E".to_string(), String::new(), String::new());
    }
    let program = gpg_program
        .filter(|p| !p.trim().is_empty())
        .unwrap_or("gpg");
    let mut cmd = Command::new(program);
    cmd.args(["--status-fd=1", "--verify"])
        .arg(sig_file.path())
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return ("N".to_string(), String::new(), String::new());
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cert_body.as_bytes());
    }
    let Ok(output) = child.wait_with_output() else {
        return ("E".to_string(), String::new(), String::new());
    };
    // Some fake-gpg test scripts write `[GNUPG:]` lines to stderr even when
    // `--status-fd=1` is passed, so scan stdout first and fall back to stderr.
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);
    let combined = if stdout_str.contains("[GNUPG:]") {
        stdout_str.as_ref()
    } else {
        stderr_str.as_ref()
    };

    let mut status = "N".to_string();
    let mut signer = String::new();
    let mut key = String::new();
    let mut saw_good = false;
    let mut saw_bad = false;
    let mut saw_untrusted = false;

    for line in combined.lines() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        if let Some(body) = rest.strip_prefix("GOODSIG ") {
            saw_good = true;
            status = "G".to_string();
            if let Some((k, s)) = body.split_once(' ') {
                key = k.trim().to_string();
                signer = s.trim().to_string();
            } else {
                key = body.trim().to_string();
            }
        } else if let Some(body) = rest.strip_prefix("BADSIG ") {
            saw_bad = true;
            status = "B".to_string();
            if let Some((k, s)) = body.split_once(' ') {
                key = k.trim().to_string();
                signer = s.trim().to_string();
            } else {
                key = body.trim().to_string();
            }
        } else if let Some(body) = rest.strip_prefix("EXPSIG ") {
            status = "X".to_string();
            if let Some((k, s)) = body.split_once(' ') {
                key = k.trim().to_string();
                signer = s.trim().to_string();
            }
        } else if let Some(body) = rest.strip_prefix("EXPKEYSIG ") {
            status = "Y".to_string();
            if let Some((k, s)) = body.split_once(' ') {
                key = k.trim().to_string();
                signer = s.trim().to_string();
            }
        } else if let Some(body) = rest.strip_prefix("REVKEYSIG ") {
            status = "R".to_string();
            if let Some((k, s)) = body.split_once(' ') {
                key = k.trim().to_string();
                signer = s.trim().to_string();
            }
        } else if let Some(body) = rest.strip_prefix("ERRSIG ") {
            if !saw_good && !saw_bad {
                status = "E".to_string();
            }
            if let Some(k) = body.split_whitespace().next() {
                key = k.to_string();
            }
        } else if rest.starts_with("TRUST_UNDEFINED") || rest.starts_with("TRUST_NEVER") {
            saw_untrusted = true;
        }
    }

    if saw_good && (saw_bad || !output.status.success()) {
        status = "B".to_string();
    } else if saw_good && saw_untrusted {
        status = "U".to_string();
    }
    (status, signer, key)
}

/// Build and store a verified [`PushCertHookEnv`] for a push certificate.
#[doc(hidden)]
pub fn verify_and_store_push_cert(
    storage: &ClientStorage,
    hash_kind: HashKind,
    repo_path: &Path,
    cert: &LocalPushCert,
    nonce_seed: Option<&str>,
    nonce_slop: Option<u64>,
    gpg_program: Option<&str>,
) -> Result<PushCertHookEnv, String> {
    let mut raw_cert = cert.cert_body.clone();
    if !raw_cert.ends_with('\n') {
        raw_cert.push('\n');
    }
    raw_cert.push_str(&cert.signature);
    if !raw_cert.ends_with('\n') {
        raw_cert.push('\n');
    }
    let cert_oid = store_push_cert_blob(storage, hash_kind, &raw_cert)?;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (nonce_status, nonce_slop_val) = check_cert_nonce(
        nonce_seed,
        nonce_slop,
        repo_path,
        cert.advertised_nonce.as_deref(),
        cert.nonce.as_deref(),
        now_secs,
    );
    let (status, signer, key) =
        verify_push_cert_signature(&cert.cert_body, &cert.signature, gpg_program);
    Ok(PushCertHookEnv {
        cert_oid,
        signer,
        key,
        status,
        nonce: cert.nonce.clone().unwrap_or_default(),
        nonce_status,
        nonce_slop: nonce_slop_val,
    })
}

fn is_executable_hook(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Resolve the hook file for the target repository. Windows repositories may
/// ship Git-shaped extensionless hooks or platform-shell suffixed hooks;
/// extensionless scripts with `#!` shebangs are dispatched by the shared
/// Windows hook planner after selection.
fn target_hook_path(hooks_dir: &Path, hook_name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let candidates = [
            hooks_dir.join(hook_name),
            hooks_dir.join(format!("{hook_name}.ps1")),
            hooks_dir.join(format!("{hook_name}.exe")),
            hooks_dir.join(format!("{hook_name}.cmd")),
            hooks_dir.join(format!("{hook_name}.bat")),
        ];
        candidates
            .into_iter()
            .find(|candidate| is_executable_hook(candidate))
    }
    #[cfg(not(windows))]
    {
        let candidate = hooks_dir.join(hook_name);
        is_executable_hook(&candidate).then_some(candidate)
    }
}

fn hook_command(hook: &Path, args: &[String]) -> Result<Command, String> {
    #[cfg(windows)]
    {
        let plan = libra_core::utils::windows_hooks::windows_hook_command(hook, args)?;
        let mut command = Command::new(&plan.program);
        plan.configure_std_command(&mut command);
        Ok(command)
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(hook);
        command.args(args);
        Ok(command)
    }
}

#[doc(hidden)]
pub fn resolve_target_hooks_dir(
    storage_dir: &Path,
    configured_hooks_path: Option<&str>,
) -> PathBuf {
    if let Some(raw) = configured_hooks_path.filter(|s| !s.trim().is_empty()) {
        let path = libra_core::utils::util::expand_tilde(raw.trim());
        if path.is_absolute() {
            return path;
        }
        let base = if storage_dir
            .file_name()
            .is_some_and(|name| name == libra_core::utils::util::ROOT_DIR)
        {
            storage_dir.parent().unwrap_or(storage_dir)
        } else {
            storage_dir
        };
        return base.join(path);
    }
    storage_dir.join("hooks")
}

/// Run target-side `pre-receive` hook if executable. Returns `Err` if the hook
/// exits non-zero (aborting the push before any ref updates).
#[doc(hidden)]
pub fn run_pre_receive_hook(
    storage_dir: &Path,
    hooks_dir: &Path,
    lines: &[(String, String, String)],
    cert_env: Option<&PushCertHookEnv>,
) -> Result<(), String> {
    let Some(hook) = target_hook_path(hooks_dir, "pre-receive") else {
        return Ok(());
    };
    let mut cmd = hook_command(&hook, &[]).map_err(|error| {
        format!(
            "failed to run pre-receive hook '{}': {error}",
            hook.display()
        )
    })?;
    cmd.current_dir(storage_dir)
        .env("GIT_DIR", storage_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = cert_env {
        env.apply_to_command(&mut cmd);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to run pre-receive hook '{}': {e}", hook.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        for (old_oid, new_oid, refname) in lines {
            let _ = writeln!(stdin, "{old_oid} {new_oid} {refname}");
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait on pre-receive hook: {e}"))?;
    forward_hook_output(&output.stdout, &output.stderr);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!(
                "pre-receive hook declined (exit {:?})",
                output.status.code()
            )
        } else {
            format!("pre-receive hook declined: {stderr}")
        };
        return Err(detail);
    }
    Ok(())
}

/// Run target-side `update` hook for one ref if executable. Returns `Err` if
/// the hook exits non-zero (declining this ref update).
#[doc(hidden)]
pub fn run_update_hook(
    storage_dir: &Path,
    hooks_dir: &Path,
    refname: &str,
    old_oid: &str,
    new_oid: &str,
    cert_env: Option<&PushCertHookEnv>,
) -> Result<(), String> {
    let Some(hook) = target_hook_path(hooks_dir, "update") else {
        return Ok(());
    };
    let hook_args = [
        refname.to_string(),
        old_oid.to_string(),
        new_oid.to_string(),
    ];
    let mut cmd = hook_command(&hook, &hook_args)
        .map_err(|error| format!("failed to run update hook '{}': {error}", hook.display()))?;
    cmd.current_dir(storage_dir)
        .env("GIT_DIR", storage_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = cert_env {
        env.apply_to_command(&mut cmd);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run update hook '{}': {e}", hook.display()))?;
    forward_hook_output(&output.stdout, &output.stderr);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("hook declined '{refname}'")
        } else {
            format!("hook declined '{refname}': {stderr}")
        };
        return Err(detail);
    }
    Ok(())
}

/// Run target-side `post-receive` hook after ref updates succeed.
#[doc(hidden)]
pub fn run_post_receive_hook(
    storage_dir: &Path,
    hooks_dir: &Path,
    lines: &[(String, String, String)],
    cert_env: Option<&PushCertHookEnv>,
) {
    if lines.is_empty() {
        return;
    }
    let Some(hook) = target_hook_path(hooks_dir, "post-receive") else {
        return;
    };
    let mut cmd = match hook_command(&hook, &[]) {
        Ok(command) => command,
        Err(error) => {
            libra_core::utils::error::emit_warning(format!(
                "failed to prepare post-receive hook '{}': {error}",
                hook.display()
            ));
            return;
        }
    };
    cmd.current_dir(storage_dir)
        .env("GIT_DIR", storage_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = cert_env {
        env.apply_to_command(&mut cmd);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            libra_core::utils::error::emit_warning(format!(
                "failed to run post-receive hook '{}': {error}",
                hook.display()
            ));
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        for (old_oid, new_oid, refname) in lines {
            if let Err(error) = writeln!(stdin, "{old_oid} {new_oid} {refname}") {
                if error.kind() == std::io::ErrorKind::BrokenPipe {
                    break;
                }
                libra_core::utils::error::emit_warning(format!(
                    "failed to feed post-receive hook '{}': {error}",
                    hook.display()
                ));
                break;
            }
        }
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => {
            libra_core::utils::error::emit_warning(format!(
                "failed to wait on post-receive hook '{}': {error}",
                hook.display()
            ));
            return;
        }
    };
    forward_hook_output(&output.stdout, &output.stderr);
    if !output.status.success() {
        let status = output
            .status
            .code()
            .map(|code| format!("exit code {code}"))
            .unwrap_or_else(|| "termination by signal".to_string());
        libra_core::utils::error::emit_warning(format!(
            "post-receive hook '{}' failed ({status})",
            hook.display()
        ));
    }
}

fn forward_hook_output(stdout: &[u8], stderr: &[u8]) {
    for stream in [stdout, stderr] {
        let text = String::from_utf8_lossy(stream);
        for line in text.lines() {
            eprintln!("remote: {line}");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReceiveConfig {
    nonce_seed: Option<String>,
    nonce_slop: Option<u64>,
    gpg_program: Option<String>,
    hooks_path: Option<String>,
    deny_current_branch: DenyCurrentBranch,
}

fn parse_receive_nonce_slop(raw: Option<String>) -> Result<Option<u64>, String> {
    match raw {
        None => Ok(None),
        Some(value) => value
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("invalid target config 'receive.certNonceSlop': '{value}'")),
    }
}

fn parse_deny_current_branch(raw: Option<String>) -> DenyCurrentBranch {
    match raw
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("warn") => DenyCurrentBranch::Warn,
        Some("ignore") => DenyCurrentBranch::Ignore,
        _ => DenyCurrentBranch::Refuse,
    }
}

async fn read_receive_config_with_store(
    cs: &dyn libra_core::storage::config_store::ConfigStore,
) -> Result<ReceiveConfig, String> {
    let nonce_seed = ConfigKv::get_var_case_insensitive_with_store(cs, "receive.", "certNonceSeed")
        .await
        .map_err(|e| format!("failed to read target config 'receive.certNonceSeed': {e}"))?
        .map(|e| e.value);
    let nonce_slop_raw =
        ConfigKv::get_var_case_insensitive_with_store(cs, "receive.", "certNonceSlop")
            .await
            .map_err(|e| format!("failed to read target config 'receive.certNonceSlop': {e}"))?
            .map(|e| e.value);
    let nonce_slop = parse_receive_nonce_slop(nonce_slop_raw)?;
    let gpg_program = ConfigKv::get_var_case_insensitive_with_store(cs, "gpg.", "program")
        .await
        .map_err(|e| format!("failed to read target config 'gpg.program': {e}"))?
        .map(|e| e.value);
    let hooks_path = ConfigKv::get_var_case_insensitive_with_store(cs, "core.", "hooksPath")
        .await
        .map_err(|e| format!("failed to read target config 'core.hooksPath': {e}"))?
        .map(|e| e.value);
    let deny_raw =
        ConfigKv::get_var_case_insensitive_with_store(cs, "receive.", "denyCurrentBranch")
            .await
            .map_err(|e| format!("failed to read target config 'receive.denyCurrentBranch': {e}"))?
            .map(|e| e.value);
    Ok(ReceiveConfig {
        nonce_seed,
        nonce_slop,
        gpg_program,
        hooks_path,
        deny_current_branch: parse_deny_current_branch(deny_raw),
    })
}

async fn read_receive_config_with_conn<C: ConnectionTrait>(
    db: &C,
) -> Result<ReceiveConfig, String> {
    let nonce_seed = ConfigKv::get_var_case_insensitive_with_conn(db, "receive.", "certNonceSeed")
        .await
        .map_err(|e| format!("failed to read target config 'receive.certNonceSeed': {e}"))?
        .map(|e| e.value);
    let nonce_slop_raw =
        ConfigKv::get_var_case_insensitive_with_conn(db, "receive.", "certNonceSlop")
            .await
            .map_err(|e| format!("failed to read target config 'receive.certNonceSlop': {e}"))?
            .map(|e| e.value);
    let nonce_slop = parse_receive_nonce_slop(nonce_slop_raw)?;
    let gpg_program = ConfigKv::get_var_case_insensitive_with_conn(db, "gpg.", "program")
        .await
        .map_err(|e| format!("failed to read target config 'gpg.program': {e}"))?
        .map(|e| e.value);
    let hooks_path = ConfigKv::get_var_case_insensitive_with_conn(db, "core.", "hooksPath")
        .await
        .map_err(|e| format!("failed to read target config 'core.hooksPath': {e}"))?
        .map(|e| e.value);
    let deny_raw =
        ConfigKv::get_var_case_insensitive_with_conn(db, "receive.", "denyCurrentBranch")
            .await
            .map_err(|e| format!("failed to read target config 'receive.denyCurrentBranch': {e}"))?
            .map(|e| e.value);
    Ok(ReceiveConfig {
        nonce_seed,
        nonce_slop,
        gpg_program,
        hooks_path,
        deny_current_branch: parse_deny_current_branch(deny_raw),
    })
}

/// Load target receive config (`receive.certNonceSeed`, `receive.certNonceSlop`,
/// `gpg.program`, `core.hooksPath`, `receive.denyCurrentBranch`) cleanly for
/// both Redb and SQLite, failing closed on storage or config read errors.
async fn read_receive_config(
    storage_dir: &Path,
    backend: libra_core::storage::StorageBackendKind,
) -> Result<ReceiveConfig, String> {
    match backend {
        libra_core::storage::StorageBackendKind::Redb => {
            let cs = libra_core::storage::runtime::open_repo_config_store_read_only(storage_dir)
                .await
                .map_err(|e| {
                    format!(
                        "failed to open target config store '{}': {e}",
                        storage_dir.display()
                    )
                })?;
            read_receive_config_with_store(&*cs).await
        }
        libra_core::storage::StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let db = libra_core::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|e| {
                    format!(
                        "failed to open target database '{}': {e}",
                        db_path.display()
                    )
                })?;
            read_receive_config_with_conn(&db).await
        }
    }
}

/// Apply a local push update to a Libra target repository at `target_path`.
/// Writes any missing objects first, then updates each ref with compare-and-swap
/// inside one transaction (all-or-nothing). No cwd switch.
#[allow(dead_code)]
pub async fn apply_local_push_to_libra(
    target_path: &Path,
    hash_kind: HashKind,
    updates: &[PushRefUpdate],
    objs: &HashSet<Entry>,
    dry_run: bool,
    force_override: bool,
) -> Result<Vec<String>, String> {
    apply_local_push_to_libra_with_cert(
        target_path,
        hash_kind,
        updates,
        objs,
        dry_run,
        force_override,
        None,
    )
    .await
}

/// Like [`apply_local_push_to_libra`], additionally verifying an optional signed
/// push certificate and running target-side `pre-receive`/`update`/`post-receive`
/// hooks with `GIT_PUSH_CERT*` environment variables.
pub async fn apply_local_push_to_libra_with_cert(
    target_path: &Path,
    hash_kind: HashKind,
    updates: &[PushRefUpdate],
    objs: &HashSet<Entry>,
    dry_run: bool,
    force_override: bool,
    push_cert: Option<&LocalPushCert>,
) -> Result<Vec<String>, String> {
    let storage_dir = try_get_storage_path(Some(target_path.to_path_buf())).map_err(|e| {
        format!(
            "failed to open target repository '{}': {e}",
            target_path.display()
        )
    })?;
    let backend = libra_core::storage::runtime::detect_repo_backend(&storage_dir).map_err(|e| {
        format!(
            "failed to detect target repository backend '{}': {e}",
            storage_dir.display()
        )
    })?;
    let recv_cfg = read_receive_config(&storage_dir, backend).await?;

    let objects_dir = storage_dir.join("objects");

    // Object store for the target (path-addressed, never the caller's cwd).
    git_internal::hash::set_hash_kind(hash_kind);
    let storage = ClientStorage::try_init_local(objects_dir).map_err(|error| error.to_string())?;
    if !dry_run {
        for entry in objs {
            storage
                .put(&entry.hash, &entry.data, entry.obj_type)
                .map_err(|e| format!("failed to write object {} to target: {e}", entry.hash))?;
        }
    }

    let cert_env = if !dry_run && let Some(cert) = push_cert {
        Some(verify_and_store_push_cert(
            &storage,
            hash_kind,
            target_path,
            cert,
            recv_cfg.nonce_seed.as_deref(),
            recv_cfg.nonce_slop,
            recv_cfg.gpg_program.as_deref(),
        )?)
    } else {
        None
    };

    let hooks_dir = resolve_target_hooks_dir(&storage_dir, recv_cfg.hooks_path.as_deref());
    let zero_oid = ObjectHash::zero_str(hash_kind).to_string();
    let hook_lines: Vec<(String, String, String)> = updates
        .iter()
        .map(|u| {
            let old = u.old_oid.clone().unwrap_or_else(|| zero_oid.clone());
            let new = match u.kind {
                PushRefUpdateKind::Update => u.new_oid.clone(),
                PushRefUpdateKind::Delete => zero_oid.clone(),
            };
            (old, new, u.remote_ref.clone())
        })
        .collect();

    if !dry_run && !hook_lines.is_empty() {
        run_pre_receive_hook(&storage_dir, &hooks_dir, &hook_lines, cert_env.as_ref())?;
        for (old_oid, new_oid, refname) in &hook_lines {
            run_update_hook(
                &storage_dir,
                &hooks_dir,
                refname,
                old_oid,
                new_oid,
                cert_env.as_ref(),
            )?;
        }
    }

    let deny = recv_cfg.deny_current_branch;

    let warnings = match backend {
        libra_core::storage::StorageBackendKind::Redb => {
            let config_store =
                libra_core::storage::runtime::open_repo_config_store_read_only(&storage_dir)
                    .await
                    .map_err(|e| {
                        format!(
                            "failed to open target config store '{}': {e}",
                            storage_dir.display()
                        )
                    })?;
            let git_store = libra_core::storage::runtime::open_git_store_read_write(&storage_dir)
                .await
                .map_err(|e| {
                    format!(
                        "failed to open target git store '{}': {e}",
                        storage_dir.display()
                    )
                })?;
            let checked_out =
                target_checked_out_branch_with_store(&*config_store, &*git_store).await?;
            let mut warnings = Vec::new();
            let mut batch_ops = Vec::with_capacity(updates.len());
            let mut batch_refs = Vec::with_capacity(updates.len());
            for update in updates {
                let (warned, op) = prepare_one_update_with_store(
                    &*config_store,
                    &*git_store,
                    update,
                    &checked_out,
                    hash_kind,
                    force_override,
                    deny,
                    dry_run,
                )
                .await?;
                if warned {
                    warnings.push("updating the current branch".to_string());
                }
                if let Some(op) = op {
                    batch_refs.push(update.remote_ref.clone());
                    batch_ops.push(op);
                }
            }
            if !dry_run && !batch_ops.is_empty() {
                let outcome = git_store
                    .update_refs_cas_batch_atomic(&batch_ops)
                    .await
                    .map_err(|e| format!("failed to apply atomic local push batch: {e}"))?;
                if let libra_core::storage::git_store::RefBatchCasOutcome::CasConflict {
                    index,
                    actual,
                } = outcome
                {
                    let failed_ref = batch_refs
                        .get(index)
                        .map(String::as_str)
                        .unwrap_or("<unknown>");
                    return Err(format!(
                        "concurrent ref modification while updating '{failed_ref}': found {actual:?}"
                    ));
                }
            }
            Ok::<Vec<String>, String>(warnings)
        }
        libra_core::storage::StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let db = libra_core::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|e| {
                    format!(
                        "failed to open target database '{}': {e}",
                        db_path.display()
                    )
                })?;
            let checked_out = target_checked_out_branch(&db).await?;
            let updates_owned = updates.to_vec();
            let checked_out_owned = checked_out.clone();
            write_transaction::<_, _, Vec<String>, String>(&db, |txn| {
                let updates = updates_owned.clone();
                let checked_out = checked_out_owned.clone();
                Box::pin(async move {
                    let mut warnings = Vec::new();
                    for update in &updates {
                        if apply_one_update(
                            txn,
                            update,
                            &checked_out,
                            hash_kind,
                            force_override,
                            deny,
                        )
                        .await?
                        {
                            // The renderer prefixes `warning: `.
                            warnings.push("updating the current branch".to_string());
                        }
                    }
                    Ok::<_, String>(warnings)
                })
            })
            .await
            .map_err(|err| match err {
                sea_orm::TransactionError::Connection(e) => {
                    format!("target DB connection error: {e}")
                }
                sea_orm::TransactionError::Transaction(e) => e,
            })
        }
    }?;

    if !dry_run && !hook_lines.is_empty() {
        run_post_receive_hook(&storage_dir, &hooks_dir, &hook_lines, cert_env.as_ref());
    }

    Ok(warnings)
}

#[allow(clippy::too_many_arguments)]
async fn prepare_one_update_with_store(
    config_store: &dyn libra_core::storage::config_store::ConfigStore,
    store: &dyn libra_core::storage::git_store::GitStore,
    update: &PushRefUpdate,
    checked_out: &Option<String>,
    hash_kind: HashKind,
    force_override: bool,
    deny: DenyCurrentBranch,
    dry_run: bool,
) -> Result<(bool, Option<libra_core::storage::git_store::RefCasBatchOp>), String> {
    let remote_ref = &update.remote_ref;
    let is_tag = remote_ref.starts_with("refs/tags/");
    let (storage_name, remote_scope) = target_branch_storage(remote_ref);

    let ref_key = if is_tag {
        libra_core::storage::git_store::RefKey::Tag {
            name: remote_ref.to_string(),
        }
    } else {
        match remote_scope {
            Some(ref remote) => libra_core::storage::git_store::RefKey::RemoteBranch {
                remote: remote.clone(),
                name: storage_name.clone(),
            },
            None => libra_core::storage::git_store::RefKey::LocalBranch {
                name: storage_name.clone(),
            },
        }
    };

    let current = if is_tag {
        match store
            .get_ref(&ref_key)
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
        {
            Some(libra_core::storage::git_store::RefTarget::Direct(oid)) => Some(oid),
            _ => None,
        }
    } else {
        Branch::find_branch_result_with_store(store, &storage_name, remote_scope.as_deref())
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
            .map(|b| b.commit.to_string())
    };

    let mut warned_checked_out = false;
    if !is_tag && checked_out.as_deref().is_some_and(|b| b == storage_name) {
        match deny {
            DenyCurrentBranch::Refuse => {
                return Err(format!(
                    "refusing to update checked-out branch '{storage_name}' (target ref \
                     {remote_ref})"
                ));
            }
            DenyCurrentBranch::Warn => warned_checked_out = true,
            DenyCurrentBranch::Ignore => {}
        }
    }

    let op = match update.kind {
        PushRefUpdateKind::Delete => {
            if let Some(expected) = update.old_oid.as_deref()
                && current.as_deref() != Some(expected)
            {
                return Err(format!(
                    "failed to delete '{remote_ref}': expected {expected} but found {current:?}"
                ));
            }
            if !dry_run && let Some(found) = current.as_deref() {
                let zero = ObjectHash::zero_str(hash_kind).to_string();
                let reflog_write = Reflog::build_reflog_write_with_store(
                    config_store,
                    &ReflogContext {
                        old_oid: found.to_string(),
                        new_oid: zero,
                        action: ReflogAction::Push,
                    },
                    &storage_name,
                )
                .await
                .map_err(|e| format!("failed to build reflog for '{remote_ref}': {e}"))?;
                Some(libra_core::storage::git_store::RefCasBatchOp {
                    key: ref_key,
                    expected: Some(libra_core::storage::git_store::RefTarget::Direct(
                        found.to_string(),
                    )),
                    new_target: None,
                    reflogs: vec![reflog_write],
                })
            } else {
                None
            }
        }
        PushRefUpdateKind::Update => {
            let is_new = current.is_none();
            if current.as_deref() != update.old_oid.as_deref() {
                return Err(format!(
                    "CAS mismatch on '{remote_ref}': expected {:?} but found {:?}",
                    update.old_oid, current
                ));
            }
            if update.forced && !force_override && !is_new {
                return Err(format!(
                    "non-fast-forward update to '{remote_ref}' requires '+' in the refspec or --force"
                ));
            }
            if !dry_run {
                let old = current
                    .clone()
                    .unwrap_or_else(|| ObjectHash::zero_str(hash_kind).to_string());
                let reflog_write = Reflog::build_reflog_write_with_store(
                    config_store,
                    &ReflogContext {
                        old_oid: old,
                        new_oid: update.new_oid.clone(),
                        action: ReflogAction::Push,
                    },
                    &storage_name,
                )
                .await
                .map_err(|e| format!("failed to build reflog for '{remote_ref}': {e}"))?;
                Some(libra_core::storage::git_store::RefCasBatchOp {
                    key: ref_key,
                    expected: update
                        .old_oid
                        .as_ref()
                        .map(|oid| libra_core::storage::git_store::RefTarget::Direct(oid.clone())),
                    new_target: Some(libra_core::storage::git_store::RefTarget::Direct(
                        update.new_oid.clone(),
                    )),
                    reflogs: vec![reflog_write],
                })
            } else {
                None
            }
        }
    };
    Ok((warned_checked_out, op))
}

async fn target_checked_out_branch_with_store(
    config_store: &dyn libra_core::storage::config_store::ConfigStore,
    git_store: &dyn libra_core::storage::git_store::GitStore,
) -> Result<Option<String>, String> {
    let bare = ConfigKv::get_with_store(config_store, "core.bare")
        .await
        .map_err(|e| format!("failed to read target core.bare: {e}"))?
        .map(|e| {
            matches!(
                e.value.to_ascii_lowercase().as_str(),
                "true" | "yes" | "on" | "1"
            )
        })
        .unwrap_or(false);
    if bare {
        return Ok(None);
    }
    let head = git_store
        .get_ref(&libra_core::storage::git_store::RefKey::LocalHead { worktree_id: None })
        .await
        .map_err(|e| format!("failed to read target HEAD: {e}"))?;
    Ok(match head {
        Some(libra_core::storage::git_store::RefTarget::Symbolic(name)) => Some(name),
        _ => None,
    })
}

/// Git's `receive.denyCurrentBranch` policy for the target repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DenyCurrentBranch {
    Refuse,
    Warn,
    Ignore,
}

async fn apply_one_update<C: ConnectionTrait>(
    txn: &C,
    update: &PushRefUpdate,
    checked_out: &Option<String>,
    hash_kind: HashKind,
    force_override: bool,
    deny: DenyCurrentBranch,
) -> Result<bool, String> {
    let remote_ref = &update.remote_ref;
    let is_tag = remote_ref.starts_with("refs/tags/");
    let (storage_name, remote_scope) = target_branch_storage(remote_ref);

    let existing_tag = if is_tag {
        reference::Entity::find()
            .filter(reference::Column::Name.eq(Some(remote_ref.clone())))
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
            .one(txn)
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
    } else {
        None
    };

    let current = if is_tag {
        existing_tag.as_ref().and_then(|row| row.commit.clone())
    } else {
        Branch::find_branch_result_with_conn(txn, &storage_name, remote_scope.as_deref())
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
            .map(|b| b.commit.to_string())
    };

    // Checked-out branch protection, following the target's policy: `warn`
    // allows the update and reports it, `ignore` allows it silently.
    let mut warned_checked_out = false;
    if !is_tag && checked_out.as_deref().is_some_and(|b| b == storage_name) {
        match deny {
            DenyCurrentBranch::Refuse => {
                return Err(format!(
                    "refusing to update checked-out branch '{storage_name}' (target ref \
                     {remote_ref})"
                ));
            }
            DenyCurrentBranch::Warn => warned_checked_out = true,
            DenyCurrentBranch::Ignore => {}
        }
    }

    match update.kind {
        PushRefUpdateKind::Delete => {
            if let Some(expected) = update.old_oid.as_deref()
                && current.as_deref() != Some(expected)
            {
                return Err(format!(
                    "failed to delete '{remote_ref}': expected {expected} but found {current:?}"
                ));
            }
            if let Some(found) = current.as_deref() {
                let zero = ObjectHash::zero_str(hash_kind).to_string();
                reflog_entry(txn, remote_ref, found, &zero, &storage_name).await?;
                if is_tag {
                    if let Some(tag_row) = existing_tag {
                        let active: reference::ActiveModel = tag_row.into();
                        active
                            .delete(txn)
                            .await
                            .map_err(|e| format!("failed to delete '{remote_ref}': {e}"))?;
                    }
                } else {
                    Branch::delete_branch_result_with_conn(txn, &storage_name, None)
                        .await
                        .map_err(|e| format!("failed to delete '{remote_ref}': {e}"))?;
                }
            }
        }
        PushRefUpdateKind::Update => {
            let is_new = current.is_none();
            if current.as_deref() != update.old_oid.as_deref() {
                return Err(format!(
                    "CAS mismatch on '{remote_ref}': expected {:?} but found {:?}",
                    update.old_oid, current
                ));
            }
            if update.forced && !force_override && !is_new {
                return Err(format!(
                    "non-fast-forward update to '{remote_ref}' requires '+' in the refspec or --force"
                ));
            }
            let old = current
                .clone()
                .unwrap_or_else(|| ObjectHash::zero_str(hash_kind).to_string());
            reflog_entry(txn, remote_ref, &old, &update.new_oid, &storage_name).await?;
            if is_tag {
                match existing_tag {
                    Some(tag_row) => {
                        let mut active: reference::ActiveModel = tag_row.into();
                        active.commit = sea_orm::Set(Some(update.new_oid.clone()));
                        active
                            .update(txn)
                            .await
                            .map_err(|e| format!("failed to update '{remote_ref}': {e}"))?;
                    }
                    None => {
                        let new_row = reference::ActiveModel {
                            name: sea_orm::Set(Some(remote_ref.clone())),
                            kind: sea_orm::Set(reference::ConfigKind::Tag),
                            commit: sea_orm::Set(Some(update.new_oid.clone())),
                            ..Default::default()
                        };
                        new_row
                            .insert(txn)
                            .await
                            .map_err(|e| format!("failed to update '{remote_ref}': {e}"))?;
                    }
                }
            } else {
                Branch::update_branch_with_conn(
                    txn,
                    &storage_name,
                    &update.new_oid,
                    remote_scope.as_deref(),
                )
                .await
                .map_err(|e| format!("failed to update '{remote_ref}': {e}"))?;
            }
        }
    }
    Ok(warned_checked_out)
}

async fn reflog_entry<C: ConnectionTrait>(
    txn: &C,
    remote_ref: &str,
    old_oid: &str,
    new_oid: &str,
    storage_name: &str,
) -> Result<(), String> {
    Reflog::insert_single_entry(
        txn,
        &ReflogContext {
            old_oid: old_oid.to_string(),
            new_oid: new_oid.to_string(),
            action: ReflogAction::Push,
        },
        storage_name,
    )
    .await
    .map_err(|e| format!("failed to record reflog for '{remote_ref}': {e}"))
}

/// Read the target's checked-out branch name (HEAD). We open the target DB by
/// path; the HEAD row carries the branch name (or a hash when detached).
async fn target_checked_out_branch(
    db: &sea_orm::DatabaseConnection,
) -> Result<Option<String>, String> {
    // A bare target has no checked-out branch to protect (Git parity).
    let bare = ConfigKv::get_with_conn(db, "core.bare")
        .await
        .map_err(|e| format!("failed to read target core.bare: {e}"))?
        .map(|e| {
            matches!(
                e.value.to_ascii_lowercase().as_str(),
                "true" | "yes" | "on" | "1"
            )
        })
        .unwrap_or(false);
    if bare {
        return Ok(None);
    }
    let head = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
        .one(db)
        .await
        .map_err(|e| format!("failed to read target HEAD: {e}"))?;
    Ok(head.and_then(|row| row.name))
}

fn target_branch_storage(remote_ref: &str) -> (String, Option<String>) {
    if let Some(branch) = remote_ref.strip_prefix("refs/heads/") {
        (branch.to_string(), None)
    } else {
        (remote_ref.to_string(), None)
    }
}

#[cfg(all(test, feature = "storage-redb"))]
mod tests {
    use git_internal::internal::object::types::ObjectType;
    use libra_core::{
        internal::{config::ConfigKv, head::Head, worktree_scope::WorktreeScope},
        storage::runtime::{
            init_redb_repository_storage, open_git_store_read_only, open_git_store_read_write,
            open_repo_config_store_read_write,
        },
        utils::path_case::effective_ignore_case_for_dir_sync,
    };

    use super::*;
    use crate::{git_protocol::ServiceType, local_client::LocalClient};

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_local_client_push_object_index_and_path_case() {
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-redb");
        let dot_libra = target_dir.join(".libra");
        let objects_dir = dot_libra.join("objects");
        std::fs::create_dir_all(&objects_dir).expect("mkdir objects");
        let _paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb target");
        assert!(!dot_libra.join("libra.db").exists());

        let repo_id = "repo-rb16b-local";
        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open config store");
        ConfigKv::set_with_store(&*config_store, "libra.repoid", repo_id, false)
            .await
            .expect("set repoid");
        ConfigKv::set_with_store(&*config_store, "core.bare", "false", false)
            .await
            .expect("set core.bare");
        ConfigKv::set_with_store(&*config_store, "core.ignorecase", "true", false)
            .await
            .expect("set core.ignorecase");
        drop(config_store);

        let git_store = open_git_store_read_write(&dot_libra)
            .await
            .expect("open git store");
        Head::update_for_scope_result_with_store(
            &*git_store,
            Head::Branch("main".to_string()),
            None,
            &WorktreeScope::Main,
        )
        .await
        .expect("set HEAD");
        drop(git_store);

        // AC4: path_case.rs reads core.ignorecase from ConfigStore on Redb.
        assert!(
            effective_ignore_case_for_dir_sync(&target_dir).expect("effective_ignore_case"),
            "core.ignorecase=true must be read from redb ConfigStore"
        );

        // AC2 + AC3: local_push.rs pushes to redb target without libra.db, and
        // ClientStorage indexes pushed objects into GitStore object_index.
        let blob_bytes = b"hello rb16b redb local push\n".to_vec();
        let blob_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &blob_bytes);
        let empty_tree_oid = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let commit_bytes = format!(
            "tree {empty_tree_oid}\nauthor Test <t@example.com> 1700000000 +0000\ncommitter Test <t@example.com> 1700000000 +0000\n\nrb16b push\n"
        )
        .into_bytes();
        let commit_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit_bytes);

        let mut objs = HashSet::new();
        objs.insert(Entry {
            hash: blob_oid,
            data: blob_bytes,
            obj_type: ObjectType::Blob,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: empty_tree_oid,
            data: Vec::new(),
            obj_type: ObjectType::Tree,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit_oid,
            data: commit_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });

        let updates = vec![PushRefUpdate {
            local_ref: "refs/heads/feature".to_string(),
            remote_ref: "refs/heads/feature".to_string(),
            old_oid: None,
            new_oid: commit_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        let warnings =
            apply_local_push_to_libra(&target_dir, HashKind::Sha1, &updates, &objs, false, false)
                .await
                .expect("local push to redb target");
        assert!(warnings.is_empty());
        ClientStorage::wait_for_background_tasks();

        // Verify object_index populated in redb GitStore!
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store");
        let indexed = ro_git
            .list_object_index_by_repo(repo_id, None)
            .await
            .expect("list object_index");
        assert!(
            indexed.iter().any(|r| r.o_id == commit_oid.to_string()),
            "pushed commit must be indexed in redb object_index: {indexed:?}"
        );
        drop(ro_git);

        // AC1: LocalClient discovers the redb repo and its refs without libra.db!
        let client = LocalClient::from_path(&target_dir).expect("LocalClient::from_path redb");
        assert!(client.is_libra_source());
        let disc = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect("discover refs from redb target");
        assert!(
            disc.refs
                .iter()
                .any(|r| r._ref == "refs/heads/feature" && r._hash == commit_oid.to_string()),
            "LocalClient must discover pushed branch on redb repo: {:?}",
            disc.refs
        );
        assert!(
            !dot_libra.join("libra.db").exists(),
            "pure redb RB-16b must never create libra.db"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn redb_local_push_tags_cas_and_atomic_batch_rollback() {
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-redb-tags");
        let dot_libra = target_dir.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let _paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb target");

        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open config store");
        ConfigKv::set_with_store(&*config_store, "libra.repoid", "repo-redb-tags", false)
            .await
            .expect("set repoid");
        ConfigKv::set_with_store(&*config_store, "core.bare", "false", false)
            .await
            .expect("set core.bare");
        drop(config_store);

        let git_store = open_git_store_read_write(&dot_libra)
            .await
            .expect("open git store");
        Head::update_for_scope_result_with_store(
            &*git_store,
            Head::Branch("main".to_string()),
            None,
            &WorktreeScope::Main,
        )
        .await
        .expect("set HEAD");
        drop(git_store);

        let empty_tree_oid = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let commit1_bytes = format!(
            "tree {empty_tree_oid}\nauthor T <t@example.com> 1700000000 +0000\ncommitter T <t@example.com> 1700000000 +0000\n\nc1\n"
        )
        .into_bytes();
        let commit1_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit1_bytes);
        let commit2_bytes = format!(
            "tree {empty_tree_oid}\nparent {commit1_oid}\nauthor T <t@example.com> 1700000001 +0000\ncommitter T <t@example.com> 1700000001 +0000\n\nc2\n"
        )
        .into_bytes();
        let commit2_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit2_bytes);
        let mut objs = HashSet::new();
        objs.insert(Entry {
            hash: empty_tree_oid,
            data: Vec::new(),
            obj_type: ObjectType::Tree,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit1_oid,
            data: commit1_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit2_oid,
            data: commit2_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });

        // 1. Create tag `refs/tags/v1` and verify it is stored as `RefKey::Tag` (NOT `LocalBranch`) with reflog.
        let create_updates = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: None,
            new_oid: commit1_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_updates,
            &objs,
            false,
            false,
        )
        .await
        .expect("create tag on redb target");
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store");
        assert_eq!(
            ro_git
                .get_ref(&libra_core::storage::git_store::RefKey::Tag {
                    name: "refs/tags/v1".to_string(),
                })
                .await
                .expect("read tag ref"),
            Some(libra_core::storage::git_store::RefTarget::Direct(
                commit1_oid.to_string()
            ))
        );
        assert!(
            ro_git
                .list_refs(None)
                .await
                .expect("list redb refs")
                .iter()
                .all(|rec| !matches!(
                    rec.key,
                    libra_core::storage::git_store::RefKey::LocalBranch { .. }
                )),
            "tag must not be stored as LocalBranch"
        );
        assert_eq!(
            ro_git
                .list_reflog("refs/tags/v1", None, None)
                .await
                .expect("tag reflog")
                .len(),
            1
        );
        drop(ro_git);

        // 2. Creating with `old_oid: None` when tag already exists must fail CAS.
        let create_again_err = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_updates,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("old_oid=None must fail CAS when tag exists");
        assert!(
            create_again_err.contains("CAS mismatch"),
            "{create_again_err}"
        );

        // 3. Atomic multi-ref batch rollback: valid new tag `refs/tags/v_rolled_back`
        //    paired with a failing stale-CAS update on `refs/tags/v1` must leave
        //    ZERO mutations on Redb!
        let bad_batch = vec![
            PushRefUpdate {
                local_ref: "refs/tags/v_rolled_back".to_string(),
                remote_ref: "refs/tags/v_rolled_back".to_string(),
                old_oid: None,
                new_oid: commit1_oid.to_string(),
                kind: PushRefUpdateKind::Update,
                forced: false,
            },
            PushRefUpdate {
                local_ref: "refs/tags/v1".to_string(),
                remote_ref: "refs/tags/v1".to_string(),
                old_oid: Some(commit2_oid.to_string()),
                new_oid: commit2_oid.to_string(),
                kind: PushRefUpdateKind::Update,
                forced: false,
            },
        ];
        let batch_err =
            apply_local_push_to_libra(&target_dir, HashKind::Sha1, &bad_batch, &objs, false, false)
                .await
                .expect_err("multi-ref batch with stale CAS must fail");
        assert!(batch_err.contains("CAS mismatch"), "{batch_err}");
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store after failed batch");
        assert_eq!(
            ro_git
                .get_ref(&libra_core::storage::git_store::RefKey::Tag {
                    name: "refs/tags/v_rolled_back".to_string(),
                })
                .await
                .expect("rolled back tag must not exist"),
            None
        );
        assert!(
            ro_git
                .list_reflog("refs/tags/v_rolled_back", None, None)
                .await
                .expect("rolled back tag reflog")
                .is_empty()
        );
        drop(ro_git);

        // 4. Update tag with matching `old_oid`, then delete it, then verify stale
        //    `old_oid: Some(...)` fails on BOTH Update and Delete when absent!
        let update_tag = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit1_oid.to_string()),
            new_oid: commit2_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("update tag v1");
        let delete_tag = vec![PushRefUpdate {
            local_ref: String::new(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit2_oid.to_string()),
            new_oid: ObjectHash::zero_str(HashKind::Sha1),
            kind: PushRefUpdateKind::Delete,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("delete tag v1");
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store after delete");
        assert_eq!(
            ro_git
                .get_ref(&libra_core::storage::git_store::RefKey::Tag {
                    name: "refs/tags/v1".to_string(),
                })
                .await
                .expect("deleted tag absent"),
            None
        );
        assert_eq!(
            ro_git
                .list_reflog("refs/tags/v1", None, None)
                .await
                .expect("tag reflog after create+update+delete")
                .len(),
            3
        );
        drop(ro_git);

        let stale_update_on_deleted = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Update with stale old_oid on deleted tag must fail CAS");
        assert!(
            stale_update_on_deleted.contains("CAS mismatch"),
            "{stale_update_on_deleted}"
        );

        let stale_delete_on_deleted = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Delete with stale old_oid on deleted tag must fail CAS");
        assert!(
            stale_delete_on_deleted.contains("expected"),
            "{stale_delete_on_deleted}"
        );
    }

    #[tokio::test]
    async fn redb_read_receive_config_fails_closed_on_corrupt_config_store() {
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-redb-corrupt");
        let dot_libra = target_dir.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb target");

        // 1. Genuinely absent keys resolve cleanly to default `.libra/hooks`.
        let default_cfg =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Redb)
                .await
                .expect("unset keys must succeed");
        assert_eq!(default_cfg.hooks_path, None);
        assert_eq!(default_cfg.nonce_seed, None);
        assert_eq!(default_cfg.nonce_slop, None);
        assert_eq!(default_cfg.gpg_program, None);
        assert_eq!(default_cfg.deny_current_branch, DenyCurrentBranch::Refuse);
        assert_eq!(
            resolve_target_hooks_dir(&dot_libra, default_cfg.hooks_path.as_deref()),
            dot_libra.join("hooks")
        );

        // 2. Configured keys (including lowercase `core.hookspath`) are loaded faithfully.
        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open redb config store");
        ConfigKv::set_with_store(&*config_store, "core.hookspath", "policy-hooks", false)
            .await
            .expect("set core.hookspath");
        ConfigKv::set_with_store(&*config_store, "receive.certNonceSeed", "seed-123", false)
            .await
            .expect("set receive.certNonceSeed");
        ConfigKv::set_with_store(&*config_store, "receive.certNonceSlop", "30", false)
            .await
            .expect("set receive.certNonceSlop");
        ConfigKv::set_with_store(&*config_store, "gpg.program", "/bin/mock-gpg", false)
            .await
            .expect("set gpg.program");
        ConfigKv::set_with_store(&*config_store, "receive.denyCurrentBranch", "warn", false)
            .await
            .expect("set receive.denyCurrentBranch");
        drop(config_store);

        let loaded = read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Redb)
            .await
            .expect("configured keys must load");
        assert_eq!(loaded.hooks_path.as_deref(), Some("policy-hooks"));
        assert_eq!(loaded.nonce_seed.as_deref(), Some("seed-123"));
        assert_eq!(loaded.nonce_slop, Some(30));
        assert_eq!(loaded.gpg_program.as_deref(), Some("/bin/mock-gpg"));
        assert_eq!(loaded.deny_current_branch, DenyCurrentBranch::Warn);
        assert_eq!(
            resolve_target_hooks_dir(&dot_libra, loaded.hooks_path.as_deref()),
            target_dir.join("policy-hooks")
        );

        // 3. Invalid `receive.certNonceSlop` fails closed instead of silently ignoring.
        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open redb config store");
        ConfigKv::set_with_store(&*config_store, "receive.certNonceSlop", "not-a-num", false)
            .await
            .expect("set invalid slop");
        drop(config_store);
        let bad_slop =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Redb)
                .await
                .expect_err("invalid receive.certNonceSlop must fail closed");
        assert!(bad_slop.contains("receive.certNonceSlop"), "{bad_slop}");

        // 4. Corrupting the redb store fails BOTH `read_receive_config` AND
        //    `apply_local_push_to_libra` closed instead of skipping `core.hooksPath` hooks!
        std::fs::write(&paths.git_db_path, b"corrupt-redb-database-bytes")
            .expect("corrupt redb file");
        let cfg_err =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Redb)
                .await
                .expect_err("corrupt redb config store must fail read_receive_config");
        assert!(
            cfg_err.contains("failed to open target config store")
                || cfg_err.contains("failed to read target config"),
            "{cfg_err}"
        );

        let updates = vec![PushRefUpdate {
            local_ref: "refs/heads/feature".to_string(),
            remote_ref: "refs/heads/feature".to_string(),
            old_oid: None,
            new_oid: "1111111111111111111111111111111111111111".to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        let push_err = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &updates,
            &HashSet::new(),
            false,
            false,
        )
        .await
        .expect_err("local push must fail closed when redb target config store is corrupt");
        assert!(
            push_err.contains("failed to open target config store")
                || push_err.contains("failed to read target config"),
            "{push_err}"
        );
    }
}

#[cfg(all(test, feature = "storage-sqlite"))]
mod sqlite_tests {
    use git_internal::internal::object::types::ObjectType;

    use super::*;

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn sqlite_local_push_tags_storage_kind_reflogs_and_cas_preservation() {
        let _backend =
            libra_core::utils::test::ScopedEnvVar::set("LIBRA_STORAGE_BACKEND", "sqlite");
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-sqlite-tags");
        std::fs::create_dir_all(&target_dir).expect("mkdir target");
        libra_core::utils::test::setup_with_new_libra_in(&target_dir).await;
        let db_path = target_dir.join(".libra").join("libra.db");

        let empty_tree_oid = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let commit1_bytes = format!(
            "tree {empty_tree_oid}\nauthor T <t@example.com> 1700000000 +0000\ncommitter T <t@example.com> 1700000000 +0000\n\nc1\n"
        )
        .into_bytes();
        let commit1_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit1_bytes);
        let commit2_bytes = format!(
            "tree {empty_tree_oid}\nparent {commit1_oid}\nauthor T <t@example.com> 1700000001 +0000\ncommitter T <t@example.com> 1700000001 +0000\n\nc2\n"
        )
        .into_bytes();
        let commit2_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit2_bytes);
        let mut objs = HashSet::new();
        objs.insert(Entry {
            hash: empty_tree_oid,
            data: Vec::new(),
            obj_type: ObjectType::Tree,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit1_oid,
            data: commit1_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit2_oid,
            data: commit2_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });

        // 1. Create tag `refs/tags/v1` and verify `ConfigKind::Tag` (NOT `ConfigKind::Branch`) + reflog.
        let create_tag = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: None,
            new_oid: commit1_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("create tag on sqlite target");
        let db = libra_core::internal::db::get_db_conn_instance_for_path(&db_path)
            .await
            .expect("open target sqlite db");
        let tag_row = reference::Entity::find()
            .filter(reference::Column::Name.eq(Some("refs/tags/v1".to_string())))
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
            .one(&db)
            .await
            .expect("query tag row")
            .expect("tag row must exist as ConfigKind::Tag");
        assert_eq!(
            tag_row.commit.as_deref(),
            Some(commit1_oid.to_string().as_str())
        );
        assert!(
            reference::Entity::find()
                .filter(reference::Column::Name.eq(Some("refs/tags/v1".to_string())))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
                .one(&db)
                .await
                .expect("query branch row")
                .is_none(),
            "tag must never be stored as ConfigKind::Branch"
        );
        assert_eq!(
            libra_core::internal::model::reflog::Entity::find()
                .filter(libra_core::internal::model::reflog::Column::RefName.eq("refs/tags/v1"))
                .all(&db)
                .await
                .expect("query tag reflogs")
                .len(),
            1
        );

        // 2. Duplicate create (`old_oid: None`) must fail CAS.
        let dup_err = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("old_oid=None must fail when tag exists");
        assert!(dup_err.contains("CAS mismatch"), "{dup_err}");

        // 3. Update with matching `old_oid`, then delete, then verify stale `old_oid`
        //    on absent tag fails BOTH Update and Delete!
        let update_tag = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit1_oid.to_string()),
            new_oid: commit2_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("update tag v1");
        let delete_tag = vec![PushRefUpdate {
            local_ref: String::new(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit2_oid.to_string()),
            new_oid: ObjectHash::zero_str(HashKind::Sha1),
            kind: PushRefUpdateKind::Delete,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("delete tag v1");
        assert!(
            reference::Entity::find()
                .filter(reference::Column::Name.eq(Some("refs/tags/v1".to_string())))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .one(&db)
                .await
                .expect("query deleted tag")
                .is_none()
        );
        assert_eq!(
            libra_core::internal::model::reflog::Entity::find()
                .filter(libra_core::internal::model::reflog::Column::RefName.eq("refs/tags/v1"))
                .all(&db)
                .await
                .expect("query tag reflogs after create+update+delete")
                .len(),
            3
        );

        let stale_update = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Update with stale old_oid on deleted tag must fail CAS");
        assert!(stale_update.contains("CAS mismatch"), "{stale_update}");
        let stale_delete = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Delete with stale old_oid on deleted tag must fail CAS");
        assert!(stale_delete.contains("expected"), "{stale_delete}");

        libra_core::internal::db::reset_db_conn_instance_for_path(&db_path).await;
    }

    #[tokio::test]
    async fn sqlite_read_receive_config_and_local_push_fail_closed_when_config_kv_missing_or_corrupt()
     {
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-sqlite-corrupt");
        let dot_libra = target_dir.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let db_path = dot_libra.join("libra.db");
        let db = libra_core::internal::db::create_database(db_path.to_str().expect("utf8 db path"))
            .await
            .expect("create target sqlite db");

        // 1. Genuinely absent keys resolve cleanly to default `.libra/hooks`.
        let default_cfg =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Sqlite)
                .await
                .expect("unset keys must succeed on sqlite");
        assert_eq!(default_cfg.hooks_path, None);
        assert_eq!(default_cfg.nonce_seed, None);
        assert_eq!(default_cfg.nonce_slop, None);
        assert_eq!(default_cfg.gpg_program, None);
        assert_eq!(default_cfg.deny_current_branch, DenyCurrentBranch::Refuse);
        assert_eq!(
            resolve_target_hooks_dir(&dot_libra, default_cfg.hooks_path.as_deref()),
            dot_libra.join("hooks")
        );

        // 2. Configured keys (including lowercase `core.hookspath`) are loaded faithfully.
        ConfigKv::set_with_conn(&db, "core.hookspath", "policy-hooks", false)
            .await
            .expect("set core.hookspath");
        ConfigKv::set_with_conn(&db, "receive.certNonceSeed", "seed-sqlite", false)
            .await
            .expect("set receive.certNonceSeed");
        ConfigKv::set_with_conn(&db, "receive.certNonceSlop", "45", false)
            .await
            .expect("set receive.certNonceSlop");
        ConfigKv::set_with_conn(&db, "gpg.program", "/bin/mock-gpg", false)
            .await
            .expect("set gpg.program");
        ConfigKv::set_with_conn(&db, "receive.denyCurrentBranch", "ignore", false)
            .await
            .expect("set receive.denyCurrentBranch");

        let loaded =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Sqlite)
                .await
                .expect("configured keys must load on sqlite");
        assert_eq!(loaded.hooks_path.as_deref(), Some("policy-hooks"));
        assert_eq!(loaded.nonce_seed.as_deref(), Some("seed-sqlite"));
        assert_eq!(loaded.nonce_slop, Some(45));
        assert_eq!(loaded.gpg_program.as_deref(), Some("/bin/mock-gpg"));
        assert_eq!(loaded.deny_current_branch, DenyCurrentBranch::Ignore);

        // 3. Dropping `config_kv` keeps SQLite openable, proving config query errors
        //    themselves fail closed instead of falling back to `.libra/hooks`!
        db.execute_unprepared("DROP TABLE config_kv")
            .await
            .expect("drop config_kv");
        drop(db);
        libra_core::internal::db::reset_db_conn_instance_for_path(&db_path).await;

        let query_err =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Sqlite)
                .await
                .expect_err("missing config_kv must fail read_receive_config closed");
        assert!(
            query_err.contains("failed to read target config"),
            "{query_err}"
        );

        let updates = vec![PushRefUpdate {
            local_ref: "refs/heads/feature".to_string(),
            remote_ref: "refs/heads/feature".to_string(),
            old_oid: None,
            new_oid: "2222222222222222222222222222222222222222".to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        let push_err = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &updates,
            &HashSet::new(),
            false,
            false,
        )
        .await
        .expect_err("local push must fail closed when target config_kv cannot be read");
        assert!(
            push_err.contains("failed to read target config"),
            "{push_err}"
        );

        // Target `reference` table must still have zero branches inserted!
        let db_check = libra_core::internal::db::get_db_conn_instance_for_path(&db_path)
            .await
            .expect("reopen target sqlite db");
        assert!(
            reference::Entity::find()
                .filter(reference::Column::Name.eq(Some("feature".to_string())))
                .one(&db_check)
                .await
                .expect("query feature branch")
                .is_none(),
            "failed-closed push must not update target refs"
        );
        drop(db_check);
        libra_core::internal::db::reset_db_conn_instance_for_path(&db_path).await;

        // 4. Corrupting `libra.db` with non-SQLite bytes also fails closed!
        std::fs::write(&db_path, b"not-a-valid-sqlite-database").expect("corrupt libra.db");
        let corrupt_err =
            read_receive_config(&dot_libra, libra_core::storage::StorageBackendKind::Sqlite)
                .await
                .expect_err("corrupt libra.db must fail read_receive_config closed");
        assert!(
            corrupt_err.contains("failed to open target database")
                || corrupt_err.contains("failed to read target config"),
            "{corrupt_err}"
        );
        libra_core::internal::db::reset_db_conn_instance_for_path(&db_path).await;
    }
}

#[cfg(test)]
mod receive_config_store_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use libra_core::{
        internal::db::schema::DatabaseRole,
        storage::{
            ConfigEntry, ConfigStore, LegacyConfigEntry, SchemaVersionReceipt, StorageBackendError,
            StorageBackendKind, StorageResult,
        },
    };

    use super::*;

    #[derive(Debug)]
    struct CallIndexFailingConfigStore {
        fail_on_call: usize,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ConfigStore for CallIndexFailingConfigStore {
        fn role(&self) -> DatabaseRole {
            DatabaseRole::Repository
        }

        fn backend(&self) -> StorageBackendKind {
            StorageBackendKind::Redb
        }

        async fn get(&self, _key: &str) -> StorageResult<Option<ConfigEntry>> {
            Err(StorageBackendError::io(
                "simulated get failure",
                std::io::Error::other("corrupt config store"),
            ))
        }

        async fn get_all(&self, _key: &str) -> StorageResult<Vec<ConfigEntry>> {
            Ok(Vec::new())
        }

        async fn get_by_prefix(&self, _prefix: &str) -> StorageResult<Vec<ConfigEntry>> {
            Err(StorageBackendError::io(
                "simulated prefix query failure",
                std::io::Error::other("corrupt config store"),
            ))
        }

        async fn list_all(&self) -> StorageResult<Vec<ConfigEntry>> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            if idx == self.fail_on_call {
                return Err(StorageBackendError::io(
                    "simulated list_all query failure",
                    std::io::Error::other("corrupt config store"),
                ));
            }
            Ok(Vec::new())
        }

        async fn set(&self, _key: &str, _value: &str, _encrypted: bool) -> StorageResult<()> {
            Ok(())
        }

        async fn apply_batch(
            &self,
            _ops: &[libra_core::storage::ConfigBatchOp],
        ) -> StorageResult<Vec<libra_core::storage::ConfigBatchAppliedOp>> {
            Ok(Vec::new())
        }

        async fn add(&self, _key: &str, _value: &str, _encrypted: bool) -> StorageResult<()> {
            Ok(())
        }

        async fn unset(&self, _key: &str) -> StorageResult<usize> {
            Ok(0)
        }

        async fn unset_all(&self, _key: &str) -> StorageResult<usize> {
            Ok(0)
        }

        async fn cas_plaintext_values(
            &self,
            _key: &str,
            _expected: &[String],
            _new_values: &[String],
        ) -> StorageResult<bool> {
            Ok(false)
        }

        async fn remove_section(&self, _section: &str) -> StorageResult<usize> {
            Ok(0)
        }

        async fn rename_section(
            &self,
            _old_section: &str,
            _new_section: &str,
        ) -> StorageResult<usize> {
            Ok(0)
        }

        async fn list_legacy_entries(&self) -> StorageResult<Vec<LegacyConfigEntry>> {
            Ok(Vec::new())
        }

        async fn insert_legacy_entry(&self, _entry: &LegacyConfigEntry) -> StorageResult<()> {
            Ok(())
        }

        async fn list_schema_receipts(&self) -> StorageResult<Vec<SchemaVersionReceipt>> {
            Ok(Vec::new())
        }

        async fn record_schema_receipt(
            &self,
            _receipt: &SchemaVersionReceipt,
        ) -> StorageResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn read_receive_config_with_store_propagates_prefix_read_errors() {
        for (call_idx, expected_key) in [
            (0, "receive.certNonceSeed"),
            (1, "receive.certNonceSlop"),
            (2, "gpg.program"),
            (3, "core.hooksPath"),
            (4, "receive.denyCurrentBranch"),
        ] {
            let store = CallIndexFailingConfigStore {
                fail_on_call: call_idx,
                calls: AtomicUsize::new(0),
            };
            let err = read_receive_config_with_store(&store)
                .await
                .expect_err("storage error must fail read_receive_config_with_store closed");
            assert!(
                err.contains(expected_key),
                "expected error mentioning '{expected_key}', got: {err}"
            );
        }
    }

    #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
    #[tokio::test]
    async fn read_receive_config_case_variant_precedence_matches_between_sqlite_and_redb() {
        use libra_core::storage::{
            RedbConfigStore, StorageBackendKind,
            manifest::{StorageFormatManifest, publish_storage_manifest},
        };

        for (first_key, first_val, second_key, second_val, expected_deny) in [
            (
                "receive.denycurrentbranch",
                "ignore",
                "receive.denyCurrentBranch",
                "refuse",
                DenyCurrentBranch::Refuse,
            ),
            (
                "receive.denyCurrentBranch",
                "refuse",
                "receive.denycurrentbranch",
                "ignore",
                DenyCurrentBranch::Ignore,
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");

            // SQLite repo
            let sqlite_dot = tmp.path().join("sqlite/.libra");
            std::fs::create_dir_all(sqlite_dot.join("objects")).expect("mkdir sqlite objects");
            let db_path = sqlite_dot.join("libra.db");
            let db =
                libra_core::internal::db::create_database(db_path.to_str().expect("utf8 db path"))
                    .await
                    .expect("create sqlite db");
            ConfigKv::set_with_conn(&db, first_key, first_val, false)
                .await
                .expect("sqlite set first");
            ConfigKv::set_with_conn(&db, second_key, second_val, false)
                .await
                .expect("sqlite set second");
            drop(db);
            libra_core::internal::db::reset_db_conn_instance_for_path(&db_path).await;

            // Redb repo
            let redb_dot = tmp.path().join("redb/.libra");
            std::fs::create_dir_all(redb_dot.join("objects")).expect("mkdir redb objects");
            let manifest = StorageFormatManifest::new_redb_finalized(1).expect("redb manifest");
            let (git_redb_path, _) = manifest
                .resolve_paths(&redb_dot)
                .expect("resolve redb paths");
            if let Some(parent) = git_redb_path.parent() {
                std::fs::create_dir_all(parent).expect("mkdir redb parent");
            }
            let redb_store = RedbConfigStore::create(&git_redb_path, DatabaseRole::Repository)
                .expect("create redb config store");
            redb_store
                .set(first_key, first_val, false)
                .await
                .expect("redb set first");
            redb_store
                .set(second_key, second_val, false)
                .await
                .expect("redb set second");
            drop(redb_store);
            publish_storage_manifest(&redb_dot, &manifest).expect("publish redb manifest");

            let sqlite_cfg = read_receive_config(&sqlite_dot, StorageBackendKind::Sqlite)
                .await
                .expect("read sqlite receive config");
            let redb_cfg = read_receive_config(&redb_dot, StorageBackendKind::Redb)
                .await
                .expect("read redb receive config");

            assert_eq!(
                sqlite_cfg.deny_current_branch, expected_deny,
                "sqlite should select most recently inserted case variant ({first_key} -> {second_key})"
            );
            assert_eq!(
                redb_cfg.deny_current_branch, sqlite_cfg.deny_current_branch,
                "redb and sqlite must resolve coexisting case variants identically ({first_key} -> {second_key})"
            );
            libra_core::internal::db::reset_db_conn_instance_for_path(&db_path).await;
        }
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn read_receive_config_redb_case_variant_selects_latest_row_id() {
        use libra_core::storage::{
            RedbConfigStore, StorageBackendKind,
            manifest::{StorageFormatManifest, publish_storage_manifest},
        };

        for (first_key, first_val, second_key, second_val, expected_deny) in [
            (
                "receive.denycurrentbranch",
                "ignore",
                "receive.denyCurrentBranch",
                "refuse",
                DenyCurrentBranch::Refuse,
            ),
            (
                "receive.denyCurrentBranch",
                "refuse",
                "receive.denycurrentbranch",
                "ignore",
                DenyCurrentBranch::Ignore,
            ),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let redb_dot = tmp.path().join("redb/.libra");
            std::fs::create_dir_all(redb_dot.join("objects")).expect("mkdir redb objects");
            let manifest = StorageFormatManifest::new_redb_finalized(1).expect("redb manifest");
            let (git_redb_path, _) = manifest
                .resolve_paths(&redb_dot)
                .expect("resolve redb paths");
            if let Some(parent) = git_redb_path.parent() {
                std::fs::create_dir_all(parent).expect("mkdir redb parent");
            }
            let redb_store = RedbConfigStore::create(&git_redb_path, DatabaseRole::Repository)
                .expect("create redb config store");
            redb_store
                .set(first_key, first_val, false)
                .await
                .expect("redb set first");
            redb_store
                .set(second_key, second_val, false)
                .await
                .expect("redb set second");
            drop(redb_store);
            publish_storage_manifest(&redb_dot, &manifest).expect("publish redb manifest");

            let redb_cfg = read_receive_config(&redb_dot, StorageBackendKind::Redb)
                .await
                .expect("read redb receive config");
            assert_eq!(redb_cfg.deny_current_branch, expected_deny);
        }
    }
}

#[cfg(all(test, windows))]
mod windows_hook_dispatch_tests {
    use libra_core::utils::windows_hooks::{
        parse_windows_shebang, windows_hook_command, windows_hook_command_with_resolver,
    };

    use super::*;

    #[test]
    fn target_hook_path_resolves_supported_windows_extensions() {
        for suffix in ["ps1", "exe", "cmd", "bat"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let hook = dir.path().join(format!("pre-receive.{suffix}"));
            std::fs::write(&hook, b"placeholder").expect("write hook");
            assert_eq!(target_hook_path(dir.path(), "pre-receive"), Some(hook));
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let exact = dir.path().join("pre-receive");
        std::fs::write(&exact, b"#!/bin/sh\nexit 0\n").expect("write exact hook");
        std::fs::write(dir.path().join("pre-receive.ps1"), b"exit 0").expect("write ps1 hook");
        assert_eq!(
            target_hook_path(dir.path(), "pre-receive"),
            Some(exact),
            "extensionless Git-shaped hook must keep precedence"
        );
    }

    #[test]
    fn windows_hook_command_dispatches_ps1_cmd_bat_and_strips_verbatim_prefix() {
        let ps1 = Path::new(r"\\?\C:\Temp\My Hooks\pre-commit.ps1");
        let plan = windows_hook_command(ps1, &[r"\\?\C:\Temp\msg.txt".to_string()])
            .expect("ps1 hook plan");
        assert!(
            plan.program
                .to_ascii_lowercase()
                .ends_with("powershell.exe"),
            "unexpected PowerShell program: {}",
            plan.program
        );
        assert!(plan.args.iter().any(|arg| arg == "-File"));
        assert!(
            plan.args
                .iter()
                .any(|arg| arg == r"C:\Temp\My Hooks\pre-commit.ps1")
        );
        assert!(plan.args.iter().any(|arg| arg == r"C:\Temp\msg.txt"));
        assert!(
            plan.args.iter().all(|arg| !arg.contains(r"\\?\")),
            "verbatim prefix leaked into PowerShell args: {:?}",
            plan.args
        );

        for suffix in ["cmd", "bat"] {
            let hook = format!(r"\\?\C:\Temp\My Hooks\pre-receive.{suffix}");
            let plan = windows_hook_command(Path::new(&hook), &["arg one".to_string()])
                .expect("batch hook plan");
            let program_name = Path::new(&plan.program)
                .file_name()
                .and_then(|name| name.to_str())
                .expect("cmd program name");
            assert!(
                program_name.eq_ignore_ascii_case("cmd.exe"),
                "unexpected batch host: {}",
                plan.program
            );
            assert_eq!(plan.args[0], "/V:OFF");
            assert_eq!(plan.args[1], "/S");
            assert_eq!(plan.args[2], "/C");
            let payload = &plan.args[3];
            assert!(
                !payload.contains(r"\\?\"),
                "verbatim prefix leaked into cmd payload: {payload}"
            );
            assert!(
                payload.contains(format!(r"C:\Temp\My Hooks\pre-receive.{suffix}").as_str()),
                "batch payload lost hook path: {payload}"
            );
            assert!(
                payload.contains("\"arg one\""),
                "batch payload lost argument: {payload}"
            );
        }
    }

    #[test]
    fn extensionless_shebang_dispatches_through_resolved_interpreter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hook = dir.path().join("pre-receive");
        std::fs::write(&hook, b"#!/usr/bin/env bash -e\necho ok\n").expect("write hook");
        let hook_text = hook.to_string_lossy().replace('\\', "/");

        let plan = windows_hook_command_with_resolver(&hook, &["argument".to_string()], |name| {
            (name == "bash").then(|| PathBuf::from(r"C:\fake\Git\bin\bash.exe"))
        })
        .expect("shebang hook plan");
        assert_eq!(plan.program, r"C:\fake\Git\bin\bash.exe");
        assert_eq!(
            plan.args,
            vec!["-e".to_string(), hook_text, "argument".to_string()]
        );
    }

    #[test]
    fn parse_windows_shebang_handles_direct_and_env_forms() {
        let direct = parse_windows_shebang(b"#!/bin/sh\r\nexit 0\n").expect("direct shebang");
        assert_eq!(direct.interpreter, "sh");
        assert!(direct.args.is_empty());

        let env = parse_windows_shebang(b"#!/usr/bin/env python3\n").expect("env shebang");
        assert_eq!(env.interpreter, "python3");
        assert!(env.args.is_empty());

        let split =
            parse_windows_shebang(b"#!/usr/bin/env -S FOO=bar bash -e\n").expect("env -S shebang");
        assert_eq!(split.interpreter, "bash");
        assert_eq!(split.args, vec!["-e".to_string()]);
    }
}

#[cfg(test)]
mod hooks_path_tests {
    use std::path::{Path, PathBuf};

    use super::resolve_target_hooks_dir;

    fn expected_hooks_path(storage_dir: &Path, raw: &str) -> PathBuf {
        let expanded = libra_core::utils::util::expand_tilde(raw);
        if expanded.is_absolute() {
            expanded
        } else {
            storage_dir.parent().unwrap_or(storage_dir).join(expanded)
        }
    }

    #[test]
    fn resolve_target_hooks_dir_expands_slash_and_backslash_tilde_forms() {
        let storage_dir = Path::new("worktree").join(".libra");
        assert_eq!(
            resolve_target_hooks_dir(&storage_dir, Some("~/hooks")),
            expected_hooks_path(&storage_dir, "~/hooks")
        );
        assert_eq!(
            resolve_target_hooks_dir(&storage_dir, Some("~\\hooks")),
            expected_hooks_path(&storage_dir, "~\\hooks")
        );
        assert_eq!(
            resolve_target_hooks_dir(&storage_dir, Some("policy-hooks")),
            storage_dir
                .parent()
                .unwrap_or(&storage_dir)
                .join("policy-hooks")
        );
    }
}
