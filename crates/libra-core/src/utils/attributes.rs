//! Shared Git/Libra attributes source resolution and matching.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};
use once_cell::sync::Lazy;

use crate::utils::util;

const LIBRA_ATTRIBUTES_FILE: &str = ".libra_attributes";
const GIT_ATTRIBUTES_FILE: &str = ".gitattributes";
const CORE_ATTRIBUTES_FILE_KEY: &str = "core.attributesFile";
const GIT_ATTR_SOURCE_ENV: &str = "GIT_ATTR_SOURCE";
const BENEATH_ATTRIBUTE_CACHE_CAP: usize = 512;
/// Maximum byte size accepted for a single attributes file (4 MiB), bounding
/// memory and preventing unbounded reads from adversarial or special files.
const MAX_ATTRIBUTE_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum compiled rules accepted from a single attributes file.
const MAX_ATTRIBUTE_RULES_PER_FILE: usize = 65_536;
/// Maximum tag-peeling hops when resolving `--attr-source` / `GIT_ATTR_SOURCE`.
const MAX_ATTR_TAG_PEEL_DEPTH: usize = 16;
/// Maximum tree nesting depth when resolving `.gitattributes` blobs from a tree.
const MAX_ATTR_TREE_DEPTH: usize = 256;

#[derive(Debug, Clone)]
struct CachedAttrSourceTree {
    spec: String,
    storage_path: Option<PathBuf>,
    tree_oid: git_internal::hash::ObjectHash,
}

static CLI_ATTR_SOURCE: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));
static RESOLVED_ATTR_SOURCE_TREE: Lazy<Mutex<Option<CachedAttrSourceTree>>> =
    Lazy::new(|| Mutex::new(None));

/// Set (or clear) the process-wide CLI `--attr-source=<tree-ish>` override.
/// Takes precedence over the `GIT_ATTR_SOURCE` environment variable.
pub fn set_cli_attr_source(source: Option<String>) {
    match CLI_ATTR_SOURCE.lock() {
        Ok(mut slot) => *slot = source,
        Err(poisoned) => *poisoned.into_inner() = source,
    }
    clear_cached_attr_source_tree();
}

/// Clear any cached resolved `--attr-source` / `GIT_ATTR_SOURCE` tree OID.
pub fn clear_cached_attr_source_tree() {
    match RESOLVED_ATTR_SOURCE_TREE.lock() {
        Ok(mut slot) => *slot = None,
        Err(poisoned) => *poisoned.into_inner() = None,
    }
}

/// Return the effective attribute source tree-ish specifier, prioritizing the
/// CLI `--attr-source=<tree-ish>` override over `GIT_ATTR_SOURCE`. Preserves
/// an explicit empty value (`Some("")`) so callers fail closed matching Git.
pub fn effective_attr_source() -> Option<String> {
    let cli = match CLI_ATTR_SOURCE.lock() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    cli.or_else(|| std::env::var(GIT_ATTR_SOURCE_ENV).ok())
}

/// Peel `oid` (tree, commit, or annotated tag chain) to a tree OID using the
/// current repository's object store, failing closed on blobs/missing objects.
fn peel_oid_to_tree(
    oid: git_internal::hash::ObjectHash,
) -> Result<git_internal::hash::ObjectHash, String> {
    use git_internal::internal::object::{
        ObjectTrait, commit::Commit, tag::Tag, types::ObjectType,
    };

    const BAD_SOURCE: &str = "bad --attr-source or GIT_ATTR_SOURCE";
    let storage = util::objects_storage().map_err(|_| BAD_SOURCE.to_string())?;
    let mut current = oid;
    for _ in 0..MAX_ATTR_TAG_PEEL_DEPTH {
        let obj_type = storage
            .get_object_type_bounded(&current)
            .map_err(|_| BAD_SOURCE.to_string())?;
        match obj_type {
            ObjectType::Tree => return Ok(current),
            ObjectType::Commit => {
                let bytes = storage
                    .get_with_limit(&current, MAX_ATTRIBUTE_FILE_BYTES as u64)
                    .map_err(|_| BAD_SOURCE.to_string())?;
                let commit =
                    Commit::from_bytes(&bytes, current).map_err(|_| BAD_SOURCE.to_string())?;
                return Ok(commit.tree_id);
            }
            ObjectType::Tag => {
                let bytes = storage
                    .get_with_limit(&current, MAX_ATTRIBUTE_FILE_BYTES as u64)
                    .map_err(|_| BAD_SOURCE.to_string())?;
                let tag = Tag::from_bytes(&bytes, current).map_err(|_| BAD_SOURCE.to_string())?;
                current = tag.object_hash;
            }
            _ => return Err(BAD_SOURCE.to_string()),
        }
    }
    Err(BAD_SOURCE.to_string())
}

/// Resolve a `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE` specifier to a
/// tree `ObjectHash`, failing closed with Git's `"bad --attr-source or
/// GIT_ATTR_SOURCE"` diagnostic on empty, unknown, or non-tree-ish values.
pub async fn resolve_attr_source_tree(
    spec: &str,
) -> Result<git_internal::hash::ObjectHash, String> {
    const BAD_SOURCE: &str = "bad --attr-source or GIT_ATTR_SOURCE";
    if spec.is_empty() {
        return Err(BAD_SOURCE.to_string());
    }
    let resolved = util::resolve_object_spec_typed(spec)
        .await
        .map_err(|_| BAD_SOURCE.to_string())?;
    peel_oid_to_tree(resolved)
}

/// Resolve and cache the active `--attr-source` / `GIT_ATTR_SOURCE` tree OID
/// for subsequent synchronous attribute queries in this invocation.
/// Returns `Ok(None)` when neither `--attr-source` nor `GIT_ATTR_SOURCE` is
/// set, and `Err("bad --attr-source or GIT_ATTR_SOURCE")` when set to an
/// invalid or non-tree-ish value.
pub async fn resolve_and_cache_effective_attr_source()
-> Result<Option<git_internal::hash::ObjectHash>, String> {
    let Some(spec) = effective_attr_source() else {
        clear_cached_attr_source_tree();
        return Ok(None);
    };
    let tree_oid = resolve_attr_source_tree(&spec).await?;
    let storage_path = util::try_get_storage_path(None).ok();
    let entry = CachedAttrSourceTree {
        spec,
        storage_path,
        tree_oid,
    };
    match RESOLVED_ATTR_SOURCE_TREE.lock() {
        Ok(mut slot) => *slot = Some(entry),
        Err(poisoned) => *poisoned.into_inner() = Some(entry),
    }
    Ok(Some(tree_oid))
}

