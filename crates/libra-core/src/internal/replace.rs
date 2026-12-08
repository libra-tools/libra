//! Core `refs/replace/*` object substitution resolution and pinned-snapshot helpers.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use git_internal::hash::ObjectHash;

use crate::utils::util;

pub const REPLACE_REF_DIR: &str = "refs/replace";
pub const NO_REPLACE_OBJECTS_ENV: &str = "GIT_NO_REPLACE_OBJECTS";
pub const REPLACE_REF_BASE_ENV: &str = "GIT_REPLACE_REF_BASE";
const MAX_REPLACE_DEPTH: usize = 8;
const MAX_REPLACE_REF_FILE_BYTES: usize = 4096;

pub type ReplaceMap = HashMap<ObjectHash, ObjectHash>;

static EMPTY_REPLACE_MAP: std::sync::LazyLock<std::sync::Arc<ReplaceMap>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(HashMap::new()));

fn replace_map() -> std::sync::Arc<ReplaceMap> {
    if peel_suppressed() {
        return EMPTY_REPLACE_MAP.clone();
    }
    let Some(dir) = replace_dir() else {
        return EMPTY_REPLACE_MAP.clone();
    };
    let map = load_replace_map(&dir);
    if map.is_empty() {
        return EMPTY_REPLACE_MAP.clone();
    }
    std::sync::Arc::new(map)
}

tokio::task_local! {
    static PINNED_SNAPSHOT: std::sync::Arc<ReplaceMap>;
}

/// One immutable snapshot of the current replacement map.
pub fn snapshot() -> std::sync::Arc<ReplaceMap> {
    replace_map()
}

/// Run `f` with every [`resolve`] and [`effective_replace_signature`] in this
/// task answering from `map` instead of re-reading `refs/replace`.
pub fn with_pinned_snapshot_sync<R>(map: std::sync::Arc<ReplaceMap>, f: impl FnOnce() -> R) -> R {
    PINNED_SNAPSHOT.sync_scope(map, f)
}

tokio::task_local! {
    static SUPPRESS_PEEL: bool;
}

/// Run `fut` with `refs/replace` peeling suppressed on the current task.
pub async fn with_peel_suppressed<F, R>(fut: F) -> R
where
    F: std::future::Future<Output = R>,
{
    SUPPRESS_PEEL.scope(true, fut).await
}

/// Conditionally run `fut` with `refs/replace` peeling suppressed on the current task.
pub async fn with_peel_suppressed_if<F, R>(suppressed: bool, fut: F) -> R
where
    F: std::future::Future<Output = R>,
{
    if suppressed {
        SUPPRESS_PEEL.scope(true, fut).await
    } else {
        fut.await
    }
}

/// Returns `true` when replace object peeling is suppressed (via `--no-replace-objects`,
/// [`with_peel_suppressed`], or `GIT_NO_REPLACE_OBJECTS` in the environment).
pub fn is_peel_suppressed() -> bool {
    peel_suppressed()
}

fn peel_suppressed() -> bool {
    if SUPPRESS_PEEL
        .try_with(|suppressed| *suppressed)
        .unwrap_or(false)
    {
        return true;
    }
    // Git's `environment.c` / `git.c`: presence of `GIT_NO_REPLACE_OBJECTS` in
    // the environment (regardless of value, including `"0"` or `""`) disables
    // replace refs.
    std::env::var_os(NO_REPLACE_OBJECTS_ENV).is_some()
}

/// Signature of the effective replacement map.
pub fn effective_replace_signature() -> String {
    if peel_suppressed() {
        return String::new();
    }
    if let Ok(signature) = PINNED_SNAPSHOT.try_with(|map| signature_of(map)) {
        return signature;
    }
    signature_of(&replace_map())
}