pub fn effective_attr_source_tree_sync() -> Option<git_internal::hash::ObjectHash> {
    let spec = effective_attr_source()?;
    if spec.is_empty() {
        return None;
    }
    let storage_path = util::try_get_storage_path(None).ok();
    {
        let cache = match RESOLVED_ATTR_SOURCE_TREE.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(entry) = cache.as_ref()
            && entry.spec == spec
            && entry.storage_path == storage_path
        {
            return Some(entry.tree_oid);
        }
    }
    // Fast synchronous path for full hex OIDs (commits, trees, annotated tags).
    if let Ok(oid) = crate::internal::object_format::parse_repo_oid(&spec)
        && let Ok(tree_oid) = peel_oid_to_tree(oid)
    {
        let entry = CachedAttrSourceTree {
            spec,
            storage_path,
            tree_oid,
        };
        match RESOLVED_ATTR_SOURCE_TREE.lock() {
            Ok(mut slot) => *slot = Some(entry),
            Err(poisoned) => *poisoned.into_inner() = Some(entry),
        }
        return Some(tree_oid);
    }
    // Fallback for ref/expression specs invoked on a multi-thread runtime
    // without an explicit async preflight (e.g. `check-attr` under
    // `GIT_ATTR_SOURCE=<ref>`).
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    {
        let spec_owned = spec.clone();
        if let Ok(tree_oid) =
            tokio::task::block_in_place(|| handle.block_on(resolve_attr_source_tree(&spec_owned)))
        {
            let entry = CachedAttrSourceTree {
                spec,
                storage_path,
                tree_oid,
            };
            match RESOLVED_ATTR_SOURCE_TREE.lock() {
                Ok(mut slot) => *slot = Some(entry),
                Err(poisoned) => *poisoned.into_inner() = Some(entry),
            }
            return Some(tree_oid);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeState {
    Set,
    Value(String),
    Unset,
    Unspecified,
}

impl AttributeState {
    pub fn check_attr_value(&self) -> Option<String> {
        match self {
            Self::Set => Some("set".to_string()),
            Self::Value(value) => Some(value.clone()),
            Self::Unset => Some("unset".to_string()),
            Self::Unspecified => None,
        }
    }
}

#[derive(Debug, Clone)]
struct AttributeAssignment {
    name: String,
    state: AttributeState,
}

struct AttributeRule {
    matcher: Gitignore,
    assignments: Vec<AttributeAssignment>,
    /// Base directory used to compile `matcher`, kept so mixed-case/verbatim
    /// paths can be rebased before `Gitignore::strip`.
    base: PathBuf,
    /// Whether this rule's globs were compiled case-insensitively.
    case_insensitive: bool,
    /// `[attr]<name> ...` definitions never match paths; they register a macro.
    macro_def: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AttributeCacheKey {
    source: PathBuf,
    base: PathBuf,
    case_insensitive: bool,
}

struct CachedAttributes {
    len: u64,
    modified: SystemTime,
    rules: Arc<Vec<AttributeRule>>,
}

struct AttributeSource {
    path: PathBuf,
    base: PathBuf,
}

static ATTRIBUTES_CACHE: Lazy<Mutex<HashMap<AttributeCacheKey, CachedAttributes>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Identity of the descriptor-backed root used by beneath attribute reads.
/// The path is part of the key because callers may deliberately retain a
/// pinned descriptor after its original pathname has been replaced; the
/// lexical matcher must not reuse rules compiled against a different base.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BeneathRootIdentity {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume: u32,
    #[cfg(windows)]
    index: u64,
    #[cfg(not(any(unix, windows)))]
    length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BeneathSourceKey {
    source: PathBuf,
    base: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BeneathSourceFingerprint {
    len: u64,
    mode: u32,
    ctime_sec: i64,
    ctime_nsec: i64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl From<&crate::utils::beneath::RawLstat> for BeneathSourceFingerprint {
    fn from(stat: &crate::utils::beneath::RawLstat) -> Self {
        Self {
            len: stat.len,
            mode: stat.mode,
            ctime_sec: stat.ctime_sec,
            ctime_nsec: stat.ctime_nsec,
            mtime_sec: stat.mtime_sec,
            mtime_nsec: stat.mtime_nsec,
        }
    }
}

struct BeneathCachedSource {
    fingerprint: BeneathSourceFingerprint,
    rules: Arc<Vec<AttributeRule>>,
}

struct BeneathAttributeCache {
    root: BeneathRootIdentity,
    session: Option<u64>,
    case_insensitive: bool,
    sources: HashMap<BeneathSourceKey, BeneathCachedSource>,
    missing_sources: HashSet<BeneathSourceKey>,
    #[cfg(test)]
    parse_count: usize,
    #[cfg(test)]
    probe_count: usize,
}

impl BeneathAttributeCache {
    fn new(root: BeneathRootIdentity, session: Option<u64>, case_insensitive: bool) -> Self {
        Self {
            root,
            session,
            case_insensitive,
            sources: HashMap::new(),
            missing_sources: HashSet::new(),
            #[cfg(test)]
            parse_count: 0,
            #[cfg(test)]
            probe_count: 0,
        }
    }

    fn regular_source_rules(
        &mut self,
        root: &fs::File,
        source: &Path,
        base: &Path,
        fingerprint: BeneathSourceFingerprint,
    ) -> io::Result<Arc<Vec<AttributeRule>>> {
        let key = BeneathSourceKey {
            source: source.to_path_buf(),
            base: base.to_path_buf(),
        };
        if let Some(cached) = self.sources.get(&key)
            && cached.fingerprint == fingerprint
        {
            return Ok(Arc::clone(&cached.rules));
        }

        let (contents, descriptor_fingerprint) =
            read_regular_beneath_attribute_source(root, source)?;
        let contents = String::from_utf8_lossy(&contents);
        let rules = Arc::new(parse_attribute_contents(
            &contents,
            base,
            self.case_insensitive,
        ));
        #[cfg(test)]
        {
            self.parse_count += 1;
        }
        if self.sources.len() + self.missing_sources.len() < BENEATH_ATTRIBUTE_CACHE_CAP {
            self.sources.insert(
                key,
                BeneathCachedSource {
                    fingerprint: descriptor_fingerprint,
                    rules: Arc::clone(&rules),
                },
            );
        }
        Ok(rules)
    }

    fn remember_missing_source(&mut self, key: BeneathSourceKey) {
        if self.sources.len() + self.missing_sources.len() < BENEATH_ATTRIBUTE_CACHE_CAP {
            self.missing_sources.insert(key);
        }
    }
}

thread_local! {
    /// Attribute rules are reused only while the pinned root identity and
    /// lexical base remain the same. Positive sources are lstat'ed before a
    /// hit, so an in-place edit or replacement invalidates parsed rules;
    /// negative sources are reused only for one explicit invocation nonce.
    static BENEATH_ATTRIBUTE_CACHE: RefCell<Option<BeneathAttributeCache>> =
        const { RefCell::new(None) };
}

fn is_absent_beneath_attribute_source(error: &io::Error) -> bool {
    let absent = matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    );
    #[cfg(unix)]
    {
        absent || error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        absent
    }
}

fn beneath_root_identity(root_path: &Path, root: &fs::File) -> io::Result<BeneathRootIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = root.metadata()?;
        Ok(BeneathRootIdentity {
            path: root_path.to_path_buf(),
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        // `std::os::windows::fs::MetadataExt::{volume_serial_number,
        // file_index}` are nightly-only (`windows_by_handle`, rust#63010), so
        // the stable release build asks the Win32 API directly for the same
        // (volume, file index) identity pair.
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
        };

        // SAFETY: the handle is owned by `root` and stays open across the
        // call; the info struct is plain output memory zeroed beforehand.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(root.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(io::Error::other(format!(
                "cannot identify pinned worktree root: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(BeneathRootIdentity {
            path: root_path.to_path_buf(),
            volume: info.dwVolumeSerialNumber,
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let metadata = root.metadata()?;
        Ok(BeneathRootIdentity {
            path: root_path.to_path_buf(),
            length: metadata.len(),
        })
    }
}

/// Built-in `binary` macro: `[attr]binary -diff -merge -text`.
fn builtin_binary_macro() -> Vec<AttributeAssignment> {
    ["diff", "merge", "text"]
        .into_iter()
        .map(|name| AttributeAssignment {
            name: name.to_string(),
            state: AttributeState::Unset,
        })
        .collect()
}

/// Apply assignments in order with first-set-wins semantics; a `Set` on a known
/// macro name expands its body immediately (explicit worklist, so 3000-level
/// chains cannot overflow the call stack). `!attr` records Unspecified so lower
/// priorities are blocked.
fn apply_assignments(
    assignments: &[AttributeAssignment],
    macros: &std::collections::HashMap<String, Vec<AttributeAssignment>>,
    decided: &mut BTreeMap<String, AttributeState>,
) {
    let mut pending: Vec<Vec<AttributeAssignment>> = vec![assignments.to_vec()];
    while let Some(items) = pending.pop() {
        let mut iter = items.into_iter();
        while let Some(assignment) = iter.next() {
            if decided.contains_key(&assignment.name) {
                continue;
            }
            let expands = matches!(assignment.state, AttributeState::Set)
                && macros.contains_key(&assignment.name);
            decided.insert(assignment.name.clone(), assignment.state.clone());
            if expands {
                let Some(body) = macros.get(&assignment.name) else {
                    continue;
                };
                let rest: Vec<AttributeAssignment> = iter.collect();
                pending.push(rest);
                pending.push(body.clone());
                break;
            }
        }
    }
}

/// `(source path, base directory, compiled rules)` in match-precedence order.
type RuleSet = (PathBuf, PathBuf, Arc<Vec<AttributeRule>>);

/// Evaluate already-compiled rule sets (worktree files, or index/tree contents
/// for `check-attr --cached`/`--source`), lowest precedence first.
fn evaluate_rule_sets(
    rule_sets: &[RuleSet],
    workdir: &Path,
    absolute: &Path,
) -> Vec<(String, AttributeState)> {
    let mut macros = std::collections::HashMap::new();
    macros.insert("binary".to_string(), builtin_binary_macro());
    for (path, base, rules) in rule_sets.iter().rev() {
        // Macros only come from root-level and global/info files.
        let is_info = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some("info");
        if base != workdir && !is_info {
            continue;
        }
        for rule in rules.iter().rev() {
            if let Some(name) = &rule.macro_def {
                macros
                    .entry(name.clone())
                    .or_insert_with(|| rule.assignments.clone());
            }
        }
    }

    // Registration order follows Git's attribute FILE READ order, which differs
    // from the match-priority stack: global, root files, info/attributes, then
    // subdirectories shallow-to-deep. Built-ins are pre-registered.
    let mut order: Vec<String> = ["binary", "diff", "merge", "text"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut registered: std::collections::HashSet<String> = order.iter().cloned().collect();
    let mut register = |name: &str| {
        if registered.insert(name.to_string()) {
            order.push(name.to_string());
        }
    };
    let classify = |path: &Path, base: &Path| -> u8 {
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let parent = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str());
        if file == "attributes" && parent == Some("info") {
            2 // info/attributes registers after the root files
        } else if file == GIT_ATTRIBUTES_FILE || file == LIBRA_ATTRIBUTES_FILE {
            if base == workdir { 1 } else { 3 }
        } else {
            0 // global / configured file
        }
    };
    let mut registration: Vec<&RuleSet> = rule_sets.iter().collect();
    registration.sort_by_key(|(path, base, _)| classify(path, base));
    for (_, _, rules) in &registration {
        for rule in rules.iter() {
            if let Some(name) = &rule.macro_def {
                register(name);
            }
            for assignment in &rule.assignments {
                register(&assignment.name);
            }
        }
    }

    let mut decided = BTreeMap::new();
    for (_, _, rules) in rule_sets.iter().rev() {
        for rule in rules.iter().rev() {
            if !attribute_rule_matches(rule, absolute) {
                continue;
            }
            apply_assignments(&rule.assignments, &macros, &mut decided);
        }
    }
    decided.retain(|_, state| !matches!(state, AttributeState::Unspecified));

    let mut ordered: Vec<(String, AttributeState)> = order
        .into_iter()
        .filter_map(|name| decided.get(&name).map(|state| (name, state.clone())))
        .collect();
    // Any decided attribute that never appeared in a rule (defensive) keeps its
    // discovery order at the end.
    for (name, state) in decided {
        if !ordered.iter().any(|(existing, _)| existing == &name) {
            ordered.push((name, state));
        }
    }
    ordered
}

pub fn attribute_state_for_path(attr: &str, path: &Path) -> Option<AttributeState> {
    all_attribute_states_for_path(path)
        .into_iter()
        .find(|(name, _)| name == attr)
        .map(|(_, state)| state)
}

/// Where `check-attr` reads its `.gitattributes`/`.libraattributes` sources
/// from (issues/481 MX-11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributeSourceKind<'a> {
    /// The working tree (the default).
    Worktree,
    /// The index, as staged right now (`check-attr --cached`).
    Index,
    /// One tree object (`check-attr --source=<tree>`).
    Tree(&'a git_internal::hash::ObjectHash),
}

/// Collect repository `<local-git-dir>/info/attributes` paths covering normal
/// worktrees, linked worktrees (W0 §C.4.1.1: strictly worktree-local, never
/// inheriting main's common storage), dual-layout trees, `--git-dir`/`GIT_DIR`
/// overrides, and bare repositories (deduplicated).
pub fn repo_info_attributes_paths(workdir: Option<&Path>) -> Vec<PathBuf> {
    if let Some(git_dir) = util::global_git_dir_override() {
        return vec![git_dir.join("info").join("attributes")];
    }
    if let Some(dir) = workdir {
        let mut paths = util::worktree_info_file_paths(dir, "attributes");
        if paths.is_empty()
            && let Ok(gitdir) = util::try_get_worktree_gitdir(Some(dir.to_path_buf()))
        {
            let candidate = gitdir.join("info").join("attributes");
            if !paths.contains(&candidate) {
                paths.push(candidate);
            }
        }
        return paths;
    }
    if let Ok(gitdir) = util::request_worktree_gitdir() {
        return vec![gitdir.join("info").join("attributes")];
    }
    Vec::new()
}

/// Read an `info/attributes` file safely with pinned-parent no-follow I/O and
/// a hard `MAX_ATTRIBUTE_FILE_BYTES` ceiling so symlinks and FIFOs cannot
/// escape or stall attribute lookups.
fn parse_info_attributes_no_follow(
    path: &Path,
    base: &Path,
    case_insensitive: bool,
) -> Option<Arc<Vec<AttributeRule>>> {
    let parent = path.parent()?;
    let name = path.file_name()?;
    let parent_root = crate::utils::beneath::open_root(parent).ok()?;
    let bytes = crate::utils::beneath::read_file_beneath_bounded(
        &parent_root,
        Path::new(name),
        MAX_ATTRIBUTE_FILE_BYTES,
    )
    .ok()?;
    let contents = String::from_utf8_lossy(&bytes);
    Some(Arc::new(parse_attribute_contents(
        &contents,
        base,
        case_insensitive,
    )))
}

fn active_attribute_workdir_and_storage() -> (Option<PathBuf>, Option<PathBuf>) {
    let workdir_opt = util::try_working_dir().ok();
    let storage_opt = util::try_get_worktree_gitdir(None)
        .or_else(|_| util::try_get_storage_path(None))
        .ok();
    let active_workdir = match (&workdir_opt, &storage_opt) {
        (Some(workdir), Some(storage)) => (!util::global_bare_context_active()
            && workdir != storage
            && (util::has_explicit_work_tree_override()
                || std::env::var_os("GIT_WORK_TREE").is_some()
                || std::env::var_os("LIBRA_WORK_TREE").is_some()
                || workdir.join(util::ROOT_DIR).exists()
                || workdir.join(util::GIT_DIR).exists()))
        .then(|| workdir.clone()),
        (Some(workdir), None) => (!util::global_bare_context_active()).then(|| workdir.clone()),
        (None, _) => None,
    };
    (active_workdir, storage_opt)
}

/// Resolve the active working tree root when attributes or archive pathspecs
/// should anchor against an attached working tree instead of a bare gitdir.
pub fn active_attribute_workdir() -> Option<PathBuf> {
    active_attribute_workdir_and_storage().0
}

/// Resolve the lexical base root and normalized path for attribute matching,
/// supporting both normal working trees and bare repositories (`--git-dir`).
fn resolve_attribute_root_and_target(
    path: &Path,
) -> Option<(Option<PathBuf>, PathBuf, PathBuf, PathBuf)> {
    let (active_workdir, storage_opt) = active_attribute_workdir_and_storage();
    if let Some(workdir) = active_workdir {
        let absolute = absolute_in_workdir(path, &workdir)?;
        let config_base = workdir.clone();
        return Some((Some(workdir.clone()), workdir, config_base, absolute));
    }

    // Bare repository (or explicit `--bare` / `--git-dir` without a worktree):
    // anchor lexical pattern matching against the storage directory root.
    let base_root = storage_opt.or_else(|| util::try_working_dir().ok())?;
    let mut normalized_rel = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => normalized_rel.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return None,
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                if let Some(stripped) = strip_workdir_prefix(path, &base_root) {
                    normalized_rel = stripped;
                    break;
                }
                return None;
            }
        }
    }
    if normalized_rel.as_os_str().is_empty() {
        return None;
    }
    let absolute = base_root.join(&normalized_rel);
    Some((None, base_root.clone(), base_root, absolute))
}

/// Read every attribute source that applies to `path` from `kind` and merge
/// them, mirroring [`all_attribute_states_for_path`] but for a non-worktree
/// source. Used by `check-attr --cached` / `--source=<tree>` and global
/// `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE` (including bare repos).
pub fn all_attribute_states_for_path_from(
    path: &Path,
    kind: AttributeSourceKind<'_>,
) -> Vec<(String, AttributeState)> {
    if kind == AttributeSourceKind::Worktree {
        return all_attribute_states_for_path(path);
    }
    let Some((workdir_opt, base_root, config_base, absolute)) =
        resolve_attribute_root_and_target(path)
    else {
        return Vec::new();
    };
    let case_insensitive = attribute_matching_case_insensitive(&config_base);
    let mut rule_sets: Vec<RuleSet> = Vec::new();

    // 1. Lowest precedence: global `core.attributesFile` / XDG attributes.
    if let Some(configured) = global_attributes_path(&config_base) {
        let rules = cached_attribute_file(&configured, &base_root, case_insensitive);
        if !rules.is_empty() {
            rule_sets.push((configured, base_root.clone(), rules));
        }
    }

    // 2. Middle precedence: tree/index `.gitattributes` / `.libra_attributes`,
    // outermost directory first so a deeper directory overrides shallower ones.
    for dir in attribute_dirs(&base_root, &absolute) {
        for name in [GIT_ATTRIBUTES_FILE, LIBRA_ATTRIBUTES_FILE] {
            let Some(relative) =
                strip_workdir_prefix(&dir, &base_root).map(|prefix| prefix.join(name))
            else {
                continue;
            };
            let key = relative.to_string_lossy().replace('\\', "/");
            let Some(contents) = read_attribute_source_contents(&key, kind) else {
                continue;
            };
            rule_sets.push((
                dir.join(name),
                dir.clone(),
                Arc::new(parse_attribute_contents(&contents, &dir, case_insensitive)),
            ));
        }
    }

    // 3. Highest precedence: repository `<git-dir>/info/attributes` (no-follow,
    // bounded read), working in both worktree and bare repositories.
    for info_attributes in repo_info_attributes_paths(workdir_opt.as_deref()) {
        if let Some(rules) =
            parse_info_attributes_no_follow(&info_attributes, &base_root, case_insensitive)
            && !rules.is_empty()
        {
            rule_sets.push((info_attributes, base_root.clone(), rules));
        }
    }

    evaluate_rule_sets(&rule_sets, &base_root, &absolute)
}

/// Look up a blob OID at slash-separated `key` inside `tree_oid` in O(depth)
/// without expanding unrelated subtrees.
fn tree_lookup_blob_oid(
    tree_oid: &git_internal::hash::ObjectHash,
    key: &str,
) -> Option<git_internal::hash::ObjectHash> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    use crate::utils::object_ext::TreeExt;

    let parts: Vec<&str> = key.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() || parts.len() > MAX_ATTR_TREE_DEPTH {
        return None;
    }
    let mut current_tree = Tree::try_load(tree_oid)?;
    for (idx, part) in parts.iter().enumerate() {
        let item = current_tree
            .tree_items
            .iter()
            .find(|entry| entry.name == *part)?;
        let is_last = idx + 1 == parts.len();
        if is_last {
            return matches!(item.mode, TreeItemMode::Blob | TreeItemMode::BlobExecutable)
                .then_some(item.id);
        }
        if item.mode != TreeItemMode::Tree {
            return None;
        }
        current_tree = Tree::try_load(&item.id)?;
    }
    None
}

/// One attribute file's text from a non-worktree source, or `None` when the
/// path is not present there. Enforces `MAX_ATTRIBUTE_FILE_BYTES`.
fn read_attribute_source_contents(key: &str, kind: AttributeSourceKind<'_>) -> Option<String> {
    let storage = util::objects_storage().ok()?;
    let oid = match kind {
        AttributeSourceKind::Worktree => return None,
        AttributeSourceKind::Index => {
            let index =
                git_internal::internal::index::Index::load(crate::utils::path::index()).ok()?;
            index.get(key, 0).map(|entry| entry.hash)
        }
        AttributeSourceKind::Tree(tree) => tree_lookup_blob_oid(tree, key),
    }?;
    let bytes = storage
        .get_with_limit(&oid, MAX_ATTRIBUTE_FILE_BYTES as u64)
        .ok()?;
    if bytes.len() > MAX_ATTRIBUTE_FILE_BYTES {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn all_attribute_states_for_path(path: &Path) -> Vec<(String, AttributeState)> {
    // Global `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE` redirects attribute
    // file reads to the configured tree-ish (including in bare repositories).
    if let Some(tree_oid) = effective_attr_source_tree_sync() {
        return all_attribute_states_for_path_from(path, AttributeSourceKind::Tree(&tree_oid));
    }
    let Some((workdir_opt, base_root, config_base, absolute)) =
        resolve_attribute_root_and_target(path)
    else {
        return Vec::new();
    };
    let case_insensitive = attribute_matching_case_insensitive(&config_base);
    let mut rule_sets: Vec<RuleSet> = Vec::new();
    if let Some(configured) = global_attributes_path(&config_base) {
        let rules = cached_attribute_file(&configured, &base_root, case_insensitive);
        if !rules.is_empty() {
            rule_sets.push((configured, base_root.clone(), rules));
        }
    }
    if let Some(workdir) = workdir_opt.as_ref() {
        for dir in attribute_dirs(workdir, &absolute) {
            for name in [GIT_ATTRIBUTES_FILE, LIBRA_ATTRIBUTES_FILE] {
                let source_path = dir.join(name);
                if source_path.exists() {
                    let rules = cached_attribute_file(&source_path, &dir, case_insensitive);
                    if !rules.is_empty() {
                        rule_sets.push((source_path, dir.clone(), rules));
                    }
                }
            }
        }
    }
    for info_attributes in repo_info_attributes_paths(workdir_opt.as_deref()) {
        if let Some(rules) =
            parse_info_attributes_no_follow(&info_attributes, &base_root, case_insensitive)
            && !rules.is_empty()
        {
            rule_sets.push((info_attributes, base_root.clone(), rules));
        }
    }
    evaluate_rule_sets(&rule_sets, &base_root, &absolute)
}

/// Format the Git `ls-files --eol` / `%(eolattr)` line-ending attribute summary
/// (`text`, `-text`, `text=auto`, `text eol=lf`, `text eol=crlf`,
/// `text=auto eol=lf`, `text=auto eol=crlf`, or empty) from evaluated
/// attribute states, matching Git's `convert.c::get_convert_attr_ascii`.
pub fn format_eol_attr(states: &[(String, AttributeState)]) -> String {
    let find = |key: &str| -> Option<&AttributeState> {
        states
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, state)| state)
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CrlfAction {
        Unspecified,
        Binary,
        Text,
        TextInput,
        Auto,
    }

    let crlf_action = match find("text") {
        Some(AttributeState::Set) => CrlfAction::Text,
        Some(AttributeState::Unset) => CrlfAction::Binary,
        Some(AttributeState::Value(v)) if v == "auto" => CrlfAction::Auto,
        Some(AttributeState::Value(_)) => CrlfAction::Unspecified,
        Some(AttributeState::Unspecified) | None => match find("crlf") {
            Some(AttributeState::Set) => CrlfAction::Text,
            Some(AttributeState::Unset) => CrlfAction::Binary,
            Some(AttributeState::Value(v)) if v == "input" => CrlfAction::TextInput,
            _ => CrlfAction::Unspecified,
        },
    };

    let eol = match find("eol") {
        Some(AttributeState::Value(v)) if v == "lf" => Some("lf"),
        Some(AttributeState::Value(v)) if v == "crlf" => Some("crlf"),
        _ => None,
    };

    match crlf_action {
        CrlfAction::Binary => "-text".to_string(),
        CrlfAction::TextInput => "text eol=lf".to_string(),
        CrlfAction::Text => match eol {
            Some(e) => format!("text eol={e}"),
            None => "text".to_string(),
        },
        CrlfAction::Auto => match eol {
            Some(e) => format!("text=auto eol={e}"),
            None => "text=auto".to_string(),
        },
        CrlfAction::Unspecified => match eol {
            Some(e) => format!("text eol={e}"),
            None => String::new(),
        },
    }
}

/// Reusable read-only attribute evaluator for a fixed working tree root.
///
/// Pins the working tree root descriptor via `beneath::open_root` so worktree
/// `.gitattributes`/`.libra_attributes` and worktree-local `info/attributes`
/// reads never follow symlinks outside the worktree, never block on special
/// files (such as FIFOs), and enforce a hard size cap (`MAX_ATTRIBUTE_FILE_BYTES`).
pub struct WorktreeAttributeResolver {
    workdir: PathBuf,
    case_insensitive: bool,
    worktree_root: Option<fs::File>,
    configured: Option<PathBuf>,
    info: Vec<PathBuf>,
    max_file_bytes: usize,
    cache: Mutex<HashMap<AttributeCacheKey, Arc<Vec<AttributeRule>>>>,
}

impl WorktreeAttributeResolver {
    pub fn new(workdir: &Path) -> Self {
        Self::with_worktree_root(workdir, crate::utils::beneath::open_root(workdir).ok())
    }

    pub fn with_worktree_root(workdir: &Path, worktree_root: Option<fs::File>) -> Self {
        Self::with_worktree_root_and_limit(workdir, worktree_root, MAX_ATTRIBUTE_FILE_BYTES)
    }

    fn with_worktree_root_and_limit(
        workdir: &Path,
        worktree_root: Option<fs::File>,
        max_file_bytes: usize,
    ) -> Self {
        let case_insensitive = attribute_matching_case_insensitive(workdir);
        Self {
            workdir: workdir.to_path_buf(),
            case_insensitive,
            worktree_root,
            configured: global_attributes_path(workdir),
            info: repo_info_attributes_paths(Some(workdir)),
            max_file_bytes,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn cached_rules(
        &self,
        source: &Path,
        base: &Path,
        load: impl FnOnce() -> io::Result<Vec<u8>>,
    ) -> Arc<Vec<AttributeRule>> {
        let key = AttributeCacheKey {
            source: source.to_path_buf(),
            base: base.to_path_buf(),
            case_insensitive: self.case_insensitive,
        };
        {
            let cache = match self.cache.lock() {
                Ok(cache) => cache,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(rules) = cache.get(&key) {
                return Arc::clone(rules);
            }
        }

        let rules = match load() {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                Arc::new(parse_attribute_contents(&text, base, self.case_insensitive))
            }
            Err(_) => Arc::new(Vec::new()),
        };

        let mut cache = match self.cache.lock() {
            Ok(cache) => cache,
            Err(poisoned) => poisoned.into_inner(),
        };
        if cache.len() < BENEATH_ATTRIBUTE_CACHE_CAP {
            cache.insert(key, Arc::clone(&rules));
        }
        rules
    }

    pub fn all_states_for_path(&self, path: &Path) -> Vec<(String, AttributeState)> {
        let Some(absolute) = absolute_in_workdir(path, &self.workdir) else {
            return Vec::new();
        };
        let mut rule_sets: Vec<RuleSet> = Vec::new();

        if let Some(configured) = &self.configured {
            let max_bytes = self.max_file_bytes;
            let rules = self.cached_rules(configured, &self.workdir, || {
                read_regular_file_bounded(configured, max_bytes)
            });
            if !rules.is_empty() {
                rule_sets.push((configured.clone(), self.workdir.clone(), rules));
            }
        }

        if let Some(root) = self.worktree_root.as_ref() {
            for dir in attribute_dirs(&self.workdir, &absolute) {
                let Some(rel_dir) = strip_workdir_prefix(&dir, &self.workdir) else {
                    continue;
                };
                for name in [GIT_ATTRIBUTES_FILE, LIBRA_ATTRIBUTES_FILE] {
                    let rel_source = if rel_dir.as_os_str().is_empty() {
                        PathBuf::from(name)
                    } else {
                        rel_dir.join(name)
                    };
                    let source_path = dir.join(name);
                    let max_bytes = self.max_file_bytes;
                    let rules = self.cached_rules(&source_path, &dir, || {
                        crate::utils::beneath::read_file_beneath_bounded(
                            root,
                            &rel_source,
                            max_bytes,
                        )
                    });
                    if !rules.is_empty() {
                        rule_sets.push((source_path, dir.clone(), rules));
                    }
                }
            }
        }

        for info_attributes in &self.info {
            let max_bytes = self.max_file_bytes;
            let rules = self.cached_rules(info_attributes, &self.workdir, || {
                read_info_attribute_file_bounded(
                    &self.workdir,
                    self.worktree_root.as_ref(),
                    info_attributes,
                    max_bytes,
                )
            });
            if !rules.is_empty() {
                rule_sets.push((info_attributes.clone(), self.workdir.clone(), rules));
            }
        }

        evaluate_rule_sets(&rule_sets, &self.workdir, &absolute)
    }

    pub fn eol_attr_for_path(&self, path: &Path) -> String {
        let states = self.all_states_for_path(path);
        format_eol_attr(&states)
    }
}

/// Resolve attributes for a blob write without treating a failed source read
/// as an absent rule. Source precedence and parsing match the ordinary reader;
/// worktree sources are opened beneath one pinned worktree root.
pub(crate) fn try_all_attribute_states_beneath(
    workdir: &Path,
    root: &fs::File,
    relative: &Path,
) -> io::Result<BTreeMap<String, AttributeState>> {
    if relative.is_absolute()
        || relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attribute lookup requires a canonical relative file path",
        ));
    }
    attribute_states_beneath_with_context(
        workdir,
        root,
        relative,
        &ConversionAttributeContext::capture(workdir)?,
        None,
        false,
    )
}