/// Deterministic signature of a specific replacement snapshot.
pub fn signature_of(map: &ReplaceMap) -> String {
    if map.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<String> = map
        .iter()
        .map(|(from, to)| format!("{from}={to}"))
        .collect();
    pairs.sort();
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    for pair in &pairs {
        hasher.update(pair.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Resolve an object id through `refs/replace`, following a cycle-bounded chain.
pub fn resolve(hash: ObjectHash) -> ObjectHash {
    if peel_suppressed() {
        return hash;
    }
    if let Ok(pinned) = PINNED_SNAPSHOT.try_with(|map| map.clone()) {
        return resolve_via(&pinned, hash);
    }
    let Some(dir) = replace_dir() else {
        return hash;
    };
    let mut current = hash;
    let mut visited = HashSet::new();
    visited.insert(current);
    for _ in 0..MAX_REPLACE_DEPTH {
        match read_one_replace_ref(&dir, &current) {
            Some(next) if visited.insert(next) => current = next,
            _ => break,
        }
    }
    current
}

fn resolve_via(map: &ReplaceMap, hash: ObjectHash) -> ObjectHash {
    if map.is_empty() {
        return hash;
    }
    let mut current = hash;
    let mut visited = HashSet::new();
    visited.insert(current);
    for _ in 0..MAX_REPLACE_DEPTH {
        match map.get(&current) {
            Some(&next) if visited.insert(next) => current = next,
            _ => break,
        }
    }
    current
}

fn read_replace_file_bounded(path: &Path) -> Option<String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path).ok()?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return None;
        }
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_REPLACE_REF_FILE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((MAX_REPLACE_REF_FILE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_REPLACE_REF_FILE_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn read_one_replace_ref(dir: &Path, hash: &ObjectHash) -> Option<ObjectHash> {
    let content = read_replace_file_bounded(&dir.join(hash.to_string()))?;
    crate::internal::object_format::parse_repo_oid(content.trim()).ok()
}

/// Returns `true` when `hash` has an active replacement entry in the effective
/// replace namespace (honoring `GIT_REPLACE_REF_BASE`, `--no-replace-objects`,
/// `GIT_NO_REPLACE_OBJECTS`, and any pinned replace snapshot).
pub fn has_replace_ref(hash: &ObjectHash) -> bool {
    if peel_suppressed() {
        return false;
    }
    if let Ok(pinned) = PINNED_SNAPSHOT.try_with(|map| map.contains_key(hash)) {
        return pinned;
    }
    let Some(dir) = replace_dir() else {
        return false;
    };
    read_one_replace_ref(&dir, hash).is_some()
}

/// Scan a loose replace directory (e.g. `.libra/refs/replace/`) into a map,
/// refusing symlinked directories/entries and oversized files fail-closed.
pub fn load_replace_map(dir: &Path) -> HashMap<ObjectHash, ObjectHash> {
    let mut map = HashMap::new();
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return map;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return map;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return map;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(src) = crate::internal::object_format::parse_repo_oid(name) else {
            continue;
        };
        let Some(content) = read_replace_file_bounded(&entry.path()) else {
            continue;
        };
        let Ok(dst) = crate::internal::object_format::parse_repo_oid(content.trim()) else {
            continue;
        };
        map.insert(src, dst);
    }
    map
}

/// Parse and sanitize `GIT_REPLACE_REF_BASE`, returning the normalized relative
/// ref directory without trailing slashes (e.g. `"refs/replace"` or `"refs/my/sub"`).
///
/// - When `GIT_REPLACE_REF_BASE` is unset or empty, returns `Ok("refs/replace")`.
/// - Requires a `refs/<namespace>` prefix and rejects absolute paths,
///   backslashes, NUL/control bytes, empty/`.`/`..` segments, and invalid Git
///   refname components fail-closed.
pub fn resolve_replace_ref_base() -> Result<String, String> {
    let raw = match std::env::var(REPLACE_REF_BASE_ENV) {
        Ok(value) if !value.is_empty() => value,
        Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(REPLACE_REF_DIR.to_string()),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!("{REPLACE_REF_BASE_ENV} is not valid UTF-8"));
        }
    };
    sanitize_replace_ref_base(&raw)
}

/// Canonical validated replace ref directory (without trailing slash, e.g.
/// `"refs/replace"` or `"refs/replace2"`), honoring `GIT_REPLACE_REF_BASE`.
pub fn effective_replace_ref_dir() -> Result<String, String> {
    resolve_replace_ref_base()
}

/// Canonical validated replace ref base prefix (with trailing slash, e.g.
/// `"refs/replace/"` or `"refs/replace2/"`), honoring `GIT_REPLACE_REF_BASE`.
pub fn effective_replace_ref_base() -> Result<String, String> {
    effective_replace_ref_dir().map(|dir| format!("{dir}/"))
}

/// Sanitize a raw `GIT_REPLACE_REF_BASE` string into a safe relative ref path
/// (without trailing slashes).
pub fn sanitize_replace_ref_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with("refs/") {
        return Err(format!("invalid {REPLACE_REF_BASE_ENV}: '{raw}'"));
    }
    if trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid {REPLACE_REF_BASE_ENV}: '{raw}'"));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!("invalid {REPLACE_REF_BASE_ENV}: '{raw}'"));
        }
    }
    let probe = format!("{trimmed}/0000000000000000000000000000000000000000");
    if !util::is_valid_refname(&probe) {
        return Err(format!("'{probe}' is not a valid ref name"));
    }
    Ok(trimmed.to_string())
}