/// Captured by the repository caller, never rediscovered from a helper's cwd.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversionAttributeContext {
    pub configured: Option<PathBuf>,
    pub info: Vec<PathBuf>,
    #[serde(default)]
    pub eol: crate::utils::worktree_conversion::EolConfig,
}

impl ConversionAttributeContext {
    pub(crate) fn capture(workdir: &Path) -> io::Result<Self> {
        let mut info = util::worktree_info_file_paths(workdir, "attributes");
        let native = workdir.join(util::ROOT_DIR).join("info/attributes");
        let native_position = info.iter().position(|path| path == &native);
        let gitdir = match crate::internal::worktree_scope::WorktreeScope::request_scope()
            .filter(|scope| scope.worktree_root == workdir)
        {
            Some(scope) => Some(scope.gitdir),
            None if native_position.is_some() => Some(
                fs::canonicalize(workdir.join(util::ROOT_DIR)).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "resolve attributes metadata for '{}': {error}; check the worktree layout",
                            workdir.display()
                        ),
                    )
                })?,
            ),
            None => None,
        };
        if let Some(gitdir) = gitdir {
            // Repository discovery accepts legacy .libra symlinks. Use that
            // resolved gitdir; do not traverse the symlink beneath a worktree
            // root or relax no-follow checks for attribute files themselves.
            // The unpinned fallback resolves only this exact metadata path,
            // never a parent repository if the marker disappears meanwhile.
            let source = gitdir.join("info/attributes");
            match native_position {
                Some(position) => info[position] = source,
                None => info.insert(0, source),
            }
        }
        Ok(Self {
            configured: global_attributes_path(workdir),
            info,
            eol: crate::utils::worktree_conversion::current_eol_config(),
        })
    }
}

pub(crate) fn attribute_states_beneath_with_context(
    workdir: &Path,
    root: &fs::File,
    relative: &Path,
    context: &ConversionAttributeContext,
    session: Option<u64>,
    killable: bool,
) -> io::Result<BTreeMap<String, AttributeState>> {
    if relative.is_absolute()
        || relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "conversion requires a canonical relative path",
        ));
    }
    let absolute = workdir.join(relative);
    let mut sources = Vec::new();
    if let Some(configured) = &context.configured {
        sources.push(AttributeSource {
            path: configured.clone(),
            base: workdir.to_path_buf(),
        });
    }
    for directory in attribute_dirs(workdir, &absolute) {
        for name in [GIT_ATTRIBUTES_FILE, LIBRA_ATTRIBUTES_FILE] {
            sources.push(AttributeSource {
                path: directory.join(name),
                base: directory.clone(),
            });
        }
    }
    sources.extend(context.info.iter().map(|path| AttributeSource {
        path: path.clone(),
        base: workdir.to_path_buf(),
    }));
    let case_insensitive = attribute_matching_case_insensitive(workdir);
    let root_identity = beneath_root_identity(workdir, root)?;
    BENEATH_ATTRIBUTE_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_none_or(|cache| {
            cache.root != root_identity
                || cache.session != session
                || cache.case_insensitive != case_insensitive
        }) {
            *slot = Some(BeneathAttributeCache::new(
                root_identity,
                session,
                case_insensitive,
            ));
        }
        let cache = slot.as_mut().ok_or_else(|| io::Error::other("conversion attribute cache unavailable"))?;
        let mut states = BTreeMap::new();
        let apply = |states: &mut BTreeMap<String, AttributeState>,
                     assignment: &AttributeAssignment| {
            if assignment.state == AttributeState::Unspecified {
                states.remove(&assignment.name);
            } else {
                states.insert(assignment.name.clone(), assignment.state.clone());
            }
        };
        for source in sources {
            let rules = if let Some(relative) = strip_workdir_prefix(&source.path, workdir) {
                strict_source_rules(root, &relative, &source.base, cache, killable)
            } else {
                // The caller explicitly supplies external config/info sources.
                // Worktree rules cannot choose an external file capability.
                let parent = source.path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "attributes file has no parent"))?;
                let name = source.path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "attributes file has no name"))?;
                match crate::utils::beneath::open_root(parent) {
                    Ok(external_root) => {
                        let contents = read_strict_attribute_source(&external_root, Path::new(name))?;
                        Ok(contents.map(|bytes| {
                            Arc::new(parse_attribute_contents(
                                &String::from_utf8_lossy(&bytes),
                                &source.base,
                                cache.case_insensitive,
                            ))
                        }))
                    },
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                }
            }.map_err(|error| io::Error::new(error.kind(), format!("read attributes source '{}': {error}; check that it is a readable regular file", source.path.display())))?;
            let Some(rules) = rules else { continue; };
            for rule in rules.iter() {
                if !attribute_rule_matches_file(rule, &absolute) { continue; }
                for assignment in &rule.assignments {
                    apply(&mut states, assignment);
                    if assignment.name == "binary" && assignment.state == AttributeState::Set {
                        for macro_assignment in builtin_binary_macro() {
                            apply(&mut states, &macro_assignment);
                        }
                    }
                }
            }
        }
        Ok(states)
    })
}

/// Metadata for every possible source, including absent files. Directory
/// enumeration comes from tracked paths, so no unbounded worktree walk is
/// needed, and deleting a source changes the digest just like editing it.
pub(crate) fn conversion_sources_fingerprint(
    workdir: &Path,
    root: &fs::File,
    directories: &[PathBuf],
    context: &ConversionAttributeContext,
) -> io::Result<String> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(format!("conversion-v3:{:?}", beneath_root_identity(workdir, root)?).as_bytes());
    hash.update(context.eol.fingerprint().as_bytes());
    let mut sources = Vec::new();
    sources.extend(context.configured.iter().cloned());
    for directory in directories {
        for name in [GIT_ATTRIBUTES_FILE, LIBRA_ATTRIBUTES_FILE] {
            sources.push(workdir.join(directory).join(name));
        }
    }
    sources.extend(context.info.iter().cloned());
    for source in sources {
        let bytes = crate::internal::worktree_io::protocol::path_to_bytes(&source);
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
        let stat = if let Some(relative) = strip_workdir_prefix(&source, workdir) {
            crate::utils::beneath::lstat_beneath(root, &relative)
        } else {
            let parent = source.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "attributes source has no parent",
                )
            })?;
            let name = source.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "attributes source has no name")
            })?;
            crate::utils::beneath::open_root(parent).and_then(|external_root| {
                hash.update(
                    format!("{:?}", beneath_root_identity(parent, &external_root)?).as_bytes(),
                );
                crate::utils::beneath::lstat_beneath(&external_root, Path::new(name))
            })
        };
        match stat {
            Ok(stat) if stat.is_file => {
                hash.update(format!("{:?}", BeneathSourceFingerprint::from(&stat)).as_bytes())
            }
            Ok(_) => {
                // Inspect the source using the killable path, retaining FIFO
                // timeout behavior instead of treating non-regular as absent.
                if let Some(relative) = strip_workdir_prefix(&source, workdir) {
                    read_beneath_attribute_source(root, &relative)?;
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "attributes source '{}' is not a readable regular file",
                        source.display()
                    ),
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                hash.update(b"absent")
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "cannot inspect attributes source '{}': {error}",
                        source.display()
                    ),
                ));
            }
        }
    }
    Ok(hex::encode(hash.finish().as_ref()))
}

fn strict_source_rules(
    root: &fs::File,
    source: &Path,
    base: &Path,
    cache: &mut BeneathAttributeCache,
    killable: bool,
) -> io::Result<Option<Arc<Vec<AttributeRule>>>> {
    let stat = match crate::utils::beneath::lstat_beneath(root, source) {
        Ok(stat) => stat,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !stat.is_file {
        if !killable || stat.is_symlink || stat.mode & 0o170000 == 0o040000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular attributes file; replace it with a readable regular file",
            ));
        }
        // Preserve FIFO deadline behavior: only the recyclable helper can
        // attempt this open. No failed source becomes an empty rule set.
        return read_beneath_attribute_source(root, source).map(|bytes| {
            Some(Arc::new(parse_attribute_contents(
                &String::from_utf8_lossy(&bytes),
                base,
                cache.case_insensitive,
            )))
        });
    }
    cache
        .regular_source_rules(root, source, base, BeneathSourceFingerprint::from(&stat))
        .map(Some)
}

fn read_strict_attribute_source(root: &fs::File, source: &Path) -> io::Result<Option<Vec<u8>>> {
    let stat = match crate::utils::beneath::lstat_beneath(root, source) {
        Ok(stat) => stat,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !stat.is_file {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular attributes file; replace it with a readable regular file",
        ));
    }
    read_regular_beneath_attribute_source(root, source).map(|(contents, _)| Some(contents))
}

pub fn is_lfs_tracked(path: &Path) -> bool {
    matches!(
        attribute_state_for_path("filter", path),
        Some(AttributeState::Value(value)) if value == "lfs"
    )
}

/// Resolve `filter=lfs` for `relative` beneath an already-pinned `root`
/// directory descriptor (no pathname re-discovery of `.gitattributes`).
pub fn is_lfs_tracked_beneath(
    root_path: &Path,
    root: &fs::File,
    relative: &Path,
) -> io::Result<bool> {
    is_lfs_tracked_beneath_session(root_path, root, relative, None)
}

/// Resolve `filter=lfs` beneath a pinned root, optionally reusing missing
/// source results for one parent invocation. Positive rules remain guarded by
/// source metadata so an in-place edit is observed even within an invocation.
pub(crate) fn is_lfs_tracked_beneath_session(
    root_path: &Path,
    root: &fs::File,
    relative: &Path,
    session: Option<u64>,
) -> io::Result<bool> {
    if relative.is_absolute() || relative.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "LFS attribute lookup requires a non-empty relative file path",
        ));
    }
    if relative.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "LFS attribute lookup path must be canonical and relative",
        ));
    }

    let target = root_path.join(relative);
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let mut directories = vec![PathBuf::new()];
    let mut current = PathBuf::new();
    for component in parent.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "LFS attribute lookup parent must be canonical and relative",
            ));
        };
        current.push(name);
        directories.push(current.clone());
    }

    let case_insensitive = attribute_matching_case_insensitive(root_path);
    let root_identity = beneath_root_identity(root_path, root)?;
    BENEATH_ATTRIBUTE_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let replace = match slot.as_ref() {
            Some(cache) => {
                cache.root != root_identity
                    || cache.session != session
                    || cache.case_insensitive != case_insensitive
            }
            None => true,
        };
        if replace {
            *slot = Some(BeneathAttributeCache::new(
                root_identity,
                session,
                case_insensitive,
            ));
        }
        let Some(cache) = slot.as_mut() else {
            return Err(io::Error::other("beneath attribute cache unavailable"));
        };

        let mut filter = None;
        for directory in directories {
            for name in [GIT_ATTRIBUTES_FILE, LIBRA_ATTRIBUTES_FILE] {
                let source = if directory.as_os_str().is_empty() {
                    PathBuf::from(name)
                } else {
                    directory.join(name)
                };
                apply_beneath_attribute_source(
                    root,
                    &source,
                    &root_path.join(&directory),
                    &target,
                    &mut filter,
                    cache,
                )?;
            }
        }

        // `worktree_info_file_paths` can resolve a gitdir-file to a directory
        // outside the worktree.  Only the two literal, root-contained layouts are
        // eligible here; a `.git` file or a symlink is rejected by beneath I/O
        // and cannot redirect attribute reads.
        for source in [
            Path::new(crate::utils::util::ROOT_DIR)
                .join("info")
                .join("attributes"),
            Path::new(crate::utils::util::GIT_DIR)
                .join("info")
                .join("attributes"),
        ] {
            apply_beneath_attribute_source(root, &source, root_path, &target, &mut filter, cache)?;
        }

        Ok(matches!(
            filter,
            Some(AttributeState::Value(value)) if value == "lfs"
        ))
    })
}