/// Active replace ref prefix with trailing slash (e.g. `"refs/replace/"`), or
/// `None` if `GIT_REPLACE_REF_BASE` is invalid.
pub fn replace_ref_prefix() -> Option<String> {
    effective_replace_ref_base().ok()
}

/// Join a validated relative ref base onto `storage_root` component-by-component.
pub fn join_replace_base(storage_root: &Path, sanitized_base: &str) -> PathBuf {
    let mut dir = storage_root.to_path_buf();
    for segment in sanitized_base.split('/') {
        dir.push(segment);
    }
    dir
}

/// Verify no existing path segment along `<storage_root>/<sanitized_base>` is
/// a symlink or non-directory, failing closed on traversal attacks.
fn check_no_symlink_segments(storage_root: &Path, sanitized_base: &str) -> Option<PathBuf> {
    let mut cur = storage_root.to_path_buf();
    for segment in sanitized_base.split('/') {
        cur.push(segment);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return None,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(cur)
}

/// Resolve the repository's active replace ref directory (honoring `GIT_REPLACE_REF_BASE`).
pub fn replace_dir() -> Option<PathBuf> {
    let base = effective_replace_ref_dir().ok()?;
    let storage =
        if let Some(pinned) = crate::internal::worktree_scope::WorktreeScope::request_scope() {
            pinned.storage
        } else {
            util::try_get_storage_path(None).ok()?
        };
    check_no_symlink_segments(&storage, &base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_replace_ref_base_accepts_valid_and_rejects_escapes() {
        assert_eq!(
            sanitize_replace_ref_base("refs/replace/"),
            Ok("refs/replace".to_string())
        );
        assert_eq!(
            sanitize_replace_ref_base("refs/replace2/"),
            Ok("refs/replace2".to_string())
        );
        assert_eq!(
            sanitize_replace_ref_base("refs/custom/sub///"),
            Ok("refs/custom/sub".to_string())
        );
        assert_eq!(
            sanitize_replace_ref_base("refs/my-replace"),
            Ok("refs/my-replace".to_string())
        );
        assert!(sanitize_replace_ref_base("refs").is_err());
        assert!(sanitize_replace_ref_base("refs/").is_err());
        assert!(sanitize_replace_ref_base("custom-replace").is_err());
        assert!(sanitize_replace_ref_base("foo/bar").is_err());
        assert!(sanitize_replace_ref_base("").is_err());
        assert!(sanitize_replace_ref_base("/etc/passwd").is_err());
        assert!(sanitize_replace_ref_base("../escape/").is_err());
        assert!(sanitize_replace_ref_base("refs/../escape").is_err());
        assert!(sanitize_replace_ref_base("refs/./replace").is_err());
        assert!(sanitize_replace_ref_base("refs//replace").is_err());
        assert!(sanitize_replace_ref_base("refs\\replace").is_err());
        assert!(sanitize_replace_ref_base("refs/bad space").is_err());
        assert!(sanitize_replace_ref_base("refs/bad\0nul").is_err());
        assert!(sanitize_replace_ref_base("refs/bad\nctrl").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_and_load_replace_reject_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let replace_dir = tmp.path().join("refs").join("replace");
        fs::create_dir_all(&replace_dir).expect("mkdir");
        let src = crate::internal::object_format::parse_repo_oid(&"aa".repeat(20)).expect("src");
        let dst = crate::internal::object_format::parse_repo_oid(&"bb".repeat(20)).expect("dst");
        let outside = tmp.path().join("outside");
        fs::write(&outside, format!("{dst}\n")).expect("outside");
        std::os::unix::fs::symlink(&outside, replace_dir.join(src.to_string())).expect("symlink");

        assert_eq!(read_one_replace_ref(&replace_dir, &src), None);
        assert!(load_replace_map(&replace_dir).is_empty());

        let symlinked_dir = tmp.path().join("refs").join("replace-sym");
        std::os::unix::fs::symlink(&replace_dir, &symlinked_dir).expect("dir symlink");
        assert!(check_no_symlink_segments(tmp.path(), "refs/replace-sym").is_none());
        assert!(load_replace_map(&symlinked_dir).is_empty());
    }

    #[tokio::test]
    async fn with_peel_suppressed_if_scopes_correctly() {
        assert!(!with_peel_suppressed_if(false, async { is_peel_suppressed() }).await);
        assert!(with_peel_suppressed_if(true, async { is_peel_suppressed() }).await);
        assert!(with_peel_suppressed(async { is_peel_suppressed() }).await);
    }
}