fn apply_beneath_attribute_source(
    root: &fs::File,
    source: &Path,
    base: &Path,
    target: &Path,
    filter: &mut Option<AttributeState>,
    cache: &mut BeneathAttributeCache,
) -> io::Result<()> {
    let key = BeneathSourceKey {
        source: source.to_path_buf(),
        base: base.to_path_buf(),
    };
    if cache.session.is_some() && cache.missing_sources.contains(&key) {
        return Ok(());
    }
    #[cfg(test)]
    {
        cache.probe_count += 1;
    }
    let source_kind = match crate::utils::beneath::lstat_beneath(root, source) {
        Ok(stat) if stat.is_file => Some(BeneathSourceFingerprint::from(&stat)),
        Ok(_) => None,
        Err(error) if is_absent_beneath_attribute_source(&error) => {
            if cache.session.is_some() {
                cache.remember_missing_source(key);
            }
            return Ok(());
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("read attributes source '{}': {error}", source.display()),
            ));
        }
    };

    let rules = match source_kind {
        Some(fingerprint) => cache.regular_source_rules(root, source, base, fingerprint)?,
        None => {
            // Preserve the old open/read behavior for non-regular sources.
            // In particular, a FIFO must still block in the killable helper;
            // classifying it from lstat alone would change timeout semantics.
            let contents = match read_beneath_attribute_source(root, source) {
                Ok(contents) => contents,
                Err(error) if is_absent_beneath_attribute_source(&error) => {
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let contents = String::from_utf8_lossy(&contents);
            Arc::new(parse_attribute_contents(
                &contents,
                base,
                cache.case_insensitive,
            ))
        }
    };
    for rule in rules.iter() {
        if !attribute_rule_matches_file(rule, target) {
            continue;
        }
        for assignment in &rule.assignments {
            if assignment.name == "filter" {
                *filter = Some(assignment.state.clone());
            }
        }
    }
    Ok(())
}

fn read_beneath_attribute_source(root: &fs::File, source: &Path) -> io::Result<Vec<u8>> {
    match crate::utils::beneath::read_file_beneath(root, source) {
        Ok(contents) => Ok(contents),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("read attributes source '{}': {error}", source.display()),
        )),
    }
}

fn read_regular_beneath_attribute_source(
    root: &fs::File,
    source: &Path,
) -> io::Result<(Vec<u8>, BeneathSourceFingerprint)> {
    let mut file = crate::utils::beneath::open_file_beneath(root, source).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("read attributes source '{}': {error}", source.display()),
        )
    })?;
    let before = crate::utils::beneath::RawLstat::from_metadata(&file.metadata()?)?;
    let mut contents = Vec::new();
    io::Read::read_to_end(
        &mut io::Read::take(&mut file, before.len.saturating_add(1)),
        &mut contents,
    )?;
    let after = crate::utils::beneath::RawLstat::from_metadata(&file.metadata()?)?;
    let before_fingerprint = BeneathSourceFingerprint::from(&before);
    let after_fingerprint = BeneathSourceFingerprint::from(&after);
    if before_fingerprint != after_fingerprint || contents.len() as u64 != before.len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "attributes source '{}' changed while it was being read",
                source.display()
            ),
        ));
    }
    Ok((contents, after_fingerprint))
}

pub const DEFAULT_CONFLICT_MARKER_SIZE: usize = 7;

pub fn diff_driver_for_path(path: &Path) -> Option<String> {
    match attribute_state_for_path("diff", path) {
        Some(AttributeState::Value(driver)) if !driver.is_empty() => Some(driver),
        _ => None,
    }
}

/// Resolve the effective `conflict-marker-size` attribute for `path`, matching
/// Git's `ll_merge_marker_size`: unset, unspecified, non-numeric, or
/// non-positive values fall back to `7` (`DIFF-34`).
pub fn conflict_marker_size_for_path(path: &Path) -> usize {
    match attribute_state_for_path("conflict-marker-size", path) {
        Some(AttributeState::Value(raw)) => match raw.trim().parse::<usize>() {
            Ok(size) if size > 0 => size,
            _ => DEFAULT_CONFLICT_MARKER_SIZE,
        },
        _ => DEFAULT_CONFLICT_MARKER_SIZE,
    }
}

/// Resolve the `whitespace` attribute state for `path` from `.gitattributes`
/// and standard attribute sources (`DIFF-35`).
pub fn whitespace_attr_for_path(path: &Path) -> Option<AttributeState> {
    attribute_state_for_path("whitespace", path)
}

pub fn is_export_ignored(path: &Path) -> bool {
    matches!(
        attribute_state_for_path("export-ignore", path),
        Some(AttributeState::Set | AttributeState::Value(_))
    )
}

fn absolute_in_workdir(path: &Path, workdir: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    util::is_sub_path(&absolute, workdir).then_some(absolute)
}

/// Global attribute file: an explicitly configured `core.attributesFile`, or
/// Git's XDG default (`$XDG_CONFIG_HOME/git/attributes`, else
/// `$HOME/.config/git/attributes`). The XDG file is only consulted when no
/// explicit configuration exists.
fn global_attributes_path(workdir: &Path) -> Option<PathBuf> {
    util::optional_cascaded_config_path(CORE_ATTRIBUTES_FILE_KEY, workdir)
        .or_else(|| util::xdg_config_home("attributes"))
}

fn attribute_matching_case_insensitive(dir: &Path) -> bool {
    crate::utils::path_case::effective_ignore_case_for_dir_sync(dir).unwrap_or(cfg!(windows))
}

fn strip_workdir_prefix(path: &Path, workdir: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        util::strip_prefix_case_insensitive(path, workdir)
    } else {
        path.strip_prefix(workdir).ok().map(Path::to_path_buf)
    }
}

/// Rebase `path` onto the exact root spelling stored in its compiled matcher
/// so `ignore::Gitignore::strip` sees a byte-identical prefix. The suffix keeps
/// the caller's casing; glob case-insensitivity is controlled by the builder.
fn attribute_match_candidate(path: &Path, base: &Path, case_insensitive: bool) -> PathBuf {
    let root = if cfg!(windows) {
        util::strip_verbatim_prefix(base)
    } else {
        base.to_path_buf()
    };
    let raw = if cfg!(windows) {
        util::strip_verbatim_prefix(path)
    } else {
        path.to_path_buf()
    };
    let suffix = if case_insensitive || cfg!(windows) {
        util::strip_prefix_case_insensitive(&raw, &root)
    } else {
        raw.strip_prefix(&root).ok().map(Path::to_path_buf)
    };
    match suffix {
        Some(suffix) if suffix.as_os_str().is_empty() => root,
        Some(suffix) => root.join(suffix),
        None => raw,
    }
}

fn attribute_dirs(workdir: &Path, absolute: &Path) -> Vec<PathBuf> {
    let parent = absolute.parent().unwrap_or(workdir);
    let Some(relative_parent) = strip_workdir_prefix(parent, workdir) else {
        return vec![workdir.to_path_buf()];
    };
    let mut dirs = vec![workdir.to_path_buf()];
    let mut current = workdir.to_path_buf();
    for component in relative_parent.components() {
        current.push(component.as_os_str());
        dirs.push(current.clone());
    }
    dirs
}

fn cached_attribute_file(
    path: &Path,
    base: &Path,
    case_insensitive: bool,
) -> Arc<Vec<AttributeRule>> {
    let Ok(metadata) = fs::metadata(path) else {
        return Arc::new(Vec::new());
    };
    if !metadata.is_file() || metadata.len() > MAX_ATTRIBUTE_FILE_BYTES as u64 {
        return Arc::new(Vec::new());
    }
    let Ok(modified) = metadata.modified() else {
        return Arc::new(parse_attribute_file(path, base, case_insensitive));
    };
    let len = metadata.len();
    let key = AttributeCacheKey {
        source: path.to_path_buf(),
        base: base.to_path_buf(),
        case_insensitive,
    };
    let mut cache = match ATTRIBUTES_CACHE.lock() {
        Ok(cache) => cache,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(cached) = cache.get(&key)
        && cached.len == len
        && cached.modified == modified
    {
        return Arc::clone(&cached.rules);
    }

    let rules = Arc::new(parse_attribute_file(path, base, case_insensitive));
    cache.insert(
        key,
        CachedAttributes {
            len,
            modified,
            rules: Arc::clone(&rules),
        },
    );
    rules
}

/// Read an external (e.g. `core.attributesFile` / XDG) regular attributes file
/// without blocking on special files (FIFOs) or allocating beyond `max_bytes`.
fn read_regular_file_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::Read as _;

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        let meta = fs::metadata(path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attributes path is not a regular file",
            ));
        }
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attributes path is not a regular file",
        ));
    }
    let declared_len = meta.len();
    if declared_len > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "attributes file size {declared_len} exceeds maximum allowed {max_bytes} bytes"
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` is a valid, verified regular-file descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_NONBLOCK != 0 {
            let rc =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let cap = usize::try_from(declared_len)
        .unwrap_or(0)
        .min(max_bytes)
        .min(1024 * 1024);
    let mut bytes = Vec::with_capacity(cap);
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("attributes file size exceeds maximum allowed {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// Read `.git/info/attributes` or `.libra/info/attributes` using pinned
/// beneath-root no-follow, non-blocking regular-file I/O bounded by `max_bytes`.
fn read_info_attribute_file_bounded(
    workdir: &Path,
    worktree_root: Option<&fs::File>,
    info_path: &Path,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    if let Some(rel) = strip_workdir_prefix(info_path, workdir) {
        let Some(root) = worktree_root else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "worktree root descriptor unavailable",
            ));
        };
        return crate::utils::beneath::read_file_beneath_bounded(root, &rel, max_bytes);
    }
    let parent = info_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "info attributes path has no parent directory",
        )
    })?;
    let name = info_path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "info attributes path has no file name",
        )
    })?;
    let parent_root = crate::utils::beneath::open_root(parent)?;
    crate::utils::beneath::read_file_beneath_bounded(&parent_root, Path::new(name), max_bytes)
}

/// Does this attributes file contribute at least one rule the ENGINE would
/// actually apply? Parser-backed on purpose (W0 §C.4.1.1 origin inventory):
/// a hand-rolled "non-comment line" heuristic both over- and under-reports —
/// `*.dat` with no assignment parses to nothing, while an indented `#…`
/// line is a real pattern.
pub fn file_defines_any_rule(path: &Path, base: &Path) -> bool {
    !parse_attribute_file(path, base, attribute_matching_case_insensitive(base)).is_empty()
}

fn parse_attribute_file(path: &Path, base: &Path, case_insensitive: bool) -> Vec<AttributeRule> {
    let Ok(bytes) = read_regular_file_bounded(path, MAX_ATTRIBUTE_FILE_BYTES) else {
        return Vec::new();
    };
    let contents = String::from_utf8_lossy(&bytes);
    parse_attribute_contents(&contents, base, case_insensitive)
}

fn parse_attribute_contents(
    contents: &str,
    base: &Path,
    case_insensitive: bool,
) -> Vec<AttributeRule> {
    // PowerShell 5.1 writes UTF-8 with a leading U+FEFF. Strip it once at the
    // start of the file so the first pattern is not corrupted; embedded U+FEFF
    // characters remain literal.
    let contents = util::strip_utf8_bom_str(contents);
    let mut rules = Vec::new();
    for line in contents.lines() {
        if rules.len() >= MAX_ATTRIBUTE_RULES_PER_FILE {
            break;
        }
        let Some(tokens) = split_attribute_line(line) else {
            continue;
        };
        if tokens.len() < 2 {
            continue;
        }
        let pattern = &tokens[0];
        let assignments = tokens[1..]
            .iter()
            .filter_map(|token| parse_assignment(token))
            .collect::<Vec<_>>();
        if assignments.is_empty() {
            continue;
        }
        // `[attr]<name> ...` defines a macro. The matcher is never consulted;
        // a placeholder that cannot match keeps the struct uniform.
        let macro_def = pattern
            .strip_prefix("[attr]")
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let matcher = if macro_def.is_some() {
            match compile_attribute_pattern("\u{0}never-match", base, case_insensitive) {
                Some(matcher) => matcher,
                None => continue,
            }
        } else {
            match compile_attribute_pattern(pattern, base, case_insensitive) {
                Some(matcher) => matcher,
                None => continue,
            }
        };
        rules.push(AttributeRule {
            matcher,
            assignments,
            base: base.to_path_buf(),
            case_insensitive,
            macro_def,
        });
    }
    rules
}

fn split_attribute_line(line: &str) -> Option<Vec<String>> {
    let line = line.trim_end_matches('\r');
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    (!tokens.is_empty()).then_some(tokens)
}

fn parse_assignment(token: &str) -> Option<AttributeAssignment> {
    let (name, state) = if let Some(name) = token.strip_prefix('-') {
        (name, AttributeState::Unset)
    } else if let Some(name) = token.strip_prefix('!') {
        (name, AttributeState::Unspecified)
    } else if let Some((name, value)) = token.split_once('=') {
        (name, AttributeState::Value(value.to_string()))
    } else {
        (token, AttributeState::Set)
    };
    (!name.is_empty()).then(|| AttributeAssignment {
        name: name.to_string(),
        state,
    })
}

fn compile_attribute_pattern(
    pattern: &str,
    base: &Path,
    case_insensitive: bool,
) -> Option<Gitignore> {
    let root = if cfg!(windows) {
        util::strip_verbatim_prefix(base)
    } else {
        base.to_path_buf()
    };
    let mut builder = GitignoreBuilder::new(root);
    if builder.case_insensitive(case_insensitive).is_err() {
        return None;
    }
    if builder.add_line(None, pattern).is_err() {
        return None;
    }
    builder.build().ok()
}

fn attribute_rule_matches(rule: &AttributeRule, path: &Path) -> bool {
    let candidate = attribute_match_candidate(path, &rule.base, rule.case_insensitive);
    rule.macro_def.is_none()
        && !matches!(rule.matcher.matched(&candidate, path.is_dir()), Match::None)
}

fn attribute_rule_matches_file(rule: &AttributeRule, path: &Path) -> bool {
    if rule.macro_def.is_some() {
        return false;
    }
    let candidate = attribute_match_candidate(path, &rule.base, rule.case_insensitive);
    !matches!(rule.matcher.matched(&candidate, false), Match::None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clear_beneath_attribute_cache() {
        BENEATH_ATTRIBUTE_CACHE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }

    fn beneath_attribute_parse_count() -> usize {
        BENEATH_ATTRIBUTE_CACHE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|cache| cache.parse_count)
                .unwrap_or(0)
        })
    }

    fn beneath_attribute_probe_count() -> usize {
        BENEATH_ATTRIBUTE_CACHE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|cache| cache.probe_count)
                .unwrap_or(0)
        })
    }

    #[test]
    fn attribute_parser_strips_leading_utf8_bom_and_preserves_embedded_bom() -> io::Result<()> {
        let root_dir = tempfile::tempdir()?;
        let base = root_dir.path();
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"*.txt text eol=lf\n");
        let attr_path = base.join(GIT_ATTRIBUTES_FILE);
        fs::write(&attr_path, &bytes)?;

        let file_rules = parse_attribute_file(&attr_path, base, false);
        assert_eq!(file_rules.len(), 1);
        assert!(attribute_rule_matches_file(
            &file_rules[0],
            &base.join("notes.txt")
        ));

        let rules = parse_attribute_contents("\u{feff}*.txt text eol=lf\n", base, false);
        assert_eq!(rules.len(), 1);
        assert!(attribute_rule_matches_file(
            &rules[0],
            &base.join("notes.txt")
        ));
        assert_eq!(rules[0].assignments.len(), 2);
        assert_eq!(rules[0].assignments[0].name, "text");
        assert_eq!(rules[0].assignments[0].state, AttributeState::Set);

        let embedded = parse_attribute_contents("*.txt\u{feff} text\n", base, false);
        assert_eq!(embedded.len(), 1);
        assert!(!attribute_rule_matches_file(
            &embedded[0],
            &base.join("notes.txt")
        ));
        assert!(attribute_rule_matches_file(
            &embedded[0],
            &base.join("notes.txt\u{feff}")
        ));
        Ok(())
    }

    #[test]
    fn attribute_patterns_respect_case_insensitive_mode() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let base = root.path();
        let upper = base.join("NOTES.TXT");

        let sensitive = parse_attribute_contents("*.txt text eol=lf\n", base, false);
        assert_eq!(sensitive.len(), 1);
        assert!(!attribute_rule_matches_file(&sensitive[0], &upper));

        let insensitive = parse_attribute_contents("*.txt text eol=lf\n", base, true);
        assert_eq!(insensitive.len(), 1);
        assert!(attribute_rule_matches_file(&insensitive[0], &upper));
        Ok(())
    }

    #[test]
    fn attribute_cache_keys_separate_case_modes() {
        let source = PathBuf::from("repo/.gitattributes");
        let base = PathBuf::from("repo");
        let sensitive = AttributeCacheKey {
            source: source.clone(),
            base: base.clone(),
            case_insensitive: false,
        };
        let insensitive = AttributeCacheKey {
            source,
            base,
            case_insensitive: true,
        };
        assert_ne!(sensitive, insensitive);
    }

    #[cfg(windows)]
    #[test]
    fn attribute_dirs_and_anchored_rules_retain_drive_case_and_verbatim_paths() {
        let workdir = Path::new(r"D:\Temp\repo");
        let absolute = Path::new(r"\\?\D:\TEMP\REPO\Sub\NOTES.TXT");
        assert_eq!(
            attribute_dirs(workdir, absolute),
            vec![
                PathBuf::from(r"D:\Temp\repo"),
                PathBuf::from(r"D:\Temp\repo\Sub"),
            ]
        );

        let anchored = parse_attribute_contents("/Sub/NOTES.TXT text eol=lf\n", workdir, false);
        assert_eq!(anchored.len(), 1);
        assert!(attribute_rule_matches_file(&anchored[0], absolute));

        let insensitive = parse_attribute_contents("*.txt text eol=lf\n", workdir, true);
        assert!(attribute_rule_matches_file(&insensitive[0], absolute));
        let sensitive = parse_attribute_contents("*.txt text eol=lf\n", workdir, false);
        assert!(!attribute_rule_matches_file(&sensitive[0], absolute));
    }

    #[test]
    fn beneath_attribute_cache_reuses_rules_and_is_invalidated_safely() -> io::Result<()> {
        clear_beneath_attribute_cache();
        let root_dir = tempfile::tempdir()?;
        fs::write(
            root_dir.path().join(GIT_ATTRIBUTES_FILE),
            "*.bin filter=lfs\n",
        )?;
        fs::write(root_dir.path().join("first.bin"), b"first")?;
        fs::write(root_dir.path().join("second.bin"), b"second")?;
        let root = crate::utils::beneath::open_root(root_dir.path())?;

        assert!(is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("first.bin"),
            None
        )?);
        let first_parse_count = beneath_attribute_parse_count();
        assert_eq!(first_parse_count, 1, "the root source is parsed once");
        assert!(is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("second.bin"),
            None
        )?);
        assert_eq!(
            beneath_attribute_parse_count(),
            first_parse_count,
            "a second file reuses the parsed root source"
        );

        fs::write(
            root_dir.path().join(GIT_ATTRIBUTES_FILE),
            "*.txt filter=lfs\n# changed\n",
        )?;
        assert!(!is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("first.bin"),
            None
        )?);
        assert!(is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("new.txt"),
            None
        )?);
        assert_eq!(
            beneath_attribute_parse_count(),
            first_parse_count + 1,
            "source metadata changes force a fresh parse"
        );

        let other_dir = tempfile::tempdir()?;
        fs::write(
            other_dir.path().join(GIT_ATTRIBUTES_FILE),
            "*.bin -filter\n",
        )?;
        fs::write(other_dir.path().join("first.bin"), b"other")?;
        let other_root = crate::utils::beneath::open_root(other_dir.path())?;
        assert!(!is_lfs_tracked_beneath_session(
            other_dir.path(),
            &other_root,
            Path::new("first.bin"),
            None
        )?);
        assert_eq!(
            beneath_attribute_parse_count(),
            1,
            "a different pinned root cannot reuse the first root's rules"
        );
        Ok(())
    }

    #[test]
    fn beneath_attribute_cache_reuses_missing_sources_only_within_session() -> io::Result<()> {
        clear_beneath_attribute_cache();
        let root_dir = tempfile::tempdir()?;
        fs::write(root_dir.path().join("first.bin"), b"first")?;
        fs::write(root_dir.path().join("second.bin"), b"second")?;
        let root = crate::utils::beneath::open_root(root_dir.path())?;

        assert!(!is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("first.bin"),
            Some(11)
        )?);
        let first_probe_count = beneath_attribute_probe_count();
        assert!(first_probe_count > 0);
        assert!(!is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("second.bin"),
            Some(11)
        )?);
        assert_eq!(
            beneath_attribute_probe_count(),
            first_probe_count,
            "missing sources are not re-probed for another file in one invocation"
        );

        fs::write(
            root_dir.path().join(GIT_ATTRIBUTES_FILE),
            "*.bin filter=lfs\n",
        )?;
        assert!(is_lfs_tracked_beneath_session(
            root_dir.path(),
            &root,
            Path::new("second.bin"),
            Some(12)
        )?);
        assert_eq!(
            beneath_attribute_probe_count(),
            first_probe_count,
            "a new invocation must probe again so newly-created attributes are visible"
        );
        Ok(())
    }

    #[test]
    fn beneath_attribute_cache_has_a_fixed_entry_cap() -> io::Result<()> {
        clear_beneath_attribute_cache();
        let root_dir = tempfile::tempdir()?;
        let root = crate::utils::beneath::open_root(root_dir.path())?;
        let mut cache = BeneathAttributeCache::new(
            beneath_root_identity(root_dir.path(), &root)?,
            Some(1),
            false,
        );
        for index in 0..(BENEATH_ATTRIBUTE_CACHE_CAP + 17) {
            cache.remember_missing_source(BeneathSourceKey {
                source: PathBuf::from(format!("dir-{index}/.gitattributes")),
                base: root_dir.path().join(format!("dir-{index}")),
            });
        }
        assert_eq!(
            cache.missing_sources.len(),
            BENEATH_ATTRIBUTE_CACHE_CAP,
            "attribute cache entries must remain bounded"
        );
        Ok(())
    }

    #[test]
    fn format_eol_attr_matches_git_matrix() {
        let case = |items: &[(&str, AttributeState)]| -> String {
            let owned: Vec<(String, AttributeState)> = items
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect();
            format_eol_attr(&owned)
        };

        assert_eq!(case(&[]), "");
        assert_eq!(case(&[("diff", AttributeState::Set)]), "");
        assert_eq!(case(&[("text", AttributeState::Set)]), "text");
        assert_eq!(case(&[("text", AttributeState::Unset)]), "-text");
        assert_eq!(
            case(&[
                ("text", AttributeState::Set),
                ("eol", AttributeState::Value("lf".into())),
            ]),
            "text eol=lf"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Set),
                ("eol", AttributeState::Value("crlf".into())),
            ]),
            "text eol=crlf"
        );
        assert_eq!(
            case(&[("text", AttributeState::Value("auto".into()))]),
            "text=auto"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Value("auto".into())),
                ("eol", AttributeState::Value("lf".into())),
            ]),
            "text=auto eol=lf"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Value("auto".into())),
                ("eol", AttributeState::Value("crlf".into())),
            ]),
            "text=auto eol=crlf"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Unset),
                ("eol", AttributeState::Value("lf".into())),
            ]),
            "-text"
        );
        assert_eq!(
            case(&[("eol", AttributeState::Value("lf".into()))]),
            "text eol=lf"
        );
        assert_eq!(
            case(&[("eol", AttributeState::Value("crlf".into()))]),
            "text eol=crlf"
        );
        assert_eq!(case(&[("crlf", AttributeState::Set)]), "text");
        assert_eq!(case(&[("crlf", AttributeState::Unset)]), "-text");
        assert_eq!(
            case(&[("crlf", AttributeState::Value("input".into()))]),
            "text eol=lf"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Unset),
                ("crlf", AttributeState::Set),
            ]),
            "-text"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Set),
                ("crlf", AttributeState::Unset),
            ]),
            "text"
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Set),
                ("eol", AttributeState::Value("weird".into())),
            ]),
            "text"
        );
        assert_eq!(
            case(&[("text", AttributeState::Value("custom".into()))]),
            ""
        );
        assert_eq!(
            case(&[
                ("text", AttributeState::Value("custom".into())),
                ("eol", AttributeState::Value("lf".into())),
            ]),
            "text eol=lf"
        );
    }

    #[cfg(unix)]
    #[test]
    fn worktree_attribute_resolver_blocks_symlinks_outside_root() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let scratch = tempfile::tempdir()?;
        let outside = scratch.path().join("outside");
        let workdir = scratch.path().join("worktree");
        fs::create_dir_all(&outside)?;
        fs::create_dir_all(workdir.join(".libra/info"))?;

        let outside_attrs = outside.join("secret_attrs");
        fs::write(&outside_attrs, "*.txt text eol=crlf\n")?;

        // Symlinked root .gitattributes pointing outside must NOT be followed.
        symlink(&outside_attrs, workdir.join(GIT_ATTRIBUTES_FILE))?;
        // Symlinked subdirectory pointing outside containing .gitattributes must NOT be followed.
        fs::write(outside.join(GIT_ATTRIBUTES_FILE), "*.rs text eol=lf\n")?;
        symlink(&outside, workdir.join("escaped_dir"))?;
        // Symlinked .libra/info/attributes pointing outside must NOT be followed.
        symlink(&outside_attrs, workdir.join(".libra/info/attributes"))?;

        let resolver = WorktreeAttributeResolver::new(&workdir);
        assert_eq!(
            resolver.eol_attr_for_path(Path::new("foo.txt")),
            "",
            "symlinked .gitattributes and info/attributes must not be followed"
        );
        assert_eq!(
            resolver.eol_attr_for_path(Path::new("escaped_dir/bar.rs")),
            "",
            "symlinked ancestor directory .gitattributes must not be followed"
        );

        // Replacing root .gitattributes with a genuine regular file applies normally.
        fs::remove_file(workdir.join(GIT_ATTRIBUTES_FILE))?;
        fs::write(workdir.join(GIT_ATTRIBUTES_FILE), "*.txt text eol=lf\n")?;
        let fresh_resolver = WorktreeAttributeResolver::new(&workdir);
        assert_eq!(
            fresh_resolver.eol_attr_for_path(Path::new("foo.txt")),
            "text eol=lf"
        );
        Ok(())
    }

    #[test]
    fn worktree_attribute_resolver_bounds_oversized_attribute_files() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let workdir = scratch.path().join("worktree");
        fs::create_dir_all(workdir.join(".libra/info"))?;

        // Oversized worktree .gitattributes exceeding the cap (64 bytes) is rejected.
        let mut oversized = String::from("*.txt text eol=crlf\n");
        oversized.push_str(&"# padding\n".repeat(16));
        assert!(oversized.len() > 64);
        fs::write(workdir.join(GIT_ATTRIBUTES_FILE), &oversized)?;
        fs::write(workdir.join(".libra/info/attributes"), &oversized)?;

        let bounded = WorktreeAttributeResolver::with_worktree_root_and_limit(
            &workdir,
            crate::utils::beneath::open_root(&workdir).ok(),
            64,
        );
        assert_eq!(
            bounded.eol_attr_for_path(Path::new("file.txt")),
            "",
            "oversized .gitattributes and info/attributes must be skipped without OOM"
        );

        // With a cap large enough for the file, rules apply normally.
        let allowed = WorktreeAttributeResolver::with_worktree_root_and_limit(
            &workdir,
            crate::utils::beneath::open_root(&workdir).ok(),
            oversized.len(),
        );
        assert_eq!(
            allowed.eol_attr_for_path(Path::new("file.txt")),
            "text eol=crlf"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn worktree_attribute_resolver_skips_fifo_without_blocking() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let workdir = scratch.path().join("worktree");
        fs::create_dir_all(workdir.join(".libra/info"))?;

        for fifo in [
            workdir.join(GIT_ATTRIBUTES_FILE),
            workdir.join(".libra/info/attributes"),
        ] {
            let c_path =
                std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("valid fifo path");
            // SAFETY: valid NUL-terminated path with mode 0600.
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo should succeed for {}", fifo.display());
        }

        let resolver = WorktreeAttributeResolver::new(&workdir);
        assert_eq!(
            resolver.eol_attr_for_path(Path::new("any.txt")),
            "",
            "FIFO .gitattributes and info/attributes must fail closed without blocking"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn cli_attr_source_overrides_env_and_preserves_empty() {
        let prev_env = std::env::var_os(GIT_ATTR_SOURCE_ENV);
        // SAFETY: serialized test restores GIT_ATTR_SOURCE before returning.
        unsafe {
            std::env::set_var(GIT_ATTR_SOURCE_ENV, "env-tree");
        }
        set_cli_attr_source(None);
        assert_eq!(effective_attr_source().as_deref(), Some("env-tree"));

        set_cli_attr_source(Some("cli-tree".to_string()));
        assert_eq!(effective_attr_source().as_deref(), Some("cli-tree"));

        // Explicit empty override is preserved so resolution fails closed.
        set_cli_attr_source(Some(String::new()));
        assert_eq!(effective_attr_source().as_deref(), Some(""));

        set_cli_attr_source(None);
        match prev_env {
            Some(val) => unsafe { std::env::set_var(GIT_ATTR_SOURCE_ENV, val) },
            None => unsafe { std::env::remove_var(GIT_ATTR_SOURCE_ENV) },
        }
    }

    #[cfg(unix)]
    #[test]
    fn parse_info_attributes_no_follow_rejects_symlink() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let outside = scratch.path().join("outside_attrs");
        fs::write(&outside, "*.txt diff=escaped\n")?;

        let bare = scratch.path().join("bare.git");
        let info = bare.join("info");
        fs::create_dir_all(&info)?;
        std::os::unix::fs::symlink(&outside, info.join("attributes"))?;

        assert!(
            parse_info_attributes_no_follow(&info.join("attributes"), &bare, false).is_none(),
            "symlinked info/attributes must not be followed"
        );

        fs::remove_file(info.join("attributes"))?;
        fs::write(info.join("attributes"), "*.txt diff=safe\n")?;
        let rules = parse_info_attributes_no_follow(&info.join("attributes"), &bare, false)
            .expect("regular info/attributes must parse");
        assert!(!rules.is_empty());
        Ok(())
    }
}
